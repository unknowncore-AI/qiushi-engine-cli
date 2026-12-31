mod form;
mod projection;
mod streams;
use streams::Streams;
mod actions;
use actions::{Action, Actions, Completion};
pub(super) mod console;
pub(crate) use console::demo::demo;
mod outbox;
mod overview;
mod views;
use super::{display, field, number, reply, ChatArgs, Cursor, ResearchApi, Result, Value};
use console::{Console, Input};
use outbox::Outbox;
use serde_json::json;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use uuid::Uuid;

const HELP: &str = "Sessions   /new  /switch  /exit   (other studies keep running)
Study      /study  /goal  /revise  /progress  /status  /budget  /steps [count]  /decisions
Views      /views  /observe  /sessions  /projects  /knowledge  /extensions  /env  /schedules
Files      /files [directory]  /results [directory]  /outputs [step [file number [current] [--offset N]]]
Chat       /history [before]  /answer <number> <text>  /choose <number>  /to <recipient>
Research   /start [steps]  /pause  /resume  /cancel  /retry-step
Commands   /jobs lists executions   /pause and /cancel affect the whole study
Delivery   /retry (reply)  /pending  /retry-send [id]  /discard-send <id>
Recipients Agent1, Agent2, Agent3, Agent4, Spirit or all

Views      F1 views   ← → switch   F2 trajectory   F7 Observer   F3 files   F4 results   Esc return\nPlots      ↑↓ point   PgUp / PgDn jump   p data or plot\nReading    Click chat for ↑↓ scroll   Wheel or PgUp / PgDn page   End follow\nDrafts     ↑↓ edit lines or recall messages   Ctrl+P / Ctrl+N include commands   Ctrl+O commands\nActivity   F5 tools and files   F6 inspect calls   Enter details   Esc back\nTrace      /trace [before]   /tool <number> [--raw | --offset N]   /tool <Turn file> <call number>\nTurn file  F3 open a Turn, then T and its call number. Example  /tool Step_2/Knowledge_1/Turn_1.md 1\nType / for common commands or keep typing to find any command. Use ↑↓ to select, Tab to complete or Esc to close.\nEnter sends. Alt+Enter adds a line.
Sending a message in a paused workspace also requests continuation.
Use // to send a leading slash. /exit or Ctrl+C detaches.";

pub(super) use console::Home;

fn select_recipient(line: &str, recipient: &mut Option<String>) -> String {
    let target = line.trim();
    let selected = |recipient: &Option<String>| {
        recipient
            .as_deref()
            .map(display::actor)
            .unwrap_or("automatic")
            .to_owned()
    };
    if target.eq_ignore_ascii_case("all") {
        *recipient = None;
    } else if let Some(actor) = ["SessionSpirit", "Agent1", "Agent2", "Agent3", "Agent4"]
        .into_iter()
        .find(|actor| {
            actor.eq_ignore_ascii_case(target) || display::actor(actor).eq_ignore_ascii_case(target)
        })
    {
        *recipient = Some(actor.into());
    } else {
        return format!(
            "Messages → {}\n/to all      Automatic routing\n/to Spirit   Spirit\n/to Agent1   Orchestrator\n/to Agent2   Constructor\n/to Agent3   Actuator\n/to Agent4   Preceptor",
            selected(recipient)
        );
    }
    format!("Messages → {}", selected(recipient))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolState {
    Active,
    Succeeded,
    Reported,
    Attention,
    Waiting,
}

impl ToolState {
    fn marker(self) -> &'static str {
        match self {
            Self::Active => "›",
            Self::Succeeded => "✓",
            Self::Reported => "↳",
            Self::Attention => "!",
            Self::Waiting => "…",
        }
    }
}

enum Observation {
    Workspace(Value, Option<String>, Vec<String>),
    Status(String),
    Text(Vec<String>),
    Error(String),
    Tool {
        run: String,
        call: String,
        text: String,
        state: ToolState,
    },
    Delta {
        id: String,
        actor: String,
        text: String,
    },
    StreamEnd(String),
}
struct Poller {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}
impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.thread().unpark();
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Pending {
    path: Vec<String>,
    body: Value,
    reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume_revision: Option<u64>,
}

fn resume_revision(session: &Value) -> Option<u64> {
    let domain = &session["execution_control"];
    if matches!(field(session, "status"), "cancelled" | "cancelling")
        || session["control"]["status"] == "pending"
        || domain["state"] == "cancelled"
        || (domain["state"] != "paused" && domain["interruption"].is_null())
    {
        return None;
    }
    domain["revision"].as_u64()
}

impl Pending {
    fn answer_id(&self) -> Option<&str> {
        match self.path.as_slice() {
            [area, id, action] if area == "decisions" && action == "resolve" => Some(id),
            _ => None,
        }
    }

