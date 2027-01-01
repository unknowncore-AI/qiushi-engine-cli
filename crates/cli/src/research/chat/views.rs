//! Terminal queries run independently of conversation writes.
use super::{display, field, ResearchApi, Result, Value};
use aros_protocol::{DirectoryListing, EntryKind, FileChunk};
use std::{num::NonZeroUsize, time::Duration};

pub(super) fn status_line(session: &Value, status: &str) -> String {
    let mut line = status
        .strip_prefix(field(session, "id"))
        .and_then(|s| s.strip_prefix(" · "))
        .unwrap_or(status)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let main = &session["main_run"];
    let actor = field(main, "actor");
    if !actor.is_empty()
        && matches!(
            field(main, "status"),
            "running" | "ready" | "pending_create" | "waiting"
        )
    {
        line.push_str(&format!(" · {}", display::actor(actor)));
    }
    if session["deleted_at"].is_null() && super::super::wait::handoff_error(session).is_some() {
        line.push_str(" · /retry-step");
    }
    line
}

fn activity(session: &Value) -> String {
    let mut rows = Vec::new();
    for run in display::active_runs(session) {
        let mut row = format!(
            "{} · {}",
            display::actor(field(run, "actor")),
            display::run_activity(run)
        );
        if let Some(title) = run["title"].as_str().filter(|t| !t.is_empty()) {
            row.push_str(&format!(" · {title}"));
        }
        rows.push(row);
    }
    rows.join("\n")
}

#[derive(Clone)]
pub(super) enum View {
    Status,
    Goal,
    Progress,
    Branches(Option<String>),
    Branch(NonZeroUsize),
    Budget,
    Steps(usize),
    Outputs {
        step: Option<u64>,
        file: Option<NonZeroUsize>,
        current: bool,
        offset: u64,
    },
    Decisions,
    History(Option<u64>),
    Jobs,
    Trace(Option<u64>),
    Tool(u64, Option<u64>),
    Input {
        path: String,
        offset: u64,
    },
    TurnTool {
        path: String,
        call: NonZeroUsize,
        offset: u64,
    },
    Files {
        root: FileRoot,
        path: String,
    },
}

fn call_number(raw: &str) -> Option<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n > 0 && n < i64::MAX as u64)
}

impl View {
    pub fn is_live_snapshot(&self) -> bool {
        matches!(
            self,
            Self::Status
                | Self::Goal
                | Self::Progress
                | Self::Branches(_)
                | Self::Budget
                | Self::Steps(_)
                | Self::Decisions
        )
    }

    pub fn parse(line: &str) -> Result<Option<Self>> {
        let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let arg = arg.trim();
        Ok(Some(match name {
            "/status" | "/study" if arg.is_empty() => Self::Status,
            "/goal" if arg.is_empty() => Self::Goal,
            "/progress" if arg.is_empty() => Self::Progress,
            "/branches" | "/parallel" => {
                if arg.contains(char::is_whitespace) {
                    return Err("Use /branches or paste the next page command.".into());
                }
                Self::Branches((!arg.is_empty()).then(|| arg.to_owned()))
            }
            "/branch" => Self::Branch(
                arg.parse()
                    .map_err(|_| "Use /branch <number> from /branches.")?,
            ),
            "/budget" if arg.is_empty() => Self::Budget,
            "/decisions" if arg.is_empty() => Self::Decisions,
            "/outputs" => {
                let usage = "Use /outputs [step [file number [current] [--offset N]]]. File numbers start at 1.";
                let mut args = arg.split_whitespace().peekable();
                let step = args.next().map(str::parse).transpose().map_err(|_| usage)?;
                let file = args.next().map(str::parse).transpose().map_err(|_| usage)?;
                let current = file.is_some() && args.next_if_eq(&"current").is_some();
                let offset = if file.is_some() && args.next_if_eq(&"--offset").is_some() {
                    args.next().ok_or(usage)?.parse().map_err(|_| usage)?
                } else {
                    0
                };
                if args.next().is_some() {
                    return Err(usage.into());
                }
                Self::Outputs {
                    step,
                    file,
                    current,
                    offset,
                }
            }
            "/steps" => Self::Steps(if arg.is_empty() {
                8
            } else {
                arg.parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("Use /steps [count].")?
            }),
            "/jobs" if arg.is_empty() => Self::Jobs,
            "/trace" if arg.is_empty() => Self::Trace(None),
            "/input" => {
                let usage = "Use /input <first Turn or Inputs file> [--offset N].";
                let (path, offset) = match arg.rsplit_once(" --offset ") {
                    Some((path, raw)) if !arg.ends_with(".md") => {
                        (path.trim_end(), raw.trim().parse().map_err(|_| usage)?)
                    }
                    _ => (arg, 0),
                };
                if !path.ends_with(".md") {
                    return Err(usage.into());
                }
                Self::Input {
                    path: path.into(),
                    offset,
                }
            }
            "/tool" if arg.contains(char::is_whitespace) => {
                let usage = "Use /tool <number> --raw or /tool <Turn file> <call number>.";
                if let Some(target) = arg.strip_suffix(" --raw") {
                    return Ok(Some(Self::Tool(
                        call_number(target.trim_end()).ok_or(usage)?,
                        Some(0),
                    )));
                }
                // Split from the right so spaces and Windows separators are literal.
                let (head, last) = arg.rsplit_once(char::is_whitespace).ok_or(usage)?;
                let (path, number, offset) = match head.trim_end().strip_suffix(" --offset") {
                    Some(target) => {
                        let offset = last.parse().map_err(|_| usage)?;
                        if let Some(number) = call_number(target.trim_end()) {
                            return Ok(Some(Self::Tool(number, Some(offset))));
                        }
                        let (path, number) = target
                            .trim_end()
                            .rsplit_once(char::is_whitespace)
                            .ok_or(usage)?;
                        (path, number, offset)
                    }
                    None => (head, last, 0),
                };
                let path = path.trim_end();
                if !path.ends_with(".md") || path.chars().any(char::is_control) {
                    return Err(usage.into());
                }
                Self::TurnTool {
                    path: path.into(),
                    call: number.parse().map_err(|_| usage)?,
                    offset,
                }
            }
            "/trace" | "/tool" => {
                let number = call_number(arg)
                    .ok_or("Use /tool <number> from /trace or /tool <Turn file> <call number>.")?;
                if name == "/trace" {
                    Self::Trace(Some(number))
                } else {
                    Self::Tool(number, None)
                }
            }
            "/history" => {
                Self::History(if arg.is_empty() {
                    None
                } else {
                    Some(arg.parse().map_err(|_| {
                        "Use /history or the earlier page shown below a conversation."
                    })?)
                })
            }
            "/files" | "/results" => Self::Files {
                root: if name == "/results" {
                    FileRoot::Results
                } else if arg.is_empty() {
                    FileRoot::Session
                } else {
                    FileRoot::Workspace
                },
                path: arg.into(),
            },
            _ => return Ok(None),
        }))
    }

