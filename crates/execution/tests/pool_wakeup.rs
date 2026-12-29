#![cfg(target_os = "linux")]

use aros_execution::{ExecutorOptions, LocalExecutor, LocalResourcePool, LocalResourcePoolConfig};
use aros_protocol::{ExecutionRequest, ExecutionStatus, JobControlAction};
use std::{
    fs,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[test]
fn releasing_capacity_respects_queued_controls_after_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let open = || {
        LocalExecutor::open_with_options(
            &work,
            temp.path().join("state"),
            ExecutorOptions {
                background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let pool = Arc::new(
        LocalResourcePool::open(
            temp.path().join("pool"),
            LocalResourcePoolConfig {
                max_processes: 1,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let executor = open();
    executor.bind_local_resources(pool.clone(), "user").unwrap();
    let start = |id: &str, command: &str| {
        executor
            .start_background(ExecutionRequest {
                execution_id: id.into(),
                command: vec!["/bin/sh".into(), "-c".into(), command.into()],
                timeout_ms: Some(10000),
                ..Default::default()
            })
            .unwrap()
    };
    start("active", "while [ ! -f release ]; do sleep 0.02; done");
    let until = Instant::now() + Duration::from_secs(5);
    while pool.snapshot().unwrap().used.processes == 0 {
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    }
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
    let executor = open();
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
