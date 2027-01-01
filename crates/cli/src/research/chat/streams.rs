//! Observe native Run events without putting model traffic on the input thread.
mod activity;
pub(super) use activity::saved_tool;

use super::super::{checked, display, field, number, reply, Result};
use super::{projection::Projection, Observation, ResearchApi, Value};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Default)]
struct Reply {
    actor: String,
    text: String,
    canonical: bool,
}

pub(super) struct Streams {
    // The poller owns the set. A slow event stream only locks its own reply.
    replies: HashMap<String, Arc<Mutex<Reply>>>,
    stop: Arc<AtomicBool>,
    updates: SyncSender<Observation>,
    api: ResearchApi,
}

impl Streams {
    pub fn new(api: ResearchApi, stop: Arc<AtomicBool>, updates: SyncSender<Observation>) -> Self {
        Self {
            replies: HashMap::new(),
            stop,
            updates,
            api,
        }
    }

    pub fn observe(&mut self, session: &Value, received: u64) {
        let Some(runs) = session["runs"].as_array() else {
            return;
        };
        let mut pending = HashSet::new();
        for run in runs {
            let id = field(run, "id");
            if id.is_empty() {
                continue;
            }
            if !reply::active_main(run) {
                if run["consumed"] == false || run["consumed"] == 0 {
                    pending.insert(id);
                }
                continue;
            }
            pending.insert(id);
            if self.replies.contains_key(id) {
                continue;
            }
            let id = id.to_owned();
            let author = field(run, "actor");
            let actor = display::actor(author).to_owned();
            let reply = Arc::new(Mutex::new(Reply {
                actor: author.to_owned(),
                ..Reply::default()
            }));
            self.replies.insert(id.clone(), reply.clone());
            let api = self.api.clone();
            let stop = self.stop.clone();
            let updates = self.updates.clone();
            thread::spawn(move || follow(api, id, actor, reply, stop, updates));
        }
        // The workspace is fetched after the message page. It may already
        // show a finished run whose publication is still on the next page.
        if received >= super::super::last_message_seq(session) {
            self.replies
                .retain(|id, reply| pending.contains(id.as_str()) || Arc::strong_count(reply) > 1);
        }
    }

    /// Keep the durable domain message authoritative; avoid printing the exact
    /// same authored text twice when its live response was already displayed.
    pub fn message(&mut self, message: &Value, decisions: &Value, inline: bool) -> Option<String> {
        let id = field(message, "source_run_id");
        // Decisions and progress messages share a run with its later response.
        if !id.is_empty() && matches!(field(message, "kind"), "response" | "branch_result") {
            let mut reply = self.replies.entry(id.into()).or_default().lock().unwrap();
            if !reply.actor.is_empty() && reply.actor != field(message, "actor") {
                return Some(display::render_message(message, false, decisions, inline));
            }
            reply.canonical = true;
            let streamed = std::mem::take(&mut reply.text);
            let _ = self.updates.send(Observation::StreamEnd(id.to_owned()));
            drop(reply);
            let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
            if !streamed.is_empty()
                && !message["sources"]
                    .as_array()
                    .is_some_and(|sources| !sources.is_empty())
                && blocks.iter().all(|b| b["type"] == "text")
                && blocks
                    .iter()
                    .map(|b| field(b, "text"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    == streamed
            {
                let files = display::published_files(message, inline)
                    .collect::<Vec<_>>()
                    .join("\n");
                return (!files.is_empty()).then_some(files);
            }
        }
        Some(display::render_message(message, false, decisions, inline))
    }
}

#[test]
fn stream_retention_follows_publication_and_the_message_cursor() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let (updates, _receiver) = std::sync::mpsc::sync_channel(1);
    let mut streams = Streams::new(api, Arc::default(), updates);
    let mut session = serde_json::json!({
        "runs":[{"id":"unpublished","status":"completed","consumed":0}],
        "conversation":[{"seq":201}]
    });
    for id in ["unpublished", "late", "closed", "draining"] {
        streams
            .replies
            .entry(id.into())
            .or_default()
            .lock()
            .unwrap()
            .text = "回复".into();
    }
    let worker = streams.replies["draining"].clone();
    streams.observe(&session, 200);
    let reply = serde_json::json!({
        "source_run_id":"late", "actor":"Agent2", "kind":"response",
        "content":[{"type":"text", "text":"回复"}]
    });
    assert_eq!(streams.message(&reply, &Value::Null, false), None);
    streams.observe(&session, 201);
    assert_eq!(streams.replies.len(), 2);
    assert!(streams.replies.contains_key("draining"));
    assert!(streams.replies.contains_key("unpublished"));
    drop(worker);
    session["runs"][0]["consumed"] = true.into();
    streams.observe(&session, 201);
    assert!(streams.replies.is_empty());
}

#[test]
fn repeated_live_text_does_not_hide_a_new_attachment() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let (updates, _receiver) = std::sync::mpsc::sync_channel(3);
    let mut streams = Streams::new(api, Arc::default(), updates);
    let mut message = serde_json::json!({
        "source_run_id":"main", "actor":"Agent2", "kind":"response",
        "content":[{"type":"text", "text":"Updated"}]
    });
    let mut send = |message: &Value| {
        streams.replies.insert(
            "main".into(),
            Arc::new(Mutex::new(Reply {
                actor: "Agent2".into(),
                text: "Updated".into(),
                canonical: false,
            })),
        );
        streams.message(message, &Value::Null, true)
    };
    assert_eq!(send(&message), None);
    message["outputs"] = serde_json::json!({"files":[{"mode":"current","path":"study/fit.csv"}]});
    assert_eq!(
        send(&message).as_deref(),
        Some("File (current): study/fit.csv")
    );
    message["step_ordinal"] = 3.into();
    message["outputs"] = serde_json::json!({"files":[{"mode":"snapshot",
        "path":"live.csv","snapshot_path":"deliverables/光谱.csv","snapshot_id":"original"}]});
    assert_eq!(
        send(&message).as_deref(),
        Some("Snapshot · deliverables/光谱.csv  /outputs 3")
    );
}