    pub fn read(
        self,
        api: &ResearchApi,
        id: &str,
        known_decisions: &Value,
        branches: &mut super::overview::Branches,
    ) -> Result<String> {
        if let Self::History(before) = self {
            // A submitted answer can be on this page before the next workspace refresh.
            let mut query = vec![
                ("limit", "10".into()),
                ("include_selections", "true".into()),
                ("include_work", "false".into()),
            ];
            if let Some(seq) = before {
                query.push(("before", seq.to_string()));
            }
            let page = api.messages(id, query)?;
            let mut items = page["items"]
                .as_array()
                .ok_or("Missing messages.")?
                .iter()
                .map(|message| display::history_message(message, known_decisions))
                .collect::<Vec<_>>();
            if page["has_more"] == true {
                items.push(format!(
                    "Earlier messages: /history {}",
                    page["next_before"]
                ));
            }
            return Ok(if items.is_empty() {
                "No earlier messages.".into()
            } else {
                items.join("\n\n")
            });
        }

        match self {
            Self::Progress => {
                let data = api.request(&["sessions", id, "progress"], &[], None)?;
                return Ok(super::overview::progress_view(&data));
            }
            Self::Branch(index) => return branches.open(api, id, index),
            Self::Branches(after) => return branches.list(api, id, after),
            Self::Jobs => {
                let work = api.request(&["sessions", id, "work"], &[], None)?;
                let cli = api.shared.is_none().then(|| api.command_prefix());
                return jobs(&work, cli.as_deref());
            }
            Self::Trace(before) => return trace(api, id, before, None),
            Self::Tool(number, offset) => {
                return trace(api, id, Some(number + 1), Some((number, offset)))
            }
            Self::Input { path, offset } => {
                let (mut text, next) = input_page(api, id, &path, offset)?;
                if let Some(next) = next {
                    text.push_str(&format!("\n\nContinue  /input {path} --offset {next}"));
                }
                return Ok(text);
            }
            Self::TurnTool { path, call, offset } => {
                let page = api.request(
                    &["sessions", id, "tool-history", "turn"],
                    &[
                        ("path", path.clone()),
                        ("call", call.to_string()),
                        ("offset", offset.to_string()),
                    ],
                    None,
                )?;
                return turn_detail(&page, &path, call);
            }
            _ => {}
        }
        let session = if let Self::Outputs { step, .. } = &self {
            let mut query = vec![
                ("view", "workspace".into()),
                ("projection", "outputs".into()),
            ];
            if let Some(n) = step {
                query.push(("step", n.to_string()));
            }
            api.request(&["sessions", id], &query, None)?
        } else {
            api.chat_workspace(id)?
        };
        let decisions = || display::decisions(&session, &api.command_prefix());
        Ok(match self {
            Self::Goal => {
                let current = field(&session, "goal");
                let original = field(&session, "original_goal");
                if original.is_empty() || current == original {
                    current.to_owned()
                } else {
                    format!("Original objective\n{original}\n\nCurrent objective\n{current}")
                }
            }
            Self::Outputs {
                step,
                file,
                current,
                offset,
            } => {
                let step = output_step(&session, step)?;
                if session["id"] != id {
                    return Err(
                        "The selected session changed while reading its publication.".into(),
                    );
                }
                let legacy;
                let record = if step.get("outputs").is_some() && step["session_id"] == id {
                    step
                } else {
                    // Older services ignore projection and return a workspace summary.
                    legacy = api.step_record(
                        id,
                        step["id"].as_str().ok_or("Missing step ID.")?,
                        step["run_id"].as_str().ok_or("Missing step run ID.")?,
                    )?;
                    &legacy
                };
                if let Some(index) = file {
                    let files = SessionFiles::new(api.clone(), &session, FileRoot::Session)?;
                    files.preview_output(record, index, current, offset)?
                } else {
                    let has_results =
                        display::results_directory(&session).is_some() || api.shared.is_some();
                    step_files(record, has_results)?
                }
            }
            Self::Steps(count) => {
                let steps = session["steps"].as_array().ok_or("Missing steps.")?;
                let mut rows = Vec::new();
                if steps.len() < count && display::has_preparation(&session) {
                    rows.push("Step 0  Spirit · Research preparation".to_owned());
                } else if steps.is_empty() {
                    return Ok("No steps yet.".into());
                }
                rows.extend(steps[steps.len().saturating_sub(count)..].iter().map(|s| {
                    let mut row = format!(
                        "Step {}  {} · {} · {}",
                        s["ordinal"],
                        display::actor(field(s, "role")),
                        field(s, "phase"),
                        field(s, "status")
                    );
                    if let Some(calls) = s["tool_count"].as_u64() {
                        row.push_str(&format!(" · {calls} tool calls"));
                    }
                    row
                }));
                rows.join("\n")
            }
            Self::Decisions => {
                let items = decisions();
                if items.is_empty() {
                    "No pending decisions.".into()
                } else {
                    items
                }
            }
            Self::Budget => {
                let mut text = format!(
                    "{}\n{}",
                    display::status(&session),
                    display::usage(&session)
                );
                if let Some(remaining) = session["budget"]["steps_remaining"].as_u64() {
                    text.push_str(&format!("\nRemaining steps: {remaining}"));
                }
                if let Some(max) = session["loops"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|item| item["id"] == session["current_loop"])
                    .and_then(|item| item["max_steps"].as_u64())
                {
                    text.push_str(&format!("\nCurrent loop limit: {max} steps"));
                }
                text
            }
            Self::Status => [
                api.conversation_status(&session),
                activity(&session),
                decisions(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
            Self::Files { root, path } => return files(api, &session, root, &path),
            Self::History(_)
            | Self::Trace(_)
            | Self::Tool(..)
            | Self::Input { .. }
            | Self::TurnTool { .. }
            | Self::Jobs
            | Self::Progress
            | Self::Branch(_)
            | Self::Branches(_) => unreachable!(),
        })
    }
}

fn output_step(session: &Value, number: Option<u64>) -> Result<&Value> {
    if number == Some(0) {
        return Err("Step 0 is research preparation. Use /history for attachments.".into());
    }
    let steps = session["steps"].as_array().ok_or("Missing steps.")?;
    match number {
        None => steps
            .iter()
            .rev()
            .find(|s| s["status"] == "committed")
            .ok_or_else(|| "No completed steps yet. Use /history for attachments.".into()),
        Some(n) => {
            let step = steps
                .iter()
                .find(|s| s["ordinal"] == n)
                .ok_or("Step not found. Use /steps to see recent steps.")?;
            if step["status"] != "committed" {
                return Err(format!("Step {n} has no committed result.").into());
            }
            Ok(step)
        }
    }
}

fn step_files(record: &Value, has_results_dir: bool) -> Result<String> {
    let number = record["ordinal"].as_u64().ok_or("Missing step number.")?;
    let files: Vec<_> = display::file_references(record).collect();
    let incomplete = display::incomplete_files(record, files.len());
    let errors: Vec<_> = display::file_errors(record).collect();
    if files.is_empty() && !incomplete {
        let mut text = if errors.is_empty() {
            format!("Step {number} lists no files.")
        } else {
            format!("Step {number} · No files available\n{}", errors.join("\n"))
        };
        for reference in display::other_outputs(record) {
            text.push('\n');
            text.push_str(&reference);
        }
        if let Some(previous) = display::previous_files_step(record) {
            text.push_str(&format!("\nEarlier files: /outputs {previous}"));
        }
        if has_results_dir {
            text.push_str("\n/results   Results folder");
        }
        text.push_str("\n/files     Session files\n/history   Attachments");
        return Ok(text);
    }
    let mut lines = vec![format!("Files from Step {number}")];
    let mut previous = None;
    for (index, file) in files.into_iter().enumerate() {
        let mode = if file.snapshot.is_some() {
            "Snapshot"
        } else {
            "Current files"
        };
        if previous != Some(mode) {
            lines.push(mode.into());
            previous = Some(mode);
        }
        lines.push(format!("  {}  {file}", index + 1));
    }
    if previous.is_some() {
        lines.push(format!("Preview: /outputs {number} 1"));
    }
    lines.extend(errors);
    lines.extend(display::other_outputs(record));
    if incomplete {
        lines.push("Some file references are incomplete and could not be listed.".into());
    }
    Ok(display::plain(&lines.join("\n")))
}

// A watched job can also be an active execution. Read the session's current
// work once and keep one row per execution, even before the first receipt.
fn jobs(work: &Value, command: Option<&str>) -> Result<String> {
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for key in ["active_executions", "jobs"] {
        for job in work[key]
            .as_array()
            .ok_or("Execution state is unavailable.")?
        {
            let id = job["execution_id"]
                .as_str()
                .ok_or("Missing execution ID.")?;
            if !seen.insert(id) {
                continue;
            }
            let receipt = &job["receipt"];
            let status = match field(receipt, "status") {
                "" => "awaiting receipt",
                "paused" if receipt["started_at"].is_null() => "paused before start",
                status => status,
            };
            let mut row = format!("{}  · {status}", display::plain(id));
            if let Some(exit) = receipt["exit_code"].as_i64() {
                row.push_str(&format!(" · exit {exit}"));
            }
            let control = field(&job["control"], "state");
            if matches!(control, "pausing" | "resuming" | "cancelling") {
                row.push_str(&format!(" · {control}"));
            }
            if job["delivery_pending"] == true {
                row.push_str(" · result pending delivery");
            }
            if let Some(run) = job["origin_run_id"].as_str() {
                row.push_str(&format!("\n  Run {}", display::plain(run)));
            }
            rows.push(row);
        }
    }
    if rows.is_empty() {
        return Ok("No outstanding commands in the current research loop.".into());
    }
    rows.insert(0, "Current commands · /jobs to refresh".to_owned());
    if let Some(cli) = command {
        rows.push(format!(
            "\nInspect one command in a shell\n  {cli} exec show ID\nStop only that command\n  {cli} exec cancel ID"
        ));
    }
    rows.push("/pause and /cancel apply to the whole study.".to_owned());
    Ok(rows.join("\n"))
}

#[test]
fn pending_and_watched_executions_share_one_row_and_keep_control_separate() {
    let state = serde_json::json!({
        "active_executions": [
            {"execution_id":"a-1","receipt":{"status":"running"},"control":{"state":"cancelling"}},
            {"execution_id":"a-2","receipt":null},
            {"execution_id":"a-3","receipt":{"status":"paused"}}
        ],
        "jobs":[{"execution_id":"a-1"},{"execution_id":"a-4","receipt":{"status":"completed","exit_code":0},"delivery_pending":true}]
    });
    let text = jobs(&state, Some("cli")).unwrap();
    assert_eq!(text.matches("a-1").count(), 1);
    assert!(text.contains("running · cancelling"));
    assert!(text.contains("a-2  · awaiting receipt"));
    assert!(text.contains("paused before start"));
    assert!(text.contains("exit 0 · result pending delivery"));
    assert!(text.contains("cli exec show ID"));
    assert!(!jobs(&state, None).unwrap().contains("exec cancel"));
    assert!(jobs(&Value::Null, None).is_err());
}

// Keep summaries and receipts separate. An index page can contain calls from
// many runs, and the session filter may leave gaps or even an empty page.
#[derive(Default)]
pub(super) struct Calls {
    pub items: Vec<Value>,
    pub next: Option<u64>,
}

pub(super) fn calls(
    api: &ResearchApi,
    id: &str,
    before: Option<u64>,
    limit: usize,
) -> Result<Calls> {
    let mut query = vec![("limit", limit.to_string())];
    if let Some(seq) = before {
        query.push(("before", seq.to_string()));
    }
    let mut page = api.request(&["sessions", id, "tool-history"], &query, None)?;
    let Value::Array(items) = page["items"].take() else {
        return Err("Missing tool calls.".into());
    };
    Ok(Calls {
        items,
        next: page["next_before"].as_u64(),
    })
}

fn tool_status(item: &Value) -> &str {
    if item["is_error"] == true {
        "failed"
    } else {
        field(item, "status")
    }
}

pub(super) fn call_parts(item: &Value) -> (&str, &str, String, Option<&str>) {
    let actor = display::actor(field(item, "actor"));
    let status = tool_status(item);
    let mut name = field(item, "name").to_owned();
    if let Some(action) = item["action"]
        .as_str()
        .filter(|s| !s.is_empty() && *s != name)
    {
        name.push_str(&format!(" {action}"));
    }
    let title = item["title"]
        .as_str()
        .filter(|t| !t.is_empty() && !t.contains(['@', '?', '=']));
    (actor, status, name, title)
}

fn call_row(item: &Value, width: usize) -> String {
    use super::super::terminal::clip;
    use unicode_width::UnicodeWidthStr;

    let seq = &item["sequence"];
    let (actor, status, tool, title) = call_parts(item);
    let mut full = format!("#{seq}  {status}  {actor} · {tool}");
    if let Some(title) = title {
        full.push_str(&format!("  {}", clip(title, 72)));
    }
    if full.width() <= width {
        return full;
    }
    // Keep the call number, failures and the distinguishing part of a
    // filename visible. The detail header always carries the full actor.
    let state = if status == "completed" { "✓" } else { status };
    let mut short = format!("#{seq}  {state} {tool}");
    if let Some(title) = title {
        let space = width.saturating_sub(short.width() + 2);
        let title = if title.width() > space
            && matches!(
                field(item, "name"),
                "read" | "read_file" | "read_image" | "write" | "edit" | "files"
            ) {
            title
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(title)
        } else {
            title
        };
        short.push_str(&format!("  {title}"));
    }
    if short.width() + actor.width() + 3 <= width {
        short.push_str(&format!(" · {actor}"));
    }
    short
}

pub(super) fn call_detail(
    api: &ResearchApi,
    id: &str,
    item: &Value,
    offset: Option<u64>,
) -> Result<(String, Option<u64>)> {
    let seq = item["sequence"].as_u64().ok_or("Missing call number.")?;
    let actor = display::actor(field(item, "actor"));
    let query = offset.map_or_else(
        || ("view", "summary".to_owned()),
        |n| ("offset", n.to_string()),
    );
    let mut record = api.request(
        &[
            "sessions",
            id,
            "tool-history",
            item["run_id"].as_str().ok_or("Missing run ID.")?,
            item["tool_call_id"].as_str().ok_or("Missing call ID.")?,
        ],
        &[query],
        None,
    )?;
    if offset.is_some() {
        if record.get("text").is_none() {
            return Err(
                "This service needs a Turn path. Open the saved Turn in Files and press T.".into(),
            );
        }
        // Older services report the tool error on the list item only.
        if record["is_error"].is_null() && item["is_error"] == true {
            record["is_error"] = true.into();
        }
        let text = tool_page(&record, &format!("#{seq}  {actor}"), &seq.to_string())?;
        return Ok((text, record["next_offset"].as_u64()));
    }
    let saved = record.get("record").unwrap_or(&record);
    let at_submit =
        if saved["call"]["name"] == "ttcs" && saved["call"]["arguments"]["action"] == "submit" {
            "At submission  "
        } else {
            ""
        };
    let mut text = format!(
        "#{seq}  {actor}  ·  {at_submit}{}",
        super::streams::saved_tool(saved)
    );
    related_traces(&mut text, &record);
    let label = if record["partial"] == true {
        "Full arguments and result"
    } else {
        "Arguments and result"
    };
    text.push_str(&format!("\n{label}  /tool {seq} --raw"));
    Ok((text, None))
}

fn related_traces(text: &mut String, record: &Value) {
    let published = &record["scaling_result"];
    if let (Some(status), Some(done), Some(total)) = (
        published["status"].as_str(),
        published["completed"].as_u64(),
        published["total"].as_u64(),
    ) {
        text.push_str(&format!(
            "\nPublished result  {done}/{total} branches completed"
        ));
        if status != "completed" {
            text.push_str(&format!("  ·  {}", display::plain(status)));
        }
    }
    let request = &record["requested_by"];
    if let (Some(path), Some(call)) = (request["path"].as_str(), request["call"].as_u64()) {
        text.push_str(&format!(
            "\nRequested by  /tool {} {call}",
            display::plain(path)
        ));
    }
    if let Some(paths) = record["related_traces"]
        .as_array()
        .filter(|p| !p.is_empty())
    {
        text.push_str("\nRelated traces");
        for path in paths.iter().filter_map(Value::as_str) {
            text.push_str("\n  ");
            text.push_str(&display::plain(path));
        }
    }
}

// The service pages the saved JSON. Keep its byte offset even if the terminal
// removes control characters or wraps the page differently.
fn turn_detail(page: &Value, path: &str, call: NonZeroUsize) -> Result<String> {
    tool_page(
        page,
        &format!("{path}  ·  call {call}"),
        &format!("{path} {call}"),
    )
}

fn tool_page(page: &Value, title: &str, target: &str) -> Result<String> {
    let mut text = display::plain(&format!(
        "{title}  ·  {}  {}",
        field(page, "name"),
        tool_status(page)
    ));
    if let Some(cwd) = page["working_directory"].as_str() {
        text.push_str(&format!("\nWorking directory  {}", display::plain(cwd)));
    }
    related_traces(&mut text, page);
    let body = page["text"].as_str().ok_or("Missing saved tool page.")?;
    text.push_str("\n\n");
    text.push_str(&display::plain(body));
    if let Some(next) = page["next_offset"].as_u64() {
        text.push_str(&format!(
            "\n\nContinue  /tool {} --offset {next}",
            display::plain(target)
        ));
    }
    Ok(text)
}

fn trace(
    api: &ResearchApi,
    id: &str,
    before: Option<u64>,
    selected: Option<(u64, Option<u64>)>,
) -> Result<String> {
    let page = calls(api, id, before, if selected.is_some() { 1 } else { 12 })?;
    if let Some((number, offset)) = selected {
        let item = page
            .items
            .first()
            .filter(|item| item["sequence"] == number)
            .ok_or("Call not found in this study. Use /trace.")?;
        return Ok(call_detail(api, id, item, offset)?.0);
    }
    if page.items.is_empty() && page.next.is_none() {
        return Ok("No saved tool calls on this page.".into());
    }
    let mut rows = vec![
        "Saved calls · newest first    /tool <number> for summary, add --raw for full I/O".into(),
    ];
    rows.extend(page.items.iter().map(|item| call_row(item, usize::MAX)));
    if let Some(next) = page.next {
        rows.push(format!("Earlier calls  /trace {next}"));
    }
    Ok(rows.join("\n"))
}

#[derive(Clone, Copy)]
pub(super) enum FileRoot {
    Personal,
    Session,
    Workspace,
    Results,
}

fn input_page(
    api: &ResearchApi,
    id: &str,
    path: &str,
    offset: u64,
) -> Result<(String, Option<u64>)> {
    let mut page = api.request(
        &["sessions", id, "trace-input"],
        &[("path", path.to_owned()), ("offset", offset.to_string())],
        None,
    )?;
    let Value::String(text) = page["text"].take() else {
        return Err("Missing saved input.".into());
    };
    let next = page["next_offset"].as_u64();
    if next.is_some_and(|n| n <= offset) {
        return Err("Saved input did not advance.".into());
    }
    Ok((text, next))
}

#[derive(Clone)]
pub(super) struct SessionFiles {
    api: ResearchApi,
    session: String,
    root: String,
    results_at: Option<&'static str>,
    pub(super) standard_results: bool,
}

impl SessionFiles {
    pub fn new(mut api: ResearchApi, session: &Value, root: FileRoot) -> Result<Self> {
        let cwd = session["working_directory"].as_str();
        let standard_results = matches!(root, FileRoot::Results)
            && api.shared.is_none()
            && session["session_directory"]
                .as_str()
                .zip(cwd)
                .is_some_and(|(dir, cwd)| {
                    cwd.split(['/', '\\'])
                        .eq(dir.split(['/', '\\']).chain(["workspace"]))
                });
        let (root, area) = match root {
            FileRoot::Personal => {
                if api.shared.is_some() {
                    return Err("Personal files are unavailable in a shared session.".into());
                }
                (Some(".".to_owned()), None)
            }
            FileRoot::Session => (
                session["session_directory"]
                    .as_str()
                    .or(cwd)
                    .map(str::to_owned),
                None,
            ),
            FileRoot::Workspace => (cwd.map(str::to_owned), Some("workspace")),
            FileRoot::Results => (display::results_directory(session), Some("deliverables")),
        };
        if let Some(route) = &mut api.shared {
            route.session = Some(field(session, "id").to_owned());
            route.area = area.map(str::to_owned);
        }
        let root = match root {
            Some(root) => root,
            None if api.shared.is_some() => area.unwrap_or_else(|| field(session, "id")).to_owned(),
            None if area == Some("deliverables") => {
                return Err("No separate results directory. Use /files.".into())
            }
            None => return Err("Missing working directory.".into()),
        };
        let results_at = match area {
            Some("deliverables") => Some(""),
            None if session["session_directory"].is_string() => Some("deliverables"),
            _ => None,
        };
        Ok(Self {
            api,
            session: field(session, "id").to_owned(),
            root,
            results_at,
            standard_results,
        })
    }

    pub fn input_at(&self, path: &str, offset: u64) -> Result<(String, Option<u64>)> {
        input_page(&self.api, &self.session, path, offset)
    }

    pub fn empty_folder(&self, relative: &str) -> &'static str {
        if self.results_at == Some(relative) {
            "Empty folder\n/outputs   Step files\n/files     Session files\n/history   Attachments"
        } else {
            "Empty folder"
        }
    }

    pub fn path(&self, relative: &str) -> String {
        if relative.is_empty() {
            self.root.clone()
        } else if self.root == "." {
            relative.to_owned()
        } else {
            display::join_directory(&self.root, relative)
        }
    }

    fn service_path(&self, path: &str) -> String {
        // The shared project service already scopes paths to the selected session area.
        if self.api.shared.is_some() {
            if path.is_empty() {
                ".".to_owned()
            } else {
                path.to_owned()
            }
        } else {
            self.path(path)
        }
    }

    fn file_request(&self, read: bool) -> Result<reqwest::blocking::RequestBuilder> {
        let parts: &[&str] = if read {
            &["v1", "files", "read"]
        } else {
            &["v1", "files"]
        };
        let url = if let Some(route) = &self.api.shared {
            route.files(&self.api.base, &parts[1..])?
        } else {
            crate::endpoint(&self.api.base, parts)?
        };
        Ok(self.api.client.get(url).timeout(Duration::from_secs(30)))
    }

    pub fn list(&self, path: &str, limit: usize) -> Result<DirectoryListing> {
        let response = self
            .file_request(false)?
            .query(&[("path", self.service_path(path))])
            .query(&[("max_entries", limit)])
            .send()?;
        Ok(crate::checked(response)?.json()?)
    }

    pub fn read_at(&self, path: &str, offset: u64) -> Result<FileChunk> {
        let mut request = self
            .file_request(true)?
            .query(&[("path", self.service_path(path))]);
        if offset > 0 {
            request = request.query(&[("offset", offset)]);
        }
        read_chunk(request)
    }

    pub(super) fn session_relative<'a>(&self, path: &'a str) -> Option<&'a str> {
        let root = self.root.trim_end_matches(['/', '\\']);
        let (prefix, suffix) = path.split_at_checked(root.len())?;
        if !prefix.split(['/', '\\']).eq(root.split(['/', '\\'])) {
            return None;
        }
        let relative = suffix.strip_prefix(['/', '\\'])?;
        relative
            .split(['/', '\\'])
            .all(|part| !matches!(part, "" | "." | ".."))
            .then_some(relative)
    }

    /// Return the logical browser path while preserving native separators for service requests.
    pub(super) fn normalized_session_relative(&self, path: &str) -> Option<String> {
        self.session_relative(path)
            .map(|relative| relative.replace('\\', "/"))
    }

    fn current_path<'a>(&self, file: &display::PublishedFile<'a>) -> Result<&'a str> {
        let relative = self.session_relative(file.current_path);
        if file.snapshot.is_some() && relative.is_none() {
            return Err(
                "Current file location is unavailable in this session. Use /outputs or /files."
                    .into(),
            );
        }
        if self.api.shared.is_some() {
            return relative.ok_or_else(|| "This file is outside the shared session.".into());
        }
        Ok(file.current_path)
    }

    pub fn publication_request<'a>(
        &self,
        file: &display::PublishedFile<'a>,
        current: bool,
    ) -> Result<(&'a str, reqwest::blocking::RequestBuilder)> {
        let request = self.file_request(true)?;
        let (path, request) = if let Some(id) = file.snapshot.filter(|_| !current) {
            (file.path, request.query(&[("snapshot_id", id)]))
        } else {
            (self.current_path(file)?, request)
        };
        Ok((path, request.query(&[("path", path)])))
    }

    fn preview_output(
        &self,
        record: &Value,
        index: NonZeroUsize,
        current: bool,
        offset: u64,
    ) -> Result<String> {
        let number = record["ordinal"].as_u64().ok_or("Missing step number.")?;
        let file = display::file_references(record)
            .nth(index.get() - 1)
            .ok_or_else(|| {
                format!("File not found. Use /outputs {number} to list the step files.")
            })?;
        let (path, mut request) = self.publication_request(&file, current)?;
        let (version, link) = if file.snapshot.is_some() && !current {
            let link = if self.session_relative(file.current_path).is_some() {
                format!("\nCurrent file: /outputs {number} {index} current")
            } else {
                String::new()
            };
            ("snapshot", link)
        } else {
            let link = if file.snapshot.is_some() {
                format!("\nStep snapshot: /outputs {number} {index}")
            } else {
                String::new()
            };
            ("current", link)
        };
        if offset != 0 {
            if !current && file.snapshot.is_none() {
                return Err(
                    "The step snapshot is unavailable. Open the current file explicitly.".into(),
                );
            }
            request = request.query(&[("offset", offset)]);
        }
        let chunk = read_chunk(request)?;
        if chunk.offset != offset {
            return Err("The file service returned a different page.".into());
        }
        let mode = if version == "current" { " current" } else { "" };
        let body = format_preview_body(&chunk, number, index, mode)?;
        Ok(display::plain(&format!(
            "Step {number} · {version} · {path}\n{body}{link}"
        )))
    }
}

