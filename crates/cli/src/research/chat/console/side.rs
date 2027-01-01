//! Progress is a saved document. Only Copilot has its own per-user conversation.
use super::super::{display, field, overview, ResearchApi, Result, Value};
use super::Tone;
use serde_json::json;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Channel {
    Observe,
    Discuss,
}

pub(super) struct Thread {
    pub(super) lines: Vec<(Tone, String)>,
    pub(super) last_id: Option<String>,
    pub(super) confirmed_command_id: Option<String>,
    pub(super) last_answer: Option<usize>,
    pub(super) older: Option<u64>,
    pub(super) running: bool,
    pub(super) running_id: Option<String>,
}

pub(super) fn load(api: &ResearchApi, id: &str, channel: Channel) -> Result<Vec<(Tone, String)>> {
    if channel == Channel::Discuss {
        return Ok(read_thread(api, id, None, None)?.lines);
    }
    let page = api.request(&["sessions", id, "progress"], &[], None)?;
    if page["session_id"] != id {
        return Err("Could not match this view to the current study.".into());
    }
    Ok(overview::progress_lines(&page))
}

pub(super) fn read_thread(
    api: &ResearchApi,
    id: &str,
    before: Option<u64>,
    confirm: Option<&str>,
) -> Result<Thread> {
    let mut query = vec![("limit", "40".to_owned())];
    if let Some(cursor) = before {
        query.push(("before", cursor.to_string()));
    } else if let Some(command) = confirm {
        query.push(("confirm", command.to_owned()));
    }
    let page = api.request(&["sessions", id, "copilot"], &query, None)?;
    if page["session_id"] != id {
        return Err("Could not match this conversation to the current study.".into());
    }
    let mut thread = conversation(&page)?;
    thread.confirmed_command_id = confirm
        .filter(|&id| before.is_none() && page["confirmed_command_id"] == id)
        .map(str::to_owned);
    Ok(thread)
}

fn reference(item: &Value) -> Option<String> {
    Some(match field(item, "kind") {
        "step" => format!("Step {}", item["ordinal"].as_u64()?),
        "message" => format!("Message #{}", item["seq"].as_u64()?),
        "file" | "output" => display::plain(item["path"].as_str()?),
        "run" => format!("Run {}", display::plain(item["run_id"].as_str()?)),
        _ => return None,
    })
}

pub(super) fn conversation(page: &Value) -> Result<Thread> {
    let items = page["items"]
        .as_array()
        .ok_or("Missing Copilot conversation.")?;
    let mut lines = Vec::new();
    let mut running_id = None;
    let mut last_answer = None;
    if items.is_empty() {
        lines.push((Tone::Muted, "Questions here stay out of Chat.".into()));
    }
    for message in items {
        if !lines.is_empty() {
            lines.push((Tone::Normal, String::new()));
        }
        let (tone, mut label) = match field(message, "actor") {
            "human" => (Tone::Title, "You".to_owned()),
            "copilot" => (Tone::Brand, "Copilot".to_owned()),
            _ => return Err("Unknown sender in Copilot conversation.".into()),
        };
        last_answer = (message["actor"] == "copilot").then_some(lines.len());
        if last_answer.is_some() {
            if let Some(step) = message["step_ordinal"].as_u64() {
                label.push_str(&format!(" · Step {step}"));
            }
            match field(message, "state") {
                "running" => {
                    // An answer has an ID even when its model run has not started yet.
                    running_id = Some(
                        message["id"]
                            .as_str()
                            .ok_or("Missing answer ID.")?
                            .to_owned(),
                    );
                    label.push_str(" · Answering…")
                }
                "failed" => label.push_str(" · Failed"),
                "stopped" => label.push_str(" · Stopped"),
                _ => {}
            }
        }
        lines.push((tone, label));
        if let Some(refs) = message["refs"].as_array() {
            lines.extend(
                refs.iter()
                    .filter_map(reference)
                    .map(|s| (Tone::Muted, format!("  · {s}"))),
            );
        }
        let text = display::plain(field(message, "content"));
        if !text.is_empty() {
            let body = match (field(message, "actor"), field(message, "state")) {
                ("human", _) => Tone::Question,
                (_, "complete") => Tone::Reply,
                _ => Tone::Normal,
            };
            lines.push((body, text));
        }
        lines.extend(
            display::plain(field(&message["error"], "message"))
                .lines()
                .map(|s| (Tone::Star, s.to_owned())),
        );
    }
    Ok(Thread {
        lines,
        last_id: items
            .last()
            .and_then(|item| item["id"].as_str())
            .map(str::to_owned),
        confirmed_command_id: None,
        last_answer,
        older: page["next_cursor"].as_u64(),
        running: running_id.is_some(),
        running_id,
    })
}

