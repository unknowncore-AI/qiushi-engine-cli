use aros_execution::LocalExecutor;
use aros_harness::Harness;
use aros_host::Host;
use aros_protocol::{SnapshotFileStatus, WorkspaceSnapshotRequest};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, sync::Arc};
use tower::ServiceExt;

#[tokio::test]
async fn inspect_preserves_declarations_and_replays_the_original_capture_over_sse() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("files"), root.path().join("state")).unwrap(),
    );
    let session = executor.workspace().root().join("session");
    let path = "deliverables/报告 1%.txt";
    fs::create_dir_all(session.join("deliverables")).unwrap();
    fs::create_dir_all(session.join("work")).unwrap();
    fs::write(session.join(path), b"original").unwrap();
    let host = Host::new(
        Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap(),
        executor.clone(),
    );
    let app = host.router();
    let request = json!({"relative_path":"session", "command_id":"publish-step"});
    let payload = json!({
        "snapshot":request,
        "paths":[path, format!("work/{path}"), "deliverables", path, "../outside"]
    });
    let inspect = |accept: &str| {
        Request::post("/v1/workspace/snapshots/inspect")
            .header("accept", accept)
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap()
    };
    let response = app
        .clone()
        .oneshot(inspect("application/json"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(
        result["files"],
        json!([
            {"path":path,"status":"file"},
            {"path":format!("work/{path}"),"status":"missing"},
            {"path":"deliverables","status":"not_file"},
            {"path":path,"status":"file"},
            {"path":"../outside","status":"unavailable"}
        ])
    );

    // The live workspace now contains the same name only at the other address.
    fs::rename(
        session.join("deliverables"),
        session.join("work/deliverables"),
    )
    .unwrap();
    let response = app.oneshot(inspect("text/event-stream")).await.unwrap();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let stream = std::str::from_utf8(&body).unwrap();
    assert!(stream.lines().any(|line| line == "event: snapshot"));
    let data = stream
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(data).unwrap(), result);
    let receipt = executor
        .snapshot(&serde_json::from_value(request).unwrap())
        .unwrap();
    assert_eq!(serde_json::to_value(&receipt).unwrap(), result["snapshot"]);
    assert_eq!(receipt.files, 1);
}

#[test]
fn a_saved_capture_distinguishes_absent_entries_from_unreadable_history() {
    use SnapshotFileStatus::{File, Missing, Unavailable};

    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let workspace = root.path().join("files");
    let (request, receipt) = {
        let executor = LocalExecutor::open(&workspace, &state).unwrap();
        fs::write(workspace.join("a"), b"first").unwrap();
        fs::write(workspace.join("b"), b"second").unwrap();
        let request = WorkspaceSnapshotRequest {
            relative_path: ".".into(),
            command_id: Some("before-restart".into()),
            ..Default::default()
        };
        let receipt = executor.snapshot(&request).unwrap();
        (request, receipt)
    };
    let executor = LocalExecutor::open(&workspace, &state).unwrap();
    let inspect = || {
        let inspected = executor
            .inspect_snapshot(&request, vec!["a".into(), "c".into(), "b".into()])
            .unwrap();
        assert_eq!(inspected.snapshot, receipt);
        inspected
            .files
            .into_iter()
            .map(|check| check.status)
            .collect::<Vec<_>>()
    };
    let store = state.join("snapshots");
    let blob = store
        .join("blobs")
        .join(format!("{:x}", Sha256::digest(b"first")));
    fs::write(&blob, b"x").unwrap();
    assert_eq!(inspect(), [Unavailable, Missing, File]);
    fs::remove_file(blob).unwrap();
    assert_eq!(inspect(), [Unavailable, Missing, File]);
    fs::remove_file(
        store
            .join("manifests")
            .join(format!("{}.json", receipt.snapshot_id)),
    )
    .unwrap();
    assert_eq!(inspect(), [Unavailable; 3]);
    assert_eq!(executor.snapshot(&request).unwrap(), receipt);
    let mut changed = request;
    changed.exclude.push("b".into());
    assert!(executor
        .inspect_snapshot(&changed, vec!["a".into()])
        .is_err());
}

