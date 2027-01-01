//! Product commands over the research service's existing JSON projections.
//! Session/Loop/Step decisions and state transitions remain in that service.
mod briefing;
mod chat;
mod context_policy;
mod display;
mod dreaming;
mod explanations;
mod extensions;
mod groups;
mod history;
mod home;
mod knowledge;
mod legacy;
mod lifecycle;
mod memory;
mod picker;
mod projects;
mod reply;
mod routing;
mod scope;
mod shared;
mod spirit_memory;
mod terminal;
mod wait;
use briefing::GoalInput;
pub(crate) use chat::demo;
pub use dreaming::DreamingArgs;
pub use explanations::ExplanationCommand;
pub use extensions::ExtensionCommand;
pub use groups::GroupArgs;
pub use knowledge::KnowledgeArgs;
pub use lifecycle::LifecycleCommand;
pub use memory::MemoryArgs;
pub use projects::ProjectArgs;
pub use routing::{RouteArgs, SharedProjectRoute};

use crate::{checked, endpoint, id};
use aros_protocol::{HostCapabilities, ModelConfig, ModelConnection, ResearchModelDefaults, Scope};
use clap::{Args, Subcommand};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{
    error::Error,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

// An omitted option preserves a limit. Only an explicit "none" sends JSON null.
fn budget_limit(text: &str) -> std::result::Result<Value, &'static str> {
    if text == "none" {
        return Ok(Value::Null);
    }
    text.parse::<std::num::NonZeroU64>()
        .map(|n| Value::from(n.get()))
        .map_err(|_| "expected a positive integer or none")
}

const SESSION_TOKEN_HELP: &str = "Set the total token budget across runs in the same group.\n\
    Previous usage still counts when you change the limit.\n\n\
    Without a usage estimate, a run's first request can exceed the\n\
    remaining budget. Further requests then wait. The token budget\n\
    cannot enforce a hard spending cap.";

#[derive(Args, Default)]
pub struct Goal {
    #[command(flatten)]
    input: GoalInput,
    /// Saved model connection.
    #[arg(long, conflicts_with = "model_file")]
    connection: Option<String>,
    /// Select a model from the saved account without changing its default.
    #[arg(long, conflicts_with = "model_file")]
    model: Option<String>,
    /// Explicit ModelConfig JSON. Shared creation uses this owner's configuration.
    #[arg(long, conflicts_with_all = ["connection", "model"])]
    model_file: Option<PathBuf>,
    /// User who owns the session.
    #[arg(long = "user", id = "goal_user", env = crate::USER_ENV)]
    user: Option<String>,
    /// Workspace ID for the session.
    #[arg(long = "workspace", id = "goal_workspace", env = crate::WORKSPACE_ENV)]
    workspace: Option<String>,
    /// Link the session to this project.
    #[arg(long = "project", id = "goal_project")]
    project: Option<String>,
    /// Choose the kind of work.
    #[arg(long, default_value = "discovery", value_parser = ["discovery", "coding", "writing"])]
    mode: String,
    /// Limit the number of research steps.
    #[arg(long)]
    max_steps: Option<u64>,
    /// Set a cumulative token budget for the session.
    #[arg(long, long_help = SESSION_TOKEN_HELP)]
    max_total_tokens: Option<u64>,
    /// Read additional instructions from a file.
    #[arg(long)]
    instructions_file: Option<PathBuf>,
    /// Reuse this ID when retrying the same request.
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    command_id: Option<String>,
    /// Print the submitted session as JSON, or the result when waiting.
    #[arg(long = "json", id = "goal_json")]
    json: bool,
}

#[derive(Args)]
pub struct Start {
    #[command(flatten)]
    goal: Goal,
    /// Wait through research and any scheduled report.
    #[arg(long)]
    wait: bool,
    #[command(flatten)]
    output: Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    CreateOnly,
    Prepare,
    Direct,
    Noninteractive,
}

impl Start {
    fn entry(&self, default_entry: bool, terminal: bool) -> Entry {
        if !terminal
            || self.goal.json
            || self.output.jsonl
            || self.output.print
            || self.goal.input.goal.as_deref() == Some("-")
        {
            Entry::Noninteractive
        } else if default_entry && !self.wait {
            Entry::Prepare
        } else {
            Entry::Direct
        }
    }
}

#[derive(Args)]
pub struct Output {
    /// Follow the session as JSON Lines until it stops.
    #[arg(long, conflicts_with_all = ["goal_json", "print"])]
    jsonl: bool,
    /// Wait and print only the completed study's closing message.
    #[arg(short = 'p', long, conflicts_with = "goal_json")]
    print: bool,
}

