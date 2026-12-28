#![cfg(unix)]

use aros_execution::{BackendConfig, ExecutorOptions, LocalExecutor};
use aros_protocol::{ExecutionRequest, ExecutionStatus, JobControlAction};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};

#[test]
fn session_hold_reaches_the_ssh_queue_without_releasing_a_job_pause() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let state = root.join("state");
    let workspace = root.join("remote");
    let transport = root.join("ssh");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir_all(state.join("capacity")).unwrap();
    // Run the shipped worker on this host, with its sole remote slot occupied.
    fs::write(&transport, "#!/bin/sh\nfor arg do :; done\nexec /bin/sh -c \"$arg\"\n").unwrap();
    fs::set_permissions(&transport, fs::Permissions::from_mode(0o700)).unwrap();
    let slot = fs::File::create(state.join("capacity/0.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&slot).unwrap();
    let executor = LocalExecutor::open_with_options(
        root.join("local"),
        root.join("control"),
        ExecutorOptions {
            backends: vec![BackendConfig::Ssh {
                backend_id: "compute".into(),
                target: "fixture".into(),
                program: transport.to_str().unwrap().into(),
                python: "python3".into(),
                options: vec![],
                managed: None,
                state_root: state.to_str().unwrap().into(),
                workspace_root: workspace.to_str().unwrap().into(),
                max_concurrent: 1,
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let id = "queued";
    let wait = |status| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let receipt = executor.receipt(id).unwrap().unwrap();
            let registered = receipt
                .backend_execution_id
                .as_ref()
                .is_some_and(|native| state.join(native).join("receipt.json").is_file());
            if registered && receipt.status == status {
                return receipt;
            }
            assert!(Instant::now() < deadline, "waiting for {status:?}: {receipt:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    executor
        .start(ExecutionRequest {
            execution_id: id.into(),
            backend_id: Some("compute".into()),
            command: vec!["/bin/sh".into(), "-c".into(), "printf once >> result".into()],
            timeout_ms: Some(5000),
            ..Default::default()
        })
        .unwrap();
    wait(ExecutionStatus::Queued);
    executor.control_admission(id, true, 1).unwrap();
    assert_eq!(wait(ExecutionStatus::Paused).pid, None);
    executor.control_job(id, JobControlAction::Pause, 2).unwrap();
    executor.control_admission(id, false, 3).unwrap();
    drop(slot);
    assert_eq!(wait(ExecutionStatus::Paused).pid, None);
    executor.control_admission(id, true, 1).unwrap();
    executor.control_job(id, JobControlAction::Resume, 4).unwrap();
    wait(ExecutionStatus::Completed);
    assert_eq!(fs::read_to_string(workspace.join("result")).unwrap(), "once");
}