    fn preview(&self, decisions: &Value) -> String {
        if let Some(run) = &self.reply {
            return match self.body["expected_revision"].as_u64() {
                Some(rev) => format!("/retry (reply {run}, revision {rev})"),
                None => format!("/retry (reply {run})"),
            };
        }
        if let Some(id) = self.answer_id() {
            let decision = super::decision_by_id(decisions, id);
            let number = decision
                .map(display::question_ref)
                .unwrap_or_else(|| id.to_owned());
            if let Some(answers) = self.body["answers"].as_array() {
                let questions = decision
                    .and_then(|d| d["questions"].as_array())
                    .map_or(&[][..], Vec::as_slice);
                return format!("/choose {number}\n{}", form::summary(answers, questions));
            }
            return format!("/answer {number} {}", field(&self.body, "answer"));
        }
        match self.path.last().map(String::as_str) {
            Some("control") => match field(&self.body, "action") {
                "retry" => "/retry-step".into(),
                action => format!("/{action}"),
            },
            Some("loops") => match self.body["max_steps"].as_u64() {
                Some(steps) => format!("/start {steps}"),
                None => "/start".into(),
            },
            Some("goals") => format!("/revise · {}", field(&self.body, "goal")),
            Some("messages") => {
                let text = field(&self.body, "text");
                let action = if self.resume_revision.is_some() {
                    " (and resume)"
                } else {
                    ""
                };
                match self.body["recipient"].as_str() {
                    Some(to) => format!("You → {}{action}: {text}", display::actor(to)),
                    None => format!("You{action}: {text}"),
                }
            }
            _ => self.path.join("/"),
        }
    }

    fn new(path: &[&str], mut body: Value) -> Self {
        body["command_id"] = json!(Uuid::new_v4().to_string());
        Self {
            path: path.iter().map(|value| (*value).to_owned()).collect(),
            body,
            reply: None,
            resume_revision: None,
        }
    }
    fn bind_continuation(&mut self, after_message: Option<u64>, revision: Option<u64>) {
        let target = self.path.last().map(String::as_str);
        if target == Some("messages") {
            self.resume_revision = after_message;
        } else if target == Some("loops")
            || (target == Some("control") && self.body["action"] == "resume")
        {
            if let Some(revision) = revision {
                self.body["expected_domain_revision"] = revision.into();
            }
        }
    }
    fn retry_reply(api: &ResearchApi, session: &str) -> Result<Self> {
        let (run, revision) = api.reply_to_retry(session)?;
        let mut command = Self::new(&[], json!({"expected_revision":revision}));
        command.reply = Some(run);
        Ok(command)
    }
    fn send(&self, api: &ResearchApi) -> Result<Value> {
        if let Some(run) = &self.reply {
            return api.reply_request(run, &["resume"], Some(&self.body));
        }
        if let [_, session, endpoint] = self.path.as_slice() {
            if endpoint == "control" && self.body["action"] == "resume" {
                return api.control_request(
                    session,
                    "resume",
                    self.body["expected_domain_revision"].as_u64(),
                    field(&self.body, "command_id"),
                );
            }
        }
        api.request(
            &self.path.iter().map(String::as_str).collect::<Vec<_>>(),
            &[],
            Some(&self.body),
        )
    }
    fn continue_after_message(&self, api: &ResearchApi) -> Result<()> {
        if let ([_, session, _], Some(revision)) = (self.path.as_slice(), self.resume_revision) {
            let id = format!("{}:resume", field(&self.body, "command_id"));
            if let Err(error) = api.control_request(session, "resume", Some(revision), &id) {
                if error
                    .downcast_ref::<crate::ApiFailure>()
                    .is_some_and(super::resume_conflict)
                {
                    if api.workspace(session).is_ok_and(|now| {
                        now["execution_control"]["revision"].as_u64() > Some(revision)
                            && now["execution_control"]["state"] == "running"
                            && now["execution_control"]["interruption"].is_null()
                            && !matches!(
                                field(&now, "status"),
                                "paused" | "cancelled" | "cancelling"
                            )
                            && now["control"]["status"] != "pending"
                    }) {
                        return Ok(());
                    }
                    return Err(error);
                }
                return Err(
                    format!("Message accepted. Could not confirm continuation. {error}").into(),
                );
            }
        }
        Ok(())
    }
}

enum Navigation {
    New(super::Scope, Option<String>),
    Open(Box<Opened>),
    Exit,
}

// A switch is ready only after both the workspace and the account's pending
// commands have been read. Neither read should dismantle the current chat.
pub(super) struct Opened {
    snapshot: Value,
    state: std::path::PathBuf,
    outbox: Outbox,
    pending: usize,
}

impl Opened {
    fn read(
        api: &ResearchApi,
        id: &str,
        state: &std::path::Path,
        from_list: bool,
    ) -> Result<Box<Self>> {
        let snapshot = api.chat_workspace(id)?;
        if snapshot["id"] != id {
            return Err("The service returned a different session.".into());
        }
        if from_list && !snapshot["deleted_at"].is_null() {
            return Err("This study has moved to the trash.".into());
        }
        number(&snapshot, "last_event_seq")?;
        let outbox = Outbox::open(api, &snapshot, state)?;
        let pending = outbox.pending()?.len();
        Ok(Box::new(Self {
            snapshot,
            state: state.to_owned(),
            outbox,
            pending,
        }))
    }

