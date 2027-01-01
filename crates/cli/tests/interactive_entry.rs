#![cfg(target_os = "linux")]

mod support;

use axum::{extract::Request, http::StatusCode, response::IntoResponse, Json, Router};
use serde_json::json;
use std::{
    fs::OpenOptions,
    sync::{Arc, Mutex},
};

// Exercise the actual binary with terminal stdin and stdout. A pipe would
// exercise automation even when the user omitted the run subcommand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_request_after_creation_depends_on_the_entry_point() {
    let starts = Arc::new(Mutex::new(Vec::new()));
    let observed = starts.clone();
    let app = Router::new().fallback(move |request: Request| {
        let observed = observed.clone();
        async move {
            match request.uri().path() {
                "/v1/capabilities" => Json(json!({"protocol":1,"workspace_root":"workspace",
                    "workspace_mode":"single","tools":[],"model_providers":[]}))
                .into_response(),
                "/v1/research/sessions" => {
                    observed.lock().unwrap().push(request.uri().to_string());
                    Json(json!({"id":"study"})).into_response()
                }
                path if path.starts_with("/v1/research/sessions/study/") => {
                    observed.lock().unwrap().push(request.uri().to_string());
                    // End the request before joining the live workspace. A failed
                    // Spirit handoff must not fall through to a second launch.
                    StatusCode::CONFLICT.into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("model.json"),
        r#"{"model":"local","base_url":"http://localhost"}"#,
    )
    .unwrap();
    for (args, route) in [(&["Study"][..], "spirit"), (&["run", "Study"][..], "loops")] {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/ptmx")
            .unwrap();
        let output = support::cli()
            .env_clear()
            .env("HOME", root.path())
            .current_dir(root.path())
            .args(["--host", &host])
            .args(args)
            .args(["--model-file", "model.json"])
            .stdin(tty.try_clone().unwrap())
            .stdout(tty)
            .output()
            .unwrap();
        let query = if route == "loops" { "?view=receipt" } else { "" };
        assert_eq!(
            std::mem::take(&mut *starts.lock().unwrap()),
            [
                format!("/v1/research/sessions{query}"),
                format!("/v1/research/sessions/study/{route}{query}"),
            ],
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    server.abort();
}