fn follow(
    api: ResearchApi,
    id: String,
    actor: String,
    reply: Arc<Mutex<Reply>>,
    stop: Arc<AtomicBool>,
    updates: SyncSender<Observation>,
) {
    let mut cursor = None;
    let mut projection = Projection::default();
    let mut tools = activity::Tools::default();
    let mut previous_error = String::new();
    let mut retry = Duration::from_millis(500);
    while !stop.load(Ordering::Acquire) {
        if reply.lock().unwrap().canonical {
            break;
        }
        let result = (|| -> Result<bool> {
            if cursor.is_none() {
                let state = api.reply_request(&id, &["state"], None)?;
                if matches!(
                    field(&state, "status"),
                    "completed" | "cancelled" | "failed"
                ) {
                    return Ok(true);
                }
                cursor = state["stream_after_seq"]
                    .as_u64()
                    .or_else(|| state["last_event_seq"].as_u64());
                if cursor.is_none() {
                    // Older Hosts provide the watermark only in their snapshot.
                    let run = api.reply_request(&id, &[], None)?;
                    cursor = Some(
                        run["stream_after_seq"]
                            .as_u64()
                            .unwrap_or(number(&run, "last_event_seq")?),
                    );
                }
            }
            let response = checked(
                api.client
                    .get(api.reply_url(&id, &["events"])?)
                    .query(&[
                        ("after", cursor.unwrap().to_string()),
                        ("follow", "true".into()),
                    ])
                    .send()?,
            )?;
            let mut reader = BufReader::new(response);
            let mut line = String::new();
            let mut data = String::new();
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(true);
                }
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    return Ok(false);
                }
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(value) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    continue;
                }
                if !line.is_empty() || data.is_empty() {
                    continue;
                }
                let event: Value = serde_json::from_str(&data)?;
                data.clear();
                let seq = number(&event, "seq")?;
                if seq <= cursor.unwrap() {
                    continue;
                }
                let payload = &event["data"];
                let kind = field(&event, "kind");
                let activity = tools.observe(&id, &actor, kind, payload);
                let mut reply = reply.lock().unwrap();
                if reply.canonical {
                    return Ok(true);
                }
                let output = match kind {
                    "turn_started" | "model_attempt_failed" => {
                        projection = Projection::default();
                        reply.text.clear();
                        Some(Observation::StreamEnd(id.clone()))
                    }
                    "model_delta" => {
                        let text = projection.append(field(payload, "text_delta"));
                        reply.text.push_str(&text);
                        if !text.is_empty() {
                            Some(Observation::Delta {
                                id: id.clone(),
                                actor: actor.clone(),
                                text,
                            })
                        } else if payload["repeated_output"] == true {
                            Some(Observation::Text(vec![format!(
                                "{actor} · The model is repeating itself. The request is still running."
                            )]))
                        } else {
                            None
                        }
                    }
                    "status_changed" if field(payload, "status") == "cancelled" => {
                        Some(Observation::StreamEnd(id.clone()))
                    }
                    "completed" | "failed" => Some(Observation::StreamEnd(id.clone())),
                    _ => activity,
                };
                // Keep ordering with a domain message that arrives concurrently.
                // A full output queue backpressures only this observation worker.
                if let Some(output) = output {
                    if updates.send(output).is_err() {
                        return Ok(true);
                    }
                }
                drop(reply);
                cursor = Some(seq);
                retry = Duration::from_millis(500);
                previous_error.clear();
                if matches!(kind, "completed" | "failed")
                    || (kind == "status_changed" && field(payload, "status") == "cancelled")
                {
                    return Ok(true);
                }
            }
        })();
        match result {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                let (_, text) = reply::request_failure(error.as_ref());
                if text != previous_error {
                    if updates.send(Observation::Error(format!("{actor}: live updates interrupted; reconnecting from the saved position.\n{text}"))).is_err() { break; }
                    previous_error = text;
                }
            }
        }
        let mut left = retry;
        while !stop.load(Ordering::Acquire) && !left.is_zero() {
            let interval = left.min(Duration::from_millis(100));
            thread::sleep(interval);
            left -= interval;
        }
        retry = (retry * 2).min(Duration::from_secs(10));
    }
}