    fn direct(
        api: &ResearchApi,
        id: &str,
        state: &std::path::Path,
        data_dir: Option<&std::path::Path>,
    ) -> Result<Box<Self>> {
        Self::read(api, id, state, false).map_err(|error| {
            let (_, message) = reply::request_failure(error.as_ref());
            let resume = api.resume_command(id, data_dir);
            format!(
                "Could not open session {}. {message}\nReturn with {resume}",
                display::plain(id)
            )
            .into()
        })
    }

    pub(super) fn selected(
        api: &ResearchApi,
        id: &str,
        state: &std::path::Path,
    ) -> Result<Box<Self>> {
        Self::read(api, id, state, true).map_err(|error| {
            let (_, message) = reply::request_failure(error.as_ref());
            format!("Could not open {}. {message}", display::plain(id)).into()
        })
    }

    pub(super) fn join(
        self: Box<Self>,
        api: ResearchApi,
        data_dir: Option<&std::path::Path>,
        drafts: &mut Drafts,
    ) -> Result<()> {
        let args = super::chat_args(field(&self.snapshot, "id"));
        run(api, args, data_dir, drafts, Some(self))
    }
}

// Temporary visits from the objective editor share the same terminal and drafts.
#[derive(Default)]
pub(super) struct Drafts {
    sessions: std::collections::HashMap<String, console::SessionDraft>,
}

pub(super) fn run(
    api: ResearchApi,
    mut args: ChatArgs,
    data_dir: Option<&std::path::Path>,
    drafts: &mut Drafts,
    initial: Option<Box<Opened>>,
) -> Result<()> {
    let data_dir = data_dir.map(std::path::absolute).transpose()?;
    let data_dir = data_dir.as_deref();
    let mut current = match initial {
        Some(session) => session,
        None => {
            let state = crate::service::client_state_dir(api.managed.as_deref().or(data_dir))?;
            Opened::direct(&api, &args.session, &state, data_dir)?
        }
    };
    while let Some(next) = conversation(&api, &mut args, data_dir, drafts, *current)? {
        args.session = field(&next.snapshot, "id").to_owned();
        args.result = None;
        args.to = None;
        current = next;
    }
    Ok(())
}

fn new_study(
    api: &ResearchApi,
    scope: super::Scope,
    project_label: Option<String>,
    data_dir: Option<&std::path::Path>,
    state: &std::path::Path,
    drafts: &mut Drafts,
) -> Result<Option<Box<Opened>>> {
    let mut task = super::Goal {
        user: Some(scope.user_id),
        workspace: Some(scope.workspace_id),
        project: scope.project_id,
        mode: "discovery".into(),
        ..Default::default()
    };
    match super::home::read(
        api,
        &mut task,
        data_dir,
        project_label,
        drafts,
        super::Entry::Prepare,
    )? {
        super::home::Choice::Start(goal) => {
            task.input.goal = Some(goal);
            let id = super::prepare_study(api, task)
                .map_err(|error| format!("Could not start the new study. {error}"))?;
            Opened::direct(api, &id, state, data_dir).map(Some)
        }
        super::home::Choice::Resume(next) => Ok(Some(next)),
        super::home::Choice::Exit => Ok(None),
    }
}

struct Study {
    event: u64,
    scope: Value,
    messages: u64,
    execution_revision: Option<u64>,
    main_id: Option<String>,
    main_revision: Option<u64>,
    goal: (Option<u64>, Value),
    continuation: Option<u64>,
    execution: Option<Value>,
    decisions: Arc<Value>,
}

impl Study {
    // Control is read separately from the session. A new event may arrive
    // with an older control, and a replacement Run starts its own revisions.
    fn reconcile(&self, snapshot: &mut Value) -> Result<bool> {
        let event = number(snapshot, "last_event_seq")?;
        if event < self.event {
            return Ok(false);
        }
        let main = &snapshot["main_run"];
        let control = snapshot.get("execution_control");
        let unavailable = control.is_some_and(Value::is_null);
        let behind = snapshot["execution_control"]["revision"].as_u64() < self.execution_revision;
        if event == self.event {
            let messages = super::last_message_seq(snapshot);
            let same_run = main["id"].as_str() == self.main_id.as_deref();
            if messages < self.messages
                || snapshot["goal_revision"].as_u64() < self.goal.0
                || (same_run && main["revision"].as_u64() < self.main_revision)
                || (self.main_id.is_some() && main["id"].is_null())
            {
                return Ok(false);
            }
            if behind
                && !unavailable
                && messages == self.messages
                && same_run
                && main["revision"].as_u64() == self.main_revision
                && snapshot["goal_revision"].as_u64() == self.goal.0
            {
                return Ok(false);
            }
        }
        if !unavailable && (behind || control.is_none()) {
            if let Some(known) = &self.execution {
                snapshot["execution_control"] = known.clone();
            }
        }
        Ok(true)
    }

    fn apply(&mut self, snapshot: &mut Value, console: &mut Console) -> Result<Option<String>> {
        if !self.reconcile(snapshot)? {
            return Ok(None);
        }
        let summary = display::status(snapshot);
        console.update(snapshot);
        console.status(views::status_line(snapshot, &summary));
        *self = Self::take(snapshot, self.execution_revision)?;
        Ok(Some(summary))
    }

