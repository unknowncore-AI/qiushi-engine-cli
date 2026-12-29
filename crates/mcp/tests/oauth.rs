use aros_mcp::*;
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};
#[path = "fixtures/oauth_peer.rs"]
mod peer;
use peer::Peer;
const SERVER: &str = "oauth-fixture";
const REDIRECT: &str = "http://127.0.0.1:8780/v1/mcp/oauth/callback";
fn peer() -> Peer {
    Peer::new(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/oauth_server.py"))
}
fn registry(root: &Path) -> McpRegistry {
    McpRegistry::open(
        root.join("mcp.sqlite"),
        root,
        Arc::new(|reference| {
            assert_eq!(reference, "connection:client");
            Ok("fixture-client-secret".into())
        }),
    )
    .unwrap()
}
fn request(id: &str, tool: &str) -> McpRequest {
    McpRequest {
        invocation_id: id.into(),
        method: "tools/call".into(),
        params: json!({"name":tool})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        ..Default::default()
    }
}
fn configure(registry: &McpRegistry, peer: &Peer) {
    registry
        .save_server(serde_json::from_value(peer.info["config"].clone()).unwrap())
        .unwrap();
}
async fn authorize(registry: &McpRegistry, peer: &Peer, browser: &str) -> McpOAuthStatus {
    let status = registry
        .authorize_oauth(SERVER, REDIRECT, browser)
        .await
        .unwrap();
    let callback = serde_json::from_value(
        peer.callback(status.authorization_url.as_ref().unwrap())
            .await,
    )
    .unwrap();
    registry.complete_oauth(callback, browser).await.unwrap()
}

#[tokio::test]
async fn pkce_private_grant_refresh_and_persistent_task_keep_original_identity() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    configure(&registry, &peer);
    let blocked = registry
        .request(SERVER, request("echo", "echo"))
        .await
        .unwrap();
    assert_eq!(blocked.status, "authorization_required");
    assert_eq!(peer.state().await["calls"], 0);
    let status = registry
        .authorize_oauth(SERVER, REDIRECT, "browser-a")
        .await
        .unwrap();
    let callback: McpOAuthCallback = serde_json::from_value(
        peer.callback(status.authorization_url.as_ref().unwrap())
            .await,
    )
    .unwrap();
    let other_root = tempfile::tempdir().unwrap();
    let other = crate::registry(other_root.path());
    configure(&other, &peer);
    assert!(other
        .complete_oauth(callback.clone(), "browser-a")
        .await
        .is_err());
    assert!(registry
        .complete_oauth(callback.clone(), "browser-b")
        .await
        .is_err());
    let mut wrong_issuer = callback.clone();
    wrong_issuer.iss = Some(format!("{}/", peer.info["issuer"].as_str().unwrap()));
    assert!(registry
        .complete_oauth(wrong_issuer, "browser-a")
        .await
        .is_err());
    assert_eq!(peer.state().await["exchanges"], 0);
    let status = registry
        .complete_oauth(callback.clone(), "browser-a")
        .await
        .unwrap();
    assert_eq!(status.state, "authorized");
    assert!(registry
        .complete_oauth(callback, "browser-a")
        .await
        .is_err());
    assert!(!serde_json::to_string(&status).unwrap().contains("access-"));
    assert_eq!(registry.receipt("echo").unwrap().status, "queued");
    let result = registry.poll("echo").await.unwrap();
    assert_eq!(result.status, "completed");
    assert_eq!(result.result.unwrap()["content"][0]["text"], "[redacted]");
    let task = registry
        .request(SERVER, request("long", "task"))
        .await
        .unwrap();
    assert_eq!(task.status, "task");
    registry.close().await;
    drop(registry);
    let registry = crate::registry(root.path());
    peer.set(json!({"min_version":2})).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let result = registry.poll("long").await.unwrap();
    assert_eq!(result.status, "completed", "{result:?}");
    assert_eq!(result.task_id, task.task_id);
    assert_eq!(peer.state().await["calls"], 2);
    assert_eq!(peer.state().await["refreshes"], 1);
    let state = peer.state().await;
    assert_eq!(state["registrations"].as_array().unwrap().len(), 1);
    assert_eq!(state["registrations"][0]["application_type"], "native");
    assert!(state["as_credentials"]
        .as_array()
        .unwrap()
        .iter()
        .all(Value::is_null));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(root.path().join("mcp.sqlite"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    // Concurrent requests receiving the old 401 share one refresh, including a
    // late 401 that arrives after the grant has already rotated.
    peer.set(json!({"min_version":3})).await;
    let (first, second) = tokio::join!(
        registry.request(SERVER, request("a", "echo")),
        registry.request(SERVER, request("b", "echo"))
    );
    assert_eq!(first.unwrap().status, "completed");
    assert_eq!(second.unwrap().status, "completed");
    assert_eq!(peer.state().await["refreshes"], 2);
}

#[tokio::test]
async fn insufficient_scope_waits_for_one_login_and_reuses_original_invocation() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    configure(&registry, &peer);
    authorize(&registry, &peer, "web").await;
    registry.discover(SERVER).await.unwrap();
    peer.set(json!({"required_scope":"research write"})).await;
    let result = registry
        .request(SERVER, request("scope", "echo"))
        .await
        .unwrap();
    assert_eq!(result.status, "authorization_required");
    assert_eq!(peer.state().await["refreshes"], 0);
    assert_eq!(peer.state().await["calls"], 0);
    assert_eq!(
        registry.oauth_status(SERVER).unwrap().state,
        "authorization_required"
    );
    let status = authorize(&registry, &peer, "web").await;
    assert!(status.scopes.contains(&"write".to_string()));
    let result = registry.poll("scope").await.unwrap();
    assert_eq!(result.status, "completed");
    assert_eq!(registry.poll("scope").await.unwrap().status, "completed");
    assert_eq!(peer.state().await["calls"], 1);
}

#[tokio::test]
async fn transient_refresh_retains_grant_invalid_grant_requires_login_and_errors_are_private() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    configure(&registry, &peer);
    authorize(&registry, &peer, "web").await;
    registry.discover(SERVER).await.unwrap();
    peer.set(json!({"min_version":2,"refresh_error":"temporary"}))
        .await;
    let result = registry
        .request(SERVER, request("retry", "echo"))
        .await
        .unwrap();
    assert_eq!(result.status, "authorization_required");
    let status = registry.oauth_status(SERVER).unwrap();
    assert_eq!(status.state, "refresh_failed");
    assert!(!serde_json::to_string(&status)
        .unwrap()
        .contains("private-fixture"));
    peer.set(json!({"refresh_error":null})).await;
    assert_eq!(registry.poll("retry").await.unwrap().status, "completed");
    peer.set(json!({"min_version":3,"refresh_error":"invalid"}))
        .await;
    assert_eq!(
        registry
            .request(SERVER, request("expired", "echo"))
            .await
            .unwrap()
            .status,
        "authorization_required"
    );
    assert_eq!(
        registry.oauth_status(SERVER).unwrap().state,
        "authorization_required"
    );
    peer.set(json!({"refresh_error":null,"token_malformed":true}))
        .await;
    let status = registry
        .authorize_oauth(SERVER, REDIRECT, "web")
        .await
        .unwrap();
    let callback = serde_json::from_value(
        peer.callback(status.authorization_url.as_ref().unwrap())
            .await,
    )
    .unwrap();
    assert!(registry.complete_oauth(callback, "web").await.is_err());
    let status = registry.oauth_status(SERVER).unwrap();
    assert_eq!(status.state, "authorization_required");
    assert!(status.authorization_url.is_none());
    peer.set(json!({"token_malformed":false})).await;
    authorize(&registry, &peer, "web").await;
    assert_eq!(registry.poll("expired").await.unwrap().status, "completed");
    assert_eq!(peer.state().await["calls"], 2);
}

