#![cfg(unix)]
use aros_control::*;
use aros_execution::{ExecutorOptions, LocalExecutor};
use aros_protocol::Scope;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
#[ignore = "local native-loop polling probe with eight retained 1 MiB inputs"]
fn idle_native_conversations_do_not_rewrite_their_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let script = root.join("hold.py");
    std::fs::write(
        &script,
        r#"import json,pathlib,sys,time
sys.stdin.read()
print(json.dumps({'type':'thread.started','thread_id':'native-thread'}),flush=True)
while not pathlib.Path('release').exists():time.sleep(.01)
print(json.dumps({'type':'turn.completed'}),flush=True)
"#,
    )
    .unwrap();
    let executor = Arc::new(
        LocalExecutor::open_with_options(
            root.join("workspace"),
            root.join("executions"),
            ExecutorOptions {
                max_concurrent: 16,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let owner = Scope {
        user_id: "owner".into(),
        workspace_id: "work".into(),
        ..Default::default()
    };
    let store = AgentLoopStore::open(
        root.join("control.sqlite"),
        owner.clone(),
        executor.clone(),
        vec![LoopProfile {
            id: "native".into(),
            program: "/usr/bin/python3".into(),
            args: vec![script.to_string_lossy().into()],
            protocol: LoopProtocol::CodexExec,
            ..Default::default()
        }],
    )
    .unwrap();
    let mut executions = Vec::new();
    for index in 0..8 {
        let id = format!("loop-{index}");
        store
            .create(
                AgentLoopSpec {
                    id: id.clone(),
                    scope: owner.clone(),
                    profile_id: "native".into(),
                    cwd: ".".into(),
                    ..Default::default()
                },
                &format!("create-{id}"),
            )
            .unwrap();
        executions.push(
            store
                .input(&id, &"x".repeat(1024 * 1024), &format!("input-{id}"))
                .unwrap()
                .execution_id,
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        while store.advance(&id).unwrap().thread_id.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let db = rusqlite::Connection::open(root.join("control.sqlite")).unwrap();
    let before: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .unwrap();
    let start = Instant::now();
    for _ in 0..10 {
        for index in 0..8 {
            store.advance_pending(&format!("loop-{index}")).unwrap();
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let after: i64 = db
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .unwrap();
    std::fs::write(root.join("workspace/release"), "").unwrap();
    for id in executions {
        executor.wait(&id, Duration::from_secs(5)).unwrap();
    }
    eprintln!("native idle polls=80 retained_input_bytes=1048576 elapsed_s={elapsed:.3} database_changed={}",before!=after);
    assert_eq!(
        after, before,
        "idle observation rewrote durable input or control state"
    );
}