    fn take(snapshot: &mut Value, confirmed: Option<u64>) -> Result<Self> {
        Ok(Self {
            event: number(snapshot, "last_event_seq")?,
            scope: snapshot["scope"].take(),
            messages: super::last_message_seq(snapshot),
            execution_revision: snapshot["execution_control"]["revision"]
                .as_u64()
                .or(confirmed),
            main_id: snapshot["main_run"]["id"].as_str().map(str::to_owned),
            main_revision: snapshot["main_run"]["revision"].as_u64(),
            continuation: resume_revision(snapshot),
            execution: snapshot.get_mut("execution_control").map(Value::take),
            goal: (snapshot["goal_revision"].as_u64(), snapshot["goal"].take()),
            decisions: Arc::new(snapshot["decisions"].take()),
        })
    }
}

fn conversation(
    api: &ResearchApi,
    args: &mut ChatArgs,
    data_dir: Option<&std::path::Path>,
    drafts: &mut Drafts,
    opened: Opened,
) -> Result<Option<Box<Opened>>> {
    let Opened {
        mut snapshot,
        state,
        outbox,
        pending,
    } = opened;
    let status = api.conversation_status(&snapshot);
    let mut cursor = Cursor {
        events: number(&snapshot, "last_event_seq")?,
        messages: super::last_message_seq(&snapshot),
        status: status.clone(),
        decisions: display::decision_states(&snapshot),
        ..Default::default()
    };
    let (updates, receiver) = mpsc::sync_channel(16);
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let paused = Arc::new(AtomicBool::new(false));
    let poll_api = api.clone();
    let poll_ms = args.poll_ms;
    let session_id = args.session.clone();
    let status_line = views::status_line(&snapshot, &status);
    let mut console = Console::open()?;
    let mut resume = api.resume_command(&args.session, data_dir);
    if cfg!(windows) && super::routing::needs_powershell(&resume) {
        resume.insert_str(0, "PowerShell: ");
    }
    let full = !args.inline
        && console.workspace(
            api,
            &snapshot,
            &resume,
            args.result.as_deref(),
            state.clone(),
        )?;
    if args.result.is_some() && !full {
        return Err(
            "Opening a result in the results view requires an interactive terminal.".into(),
        );
    }
    if let Some(draft) = drafts.sessions.remove(&args.session) {
        console.restore_session(draft, &mut args.to);
    } else if full && api.shared.is_none() {
        console.seed_history(&snapshot);
    }
    console.status(status_line);
    cursor.panel = full.then(|| Arc::new(console::Panel::new(&snapshot)));
    if !full {
        console.opening(&display::opening(&snapshot, &status, &api.command_prefix()))?;
        console.write(&format!(
            "Type / for commands  ·  /exit to detach\nReturn with {resume}"
        ))?;
    } else {
        if let Some((_, details)) = status.split_once('\n') {
            console.write(details)?;
        }
        if snapshot["archived"] == true {
            console.write("Archived")?;
        }
        if !snapshot["deleted_at"].is_null() {
            console.write("In research trash")?;
        }
    }
    let mut study = Study::take(&mut snapshot, None)?;
    let initial = snapshot;
    let poller = Poller {
        stop,
        paused: paused.clone(),
        thread: thread::spawn(move || {
            let mut cursor = cursor;
            let mut streams = Streams::new(poll_api.clone(), signal.clone(), updates.clone());
            streams.observe(&initial, cursor.messages);
            drop(initial);
            let mut last_error = String::new();
            while !signal.load(Ordering::Acquire) {
                if paused.load(Ordering::Acquire) {
                    thread::park();
                    continue;
                }
                let mut next = cursor.clone();
                match poll_api.poll_update(&session_id, &mut next, !last_error.is_empty()) {
                    Ok(update) => {
                        let mut lines: Vec<String> = update
                            .messages
                            .iter()
                            .filter_map(|message| {
                                streams.message(message, update.decisions(), !full)
                            })
                            .collect();
                        if let Some(snapshot) = update.snapshot {
                            streams.observe(&snapshot, next.messages);
                            let mut lines = update.lines;
                            let detail = if lines.first() == Some(&next.status) {
                                let status = lines.remove(0);
                                Some(
                                    status
                                        .split_once('\n')
                                        .map_or(String::new(), |(_, text)| text.to_owned()),
                                )
                            } else {
                                None
                            };
                            if updates
                                .send(Observation::Workspace(snapshot, detail, lines))
                                .is_err()
                            {
                                break;
                            }
                        }
                        if !last_error.is_empty() {
                            lines.insert(0, "Conversation updates resumed.".into());
                            last_error.clear();
                        }
                        if !lines.is_empty() && updates.send(Observation::Text(lines)).is_err() {
                            break;
                        }
                        cursor = next;
                    }
                    Err(error) => {
                        let (_, message) = reply::request_failure(error.as_ref());
                        if message != last_error {
                            if updates
                                .send(Observation::Status("Reconnecting…".into()))
                                .is_err()
                            {
                                break;
                            }
                            if updates
                                .send(Observation::Error(format!(
                                    "Could not update session {session_id}. {message}\nExisting conversation and reading position are retained."
                                )))
                                .is_err()
                            {
                                break;
                            }
                            last_error = message;
                        }
                    }
                }
                if !last_error.is_empty() || (!cursor.more_events && !cursor.more_messages) {
                    thread::park_timeout(Duration::from_millis(poll_ms));
                }
            }
        }),
    };
    let recipient = &mut args.to;
    let mut actions = Actions::start(api.clone(), args.session.clone(), outbox.clone());
    if pending > 0 {
        console.write(&format!("{pending} unconfirmed commands retained on this device. /pending lists them; /retry-send repeats the original command identity."))?;
    }
    let mut closing = None;
    let next_session = loop {
        for update in receiver.try_iter().take(64) {
            match update {
                Observation::Workspace(mut snapshot, detail, lines) => {
                    // Keep status and decision notices with their snapshot.
                    // Chat messages have their own cursor and arrive separately.
                    if let Some(summary) = study.apply(&mut snapshot, &mut console)? {
                        if let Some(detail) = detail {
                            if !full {
                                console.write(&summary)?;
                            }
                            if !detail.is_empty() {
                                console.write(&detail)?;
                            }
                        }
                        for line in lines {
                            console.write(&line)?;
                        }
                    }
                }
                Observation::Status(text) => console.status(text),
                Observation::Text(lines) => {
                    for text in lines {
                        console.write(&text)?;
                    }
                }
                Observation::Error(error) => console.write(&error)?,
                Observation::Tool {
                    run,
                    call,
                    text,
                    state,
                } => {
                    console.tool(&run, &call, &text, state)?;
                }
                Observation::Delta { id, actor, text } => console.stream(&id, &actor, &text)?,
                Observation::StreamEnd(id) => console.finish_stream(&id)?,
            }
        }
        while let Some(completed) = actions.next_result()? {
            match completed {
                Completion::Text(text) => console.inspect(&text)?,
                Completion::Progress(text) => console.inspect_progress(&text)?,
                Completion::Sent(request, mut value) => {
                    let summary =
                        if value["id"] == args.session && value.get("goal_revision").is_some() {
                            study.apply(&mut value, &mut console)?
                        } else {
                            Some(display::status(&value))
                        };
                    if request.reply.is_some() {
                        console.write("Continuing the current reply.")?;
                    } else if request.answer_id().is_some() {
                        console.write(&format!(
                            "Answer recorded for {}.",
                            display::question_ref(&value)
                        ))?;
                    } else if request.path.last().is_some_and(|part| part != "messages") {
                        if let Some(summary) = summary {
                            console.write(&summary)?;
                        }
                    }
                    poller.thread.thread().unpark();
                }
                Completion::Rejected(error) => {
                    console.send_error(&error)?;
                    poller.thread.thread().unpark();
                }
                Completion::Failed(request, error) => {
                    console.send_error(&format!(
                        "{error}\nUse /retry-send {} to retry with the original command ID.",
                        field(&request.body, "command_id")
                    ))?;
                }
            }
        }
        if let Some(next) = closing.take() {
            if !actions.can_leave(full) {
                closing = Some(next);
                thread::sleep(Duration::from_millis(30));
                continue;
            }
            match next {
                Navigation::Exit => break None,
                Navigation::Open(session) => break Some(session),
                Navigation::New(scope, project) => {
                    // An objective editor may temporarily revisit this conversation.
                    // Share the drafts, but retain the original view and observation cursor.
                    drafts.sessions.insert(
                        args.session.clone(),
                        console.session_draft(recipient.clone()),
                    );
                    poller.paused.store(true, Ordering::Release);
                    console.suspend_workspace()?;
                    let (next, error) =
                        match new_study(api, scope, project, data_dir, &state, drafts) {
                            Ok(next) => (next, None),
                            Err(error) => (None, Some(error.to_string())),
                        };
                    console.resume_workspace(error.as_deref())?;
                    if let Some(draft) = drafts.sessions.remove(&args.session) {
                        console.restore_session(draft, recipient);
                    }
                    if next.is_some() {
                        break next;
                    }
                    poller.paused.store(false, Ordering::Release);
                    poller.thread.thread().unpark();
                    continue;
                }
            }
        }
        let label = recipient
            .as_deref()
            .map(|name| format!("You → {}", display::actor(name)))
            .unwrap_or_else(|| "You".into());
        let prompt = if console.form.is_some() {
            " Answer › ".to_owned()
        } else if let Some(activity) = actions.activity() {
            format!(" {label} ({activity}) › ")
        } else if full && study.continuation.is_some() {
            format!(" {label} (send & resume) › ")
        } else {
            format!(" {label} › ")
        };
        let input = console.read(&prompt)?;
        if let Some(next) = console.navigation(actions.can_leave(full)) {
            closing = Some(next);
            continue;
        }
        let line = match input {
            Input::Waiting => continue,
            Input::Exit => {
                closing = Some(Navigation::Exit);
                continue;
            }
            Input::Line(line) if console.editing_goal() => {
                if let Some(request) = console.finish_goal(&args.session, &line) {
                    actions.submit(Action::Send(request))?;
                } else {
                    console.write("Objective unchanged.")?;
                }
                continue;
            }
            Input::Line(line) if line.trim().is_empty() => continue,
            Input::Line(line) => line,
        };
        let line = if line.starts_with('/') && !line.starts_with("//") {
            line.trim_end()
        } else {
            line.as_str()
        };
        if line == "/exit" || line == "/quit" {
            closing = Some(Navigation::Exit);
            if !actions.can_leave(full) {
                console.write("Finishing submitted commands before disconnecting…")?;
            }
            continue;
        }
        if console.form.is_some() {
            if let Some(request) = console.form_input(&study.decisions, line)? {
                actions.submit(Action::Send(request))?;
            }
            continue;
        }
        if matches!(line, "/new" | "/switch") {
            if !full {
                console.write("Open the full terminal workspace to change studies.")?;
            } else if api
                .shared
                .as_ref()
                .is_some_and(|route| route.session.is_some())
            {
                console.write("Omit --shared-session to change studies.")?;
            } else if line == "/switch" {
                console.panel("/sessions");
            } else if api.shared.is_some() {
                console.write(&api.start_hint())?;
            } else {
                match super::scope::from_record(&study.scope) {
                    Ok(scope) => closing = Some(Navigation::New(scope, None)),
                    Err(error) => console.write(&error.to_string())?,
                }
            }
            continue;
        }
        if line == "/choose" || line.starts_with("/choose ") {
            let reference = line["/choose".len()..].trim();
            match form::Form::open(&study.decisions, reference) {
                Ok(form) => console.open_form(form)?,
                Err(error) => console.write(&error.to_string())?,
            }
            continue;
        }
        if line == "/revise" {
            match (full, study.goal.0, study.goal.1.as_str()) {
                (true, Some(revision), Some(text)) => console.edit_goal(revision, text),
                (false, _, _) => {
                    console.write("Open the terminal workspace to edit the objective.")?
                }
                _ => console.write("Current objective unavailable. Check /goal and reconnect.")?,
            }
            continue;
        }
        if line == "/help" {
            console.inspect(HELP)?;
            continue;
        }
        if line == "/to" || line.starts_with("/to ") {
            console.write(&select_recipient(&line[3..], recipient))?;
            continue;
        }
        if console.panel(line) {
            continue;
        }
        match views::View::parse(line) {
            Ok(Some(view)) => {
                actions.submit(Action::Inspect(view, study.decisions.clone()))?;
                continue;
            }
            Err(error) => {
                console.write(&error.to_string())?;
                continue;
            }
            Ok(None) => (),
        }
        if line == "/pending" {
            let records = outbox
                .pending()?
                .iter()
                .map(|request| {
                    format!(
                        "{}  {}",
                        field(&request.body, "command_id"),
                        request.preview(&study.decisions)
                    )
                })
                .collect::<Vec<_>>();
            console.write(&if records.is_empty() {
                "No unconfirmed commands.".into()
            } else {
                records.join("\n")
            })?;
            continue;
        }
        if let Some(id) = line.strip_prefix("/discard-send ") {
            if let Some(request) = outbox
                .pending()?
                .iter()
                .find(|request| field(&request.body, "command_id") == id.trim())
            {
                outbox.acknowledge(request)?;
                console.write("Removed the local unconfirmed copy. Any command already accepted by the server remains in effect.")?;
            } else {
                console.write("No matching retained command. /pending lists local copies.")?;
            }
            continue;
        }
        if matches!(line, "/retry" | "/retry-reply") {
            actions.submit(Action::Retry(
                outbox
                    .pending()?
                    .into_iter()
                    .rev()
                    .find(|request| request.reply.is_some()),
            ))?;
            continue;
        }
        let request = if line == "/retry-send" || line.starts_with("/retry-send ") {
            let id = line.strip_prefix("/retry-send").unwrap_or_default().trim();
            match outbox
                .pending()?
                .into_iter()
                .rev()
                .find(|request| id.is_empty() || field(&request.body, "command_id") == id)
            {
                Some(request)
                    if request.answer_id().is_some_and(|id| {
                        super::decision_by_id(&study.decisions, id).is_none()
                    }) =>
                {
                    console.write(
                        "No matching question in this session. The retained answer was not resent.",
                    )?;
                    continue;
                }
                Some(request) => request,
                None => {
                    console.write(
                        "No matching unconfirmed command. /pending shows retained inputs.",
                    )?;
                    continue;
                }
            }
        } else {
            match command(
                &args.session,
                line,
                recipient.as_deref(),
                &study.decisions,
                study.execution.as_ref(),
            ) {
                Ok(mut request) => {
                    if full {
                        let revision = study
                            .execution
                            .as_ref()
                            .and_then(|s| s["revision"].as_u64());
                        request.bind_continuation(study.continuation, revision);
                    }
                    request
                }
                Err(error) => {
                    console.write(&error.to_string())?;
                    continue;
                }
            }
        };
        actions.submit(Action::Send(request))?;
    };
    let retained = outbox.pending()?;
    if full {
        let draft = console.session_draft(args.to.clone());
        if next_session.is_none() || !retained.is_empty() {
            console.detach(&draft)?;
        }
        drafts.sessions.insert(args.session.clone(), draft);
    }
    if !retained.is_empty() {
        console.write(&format!("{} unconfirmed commands saved locally. Reopen this conversation and use /pending or /retry-send.", retained.len()))?;
    }
    drop(poller);
    if !full {
        console.write("Detached. Research remains in its current state.")?;
    }
    Ok(next_session)
}

