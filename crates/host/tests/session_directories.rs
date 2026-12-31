use aros_execution::{LocalExecutor, Workspace};
use aros_harness::Harness;
use aros_host::Host;
use aros_protocol::WorkspaceWriteScope;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{fs, sync::Arc};
use tower::ServiceExt;

async fn post(app: &Router, scope: &Workspace, route: &str, payload: Value) -> (StatusCode, Value) {
    let mut request = Request::post(route)
        .header("content-type", "application/json")
        .body(Body::from(payload.to_string()))
        .unwrap();
    request.extensions_mut().insert(scope.clone());
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn directory_batch_keeps_the_single_path_scope_order_and_first_error() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("files"), root.path().join("state")).unwrap(),
    );
    let workspace = executor.workspace();
    workspace.ensure_directory("project/work").unwrap();
    let scope = workspace
        .scope_directory("project")
        .unwrap()
        .with_write_scope(Some(&WorkspaceWriteScope {
            roots: vec!["work".into()],
        }))
        .unwrap();
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let app = Host::new(harness, executor.clone()).router();
    let single = "/v1/files/directory";
    let batch = "/v1/files/directories";
    let first = json!({"path":"work/材料 #1"});
    let last = json!({"path":"work/notes"});
    let forbidden = json!({"path":"private"});
    let (status, error) = post(&app, &scope, single, forbidden.clone()).await;
    assert!(!status.is_success());
    assert_eq!(
        post(&app, &scope, batch, json!([first, forbidden, last])).await,
        (status, error)
    );
    assert!(scope.root().join("work/材料 #1").is_dir());
    assert!(!scope.root().join("private").exists());
    assert!(!scope.root().join("work/notes").exists());
    assert!(!workspace.root().join("work").exists());
    let outside = json!({"path":"../elsewhere"});
    let (status, error) = post(&app, &scope, single, outside.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        post(&app, &scope, batch, json!([outside, last])).await,
        (status, error)
    );
    assert!(!scope.root().join("work/notes").exists());
    assert!(!workspace.root().join("elsewhere").exists());

    let note = scope.root().join("work/材料 #1/saved");
    fs::write(&note, b"original").unwrap();
    let blocked = json!({"path":"work/材料 #1/saved/child"});
    let (status, error) = post(&app, &scope, single, blocked.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(error["retryable"], false);
    assert_eq!(error["details"]["reason"], "not_a_directory");
    assert_eq!(
        post(&app, &scope, batch, json!([blocked, last])).await,
        (status, error)
    );
    let project = workspace.scope_directory("project").unwrap();
    let blocked = json!({"path":"./work/材料 #1/saved/child"});
    let (status, error) = post(&app, &project, batch, json!([blocked, last])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error["message"],
        r#"An existing file at "work/材料 #1/saved" blocks directory creation."#
    );
    assert_eq!(fs::read(&note).unwrap(), b"original");
    assert!(!scope.root().join("work/notes").exists());

    let inputs = json!([first, last, first]);
    let (status, entries) = post(&app, &scope, batch, inputs.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let (_, a) = post(&app, &scope, single, first).await;
    let (_, b) = post(&app, &scope, single, last).await;
    assert_eq!(entries, json!([a, b, a]));
    assert_eq!(post(&app, &scope, batch, inputs).await, (status, entries));
    assert_eq!(fs::read(note).unwrap(), b"original");
}