#[tokio::test]
async fn discovery_checks_issuer_resource_pkce_and_never_follows_credentials() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    configure(&registry, &peer);
    for flag in [
        "issuer_mismatch",
        "resource_mismatch",
        "no_pkce",
        "redirect_metadata",
    ] {
        peer.set(json!({(flag):true})).await;
        assert!(
            registry
                .authorize_oauth(SERVER, REDIRECT, "web")
                .await
                .is_err(),
            "{flag}"
        );
        peer.set(json!({(flag):false})).await;
    }
    assert_eq!(peer.state().await["landing_hits"], 0);
    peer.set(json!({"oidc_append_only":true,"omit_challenge":true}))
        .await;
    authorize(&registry, &peer, "web").await;
    let state = peer.state().await;
    let paths = state["metadata_paths"].as_array().unwrap();
    assert!(paths.contains(&json!("/.well-known/oauth-protected-resource/mcp")));
    assert!(paths.contains(&json!("/auth/.well-known/openid-configuration")));
    registry.discover(SERVER).await.unwrap();
    peer.set(json!({"mcp_redirect":true})).await;
    let result = registry
        .request(SERVER, request("redirect", "echo"))
        .await
        .unwrap();
    assert_ne!(result.status, "completed");
    assert_eq!(peer.state().await["landing_hits"], 0);
}