fn command(
    session: &str,
    line: &str,
    recipient: Option<&str>,
    decisions: &Value,
    execution: Option<&Value>,
) -> Result<Pending> {
    let (command, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    match command {
        "/pause" | "/resume" | "/cancel" | "/retry-step" if argument.trim().is_empty() => {
            let action = if command == "/retry-step" {
                "retry"
            } else {
                &command[1..]
            };
            let body = if action == "resume" {
                super::resume_body(super::interruption_revision(execution)?)
            } else {
                json!({"action":action})
            };
            Ok(Pending::new(&["sessions", session, "control"], body))
        }
        "/start" => {
            let mut body = json!({});
            if !argument.trim().is_empty() {
                let steps = argument
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|steps| *steps > 0)
                    .ok_or("Use /start or /start <positive Step count>.")?;
                body["max_steps"] = steps.into();
            }
            Ok(Pending::new(&["sessions", session, "loops"], body))
        }
        "/answer" => {
            let (id, answer) = argument
                .trim()
                .split_once(' ')
                .filter(|(_, answer)| !answer.trim().is_empty())
                .ok_or("Use /answer <number> <answer>.")?;
            let id = super::decision_id(decisions, id)?;
            Ok(Pending::new(
                &["decisions", id, "resolve"],
                json!({"answer":answer}),
            ))
        }
        _ if line.starts_with('/') && !line.starts_with("//") => Err(
            "Unknown command. Use /help or type // to send a literal slash, e.g. //srv/data."
                .into(),
        ),
        _ => {
            let text = if line.starts_with("//") {
                &line[1..]
            } else {
                line
            };
            let mut body = json!({"text":text});
            if let Some(to) = recipient {
                body["recipient"] = if to == "Spirit" { "SessionSpirit" } else { to }.into();
            }
            Ok(Pending::new(&["sessions", session, "messages"], body))
        }
    }
}

