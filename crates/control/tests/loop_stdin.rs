#![cfg(unix)]
use aros_control::*;
use aros_execution::LocalExecutor;
use aros_protocol::{ExecutionRequest, Scope};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn long_native_input_survives_reopen_and_resumes_without_argv_limits() {
    for protocol in [
        LoopProtocol::CodexExec,
        LoopProtocol::ClaudeCodeStream,
        LoopProtocol::ClaudeCodeJson,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let fixture = root.join("native.py");
        std::fs::write(&fixture, r#"import json,pathlib,sys
args=sys.argv[1:]
assert sum(len(arg) for arg in args)<2048,args
if 'exec' in args:
    assert args[-2:]==['--','-'],args
else:
    assert args[args.index('--input-format')+1]=='text',args
text=sys.stdin.read()
pathlib.Path('input.txt').write_text(text,encoding='utf-8')
with pathlib.Path('calls').open('a') as out:out.write('turn\n')
if 'resume' in args:assert 'native-thread' in args,args
if '--resume' in args:assert args[args.index('--resume')+1]=='native-thread',args
if 'exec' in args:
    print(json.dumps({'type':'thread.started','thread_id':'native-thread'}))
    print(json.dumps({'type':'turn.completed'}))
else:
    mode=args[args.index('--output-format')+1]
    if mode=='stream-json':print(json.dumps({'type':'system','subtype':'init','session_id':'native-thread'}))
    print(json.dumps({'type':'result','subtype':'success','is_error':False,'session_id':'native-thread'}))
"#).unwrap();
        let executor =
            Arc::new(LocalExecutor::open(root.join("workspace"), root.join("execution")).unwrap());
        let owner = Scope {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            ..Default::default()
        };
        let profile = LoopProfile {
            id: "native".into(),
            program: "/usr/bin/python3".into(),
            args: vec![fixture.to_string_lossy().into()],
            protocol,
            ..Default::default()
        };
        let open = || {
            AgentLoopStore::open(
                root.join("control.sqlite"),
                owner.clone(),
                executor.clone(),
                vec![profile.clone()],
            )
            .unwrap()
        };
        let store = open();
        store
            .create(
                AgentLoopSpec {
                    id: "research".into(),
                    scope: owner.clone(),
                    profile_id: "native".into(),
                    cwd: ".".into(),
                    ..Default::default()
                },
                "create",
            )
            .unwrap();
        let text = format!(
            "--research question\n{}",
            "中文材料 and methods\n".repeat(50_000)
        );
        let first = store.input("research", &text, "first").unwrap();
        drop(store);
        for (command, text, execution_id) in [
            ("first", text, first.execution_id),
            (
                "second",
                "--continue with the same native memory\n再次研究".repeat(1000),
                String::new(),
            ),
        ] {
            let store = open();
            let input = store.input("research", &text, command).unwrap();
            if !execution_id.is_empty() {
                assert_eq!(input.execution_id, execution_id);
            }
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let attachment = store.advance("research").unwrap();
                if attachment
                    .current_input
                    .as_ref()
                    .is_some_and(|value| value.state == LoopInputState::Completed)
                {
                    assert_eq!(attachment.thread_id.as_deref(), Some("native-thread"));
                    break;
                }
                assert!(Instant::now() < deadline, "{attachment:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
            let request: ExecutionRequest = serde_json::from_slice(
                &std::fs::read(
                    root.join("execution/executions")
                        .join(&input.execution_id)
                        .join("request.json"),
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(request.stdin.as_deref(), Some(text.as_str()));
            assert!(!request.command.iter().any(|argument| argument == &text));
            assert_eq!(
                std::fs::read_to_string(root.join("workspace/input.txt")).unwrap(),
                text
            );
            assert_eq!(store.input("research", &text, command).unwrap(), input);
        }
        assert_eq!(
            std::fs::read_to_string(root.join("workspace/calls"))
                .unwrap()
                .lines()
                .count(),
            2
        );
    }
}