#[tokio::test]
async fn pre_registered_and_dynamic_confidential_clients_use_selected_authentication() {
    for preregistered in [true, false] {
        let peer = peer();
        peer.set(
            json!({"auth_methods":["client_secret_basic"],"omit_auth_methods":!preregistered}),
        )
        .await;
        let root = tempfile::tempdir().unwrap();
        let registry = registry(root.path());
        let mut config: McpServerConfig =
            serde_json::from_value(peer.info["config"].clone()).unwrap();
        if preregistered {
            let oauth = config.oauth.as_mut().unwrap();
            oauth.client_id = Some("own:client".into());
            oauth.client_secret_ref = Some(McpSecretRef {
                reference: "connection:client".into(),
                prefix: String::new(),
            });
        }
        registry.save_server(config).unwrap();
        authorize(&registry, &peer, "web").await;
        let state = peer.state().await;
        assert_eq!(state["last_client_method"], "client_secret_basic");
        assert_eq!(
            state["registrations"].as_array().unwrap().len(),
            usize::from(!preregistered)
        );
    }
}

#[tokio::test]
async fn external_browser_launch_is_single_use_and_owner_bound() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    configure(&registry, &peer);
    let status = registry
        .authorize_oauth(SERVER, REDIRECT, "desktop")
        .await
        .unwrap();
    let callback: McpOAuthCallback = serde_json::from_value(
        peer.callback(status.authorization_url.as_ref().unwrap())
            .await,
    )
    .unwrap();
    assert!(!registry
        .oauth_external_callback_matches(&callback.state, "desktop")
        .unwrap());
    let ticket = registry
        .oauth_launch_ticket(SERVER, "desktop")
        .unwrap()
        .unwrap();
    assert!(registry
        .oauth_launch_ticket(SERVER, "other")
        .unwrap()
        .is_none());
    let other_root = tempfile::tempdir().unwrap();
    let other = crate::registry(other_root.path());
    assert!(!other.oauth_launch_matches(&ticket).unwrap());
    assert_eq!(
        registry.launch_oauth(&ticket, "external").await.unwrap(),
        status.authorization_url.unwrap()
    );
    assert!(registry.launch_oauth(&ticket, "external").await.is_err());
    assert!(!registry.oauth_launch_matches(&ticket).unwrap());
    assert!(!registry
        .oauth_external_callback_matches(&callback.state, "desktop")
        .unwrap());
    assert!(registry
        .oauth_external_callback_matches(&callback.state, "external")
        .unwrap());
    assert!(registry
        .complete_oauth(callback.clone(), "desktop")
        .await
        .is_err());
    assert_eq!(
        registry
            .complete_oauth(callback, "external")
            .await
            .unwrap()
            .state,
        "authorized"
    );
}

#[tokio::test]
async fn legacy_event_replay_auth_failure_never_replays_the_accepted_tool() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    let mut config: McpServerConfig = serde_json::from_value(peer.info["config"].clone()).unwrap();
    config.protocol_version = Some("2025-11-25".into());
    registry.save_server(config).unwrap();
    authorize(&registry, &peer, "web").await;
    registry.discover(SERVER).await.unwrap();
    peer.set(json!({"legacy_sse":true})).await;
    let result = registry
        .request(SERVER, request("accepted", "echo"))
        .await
        .unwrap();
    assert_eq!(result.status, "unknown", "{result:?}");
    peer.set(json!({"legacy_sse":false,"refresh_error":null}))
        .await;
    authorize(&registry, &peer, "web").await;
    assert_eq!(
        registry
            .request(SERVER, request("accepted", "echo"))
            .await
            .unwrap()
            .status,
        "unknown"
    );
    assert_eq!(peer.state().await["calls"], 1);
}

#[tokio::test]
async fn discovery_scope_rejection_also_preserves_the_not_yet_dispatched_call() {
    let peer = peer();
    let root = tempfile::tempdir().unwrap();
    let registry = registry(root.path());
    configure(&registry, &peer);
    authorize(&registry, &peer, "web").await;
    peer.set(json!({"list_scope":"list-tools"})).await;
    let blocked = registry
        .request(SERVER, request("listing", "echo"))
        .await
        .unwrap();
    assert_eq!(blocked.status, "authorization_required");
    assert_eq!(peer.state().await["calls"], 0);
    authorize(&registry, &peer, "web").await;
    assert_eq!(registry.poll("listing").await.unwrap().status, "completed");
    assert_eq!(peer.state().await["calls"], 1);
}