#[derive(Args)]
pub struct ListArgs {
    #[arg(long,default_value="active",value_parser=["active","deleted","all"])]
    life: String,
    #[arg(long,default_value="active",value_parser=["active","archived","all"])]
    archive: String,
    #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=1000))]
    limit: u64,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long)]
    query: Option<String>,
    #[arg(long)]
    project: Option<String>,
    /// Return a page with a continuation cursor, including with --json.
    #[arg(long)]
    page: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub enum SessionCommand {
    /// Continue a retired v08 export in a paused session, retaining its steps and usage.
    ContinueV08 {
        /// JSON handoff with the retired source, scope, model, command ID and cumulative allowance.
        #[arg(long)]
        request_file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Create a session from a goal or --goal-file, optionally starting with --start.
    Create {
        #[command(flatten)]
        task: Goal,
        #[arg(long)]
        start: bool,
    },
    /// List sessions or search by text.
    List(ListArgs),
    /// Show the goal, budget, state and recent conversation.
    Show {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Start research in an existing session.
    Start {
        session_id: String,
        #[arg(long)]
        max_steps: Option<u64>,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Wait for research to finish or require intervention.
    Wait {
        session_id: String,
        /// Print the outcome, budget, and results directory as one JSON object.
        #[arg(long = "json", id = "goal_json")]
        json: bool,
        #[command(flatten)]
        output: Output,
        /// Skip research events through this sequence number.
        #[arg(long, requires = "jsonl")]
        after: Option<u64>,
    },
    /// View limits, set positive limits or use none to remove individual limits.
    Budget {
        session_id: String,
        /// New session-wide step limit, including steps already used.
        #[arg(long, value_name = "N|none", value_parser = budget_limit)]
        max_steps: Option<Value>,
        /// New session-wide token limit, including tokens already used.
        #[arg(long, value_name = "N|none", long_help = SESSION_TOKEN_HELP, value_parser = budget_limit)]
        max_total_tokens: Option<Value>,
        /// New step limit for the current unfinished loop.
        #[arg(long, value_name = "N|none", value_parser = budget_limit)]
        loop_max_steps: Option<Value>,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Follow conversation and state changes or stream events with --json.
    Watch {
        session_id: String,
        /// Read events after this sequence number.
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Read messages after this sequence number.
        #[arg(long, default_value_t = 0)]
        message_after: u64,
        /// Read up to the current cursor and exit, even if research is still running.
        #[arg(long)]
        once: bool,
        /// Print the original research events as JSON lines.
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(100..=60_000))]
        poll_ms: u64,
    },
    /// Show active computations and supporting tasks.
    Work {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Pause, resume, cancel or retry research.
    Control {
        session_id: String,
        #[arg(value_parser = ["pause", "resume", "cancel", "retry"])]
        action: String,
        #[arg(
            long,
            help = "Resume only. With --command-id after an interruption, use execution_control.revision from session show --json and keep it on retry."
        )]
        revision: Option<u64>,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Send a message to a participant.
    Message {
        session_id: String,
        #[arg(required_unless_present = "sources_file")]
        text: Option<String>,
        /// Attach a Knowledge or Universe selection. Repeat for more files, or use '-' for stdin.
        #[arg(long)]
        sources_file: Vec<PathBuf>,
        #[arg(long, value_parser = ["Agent1", "Agent2", "Agent3", "Agent4", "Spirit", "SessionSpirit"])]
        to: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Answer a question by number within --session, or by its original ID.
    Answer {
        decision_id: String,
        /// Plain text, or - to read plain text from stdin.
        text: Option<String>,
        /// JSON array of answers with question_id, selected_options and/or text. Use - for stdin.
        #[arg(
            long,
            value_name = "FILE",
            required_unless_present = "text",
            conflicts_with = "text"
        )]
        answers_file: Option<PathBuf>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read or search the full conversation.
    History(history::HistoryArgs),
    /// Read this session's model choices as JSON, or update one choice.
    Models {
        session_id: String,
        /// ConfigureSessionModelsInput JSON. Set apply_to_waiting=false to leave existing Runs alone.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Read saved session guidance, or revise it for future contexts.
    Instructions {
        session_id: String,
        /// Core AGENTS.md or the separate human note for Spirit.
        #[arg(long, value_parser = ["core", "spirit"], default_value = "core")]
        target: String,
        /// Read this revision, or require it as the base for --file.
        #[arg(long)]
        revision: Option<u64>,
        /// Replace the full text from a UTF-8 file or '-' for stdin. Empty input clears it.
        #[arg(long, requires_all = ["revision", "reason"])]
        file: Option<PathBuf>,
        #[arg(long, requires = "file")]
        reason: Option<String>,
        #[arg(long, requires = "file")]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Continue from an earlier step in a new session.
    Fork {
        session_id: String,
        step_id: String,
        #[arg(long)]
        max_steps: Option<u64>,
        /// Set a cumulative token budget for the new session.
        #[arg(long, long_help = SESSION_TOKEN_HELP)]
        max_total_tokens: Option<u64>,
        #[arg(long)]
        new_session_id: Option<String>,
        /// Destination root for restored research files; the historical layout is preserved.
        #[arg(long)]
        target_directory: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read supporting results and their delivery status.
    SupportResults {
        session_id: String,
        #[arg(long = "loop", alias = "cycle")]
        agent_loop: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=1000))]
        limit: u64,
        #[arg(long)]
        json: bool,
    },
    /// Read or configure explanations of completed steps.
    Explanations {
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: ExplanationCommand,
    },
    /// Manage extensions in the session workspace.
    Extensions {
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: ExtensionCommand,
    },
    /// Set the target input size for the session.
    ContextPolicy {
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: context_policy::ContextPolicyCommand,
    },
    /// Rename a session without changing its goal.
    #[command(alias = "rename")]
    Title {
        session_id: String,
        title: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Archive a session while preserving active work.
    Archive {
        session_id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Return an archived session to the active list.
    Restore {
        session_id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect, move to trash or recover sessions.
    Lifecycle {
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: LifecycleCommand,
    },
}

#[derive(Args)]
pub struct ChatArgs {
    /// Open a file relative to the session's results directory in the results view.
    #[arg(long, conflicts_with = "inline", value_name = "FILE", value_parser = result_path)]
    result: Option<String>,
    /// Use the terminal's own scrollback in place of full-screen views.
    #[arg(long)]
    inline: bool,
    #[arg(long)]
    session: String,
    #[arg(long, value_parser = ["Agent1", "Agent2", "Agent3", "Agent4", "Spirit", "SessionSpirit"])]
    to: Option<String>,
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(100..=60_000))]
    poll_ms: u64,
}

fn result_path(path: &str) -> std::result::Result<String, String> {
    if path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|p| matches!(p, "" | "." | ".."))
    {
        return Err("Use a file path relative to the results directory.".into());
    }
    Ok(path.into())
}

#[derive(Clone)]
pub(crate) struct ResearchApi {
    pub(crate) client: Client,
    pub(crate) base: reqwest::Url,
    pub(crate) shared: Option<SharedProjectRoute>,
    pub(crate) managed: Option<std::path::PathBuf>,
}

pub(crate) fn model_defaults_scope(
    client: &Client,
    base: &reqwest::Url,
    user: Option<String>,
) -> Result<Scope> {
    scope::ScopeArgs {
        user,
        ..Default::default()
    }
    .resolve(&ResearchApi::new(client, base))
}

impl ResearchApi {
    fn progress(&self, session: &str) -> Result<Value> {
        self.request(&["sessions", session], &[("view", "progress".into())], None)
    }

    fn control_request(
        &self,
        session: &str,
        action: &str,
        revision: Option<u64>,
        command_id: &str,
    ) -> Result<Value> {
        let mut body = if action == "resume" {
            resume_body(revision)
        } else {
            json!({"action": action})
        };
        body["command_id"] = json!(command_id);
        self.request(&["sessions", session, "control"], &[], Some(&body))
    }

    fn control(
        &self,
        session: &str,
        action: &str,
        revision: Option<u64>,
        command_id: Option<String>,
    ) -> Result<Value> {
        if action != "resume" && revision.is_some() {
            return Err("--revision is only valid for resume.".into());
        }
        let revision = if action == "resume" && revision.is_none() && command_id.is_none() {
            let snapshot = self.progress(session).or_else(|error| {
                match error.downcast_ref::<crate::ApiFailure>() {
                    Some(failure) if failure.status == reqwest::StatusCode::BAD_REQUEST => {
                        self.workspace(session)
                    }
                    _ => Err(error),
                }
            })?;
            interruption_revision(snapshot.get("execution_control"))?
        } else {
            revision
        };
        let command_id = id(command_id);
        let result = self.control_request(session, action, revision, &command_id);
        if let ("resume", Err(error)) = (action, &result) {
            if error
                .downcast_ref::<crate::ApiFailure>()
                .is_some_and(resume_conflict)
            {
                return Err(format!(
                    "{error}\nResume rejected. Check session show {} --json. To resume the current interruption, use --revision with execution_control.revision and a new command ID.",
                    display::plain(session)
                ).into());
            }
        }
        Self::command_result(result, &command_id).map_err(|error| match revision {
            Some(value) => format!("{error} Include --revision {value}.").into(),
            None => error,
        })
    }

    fn new(client: &Client, base: &reqwest::Url) -> Self {
        Self {
            client: client.clone(),
            base: base.clone(),
            shared: None,
            managed: None,
        }
    }
    fn scoped(client: &Client, base: &reqwest::Url, route: Option<&SharedProjectRoute>) -> Self {
        Self {
            shared: route.cloned(),
            ..Self::new(client, base)
        }
    }
    fn capabilities(&self, include_tools: bool) -> Result<HostCapabilities> {
        let mut url = endpoint(&self.base, &["v1", "capabilities"])?;
        if !include_tools {
            url.query_pairs_mut().append_pair("include_tools", "false");
        }
        Ok(checked(self.client.get(url).send()?)?.json()?)
    }
    fn request(
        &self,
        components: &[&str],
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        self.request_method(
            if body.is_some() {
                reqwest::Method::POST
            } else {
                reqwest::Method::GET
            },
            components,
            query,
            body,
        )
    }

    fn request_method(
        &self,
        method: reqwest::Method,
        components: &[&str],
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut path = vec!["research"];
        path.extend_from_slice(components);
        let url = if let Some(route) = &self.shared {
            route.endpoint(&self.base, &path)?
        } else {
            path.insert(0, "v1");
            endpoint(&self.base, &path)?
        };
        let request = self.client.request(method, url);
        let request = if let Some(body) = body {
            request.json(body)
        } else {
            request
        };
        Ok(checked(
            request
                .query(query)
                .timeout(Duration::from_secs(30))
                .send()?,
        )?
        .json()?)
    }

    fn session(&self, session: &str) -> Result<Value> {
        self.request(&["sessions", session], &[], None)
    }

    fn step_record(&self, session: &str, step: &str, run: &str) -> Result<Value> {
        let record = self.request(
            &["sessions", session, "steps", step],
            &[("view", "record".into()), ("previous_files", "1".into())],
            None,
        )?;
        if record["run_id"] != run || record["id"] != step || record["session_id"] != session {
            return Err("The step changed while reading its publication.".into());
        }
        Ok(record)
    }

    fn workspace(&self, session: &str) -> Result<Value> {
        self.workspace_snapshot(session, &[("view", "workspace".into())])
    }

    fn chat_workspace(&self, session: &str) -> Result<Value> {
        // Chat displays session usage but never the per-reply counters.
        self.workspace_snapshot(
            session,
            &[
                ("view", "workspace".into()),
                ("include_work", "false".into()),
            ],
        )
    }

    fn watch_snapshot(&self, session: &str) -> Result<Value> {
        // Older services ignore the projection and return the full workspace.
        self.workspace_snapshot(
            session,
            &[("view", "workspace".into()), ("projection", "watch".into())],
        )
    }

    fn workspace_snapshot(&self, session: &str, query: &[(&str, String)]) -> Result<Value> {
        let mut snapshot = self.request(&["sessions", session], query, None)?;
        if snapshot.get("loop_status").is_none() {
            if let Some(active) = snapshot["loops"].as_array().and_then(|loops| {
                loops
                    .iter()
                    .find(|item| item["id"].is_string() && item["id"] == snapshot["current_loop"])
            }) {
                let status = active["status"].clone();
                let stage = active["stage"].clone();
                let revision = active["goal_revision"].clone();
                snapshot["loop_status"] = status;
                snapshot["loop_stage"] = stage;
                snapshot["loop_goal_revision"] = revision;
            }
        }
        Ok(snapshot)
    }

    fn select_session(&self, requested: Option<String>) -> Result<Option<String>> {
        if let Some(id) = requested.or_else(|| self.shared.as_ref()?.session.clone()) {
            return Ok(Some(id));
        }
        let recent = self.request(
            &["sessions"],
            &[
                ("life", "active".into()),
                ("archive", "active".into()),
                ("limit", "1".into()),
                ("page", "0".into()),
            ],
            None,
        )?;
        let rows = recent
            .as_array()
            .or_else(|| recent["items"].as_array())
            .ok_or("Missing session list.")?;
        Ok(rows
            .first()
            .and_then(|row| row["id"].as_str())
            .map(str::to_owned))
    }

    fn command(&self, path: &[&str], body: Value, command_id: Option<String>) -> Result<Value> {
        self.command_method(reqwest::Method::POST, path, body, command_id)
    }

    fn command_method(
        &self,
        method: reqwest::Method,
        path: &[&str],
        mut body: Value,
        command_id: Option<String>,
    ) -> Result<Value> {
        let command_id = id(command_id);
        body["command_id"] = json!(command_id);
        Self::command_result(
            self.request_method(method, path, &[], Some(&body)),
            &command_id,
        )
    }

    fn command_result(result: Result<Value>, command_id: &str) -> Result<Value> {
        result.map_err(|error| {
            if wait::start_conflict(error.as_ref()).is_some() {
                return error;
            }
            format!(
                "{error}\nCommand identity: {command_id}; retain it when retrying the same input."
            )
            .into()
        })
    }

    fn event_end(&self, session: &str) -> Result<u64> {
        let position = self.request(
            &["sessions", session, "events"],
            &[("view", "cursor".into()), ("limit", "1".into())],
            None,
        )?;
        if position.is_array() {
            return number(&self.session(session)?, "last_event_seq");
        }
        number(&position, "last_event_seq")
    }

    fn event_page(
        &self,
        session: &str,
        cursor: &mut Cursor,
        through: u64,
        emit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        let page = self.request(
            &["sessions", session, "events"],
            &[
                ("after", cursor.events.to_string()),
                ("limit", "200".into()),
            ],
            None,
        )?;
        Self::emit_events(&page, cursor, through, emit)
    }

    fn emit_events(
        page: &Value,
        cursor: &mut Cursor,
        through: u64,
        mut emit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        let events = page
            .as_array()
            .ok_or("research events must be a JSON array")?;
        let before = cursor.events;
        for event in events {
            let seq = number(event, "seq")?;
            if seq > through {
                break;
            }
            if seq <= cursor.events {
                return Err("research event cursor did not advance".into());
            }
            emit(event)?;
            cursor.events = seq;
        }
        // A short page can precede the snapshot's final event.
        cursor.more_events = if through == u64::MAX {
            events.len() == 200
        } else {
            if cursor.events < through && cursor.events == before {
                return Err(format!(
                    "Missing research events after {} through {through}.",
                    cursor.events
                )
                .into());
            }
            cursor.events < through
        };
        Ok(())
    }

    fn messages(&self, session: &str, mut query: Vec<(&str, String)>) -> Result<Value> {
        query.push(("file_errors", "1".into()));
        self.request(&["sessions", session, "messages"], &query, None)
    }

    fn message_page(&self, session: &str, cursor: &mut Cursor, through: u64) -> Result<Vec<Value>> {
        let mut page = self.messages(
            session,
            vec![
                ("after", cursor.messages.to_string()),
                ("limit", "200".into()),
                ("include_work", "false".into()),
            ],
        )?;
        let messages = page["items"]
            .as_array_mut()
            .ok_or("research message page must contain items")?;
        let mut result = Vec::new();
        for message in messages {
            let seq = number(message, "seq")?;
            if seq > through {
                cursor.more_messages = false;
                return Ok(result);
            }
            if seq <= cursor.messages {
                return Err("research message cursor did not advance".into());
            }
            result.push(message.take());
            cursor.messages = seq;
        }
        cursor.more_messages = page["has_more"] == true && cursor.messages < through;
        if cursor.more_messages && result.is_empty() {
            return Err("research message page did not advance".into());
        }
        Ok(result)
    }

    fn poll_update(&self, session: &str, cursor: &mut Cursor, first: bool) -> Result<PollUpdate> {
        let mut update = PollUpdate::default();
        let before = cursor.events;
        // Chat renders publications, not the event bodies. Keep the two
        // positions separate so a burst cannot skip a pending message page.
        let position = self.request(
            &["sessions", session, "events"],
            &[
                ("view", "cursor".into()),
                ("after", before.to_string()),
                ("limit", "200".into()),
            ],
            None,
        )?;
        if let Some(events) = position.as_array() {
            // Older services ignore the cursor view and send an event page.
            if let Some(last) = events.last() {
                cursor.events = number(last, "seq")?;
                if cursor.events <= before {
                    return Err("research event cursor did not advance".into());
                }
            }
            cursor.more_events = events.len() == 200;
        } else {
            cursor.events = before.max(number(&position, "last_event_seq")?);
            cursor.more_events = false;
        }
        let through = position["last_message_seq"].as_u64();
        let unread = through.is_some_and(|end| cursor.messages < end);
        if first || cursor.more_messages || unread || before != cursor.events {
            if unread || through.is_none() || cursor.more_messages {
                update.messages =
                    self.message_page(session, cursor, through.unwrap_or(u64::MAX))?;
            }
            let snapshot = if let Some(panel) = &cursor.panel {
                let mut snapshot = self.workspace_snapshot(
                    session,
                    &[
                        ("view", "workspace".into()),
                        ("include_work", "false".into()),
                        ("projection", "panel".into()),
                    ],
                )?;
                if snapshot["projection"] == "panel" && !panel.fill(&mut snapshot, &update.messages)
                {
                    snapshot = self.chat_workspace(session)?;
                }
                cursor.panel = Some(std::sync::Arc::new(chat::console::Panel::new(&snapshot)));
                snapshot
            } else {
                self.watch_snapshot(session)?
            };
            update
                .messages
                .retain(|item| !display::pending_message(&snapshot, item));
            update.lines = self.status_changes(&snapshot, cursor);
            update.snapshot = Some(snapshot);
        }
        Ok(update)
    }

    fn status_changes(&self, snapshot: &Value, cursor: &mut Cursor) -> Vec<String> {
        let mut output = Vec::new();
        let status = self.conversation_status(snapshot);
        if cursor.status != status {
            output.push(status.clone());
            cursor.status = status;
        }
        output.extend(display::decision_updates(
            snapshot,
            &mut cursor.decisions,
            cursor.panel.is_some(),
            &self.command_prefix(),
        ));
        output
    }
}

#[derive(Default)]
struct PollUpdate {
    lines: Vec<String>,
    messages: Vec<Value>,
    snapshot: Option<Value>,
}

impl PollUpdate {
    fn decisions(&self) -> &Value {
        self.snapshot
            .as_ref()
            .map_or(&Value::Null, |session| &session["decisions"])
    }
}

pub fn projects_scoped(
    client: &Client,
    base: &reqwest::Url,
    args: ProjectArgs,
    route: Option<&SharedProjectRoute>,
) -> Result<()> {
    projects::run(&ResearchApi::scoped(client, base, route), args)
}
pub fn groups_scoped(
    client: &Client,
    base: &reqwest::Url,
    args: GroupArgs,
    route: Option<&SharedProjectRoute>,
) -> Result<()> {
    groups::run(&ResearchApi::scoped(client, base, route), args)
}
pub fn knowledge(
    client: &Client,
    base: &reqwest::Url,
    args: KnowledgeArgs,
    route: Option<&SharedProjectRoute>,
) -> Result<()> {
    knowledge::run(&ResearchApi::scoped(client, base, route), args)
}
pub fn memory_scoped(
    client: &Client,
    base: &reqwest::Url,
    args: MemoryArgs,
    route: Option<&SharedProjectRoute>,
) -> Result<()> {
    memory::run(&ResearchApi::scoped(client, base, route), args)
}
pub fn dreaming(client: &Client, base: &reqwest::Url, args: DreamingArgs) -> Result<()> {
    dreaming::run(&ResearchApi::new(client, base), args)
}

#[derive(Clone, Default)]
struct Cursor {
    events: u64,
    messages: u64,
    status: String,
    decisions: display::DecisionStates,
    panel: Option<std::sync::Arc<chat::console::Panel>>,
    more_events: bool,
    more_messages: bool,
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn interruption_revision(execution: Option<&Value>) -> Result<Option<u64>> {
    match execution {
        Some(Value::Null) => {
            Err("Execution status unavailable. Check the study before resuming.".into())
        }
        Some(state) if !state["interruption"].is_null() => number(state, "revision").map(Some),
        _ => Ok(None),
    }
}

fn resume_body(revision: Option<u64>) -> Value {
    let mut body = json!({"action":"resume"});
    if let Some(revision) = revision {
        body["expected_domain_revision"] = revision.into();
    }
    body
}

fn resume_conflict(failure: &crate::ApiFailure) -> bool {
    failure.status == reqwest::StatusCode::CONFLICT
        && matches!(
            failure.code.as_deref(),
            Some("execution_control_conflict" | "conflict")
        )
}

fn decision_by_id<'a>(decisions: &'a Value, id: &str) -> Option<&'a Value> {
    decisions.as_array()?.iter().find(|item| item["id"] == id)
}

fn decision_id<'a>(decisions: &'a Value, reference: &str) -> Result<&'a str> {
    let question = match reference.parse::<u64>() {
        Ok(number) => decisions
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["active_number"] == number)
            .ok_or_else(|| format!("No question #{number} in this session."))?,
        Err(_) => decision_by_id(decisions, reference)
            .ok_or("No question with that ID in this session.")?,
    };
    question["id"]
        .as_str()
        .ok_or_else(|| "Missing question ID.".into())
}

