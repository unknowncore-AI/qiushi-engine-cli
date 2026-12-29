use aros_mcp::*;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/server.py")
}
fn registry(workspace: &Path) -> McpRegistry {
    McpRegistry::open(
        workspace.join("mcp.sqlite"),
        workspace,
        Arc::new(|_| Ok("fixture-credential".into())),
    )
    .unwrap()
}
fn install(workspace: &Path, source: &Path, command: &str, previous: Option<&str>) -> Value {
    let script="import json,sys; from aros_extensions import ExtensionStore; s=ExtensionStore(sys.argv[1]); print(json.dumps(s.install(sys.argv[2],kind='plugin',name='fixture',operation_id=sys.argv[3],expected_revision=sys.argv[4] or None))); s.close()";
    let output = Command::new("python3")
        .args(["-c", script])
        .arg(workspace.join("Extensions"))
        .arg(source)
        .arg(command)
        .arg(previous.unwrap_or(""))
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
    serde_json::from_slice(&output.stdout).unwrap()
}
fn source(root: &Path) -> PathBuf {
    let source = root.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::copy(fixture(), source.join("server.py")).unwrap();
    std::fs::write(
        source.join("plugin.json"),
        serde_json::to_vec(&json!({"name":"fixture","mcpServers":".mcp.json"})).unwrap(),
    )
    .unwrap();
    std::fs::write(source.join(".mcp.json"),serde_json::to_vec(&json!({"mcpServers":{"main":{"command":"python3","args":["${PACKAGE_ROOT}/server.py","--state","${WORKSPACE_ROOT}/peer"],"env":{"FIXTURE_SECRET":"${MCP_PACKAGE_FIXTURE_TOKEN}"}}}})).unwrap()).unwrap();
    source
}
fn reference(receipt: &Value) -> McpPackageRequest {
    McpPackageRequest {
        command_id: None,
        kind: "plugin".into(),
        name: "fixture".into(),
        revision: receipt["revision"].as_str().unwrap().into(),
    }
}

#[tokio::test]
async fn package_service_secret_is_resolved_without_storing_it_in_public_configuration() {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let config_path = source.join(".mcp.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config["mcpServers"]["main"]["env"]["FIXTURE_SECRET"] = json!("secret:library");
    std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "install-service-secret", None);
    let registry = McpRegistry::open(workspace.join("mcp.sqlite"), &workspace, Arc::new(|reference| {
        assert_eq!(reference, "secret:library");
        Ok("service-package-fixture-key".into())
    })).unwrap();
    let active = registry.activate_package(reference(&installed)).await.unwrap();
    assert_eq!(active.state, "active", "{:?}", active.errors);
    let server = registry.servers().unwrap().into_iter().find(|server| server.server_id == active.server_ids[0]).unwrap();
    assert_eq!(server.env_refs["FIXTURE_SECRET"].reference, "secret:library");
    assert!(!server.env.contains_key("FIXTURE_SECRET"));
    assert!(!serde_json::to_string(&server).unwrap().contains("service-package-fixture-key"));
    let result = registry.request(&active.server_ids[0], request("service-secret-echo", "echo")).await.unwrap();
    assert_eq!(result.status, "completed");
    assert_eq!(result.result.as_ref().unwrap()["content"][0]["text"], "[redacted]");
    assert!(!serde_json::to_string(&result).unwrap().contains("service-package-fixture-key"));
    registry.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn package_reactivation_accepts_an_executable_bit_added_during_use() {
    use std::os::unix::fs::PermissionsExt;

    std::env::set_var("MCP_PACKAGE_FIXTURE_TOKEN", "fixture-package-secret");
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "install", None);
    let program = workspace
        .join("Extensions")
        .join(installed["version_path"].as_str().unwrap())
        .join("server.py");
    let original = std::fs::read(&program).unwrap();
    let mode = std::fs::metadata(&program).unwrap().permissions().mode();
    assert_eq!(mode & 0o100, 0);
    let first = registry(&workspace);
    let active = first.activate_package(reference(&installed)).await.unwrap();
    assert_eq!(active.state, "active");

    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(mode | 0o100)).unwrap();
    first.close().await;
    drop(first);

    let reopened = registry(&workspace);
    let reactivated = reopened
        .activate_package(reference(&installed))
        .await
        .unwrap();
    assert_eq!(reactivated.state, "active", "{:?}", reactivated.errors);
    assert_eq!(reactivated.package_ref, active.package_ref);
    assert_eq!(reactivated.server_ids, active.server_ids);
    assert_eq!(
        reopened
            .request(&reactivated.server_ids[0], request("after-executable-update", "echo"))
            .await
            .unwrap()
            .status,
        "completed"
    );
    assert_eq!(std::fs::read(&program).unwrap(), original);
    reopened.close().await;
}

