use aros_mcp::*;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/server.py")
}
fn open_registry(root: &Path) -> McpRegistry {
    McpRegistry::open(
        root.join("mcp.sqlite"),
        root,
        Arc::new(|_| Ok("fixture-secret-value".into())),
    )
    .unwrap()
}
fn config(root: &Path, era: &str) -> McpServerConfig {
    McpServerConfig {
        server_id: "fixture".into(),
        command: Some("python3".into()),
        args: vec![
            fixture().to_string_lossy().into(),
            "--state".into(),
            root.join("peer").to_string_lossy().into(),
            "--era".into(),
            era.into(),
        ],
        timeout_ms: 3000,
        ..Default::default()
    }
}
fn request(id: &str, method: &str, params: Value) -> McpRequest {
    McpRequest {
        invocation_id: id.into(),
        method: method.into(),
        params: params.as_object().unwrap().clone().into_iter().collect(),
        run_id: None,
        tool_call_id: None,
    }
}
fn calls(root: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(root.join("peer/state.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn request_scoped_stdio_releases_idle_capacity_and_keeps_pending_tasks() {
    for era in ["legacy", "modern"] {
        request_scoped_stdio(era).await;
    }
}

async fn request_scoped_stdio(era: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let root = tempfile::tempdir().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let count = starts.clone();
    let launch = personal_process_preparer();
    let registry = McpRegistry::open_with_policy(
        root.path().join("mcp.sqlite"), root.path(), Arc::new(|_| Ok("unused".into())),
        ConnectionPolicy::default(), Arc::new(move |argv, cwd, env| {
            count.fetch_add(1, Ordering::SeqCst);
            launch(argv, cwd, env)
        }),
    ).unwrap();
    let mut peer = config(root.path(), era);
    peer.args.push("--request-scope".into());
    registry.save_server(peer).unwrap();
    registry.discover("fixture").await.unwrap();
    let echo = request("first", "tools/call", json!({"name":"echo"}));
    let receipt = registry.request("fixture", echo.clone()).await.unwrap();
    assert_eq!(receipt.status, "completed");
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(registry.request("fixture", echo).await.unwrap(), receipt);
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    let task = registry.request("fixture", request("pending", "tools/call", json!({"name":"task"}))).await.unwrap();
    assert_eq!(task.status, "task");
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    registry.request("fixture", request("during-task", "tools/call", json!({"name":"echo"}))).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 3);
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(registry.poll("pending").await.unwrap().status, "completed");
    let (first, second) = tokio::join!(
        registry.request("fixture", request("parallel-first", "tools/call", json!({"name":"echo", "arguments":{"delay_seconds":0.1}}))),
        registry.request("fixture", request("parallel-second", "tools/call", json!({"name":"echo"}))),
    );
    assert_eq!(first.unwrap().status, "completed");
    assert_eq!(second.unwrap().status, "completed");
    assert_eq!(starts.load(Ordering::SeqCst), 4);
    assert!(registry.request("fixture", request("invalid", "tools/call", json!({"name":"missing"}))).await.is_err());
    registry.request("fixture", request("after-invalid", "tools/call", json!({"name":"echo"}))).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 6);
    registry.close().await;
}