fn last_message_seq(snapshot: &Value) -> u64 {
    if let Some(seq) = snapshot["last_message_seq"].as_u64() {
        return seq;
    }
    snapshot["conversation"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| message["seq"].as_u64())
        .max()
        .unwrap_or(0)
}

fn number(value: &Value, key: &str) -> Result<u64> {
    value[key]
        .as_u64()
        .ok_or_else(|| format!("research response has no unsigned {key}").into())
}

fn input_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    if path == Path::new("-") {
        return Ok(serde_json::from_reader(io::stdin().lock())?);
    }
    let file =
        std::fs::File::open(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    Ok(serde_json::from_reader(file)?)
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct QuestionAnswer {
    question_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    selected_options: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    text: String,
}

fn input_text(text: String) -> Result<String> {
    let text = if text == "-" {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text)?;
        text
    } else {
        text
    };
    if text.trim().is_empty() {
        return Err("Provide nonempty text, or '-' to read standard input.".into());
    }
    Ok(text)
}

fn print(value: &Value, json: bool, human: impl FnOnce(&Value) -> String) -> Result<()> {
    let text = if json {
        serde_json::to_string_pretty(value)?
    } else {
        human(value)
    };
    writeln!(io::stdout().lock(), "{text}")?;
    Ok(())
}