#[tokio::test]
async fn replayed_activation_keeps_a_later_package_selection_after_restart() {
    std::env::set_var("MCP_PACKAGE_FIXTURE_TOKEN", "fixture-package-secret");
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let first = install(&workspace, &source, "install-first", None);
    let mut first_request = reference(&first);
    first_request.command_id = Some("activate-first".into());
    let instance = registry(&workspace);
    let original = instance.activate_package(first_request.clone()).await.unwrap();
    assert_eq!(original.state, "active");
    std::fs::write(source.join("version.txt"), "second version").unwrap();
    let second = install(&workspace, &source, "install-second", Some(&original.revision));
    let mut second_request = reference(&second);
    second_request.command_id = Some("activate-second".into());
    let selected = instance.activate_package(second_request).await.unwrap();
    assert_eq!(selected.state, "active");
    let replay = instance.activate_package(first_request.clone()).await.unwrap();
    assert_eq!(serde_json::to_value(replay).unwrap(), serde_json::to_value(&original).unwrap());
    assert!(instance.packages().unwrap().iter().any(|p| p.revision == selected.revision && p.state == "active"));
    drop(instance);
    let reopened = registry(&workspace);
    let replay = reopened.activate_package(first_request).await.unwrap();
    assert_eq!(serde_json::to_value(replay).unwrap(), serde_json::to_value(&original).unwrap());
    assert!(reopened.packages().unwrap().iter().any(|p| p.revision == selected.revision && p.state == "active"));
}

#[tokio::test]
async fn uninstall_blocks_new_admission_before_runtime_notification_and_retains_existing_tasks() {
    std::env::set_var("MCP_PACKAGE_FIXTURE_TOKEN", "fixture-package-secret");
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "install-1", None);
    let registry = registry(&workspace);
    let active = registry
        .activate_package(reference(&installed))
        .await
        .unwrap();
    let server = &active.server_ids[0];
    let task = request("retained-task", "task");
    registry.request(server, task.clone()).await.unwrap();
    let output = Command::new("python3")
        .args(["-c", "import sys; from aros_extensions import ExtensionStore; s=ExtensionStore(sys.argv[1]); s.uninstall(kind='plugin',name='fixture',operation_id='remove',expected_revision=sys.argv[2]); s.close()"])
        .arg(workspace.join("Extensions")).arg(&active.revision)
        .env("PYTHONPATH", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions"))
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(matches!(
        registry.activate_package(reference(&installed)).await,
        Err(McpError::Conflict(_))
    ));
    assert!(matches!(
        registry
            .request(server, request("new-after-removal", "echo"))
            .await,
        Err(McpError::Conflict(_))
    ));
    assert!(
        registry.request(server, task).await.is_ok(),
        "existing invocation receipt remains readable"
    );
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(
        registry.poll("retained-task").await.unwrap().status,
        "completed"
    );
    assert_eq!(
        registry
            .disable_package(reference(&installed), true)
            .await
            .unwrap()
            .state,
        "unregistered"
    );
}
fn request(id: &str, name: &str) -> McpRequest {
    McpRequest {
        invocation_id: id.into(),
        method: "tools/call".into(),
        params: json!({"name":name})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        run_id: None,
        tool_call_id: None,
    }
}

