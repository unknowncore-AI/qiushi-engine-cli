use aros_mcp::*;
use serde_json::{json, Value};
use std::{path::Path, process::Command, sync::Arc};

#[tokio::test]
async fn bundled_wolfram_installs_discovers_and_returns_real_status_through_mcp() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let probe = Command::new(std::env::var_os("AROS_TEST_PYTHON").unwrap_or_else(|| "python3".into()))
        .args(["-c", "import sys; print(sys.executable)"])
        .output().unwrap();
    assert!(probe.status.success());
    let python = std::path::PathBuf::from(String::from_utf8(probe.stdout).unwrap().trim());
    let output = Command::new(&python)
        .args([
            "-B",
            "-m",
            "aros_extensions",
            "install-bundle",
            "wolfram",
            "--workspace",
        ])
        .arg(&workspace)
        .args(["--command-id", "install-wolfram"])
        .env(
            "PYTHONPATH",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["path"], "System/mcp/wolfram");
    assert_eq!(receipt["relative_to"], "workspace");
    assert!(!workspace.join("Extensions/MCP").exists());
    // Execution is pinned to the captured version, not these editable files.
    std::fs::write(
        workspace.join("System/mcp/wolfram/scripts/wolfram.py"),
        "raise RuntimeError('the working copy must not execute for a pinned revision')\n",
    )
    .unwrap();
    let registry = McpRegistry::open(
        root.path().join("mcp.sqlite"),
        &workspace,
        Arc::new(|_| panic!("bundled local package must not resolve credentials")),
    )
    .unwrap();
    let reference = McpPackageRequest {
        command_id: None,
        kind: "mcp".into(),
        name: "wolfram".into(),
        revision: receipt["revision"].as_str().unwrap().into(),
    };
    assert!(matches!(registry.activate_package(reference.clone()).await,
        Err(McpError::Configuration(message)) if message.contains("selected research Python")));
    assert!(registry.servers().unwrap().is_empty());
    let active = registry.activate_package_with_python(reference.clone(), Some(&python)).await.unwrap();
    assert_eq!(active.state, "active", "{:?}", active.errors);
    assert_eq!(active.server_ids.len(), 1);
    assert_eq!(registry.servers().unwrap()[0].command.as_deref(), python.to_str());
    let server = &active.server_ids[0];
    let discovery = registry.discover(server).await.unwrap();
    assert_eq!(discovery.tools.len(), 2);
    let request = McpRequest {
        invocation_id: "local-status".into(),
        method: "tools/call".into(),
        params: json!({"name":"wolfram_status","arguments":{}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let result = registry.request(server, request.clone()).await.unwrap();
    assert_eq!(result.status, "completed");
    let native = result.result.as_ref().unwrap();
    assert_eq!(native["isError"], false);
    let status: Value =
        serde_json::from_str(native["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(status["executable_available"].is_boolean());
    assert_eq!(status["computation_verified"], false);
    assert_eq!(status["license_verified"], false);
    assert_eq!(registry.request(server, request).await.unwrap(), result);
    let invalid = McpRequest {
        invocation_id: "outside-workspace".into(),
        method: "tools/call".into(),
        params: json!({"name":"wolfram_run_file","arguments":{"script":"../outside.wl"}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        ..Default::default()
    };
    let failed = registry.request(server, invalid).await.unwrap();
    assert_eq!(failed.result.unwrap()["isError"], true);
    // Running the pinned stdio adapter must not mutate its archived package.
    registry
        .disable_package(reference.clone(), false)
        .await
        .unwrap();
    assert_eq!(
        registry
            .activate_package_with_python(reference.clone(), Some(&python))
            .await
            .unwrap()
            .state,
        "active"
    );
    registry.disable_package(reference, true).await.unwrap();
}