fn select_model(api: &ResearchApi, selected: Option<&str>) -> Result<ModelConnection> {
    choose_connection(api, selected, io::stdin().is_terminal())
}

fn choose_connection(
    api: &ResearchApi,
    selected: Option<&str>,
    interactive: bool,
) -> Result<ModelConnection> {
    let connections: Vec<ModelConnection> = checked(
        api.client
            .get(endpoint(&api.base, &["v1", "models"])?)
            .send()?,
    )?
    .json()?;
    if let Some(id) = selected {
        let connection = connections
            .into_iter()
            .find(|connection| connection.connection_id == id)
            .ok_or_else(|| {
                format!(
                    "Unknown model connection {id:?}. Run `{} models list`.",
                    api.command_prefix()
                )
            })?;
        if !connection.configured {
            return Err(
                format!("Model connection {id:?} needs credentials in the host settings.").into(),
            );
        }
        return Ok(connection);
    }
    let mut available: Vec<_> = connections
        .into_iter()
        .filter(|connection| connection.configured)
        .collect();
    match available.len() {
        0 => Err(format!(
            "Connect a model with `{} models connect PROVIDER`.",
            api.command_prefix()
        )
        .into()),
        1 => Ok(available.remove(0)),
        _ if interactive => {
            eprintln!("Choose a model connection:");
            for (index, connection) in available.iter().enumerate() {
                eprintln!(
                    "  {}. {} · {} ({})",
                    index + 1,
                    connection.label,
                    connection.model.model,
                    connection.connection_id
                );
            }
            eprint!("Connection number: ");
            io::stderr().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            let index = answer
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|index| *index >= 1 && *index <= available.len())
                .ok_or("Select a listed connection number or pass --connection ID.")?;
            Ok(available.remove(index - 1))
        }
        _ => Err(format!(
            "Select --connection ID from: {}",
            available
                .iter()
                .map(|connection| connection.connection_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into()),
    }
}

fn create_session(api: &ResearchApi, task: Goal, entry: Entry) -> Result<(Value, String)> {
    let interactive = matches!(entry, Entry::Prepare | Entry::Direct);
    let client = &api.client;
    let base = &api.base;
    let Goal {
        input,
        connection,
        model: selected_model,
        model_file,
        user,
        workspace,
        project,
        mode,
        max_steps,
        max_total_tokens,
        instructions_file,
        command_id,
        json: _,
    } = task;
    let (goal, materials, sources) = input.read()?;
    if api.shared.is_none() && interactive && connection.is_none() && model_file.is_none() {
        crate::models::setup(api)?;
    }
    let scope = scope::ScopeArgs {
        user,
        workspace,
        project,
    };
    let command_id = id(command_id);
    let mut body = json!({"goal":goal,"mode":mode});
    let mut defaults_user = None;
    if let Some(route) = &api.shared {
        route.check_project(scope.project.as_deref())?;
        // Authenticated ServerProjectAccess supplies the owner scope
        // and workspace. The client supplies neither an actor nor a root.
    } else {
        let capabilities = api.capabilities(false)?;
        let resolved = scope.resolve_with(api, &capabilities)?;
        defaults_user = Some(resolved.user_id.clone());
        body["scope"] = serde_json::to_value(resolved)?;
        body["workspace_root"] = capabilities.workspace_root.into();
    }
    let model: Option<ModelConfig> = if let Some(path) = model_file {
        Some(serde_json::from_reader(std::fs::File::open(path)?)?)
    } else if api.shared.is_some() {
        return Err("Shared Session creation requires --model-file with the research owner's ModelConfig; current-account model connections are not reused".into());
    } else {
        let use_defaults = if connection.is_none() && selected_model.is_none() {
            let defaults: ResearchModelDefaults = serde_json::from_value(api.request(
                &["model-defaults"],
                &[(
                    "user_id",
                    defaults_user.ok_or("Research user is unavailable")?,
                )],
                None,
            )?)?;
            defaults.model.is_some() || defaults.revision > 0
        } else {
            false
        };
        if use_defaults {
            None
        } else {
            Some(crate::models::select_account_model(
                client,
                base,
                choose_connection(api, connection.as_deref(), interactive)?,
                selected_model.as_deref(),
            )?)
        }
    };
    if let Some(model) = model {
        body["model"] = serde_json::to_value(model)?;
    }
    if let Some(steps) = max_steps {
        if steps == 0 {
            return Err("max-steps must be positive".into());
        }
        body["max_steps"] = steps.into();
    }
    if let Some(tokens) = max_total_tokens {
        if tokens == 0 {
            return Err("max-total-tokens must be positive".into());
        }
        body["max_total_tokens"] = tokens.into();
    }
    if let Some(path) = instructions_file {
        body["instructions"] = std::fs::read_to_string(path)?.into();
    }
    if !sources.is_empty() {
        body["sources"] = serde_json::to_value(sources)?;
    }
    let direct = matches!(entry, Entry::Direct | Entry::Noninteractive);
    let session = materials.create(api, body, &command_id, direct)?;
    materials.upload(api, &session).map_err(|error| format!(
        "Session {} could not load its materials. {error}\nAfter resolving the error, retry with the original materials and --command-id {command_id}.",
        field(&session, "id")
    ))?;
    Ok((session, command_id))
}

// Spirit owns the transition to the first research step. Its response identifies
// a run, while the terminal must stay attached to the session that owns it.
fn prepare_study(api: &ResearchApi, task: Goal) -> Result<String> {
    let (created, command_id) = create_session(api, task, Entry::Prepare)?;
    let session = field(&created, "id");
    if created["current_loop"].is_null() {
        api.request(
            &["sessions", session, "spirit"],
            &[],
            Some(&json!({"command_id": format!("{command_id}:spirit")})),
        )
        .map_err(|error| {
            format!(
                "Session {session} was created. Could not confirm Spirit preparation. {error}\n\
                 Retry with the original goal, materials and --command-id={}.",
                routing::shell_arg(&command_id)
            )
        })?;
    }
    Ok(session.to_owned())
}

pub fn launch(
    api: ResearchApi,
    start: Start,
    data_dir: Option<&std::path::Path>,
    default_entry: bool,
) -> Result<()> {
    let entry = start.entry(
        default_entry,
        io::stdin().is_terminal() && io::stdout().is_terminal(),
    );
    let Start {
        goal: mut task,
        wait,
        output,
    } = start;
    if api.shared.as_ref().is_some_and(|r| r.session.is_some()) {
        return Err(
            "To start a new study, omit --shared-session. Use resume for an existing session."
                .into(),
        );
    }
    let follow = output.jsonl || output.print;
    let interactive = entry != Entry::Noninteractive;
    let mut drafts = chat::Drafts::default();
    if !task.input.has_goal() {
        if interactive {
            match home::read(&api, &mut task, data_dir, None, &mut drafts, entry)? {
                home::Choice::Start(goal) => task.input.goal = Some(goal),
                home::Choice::Resume(next) => return next.join(api, data_dir, &mut drafts),
                home::Choice::Exit => return Ok(()),
            }
        } else if !io::stdin().is_terminal() {
            task.input.goal = Some("-".into());
            task.json = !follow;
        }
    }
    if entry == Entry::Prepare {
        let session = prepare_study(&api, task)?;
        return join(api, &session, data_dir, &mut drafts);
    }
    let json = task.json;
    let (created, command_id) = create_session(&api, task, entry)?;
    let session_id = field(&created, "id");
    // Joining or following reads the current view separately. A one-shot command prints the full response.
    let receipt = wait || follow || interactive;
    let session = wait::start(&api, session_id, &command_id, output.jsonl, receipt)?;
    if wait || follow {
        return wait::finish(&api, session_id, json, output, 0, Some(&session));
    }
    if !interactive {
        return print(&session, json, |s| {
            display::session(s, &api.command_prefix())
        });
    }
    join(api, field(&session, "id"), data_dir, &mut drafts)
}

pub fn resume(
    api: ResearchApi,
    session: Option<String>,
    pick: bool,
    data_dir: Option<&std::path::Path>,
) -> Result<()> {
    if pick {
        return match picker::select_session(&api, None, data_dir)? {
            Some(next) => next.join(api, data_dir, &mut chat::Drafts::default()),
            None => Ok(()),
        };
    }
    let id = api
        .select_session(session)?
        .ok_or_else(|| format!("No sessions to resume. {}", api.start_hint()))?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return print(&api.session(&id)?, false, |s| {
            display::session(s, &api.command_prefix())
        });
    }
    join(api, &id, data_dir, &mut chat::Drafts::default())
}

