use aros_execution::LocalExecutor;
use aros_harness::Harness;
use aros_host::Host;
use aros_protocol::{Message, MessageRole, ModelConfig, RunSpec, Scope};
use axum::{body::Body, http::Request};
use futures_util::StreamExt;
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

fn field<'a>(frame: &'a str, prefix: &str) -> Option<&'a str> {
    frame
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(str::trim_start)
}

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
            scope: Scope {
                user_id: "owner".into(),
                workspace_id: "study".into(),
                ..Default::default()
            },
            model: ModelConfig {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "unused".into(),
                ..Default::default()
            },
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            messages: vec![Message::text(
                "initial",
                MessageRole::User,
                "Start the study",
            )],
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
    let first = std::str::from_utf8(&first).unwrap();
    assert_eq!(field(first, "event:"), Some("created"));
    let first_id = field(first, "id:").unwrap().parse::<u64>().unwrap();

    harness
        .send_input(
            "live",
            Message::text("follow-up", MessageRole::User, "Continue the study"),
        )
        .unwrap();
    let input_event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let chunk = body.next().await.unwrap().unwrap();
            let text = String::from_utf8_lossy(&chunk);
            if field(&text, "event:") == Some("input_received") {
                break text.into_owned();
            }
        }
    })
    .await
    .unwrap();
    let received_id = field(&input_event, "id:").unwrap().parse::<u64>().unwrap();
    assert!(received_id > first_id);
    let event: serde_json::Value =
        serde_json::from_str(field(&input_event, "data:").unwrap()).unwrap();
    assert_eq!(event["seq"], received_id);
    assert!(event.to_string().contains("follow-up"));
}