#[tokio::test]
async fn package_reactivation_recovers_failed_binding_and_rebinds_after_work_finishes() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    std::fs::write(source.join(".mcp.json"), serde_json::to_vec(&json!({"mcpServers":{
        "main":{"command":"${RESEARCH_PYTHON}",
                "args":["-B","${PACKAGE_ROOT}/server.py","--state","${WORKSPACE_ROOT}/peer"]},
        "pending":{"command":"${RESEARCH_PYTHON}",
                "args":["-B","${PACKAGE_ROOT}/server.py","--state","${WORKSPACE_ROOT}/pending-peer"]}
    }})).unwrap()).unwrap();
    let failed_python = root.path().join("unusable-python");
    std::fs::write(&failed_python, "not an executable").unwrap();
    let python = std::env::var_os("AROS_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let mut interpreters = Vec::new();
    for name in ["runtime one", "runtime two"] {
        let environment = root.path().join(name);
        let created = Command::new(&python).args(["-m", "venv", "--without-pip"])
            .arg(&environment).output().unwrap();
        assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
        interpreters.push(environment.join(if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" }));
    }
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "installation", None);
    let launches = Arc::new(AtomicUsize::new(0));
    let pending_ready = Arc::new(AtomicBool::new(false));
    let count = launches.clone();
    let ready = pending_ready.clone();
    let prepare: ProcessPreparer = Arc::new(move |argv, cwd, env| {
        count.fetch_add(1, Ordering::SeqCst);
        if Path::new(argv.last().unwrap()).ends_with("pending-peer") && !ready.load(Ordering::SeqCst) {
            return Err(McpError::Configuration("fixture execution capacity unavailable".into()));
        }
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(cwd).env_clear().envs(env);
        Ok(aros_execution::PreparedStdio::direct(command))
    });
    let open = || McpRegistry::open_with_policy(
        workspace.join("mcp.sqlite"), &workspace, Arc::new(|_| Ok("unused".into())),
        ConnectionPolicy { ambient_credentials: false, ..Default::default() }, prepare.clone(),
    ).unwrap();
    let first = open();
    let failed = first.activate_package_with_python(reference(&installed), Some(&failed_python)).await.unwrap();
    assert_eq!(failed.state, "failed");
    first.close().await;
    drop(first);

    let partial_owner = open();
    let partial = partial_owner.activate_package_with_python(reference(&installed), Some(&interpreters[0])).await.unwrap();
    assert_eq!(partial.state, "partial", "{:?}", partial.errors);
    let server = partial.server_ids[0].clone();
    let catalog = partial_owner.cached_discovery(&server).unwrap().unwrap();
    assert_eq!(catalog.tools.len(), 6);
    partial_owner.close().await;
    drop(partial_owner);

    let owner = open();
    let before = launches.load(Ordering::SeqCst);
    let retried = owner.activate_package_with_python(reference(&installed), Some(&interpreters[0])).await.unwrap();
    assert_eq!(retried.state, "partial", "{:?}", retried.errors);
    assert_eq!(launches.load(Ordering::SeqCst), before + 1);
    assert_eq!(owner.cached_discovery(&server).unwrap().unwrap(), catalog);
    assert!(owner.servers().unwrap().iter().find(|config| config.server_id == server).unwrap().enabled);

    pending_ready.store(true, Ordering::SeqCst);
    let before = launches.load(Ordering::SeqCst);
    let active = owner.activate_package_with_python(reference(&installed), Some(&interpreters[0])).await.unwrap();
    assert_eq!(active.state, "active", "{:?}", active.errors);
    assert_eq!(launches.load(Ordering::SeqCst), before + 1);
    assert_eq!(active.package_ref, failed.package_ref);
    assert_eq!(active.server_ids, failed.server_ids);
    let task = request("original-task", "task");
    owner.request(&server, task.clone()).await.unwrap();
    let before = launches.load(Ordering::SeqCst);
    assert!(matches!(owner.activate_package_with_python(reference(&installed), Some(&interpreters[1])).await,
        Err(McpError::Conflict(_))));
    assert_eq!(launches.load(Ordering::SeqCst), before);
    assert_eq!(owner.servers().unwrap()[0].command.as_deref(), interpreters[0].to_str());
    tokio::time::sleep(Duration::from_millis(110)).await;
    let completed = owner.poll("original-task").await.unwrap();
    assert_eq!(completed.status, "completed");

    let before = launches.load(Ordering::SeqCst);
    let rebound = owner.activate_package_with_python(reference(&installed), Some(&interpreters[1])).await.unwrap();
    assert_eq!(rebound.state, "active", "{:?}", rebound.errors);
    assert_eq!(launches.load(Ordering::SeqCst), before + 2);
    assert_eq!(rebound.package_ref, active.package_ref);
    assert_eq!(owner.servers().unwrap()[0].command.as_deref(), interpreters[1].to_str());
    let before = launches.load(Ordering::SeqCst);
    assert_eq!(owner.discover(&server).await.unwrap().tools.len(), 6);
    assert_eq!(launches.load(Ordering::SeqCst), before + 1);
    assert_eq!(owner.request(&server, task).await.unwrap().result, completed.result);
    assert_eq!(owner.request(&server, request("new-call", "echo")).await.unwrap().status, "completed");
    let evidence: Value = serde_json::from_slice(&std::fs::read(workspace.join("peer/state.json")).unwrap()).unwrap();
    assert_eq!(evidence["count"], 2, "completed work must not replay after rebinding");
    owner.close().await;
}

#[tokio::test]
async fn selected_python_is_pinned_while_a_new_package_revision_uses_the_new_runtime() {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    std::fs::write(source.join(".mcp.json"), serde_json::to_vec(&json!({"mcpServers":{
        "main":{"command":"${RESEARCH_PYTHON}",
                "args":["-B","${PACKAGE_ROOT}/server.py","--state","${WORKSPACE_ROOT}/peer"],
                "env":{"PATH":""}}
    }})).unwrap()).unwrap();
    let python = std::env::var_os("AROS_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let mut interpreters = Vec::new();
    for name in ["runtime one", "runtime two"] {
        let environment = root.path().join(name);
        let created = Command::new(&python).args(["-m", "venv", "--without-pip"])
            .arg(&environment).output().unwrap();
        assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
        interpreters.push(environment.join(if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" }));
    }
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "runtime-install-1", None);
    let first = registry(&workspace);
    let active = first.activate_package_with_python(reference(&installed), Some(&interpreters[0])).await.unwrap();
    assert_eq!(active.state, "active", "{:?}", active.errors);
    assert_eq!(first.servers().unwrap()[0].command.as_deref(), interpreters[0].to_str());
    first.request(&active.server_ids[0], request("pinned-task", "task")).await.unwrap();

    // A fixed package identity cannot silently rebind an accepted task's argv.
    assert!(matches!(first.activate_package_with_python(reference(&installed), Some(&interpreters[1])).await,
        Err(McpError::Conflict(_))));
    assert!(first.servers().unwrap()[0].enabled);
    std::fs::write(source.join("version.txt"), "second package revision").unwrap();
    let newer = install(&workspace, &source, "runtime-install-2", Some(&active.revision));
    let upgraded = first.activate_package_with_python(reference(&newer), Some(&interpreters[1])).await.unwrap();
    assert_eq!(upgraded.state, "active", "{:?}", upgraded.errors);
    let configs = first.servers().unwrap();
    let old = configs.iter().find(|config| config.server_id == active.server_ids[0]).unwrap();
    let new = configs.iter().find(|config| config.server_id == upgraded.server_ids[0]).unwrap();
    assert_eq!(old.command.as_deref(), interpreters[0].to_str());
    assert!(!old.enabled);
    assert_eq!(new.command.as_deref(), interpreters[1].to_str());
    assert!(new.enabled);
    first.close().await;
    drop(first);

    // Reopening needs neither a PATH Python nor a new interpreter selection to
    // observe admitted work: its versioned configuration remains authoritative.
    let reopened = registry(&workspace);
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(reopened.poll("pinned-task").await.unwrap().status, "completed");
    assert_eq!(reopened.request(&upgraded.server_ids[0], request("new-runtime", "echo")).await.unwrap().status, "completed");
    let evidence: Value = serde_json::from_slice(&std::fs::read(workspace.join("peer/state.json")).unwrap()).unwrap();
    assert_eq!(evidence["count"], 2, "the original tools/call was not replayed");
    reopened.close().await;
}

#[tokio::test]
async fn upgrade_releases_the_previous_idle_process_before_discovering_its_replacement() {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    // Both versions need exclusive access to the same local file until EOF.
    let launch = "import runpy, sqlite3, sys
slot = sqlite3.connect(sys.argv.pop(1), timeout=0)
slot.execute('BEGIN EXCLUSIVE')
runpy.run_path(sys.argv.pop(1), run_name='__main__')";
    let server = json!({"command":"python3","args":[
        "-c", launch, "${WORKSPACE_ROOT}/slot.sqlite", "${PACKAGE_ROOT}/server.py",
        "--state", "${WORKSPACE_ROOT}/peer"
    ]});
    std::fs::write(source.join(".mcp.json"), json!({"main":server}).to_string()).unwrap();
    let registry = registry(&workspace);
    let installed = install(&workspace, &source, "v1", None);
    let old = registry.activate_package(reference(&installed)).await.unwrap();
    assert_eq!(old.state, "active", "{old:?}");
    let read = request("original", "echo");
    let result = registry.request(&old.server_ids[0], read.clone()).await.unwrap();
    assert_eq!(result.status, "completed");

    std::fs::write(source.join("version.txt"), "v2").unwrap();
    let upgraded = install(&workspace, &source, "v2", Some(&old.revision));
    let new = registry.activate_package(reference(&upgraded)).await.unwrap();
    assert_eq!(new.state, "active", "{new:?}");
    assert_ne!(new.server_ids, old.server_ids);
    assert_eq!(registry.request(&old.server_ids[0], read).await.unwrap(), result);
    let next = registry.request(&new.server_ids[0], request("next", "echo")).await.unwrap();
    assert_eq!(next.status, "completed");
    registry.close().await;
}

#[tokio::test]
async fn installed_package_activates_pinned_runtime_and_old_tasks_survive_upgrade_disable_unregister(
) {
    std::env::set_var("MCP_PACKAGE_FIXTURE_TOKEN", "fixture-package-secret");
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "install-1", None);
    let registry = registry(&workspace);
    assert!(
        registry.servers().unwrap().is_empty(),
        "installation alone must not execute/register MCP"
    );
    let active = registry
        .activate_package(reference(&installed))
        .await
        .unwrap();
    assert_eq!(active.state, "active", "{active:?}");
    assert_eq!(active.server_ids.len(), 1);
    let old_server = &active.server_ids[0];
    let config = registry.servers().unwrap().remove(0);
    assert_eq!(
        config.cwd,
        format!("Extensions/.versions/{}", active.revision)
    );
    assert!(config.command.as_deref() == Some("python3"));
    assert!(config.args[0].contains(&active.revision));
    let echo = registry
        .request(old_server, request("echo", "echo"))
        .await
        .unwrap();
    assert_eq!(echo.result.unwrap()["content"][0]["text"], "[redacted]");
    registry
        .request(old_server, request("old-task", "task"))
        .await
        .unwrap();
    std::fs::write(source.join("version.txt"), "new version").unwrap();
    let newer = install(&workspace, &source, "install-2", Some(&active.revision));
    let upgraded = registry.activate_package(reference(&newer)).await.unwrap();
    assert_eq!(upgraded.state, "active");
    assert_ne!(upgraded.server_ids, active.server_ids);
    assert!(registry
        .request(old_server, request("old-admission", "echo"))
        .await
        .is_err());
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(registry.poll("old-task").await.unwrap().status, "completed");
    let new_server = &upgraded.server_ids[0];
    registry
        .request(new_server, request("new-task", "task"))
        .await
        .unwrap();
    assert_eq!(
        registry
            .disable_package(reference(&newer), false)
            .await
            .unwrap()
            .state,
        "disabled"
    );
    assert!(registry.registered_tools().unwrap().is_empty());
    assert!(registry
        .request(new_server, request("disabled", "echo"))
        .await
        .is_err());
    assert!(
        registry
            .cancel("new-task")
            .await
            .unwrap()
            .cancel_acknowledged
    );
    assert_eq!(
        registry
            .disable_package(reference(&newer), true)
            .await
            .unwrap()
            .state,
        "unregistered"
    );
    tokio::time::sleep(Duration::from_millis(110)).await;
    assert_eq!(registry.poll("new-task").await.unwrap().status, "cancelled");
    assert!(workspace
        .join("Extensions/.versions")
        .join(&active.revision)
        .join("server.py")
        .is_file());
    assert!(
        workspace
            .join("Extensions/Plugins/fixture/version.txt")
            .is_file(),
        "runtime unregister must not delete B-owned installation files"
    );
}

#[tokio::test]
async fn activation_refuses_modified_archive_and_reports_real_connection_failure() {
    std::env::set_var("MCP_PACKAGE_FIXTURE_TOKEN", "fixture-package-secret");
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "install-1", None);
    let registry = registry(&workspace);
    let archive = workspace
        .join("Extensions/.versions")
        .join(installed["revision"].as_str().unwrap());
    std::fs::write(archive.join("server.py"), "modified bytes").unwrap();
    assert!(matches!(
        registry.activate_package(reference(&installed)).await,
        Err(McpError::Conflict(_))
    ));
    assert!(registry.servers().unwrap().is_empty());
    std::fs::write(
        source.join(".mcp.json"),
        serde_json::to_vec(&json!({"bad":{"command":"aros-fixture-no-such-executable","args":[]}}))
            .unwrap(),
    )
    .unwrap();
    let newer = install(
        &workspace,
        &source,
        "install-2",
        Some(installed["revision"].as_str().unwrap()),
    );
    let state = registry.activate_package(reference(&newer)).await.unwrap();
    assert_eq!(state.state, "failed");
    assert_eq!(state.errors.len(), 1);
    assert!(registry
        .servers()
        .unwrap()
        .iter()
        .all(|server| !server.enabled));
    assert!(registry.registered_tools().unwrap().is_empty());
}

#[tokio::test]
async fn interrupted_activation_disables_admission_in_the_same_live_host() {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(
        source.join(".mcp.json"),
        json!({"slow":{"command":"python3","args":["-c","import time; time.sleep(10)"]}})
            .to_string(),
    )
    .unwrap();
    let installed = install(&workspace, &source, "install", None);
    let registry = Arc::new(registry(&workspace));
    let owner = registry.clone();
    let reference = reference(&installed);
    let task = tokio::spawn(async move { owner.activate_package(reference).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if !registry.packages().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(registry.packages().unwrap()[0].state, "failed");
    assert!(registry
        .servers()
        .unwrap()
        .iter()
        .all(|server| !server.enabled));
}

#[tokio::test]
async fn accepted_activation_shutdown_keeps_its_failed_command_receipt() {
    for action in ["close", "disable", "unregister"] {
    let root = tempfile::tempdir().unwrap();
    let source = source(root.path());
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let installed = install(&workspace, &source, "install", None);
    let registry = Arc::new(registry(&workspace));
    let mut selection = reference(&installed);
    selection.command_id = Some("original-activation".into());
    let accepted = registry.start_package_activation(selection.clone(), None).await.unwrap();
    assert_eq!(accepted.state, "activating");
    match action {
        "close" => registry.close().await,
        _ => {
            let mut stop = selection.clone();
            stop.command_id = Some(format!("{action}-activation"));
            let stopped = registry.disable_package(stop, action == "unregister").await.unwrap();
            assert_eq!(stopped.state, if action == "unregister" { "unregistered" } else { "disabled" });
        }
    }
    let failed = registry.start_package_activation(selection.clone(), None).await.unwrap();
    assert_eq!(failed.state, "failed");
    assert!(!failed.errors.is_empty());
    assert!(registry.servers().unwrap().iter().all(|server| !server.enabled));
    assert_eq!(registry.start_package_activation(selection.clone(), None).await.unwrap(), failed);
    selection.revision = "different-selection".into();
    assert!(matches!(registry.start_package_activation(selection, None).await, Err(McpError::Conflict(_))));
    registry.close().await;
    }
}
