#![cfg(unix)]
use aros_control::*;
use aros_execution::{LocalExecutor, OutputStream};
use aros_protocol::{ExecutionStatus, Scope};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const THREAD: &str = "11111111-2222-4333-8444-555555555555";
fn owner() -> Scope {
    Scope {
        user_id: "owner".into(),
        workspace_id: "workspace".into(),
        project_id: None,
    }
}
fn setup(
    root: &Path,
    protocol: LoopProtocol,
) -> (AgentLoopStore, Arc<LocalExecutor>, Vec<LoopProfile>) {
    std::fs::create_dir(root.join("workspace")).unwrap();
    let fixture = root.join("claude-fixture.py");
    // Real subprocesses and a durable native-session fixture; no CLI/model call.
    std::fs::write(&fixture,r#"import json, pathlib, sys, time
args=sys.argv[1:]
assert '--print' in args and args[args.index('--input-format')+1]=='text',args
mode=args[args.index('--output-format')+1]
assert mode in ('stream-json','json'),args
thread='11111111-2222-4333-8444-555555555555'
if '--resume' in args:
    assert args[args.index('--resume')+1]==thread,args
with pathlib.Path('calls.jsonl').open('a') as out: out.write(json.dumps(args)+'\n')
prompt=sys.stdin.read()
if mode=='stream-json':
    assert '--verbose' in args and '--include-partial-messages' in args
    print(json.dumps({'type':'system','subtype':'init','session_id':thread}),flush=True)
if prompt=='sleep': time.sleep(60)
if prompt=='wrong': thread='aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee'
result={'type':'result','subtype':'success','is_error':prompt=='fail','session_id':thread,'result':'中文完成 '+prompt,'num_turns':1}
if prompt=='fail': result['errors']=['fixture quota rejection']
if prompt=='large-event': result={'type':'result','result':'x'*(2*1024*1024),'subtype':'success','is_error':False,'session_id':thread}
if mode=='stream-json':
    print(json.dumps({'type':'stream_event','session_id':thread,'event':{'type':'content_block_delta','delta':{'type':'text_delta','text':'中文'}}},ensure_ascii=False),flush=True)
    data=(json.dumps(result,ensure_ascii=False)+'\n').encode()
else:
    data=json.dumps(result,ensure_ascii=False,indent=2).encode()
chunk=65536 if prompt=='large-event' else 5
for start in range(0,len(data),chunk):
    sys.stdout.buffer.write(data[start:start+chunk]);sys.stdout.buffer.flush()
"#).unwrap();
    let profiles = vec![LoopProfile {
        id: "claude".into(),
        program: "/usr/bin/python3".into(),
        args: vec![fixture.to_string_lossy().into()],
        protocol,
        timeout_ms: None,
        max_output_bytes: None,
    }];
    let executor =
        Arc::new(LocalExecutor::open(root.join("workspace"), root.join("execution")).unwrap());
    let store = AgentLoopStore::open(
        root.join("control.sqlite"),
        owner(),
        executor.clone(),
        profiles.clone(),
    )
    .unwrap();
    store
        .create(
            AgentLoopSpec {
                id: "conversation".into(),
                scope: owner(),
                session_id: None,
                profile_id: "claude".into(),
                cwd: ".".into(),
            },
            "create:claude",
        )
        .unwrap();
    (store, executor, profiles)
}
fn finish(store: &AgentLoopStore, state: LoopInputState) -> LoopAttachment {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let attachment = store.advance("conversation").unwrap();
        if attachment
            .current_input
            .as_ref()
            .is_some_and(|i| i.state == state)
        {
            return attachment;
        }
        assert!(Instant::now() < deadline, "{attachment:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn stream_and_pretty_json_results_resume_the_exact_native_session_after_reopen() {
    for protocol in [LoopProtocol::ClaudeCodeStream, LoopProtocol::ClaudeCodeJson] {
        let temp = tempfile::tempdir().unwrap();
        let (store, executor, profiles) = setup(temp.path(), protocol);
        store.input("conversation", "first", "input:first").unwrap();
        let first = finish(&store, LoopInputState::Completed);
        assert_eq!(first.thread_id.as_deref(), Some(THREAD));
        drop(store);
        let store = AgentLoopStore::open(
            temp.path().join("control.sqlite"),
            owner(),
            executor,
            profiles,
        )
        .unwrap();
        let follow = store
            .input("conversation", "--a prompt, not a flag", "input:second")
            .unwrap();
        let second = finish(&store, LoopInputState::Completed);
        assert_eq!(second.thread_id.as_deref(), Some(THREAD));
        assert_ne!(
            first.current_input.unwrap().execution_id,
            follow.execution_id
        );
        assert_eq!(
            store
                .input("conversation", "--a prompt, not a flag", "input:second")
                .unwrap(),
            follow
        );
        let calls = std::fs::read_to_string(temp.path().join("workspace/calls.jsonl")).unwrap();
        assert_eq!(calls.lines().count(), 2);
        let args: Vec<String> = serde_json::from_str(calls.lines().last().unwrap()).unwrap();
        let resume = args.iter().position(|s| s == "--resume").unwrap();
        assert_eq!(args[resume + 1], THREAD);
        assert!(!args.iter().any(|arg| arg == "--a prompt, not a flag"));
        let mut output = Vec::new();
        let mut cursor = 0;
        loop {
            let page = store
                .output("conversation", &follow.id, OutputStream::Stdout, cursor, 7)
                .unwrap();
            cursor = page.next_offset;
            output.extend(page.data);
            if cursor >= page.total_bytes {
                break;
            }
        }
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("中文完成 --a prompt, not a flag"));
    }
}

#[test]
fn large_stream_and_pretty_results_keep_native_session_and_full_output() {
    for protocol in [LoopProtocol::ClaudeCodeStream, LoopProtocol::ClaudeCodeJson] {
        let temp = tempfile::tempdir().unwrap();
        let (store, executor, profiles) = setup(temp.path(), protocol);
        let input = store.input("conversation", "large-event", "large-result").unwrap();
        let first = finish(&store, LoopInputState::Completed);
        assert_eq!(first.thread_id.as_deref(), Some(THREAD));
        let middle = store.output("conversation", &input.id, OutputStream::Stdout, 1_100_000, 128).unwrap();
        assert_eq!(middle.data, vec![b'x'; 128]);
        assert!(middle.total_bytes > 2 * 1024 * 1024);
        drop(store);
        let store = AgentLoopStore::open(temp.path().join("control.sqlite"), owner(), executor, profiles).unwrap();
        store.input("conversation", "continued", "after-large-result").unwrap();
        assert_eq!(finish(&store, LoopInputState::Completed).thread_id.as_deref(), Some(THREAD));
        let calls = std::fs::read_to_string(temp.path().join("workspace/calls.jsonl")).unwrap();
        assert_eq!(calls.lines().count(), 2);
        assert!(calls.lines().last().unwrap().contains("--resume"));
    }
}

#[test]
fn native_error_and_unexpected_session_are_not_successful_turns() {
    let temp = tempfile::tempdir().unwrap();
    let (store, _, _) = setup(temp.path(), LoopProtocol::ClaudeCodeStream);
    store.input("conversation", "fail", "input:fail").unwrap();
    let rejected = finish(&store, LoopInputState::Failed);
    assert_eq!(
        rejected.execution.unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(
        rejected.current_input.unwrap().error.as_deref(),
        Some("fixture quota rejection")
    );
    // Explicit new input resumes the same conversation; the rejected input is
    // not silently retried, and a returned foreign session cannot replace it.
    store.input("conversation", "wrong", "input:wrong").unwrap();
    let wrong = finish(&store, LoopInputState::Failed);
    assert_eq!(wrong.thread_id.as_deref(), Some(THREAD));
    assert!(wrong
        .current_input
        .unwrap()
        .error
        .unwrap()
        .contains("different native thread"));
}

#[test]
fn cancel_streamed_turn_keeps_the_native_session_for_explicit_followup() {
    let temp = tempfile::tempdir().unwrap();
    let (store, executor, _) = setup(temp.path(), LoopProtocol::ClaudeCodeStream);
    let sleeping = store.input("conversation", "sleep", "input:sleep").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.advance("conversation").unwrap().thread_id.is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    store.cancel("conversation", "cancel:sleep").unwrap();
    assert_eq!(
        executor
            .wait(&sleeping.execution_id, Duration::from_secs(2))
            .unwrap()
            .status,
        ExecutionStatus::Cancelled
    );
    finish(&store, LoopInputState::Cancelled);
    store
        .input("conversation", "after cancellation", "input:follow")
        .unwrap();
    assert_eq!(
        finish(&store, LoopInputState::Completed)
            .thread_id
            .as_deref(),
        Some(THREAD)
    );
}