#[cfg(test)]
mod answer_tests {
    #[test]
    fn late_polls_and_late_receipts_cannot_undo_newer_edits_or_controls() {
        let mut paused = serde_json::json!({"last_event_seq":9, "goal_revision":3,
            "scope":{"project_id":"moved"}, "goal":"revised", "execution_control":{"state":"paused","revision":7},
            "main_run":{"revision":4}, "conversation":[{"seq":12}]});
        let study = super::Study::take(&mut paused, None).unwrap();
        assert_eq!(study.goal.0, Some(3));
        assert_eq!(study.scope["project_id"], "moved");
        assert_eq!(study.continuation, Some(7));
        assert!(!study
            .reconcile(&mut serde_json::json!({"last_event_seq":8}))
            .unwrap());
        assert!(!study
            .reconcile(
                &mut serde_json::json!({"last_event_seq":9, "goal_revision":3,
                "execution_control":{"revision":6}, "main_run":{"revision":4},
                "conversation":[{"seq":12}]})
            )
            .unwrap());
        assert!(!study
            .reconcile(
                &mut serde_json::json!({"last_event_seq":9, "goal_revision":3,
                "execution_control":{"revision":7}, "main_run":{"revision":4},
                "conversation":[{"seq":11}]})
            )
            .unwrap());
        assert!(!study
            .reconcile(
                &mut serde_json::json!({"last_event_seq":9, "goal_revision":3,
                "execution_control":{"revision":7}, "main_run":{"revision":3},
                "conversation":[{"seq":12}]})
            )
            .unwrap());
        assert!(study
            .reconcile(
                &mut serde_json::json!({"last_event_seq":9, "goal_revision":3,
                "execution_control":{"revision":7}, "main_run":{"revision":4},
                "conversation":[{"seq":12}]})
            )
            .unwrap());
        assert!(study
            .reconcile(&mut serde_json::json!({"last_event_seq":10}))
            .unwrap());
    }

