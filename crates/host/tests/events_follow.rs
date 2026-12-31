use aros_execution::LocalExecutor;
use aros_harness::Harness;
use aros_host::Host;
use aros_protocol::{Message, MessageRole, ModelConfig, RunSpec, Scope};
use axum::{body::Body, http::Request};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

#[tokio::test]
async fn following_events_reads_a_commit_after_the_initial_history() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("exec")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness
        .submit_run(RunSpec {
            run_id: "live".into(),
            scope: Scope { user_id: "owner".into(), workspace_id: "study".into(), ..Default::default() },
            model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "unused".into(), ..Default::default() },
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            messages: vec![Message::text("initial", MessageRole::User, "Start the study")],
            ..Default::default()
        })
        .unwrap();

    let host = Host::new(harness.clone(), executor);
    let response = host
        .router()
        .oneshot(
            Request::get("/v1/runs/live/events?follow=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    let mut body = response.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(5), body.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("event:created"));

    harness
        .send_input("live", Message::text("follow-up", MessageRole::User, "Continue the study"))
        .unwrap();
    let input_event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let chunk = body.next().await.unwrap().unwrap();
            let text = String::from_utf8_lossy(&chunk);
            if text.contains("event:input_received") {
                break text.into_owned();
            }
        }
    })
    .await
    .unwrap();
    assert!(input_event.contains("follow-up"));
}