fn format_preview_body(
    chunk: &FileChunk,
    step: u64,
    index: NonZeroUsize,
    mode: &str,
) -> Result<String> {
    Ok(match chunk_text(chunk) {
        None => format!("Binary file · {} bytes", chunk.total_bytes),
        Some("") if chunk.truncated || chunk.offset > 0 => {
            return Err(
                "No complete text at this offset. Reopen the file from the beginning.".into(),
            );
        }
        Some("") => "Empty file".into(),
        Some(text) if chunk.truncated => {
            // The last UTF-8 character may belong to the next page.
            let next = chunk.offset + text.len() as u64;
            format!("{text}\n… ({next} of {} bytes)\nContinue  /outputs {step} {index}{mode} --offset {next}", chunk.total_bytes)
        }
        Some(text) => text.to_owned(),
    })
}

pub(super) fn read_chunk(request: reqwest::blocking::RequestBuilder) -> Result<FileChunk> {
    let response = request.query(&[("max_bytes", 65536)]).send()?;
    Ok(crate::checked(response)?.json()?)
}

pub(super) fn chunk_text(chunk: &FileChunk) -> Option<&str> {
    if chunk.data.contains(&0) {
        return None;
    }
    match std::str::from_utf8(&chunk.data) {
        Ok(text) => Some(text),
        Err(e) if chunk.truncated && e.error_len().is_none() => {
            std::str::from_utf8(&chunk.data[..e.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

fn files(api: &ResearchApi, session: &Value, root: FileRoot, subdir: &str) -> Result<String> {
    let files = SessionFiles::new(api.clone(), session, root)?;
    let listing = files.list(subdir, 100)?;
    let mut lines = vec![files.path(subdir)];
    if listing.entries.is_empty() {
        lines.extend(
            files
                .empty_folder(subdir)
                .lines()
                .map(|line| format!("  {line}")),
        );
    }
    for entry in listing.entries {
        let name = entry.path.rsplit('/').next().unwrap_or_default();
        lines.push(match entry.kind {
            EntryKind::Directory => format!("  {name}/"),
            EntryKind::File => format!("  {name}  {} B", entry.size_bytes),
            _ => format!("  {name}"),
        });
    }
    if listing.truncated {
        let path = super::super::routing::shell_arg(&files.service_path(subdir));
        let command = files.api.command_prefix();
        lines.push(format!(
            "Longer listing: {command} files list --max-entries 10000 -- {path}"
        ));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::SharedProjectRoute;

    #[test]
    fn scaling_receipt_keeps_original_counts_separate_from_published_work() {
        let page = serde_json::json!({
            "name":"ttcs", "status":"completed", "text":"Arguments\n{}\nResult\n0/3 at submission",
            "scaling_result":{"status":"completed", "completed":3, "total":3},
            "related_traces":["Sessions/S/trace/Step_2/TTCS-Generator_1/Turn_1.md"]
        });
        let detail = tool_page(&page, "#4", "4").unwrap();
        assert!(detail.contains("Published result  3/3 branches completed"));
        assert!(detail.contains("TTCS-Generator_1/Turn_1.md"));
        assert!(detail.ends_with("0/3 at submission"));
        let mut failed = page;
        failed["scaling_result"]["status"] = "failed".into();
        failed["scaling_result"]["completed"] = 2.into();
        assert!(tool_page(&failed, "#4", "4")
            .unwrap()
            .contains("2/3 branches completed  ·  failed"));
    }

    #[test]
    fn turn_and_sequence_lookups_share_related_traces() -> Result<()> {
        use axum::{extract::Query, routing::get, Json, Router};
        use serde_json::json;
        use std::collections::HashMap;

        const FILE: &str = r"Sessions\S 光 #1\trace\Step_2\Knowledge_1\Turn_1.md";
        const PARENT: &str = "Sessions/S 光 #1/trace/Step_2/Agent1_1/Turn_3.md";
        const RELATED: &str = "Sessions/S 光 #1/trace/Step_2/Knowledge_3/Turn_1.md";
        const START: &str = "Arguments\n{\n  \"content\": \"拟合 α🌐";
        const END: &str = "\"\n}\n\nResult\n{\n  \"text\": \"已保存\"\n}";
        let record = || {
            json!({
                "call":{"name":"write","arguments":{"path":"fit.txt","content":"fitted α"}},
                "result":{"content":[{"type":"text","text":"saved"}]},
                "status":"completed", "related_traces":[RELATED],
                "requested_by":{"kind":"trace_tool","path":PARENT,"call":4}
            })
        };
        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/", listener.local_addr()?).parse()?;
        let app = Router::new()
            .route("/v1/research/sessions/S/trace-input",
                get(move |Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query["path"], FILE);
                    match query["offset"].as_str() {
                        "0" => Json(json!({"text":"拟合 α🌐", "next_offset":"拟合 α🌐".len()})),
                        n if n == "拟合 α🌐".len().to_string() => Json(json!({"text":"β", "next_offset":null})),
                        _ => panic!("wrong input byte offset"),
                    }
                }))
            .route("/v1/research/sessions/S/tool-history/turn",
                get(move |Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query["path"], FILE);
                    assert_eq!(query["call"], "2");
                    let (text, next) = match query["offset"].parse::<usize>().unwrap() {
                        0 => (START, Some(START.len())),
                        n if n == START.len() => (END, None),
                        _ => panic!("wrong byte offset"),
                    };
                    Json(json!({"name":"write", "status":"completed",
                        "working_directory":"Sessions/S 光 #1/workspace", "related_traces":[RELATED],
                        "requested_by":{"kind":"trace_tool","path":PARENT,"call":4},
                        "text":text, "next_offset":next}))
                }))
            .route("/v1/research/sessions/S/tool-history", get(|| async {
                Json(json!({"items":[{"sequence":42, "actor":"Agent3", "run_id":"r", "tool_call_id":"c"}]}))
            }))
            .route("/v1/research/sessions/S/tool-history/r/c",
                get(move |Query(query): Query<HashMap<String, String>>| async move {
                    let Some(offset) = query.get("offset") else { return Json(record()) };
                    let (text, next) = match offset.parse::<usize>().unwrap() {
                        0 => (START, Some(START.len())),
                        n if n == START.len() => (END, None),
                        _ => panic!("wrong byte offset"),
                    };
                    Json(json!({"name":"write", "status":"completed", "text":text,
                        "next_offset":next, "related_traces":[RELATED]}))
                }));
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let inspect = |line: &str| {
            View::parse(line)?
                .unwrap()
                .read(&api, "S", &Value::Null, &mut Default::default())
        };
        let input = inspect(&format!("/input {FILE}"))?;
        let (text, next) = input.split_once("\n\nContinue  ").unwrap();
        assert_eq!(text, "拟合 α🌐");
        assert_eq!(inspect(next)?, "β");
        let turn = inspect(&format!("/tool {FILE} 2"))?;
        assert!(turn.contains("write") && turn.contains("Sessions/S 光 #1/workspace"));
        assert!(turn.contains(RELATED));
        assert!(turn.contains(&format!("Requested by  /tool {PARENT} 4")));
        let (first, continuation) = turn.split_once("\n\nContinue  ").unwrap();
        assert!(first.ends_with(START));
        assert_eq!(
            continuation,
            format!("/tool {FILE} 2 --offset {}", START.len())
        );
        let last = inspect(continuation)?;
        assert!(last.ends_with(END) && !last.contains("Continue  "));
        let sequence = inspect("/tool 42")?;
        assert!(sequence.starts_with("#42  Actuator") && sequence.contains(RELATED));
        assert!(!sequence.contains("fitted α"));
        assert!(sequence.contains(&format!("Requested by  /tool {PARENT} 4")));
        assert!(sequence.contains("/tool 42 --raw"));
        let failed = json!({"sequence":42, "actor":"Agent3", "run_id":"r", "tool_call_id":"c",
            "name":"list","action":"list", "is_error":true});
        assert_eq!(call_parts(&failed).2, "list");
        let (detail, _) = call_detail(&api, "S", &failed, Some(0))?;
        assert!(detail.lines().next().unwrap().ends_with("write  failed"));
        let raw = inspect("/tool 42 --raw")?;
        let (page, next) = raw.split_once("\n\nContinue  ").unwrap();
        assert!(
            page.starts_with("#42  Actuator") && page.contains(RELATED) && page.ends_with(START)
        );
        assert_eq!(next, format!("/tool 42 --offset {}", START.len()));
        assert!(inspect(next)?.ends_with(END));
        Ok(())
    }

    #[test]
    fn narrow_calls_distinguish_files_and_keep_failure_visible() {
        use serde_json::json;
        use unicode_width::UnicodeWidthStr;
        let mut item = json!({"sequence":42,"actor":"Agent1","name":"read","status":"completed",
            "title":"Sessions/one/workspace/data/原始数据.csv"});
        for (path, name) in [
            ("Sessions/one/workspace/data/原始数据.csv", "原始数据.csv"),
            (r"Sessions\one\workspace\data\校准数据.csv", "校准数据.csv"),
        ] {
            item["title"] = json!(path);
            let row = call_row(&item, 34);
            assert!(row.starts_with("#42") && row.contains(name) && row.width() <= 34);
            assert!(call_row(&item, 100).contains("Orchestrator"));
        }
        item["is_error"] = json!(true);
        assert!(call_row(&item, 34).contains("failed"));
        item["title"] = json!("path/user?key=private");
        assert!(!call_row(&item, 22).contains("private"));
    }

    #[test]
    fn turn_commands_preserve_paths_and_require_positive_call_numbers() -> Result<()> {
        for path in [
            "trace/Step_2/Agent1_1/Turn_3.md",
            "Step_2/Knowledge_1/Turn_1.md",
        ] {
            assert!(matches!(
                View::parse(&format!("/tool {path} 12"))?,
                Some(View::TurnTool { path: selected, call, offset: 0 }) if selected == path && call.get() == 12
            ));
        }
        for line in [
            "/input",
            "/input Turn_1.md --offset -1",
            "/input Turn_1.md --offset",
            "/tool 0",
            "/tool 0 --raw",
            "/tool 1 --offset -1",
            "/tool 9223372036854775807 --raw",
            "/tool 1 2",
            "/tool Turn_1.md",
            "/tool Turn_1.md 0",
            "/tool Turn_1.md x",
            "/tool Turn_1.md 1 --offset -1",
        ] {
            assert!(View::parse(line).is_err(), "{line}");
        }
        Ok(())
    }

    #[test]
    fn retry_hint_requires_an_actionable_handoff() {
        let mut session = serde_json::json!({"id":"S", "status":"needs_attention"});
        let status = |s: &Value| status_line(s, "S · Research needs attention\nMore");
        assert_eq!(status(&session), "Research needs attention");
        session["handoff_error"] = serde_json::json!({"message":"Missing handoff"});
        assert_eq!(status(&session), "Research needs attention · /retry-step");
        session["execution_control"] = serde_json::json!({"state":"paused"});
        assert!(!status(&session).contains("/retry-step"));
        session["execution_control"] = Value::Null;
        session["deleted_at"] = serde_json::json!("yesterday");
        assert!(!status(&session).contains("/retry-step"));
    }

    #[test]
    fn outputs_selects_committed_steps_by_number_independently_of_messages() {
        let session = serde_json::json!({"steps": [
            {"ordinal": 2, "status": "committed"},
            {"ordinal": 5, "status": "committed"},
            {"ordinal": 6, "status": "prepared"}
        ]});
        let select = |line| {
            let Some(View::Outputs { step: number, .. }) = View::parse(line)? else {
                panic!()
            };
            output_step(&session, number)
        };
        assert_eq!(select("/outputs").unwrap()["ordinal"], 5);
        assert_eq!(select("/outputs 2").unwrap()["ordinal"], 2);
        assert!(matches!(
            View::parse("/outputs 2 1 current").unwrap(),
            Some(View::Outputs { step: Some(2), file: Some(n), current: true, offset: 0 }) if n.get() == 1
        ));
        for line in [
            "/outputs 0",
            "/outputs 1",
            "/outputs 6",
            "/outputs bad",
            "/outputs 2 0",
            "/outputs 2 current",
            "/outputs current",
            "/outputs 2 2 3",
            "/outputs 2 1 current extra",
            "/outputs 2 --offset 7",
            "/outputs 2 1 --offset -2",
            "/outputs 2 1 current --offset",
        ] {
            assert!(select(line).is_err());
        }
        assert!(output_step(&serde_json::json!({"steps":[]}), None).is_err());
    }

    #[test]
    fn outputs_preserves_snapshot_paths_and_never_substitutes_the_current_file() {
        let mut record = serde_json::json!({"ordinal": 5, "outputs": {"files": [
            {"mode": "snapshot", "path": "current.csv", "snapshot_id": "v2", "snapshot_path": "work/光.csv"},
            {"mode": "snapshot", "snapshot_id": "v2", "snapshot_path": "work/figure.svg"},
            {"mode": "current", "path": "live.csv"}
        ]}});
        assert_eq!(step_files(&record, false).unwrap(),
            "Files from Step 5\nSnapshot\n  1  work/光.csv\n  2  work/figure.svg\nCurrent files\n  3  live.csv\nPreview: /outputs 5 1");
        record["outputs"]["files"][0]["snapshot_path"] = Value::Null;
        let partial = step_files(&record, false).unwrap();
        assert!(partial.contains("incomplete") && partial.contains("work/figure.svg"));
        assert!(!partial.contains("current.csv"));
        record["outputs"] = Value::Null;
        let empty = step_files(&record, false).unwrap();
        assert!(empty.contains("/history") && empty.contains("/files"));
        assert!(!empty.contains("/outputs"));
        record["trace"] = serde_json::json!({"previous_files_step": 2});
        let hint = step_files(&record, false).unwrap();
        assert!(
            hint.contains("Step 5 lists no files") && hint.contains("\nEarlier files: /outputs 2")
        );
        record["trace"]["previous_files_step"] = serde_json::json!(5);
        assert!(!step_files(&record, false).unwrap().contains("/outputs"));
    }

    #[test]
    fn failed_declarations_are_visible_but_not_preview_numbers() {
        let mut record = serde_json::json!({"ordinal": 3, "outputs": {
            "files": [{"artifact_index": 1, "mode": "snapshot", "path": "study/result.csv",
                "snapshot_id": "saved", "snapshot_path": "result.csv"}],
            "file_errors": [
                {"artifact_index": 0, "code": "missing", "path": "study/absent.csv"},
                {"artifact_index": 2, "code": "not_file", "path": "study/plots"},
                {"artifact_index": 3, "code": "unavailable", "path": "study/source.csv"}
            ]
        }});
        let mixed = step_files(&record, true).unwrap();
        assert!(mixed.contains("  1  result.csv · artifacts[1]"));
        assert!(mixed.contains("artifacts[0] · Missing from snapshot: study/absent.csv"));
        assert!(mixed.contains("artifacts[2] · Not a file in snapshot: study/plots"));
        assert!(mixed.contains("artifacts[3] · Snapshot file unavailable: study/source.csv"));
        record["outputs"]["files"] = serde_json::json!([]);
        let failed = step_files(&record, true).unwrap();
        assert!(failed.contains("study/absent.csv"));
        assert!(!failed.contains("lists no files") && !failed.contains("Preview file"));
    }

    #[test]
    fn preview_uses_the_selected_snapshot_even_when_a_live_path_exists() -> Result<()> {
        use axum::{extract::Query, routing::get, Json, Router};
        use serde_json::json;
        use std::collections::HashMap;

        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/", listener.local_addr()?).parse()?;
        let app = Router::new().route(
            "/v1/files/read",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let saved = q.get("snapshot_id").map(String::as_str) == Some("v2")
                    && q["path"] == "work/光 %20.csv";
                if saved && q.get("offset").map(String::as_str) == Some("2") {
                    return Json(json!({"path": q["path"], "data":"光".as_bytes(),
                        "offset":2, "next_offset":5, "total_bytes":5, "truncated":false}));
                }
                Json(json!({
                    "path": q["path"], "data": if saved { b"old" } else { b"new" },
                    "offset": 0, "next_offset": 3, "total_bytes": 3, "truncated": false,
                }))
            }),
        );
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let files = SessionFiles::new(
            api,
            &json!({"session_directory": "Sessions/S"}),
            FileRoot::Session,
        )?;
        let record = json!({"ordinal": 2, "outputs": {"files": [
            {"mode": "current", "path": "Sessions/S/current.csv"},
            {"mode": "snapshot", "path": "Sessions/S/current.csv",
             "snapshot_id": "v2", "snapshot_path": "work/光 %20.csv"}
        ]}});
        let Some(View::Outputs {
            step: Some(2),
            file: Some(index),
            current: false,
            offset: 0,
        }) = View::parse("/outputs 2 2")?
        else {
            panic!("Expected a preview");
        };
        assert_eq!(
            files.preview_output(&record, index, false, 0)?,
            "Step 2 · snapshot · work/光 %20.csv\nold\nCurrent file: /outputs 2 2 current"
        );
        assert_eq!(
            files.preview_output(&record, index, true, 0)?,
            "Step 2 · current · Sessions/S/current.csv\nnew\nStep snapshot: /outputs 2 2"
        );
        let unlinked = json!({"ordinal": 2, "outputs": {"files": [
            {"mode": "snapshot", "path": "Knowledge/outside.csv",
             "snapshot_id": "v2", "snapshot_path": "work/光 %20.csv"}
        ]}});
        let first = NonZeroUsize::MIN;
        assert!(!files
            .preview_output(&unlinked, first, false, 0)?
            .contains("Current file:"));
        assert!(files.preview_output(&unlinked, first, true, 0).is_err());
        assert!(step_files(&json!({"ordinal": 3}), true)?.contains("/results   Results folder"));
        assert!(files
            .preview_output(&record, NonZeroUsize::MIN, false, 0)?
            .ends_with("\nnew"));
        assert!(files
            .preview_output(&record, NonZeroUsize::new(3).unwrap(), false, 0)
            .is_err());
        assert_eq!(
            files.preview_output(&record, index, false, 2)?,
            "Step 2 · snapshot · work/光 %20.csv\n光\nCurrent file: /outputs 2 2 current"
        );
        assert!(files.preview_output(&record, index, false, 3).is_err());
        assert!(files.preview_output(&record, first, false, 2).is_err());
        Ok(())
    }

    #[test]
    fn text_preview_only_drops_an_incomplete_last_character() {
        let mut chunk = FileChunk {
            path: "data/光.csv".into(),
            data: "12光".as_bytes()[..4].to_vec(),
            offset: 0,
            next_offset: 4,
            total_bytes: 5,
            truncated: true,
        };
        assert_eq!(chunk_text(&chunk), Some("12"));
        let second = NonZeroUsize::new(2).unwrap();
        for (mode, live) in [("", false), (" current", true)] {
            let preview = format_preview_body(&chunk, 5, second, mode).unwrap();
            let (_, command) = preview.split_once("Continue  ").unwrap();
            assert!(matches!(View::parse(command).unwrap(),
                Some(View::Outputs { step: Some(5), file: Some(n), current, offset: 2 })
                if n == second && current == live));
        }
        chunk.truncated = false;
        assert!(chunk_text(&chunk).is_none());
        chunk.data = vec![65, 0, 66];
        assert!(chunk_text(&chunk).is_none());
    }

    #[test]
    fn windows_session_roots_keep_current_publication_inside_the_session() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let session = serde_json::json!({
            "id": "S101",
            "session_directory": r"Sessions\S101",
            "working_directory": r"Sessions\S101\workspace"
        });
        let files = SessionFiles::new(api, &session, FileRoot::Session).unwrap();
        assert_eq!(
            files.service_path("trace/Step_1/Turn_1.md"),
            r"Sessions\S101\trace\Step_1\Turn_1.md"
        );
        let record = serde_json::json!({"outputs": {"files": [{
            "mode": "snapshot", "snapshot_id": "v1", "snapshot_path": "report.csv",
            "path": r"Sessions\S101\workspace\report.csv"
        }]}});
        let file = display::file_references(&record).next().unwrap();
        assert_eq!(
            files.current_path(&file).unwrap(),
            r"Sessions\S101\workspace\report.csv"
        );
        let results = SessionFiles::new(files.api.clone(), &session, FileRoot::Results).unwrap();
        assert!(results.standard_results);
        assert_eq!(
            results.service_path("report.csv"),
            r"Sessions\S101\deliverables\report.csv"
        );
        let mut api = files.api.clone();
        api.shared = Some(SharedProjectRoute {
            owner: "alice".into(),
            project: "spectra".into(),
            session: None,
            area: None,
        });
        assert!(
            !SessionFiles::new(api.clone(), &session, FileRoot::Results)
                .unwrap()
                .standard_results
        );
        let shared = SessionFiles::new(api, &session, FileRoot::Session).unwrap();
        let request_path = |path: &str, current| {
            let mut record = record.clone();
            record["outputs"]["files"][0]["path"] = path.into();
            let file = display::file_references(&record).next().unwrap();
            let (_, request) = shared.publication_request(&file, current).ok()?;
            let request = request.build().unwrap();
            let mut query = request.url().query_pairs();
            query
                .find(|(key, _)| key == "path")
                .map(|(_, value)| value.into_owned())
        };
        let mixed = "Sessions/S101/workspace/光 %20.csv";
        assert_eq!(request_path(mixed, true).unwrap(), "workspace/光 %20.csv");
        assert_eq!(request_path(mixed, false).unwrap(), "report.csv");
        assert_eq!(
            request_path(file.current_path, true).unwrap(),
            r"workspace\report.csv"
        );
        assert_eq!(
            files.normalized_session_relative(file.current_path).as_deref(),
            Some("workspace/report.csv")
        );
        for invalid in [
            "Sessions/S1010/x",
            r"Sessions\S101\..\x",
            "Sessions/S101//x",
            "Sessions/S101/",
            "资料",
        ] {
            assert!(request_path(invalid, true).is_none());
        }
    }

    #[test]
    fn listing_paths_start_at_the_root_selected_by_the_service() {
        let mut api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut session = serde_json::json!({
            "id":"S101", "session_directory":"Studies/a", "working_directory":"Studies/a/inputs"
        });
        let open = |api: &ResearchApi, session: &Value, command| {
            let Some(View::Files { root, path }) = View::parse(command).unwrap() else {
                panic!("expected a file view");
            };
            (SessionFiles::new(api.clone(), session, root).unwrap(), path)
        };
        let (files, path) = open(&api, &session, "/files");
        assert_eq!(files.service_path(&path), "Studies/a");
        let personal = SessionFiles::new(api.clone(), &session, FileRoot::Personal).unwrap();
        assert_eq!(personal.service_path(""), ".");
        assert_eq!(personal.service_path("Knowledge/item"), "Knowledge/item");
        assert!(files.empty_folder("deliverables").contains("/history"));
        assert_eq!(files.empty_folder("workspace/deliverables"), "Empty folder");
        let (files, path) = open(&api, &session, "/files raw data");
        assert_eq!(files.service_path(&path), "Studies/a/inputs/raw data");
        let (personal, _) = open(&api, &session, "/results");
        assert!(!personal.standard_results);
        assert_eq!(
            personal.service_path("Run A"),
            "Studies/a/deliverables/Run A"
        );

        api.shared = Some(SharedProjectRoute {
            owner: "alice".into(),
            project: "spectra".into(),
            session: None,
            area: None,
        });
        assert!(SessionFiles::new(api.clone(), &session, FileRoot::Personal).is_err());
        let (root, path) = open(&api, &session, "/files");
        assert_eq!(root.service_path(&path), ".");
        let route = root.api.shared.unwrap();
        assert_eq!(route.session.as_deref(), Some("S101"));
        assert!(route.area.is_none());
        let (shared, _) = open(&api, &session, "/results");
        assert_eq!(shared.service_path(""), ".");
        assert!(shared.empty_folder("").contains("/history"));
        assert_eq!(shared.service_path("Run A"), "Run A");
        assert!(shared
            .api
            .command_prefix()
            .contains("--shared-session=S101 --shared-area=deliverables"));
        api.shared = None;
        session["session_directory"] = Value::Null;
        let (files, path) = open(&api, &session, "/files");
        assert_eq!(files.service_path(&path), "Studies/a/inputs");
    }
}