    use super::*;

    #[test]
    fn new_work_keeps_confirmed_pause_but_unavailable_control_cannot_resume() {
        let mut first = json!({"last_event_seq":9, "main_run":{"id":"spirit","revision":17},
            "execution_control":{"state":"paused","revision":7}});
        let study = super::Study::take(&mut first, None).unwrap();
        let mut next = json!({"last_event_seq":9, "main_run":{"id":"core","revision":1},
            "execution_control":{"state":"running","revision":6}});
        assert!(study.reconcile(&mut next).unwrap());
        assert_eq!(super::resume_revision(&next), Some(7));
        next["last_event_seq"] = json!(10);
        next["execution_control"] = json!({"state":"running","revision":5});
        assert!(study.reconcile(&mut next).unwrap());
        assert_eq!(super::resume_revision(&next), Some(7));

        next["execution_control"] = serde_json::Value::Null;
        assert!(study.reconcile(&mut next).unwrap());
        let offline = super::Study::take(&mut next, study.execution_revision).unwrap();
        assert_eq!(offline.continuation, None);
        next["execution_control"] = json!({"state":"paused","revision":6});
        assert!(!offline.reconcile(&mut next).unwrap());
        next["execution_control"] = json!({"state":"running","revision":8});
        assert!(offline.reconcile(&mut next).unwrap());
    }

