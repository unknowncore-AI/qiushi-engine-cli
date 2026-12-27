use aros_execution::LocalExecutor;
use aros_harness::{Harness, HarnessOptions};
use aros_host::Host;
use aros_protocol::*;
use aros_storage::StoreConfig;
use axum::{body::Body, http::Request, routing::post, Json, Router};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

#[cfg(unix)]
#[path = "../../storage/tests/support/postgres.rs"]
mod postgres;

#[tokio::test]
async fn saving_a_missing_key_resumes_the_original_run() {
    resume_waits(StoreConfig::default()).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
async fn saving_a_missing_key_resumes_the_original_run_on_postgres() {
    use aros_storage::{BackendConfig, PostgresConfig, TlsMode};
    let pg = postgres::Pg::launch();
    let reference = "AROS_HOST_PG_CONNECTION_RECOVERY";
    std::env::set_var(
        reference,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    resume_waits(StoreConfig {
        namespace: "connection_recovery".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: reference.into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 5000,
        }),
    })
    .await;
}

async fn resume_waits(storage: StoreConfig) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| async move {
        tx.send(body["model"].as_str().unwrap().to_owned()).unwrap();
        Json(json!({"choices":[{"message":{"role":"assistant","content":"Done."},"finish_reason":"stop"}]}))
    }));
    let provider = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let executor =
        Arc::new(LocalExecutor::open(dir.path().join("work"), dir.path().join("exec")).unwrap());
    let open = || {
        Harness::open_with_storage(
            dir.path().join("harness.sqlite"),
            executor.clone(),
            HarnessOptions::default(),
            storage.clone(),
        )
        .unwrap()
    };
    let model = |name: &str, connection: &str| ModelConfig {
        model: name.into(),
        base_url: base_url.clone(),
        credential_ref: Some(format!("connection:{connection}")),
        provider_options: [("streaming".into(), json!(false))].into(),
        ..Default::default()
    };
    let harness = open();
    for (id, first) in [("direct", "account"), ("fallback", "other")] {
        harness
            .submit_run(RunSpec {
                run_id: id.into(),
                scope: Scope {
                    user_id: "user".into(),
                    workspace_id: "project".into(),
                    ..Default::default()
                },
                domain: DomainRef {
                    id: id.into(),
                    ..Default::default()
                },
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                model: model(id, first),
                fallback_models: if first == "other" {
                    vec![model("alternate", "account")]
                } else {
                    vec![]
                },
                messages: vec![Message::text(
                    "input",
                    MessageRole::User,
                    "Compare two estimates.",
                )],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            harness.drive(id).await.unwrap().waiting_reason.as_deref(),
            Some("configuration")
        );
    }
    drop(harness);
    let harness = open();
    let host = Host::new(harness.clone(), executor.clone());
    let saved = ModelConnectionWrite {
        connection_id: "account".into(),
        label: "Account".into(),
        api_key: Some("local-only".into()),
        model: ModelConfig {
            base_url,
            model: "default".into(),
            ..Default::default()
        },
    };
    let response = host
        .router()
        .oneshot(
            Request::put("/v1/models")
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&saved).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    tokio::time::timeout(Duration::from_secs(5), async {
        for (id, index) in [("direct", 0), ("fallback", 1)] {
            let changed = harness.event_notify_for(id).unwrap();
            loop {
                let next = changed.notified();
                tokio::pin!(next);
                next.as_mut().enable();
                let state = harness.get_run(id).unwrap();
                if state.status == RunStatus::Completed {
                    assert_eq!((state.turn_count, state.model_index), (1, index));
                    break;
                }
                next.await;
            }
        }
    })
    .await
    .unwrap();
    let mut names = [requests.try_recv().unwrap(), requests.try_recv().unwrap()];
    names.sort();
    assert_eq!(names, ["alternate", "direct"]);
    assert!(requests.try_recv().is_err());
    provider.abort();
}