#[tokio::test]
async fn previous_process_unknown_writes_do_not_pin_new_request_connections() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for legacy_record in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        let launch = personal_process_preparer();
        let prepare: ProcessPreparer = Arc::new(move |argv, cwd, env| {
            count.fetch_add(1, Ordering::SeqCst);
            launch(argv, cwd, env)
        });
        let open = || McpRegistry::open_with_policy(
            root.path().join("mcp.sqlite"), root.path(), Arc::new(|_| Ok("unused".into())),
            ConnectionPolicy::default(), prepare.clone(),
        ).unwrap();
        let registry = open();
        let mut peer = config(root.path(), "legacy");
        peer.args.push("--request-scope".into());
        registry.save_server(peer).unwrap();
        let original = request("original-write", "tools/call", json!({"name":"disconnect"}));
        let unknown = registry.request("fixture", original.clone()).await.unwrap();
        assert_eq!(unknown.status, "unknown");
        registry.close().await;
        drop(registry);
        if legacy_record {
            let db = rusqlite::Connection::open(root.path().join("mcp.sqlite")).unwrap();
            assert_eq!(db.execute(
                "UPDATE mcp_invocations SET body=json_remove(body,'$.dispatch_connection_id') WHERE id=?1",
                [&original.invocation_id],
            ).unwrap(), 1);
        }

        let reopened = open();
        let before = starts.load(Ordering::SeqCst);
        assert_eq!(reopened.request("fixture", original.clone()).await.unwrap(), unknown);
        assert_eq!(starts.load(Ordering::SeqCst), before);
        reopened.discover("fixture").await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), before + 1);
        for index in 0..2 {
            let receipt = reopened.request("fixture", request(
                &format!("new-read-{index}"), "tools/call", json!({"name":"echo"}),
            )).await.unwrap();
            assert_eq!(receipt.status, "completed");
            assert_eq!(starts.load(Ordering::SeqCst), before + 2 + index);
        }
        assert_eq!(reopened.request("fixture", original).await.unwrap(), unknown);
        assert_eq!(starts.load(Ordering::SeqCst), before + 3);
        assert_eq!(calls(root.path())["count"], 3);
        reopened.close().await;
    }
}

