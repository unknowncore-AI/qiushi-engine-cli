use super::super::{field, reply, wait};
use super::{views::View, Outbox, Pending, ResearchApi, Value};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread,
};

pub(super) enum Action {
    Send(Pending),
    Inspect(View, Arc<Value>),
    Retry(Option<Pending>),
}

pub(super) enum Completion {
    Sent(Pending, Value),
    Rejected(String),
    Failed(Pending, String),
    Text(String),
    Progress(String),
}

pub(super) struct Actions {
    sender: mpsc::Sender<Action>,
    commands: mpsc::Receiver<Completion>,
    views: mpsc::Receiver<Completion>,
    pending_commands: VecDeque<&'static str>,
    loading: usize,
    outbox: Outbox,
}

impl Actions {
    pub fn start(api: ResearchApi, session: String, outbox: Outbox) -> Self {
        let (sender, actions) = mpsc::channel();
        let (results, commands) = mpsc::channel();
        let (inspect, requests) = mpsc::channel::<(u64, View, Arc<Value>)>();
        let (texts, views) = mpsc::channel();
        let write_epoch = Arc::new(AtomicU64::new(0));
        let read_epoch = write_epoch.clone();
        let read_api = api.clone();
        let read_session = session.clone();
        thread::spawn(move || {
            let mut branches = super::overview::Branches::default();
            for (dispatched, view, decisions) in requests {
                let progress = matches!(view, View::Progress);
                let mut result =
                    view.clone()
                        .read(&read_api, &read_session, &decisions, &mut branches);
                if result.is_ok()
                    && view.is_live_snapshot()
                    && read_epoch.load(Ordering::Acquire) != dispatched
                {
                    result = view.read(&read_api, &read_session, &decisions, &mut branches);
                }
                let completion = match result {
                    Ok(text) if progress => Completion::Progress(text),
                    Ok(text) => Completion::Text(text),
                    Err(error) => Completion::Text(error.to_string()),
                };
                if texts.send(completion).is_err() {
                    break;
                }
            }
        });
        let delivered = outbox.clone();
        thread::spawn(move || {
            while let Ok(action) = actions.recv() {
                let result = match action {
                    // A view must follow earlier writes (e.g. /answer then /history),
                    // but a slow view must never hold up the next message or pause.
                    Action::Inspect(view, decisions) => {
                        let at = write_epoch.load(Ordering::Acquire);
                        if inspect.send((at, view, decisions)).is_err() {
                            break;
                        }
                        continue;
                    }
                    Action::Send(request) => {
                        let out = send(&api, &delivered, request);
                        write_epoch.fetch_add(1, Ordering::AcqRel);
                        out
                    }
                    Action::Retry(previous) => {
                        let request = if let Some(previous) = previous {
                            api.workspace(&session).and_then(|snapshot| {
                                if reply::current(&snapshot).map(|run| field(run, "id"))
                                    == previous.reply.as_deref()
                                {
                                    Ok(previous)
                                } else {
                                    Err("The active reply changed. /retry-send retrieves the previous command's result; it does not retry another reply.".into())
                                }
                            })
                        } else {
                            Pending::retry_reply(&api, &session)
                        };
                        match request {
                            Ok(request) => {
                                let out = send(&api, &delivered, request);
                                write_epoch.fetch_add(1, Ordering::AcqRel);
                                out
                            }
                            Err(error) => Completion::Text(error.to_string()),
                        }
                    }
                };
                if results.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            sender,
            commands,
            views,
            pending_commands: VecDeque::new(),
            loading: 0,
            outbox,
        }
    }

    pub fn submit(&mut self, action: Action) -> super::Result<()> {
        let activity = match &action {
            Action::Send(request) => {
                self.outbox.retain(request)?;
                Some("sending")
            }
            Action::Retry(_) => Some("retrying"),
            Action::Inspect(..) => None,
        };
        self.sender
            .send(action)
            .map_err(|_| "Conversation command delivery stopped")?;
        if let Some(activity) = activity {
            self.pending_commands.push_back(activity);
        } else {
            self.loading += 1;
        }
        Ok(())
    }

    pub fn can_leave(&self, full_screen: bool) -> bool {
        // Inline clients still need the requested output, even after stdin closes.
        self.pending_commands.is_empty() && (full_screen || self.loading == 0)
    }

    pub fn activity(&self) -> Option<&'static str> {
        self.pending_commands
            .front()
            .copied()
            .or((self.loading > 0).then_some("loading"))
    }

    pub fn next_result(&mut self) -> super::Result<Option<Completion>> {
        match self.commands.try_recv() {
            Ok(result) => {
                self.pending_commands.pop_front();
                return Ok(Some(result));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err("Conversation command delivery stopped".into());
            }
        }
        match self.views.try_recv() {
            Ok(completion) => {
                self.loading -= 1;
                Ok(Some(completion))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Conversation view loading stopped".into())
            }
        }
    }
}

fn send(api: &ResearchApi, outbox: &Outbox, request: Pending) -> Completion {
    if let Err(error) = outbox.retain(&request) {
        return Completion::Failed(
            request,
            format!("Could not retain the unsent command: {error}"),
        );
    }
    let delivery = request.send(api);
    let accepted = delivery.is_ok();
    match delivery.and_then(|receipt| {
        request.continue_after_message(api)?;
        Ok(receipt)
    }) {
        Ok(value) => match outbox.acknowledge(&request) {
            Ok(()) => Completion::Sent(request, value),
            Err(error) => Completion::Failed(request, format!("The server accepted this command; its local copy could not be cleared: {error}")),
        },
        Err(error) => {
            let Some(failure) = error.downcast_ref::<crate::ApiFailure>() else {
                return Completion::Failed(request, error.to_string());
            };
            let mut text = match failure.status {
                reqwest::StatusCode::BAD_REQUEST
                    if request.path.last().is_some_and(|area| area == "goals")
                        && failure.code.as_deref() == Some("invalid_request") =>
                {
                    // Resending the same expected revision can never resolve a conflict.
                    format!(
                        "{failure}\nRead /goal and use /revise to edit the current objective.\nUnapplied edit\n{}",
                        field(&request.body, "goal")
                    )
                }
                reqwest::StatusCode::BAD_REQUEST
                    if request.answer_id().is_some()
                        && failure.code.as_deref() == Some("invalid_request") =>
                {
                    failure.to_string()
                }
                reqwest::StatusCode::CONFLICT if request.reply.is_some() => {
                    format!("{failure}\nThe reply state changed. /retry reads the current state again.")
                }
                _ if accepted && super::super::resume_conflict(failure) => {
                    "Message accepted. Session state changed. Check /status before resuming.".into()
                }
                _ if request.body["action"] == "resume" && super::super::resume_conflict(failure) => {
                    format!("{failure}\nResume rejected. Check /status before using /resume again.")
                }
                _ if request.path.last().is_some_and(|area| area == "loops") => {
                    match wait::start_conflict(error.as_ref()) {
                        Some(wait::StartConflict::ControlChanged) => {
                            format!("{failure}\nStart rejected. Check /status before using /start again.")
                        }
                        Some(wait::StartConflict::Superseded) => {
                            format!("{failure}\nSee /history for the earlier study.")
                        }
                        None => return Completion::Failed(request, error.to_string()),
                    }
                }
                _ => return Completion::Failed(request, error.to_string()),
            };
            if let Err(error) = outbox.acknowledge(&request) {
                text.push_str(&format!("\nCould not clear the rejected command: {error}"));
            }
            Completion::Rejected(text)
        },
    }
}

#[test]
fn blocked_history_allows_correction_then_pause() -> super::Result<()> {
    use axum::{routing::get, Json, Router};
    use serde_json::json;
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    let server = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let base = format!("http://{}/", listener.local_addr()?).parse()?;
    let (started, reading) = mpsc::channel();
    let release = Arc::new(Notify::new());
    let resume = release.clone();
    let app = Router::new()
        .route(
            "/auth/session",
            get(|| async { Json(json!({"user":{"id":"me"}})) }),
        )
        .route(
            "/v1/research/sessions/s/messages",
            get(move || async move {
                started.send(()).unwrap();
                resume.notified().await;
                Json(json!({"items":[]}))
            })
            .post(|| async { Json(json!("corrected")) }),
        )
        .route(
            "/v1/research/sessions/s/control",
            axum::routing::post(|| async { Json(json!("paused")) }),
        );
    server.spawn(async move { axum::serve(listener, app).await.unwrap() });

    let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
    let root = tempfile::tempdir()?;
    let outbox = Outbox::open(&api, &json!({"id":"s"}), root.path())?;
    let mut actions = Actions::start(api, "s".into(), outbox.clone());
    actions.submit(Action::Inspect(View::History(None), Arc::new(Value::Null)))?;
    reading.recv_timeout(Duration::from_secs(3))?;
    for line in ["Only include B", "/pause"] {
        actions.submit(Action::Send(super::command(
            "s",
            line,
            None,
            &Value::Null,
            None,
        )?))?;
    }
    assert!(!actions.can_leave(true));
    let next = |actions: &mut Actions| -> super::Result<Completion> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(result) = actions.next_result()? {
                return Ok(result);
            }
            assert!(Instant::now() < deadline, "command blocked by history");
            thread::sleep(Duration::from_millis(1));
        }
    };
    for expected in ["corrected", "paused"] {
        assert!(matches!(next(&mut actions)?, Completion::Sent(_, value) if value == expected));
    }
    assert!(outbox.pending()?.is_empty());
    assert_eq!(actions.activity(), Some("loading"));
    assert!(actions.can_leave(true));
    assert!(!actions.can_leave(false));
    release.notify_one();
    assert!(
        matches!(next(&mut actions)?, Completion::Text(text) if text == "No earlier messages.")
    );
    assert_eq!(actions.activity(), None);
    assert!(actions.can_leave(false));
    Ok(())
}

