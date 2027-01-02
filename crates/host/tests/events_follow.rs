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

fn live_run() -> (tempfile::TempDir, Harness, Host) {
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
    (root, harness, host)
}

#[tokio::test]
async fn snapshot_poll_requires_a_complete_current_observation_of_an_active_run() {
    use serde_json::{json, Value};

    async fn read(app: &axum::Router, query: &str) -> Value {
        let request = Request::get(format!("/v1/runs/live{query}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert!(response.status().is_success());
        let body = axum::body::to_bytes(response.into_body(), 65536).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    let (_root, harness, host) = live_run();
    let app = host.router();
    let condition = |state: &aros_protocol::RunControlState| {
        format!(
            "?observed_revision={}&observed_event={}&observed_status={}",
            state.revision,
            state.last_event_seq.unwrap(),
            state.status.as_str()
        )
    };
    let current = harness.run_control_state("live").unwrap();
    let query = condition(&current);
    assert_eq!(read(&app, &query).await, json!({"unchanged": current}));
    let original = json!(harness.get_run("live").unwrap());
    for fallback in [
        "".to_owned(),
        "?observed_status=ready".to_owned(),
        format!("{query}&observed_stream=0"),
        format!("{query}&observed_stream=bad"),
        format!("{query}&observed_event=0"),
        format!("?observed_revision={}&observed_event=0&observed_status=ready", current.revision),
        query.replace("ready", "running"),
    ] {
        assert_eq!(read(&app, &fallback).await, original, "{fallback}");
    }
    harness
        .send_input("live", Message::text("new", MessageRole::User, "Recheck"))
        .unwrap();
    assert_eq!(
        read(&app, &query).await,
        json!(harness.get_run("live").unwrap())
    );
    harness.pause("live").unwrap();
    let paused = condition(&harness.run_control_state("live").unwrap());
    assert_eq!(
        read(&app, &paused).await,
        json!(harness.get_run("live").unwrap())
    );
}

#[tokio::test]
async fn following_events_reads_a_commit_after_the_initial_history() {
    let (_root, harness, host) = live_run();
    let response = host
        .clone()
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

    // Resume at the current end. A finite download must stay empty, while
    // the live reader must wake after an actual wait with no buffered events.
    let request = |follow| {
        Request::get(format!("/v1/runs/live/events?follow={follow}&after=0"))
            .header("Last-Event-ID", received_id)
            .body(Body::empty())
            .unwrap()
    };
    let history = host.clone().router().oneshot(request(false)).await.unwrap();
    let live = host.router().oneshot(request(true)).await.unwrap();
    assert!(history.status().is_success() && live.status().is_success());
    let mut resumed = live.into_body().into_data_stream();
    assert!(
        tokio::time::timeout(Duration::from_millis(25), resumed.next())
            .await
            .is_err()
    );
    harness
        .send_input(
            "live",
            Message::text("after-idle", MessageRole::User, "New condition"),
        )
        .unwrap();
    assert!(history
        .into_body()
        .into_data_stream()
        .next()
        .await
        .is_none());
    let next = tokio::time::timeout(Duration::from_secs(5), resumed.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let frame = std::str::from_utf8(&next).unwrap();
    assert_eq!(field(frame, "event:"), Some("input_received"));
    let data: serde_json::Value = serde_json::from_str(field(frame, "data:").unwrap()).unwrap();
    assert_eq!(data["seq"], received_id + 1);
    assert_eq!(data["data"]["message"]["message_id"], "after-idle");
}
