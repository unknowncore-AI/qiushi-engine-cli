use aros_mcp::{McpRegistry, McpRequest, McpServerConfig};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
};

struct Peer(Child);
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture(root: &Path, tools: &Value) -> (Peer, McpRegistry) {
    std::fs::write(root.join("tools.json"), serde_json::to_vec(tools).unwrap()).unwrap();
    let mut peer = Peer(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/server.py"))
            .arg("--state")
            .arg(root.join("peer"))
            .arg("--catalog")
            .arg(root.join("tools.json"))
            .arg("--http")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut url = String::new();
    BufReader::new(peer.0.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    assert!(url.starts_with("http://"));
    let registry = McpRegistry::open(
        root.join("mcp.sqlite"),
        root,
        Arc::new(|_| panic!("schema consumption must not resolve credentials")),
    )
    .unwrap();
    registry
        .save_server(McpServerConfig {
            server_id: "schemas".into(),
            transport: "streamable_http".into(),
            url: Some(url.trim().into()),
            timeout_ms: 3000,
            ..Default::default()
        })
        .unwrap();
    (peer, registry)
}

fn tool(name: &str, schema: Value) -> Value {
    json!({"name":name,"inputSchema":schema})
}

#[tokio::test]
async fn local_references_remain_intact_while_broken_declarations_are_not_registered() {
    let root = tempfile::tempdir().unwrap();
    let tools = json!([
        tool("ordinary", json!({"type":"object"})),
        tool(
            "nested",
            json!({"type":"object","properties":{"value":{"$ref":"#/$defs/inner"}},
            "$defs":{"inner":{"$ref":"#/$defs/name"},"name":{"type":"string"}}})
        ),
        tool(
            "recursive",
            json!({"type":"object","properties":{"child":{"$ref":"#"}}})
        ),
        tool(
            "embedded",
            json!({"$id":"https://schemas.example/root","type":"object",
            "properties":{"value":{"$ref":"part#label"}},
            "$defs":{"part":{"$id":"part","$anchor":"label","type":"string"}}})
        ),
        tool(
            "annotation",
            json!({"type":"object","examples":[{"$ref":"https://unused.invalid/example"}],
            "description":"https://unused.invalid/documentation"})
        ),
        tool(
            "missing",
            json!({"type":"object","properties":{"value":{"$ref":"#/$defs/missing"}}})
        ),
        tool(
            "external",
            json!({"type":"object","properties":{"value":{"$ref":"https://unused.invalid/schema"}}})
        )
    ]);
    let (_peer, registry) = fixture(root.path(), &tools);
    let discovery = registry.discover("schemas").await.unwrap();
    assert_eq!(
        discovery.tools,
        tools.as_array().unwrap().clone(),
        "retain the source catalog for explicit diagnosis"
    );
    assert_eq!(
        discovery.registered_tools.len(),
        5,
        "broken references must not be sent as usable provider declarations"
    );
    for (registered, original) in discovery
        .registered_tools
        .iter()
        .zip(tools.as_array().unwrap())
    {
        assert_eq!(
            registered.input_schema, original["inputSchema"],
            "valid references are not expanded or rewritten"
        );
    }
    assert_eq!(registry.registered_tools().unwrap().len(), 5);
    registry.close().await;
}

#[tokio::test]
async fn changed_catalog_does_not_rewrite_or_replay_a_successful_invocation() {
    let root = tempfile::tempdir().unwrap();
    let (_peer, registry) = fixture(
        root.path(),
        &json!([tool("echo", json!({"type":"object"}))]),
    );
    registry.discover("schemas").await.unwrap();
    let request = McpRequest {
        invocation_id: "original".into(),
        method: "tools/call".into(),
        params: json!({"name":"echo","arguments":{"value":"recorded"}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        run_id: None,
        tool_call_id: None,
    };
    let receipt = registry.request("schemas", request.clone()).await.unwrap();
    assert_eq!(receipt.status, "completed");
    std::fs::write(
        root.path().join("tools.json"),
        serde_json::to_vec(&json!([tool(
            "echo",
            json!({"type":"object","properties":{"value":{"$ref":"#/$defs/missing"}}})
        )]))
        .unwrap(),
    )
    .unwrap();
    assert!(registry
        .discover("schemas")
        .await
        .unwrap()
        .registered_tools
        .is_empty());
    assert_eq!(
        registry.request("schemas", request.clone()).await.unwrap(),
        receipt
    );
    registry.close().await;
    drop(registry);
    let reopened = McpRegistry::open(
        root.path().join("mcp.sqlite"),
        root.path(),
        Arc::new(|_| panic!()),
    )
    .unwrap();
    assert!(reopened.registered_tools().unwrap().is_empty());
    assert_eq!(reopened.request("schemas", request).await.unwrap(), receipt);
    let state: Value =
        serde_json::from_slice(&std::fs::read(root.path().join("peer/state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state["count"], 1,
        "schema refresh and receipt replay cannot repeat the action"
    );
    // Explicit callers can supply known arguments without consuming a provider
    // schema. Declaration checks do not invent a new tools/call permission.
    let direct = McpRequest {
        invocation_id: "manual".into(),
        method: "tools/call".into(),
        params: json!({"name":"echo","arguments":{"value":"manual"}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        run_id: None,
        tool_call_id: None,
    };
    assert_eq!(
        reopened.request("schemas", direct).await.unwrap().status,
        "completed"
    );
    reopened.close().await;
}
