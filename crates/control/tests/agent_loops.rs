#![cfg(unix)]
use aros_control::*;
use aros_execution::{LocalExecutor, OutputStream};
use aros_protocol::{ExecutionRequest, ExecutionStatus, Scope};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

fn owner() -> Scope {
    Scope {
        user_id: "owner".into(),
        workspace_id: "workspace".into(),
        project_id: None,
    }
}
fn setup(root: &Path) -> (AgentLoopStore, Arc<LocalExecutor>, Vec<LoopProfile>) {
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    // No provider is involved. This subprocess exercises the public Codex JSONL
    // protocol and persists its own thread state between real process invocations.
    let fixture = root.join("fixture.py");
    std::fs::write(&fixture,r#"import json, pathlib, sys, time
args=sys.argv[1:]
assert args[0]=='exec',args
prompt=sys.stdin.read() if args[-1]=='-' else args[-1]
thread='fixture-thread'
if 'resume' in args:
    assert args[args.index('--skip-git-repo-check')+1]==thread,args
state=pathlib.Path('native-turns.jsonl')
with state.open('a') as out: out.write(json.dumps({'args':args,'prompt':prompt})+'\n')
if prompt=='large-event':
    data=(json.dumps({'payload':'x'*(2*1024*1024),'type':'thread.started','thread_id':thread})+'\n').encode()
    sys.stdout.buffer.write(data[:1200000]);sys.stdout.buffer.flush()
    while not pathlib.Path('release-event').exists(): time.sleep(0.01)
    sys.stdout.buffer.write(data[1200000:]);sys.stdout.buffer.flush()
else:
    print(json.dumps({'type':'thread.started','thread_id':thread}),flush=True)
if prompt=='sleep': time.sleep(60)
elif prompt=='invalid': print('{broken',flush=True)
else:
    if prompt=='large-output':
        for _ in range(300):
            print(json.dumps({'type':'item.completed','item':{'type':'agent_message','text':'x'*4096}}))
    text=json.dumps({'type':'item.completed','item':{'type':'agent_message','text':'中文回应 '+prompt}},ensure_ascii=False)+'\n'
    data=text.encode()
    for byte in data:
        sys.stdout.buffer.write(bytes([byte]));sys.stdout.buffer.flush()
    print(json.dumps({'type':'turn.completed','usage':{'input_tokens':1,'output_tokens':2}}),flush=True)
"#).unwrap();
    let profiles = vec![LoopProfile {
        id: "fixture".into(),
        program: "/usr/bin/python3".into(),
        args: vec![fixture.to_string_lossy().into()],
        protocol: LoopProtocol::CodexExec,
        timeout_ms: None,
        max_output_bytes: Some(1024 * 1024),
    }];
    let exec =
        Arc::new(LocalExecutor::open(root.join("workspace"), root.join("execution")).unwrap());
    let store = AgentLoopStore::open(
        root.join("control.sqlite"),
        owner(),
        exec.clone(),
        profiles.clone(),
    )
    .unwrap();
    (store, exec, profiles)
}
fn create(store: &AgentLoopStore, id: &str) {
    store
        .create(
            AgentLoopSpec {
                id: id.into(),
                scope: owner(),
                session_id: None,
                profile_id: "fixture".into(),
                cwd: ".".into(),
            },
            &format!("create-{id}"),
        )
        .unwrap();
}
fn finish(store: &AgentLoopStore, id: &str, target: LoopInputState) -> LoopAttachment {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = store.advance(id).unwrap();
        if value
            .current_input
            .as_ref()
            .is_some_and(|i| i.state == target)
        {
            return value;
        }
        assert!(Instant::now() < deadline, "{value:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn pending_pages_reach_every_conversation_without_consuming_input() {
    let temp = tempfile::tempdir().unwrap();
    let (store, executor, profiles) = setup(temp.path());
    for index in (0..101).rev() {
        let id = format!("loop-{index:03}");
        create(&store, &id);
        store.input(&id, "first", &format!("first-{id}")).unwrap();
        store
            .input(&id, "follow-up", &format!("follow-up-{id}"))
            .unwrap();
    }
    let first = store.pending_after(None, 100).unwrap();
    assert_eq!(first.len(), 100);
    assert_eq!(first.first().unwrap(), "loop-000");
    assert_eq!(first.last().unwrap(), "loop-099");
    drop(store);
    let store = AgentLoopStore::open(
        temp.path().join("control.sqlite"),
        owner(),
        executor,
        profiles,
    )
    .unwrap();
    assert_eq!(
        store
            .pending_after(first.last().map(String::as_str), 100)
            .unwrap(),
        ["loop-100"]
    );
    assert!(store
        .pending_after(Some("loop-100"), 100)
        .unwrap()
        .is_empty());
    assert_eq!(store.pending_after(None, 100).unwrap(), first);
    assert_eq!(
        store
            .inputs("loop-100", 0, 10)
            .unwrap()
            .iter()
            .map(|input| input.sequence)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    store.cancel("loop-000", "cancel").unwrap();
    let next = store.pending_after(None, 100).unwrap();
    assert_eq!(next.len(), 100);
    assert_eq!(next.first().unwrap(), "loop-001");
    assert_eq!(next.last().unwrap(), "loop-100");
    assert!(!temp.path().join("workspace/native-turns.jsonl").exists());
}
#[test]
fn persisted_input_resume_native_thread_and_paginated_utf8_output() {
    let temp = tempfile::tempdir().unwrap();
    let (store, exec, profiles) = setup(temp.path());
    create(&store, "research");
    let first = store.input("research", "first", "first-input").unwrap();
    assert_eq!(
        store.input("research", "first", "first-input").unwrap(),
        first
    );
    let completed = finish(&store, "research", LoopInputState::Completed);
    assert_eq!(completed.thread_id.as_deref(), Some("fixture-thread"));
    drop(store);
    let store =
        AgentLoopStore::open(temp.path().join("control.sqlite"), owner(), exec, profiles).unwrap();
    assert_eq!(
        store.attach("research").unwrap().thread_id,
        completed.thread_id
    );
    let second = store
        .input("research", "follow-up", "second-input")
        .unwrap();
    finish(&store, "research", LoopInputState::Completed);
    let calls = std::fs::read_to_string(temp.path().join("workspace/native-turns.jsonl")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(calls.lines().last().unwrap().contains("resume"));
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let page = store
            .output("research", &second.id, OutputStream::Stdout, offset, 7)
            .unwrap();
        offset = page.next_offset;
        bytes.extend(page.data);
        if offset >= page.total_bytes {
            break;
        }
    }
    assert!(String::from_utf8(bytes)
        .unwrap()
        .contains("中文回应 follow-up"));
    assert!(store
        .input("research", "different", "second-input")
        .is_err());
    create(&store, "other");
    assert!(store
        .output("other", &second.id, OutputStream::Stdout, 0, 10)
        .is_err());
}

#[test]
fn optional_output_retention_preserves_completed_tail_and_frozen_caps() {
    let temp = tempfile::tempdir().unwrap();
    let (store, executor, profiles) = setup(temp.path());
    create(&store, "capped"); // The attachment freezes the old explicit 1 MiB cap.
    drop(store);

    // Host/Server profile files use this same generated deserializer.
    let mut raw = serde_json::to_value(&profiles[0]).unwrap();
    raw.as_object_mut().unwrap().remove("max_output_bytes");
    let uncapped: LoopProfile = serde_json::from_value(raw).unwrap();
    assert_eq!(uncapped.max_output_bytes, None);
    let open = |profiles| AgentLoopStore::open(
        temp.path().join("control.sqlite"), owner(), executor.clone(), profiles,
    ).unwrap();
    let store = open(vec![uncapped.clone()]);
    create(&store, "complete");
    let full = store.input("complete", "large-output", "complete-input").unwrap();
    finish(&store, "complete", LoopInputState::Completed);
    let receipt = executor.receipt(&full.execution_id).unwrap().unwrap();
    assert!(!receipt.stdout_truncated);
    let size = receipt.stdout.unwrap().size_bytes.unwrap();
    assert!(size > 1024 * 1024);
    drop(store);

    // Reconfiguring the profile does not change accepted attachments; values
    // above the former 64 MiB boundary are a valid explicit retention choice.
    let mut configured = uncapped.clone();
    configured.max_output_bytes = Some(128 * 1024 * 1024);
    let store = open(vec![configured]);
    let tail = store.output("complete", &full.id, OutputStream::Stdout, size - 256, 256).unwrap();
    assert!(String::from_utf8(tail.data).unwrap().contains("turn.completed"));
    let follow = store.input("complete", "continued", "continued-input").unwrap();
    finish(&store, "complete", LoopInputState::Completed);
    let accepted = |id: &str| -> ExecutionRequest {
        serde_json::from_slice(&std::fs::read(temp.path().join("execution/executions").join(id).join("request.json")).unwrap()).unwrap()
    };
    assert_eq!(accepted(&follow.execution_id).max_output_bytes, None);

    let capped = store.input("capped", "large-output", "capped-input").unwrap();
    finish(&store, "capped", LoopInputState::Failed);
    let receipt = executor.receipt(&capped.execution_id).unwrap().unwrap();
    assert!(receipt.stdout_truncated);
    assert_eq!(receipt.stdout.unwrap().size_bytes, Some(1024 * 1024));
    assert_eq!(accepted(&capped.execution_id).max_output_bytes, Some(1024 * 1024));

    create(&store, "large-cap");
    let explicit = store.input("large-cap", "configured", "configured-input").unwrap();
    finish(&store, "large-cap", LoopInputState::Completed);
    assert_eq!(accepted(&explicit.execution_id).max_output_bytes, Some(128 * 1024 * 1024));
}

#[test]
fn large_native_event_survives_partial_reopen_and_resumes_without_replay() {
    let temp = tempfile::tempdir().unwrap();
    let (store, executor, mut profiles) = setup(temp.path());
    drop(store);
    profiles[0].max_output_bytes = None;
    let open = || AgentLoopStore::open(
        temp.path().join("control.sqlite"), owner(), executor.clone(), profiles.clone(),
    ).unwrap();
    let store = open();
    create(&store, "large-event");
    let input = store.input("large-event", "large-event", "event-input").unwrap();
    let db = rusqlite::Connection::open(temp.path().join("control.sqlite")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        store.advance("large-event").unwrap();
        let raw: String = db.query_row("SELECT record FROM loop_inputs WHERE id=?1", [&input.id], |row| row.get(0)).unwrap();
        let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(raw.len() < 16 * 1024, "event bodies must stay in execution output");
        if record["offset"].as_u64().unwrap() >= 1_200_000 {
            assert!(record["buffer"].is_null());
            assert!(record["protocol_error"].is_null());
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(store);
    // Upgrade compatibility: an older reader persisted a partial event body
    // with its scan cursor. Recover its start from the same durable output.
    let mut legacy: serde_json::Value = serde_json::from_str(&db.query_row(
        "SELECT record FROM loop_inputs WHERE id=?1", [&input.id], |row| row.get::<_, String>(0),
    ).unwrap()).unwrap();
    let prefix = executor.read_output(&input.execution_id, OutputStream::Stdout, 0, 200_000).unwrap();
    legacy.as_object_mut().unwrap().remove("event_start");
    legacy["offset"] = prefix.next_offset.into();
    legacy["buffer"] = serde_json::to_value(prefix.data).unwrap();
    db.execute("UPDATE loop_inputs SET record=?1 WHERE id=?2", rusqlite::params![legacy.to_string(), &input.id]).unwrap();
    let store = open();
    std::fs::write(temp.path().join("workspace/release-event"), b"continue").unwrap();
    let finished = finish(&store, "large-event", LoopInputState::Completed);
    assert_eq!(finished.thread_id.as_deref(), Some("fixture-thread"));
    let saved_bytes: i64 = db.query_row("SELECT length(record) FROM loop_inputs WHERE id=?1", [&input.id], |row| row.get(0)).unwrap();
    assert!(saved_bytes < 16 * 1024);
    let middle = store.output("large-event", &input.id, OutputStream::Stdout, 1_100_000, 128).unwrap();
    assert_eq!(middle.data, vec![b'x'; 128]);
    let tail = store.output("large-event", &input.id, OutputStream::Stdout, middle.total_bytes - 256, 256).unwrap();
    assert!(String::from_utf8(tail.data).unwrap().contains("turn.completed"));
    store.input("large-event", "continued", "after-event").unwrap();
    finish(&store, "large-event", LoopInputState::Completed);
    let calls = std::fs::read_to_string(temp.path().join("workspace/native-turns.jsonl")).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(calls.lines().last().unwrap().contains("resume"));
}

#[test]
fn cancel_process_and_queued_input_then_explicitly_resume_native_thread() {
    let temp = tempfile::tempdir().unwrap();
    let (store, exec, _) = setup(temp.path());
    create(&store, "cancel");
    let sleeping = store.input("cancel", "sleep", "sleep-input").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let a = store.advance("cancel").unwrap();
        if a.thread_id.is_some() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    store
        .input("cancel", "must not execute", "pending-input")
        .unwrap();
    store.cancel("cancel", "cancel-command").unwrap();
    assert_eq!(
        exec.wait(&sleeping.execution_id, Duration::from_secs(2))
            .unwrap()
            .status,
        ExecutionStatus::Cancelled
    );
    finish(&store, "cancel", LoopInputState::Cancelled);
    assert_eq!(
        std::fs::read_to_string(temp.path().join("workspace/native-turns.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let follow = store
        .input("cancel", "after cancellation", "after-cancel")
        .unwrap();
    let result = finish(&store, "cancel", LoopInputState::Completed);
    assert_eq!(result.current_input.unwrap().id, follow.id);
    assert_eq!(result.thread_id.as_deref(), Some("fixture-thread"));
}

#[test]
fn restart_finishes_a_persisted_cancel_before_advancing_new_input() {
    let temp = tempfile::tempdir().unwrap();
    let (store, exec, profiles) = setup(temp.path());
    create(&store, "cancel-gap");
    let sleeping = store
        .input("cancel-gap", "sleep", "sleep:before-restart")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.advance("cancel-gap").unwrap().thread_id.is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    // Fault injection: the durable cancellation intent committed, then the host
    // stopped before writing the executor's cancellation marker.
    let db = rusqlite::Connection::open(temp.path().join("control.sqlite")).unwrap();
    db.execute("UPDATE loop_inputs SET record=json_set(record,'$.cancel_requested',json('true')) WHERE id=?1",[&sleeping.id]).unwrap();
    drop(db);
    drop(store);
    let store = AgentLoopStore::open(
        temp.path().join("control.sqlite"),
        owner(),
        exec.clone(),
        profiles,
    )
    .unwrap();
    let follow = store
        .input("cancel-gap", "continued", "input:after-restart")
        .unwrap();
    let completed = finish(&store, "cancel-gap", LoopInputState::Completed);
    assert_eq!(completed.current_input.unwrap().id, follow.id);
    assert_eq!(
        exec.receipt(&sleeping.execution_id)
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(completed.thread_id.as_deref(), Some("fixture-thread"));
}

#[test]
fn zero_exit_without_valid_native_completion_is_not_success() {
    let temp = tempfile::tempdir().unwrap();
    let (store, _, _) = setup(temp.path());
    create(&store, "invalid");
    store.input("invalid", "invalid", "invalid-input").unwrap();
    let result = finish(&store, "invalid", LoopInputState::Failed);
    assert_eq!(result.execution.unwrap().status, ExecutionStatus::Completed);
    assert!(result
        .current_input
        .unwrap()
        .error
        .unwrap()
        .contains("invalid JSON"));
}

#[test]
fn supervisor_loss_does_not_replay_or_start_the_queued_followup() {
    let temp = tempfile::tempdir().unwrap();
    let (store, exec, _) = setup(temp.path());
    create(&store, "uncertain");
    let input = store.input("uncertain", "first", "lost-input").unwrap();
    // Emulate a registered execution whose supervisor died: persist a real
    // request/receipt by running a quick fixture, then remove ownership only by
    // modifying this test's own receipt to the last pre-exit running projection.
    // The executor, not the loop adapter, reconciles it as Unknown.
    exec.start(ExecutionRequest {
        execution_id: input.execution_id.clone(),
        command: vec!["/bin/true".into()],
        ..Default::default()
    })
    .unwrap();
    exec.wait(&input.execution_id, Duration::from_secs(2))
        .unwrap();
    let receipt_path = temp
        .path()
        .join("execution/executions")
        .join(&input.execution_id)
        .join("receipt.json");
    let mut receipt: aros_protocol::ExecutionReceipt =
        serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
    receipt.status = ExecutionStatus::Running;
    std::fs::write(receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let db = rusqlite::Connection::open(temp.path().join("control.sqlite")).unwrap();
    db.execute("UPDATE loop_inputs SET state='running',record=json_set(record,'$.input.state','running') WHERE id=?1",[&input.id]).unwrap();
    drop(db);
    store.input("uncertain", "queued", "later").unwrap();
    let result = store.advance("uncertain").unwrap();
    assert_eq!(
        result.current_input.unwrap().state,
        LoopInputState::Uncertain
    );
    assert_eq!(result.pending_inputs, 1);
    assert!(store.pending(100).unwrap().is_empty());
    assert!(store.pending_after(None, 100).unwrap().is_empty());
    assert!(!temp.path().join("workspace/native-turns.jsonl").exists());
}

#[test]
fn supervisor_loss_after_ack_observes_the_registered_execution_before_followup() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let (old, executor, profiles) = setup(temp.path());
    drop(old);
    drop(executor);
    let supervisor = temp.path().join("interrupted-supervisor");
    std::fs::write(&supervisor, r#"#!/usr/bin/python3
import datetime, fcntl, json, os, pathlib, sys
_, _, root, _, execution = sys.argv
directory = pathlib.Path(root, "executions", execution)
with (directory / "owner.lock").open("a") as owner:
    fcntl.flock(owner, fcntl.LOCK_EX)
    ready = dict(pid=os.getpid(), execution_id=execution, started_at=datetime.datetime.now(datetime.timezone.utc).isoformat())
    (directory / "supervisor-ready.json").write_text(json.dumps(ready))
    os._exit(1)
"#).unwrap();
    std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o700)).unwrap();
    let executor = Arc::new(
        LocalExecutor::open_with_options(
            temp.path().join("workspace"),
            temp.path().join("execution"),
            aros_execution::ExecutorOptions {
                background_supervisor: Some(supervisor),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let store = AgentLoopStore::open(
        temp.path().join("control.sqlite"),
        owner(),
        executor.clone(),
        profiles.clone(),
    )
    .unwrap();
    create(&store, "ack-lost");
    let first = store.input("ack-lost", "first", "initial").unwrap();
    let next = store.input("ack-lost", "follow-up", "next").unwrap();
    let uncertain = finish(&store, "ack-lost", LoopInputState::Uncertain);
    let ready = temp.path().join("execution/executions").join(&first.execution_id).join("supervisor-ready.json");
    let ready: serde_json::Value = serde_json::from_slice(&std::fs::read(ready).unwrap()).unwrap();
    assert_eq!(ready["execution_id"], first.execution_id);
    assert_eq!(uncertain.current_input.unwrap().id, first.id);
    assert_eq!(uncertain.pending_inputs, 1);
    assert_eq!(
        executor
            .receipt(&first.execution_id)
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Unknown
    );
    let db=rusqlite::Connection::open(temp.path().join("control.sqlite")).unwrap();
    db.execute("UPDATE loop_inputs SET state='dispatching',record=json_set(record,'$.input.state','dispatching','$.cancel_requested',json('true')) WHERE id=?1",[&first.id]).unwrap();
    drop(db);
    drop(store);
    let restored = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let store = AgentLoopStore::open(
        temp.path().join("control.sqlite"),
        owner(),
        restored,
        profiles,
    )
    .unwrap();
    let resumed = store.advance("ack-lost").unwrap();
    let current = resumed.current_input.unwrap();
    assert_eq!(current.id, first.id);
    assert_eq!(current.state, LoopInputState::Uncertain);
    assert_eq!(resumed.pending_inputs, 1);
    assert!(executor.receipt(&next.execution_id).unwrap().is_none());
    assert!(store.pending(100).unwrap().is_empty());
    assert!(store.pending_after(None, 100).unwrap().is_empty());
    assert!(!temp.path().join("workspace/native-turns.jsonl").exists());
}

#[test]
fn slow_supervisor_start_does_not_hold_other_control_writes_or_hide_cancellation() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (old, executor, profiles) = setup(root);
    drop(old);
    drop(executor);
    let supervisor = std::env::var("AROS_EXECUTION_SUPERVISOR").unwrap();
    let wrapper = root.join("slow-supervisor.py");
    let entered = root.join("entered");
    let released = root.join("released");
    let cancelled = root.join("cancel-recorded");
    std::fs::write(&wrapper, format!("#!/usr/bin/python3\nimport os,pathlib,sys,time\npathlib.Path({entered}).write_text('started')\nwhile not pathlib.Path({released}).exists():time.sleep(.01)\nos.execv({supervisor},[{supervisor}]+sys.argv[1:])\n",
        entered=serde_json::to_string(&entered).unwrap(), released=serde_json::to_string(&released).unwrap(),
        supervisor=serde_json::to_string(&supervisor).unwrap())).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let executor = Arc::new(
        LocalExecutor::open_with_options(
            root.join("workspace"),
            root.join("execution"),
            aros_execution::ExecutorOptions {
                background_supervisor: Some(wrapper),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let store = AgentLoopStore::open(
        root.join("control.sqlite"),
        owner(),
        executor.clone(),
        profiles.clone(),
    )
    .unwrap();
    create(&store, "slow");
    create(&store, "independent");
    let input = store.input("slow", "sleep", "first").unwrap();
    let driver = {
        let store = store.clone();
        std::thread::spawn(move || store.advance_pending("slow"))
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let release = {
        let released = released.clone();
        let cancelled = cancelled.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !cancelled.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::fs::write(released, "release").unwrap();
        })
    };
    store
        .input("independent", "queued during another startup", "other")
        .unwrap();
    store.cancel("slow", "cancel-during-startup").unwrap();
    let finished_before_ack = !released.exists();
    std::fs::write(cancelled, "cancelled").unwrap();
    release.join().unwrap();
    driver.join().unwrap().unwrap();
    executor.cancel(&input.execution_id).unwrap();
    let result = finish(&store, "slow", LoopInputState::Cancelled);
    assert_eq!(result.current_input.unwrap().id, input.id);
    drop(store);
    let reopened =
        AgentLoopStore::open(root.join("control.sqlite"), owner(), executor, profiles).unwrap();
    assert_eq!(reopened.attach("independent").unwrap().pending_inputs, 1);
    assert!(
        finished_before_ack,
        "another supervisor startup held the control write transaction"
    );
    assert!(
        !root.join("workspace/native-turns.jsonl").exists(),
        "cancelled startup ran the native input"
    );
}