#[tokio::test]
async fn scoped_stdio_uses_assigned_launcher_and_preserves_invocation_replay() {
    let root = tempfile::tempdir().unwrap();
    let prepared = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = prepared.clone();
    let expected_root = root.path().to_owned();
    let prepare: ProcessPreparer = Arc::new(move |argv, cwd, env| {
        assert_eq!(cwd, expected_root);
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(cwd).env_clear().envs(env);
        Ok(aros_execution::PreparedStdio::direct(command))
    });
    let registry = McpRegistry::open_with_policy(
        root.path().join("mcp.sqlite"), root.path(), Arc::new(|_| Err(McpError::Configuration("unassigned credential".into()))),
        ConnectionPolicy { ambient_credentials: false, ..Default::default() }, prepare,
    ).unwrap();
    registry.save_server(config(root.path(), "modern")).unwrap();
    let (first_catalog, second_catalog) = tokio::join!(
        registry.discover("fixture"), registry.discover("fixture")
    );
    assert_eq!(first_catalog.unwrap(), second_catalog.unwrap());
    assert_eq!(prepared.load(std::sync::atomic::Ordering::SeqCst), 1);
    let input = request("scoped-echo", "tools/call", json!({"name":"echo","arguments":{"value":"scoped"}}));
    let first = registry.request("fixture", input.clone()).await.unwrap();
    let replay = registry.request("fixture", input).await.unwrap();
    assert_eq!(first, replay);
    registry.discover("fixture").await.unwrap();
    assert_eq!(prepared.load(std::sync::atomic::Ordering::SeqCst), 2);
    registry.close().await;

    let denied = McpRegistry::open_with_policy(
        root.path().join("denied.sqlite"), root.path(), Arc::new(|_| Ok("unused".into())),
        ConnectionPolicy::default(), Arc::new(|_, _, _| Err(McpError::Configuration("assigned execution backend unavailable".into()))),
    ).unwrap();
    denied.save_server(config(root.path(), "modern")).unwrap();
    assert!(denied.discover("fixture").await.unwrap_err().to_string().contains("assigned execution backend unavailable"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires existing Docker/ubuntu:24.04, AROS_TEST_PYTHON and AROS_EXECUTION_SUPERVISOR"]
async fn container_stdio_connects_through_execution_and_preserves_invocation_replay() {
    use aros_execution::{
        BackendConfig, ExecutionPolicy, ExecutorOptions, FilesystemPolicy, LocalExecutor,
        ProcessNetwork,
    };
    use fs2::FileExt;
    use std::{fs, time::Instant};

    struct Cleanup(LocalExecutor);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Ok(page) = self.0.list(None, 10, None) {
                for receipt in page.receipts {
                    let _ = self.0.cancel(&receipt.execution_id);
                }
            }
            let owner = self.0.identity().unwrap();
            if let Ok(output) = Command::new("docker")
                .args(["ps", "-aq", "--filter", &format!("label=aros.owner={}", owner.trim())])
                .output()
            {
                for id in String::from_utf8_lossy(&output.stdout).lines() {
                    let _ = Command::new("docker").args(["rm", "-f", id]).output();
                }
            }
        }
    }

    let root = tempfile::tempdir().unwrap();
    let python = PathBuf::from(std::env::var_os("AROS_TEST_PYTHON").unwrap());
    let mut linked = python.clone();
    while fs::symlink_metadata(&linked).unwrap().is_symlink() {
        let target = fs::read_link(&linked).unwrap();
        linked = if target.is_absolute() { target } else { linked.parent().unwrap().join(target) };
    }
    let executor = LocalExecutor::open_with_options(
        root.path().join("workspace"), root.path().join("execution"),
        ExecutorOptions {
            policy: ExecutionPolicy {
                default_backend: "research".into(),
                allowed_backends: Some(vec!["research".into()]),
                filesystem: FilesystemPolicy::Restricted {
                    read_only: vec![
                        fixture(),
                        python.parent().unwrap().parent().unwrap().to_owned(),
                        linked.parent().unwrap().parent().unwrap().to_owned(),
                        python.canonicalize().unwrap().parent().unwrap().parent().unwrap().to_owned(),
                    ],
                    read_write: vec![],
                },
                network: ProcessNetwork::Isolated,
                ..Default::default()
            },
            background_supervisor: Some(std::env::var_os("AROS_EXECUTION_SUPERVISOR").unwrap().into()),
            backends: vec![BackendConfig::Container {
                backend_id: "research".into(), image: "ubuntu:24.04".into(), network: None,
                engine: "docker".into(), endpoint: "unix:///var/run/docker.sock".into(), max_concurrent: 1,
            }],
            ..Default::default()
        },
    ).unwrap();
    let _cleanup = Cleanup(executor.clone());
    let child_executor = executor.clone();
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = launches.clone();
    let prepare: ProcessPreparer = Arc::new(move |argv, cwd, env| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        child_executor.prepare_stdio(argv, cwd, env)
            .map_err(|error| McpError::Configuration(error.to_string()))
    });
    let open = || McpRegistry::open_with_policy(
        root.path().join("mcp.sqlite"), executor.workspace().root(),
        Arc::new(|_| Ok("container-fixture-secret".into())),
        ConnectionPolicy { ambient_credentials: false, ..Default::default() }, prepare.clone(),
    ).unwrap();
    let registry = open();
    let mut peer = config(executor.workspace().root(), "modern");
    peer.command = Some(python.to_string_lossy().into_owned());
    peer.args.insert(0, "-I".into());
    peer.timeout_ms = 15_000;
    peer.env_refs.insert("FIXTURE_SECRET".into(), McpSecretRef {
        reference: "connection:fixture".into(), prefix: String::new(),
    });
    for id in ["fixture", "library", "data"] {
        peer.server_id = id.into();
        registry.save_server(peer.clone()).unwrap();
        let discovered = registry.discover(id).await.unwrap();
        assert_eq!(discovered.tools.len(), 6);
        assert!(registry.cached_discovery(id).unwrap().is_some());
    }
    let input = request("container-echo", "tools/call", json!({
        "name":"echo", "arguments":{"region":"研究容器"}
    }));
    let first = registry.request("fixture", input.clone()).await.unwrap();
    assert_eq!(first.result.as_ref().unwrap()["structuredContent"]["region"], "研究容器");
    assert_eq!(first.result.as_ref().unwrap()["content"][0]["text"], "[redacted]");
    assert_eq!(registry.request("fixture", input.clone()).await.unwrap(), first);
    assert_eq!(calls(executor.workspace().root())["count"], 1);
    let task = registry.request("fixture", request("container-task", "tools/call", json!({
        "name":"task", "arguments":{}
    }))).await.unwrap();
    assert!(task.task_id.is_some());
    registry.discover("fixture").await.unwrap();
    let completed = poll(&registry, "container-task").await;
    assert_eq!(completed.status, "completed");
    assert_eq!(calls(executor.workspace().root())["count"], 2);
    let receipts = executor.list(None, 10, None).unwrap().receipts;
    assert_eq!(receipts.len(), 4);
    let active: Vec<_> = receipts.iter().filter(|receipt| !receipt.status.is_terminal()).collect();
    assert_eq!(active.len(), 1);
    let receipt = active[0];
    assert_eq!(receipt.backend_id.as_deref(), Some("research"));
    assert!(receipt.backend_execution_id.is_some());
    assert!(receipt.stdout.is_none() && receipt.stderr.is_none());
    registry.close().await;
    let started = Instant::now();
    let owner = fs::OpenOptions::new().read(true).write(true)
        .open(root.path().join("execution/executions").join(&receipt.execution_id).join("owner.lock")).unwrap();
    loop {
        if executor.receipt(&receipt.execution_id).unwrap().unwrap().status.is_terminal()
            && owner.try_lock_exclusive().is_ok()
        {
            FileExt::unlock(&owner).unwrap();
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(15));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(registry);
    let reopened = open();
    assert_eq!(reopened.request("fixture", input).await.unwrap(), first);
    assert_eq!(reopened.poll("container-task").await.unwrap(), completed);
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert_eq!(calls(executor.workspace().root())["count"], 2);
    reopened.close().await;
}

async fn poll(registry: &McpRegistry, id: &str) -> McpReceipt {
    tokio::time::sleep(Duration::from_millis(110)).await;
    registry.poll(id).await.unwrap()
}

#[cfg(windows)]
#[tokio::test]
async fn windows_stdio_services_connect_without_a_console() {
    let peer = r#"
import ctypes, json, sys
from ctypes import wintypes
console = ctypes.windll.kernel32.GetConsoleWindow
console.restype = wintypes.HWND
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    if method == 'initialize':
        result = {'protocolVersion': request['params']['protocolVersion'], 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'console-probe', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'console', 'inputSchema': {'type': 'object'}}]}
    elif method == 'tools/call':
        result = {'content': [{'type': 'text', 'text': json.dumps({'has_console': bool(console())})}]}
    else:
        print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'error': {'code': -32601, 'message': 'Method not found'}}), flush=True)
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#;
    for nested in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let registry = open_registry(root.path());
        let args = if nested {
            // The official IOP connector forwards stdio with subprocess.call.
            vec!["-u".into(), "-c".into(),
                "import subprocess, sys; sys.exit(subprocess.call([sys.executable, '-u', '-c', sys.argv[1]]))".into(), peer.into()]
        } else {
            vec!["-u".into(), "-c".into(), peer.into()]
        };
        registry.save_server(McpServerConfig {
            server_id: "console-probe".into(),
            command: Some(std::env::var("AROS_TEST_PYTHON").unwrap_or_else(|_| "python".into())),
            args, timeout_ms: 10_000,
            ..Default::default()
        }).unwrap();
        let discovery = registry.discover("console-probe").await.unwrap();
        assert_eq!(discovery.tools.len(), 1);
        let response = registry.request("console-probe", request(
            "console-observation", "tools/call", json!({"name":"console","arguments":{}})
        )).await.unwrap();
        let observed: Value = serde_json::from_str(response.result.as_ref().unwrap()["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(observed["has_console"], false, "nested connector: {nested}");
    }
}