fn join(
    api: ResearchApi,
    id: &str,
    data_dir: Option<&std::path::Path>,
    drafts: &mut chat::Drafts,
) -> Result<()> {
    chat::run(api, chat_args(id), data_dir, drafts, None)
}

fn chat_args(id: &str) -> ChatArgs {
    ChatArgs {
        result: None,
        inline: false,
        session: id.into(),
        to: None,
        poll_ms: 1000,
    }
}

pub fn status(api: ResearchApi, session: Option<String>, json: bool) -> Result<()> {
    let Some(id) = api.select_session(session)? else {
        return print(&Value::Null, json, |_| {
            format!("No active sessions. {}", api.start_hint())
        });
    };
    let session = api.workspace(&id)?;
    wait::report(&api, &session, json, false)
}

pub fn run_scoped(api: ResearchApi, command: SessionCommand) -> Result<()> {
    match command {
        SessionCommand::ContinueV08 { request_file, json } => {
            legacy::continue_v08(&api, &request_file, json)
        }
        SessionCommand::History(args) => history::run(&api, args),
        SessionCommand::Instructions {
            session_id,
            target,
            revision,
            file,
            reason,
            command_id,
            json,
        } => {
            let path = &["sessions", &session_id, "instructions"];
            let record = if let Some(file) = file {
                let content = if file == std::path::Path::new("-") {
                    io::read_to_string(io::stdin())?
                } else {
                    std::fs::read_to_string(file)?
                };
                api.command(path, json!({
                    "target": target, "expected_revision": revision, "content": content, "reason": reason
                }), command_id)?
            } else {
                let mut query = vec![("target", target)];
                if let Some(revision) = revision {
                    query.push(("revision", revision.to_string()));
                }
                api.request(path, &query, None)?
            };
            print(&record, json, |item| {
                if revision.is_none()
                    && item["target"] == "spirit"
                    && item["revision"] == 0
                    && item["source"]["kind"] == "legacy_shared"
                {
                    return "spirit · revision 0\nNo separate Spirit note. Use --revision 0 to read the original shared guidance.".into();
                }
                format!(
                    "{} · revision {}\n{}",
                    field(item, "target"),
                    item["revision"],
                    field(item, "content")
                )
            })
        }
        SessionCommand::Models { session_id, file } => {
            let path = &["sessions", &session_id, "models"];
            let value = if let Some(path_to_input) = file {
                let input: aros_protocol::ConfigureSessionModelsInput = input_json(&path_to_input)?;
                api.command(path, serde_json::to_value(&input)?, input.command_id)?
            } else {
                api.request(path, &[], None)?
            };
            crate::models::print_json(&value)
        }
        SessionCommand::ContextPolicy { command, json } => context_policy::run(&api, command, json),
        SessionCommand::Extensions { command, json } => extensions::run(&api, command, json),
        SessionCommand::Explanations { command, json } => explanations::run(&api, command, json),
        SessionCommand::Lifecycle { command, json } => {
            lifecycle::run(&api, "sessions", command, json)
        }
        SessionCommand::Fork {
            session_id,
            step_id,
            max_steps,
            max_total_tokens,
            new_session_id,
            target_directory,
            command_id,
            json,
        } => {
            let mut body = json!({"step_id":step_id,"max_total_tokens":max_total_tokens});
            if let Some(steps) = max_steps {
                if steps == 0 {
                    return Err("max-steps must be positive".into());
                }
                body["max_steps"] = steps.into();
            }
            if let Some(id) = new_session_id {
                body["session_id"] = id.into();
            }
            if let Some(path) = target_directory {
                body["target_directory"] = path.into();
            }
            print(
                &api.command(&["sessions", &session_id, "forks"], body, command_id)?,
                json,
                |s| display::session(s, &api.command_prefix()),
            )
        }
        SessionCommand::Create { task, start } => {
            let json = task.json;
            let entry = if start {
                Entry::Noninteractive
            } else {
                Entry::CreateOnly
            };
            let (mut session, command_id) = create_session(&api, task, entry)?;
            if start {
                session = wait::start(&api, field(&session, "id"), &command_id, false, false)?;
            }
            print(&session, json, |s| {
                display::session(s, &api.command_prefix())
            })
        }
        SessionCommand::List(ListArgs {
            life,
            archive,
            limit,
            cursor,
            query,
            project,
            page,
            json,
        }) => {
            let mut params = vec![
                ("life", life),
                ("archive", archive),
                ("limit", limit.to_string()),
                (
                    "page",
                    if page || cursor.is_some() { "1" } else { "0" }.into(),
                ),
            ];
            if let Some(value) = cursor {
                params.push(("cursor", value));
            }
            if let Some(value) = query {
                params.push(("query", value));
            }
            if let Some(value) = project {
                if let Some(route) = &api.shared {
                    route.check_project(Some(&value))?;
                }
                params.push(("project_id", value));
            }
            print(
                &api.request(&["sessions"], &params, None)?,
                json,
                |sessions| display::sessions(sessions, &api.start_hint()),
            )
        }
        SessionCommand::Title {
            session_id,
            title,
            revision,
            command_id,
            json,
        } => metadata(
            &api,
            &session_id,
            json!({"title":input_text(title)?,"expected_revision":revision}),
            command_id,
            json,
        ),
        SessionCommand::Archive {
            session_id,
            revision,
            command_id,
            json,
        } => metadata(
            &api,
            &session_id,
            json!({"archived":true,"expected_revision":revision}),
            command_id,
            json,
        ),
        SessionCommand::Restore {
            session_id,
            revision,
            command_id,
            json,
        } => metadata(
            &api,
            &session_id,
            json!({"archived":false,"expected_revision":revision}),
            command_id,
            json,
        ),
        SessionCommand::Show { session_id, json } => {
            let session = api.session(&session_id)?;
            print(&session, json, |session| {
                display::session_with_status(
                    session,
                    &api.conversation_status(session),
                    &api.command_prefix(),
                )
            })
        }
        SessionCommand::Work { session_id, json } => print(
            &api.request(&["sessions", &session_id, "work"], &[], None)?,
            json,
            |value| {
                display::record(
                    value,
                    &[
                        "session_id",
                        "loop_id",
                        "control",
                        "agents",
                        "producer_runs",
                        "active_executions",
                        "support",
                        "jobs",
                        "ready_to_finish",
                    ],
                )
            },
        ),
        SessionCommand::SupportResults {
            session_id,
            agent_loop,
            after,
            limit,
            json,
        } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(agent_loop) = agent_loop {
                query.push(("loop_id", agent_loop));
            }
            if let Some(after) = after {
                query.push(("after", after));
            }
            print(
                &api.request(&["sessions", &session_id, "support-results"], &query, None)?,
                json,
                display::support_results,
            )
        }
        SessionCommand::Message {
            session_id,
            text,
            sources_file,
            to,
            command_id,
            json,
        } => {
            let selected = briefing::sources(sources_file, text.as_deref() == Some("-"))?;
            let text = text.map(input_text).transpose()?.unwrap_or_default();
            let mut body = json!({"text":text});
            if !selected.is_empty() {
                body["sources"] = serde_json::to_value(selected)?;
            }
            if let Some(to) = to {
                body["recipient"] = if to == "Spirit" {
                    "SessionSpirit".into()
                } else {
                    to.into()
                };
            }
            print(
                &api.command(&["sessions", &session_id, "messages"], body, command_id)?,
                json,
                display::message,
            )
        }
        SessionCommand::Start {
            session_id,
            max_steps,
            command_id,
            json,
        } => {
            let mut body = json!({});
            if let Some(steps) = max_steps {
                body["max_steps"] = steps.into();
            }
            print(
                &api.command(&["sessions", &session_id, "loops"], body, command_id)?,
                json,
                display::status,
            )
        }
        SessionCommand::Control {
            session_id,
            action,
            revision,
            command_id,
            json,
        } => print(
            &api.control(&session_id, &action, revision, command_id)?,
            json,
            display::status,
        ),
        SessionCommand::Answer {
            decision_id: reference,
            session,
            text,
            answers_file,
            command_id,
            json,
        } => {
            let reply = match answers_file {
                Some(path) => json!({"answers": input_json::<Vec<QuestionAnswer>>(&path)?}),
                None => {
                    json!({"answer": input_text(text.ok_or("Provide text or --answers-file.")?)?})
                }
            };
            let scope = session
                .as_deref()
                .or_else(|| api.shared.as_ref()?.session.as_deref());
            let snapshot;
            let id = match scope {
                Some(sid) => {
                    snapshot = api.workspace(sid)?;
                    decision_id(&snapshot["decisions"], &reference)?
                }
                None if reference.parse::<u64>().is_ok() => {
                    return Err("A question number requires --session <session>.".into());
                }
                None => &reference,
            };
            print(
                &api.command(&["decisions", id, "resolve"], reply, command_id)?,
                json,
                |decision| {
                    format!(
                        "{} · {}",
                        display::question_ref(decision),
                        field(decision, "status")
                    )
                },
            )
        }
        SessionCommand::Wait {
            session_id,
            json,
            output,
            after,
        } => wait::finish(&api, &session_id, json, output, after.unwrap_or(0), None),
        SessionCommand::Budget {
            session_id,
            max_steps,
            max_total_tokens,
            loop_max_steps,
            command_id,
            json,
        } => {
            let mut body = json!({});
            for (key, value) in [
                ("max_steps", max_steps),
                ("max_total_tokens", max_total_tokens),
                ("loop_max_steps", loop_max_steps),
            ] {
                if let Some(limit) = value {
                    body[key] = limit;
                }
            }
            let session = if body == json!({}) {
                api.session(&session_id)?
            } else {
                api.command(&["sessions", &session_id, "budget"], body, command_id)?
            };
            let mut budget = session["budget"].clone();
            if let Some(current) = session["loops"].as_array().and_then(|loops| {
                loops
                    .iter()
                    .find(|item| item["id"] == session["current_loop"])
            }) {
                budget["loop_max_steps"] = current["max_steps"].clone();
            }
            print(&budget, json, |limits| {
                let loop_limit = limits["loop_max_steps"]
                    .as_u64()
                    .map(|n| format!("\nCurrent loop limit: {n} steps"))
                    .unwrap_or_default();
                format!(
                    "{}\n{}{loop_limit}",
                    display::status(&session),
                    display::usage(&session)
                )
            })
        }
        SessionCommand::Watch {
            session_id,
            after,
            message_after,
            once,
            json,
            poll_ms,
        } => {
            let mut cursor = Cursor {
                events: after,
                messages: message_after,
                ..Default::default()
            };
            let snapshot = (once && !json)
                .then(|| api.watch_snapshot(&session_id))
                .transpose()?;
            let event_end = if once && json {
                api.event_end(&session_id)?
            } else {
                u64::MAX
            };
            let mut first = true;
            let mut out = io::stdout().lock();
            loop {
                if json {
                    if cursor.events < event_end {
                        api.event_page(&session_id, &mut cursor, event_end, |event| {
                            writeln!(out, "{event}")?;
                            Ok(())
                        })?;
                    }
                } else if let Some(snapshot) = &snapshot {
                    cursor.events = cursor.events.max(number(snapshot, "last_event_seq")?);
                    let through = last_message_seq(snapshot);
                    if cursor.messages < through {
                        for message in api.message_page(&session_id, &mut cursor, through)? {
                            if !display::pending_message(snapshot, &message) {
                                writeln!(
                                    out,
                                    "{}",
                                    display::history_message(&message, &snapshot["decisions"])
                                )?;
                            }
                        }
                    }
                    if !cursor.more_messages {
                        for line in api.status_changes(snapshot, &mut cursor) {
                            writeln!(out, "{line}")?;
                        }
                    }
                } else {
                    let update = api.poll_update(&session_id, &mut cursor, first)?;
                    for message in &update.messages {
                        writeln!(
                            out,
                            "{}",
                            display::history_message(message, update.decisions())
                        )?;
                    }
                    for line in update.lines {
                        writeln!(out, "{line}")?;
                    }
                }
                out.flush()?;
                first = false;
                if !cursor.more_events && !cursor.more_messages {
                    if once {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(poll_ms));
                }
            }
            if !json {
                eprintln!(
                    "Research event cursor {}; message cursor {}.",
                    cursor.events, cursor.messages
                );
            }
            Ok(())
        }
    }
}