#[cfg(unix)]
#[test]
fn inspection_follows_only_links_within_the_capture() {
    use std::os::unix::fs::symlink;
    use SnapshotFileStatus::{File, Missing, NotFile, Unavailable};

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("files");
    let executor = LocalExecutor::open(&workspace, root.path().join("state")).unwrap();
    fs::create_dir_all(workspace.join("nested")).unwrap();
    fs::write(workspace.join("nested/result"), b"").unwrap();
    symlink("nested", workspace.join("link")).unwrap();
    symlink("result", workspace.join("nested/alias")).unwrap();
    symlink("loop", workspace.join("loop")).unwrap();
    symlink("../outside", workspace.join("external")).unwrap();
    let request = WorkspaceSnapshotRequest {
        relative_path: ".".into(),
        command_id: Some("links".into()),
        ..Default::default()
    };
    let paths = [
        "./nested/result",
        "nested/alias",
        "link/alias",
        "link/result/file",
        "link/missing",
        "loop",
        "external",
        ".",
    ];
    for _ in 0..2 {
        let result = executor
            .inspect_snapshot(&request, paths.into_iter().map(String::from).collect())
            .unwrap();
        assert_eq!(
            result.files.iter().map(|f| f.status).collect::<Vec<_>>(),
            [
                File,
                File,
                File,
                NotFile,
                Missing,
                Unavailable,
                Unavailable,
                NotFile
            ]
        );
    }
    let receipt = executor.snapshot(&request).unwrap();
    let view = executor
        .snapshot_view(&receipt.snapshot_id, executor.workspace())
        .unwrap();
    for path in &paths[..3] {
        assert_eq!(view.open_read(path).unwrap().metadata().unwrap().len(), 0);
    }
}

#[tokio::test]
async fn only_a_new_restore_prepares_workspace_parents() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("files"), root.path().join("state")).unwrap(),
    );
    let workspace = executor.workspace().root();
    fs::write(workspace.join("note"), "original").unwrap();
    let saved = executor.snapshot(&WorkspaceSnapshotRequest::default()).unwrap();
    let app = Host::new(
        Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap(),
        executor.clone(),
    ).router();
    let restore = |snapshot: &str, command: &str, target: &str| {
        let request = json!({"snapshot_id": snapshot, "command_id": command, "target_root": target});
        app.clone().oneshot(Request::post(format!("/v1/workspace/snapshots/{snapshot}/restore"))
            .header("content-type", "application/json")
            .body(Body::from(request.to_string())).unwrap())
    };
    let id = saved.snapshot_id.as_str();
    let original = restore(id, "fork", "new/group/session").await.unwrap();
    assert_eq!(original.status(), StatusCode::OK);
    let receipt = to_bytes(original.into_body(), 4096).await.unwrap();
    let note = workspace.join("new/group/session/note");
    assert_eq!(fs::read_to_string(&note).unwrap(), "original");
    fs::write(&note, "updated").unwrap();

    for command in ["fork", ""] {
        let rejected = restore(id, command, "other/group/session").await.unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert!(!workspace.join("other").exists());
    }
    let missing = restore(&"0".repeat(64), "gone", "other/session").await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(!workspace.join("other").exists());

    fs::rename(workspace.join("new"), workspace.join("moved")).unwrap();
    let replay = restore(id, "fork", "new/group/session").await.unwrap();
    assert_eq!(to_bytes(replay.into_body(), 4096).await.unwrap(), receipt);
    assert!(!workspace.join("new").exists());
    assert_eq!(fs::read_to_string(workspace.join("moved/group/session/note")).unwrap(), "updated");
}