    #[test]
    fn continuation_belongs_to_the_message_and_original_pause() {
        let mut session = json!({"execution_control":{"state":"paused","revision":8}});
        let mut recipient = None;
        assert!(select_recipient("", &mut recipient).contains("/to Spirit"));
        select_recipient("spirit", &mut recipient);
        let mut message = command(
            "here",
            "correction",
            recipient.as_deref(),
            &Value::Null,
            None,
        )
        .unwrap();
        message.bind_continuation(resume_revision(&session), Some(8));
        let saved: Pending =
            serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
        assert_eq!(saved.body["recipient"], "SessionSpirit");
        assert_eq!(saved.resume_revision, Some(8));
        assert!(saved.body.get("expected_domain_revision").is_none());
        let mut pause = command("here", "/pause", None, &Value::Null, None).unwrap();
        pause.bind_continuation(resume_revision(&session), Some(8));
        assert!(pause.resume_revision.is_none());
        session["control"] = json!({"status":"pending","action":"cancel"});
        assert_eq!(resume_revision(&session), None);
        session["control"] = Value::Null;
        session["execution_control"] = json!({"state":"running","revision":9});
        assert_eq!(resume_revision(&session), None);
        for line in ["/start", "/resume"] {
            let mut request = command(
                "here",
                line,
                None,
                &Value::Null,
                session.get("execution_control"),
            )
            .unwrap();
            request.bind_continuation(resume_revision(&session), Some(9));
            assert_eq!(request.body["expected_domain_revision"], 9);
        }
        session["execution_control"]["interruption"] = json!({"code":"process_restart"});
        assert_eq!(resume_revision(&session), Some(9));
        assert_eq!(saved.resume_revision, Some(8));
    }

    #[test]
    fn inline_resume_keeps_the_interruption_it_was_bound_to() {
        let state = json!({"revision":7,"interruption":{"reason":"disconnected"}});
        let request = command("here", "/resume", None, &Value::Null, Some(&state)).unwrap();
        let saved: Pending = serde_json::from_value(json!(&request)).unwrap();
        assert_eq!(saved.body["expected_domain_revision"], 7);
        assert_eq!(saved.body["command_id"], request.body["command_id"]);
        assert!(command("here", "/resume", None, &Value::Null, Some(&Value::Null)).is_err());
    }

    #[test]
    fn pending_previews_distinguish_actions_recipients_and_literal_commands() {
        let decisions = json!([{"id":"saved-request", "active_number":8}]);
        for (input, to, preview) in [
            ("/pause", None, "/pause"),
            ("/resume", None, "/resume"),
            ("/cancel", None, "/cancel"),
            ("/retry-step", None, "/retry-step"),
            ("/start", None, "/start"),
            ("/start 8", None, "/start 8"),
            ("//cancel", None, "You: /cancel"),
            ("sample", Some("Agent2"), "You → Constructor: sample"),
            ("sample", Some("Spirit"), "You → Spirit: sample"),
            ("/answer 8 ir-2", None, "/answer 8 ir-2"),
        ] {
            let sent = command("here", input, to, &decisions, None).unwrap();
            let saved: Pending = serde_json::from_value(json!(sent)).unwrap();
            assert_eq!(saved.preview(&decisions), preview);
        }
        let mut reply = Pending::new(&[], json!({"expected_revision":4}));
        reply.reply = Some("run-2".into());
        assert_eq!(
            reply.preview(&decisions),
            "/retry (reply run-2, revision 4)"
        );
    }

    #[test]
    fn question_number_is_session_local_and_bound_before_retry() {
        let decisions = json!([
            {"id":"earlier", "active_number":2},
            {"id":"saved-request", "active_number":8}
        ]);
        let answer = command("here", "/answer 8 use cm", None, &decisions, None).unwrap();
        assert_eq!(answer.path, ["decisions", "saved-request", "resolve"]);
        assert_eq!(answer.body["answer"], "use cm");
        let plain = command(
            "here",
            r#"/answer 8 [{"question_id":"cm"}]"#,
            None,
            &decisions,
            None,
        )
        .unwrap();
        assert_eq!(plain.body["answer"], r#"[{"question_id":"cm"}]"#);
        assert!(plain.body.get("answers").is_none());
        assert!(command("here", "/answer 1 yes", None, &decisions, None).is_err());
        let legacy = command(
            "here",
            "/answer saved-request use cm",
            None,
            &decisions,
            None,
        )
        .unwrap();
        assert_eq!(answer.path, legacy.path);
        let other = json!([{"id":"another-request", "active_number":8}]);
        assert!(command("elsewhere", "/answer saved-request yes", None, &other, None).is_err());
        assert_eq!(answer.preview(&other), "/answer saved-request use cm");
        let elsewhere = command("elsewhere", "/answer 8 yes", None, &other, None).unwrap();
        assert_eq!(elsewhere.path[1], "another-request");
    }
}