fn metadata(
    api: &ResearchApi,
    session_id: &str,
    body: Value,
    command_id: Option<String>,
    json: bool,
) -> Result<()> {
    print(
        &api.command(&["sessions", session_id, "metadata"], body, command_id)?,
        json,
        |v| display::record(v, &["id", "title", "archived", "metadata_revision"]),
    )
}

pub fn chat_scoped(
    api: ResearchApi,
    args: ChatArgs,
    data_dir: Option<&std::path::Path>,
) -> Result<()> {
    chat::run(api, args, data_dir, &mut chat::Drafts::default(), None)
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn an_invalid_control_option_never_suggests_retrying_with_it() -> Result<()> {
        let api = ResearchApi::new(&Client::new(), &"http://localhost/".parse()?);
        for action in ["pause", "cancel", "retry"] {
            let error = api.control("S", action, Some(0), None).unwrap_err();
            assert_eq!(error.to_string(), "--revision is only valid for resume.");
        }
        Ok(())
    }

    #[test]
    fn a_chat_burst_drains_publications_without_replaying_events() -> Result<()> {
        use axum::{extract::Query, routing::get, Json, Router};
        use std::collections::HashMap;

        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/", listener.local_addr()?).parse()?;
        let app = Router::new()
            .route(
                "/v1/research/sessions/S/events",
                get(|Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query["view"], "cursor");
                    let end = if query["after"] == "700" { 701 } else { 700 };
                    Json(json!({"last_event_seq":end, "last_message_seq":201}))
                }),
            )
            .route(
                "/v1/research/sessions/S/messages",
                get(|Query(query): Query<HashMap<String, String>>| async move {
                    let after = query["after"].parse::<u64>().unwrap();
                    assert!(after == 0 || after == 200);
                    let items: Vec<_> = (after + 1..=201.min(after + 200))
                        .map(|seq| json!({"seq":seq}))
                        .collect();
                    Json(json!({"items":items, "has_more":after == 0}))
                }),
            )
            .route(
                "/v1/research/sessions/S",
                get(|Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query["view"], "workspace");
                    if query.get("projection").is_some_and(|v| v == "watch") {
                        Json(json!({"id":"S","status":"running","last_message_seq":201}))
                    } else {
                        Json(json!({"id":"S","status":"running","conversation":[{"seq":201}]}))
                    }
                }),
            );
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = ResearchApi::new(&Client::new(), &base);
        let mut cursor = Cursor::default();
        let page = api.poll_update("S", &mut cursor, false)?;
        let first = page.snapshot.as_ref().unwrap();
        assert_eq!(last_message_seq(first), 201);
        assert!(first.get("conversation").is_none());
        assert_eq!(
            (page.messages.len(), cursor.events, cursor.messages),
            (200, 700, 200)
        );
        assert!(cursor.more_messages && !cursor.more_events);
        let tail = api.poll_update("S", &mut cursor, false)?;
        assert_eq!(tail.messages, [json!({"seq":201})]);
        assert!(!cursor.more_messages);
        cursor.events = 700;
        cursor.panel = Some(Default::default());
        let status = api.poll_update("S", &mut cursor, false)?;
        assert!(status.snapshot.is_some() && status.messages.is_empty());
        let full = status.snapshot.unwrap();
        assert!(full["conversation"].is_array());
        assert_eq!(last_message_seq(&full), 201);
        Ok(())
    }

    #[test]
    fn budget_removes_only_explicit_limits() {
        let parse = |args: &[&str]| {
            crate::Args::try_parse_from(
                [crate::command_name(), "session", "budget", "study"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        let args = parse(&["--max-steps", "none", "--loop-max-steps", "5"]).unwrap();
        let Some(crate::Command::Session {
            command:
                Some(SessionCommand::Budget {
                    max_steps,
                    max_total_tokens,
                    loop_max_steps,
                    ..
                }),
            ..
        }) = args.command
        else {
            panic!("expected a session budget command")
        };
        assert_eq!(max_steps, Some(Value::Null));
        assert_eq!(max_total_tokens, None);
        assert_eq!(loop_max_steps, Some(json!(5)));
        assert!(parse(&["--max-steps"]).is_err());
        assert!(parse(&["--max-steps", "0"]).is_err());
        assert!(parse(&["--max-total-tokens", "null"]).is_err());
        assert!(crate::Args::try_parse_from([
            crate::command_name(),
            "session",
            "create",
            "Test",
            "--max-steps",
            "none"
        ])
        .is_err());
    }

    #[test]
    fn creation_rejects_an_empty_replay_id() {
        for action in [vec!["run"], vec!["session", "create"]] {
            let args = ["qiushi"]
                .into_iter()
                .chain(action)
                .chain(["Measure", "--command-id", ""]);
            assert!(crate::Args::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn interactive_goals_use_spirit_and_direct_runs_stay_direct() {
        let entry = |argv: &[&str], tty| {
            let args =
                crate::Args::try_parse_from(["qiushi"].into_iter().chain(argv.iter().copied()))
                    .unwrap();
            match args.command {
                None => args.start.entry(true, tty),
                Some(crate::Command::Run(start)) => start.entry(false, tty),
                _ => unreachable!(),
            }
        };
        assert_eq!(entry(&[], true), Entry::Prepare);
        assert_eq!(
            entry(&["Study", "--briefing", "measurements"], true),
            Entry::Prepare
        );
        assert_eq!(entry(&["--goal-file", "brief.md"], true), Entry::Prepare);
        assert_eq!(entry(&["run", "Study"], true), Entry::Direct);
        assert_eq!(entry(&["Study", "--wait"], true), Entry::Direct);
        for option in ["--json", "--jsonl", "-p"] {
            assert_eq!(entry(&["Study", option], true), Entry::Noninteractive);
        }
        assert_eq!(entry(&["-"], true), Entry::Noninteractive);
        assert_eq!(entry(&["Study"], false), Entry::Noninteractive);
    }
}
