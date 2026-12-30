#![cfg(target_os = "linux")]

use aros_execution::{ExecutorOptions, LocalExecutor, LocalResourcePool, LocalResourcePoolConfig};
use aros_protocol::{ExecutionRequest, ExecutionStatus, JobControlAction};
use std::{
    fs,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

fn open(root: &std::path::Path) -> LocalExecutor {
    LocalExecutor::open_with_options(
        root.join("work"),
        root.join("state"),
        ExecutorOptions {
            background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
            ..Default::default()
        },
    )
    .unwrap()
}

fn request(id: &str, command: &str) -> ExecutionRequest {
    ExecutionRequest {
        execution_id: id.into(),
        command: vec!["/bin/sh".into(), "-c".into(), command.into()],
        timeout_ms: Some(10000),
        ..Default::default()
    }
}

fn wait_for(mut ready: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
}

fn occupied(root: &std::path::Path) -> (LocalExecutor, Arc<LocalResourcePool>) {
    let pool = Arc::new(
        LocalResourcePool::open(
            root.join("pool"),
            LocalResourcePoolConfig {
                max_processes: 1,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let executor = open(root);
    executor.bind_local_resources(pool.clone(), "user").unwrap();
    executor
        .start_background(request(
            "active",
            "while [ ! -f release ]; do sleep 0.02; done",
        ))
        .unwrap();
    wait_for(|| pool.snapshot().unwrap().used.processes != 0);
    (executor, pool)
}

#[test]
fn releasing_capacity_respects_queued_controls_after_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let (executor, _pool) = occupied(temp.path());
    let start = |id, cmd| executor.start_background(request(id, cmd)).unwrap();
    start("held", "printf held >> result");
    start("cancelled", "printf cancelled >> result");
    start("next", "printf next >> result");
    executor
        .control_job("held", JobControlAction::Pause, 1)
        .unwrap();
    executor
        .control_job("cancelled", JobControlAction::Cancel, 2)
        .unwrap();
    drop(executor);
    let executor = open(temp.path());
    fs::write(work.join("release"), b"go").unwrap();
    let finish = |id| executor.wait(id, Duration::from_secs(5)).unwrap();
    assert_eq!(finish("active").status, ExecutionStatus::Completed);
    let cancelled = finish("cancelled");
    assert_eq!(cancelled.status, ExecutionStatus::Cancelled);
    assert_eq!(cancelled.pid, None);
    assert_eq!(finish("next").status, ExecutionStatus::Completed);
    assert_eq!(fs::read(work.join("result")).unwrap(), b"next");
    executor
        .control_job("held", JobControlAction::Resume, 3)
        .unwrap();
    executor
        .control_job("held", JobControlAction::Pause, 1)
        .unwrap();
    assert_eq!(finish("held").status, ExecutionStatus::Completed);
    assert_eq!(fs::read(work.join("result")).unwrap(), b"nextheld");
}

#[test]
fn deleting_a_queued_directory_ends_the_wait_without_transferring_ownership() {
    use fs2::FileExt;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (waiting, pool) = occupied(root);
    for id in ["queued", "paused"] {
        let request = request(id, "touch result");
        waiting.start_background(request.clone()).unwrap();
        wait_for(|| waiting.execution_waiting_for_resources(id).unwrap());
        if id == "paused" {
            waiting.control_job(id, JobControlAction::Pause, 1).unwrap();
            wait_for(|| waiting.receipt(id).unwrap().unwrap().status == ExecutionStatus::Paused);
        }
        let dir = root.join("state/executions").join(id);
        let original = root.join("original");
        let lock = fs::File::open(dir.join("owner.lock")).unwrap();
        assert!(lock.try_lock_exclusive().is_err());
        fs::rename(&dir, &original).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("owner.lock"), "").unwrap();
        fs::copy(original.join("request.json"), dir.join("request.json")).unwrap();
        fs::write(dir.join("cancel"), "").unwrap();
        fs::write(dir.join("receipt.json"), "replacement").unwrap();
        fs::remove_dir_all(original).unwrap();
        wait_for(|| lock.try_lock_exclusive().is_ok());

        let reopened = open(root);
        assert!(matches!(
            reopened.start_background(request),
            Err(aros_execution::ExecutionError::Disconnected(_))
        ));
        assert_eq!(fs::read(dir.join("receipt.json")).unwrap(), b"replacement");
    }
    fs::write(waiting.workspace().root().join("release"), "").unwrap();
    assert_eq!(
        waiting
            .wait("active", Duration::from_secs(5))
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    wait_for(|| pool.snapshot().unwrap().used.processes == 0);
    assert_eq!(pool.snapshot().unwrap().queued, 2);
    assert!(!waiting.workspace().root().join("result").exists());
}
