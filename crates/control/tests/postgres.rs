#![cfg(unix)]
#[path = "../../storage/tests/support/postgres.rs"]
mod fixture;
use aros_control::*;
use aros_execution::{LocalExecutor, OutputStream};
use aros_protocol::{ExecutionStatus, Scope};
use aros_storage::{Connection, Sql};
use serde_json::json;
use std::{
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

fn owner() -> Scope {
    Scope {
        user_id: "owner".into(),
        workspace_id: "research".into(),
        ..Default::default()
    }
}
fn schedule(id: &str) -> ScheduleSpec {
    ScheduleSpec {
        id: id.into(),
        scope: owner(),
        title: "durable research trigger".into(),
        trigger: ScheduleTrigger::Once { at_ms: 1000 },
        target: ScheduleTarget::Research {
            operation: ResearchOperation::CreateSession,
            payload: json!({"goal":"fixture"}),
        },
        enabled: true,
        ..Default::default()
    }
}
fn profile(root: &Path) -> Vec<LoopProfile> {
    let script = root.join("native.py");
    fs::write(
        &script,
        r#"import json,sys,time,pathlib
prompt=sys.stdin.read() if sys.argv[-1]=='-' else sys.argv[-1]
with pathlib.Path('effects').open('a') as out:out.write(prompt+'\n')
print(json.dumps({'type':'thread.started','thread_id':'persisted-thread'}),flush=True)
if prompt=='hold':time.sleep(30)
if 'resume' in sys.argv:assert 'persisted-thread' in sys.argv
print(json.dumps({'type':'turn.completed'}),flush=True)
"#,
    )
    .unwrap();
    vec![LoopProfile {
        id: "fixture".into(),
        program: "/usr/bin/python3".into(),
        args: vec![script.display().to_string()],
        protocol: LoopProtocol::CodexExec,
        max_output_bytes: Some(65536),
        ..Default::default()
    }]
}
fn finish(store: &AgentLoopStore, state: LoopInputState) -> LoopAttachment {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let value = store.advance("research").unwrap();
        if value
            .current_input
            .as_ref()
            .is_some_and(|input| input.state == state)
        {
            return value;
        }
        assert!(Instant::now() < deadline, "{value:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "starts isolated PostgreSQL; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
fn postgres_leases_explicit_migration_and_native_owner_survive_reopen() {
    let pg = fixture::Pg::launch();
    std::env::set_var(
        "AROS_CONTROL_FIXTURE_DSN",
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("control.sqlite");
    let config = StoreConfig {
        namespace: "aros_control_fixture".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: "AROS_CONTROL_FIXTURE_DSN".into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 1000,
            operation_timeout_ms: 3000,
        }),
    };
    let executor =
        Arc::new(LocalExecutor::open(root.join("work"), root.join("executions")).unwrap());
    let peer_executor = Arc::new(
        LocalExecutor::open(root.join("peer-work"), root.join("peer-executions")).unwrap(),
    );
    let profiles = profile(root);
    let old = ScheduleStore::open(&path, owner()).unwrap();
    let original = old.put(schedule("one"), None, "create-one", 0).unwrap();
    let first = old.claim_due(1000, 10).unwrap().remove(0);
    let loops = AgentLoopStore::open(&path, owner(), executor.clone(), profiles.clone()).unwrap();
    loops
        .create(
            AgentLoopSpec {
                id: "research".into(),
                scope: owner(),
                profile_id: "fixture".into(),
                cwd: ".".into(),
                ..Default::default()
            },
            "create-loop",
        )
        .unwrap();
    let input = loops.input("research", "hold", "first-input").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while loops.advance("research").unwrap().thread_id.is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        matches!(
            ScheduleStore::open_with_storage(&path, owner(), config.clone()),
            Err(ControlError::Conflict(_))
        ),
        "changing config must not hide SQLite records"
    );
    let imported = migrate_sqlite_to_postgres(&path, owner(), config.clone(), &executor).unwrap();
    assert_eq!(imported.rows["schedule_firings"], 1);
    assert_eq!(imported.rows["loop_inputs"], 1);
    assert_eq!(imported.execution_owner_id, executor.identity().unwrap());
    assert!(!imported.already_applied);
    assert!(old.get("one").is_err());
    assert!(loops
        .input("research", "stale-source", "no-double-write")
        .is_err());
    let schedules = ScheduleStore::open_with_storage(&path, owner(), config.clone()).unwrap();
    let peer =
        ScheduleStore::open_with_storage(root.join("peer-control.sqlite"), owner(), config.clone())
            .unwrap();
    assert_eq!(
        schedules
            .put(schedule("one"), None, "create-one", 9999)
            .unwrap(),
        original
    );
    assert!(peer
        .list(Some("missing-project"), None, None, 10)
        .unwrap()
        .is_empty());
    assert_eq!(peer.history("one", None, 10).unwrap()[0], first);
    let barrier = Arc::new(Barrier::new(2));
    let handles = [schedules.clone(), peer.clone()]
        .into_iter()
        .map(|store| {
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                store.claim_due(61_000, 10).unwrap()
            })
        })
        .collect::<Vec<_>>();
    let claimed = handles
        .into_iter()
        .flat_map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, first.id);
    assert_eq!(claimed[0].attempts, 2);
    assert!(schedules
        .delivered(&first.id, first.lease_token.as_ref().unwrap(), json!({}))
        .is_err());
    schedules
        .delivered(
            &claimed[0].id,
            claimed[0].lease_token.as_ref().unwrap(),
            json!({"run_id":"one-stable-run"}),
        )
        .unwrap();
    schedules
        .put(schedule("two"), None, "create-two", 0)
        .unwrap();
    let second = schedules.claim_due(62_000, 10).unwrap().remove(0);
    assert!(second.seq > first.seq);
    schedules
        .delivered(&second.id, second.lease_token.as_ref().unwrap(), json!({}))
        .unwrap();

    let local = AgentLoopStore::open_with_storage(
        &path,
        owner(),
        executor.clone(),
        profiles.clone(),
        config.clone(),
    )
    .unwrap();
    let remote = AgentLoopStore::open_with_storage(
        root.join("peer-control.sqlite"),
        owner(),
        peer_executor.clone(),
        profiles,
        config.clone(),
    )
    .unwrap();
    assert!(remote.pending(10).unwrap().is_empty());
    assert!(remote.pending_after(None, 10).unwrap().is_empty());
    assert!(remote.advance("research").unwrap().execution.is_none());
    assert!(remote
        .output("research", &input.id, OutputStream::Stdout, 0, 10)
        .is_err());
    assert!(peer_executor
        .list(None, 10, None)
        .unwrap()
        .receipts
        .is_empty());
    remote.cancel("research", "cancel-from-peer").unwrap();
    // The foreign instance only commits intent; the actual owner kills its process.
    assert_eq!(
        executor
            .receipt(&input.execution_id)
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Running
    );
    finish(&local, LoopInputState::Cancelled);
    let follow = remote
        .input("research", "after migration", "continued-input")
        .unwrap();
    assert!(follow.sequence > input.sequence);
    let result = finish(&local, LoopInputState::Completed);
    assert_eq!(result.thread_id.as_deref(), Some("persisted-thread"));
    assert_eq!(
        fs::read_to_string(root.join("work/effects"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    // Reconstruct the crash boundary after execution admission but before its
    // control commit: the same executor receipt must prevent another CLI turn.
    let target = Connection::open(root.join("unused"), &config.domain("control")).unwrap();
    target.execute(Sql::new("fixture lost dispatch commit","","UPDATE loop_inputs SET state='dispatching',record=jsonb_set(record::jsonb,'{input,state}','\"dispatching\"')::text WHERE id=$1"),[&follow.id]).unwrap();
    finish(&local, LoopInputState::Completed);
    assert_eq!(
        fs::read_to_string(root.join("work/effects"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert!(peer_executor
        .list(None, 10, None)
        .unwrap()
        .receipts
        .is_empty());

    // Reconstruct destination-commit/source-mark gap, after PG has progressed.
    // Repeating migration only closes the old source; it cannot reset PG work.
    let source = rusqlite::Connection::open(&path).unwrap();
    source
        .execute("DELETE FROM control_storage_migration", [])
        .unwrap();
    drop(source);
    assert!(ScheduleStore::open_with_storage(&path, owner(), config.clone()).is_err());
    let resumed = migrate_sqlite_to_postgres(&path, owner(), config.clone(), &executor).unwrap();
    assert!(resumed.already_applied);
    assert_eq!(resumed.source_sha256, imported.source_sha256);
    assert_eq!(local.inputs("research", 0, 10).unwrap().len(), 2);
    let other = StoreConfig {
        namespace: "aros_control_other".into(),
        ..config.clone()
    };
    assert!(
        ScheduleStore::open_with_storage(root.join("other.sqlite"), owner(), other)
            .unwrap()
            .list(None, None, None, 10)
            .unwrap()
            .is_empty()
    );
    let mut wrong = owner();
    wrong.user_id = "other-user".into();
    assert!(matches!(
        ScheduleStore::open_with_storage(root.join("wrong.sqlite"), wrong, config.clone()),
        Err(ControlError::Scope)
    ));
    drop(target);
    pg.stop();
    assert!(schedules.get("one").is_err());
    pg.start();
    assert_eq!(
        schedules.get("one").unwrap().spec.id,
        "one",
        "new operation reconnects without replaying failed SQL"
    );
    for index in (0..101).rev() {
        let id = format!("loop-{index:03}");
        local.create(AgentLoopSpec {
            id: id.clone(), scope: owner(), profile_id: "fixture".into(), cwd: ".".into(),
            ..Default::default()
        }, &format!("create-{id}")).unwrap();
        local.input(&id, "queued", &format!("input-{id}")).unwrap();
    }
    let first = local.pending_after(None, 100).unwrap();
    assert_eq!(first.len(), 100);
    assert_eq!(first.first().unwrap(), "loop-000");
    assert_eq!(first.last().unwrap(), "loop-099");
    assert_eq!(local.pending_after(Some("loop-099"), 100).unwrap(), ["loop-100"]);
    assert!(remote.pending_after(None, 100).unwrap().is_empty());
    assert_eq!(local.pending_after(None, 100).unwrap(), first);
    let next = remote.input("loop-100", "second input", "second-100").unwrap();
    assert_eq!(local.pending_after(Some("loop-098"), 100).unwrap(), ["loop-099", "loop-100"]);
    let writer = Connection::open(root.join("unused"), &config.domain("control")).unwrap();
    writer.execute(Sql::new("unresolved input", "",
        "UPDATE loop_inputs SET state='uncertain',record=jsonb_set(record::jsonb,'{input,state}','\"uncertain\"')::text WHERE id=$1"),
        [&next.id]).unwrap();
    assert_eq!(local.pending_after(Some("loop-098"), 100).unwrap(), ["loop-099"]);
}