#[test]
fn slow_goal_view_refreshes_after_concurrent_revise() -> super::Result<()> {
    use axum::{
        routing::{get, post},
        Json, Router,
    };
    use serde_json::json;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tokio::sync::Notify;

    let server = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let base = format!("http://{}/", listener.local_addr()?).parse()?;
    let (started, reading) = mpsc::channel();
    let release = Arc::new(Notify::new());
    let resume = release.clone();
    let current = Arc::new(Mutex::new("v1 objective".to_owned()));
    let goal_read = current.clone();
    let goal_write = current.clone();
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let stall_first = first.clone();
    let app = Router::new()
        .route(
            "/auth/session",
            get(|| async { Json(json!({"user":{"id":"me"}})) }),
        )
        .route(
            "/v1/research/sessions/s",
            get(move || {
                let goal_read = goal_read.clone();
                let resume = resume.clone();
                let started = started.clone();
                let stall_first = stall_first.clone();
                async move {
                    let text = goal_read.lock().unwrap().clone();
                    if stall_first.swap(false, Ordering::AcqRel) {
                        let _ = started.send(());
                        resume.notified().await;
                    }
                    Json(json!({"id":"s","goal":text,"original_goal":"v1 objective","goal_revision":2}))
                }
            }),
        )
        .route(
            "/v1/research/sessions/s/goals",
            post(move |Json(body): Json<Value>| {
                let goal_write = goal_write.clone();
                async move {
                    let updated = body["goal"].as_str().unwrap_or_default().to_owned();
                    *goal_write.lock().unwrap() = updated.clone();
                    Json(json!({"id":"s","status":"running","goal":updated,"goal_revision":2}))
                }
            }),
        );
    server.spawn(async move { axum::serve(listener, app).await.unwrap() });

    let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
    let root = tempfile::tempdir()?;
    let outbox = Outbox::open(&api, &json!({"id":"s"}), root.path())?;
    let mut actions = Actions::start(api, "s".into(), outbox);
    actions.submit(Action::Inspect(View::Goal, Arc::new(Value::Null)))?;
    reading.recv_timeout(Duration::from_secs(3))?;
    actions.submit(Action::Send(Pending::new(
        &["sessions", "s", "goals"],
        json!({"goal":"v2 revised objective","expected_revision":1,"reason":"test"}),
    )))?;
    let next = |actions: &mut Actions| -> super::Result<Completion> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(result) = actions.next_result()? {
                return Ok(result);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for completion"
            );
            thread::sleep(Duration::from_millis(1));
        }
    };
    assert!(
        matches!(next(&mut actions)?, Completion::Sent(_, value) if value["goal"] == "v2 revised objective")
    );
    release.notify_one();
    assert!(
        matches!(next(&mut actions)?, Completion::Text(text) if text.contains("v2 revised objective"))
    );
    Ok(())
}