pub(super) fn stop(api: &ResearchApi, id: &str, answer_id: &str) -> Result<String> {
    let answer = api.command(
        &["sessions", id, "copilot", answer_id, "stop"],
        json!({}),
        None,
    )?;
    Ok(match field(&answer, "state") {
        "stopped" => "Copilot stopped.",
        "complete" => "Copilot already answered.",
        "failed" => "The answer failed.",
        "running" => "Stopping Copilot…",
        _ => return Err("Could not confirm the answer status.".into()),
    }
    .into())
}

pub(super) fn ask(
    api: &ResearchApi,
    id: &str,
    channel: Channel,
    question: &str,
    command_id: String,
) -> Result<Option<String>> {
    if channel != Channel::Discuss {
        return Err("Progress is read-only. Ask Copilot instead.".into());
    }
    if question.trim().is_empty() {
        return Err("Enter a question for Copilot.".into());
    }
    // Use the scoped session route, never the Main outbox or a Loop control.
    let result = api.command(
        &["sessions", id, "copilot"],
        json!({"text": question}),
        Some(command_id),
    )?;
    if result["answer"]["actor"] != "copilot" {
        return Err(
            "Question not confirmed. Check the Copilot conversation before resending.".into(),
        );
    }
    // Track a live reply immediately. A slow transcript refresh must not
    // allow a second question to be sent while the first is running.
    let answer = &result["answer"];
    Ok(if answer["state"] == "running" {
        Some(
            answer["id"]
                .as_str()
                .ok_or("Missing answer ID.")?
                .to_owned(),
        )
    } else {
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[(Tone, String)]) -> Vec<&str> {
        lines.iter().map(|(_, line)| line.as_str()).collect()
    }

    #[test]
    fn copilot_shows_context_and_preserves_partial_answers() {
        let page = json!({"next_cursor":7, "items": [
            {"actor":"human", "content":"检查这条记录", "refs":[{"kind":"step","ordinal":0}]},
            {"actor":"copilot", "step_ordinal":0, "state":"failed", "content":"First line\n  second",
             "error":{"message":"Missing\u{1b} file"}},
            {"actor":"copilot", "id":"answer", "run_id":null, "state":"running", "content":""}
        ]});
        let thread = conversation(&page).unwrap();
        assert_eq!(thread.older, Some(7));
        assert!(thread.running);
        assert_eq!(thread.running_id.as_deref(), Some("answer"));
        assert_eq!(
            text(&thread.lines),
            [
                "You",
                "  · Step 0",
                "检查这条记录",
                "",
                "Copilot · Step 0 · Failed",
                "First line\n  second",
                "Missing file",
                "",
                "Copilot · Answering…"
            ]
        );
    }

    #[test]
    fn only_the_copilot_route_receives_questions() -> Result<()> {
        use axum::{
            extract::Query,
            routing::{get, post},
            Json, Router,
        };
        use std::collections::HashMap;

        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/", listener.local_addr()?).parse()?;
        let app = Router::new()
            .route(
                "/v1/research/sessions/S/progress",
                get(|| async {
                    Json(json!({"session_id":"S","record":{"landscape":{"summary":"Saved only"}}}))
                }),
            )
            .route(
                "/v1/research/sessions/S/copilot",
                get(|Query(params): Query<HashMap<String,String>>| async move {
                    if params.get("before").is_some_and(|v| v == "7") {
                        return Json(json!({"session_id":"S","items":[{"actor":"human","content":"Earlier"}]}));
                    }
                    Json(json!({"session_id":"S","next_cursor":7,"items":[{"actor":"human","content":"Why?"}]}))
                })
                .post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["text"], "Why?");
                    assert_eq!(body["command_id"], "question-1");
                    Json(json!({"answer":{"actor":"copilot","id":"answer","state":"running"}}))
                }),
            )
            .route(
                "/v1/research/sessions/S/copilot/answer/stop",
                post(|Json(body): Json<Value>| async move {
                    assert!(body["command_id"].is_string());
                    Json(json!({"actor":"copilot","state":"stopped"}))
                }),
            );
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        assert!(load(&api, "S", Channel::Observe)?
            .iter()
            .any(|(_, s)| s == "Saved only"));
        assert!(ask(&api, "S", Channel::Observe, "Why?", "question-1".into()).is_err());
        assert_eq!(
            ask(&api, "S", Channel::Discuss, "Why?", "question-1".into())?.as_deref(),
            Some("answer")
        );
        assert_eq!(text(&load(&api, "S", Channel::Discuss)?), ["You", "Why?"]);
        let older = read_thread(&api, "S", Some(7), None)?;
        assert_eq!(text(&older.lines), ["You", "Earlier"]);
        assert!(older.older.is_none());
        assert_eq!(stop(&api, "S", "answer")?, "Copilot stopped.");
        Ok(())
    }
}