#[tokio::test]
async fn stdio_both_eras_discover_media_and_durable_no_replay() {
    for era in ["modern", "legacy"] {
        let root = tempfile::tempdir().unwrap();
        let registry = open_registry(root.path());
        let mut config = config(root.path(), era);
        config.env_refs.insert(
            "FIXTURE_SECRET".into(),
            McpSecretRef {
                reference: "connection:fixture".into(),
                prefix: String::new(),
            },
        );
        registry.save_server(config).unwrap();
        let discovery = registry.discover("fixture").await.unwrap();
        assert_eq!(discovery.tools.len(), 6);
        assert_eq!(discovery.resources.len(), 1);
        assert_eq!(discovery.resource_templates.len(), 1);
        assert_eq!(discovery.prompts.len(), 1);
        assert_eq!(discovery.registered_tools.len(), 6);
        let result = registry
            .request(
                "fixture",
                request(
                    "echo",
                    "tools/call",
                    json!({"name":"echo","arguments":{"region":"研究"}}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            result.result.as_ref().unwrap()["content"][0]["text"],
            "[redacted]"
        );
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("fixture-secret-value"));
        registry
            .request(
                "fixture",
                request(
                    "echo",
                    "tools/call",
                    json!({"name":"echo","arguments":{"region":"研究"}}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(calls(root.path())["count"], 1);
        let media = registry
            .request(
                "fixture",
                request("media", "tools/call", json!({"name":"media"})),
            )
            .await
            .unwrap();
        let projected = tool_result(&media, "tool-1").unwrap();
        assert!(projected
            .content
            .iter()
            .any(|block| matches!(block, aros_protocol::ContentBlock::Image { .. })));
        assert_eq!(
            media.result.unwrap()["_meta"]["retained"],
            "native metadata"
        );
        let resource = registry
            .request(
                "fixture",
                request(
                    "resource",
                    "resources/read",
                    json!({"uri":"fixture://paper"}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            resource.result.unwrap()["contents"][0]["text"],
            "Research resource"
        );
        let prompt = registry
            .request(
                "fixture",
                request(
                    "prompt",
                    "prompts/get",
                    json!({"name":"investigate","arguments":{"topic":"continuity"}}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(
            prompt.result.unwrap()["messages"][0]["content"]["text"],
            "Investigate continuity"
        );
        let task = registry
            .request(
                "fixture",
                request("task", "tools/call", json!({"name":"task"})),
            )
            .await
            .unwrap();
        assert_eq!(task.status, "task");
        drop(registry);
        let registry = open_registry(root.path());
        let completed = poll(&registry, "task").await;
        assert_eq!(completed.status, "completed");
        assert_eq!(calls(root.path())["count"], 3);
        assert_eq!(
            completed.result.unwrap()["content"][0]["text"],
            "durable task done"
        );
        let unknown = registry
            .request(
                "fixture",
                request("lost", "tools/call", json!({"name":"disconnect"})),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status, "unknown");
        drop(registry);
        let registry = open_registry(root.path());
        let again = registry
            .request(
                "fixture",
                request("lost", "tools/call", json!({"name":"disconnect"})),
            )
            .await
            .unwrap();
        assert_eq!(again.status, "unknown");
        assert_eq!(calls(root.path())["count"], 4);
    }
}

#[tokio::test]
async fn known_terminal_task_returns_its_outcome_when_result_transport_stays_unavailable() {
    let root = tempfile::tempdir().unwrap();
    let registry = open_registry(root.path());
    registry.save_server(config(root.path(), "legacy")).unwrap();
    let input = request("retained-result", "tools/call", json!({
        "name":"task", "arguments":{"terminal_status":"completed","lose_result":true}
    }));
    let initial = registry.request("fixture", input.clone()).await.unwrap();
    for _ in 0..2 {
        let completed = tokio::time::timeout(Duration::from_secs(5), poll(&registry, "retained-result"))
            .await.unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.task_id, initial.task_id);
        assert_eq!(completed.task.as_ref().unwrap()["status"], "completed");
        assert!(completed.result.is_none());
        assert!(completed.error.as_ref().unwrap().retryable);
        let returned = tool_result(&completed, "original-call").unwrap();
        assert!(returned.is_error);
        assert_eq!(returned.tool_call_id, "original-call");
        assert_eq!(registry.request("fixture", input.clone()).await.unwrap(), completed);
        assert_eq!(calls(root.path())["count"], 1);
    }
    registry.close().await;
    drop(registry);

    let mut state = calls(root.path());
    state["tasks"][initial.task_id.as_ref().unwrap()]["lose_result"] = json!(false);
    std::fs::write(root.path().join("peer/state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    let reopened = open_registry(root.path());
    let completed = poll(&reopened, "retained-result").await;
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.task_id, initial.task_id);
    assert!(completed.error.is_none());
    assert_eq!(completed.result.as_ref().unwrap()["content"][0]["text"], "durable task done");
    assert_eq!(calls(root.path())["count"], 1);
    reopened.close().await;
}

#[tokio::test]
async fn legacy_terminal_results_survive_disconnect_restart_and_original_call_replay() {
    for status in ["completed", "failed", "cancelled"] {
        let root = tempfile::tempdir().unwrap();
        let registry = open_registry(root.path());
        registry.save_server(config(root.path(), "legacy")).unwrap();
        let input = request("prepare", "tools/call", json!({
            "name":"task", "arguments":{"terminal_status":status,"lose_result_once":true}
        }));
        let initial = registry.request("fixture", input.clone()).await.unwrap();
        let pending = if status == "cancelled" {
            registry.cancel("prepare").await.unwrap()
        } else {
            poll(&registry, "prepare").await
        };
        assert_eq!(pending.status, status);
        assert_eq!(pending.task.as_ref().unwrap()["status"], status);
        assert!(pending.error.as_ref().unwrap().retryable);
        registry.close().await;
        drop(registry);

        let reopened = open_registry(root.path());
        let completed = poll(&reopened, "prepare").await;
        assert_eq!(completed.status, status);
        assert_eq!(completed.task_id, initial.task_id);
        assert_eq!(completed.cancel_acknowledged, status == "cancelled");
        assert_eq!(completed.result.as_ref().unwrap()["structuredContent"]["ready"], json!(["retained-method"]));
        assert_eq!(completed.result.as_ref().unwrap()["structuredContent"]["pending"], json!(["compiler"]));
        assert_eq!(completed.result.as_ref().unwrap()["isError"], status != "completed");
        assert!(completed.error.is_none());
        assert_eq!(reopened.request("fixture", input).await.unwrap(), completed);
        assert_eq!(calls(root.path())["count"], 1);
        let records = std::fs::read_to_string(root.path().join("peer/requests.jsonl")).unwrap();
        let methods: Vec<String> = records.lines().map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["method"].as_str().unwrap().to_owned()
        }).collect();
        assert_eq!(methods.iter().filter(|method| *method == "tasks/result").count(), 2);
        assert_eq!(methods.iter().filter(|method| *method == "tasks/cancel").count(), usize::from(status == "cancelled"));
        reopened.close().await;
    }

    let root = tempfile::tempdir().unwrap();
    let registry = open_registry(root.path());
    registry.save_server(config(root.path(), "legacy")).unwrap();
    registry.request("fixture", request("rpc-failure", "tools/call", json!({
        "name":"task", "arguments":{"terminal_status":"failed","result_error":true}
    }))).await.unwrap();
    let failed = poll(&registry, "rpc-failure").await;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.error.as_ref().unwrap().code, "mcp_rpc_error");
    assert!(failed.error.as_ref().unwrap().message.contains("Preparation unavailable"));
    let before = std::fs::read(root.path().join("peer/requests.jsonl")).unwrap();
    assert_eq!(poll(&registry, "rpc-failure").await, failed);
    assert_eq!(std::fs::read(root.path().join("peer/requests.jsonl")).unwrap(), before);
    registry.close().await;
}

#[tokio::test]
async fn modern_input_and_cancel_are_durable_one_attempt() {
    let root = tempfile::tempdir().unwrap();
    let registry = open_registry(root.path());
    registry.save_server(config(root.path(), "modern")).unwrap();
    let input = registry
        .request(
            "fixture",
            request("input", "tools/call", json!({"name":"input"})),
        )
        .await
        .unwrap();
    assert_eq!(input.status, "input_required");
    let answer = McpTaskInput {
        input_responses: json!({"answer":{"action":"accept","content":{}}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
    };
    registry
        .submit_inputs("input", answer.clone())
        .await
        .unwrap();
    assert!(registry.submit_inputs("input", answer).await.is_err());
    assert_eq!(poll(&registry, "input").await.status, "completed");
    registry
        .request(
            "fixture",
            request("cancel", "tools/call", json!({"name":"task"})),
        )
        .await
        .unwrap();
    let cancelled = registry.cancel("cancel").await.unwrap();
    assert!(cancelled.cancel_acknowledged);
    registry.cancel("cancel").await.unwrap();
    assert_eq!(poll(&registry, "cancel").await.status, "cancelled");
    let records = std::fs::read_to_string(root.path().join("peer/requests.jsonl")).unwrap();
    assert_eq!(
        records
            .lines()
            .filter(|line| line.contains("\"method\": \"tasks/cancel\""))
            .count(),
        1
    );
    let pending = registry
        .request(
            "fixture",
            request("mrtr", "tools/call", json!({"name":"mrtr"})),
        )
        .await
        .unwrap();
    assert_eq!(pending.status, "input_required");
    let done = registry
        .submit_inputs(
            "mrtr",
            McpTaskInput {
                input_responses: json!({"answer":{"action":"accept","content":{}}})
                    .as_object()
                    .unwrap()
                    .clone()
                    .into_iter()
                    .collect(),
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(done.result.unwrap()["content"][0]["text"], "answered");
    registry
        .request(
            "fixture",
            request("disable", "tools/call", json!({"name":"task"})),
        )
        .await
        .unwrap();
    let mut disabled = config(root.path(), "modern");
    disabled.enabled = false;
    registry.save_server(disabled).unwrap();
    assert!(registry
        .request(
            "fixture",
            request("new-disabled", "tools/call", json!({"name":"echo"}))
        )
        .await
        .is_err());
    assert!(
        registry
            .cancel("disable")
            .await
            .unwrap()
            .cancel_acknowledged
    );
    assert_eq!(poll(&registry, "disable").await.status, "cancelled");
}

struct HttpPeer {
    child: Child,
    url: String,
}
impl Drop for HttpPeer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn http_peer(root: &Path, era: &str) -> HttpPeer {
    let mut child = Command::new("python3")
        .arg(fixture())
        .arg("--state")
        .arg(root.join("peer"))
        .args(["--era", era, "--http"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut url = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    assert!(url.starts_with("http://"));
    HttpPeer {
        child,
        url: url.trim().into(),
    }
}
#[tokio::test]
async fn http_static_headers_and_credential_references_share_transport() {
    let root = tempfile::tempdir().unwrap();
    let peer = http_peer(root.path(), "modern");
    let registry = open_registry(root.path());
    let original = McpServerConfig {
        server_id: "fixture".into(),
        transport: "streamable_http".into(),
        url: Some(peer.url.clone()),
        timeout_ms: 3000,
        ..Default::default()
    };
    let retained = serde_json::to_value(&original).unwrap();
    assert!(retained.get("static_headers").is_none());
    let reopened: McpServerConfig = serde_json::from_value(retained.clone()).unwrap();
    assert_eq!(serde_json::to_value(reopened).unwrap(), retained);

    let mut config = original;
    config.static_headers = Some([("X-Region".into(), "us-east-1".into())].into());
    config.headers.insert("Authorization".into(), McpSecretRef {
        reference: "connection:fixture".into(), prefix: "Bearer ".into(),
    });
    for (name, value) in [("MCP-Protocol-Version", "custom"), ("X-Region", "bad\r\nheader"),
                          ("authorization", "duplicate"), ("x-region", "duplicate")] {
        let mut invalid = config.clone();
        invalid.static_headers.as_mut().unwrap().insert(name.into(), value.into());
        assert!(registry.save_server(invalid).is_err(), "accepted invalid header {name}");
    }
    let mut oauth_conflict = config.clone();
    oauth_conflict.headers.clear();
    oauth_conflict.static_headers.as_mut().unwrap().insert("Authorization".into(), "literal".into());
    oauth_conflict.oauth = Some(Default::default());
    assert!(registry.save_server(oauth_conflict).is_err());
    registry.save_server(config).unwrap();
    registry.discover("fixture").await.unwrap();
    let echo = registry.request("fixture", request("headers", "tools/call",
        json!({"name":"echo","arguments":{"region":"us-east-1"}}))).await.unwrap();
    assert_eq!(echo.status, "completed");
    assert!(!serde_json::to_string(&echo).unwrap().contains("fixture-secret-value"));
    let records = std::fs::read_to_string(root.path().join("peer/requests.jsonl")).unwrap();
    let call: Value = records.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|record| record["method"] == "tools/call").unwrap();
    let headers = call["headers"].as_object().unwrap();
    let header = |name: &str| headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).unwrap().1;
    assert_eq!(header("X-Region"), "us-east-1");
    assert_eq!(header("Authorization"), "Bearer fixture-secret-value");
    assert_eq!(calls(root.path())["count"], 1);
}

#[tokio::test]
async fn http_json_sse_metadata_legacy_session_and_resume() {
    for era in ["modern", "legacy"] {
        let root = tempfile::tempdir().unwrap();
        let peer = http_peer(root.path(), era);
        let registry = open_registry(root.path());
        registry
            .save_server(McpServerConfig {
                server_id: "fixture".into(),
                transport: "streamable_http".into(),
                url: Some(peer.url.clone()),
                timeout_ms: 3000,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(registry.discover("fixture").await.unwrap().tools.len(), 6);
        let echo = registry
            .request(
                "fixture",
                request(
                    "echo",
                    "tools/call",
                    json!({"name":"echo","arguments":{"region":"研究"}}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(echo.status, "completed", "{echo:?}");
        registry
            .request(
                "fixture",
                request("task", "tools/call", json!({"name":"task"})),
            )
            .await
            .unwrap();
        drop(registry);
        let registry = open_registry(root.path());
        assert_eq!(poll(&registry, "task").await.status, "completed");
        assert_eq!(calls(root.path())["count"], 2);
    }
}


#[tokio::test]
async fn purge_run_calls_waits_for_remote_terminal_and_preserves_shared_service() {
    for era in ["modern", "legacy"] {
        let root = tempfile::tempdir().unwrap();
        let registry = open_registry(root.path());
        registry.save_server(config(root.path(), era)).unwrap();
        let mut deleted = request(
            "purge-completed",
            "tools/call",
            json!({"name":"echo","arguments":{"region":"private-body"}}),
        );
        deleted.run_id = Some("removed-run".into());
        registry.request("fixture", deleted.clone()).await.unwrap();
        let mut task = request("purge-task", "tools/call", json!({"name":"task"}));
        task.run_id = deleted.run_id.clone();
        let active = registry.request("fixture", task).await.unwrap();
        let mut keep = request("keep", "tools/call", json!({"name":"echo"}));
        keep.run_id = Some("other-run".into());
        registry.request("fixture", keep).await.unwrap();
        let runs = vec!["removed-run".into()];
        assert_eq!(
            registry.pending_run_invocations(&runs).unwrap(),
            vec!["purge-task"]
        );
        assert!(!registry.receipt("purge-task").unwrap().cancel_requested);
        registry.freeze_run_purge(&runs).unwrap();
        assert_eq!(
            registry.purge_run_invocations(&runs).unwrap(),
            vec!["purge-task"]
        );
        registry.advance_run_purge(&runs).await.unwrap();
        tokio::time::sleep(Duration::from_millis(110)).await;
        registry.advance_run_purge(&runs).await.unwrap();
        assert!(registry.purge_run_invocations(&runs).unwrap().is_empty());
        assert!(registry.receipt("purge-completed").is_err());
        assert!(registry.receipt("purge-task").is_err());
        assert!(registry.receipt("keep").is_ok());
        assert_eq!(registry.servers().unwrap().len(), 1);
        assert_eq!(calls(root.path())["count"], 3);
        assert_eq!(
            calls(root.path())["tasks"][active.task_id.unwrap()]["status"],
            "cancelled"
        );
        drop(registry);
        let registry = open_registry(root.path());
        assert!(registry.request("fixture", deleted.clone()).await.is_err());
        deleted.invocation_id = "late-call".into();
        assert!(registry.request("fixture", deleted.clone()).await.is_err());
        deleted.invocation_id = "purge-completed".into();
        deleted.run_id = None;
        assert!(registry.request("fixture", deleted).await.is_err());
        assert_eq!(calls(root.path())["count"], 3);
    }
}

#[tokio::test]
async fn purge_keeps_unknown_remote_outcome_without_retrying_original_call() {
    let root = tempfile::tempdir().unwrap();
    let registry = open_registry(root.path());
    registry.save_server(config(root.path(), "modern")).unwrap();
    let mut call = request(
        "unresolved-purge",
        "tools/call",
        json!({"name":"disconnect"}),
    );
    call.run_id = Some("run".into());
    let original = registry.request("fixture", call).await.unwrap();
    assert_eq!(original.status, "unknown");
    let runs = vec!["run".into()];
    registry.freeze_run_purge(&runs).unwrap();
    assert!(registry.advance_run_purge(&runs).await.is_err());
    assert_eq!(
        registry.purge_run_invocations(&runs).unwrap(),
        vec!["unresolved-purge"]
    );
    assert_eq!(registry.receipt("unresolved-purge").unwrap(), original);
    assert_eq!(calls(root.path())["count"], 1);
}
