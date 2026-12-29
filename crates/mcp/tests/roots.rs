use aros_mcp::*;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::Duration,
};

fn python() -> String {
    std::env::var("AROS_TEST_PYTHON")
        .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into())
}
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/roots_server.py")
}
fn registry(state: &Path, workspace: &Path) -> McpRegistry {
    McpRegistry::open(
        state.join("mcp.sqlite"),
        workspace,
        Arc::new(|_| panic!("no credentials")),
    )
    .unwrap()
}
fn request(id: &str, name: &str) -> McpRequest {
    McpRequest {
        invocation_id: id.into(),
        method: "tools/call".into(),
        params: json!({"name":name,"arguments":{}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        run_id: Some("original-run".into()),
        tool_call_id: Some(id.into()),
    }
}
fn config(state: &Path, era: &str) -> McpServerConfig {
    McpServerConfig {
        server_id: "roots".into(),
        command: Some(python()),
        args: vec![
            fixture().to_string_lossy().into(),
            "--state".into(),
            state.to_string_lossy().into(),
            "--era".into(),
            era.into(),
        ],
        protocol_version: Some(
            if era == "legacy" {
                "2025-11-25"
            } else {
                "2026-07-28"
            }
            .into(),
        ),
        timeout_ms: 3000,
        ..Default::default()
    }
}
struct HttpPeer(Child, String);
impl Drop for HttpPeer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn http(state: &Path, era: &str) -> HttpPeer {
    let mut child = Command::new(python())
        .args([
            fixture().as_os_str(),
            "--state".as_ref(),
            state.as_os_str(),
            "--era".as_ref(),
            era.as_ref(),
            "--http".as_ref(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut url = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    assert!(url.starts_with("http://"));
    HttpPeer(child, url.trim().into())
}
fn http_config(peer: &HttpPeer, era: &str) -> McpServerConfig {
    McpServerConfig {
        server_id: "roots".into(),
        transport: "streamable_http".into(),
        url: Some(peer.1.clone()),
        protocol_version: Some(
            if era == "legacy" {
                "2025-11-25"
            } else {
                "2026-07-28"
            }
            .into(),
        ),
        timeout_ms: 3000,
        ..Default::default()
    }
}
fn records(state: &Path) -> Vec<Value> {
    std::fs::read_to_string(state.join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn assert_roots(receipt: &McpReceipt, workspace: &Path) {
    assert_eq!(receipt.status, "completed", "{receipt:?}");
    assert_eq!(receipt.run_id.as_deref(), Some("original-run"));
    assert_eq!(
        receipt.result.as_ref().unwrap()["structuredContent"],
        json!({"roots":[{
            "uri":reqwest::Url::from_directory_path(workspace.canonicalize().unwrap()).unwrap().as_str(),
            "name":"Research workspace"
        }]})
    );
}

#[tokio::test]
async fn callbacks_and_mrtr_finish_concurrent_tools_on_the_bound_workspace() {
    for era in ["legacy", "modern"] {
        for use_http in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let workspace = temp.path().join("研究 # %");
            std::fs::create_dir(&workspace).unwrap();
            let state = temp.path().join("peer");
            let peer = use_http.then(|| http(&state, era));
            let registry = registry(temp.path(), &workspace);
            registry
                .save_server(
                    peer.as_ref()
                        .map(|peer| http_config(peer, era))
                        .unwrap_or_else(|| config(&state, era)),
                )
                .unwrap();
            let (first, second) = tokio::join!(
                registry.request("roots", request("first", "roots")),
                registry.request("roots", request("second", "roots")),
            );
            assert_roots(&first.unwrap(), &workspace);
            assert_roots(&second.unwrap(), &workspace);
            let mut resource = request("resource", "unused");
            resource.method = "resources/read".into();
            resource.params = json!({"uri":"fixture://roots"})
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .collect();
            assert_roots(
                &registry.request("roots", resource).await.unwrap(),
                &workspace,
            );
            registry.close().await;
            let messages = records(&state);
            let negotiation = messages
                .iter()
                .find(|r| {
                    r["message"]["method"]
                        == if era == "legacy" {
                            "initialize"
                        } else {
                            "server/discover"
                        }
                })
                .unwrap();
            let capabilities = if era == "legacy" {
                &negotiation["message"]["params"]["capabilities"]
            } else {
                &negotiation["message"]["params"]["_meta"]
                    ["io.modelcontextprotocol/clientCapabilities"]
            };
            assert!(capabilities.get("roots").is_some());
            assert!(capabilities.get("sampling").is_none());
            if era == "legacy" {
                assert_eq!(capabilities["roots"]["listChanged"], true);
                assert_eq!(
                    messages
                        .iter()
                        .filter(|r| r["message"]["method"] == "initialize")
                        .count(),
                    1
                );
                assert_eq!(
                    messages
                        .iter()
                        .filter(|r| r["message"]["result"]["roots"].is_array())
                        .count(),
                    3
                );
                assert_eq!(
                    messages
                        .iter()
                        .filter(|r| r["message"]["error"]["code"] == -32601)
                        .count(),
                    3
                );
            } else {
                let continuation = messages
                    .iter()
                    .find(|r| r["message"]["params"].get("inputResponses").is_some())
                    .unwrap();
                assert_eq!(
                    continuation["message"]["params"]["requestState"],
                    "opaque roots state / 研究 # %"
                );
                assert!(messages
                    .iter()
                    .filter(|r| r["message"]["method"] == "tools/call")
                    .all(|r| r["message"]["params"]["_meta"]
                        ["io.modelcontextprotocol/clientCapabilities"]
                        .get("roots")
                        .is_some()));
            }
        }
    }
}

#[tokio::test]
async fn task_roots_resume_the_original_invocation_without_another_tool_call() {
    for era in ["legacy", "modern"] {
        for use_http in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("peer");
            let peer = use_http.then(|| http(&state, era));
            let first = registry(temp.path(), temp.path());
            first
                .save_server(
                    peer.as_ref()
                        .map(|peer| http_config(peer, era))
                        .unwrap_or_else(|| config(&state, era)),
                )
                .unwrap();
            let mut call = request("task", "roots_task");
            call.params
                .insert("arguments".into(), json!({"delay_inputs":true}));
            let pending = first.request("roots", call).await.unwrap();
            assert_eq!(pending.status, "task");
            first.close().await;
            drop(first);
            let resumed = registry(temp.path(), temp.path());
            tokio::time::sleep(Duration::from_millis(110)).await;
            let mut done = resumed.poll("task").await.unwrap();
            if era == "modern" {
                assert_eq!(
                    done.status, "task",
                    "already-sent roots must not wait for human input"
                );
                tokio::time::sleep(Duration::from_millis(110)).await;
                done = resumed.poll("task").await.unwrap();
            }
            assert_roots(&done, temp.path());
            assert_eq!(done.invocation_id, pending.invocation_id);
            assert_eq!(done.task_id, pending.task_id);
            assert_eq!(done.tool_call_id, pending.tool_call_id);
            assert_roots(&resumed.poll("task").await.unwrap(), temp.path());
            assert_eq!(
                records(&state)
                    .iter()
                    .filter(|r| r["message"]["method"] == "tools/call")
                    .count(),
                1
            );
            if era == "modern" {
                assert_eq!(
                    records(&state)
                        .iter()
                        .filter(|r| r["message"]["method"] == "tasks/update")
                        .count(),
                    1
                );
            }
        }
    }
}

#[tokio::test]
async fn legacy_http_relocation_retains_session_and_only_notifies_negotiated_roots() {
    for legacy_row in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("before");
        std::fs::create_dir(&workspace).unwrap();
        let moved = temp.path().join("after");
        let state = temp.path().join("peer");
        let peer = http(&state, "legacy");
        let first = registry(temp.path(), &workspace);
        first.save_server(http_config(&peer, "legacy")).unwrap();
        let pending = first
            .request("roots", request("task", "roots_task"))
            .await
            .unwrap();
        assert_eq!(pending.status, "task");
        drop(first);
        if legacy_row {
            let db = rusqlite::Connection::open(temp.path().join("mcp.sqlite")).unwrap();
            let body: String = db
                .query_row("SELECT body FROM mcp_sessions", [], |r| r.get(0))
                .unwrap();
            let body: Value = serde_json::from_str(&body).unwrap();
            db.execute(
                "UPDATE mcp_sessions SET body=?1",
                [json!([
                    body["version"],
                    body["id"],
                    body["info"],
                    body["capabilities"]
                ])
                .to_string()],
            )
            .unwrap();
        }
        std::fs::rename(&workspace, &moved).unwrap();
        let resumed = registry(temp.path(), &moved);
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert_roots(&resumed.poll("task").await.unwrap(), &moved);
        drop(resumed);
        let resumed = registry(temp.path(), &moved);
        assert_roots(
            &resumed
                .request("roots", request("new", "roots"))
                .await
                .unwrap(),
            &moved,
        );
        let records = records(&state);
        assert_eq!(
            records
                .iter()
                .filter(|r| r["message"]["method"] == "initialize")
                .count(),
            1
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| r["message"]["method"] == "notifications/roots/list_changed")
                .count(),
            usize::from(!legacy_row)
        );
        assert_eq!(
            records
                .iter()
                .filter(|r| r["message"]["method"] == "tools/call"
                    && r["message"]["params"]["name"] == "roots_task")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn mixed_mrtr_waits_for_real_input_and_runtime_overrides_supplied_roots() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("peer");
    let first = registry(temp.path(), temp.path());
    first.save_server(config(&state, "modern")).unwrap();
    let waiting = first
        .request("roots", request("mixed", "roots_mixed"))
        .await
        .unwrap();
    assert_eq!(waiting.status, "input_required");
    assert_eq!(
        records(&state)
            .iter()
            .filter(|r| r["message"]["method"] == "tools/call")
            .count(),
        1
    );
    first.close().await;
    drop(first);
    let resumed = registry(temp.path(), temp.path());
    let done = resumed
        .submit_inputs(
            "mixed",
            McpTaskInput {
                input_responses: json!({
                    "answer":{"action":"accept","content":{}},
                    "workspace":{"roots":[{"uri":"file:///unrelated-host-root"}]}
                })
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .collect(),
            },
        )
        .await
        .unwrap();
    assert_roots(&done, temp.path());
    assert_eq!(
        records(&state)
            .iter()
            .filter(|r| r["message"]["method"] == "tools/call")
            .count(),
        2
    );
}

#[tokio::test]
async fn disconnected_roots_continuation_is_not_replayed() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("peer");
    let first = registry(temp.path(), temp.path());
    first.save_server(config(&state, "modern")).unwrap();
    let uncertain = first
        .request("roots", request("lost", "roots_disconnect"))
        .await
        .unwrap();
    assert_eq!(uncertain.status, "unknown");
    drop(first);
    let resumed = registry(temp.path(), temp.path());
    assert_eq!(
        resumed
            .request("roots", request("lost", "roots_disconnect"))
            .await
            .unwrap()
            .status,
        "unknown"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("applied")).unwrap(),
        "once"
    );
    assert_eq!(
        records(&state)
            .iter()
            .filter(|r| r["message"]["method"] == "tools/call")
            .count(),
        2
    );
}
