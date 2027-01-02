use super::{
    display, field, json, number, print, reply, Cursor, Duration, Output, ResearchApi, Result,
    Value,
};
use std::io::{self, IsTerminal, Write};

pub(super) fn unresolved_tool(session: &Value) -> Option<&Value> {
    let main = &session["main_run"];
    let pending =
        |run: &Value| run["status"] == "waiting" && run["waiting_reason"] == "uncertain_tool";
    if !main.is_null() {
        return pending(main).then_some(main);
    }
    session["pending_work"]["runs"]
        .as_array()?
        .iter()
        .find(|run| pending(run))
}

// A session outlives its work. A completed research loop can still have a
// scheduled handoff to another loop, including writing the final report.
pub(super) fn outcome(session: &Value) -> Option<&'static str> {
    let main = &session["main_run"];
    let execution = &session["execution_control"];
    if field(&session["control"], "status") == "pending" {
        return None;
    }
    match field(execution, "state") {
        "paused" => return Some("paused"),
        "cancelled" => return Some("cancelled"),
        _ => (),
    }
    if !execution["interruption"].is_null() {
        return Some("interrupted");
    }
    if !main["delivery_error"].is_null() {
        return Some("needs_attention");
    }
    match field(session, "status") {
        "cancelled" => Some("cancelled"),
        "paused" => Some("paused"),
        "budget_exhausted" => Some("budget_exhausted"),
        "waiting_for_human" | "waiting_human" | "awaiting_decision" => Some("needs_input"),
        "failed" => Some("failed"),
        "needs_attention" => Some("needs_attention"),
        "completed" | "idle" if session["handoff_status"] == "pending" => None,
        "completed" | "idle" if session["handoff_status"] == "budget_exhausted" => {
            Some("budget_exhausted")
        }
        "completed" | "idle" if session["stopped_by_message_id"].is_string() => Some("stopped"),
        "completed" => Some("completed"),
        "idle"
            if session["loop_status"] == "completed"
                && session["loop_goal_revision"].is_number()
                && session["loop_goal_revision"] == session["goal_revision"] =>
        {
            Some("completed")
        }
        "idle" => Some("idle"),
        _ if unresolved_tool(session).is_some() => Some("needs_attention"),
        _ => match field(main, "waiting_reason") {
            "human" => Some("needs_input"),
            "human_pause" => Some("paused"),
            "configuration"
            | "model_error"
            | "model_limit"
            | "output_limit"
            | "recovery_confirmation" => Some("needs_attention"),
            _ => None,
        },
    }
}

fn prose(message: &Value) -> Option<String> {
    let text = message["content"]
        .as_array()?
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then_some(text)
}

fn has_outputs(outputs: &Value) -> bool {
    ["artifacts", "files", "file_errors"].iter().any(|key| {
        outputs[*key]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    })
}

fn set_outputs(result: &mut Value, outputs: &Value) {
    if has_outputs(outputs) {
        result["outputs"] = outputs.clone();
    } else if let Some(fields) = result.as_object_mut() {
        fields.remove("outputs");
    }
}

fn attached_publication(message: &Value, step: &Value) -> bool {
    message["step_id"] == step["id"]
        && message["kind"] == "communication"
        && (message["actor"] == "SessionSpirit"
            || (message["actor"].is_string()
                && message["actor"] != "human"
                && message["actor"] == step["role"]))
        && has_outputs(&message["outputs"])
}

fn handoff_owner(step: &Value, owner: &str) -> bool {
    !owner.is_empty()
        && step["trace"]["runs"].as_array().is_some_and(|runs| {
            runs.iter()
                .any(|r| r["kind"] == "spirit" && r["step_id"] == step["id"] && r["id"] == owner)
        })
}

fn publication_page(api: &ResearchApi, sid: &str, run: &str, reference: &str) -> Result<Value> {
    api.messages(
        sid,
        vec![
            ("include_work", "false".into()),
            ("publication_run_id", run.into()),
            ("message_ids", reference.into()),
        ],
    )
}

fn select_message(result: &mut Value, id: &Value, text: Option<String>) {
    result["answer"] = json!(text);
    if id.is_string() {
        result["publication_message_id"] = id.clone();
    }
}

// A file-only handoff can follow a separate answer or update. Keep the
// selected publication intact and point to the actual earlier message.
fn earlier_step_message(items: &[Value], step: &Value, before: Option<u64>) -> Option<Value> {
    let role = step["role"].as_str()?;
    let item = items.iter().rev().find(|m| {
        m["step_id"] == step["id"]
            && m["session_id"] == step["session_id"]
            && m["actor"] == role
            && m["recipient"].is_null()
            && (m["kind"] == "communication" || (before.is_some() && m["kind"] == "response"))
            && m["seq"]
                .as_u64()
                .is_some_and(|n| n > 0 && before.is_none_or(|limit| n < limit))
            && core_source(m, step)
            && m["content"].as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b["type"] == "text" && !field(b, "text").trim().is_empty())
            })
    })?;
    Some(json!({"id": item["id"], "seq": item["seq"], "kind": item["kind"]}))
}

fn closing_message(messages: &Value, step: &Value, result: &mut Value) -> bool {
    let (Some(items), Some(id)) = (messages.as_array(), step["id"].as_str()) else {
        return false;
    };
    for message in items.iter().rev() {
        if attached_publication(message, step) {
            if message["actor"] != "SessionSpirit"
                && !message["source_run_id"].is_null()
                && !core_source(message, step)
            {
                continue;
            }
            // Only a recorded handoff can turn an earlier notification into a delivery.
            let Some(owner) = message["outputs"]["source_run_id"].as_str() else {
                continue;
            };
            if !handoff_owner(step, owner) {
                continue;
            }
        } else if message["kind"] != "response"
            || message["step_id"] != id
            || message["actor"] == "human"
            || (message["actor"] != "SessionSpirit"
                && ((!step["role"].is_null() && message["actor"] != step["role"])
                    || (!message["source_run_id"].is_null()
                        && message["source_run_id"] != step["run_id"])))
        {
            continue;
        }
        let text = prose(message);
        if text.is_none() && !has_outputs(&message["outputs"]) {
            continue;
        }
        if message.get("outputs").is_some() || message["source_run_id"] != step["run_id"] {
            set_outputs(result, &message["outputs"]);
        }
        if text.is_none() && result["outcome"] == "completed" {
            if let Some(earlier) = message["seq"]
                .as_u64()
                .and_then(|seq| earlier_step_message(items, step, Some(seq)))
            {
                result["earlier_step_message"] = earlier;
            }
        }
        select_message(result, &message["id"], text);
        return true;
    }
    false
}

fn is_publication(item: &Value, record: &Value, reference: &str) -> bool {
    item["session_id"] == record["session_id"]
        && item["step_id"] == record["id"]
        && item["kind"] == "communication"
        && item["actor"] == record["role"]
        && item["actor"].as_str().is_some_and(|actor| actor != "human")
        && (item["id"] == reference
            || item["active_number"]
                .as_u64()
                .is_some_and(|n| n.to_string() == reference))
}

// Corrections can cite a Core ancestor. Parallel discussions can share its Step and actor.
fn core_source(item: &Value, record: &Value) -> bool {
    let (Some(source), Some(mut id)) = (item["source_run_id"].as_str(), record["run_id"].as_str())
    else {
        return false;
    };
    if id == source {
        return true;
    }
    let Some(runs) = record["trace"]["runs"].as_array() else {
        return false;
    };
    for _ in 0..runs.len() {
        let Some(run) = runs.iter().find(|r| r["id"] == id) else {
            break;
        };
        if run["kind"] != "core" || run["actor"] != record["role"] || run["step_id"] != record["id"]
        {
            break;
        }
        if id == source {
            return true;
        }
        let Some(parent) = run["parent_run_id"].as_str() else {
            break;
        };
        id = parent;
    }
    false
}

fn legacy_publication(
    messages: &Value,
    record: &Value,
    reference: &str,
) -> Option<(Value, String)> {
    let item = messages
        .as_array()?
        .iter()
        .find(|item| is_publication(item, record, reference) && core_source(item, record))?;
    Some((item["id"].clone(), prose(item)?))
}

fn read_result(api: &ResearchApi, session: &Value, step: &Value, result: &mut Value) -> Result<()> {
    let Some(id) = step["id"].as_str() else {
        return Ok(());
    };
    let sid = field(session, "id");
    let recent = &session["conversation"];
    // A handoff can select a public update even when Core wrote a later response.
    let needs_owner = session["conversation_has_more"] == true
        || recent.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|m| m["step_id"] == id && m["kind"] == "communication")
        });
    if !needs_owner && closing_message(recent, step, result) {
        return Ok(());
    }
    let run = step["run_id"].as_str();
    let record = if let Some(run) = run {
        let record = api.step_record(sid, id, run)?;
        set_outputs(result, &record["outputs"]);
        Some(record)
    } else {
        None
    };
    let record = record.as_ref().unwrap_or(step);
    let reuse = &record["trace"]["reused_publication"];
    if !reuse.is_null() {
        let owner = field(reuse, "run_id");
        let message = field(reuse, "published_message_id");
        if message.is_empty() || !handoff_owner(record, owner) {
            return Err(
                "The closing publication does not identify a handoff for this step.".into(),
            );
        }
        let page = publication_page(api, sid, owner, message)?;
        let item = &page["items"][0];
        if page["publication_run_id"] != owner
            || item["id"] != message
            || item["session_id"] != sid
            || item["step_id"] != id
            || item["kind"] != "communication"
            || !item["recipient"].is_null()
            || (item["actor"] != "SessionSpirit" && item["actor"] != record["role"])
        {
            result["unresolved_publication"] = json!(message);
            return Ok(());
        }
        // The handoff selected this message. Its attachments can differ from the step's.
        select_message(result, &item["id"], prose(item));
        set_outputs(result, &item["outputs"]);
        return Ok(());
    }
    if needs_owner && closing_message(recent, record, result) {
        return Ok(());
    }
    let reference = match &record["meta_trace"]["published_message_id"] {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) if n.is_u64() => Some(n.to_string()),
        _ => None,
    };
    let from_legacy_page = |items: &Value| legacy_publication(items, record, reference.as_deref()?);
    let mut legacy = from_legacy_page(recent);
    let mut before = session["conversation_before"].as_u64();
    let mut more = session["conversation_has_more"] != false;
    while more && legacy.is_none() {
        let Some(seq) = before else { break };
        let page = api.messages(
            sid,
            vec![
                ("response_step_id", id.into()),
                ("include_work", "false".into()),
                ("before", seq.to_string()),
                ("limit", "80".into()),
            ],
        )?;
        if closing_message(&page["items"], record, result) {
            return Ok(());
        }
        legacy = from_legacy_page(&page["items"]);
        more = page["has_more"] != false;
        before = page["next_before"].as_u64().filter(|n| *n < seq);
    }
    if let (Some(reference), Some(run)) = (reference.as_deref(), run) {
        let page = publication_page(api, sid, run, reference)?;
        let item = &page["items"][0];
        if let Some(applied) = page.get("publication_run_id") {
            if applied != run {
                return Err("The publication lookup returned a different Run.".into());
            }
            if !is_publication(item, record, reference) {
                result["unresolved_publication"] = json!(reference);
                return Ok(());
            }
            select_message(result, &item["id"], prose(item));
        } else if let Some((id, text)) = from_legacy_page(&page["items"]).or(legacy) {
            select_message(result, &id, Some(text));
        } else {
            result["unresolved_publication"] = json!(reference);
        }
    } else if let Some(note) = record["trace"].get("last_communication") {
        result["last_communication"] = note.clone();
    } else if result["outcome"] == "completed" && has_files(result) {
        if let Some(earlier) = recent
            .as_array()
            .and_then(|items| earlier_step_message(items, record, None))
        {
            result["earlier_step_message"] = earlier;
        }
    }
    if result["answer"].is_null() && !has_files(result) {
        if let Some(previous) = display::previous_files_step(record) {
            result["previous_files_step"] = json!(previous);
        }
    }
    Ok(())
}

pub(super) fn adjustment_error(session: &Value) -> Option<&Value> {
    let run = &session["main_run"];
    if run["status"] != "waiting" || !run["delivery_error"].is_null() {
        return None;
    }
    let error = &run["error"];
    match (
        field(session, "status"),
        field(run, "waiting_reason"),
        field(error, "code"),
    ) {
        ("needs_attention", "external_tools", "budget_closing_conflict")
            if !error["details"]["closing_reservation_run_id"].is_null() =>
        {
            closing_conflict(session)
        }
        ("budget_exhausted", "external_tools", "budget_input_too_large")
            if error["details"]["run_id"] == run["id"] =>
        {
            None
        }
        ("needs_attention", "context_limit" | "context_refresh", "needs_capacity")
        | ("needs_attention", "external_tools", "budget_closing_conflict")
        | (
            "budget_exhausted",
            "budget" | "budget_group" | "external_tools" | "context_limit" | "context_refresh",
            "budget_input_too_large",
        ) => Some(error),
        _ => None,
    }
}

fn run_shortfall(main: &Value, details: &Value) -> bool {
    main["waiting_reason"] == "budget" || details["budget_scope"] == "run"
}

pub(super) fn closing_conflict(session: &Value) -> Option<&Value> {
    let run = &session["main_run"];
    let error = &run["error"];
    let parent = field(run, "id");
    let child = field(&error["details"], "run_id");
    (error["code"] == "budget_closing_conflict"
        && outcome(session) == Some("needs_attention")
        && run["status"] == "waiting"
        && run["waiting_reason"] == "external_tools"
        && run["delivery_error"].is_null()
        && !parent.is_empty()
        && !child.is_empty()
        && child != parent
        && error["details"]["closing_reservation_run_id"] == parent)
        .then_some(error)
}

fn configuration_wait(session: &Value) -> bool {
    let run = &session["main_run"];
    session["status"] == "needs_attention"
        && run["status"] == "waiting"
        && run["waiting_reason"] == "configuration"
        && run["delivery_error"].is_null()
        && run["error"]["code"] == "configuration_incomplete"
        && !field(run, "id").is_empty()
}

pub(super) fn handoff_error(session: &Value) -> Option<&Value> {
    let error = &session["handoff_error"];
    (session["status"] == "needs_attention"
        && outcome(session) == Some("needs_attention")
        && !field(error, "message").is_empty())
    .then_some(error)
}

fn retry_chat(api: &ResearchApi, session: &Value) -> Option<String> {
    let id = field(session, "id");
    if id.is_empty()
        || !session["deleted_at"].is_null()
        || super::reply::current(session)?["id"] != session["main_run"]["id"]
    {
        return None;
    }
    Some(format!(
        "{} chat --session {}",
        api.command_prefix(),
        super::routing::shell_arg(id)
    ))
}

fn summary(api: &ResearchApi, session: &Value) -> Result<Value> {
    let decisions = session["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["status"] == "pending")
        .collect::<Vec<_>>();
    let inquiries = session["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["status"] == "open")
        .collect::<Vec<_>>();
    let main = &session["main_run"];
    let result = outcome(session).unwrap_or("in_progress");
    let step = session["steps"]
        .as_array()
        .and_then(|steps| {
            steps
                .iter()
                .rev()
                .find(|s| s["loop_id"] == session["current_loop"] && s["status"] == "committed")
        })
        .unwrap_or(&Value::Null);
    let active = !main["step_number"].is_null();
    let mut data = json!({
        "id": session["id"], "outcome": result,
        "session_status": session["status"], "loop_status": session["loop_status"],
        "loop_id": session["current_loop"], "budget": session["budget"],
        "stage": session["loop_stage"], "handoff_status": session["handoff_status"],
        "step": if active { &main["step_number"] } else { &step["ordinal"] },
        "phase": if active { &main["phase"] } else { &step["phase"] },
        "actor": main["actor"], "waiting_reason": main["waiting_reason"],
        "last_event_seq": session["last_event_seq"], "last_message_seq": super::last_message_seq(session),
        "working_directory": session["working_directory"],
        "results_directory": display::results_directory(session),
        "pending_decisions": decisions, "open_inquiries": inquiries, "answer": null
    });
    if let Some(message) = session["stopped_by_message_id"].as_str() {
        data["stopped_by_message_id"] = json!(message);
    }
    if main["model_queue"].is_object() {
        data["model_queue"] = main["model_queue"].clone();
        data["run_id"] = main["id"].clone();
    }
    if !active && step["model_queue_ms"].is_u64() {
        data["step_model_queue_ms"] = step["model_queue_ms"].clone();
    }
    if matches!(result, "completed" | "stopped") {
        read_result(api, session, step, &mut data)?;
        if result == "stopped" {
            data["answer"] = Value::Null;
        }
    } else if let Some(error) = closing_conflict(session) {
        data["run_id"] = main["id"].clone();
        data["error"] = json!({
            "code": error["code"], "message": error["message"],
            "details": {
                "run_id": error["details"]["run_id"],
                "closing_reservation_run_id": main["id"]
            }
        });
        if let Some(retryable) = error["retryable"].as_bool() {
            data["error"]["retryable"] = json!(retryable);
        }
    } else if let ("needs_attention" | "budget_exhausted", Some(error)) =
        (result, adjustment_error(session))
    {
        data["run_id"] = main["id"].clone();
        data["error"] = json!({"code":error["code"], "message":error["message"]});
        let details = &error["details"];
        if error["code"] == "needs_capacity" {
            data["error"]["job_id"] = details["job_id"].clone();
        } else {
            if matches!(
                field(main, "waiting_reason"),
                "external_tools" | "context_limit" | "context_refresh"
            ) && details["run_id"].is_string()
            {
                data["error"]["waiting_on_run_id"] = details["run_id"].clone();
            }
            let scope = if run_shortfall(main, details) {
                data["error"]["budget_scope"] = json!("run");
                "run"
            } else {
                "budget_group"
            };
            if let Some(budget) = details["token_budgets"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["scope"] == scope))
            {
                for key in [
                    "requested_tokens",
                    "remaining_tokens_upper_bound",
                    "remaining_before_reservations",
                ] {
                    if let Some(count) = budget[key].as_u64() {
                        data["error"][key] = json!(count);
                    }
                }
            }
        }
    } else if let ("needs_attention", Some(run)) = (result, unresolved_tool(session)) {
        data["run_id"] = run["id"].clone();
        data["actor"] = run["actor"].clone();
        data["waiting_reason"] = run["waiting_reason"].clone();
    } else if let Some(error) = handoff_error(session) {
        data["run_id"] = error["run_id"].clone();
        data["error"] = json!({
            "code": "handoff_error", "message": error["message"],
            "details": {"step_id": error["step_id"]}
        });
        if session["deleted_at"].is_null() {
            let id = super::routing::shell_arg(field(session, "id"));
            data["chat_command"] = json!(format!("{} chat --session {id}", api.command_prefix()));
            data["retry_command"] = json!("/retry-step");
        }
    } else if result == "needs_attention" && configuration_wait(session) {
        let error = &main["error"];
        data["run_id"] = main["id"].clone();
        data["error"] = json!({"code":error["code"], "message":error["message"]});
        for key in ["missing_connection_id", "source_missing_connection_id"] {
            if let Some(id) = error["details"][key].as_str() {
                data["error"]["details"][key] = json!(id);
            }
        }
        if let Some(chat) = retry_chat(api, session) {
            data["chat_command"] = json!(chat);
            data["retry_command"] = json!("/retry");
        }
    }
    // A discussion can publish new files after a Loop closes or before the first Step.
    if let Some(message) = session["conversation"]
        .as_array()
        .and_then(|items| items.last())
    {
        let files = &message["outputs"];
        if message["id"].is_string()
            && message["actor"] != "human"
            && message["recipient"].is_null()
            && message["step_id"].is_null()
            && matches!(field(message, "kind"), "communication" | "response")
            && files["source_run_id"].is_string()
            && has_outputs(files)
            && files != &data["outputs"]
        {
            data["latest_publication"] = json!({
                "message_id": message["id"], "seq": message["seq"], "actor": message["actor"],
                "text": prose(message), "outputs": files
            });
        }
    }
    Ok(data)
}

fn line(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

fn session_line(id: &str, after: u64) -> Result<()> {
    line(&json!({"type":"session","id":id,"after":after}))
}

fn start_recovery(
    api: &ResearchApi,
    id: &str,
    command_id: &str,
    start_id: &str,
    jsonl: bool,
) -> String {
    use super::routing::shell_arg;
    let command = api.command_prefix();
    let session = shell_arg(id);
    let option = |value: &str| {
        let separator = if value.starts_with('-') { "=" } else { " " };
        format!("--command-id{separator}{}", shell_arg(value))
    };
    let follow = if jsonl {
        format!("\nThen follow with {command} session wait {session} --jsonl --after 0")
    } else {
        String::new()
    };
    format!(
        "Retry with {command} session start {session} {}{follow}\n\
         Or repeat session create --start with {} and the original input.",
        option(start_id),
        option(command_id)
    )
}

pub(super) enum StartConflict {
    Superseded,
    ControlChanged,
}

pub(super) fn start_conflict(error: &(dyn std::error::Error + 'static)) -> Option<StartConflict> {
    let failure = error.downcast_ref::<crate::ApiFailure>()?;
    if failure.status != reqwest::StatusCode::CONFLICT {
        return None;
    }
    match failure.code.as_deref()? {
        "loop_superseded" => Some(StartConflict::Superseded),
        "execution_control_conflict" => Some(StartConflict::ControlChanged),
        _ => None,
    }
}

// Continue only when Research is still processing this exact operation.
// Never repeat a Loop start or treat an unrelated 503 as a pending receipt.
pub(super) fn await_receipt(request: impl Fn() -> Result<Value>) -> Result<Value> {
    loop {
        let result = request();
        let pending = result.as_ref().is_err_and(|error| {
            error.downcast_ref::<crate::ApiFailure>().is_some_and(|e| {
                e.status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    && e.code.as_deref() == Some("launch_pending")
            })
        });
        if !pending {
            return result;
        }
    }
}

fn confirmed_launch(api: &ResearchApi, id: &str, start_id: &str, receipt: bool) -> Option<Value> {
    let saved = await_receipt(|| {
        api.request(
            &["sessions", id],
            &[
                ("view", "loop_receipt".into()),
                ("command_id", start_id.into()),
            ],
            None,
        )
    })
    .ok()?;
    // A session view from an older service cannot identify the accepted command.
    if saved["id"] != id
        || saved["command_id"] != start_id
        || !saved["current_loop"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    if receipt {
        return Some(saved);
    }
    // A one-shot launch must still print a complete Session. A later Loop
    // may have replaced the confirmed one between the two reads.
    let session = api.session(id).ok()?;
    (session["id"] == id && session["current_loop"] == saved["current_loop"]).then_some(session)
}

pub(super) fn start(
    api: &ResearchApi,
    id: &str,
    command_id: &str,
    jsonl: bool,
    receipt: bool,
) -> Result<Value> {
    // A closed output pipe must not prevent the accepted study from starting.
    let announced = if jsonl { session_line(id, 0) } else { Ok(()) };
    let start_id = format!("{command_id}:start");
    let compact = receipt && api.shared.is_none();
    let query = [("view", "receipt".into())];
    let session = api
        .request(
            &["sessions", id, "loops"],
            if compact { &query } else { &[] },
            Some(&json!({"command_id": start_id})),
        )
        .or_else(|error| {
            let uncertain = error.is::<reqwest::Error>()
                || error
                    .downcast_ref::<crate::ApiFailure>()
                    .is_some_and(|failure| failure.status.is_server_error());
            if uncertain {
                if let Some(saved) = confirmed_launch(api, id, &start_id, receipt) {
                    return Ok(saved);
                }
            }
            if let Some(conflict) = start_conflict(error.as_ref()) {
                let prefix = api.command_prefix();
                let session = super::routing::shell_arg(id);
                return Err(match conflict {
                    StartConflict::Superseded => format!(
                        "Session {id} has moved on since this command started research. See {prefix} session history {session}."
                    ),
                    StartConflict::ControlChanged => format!(
                        "Session {id} was created. Start rejected because session control changed. Check {prefix} status {session}."
                    ),
                });
            }
            let recovery = start_recovery(api, id, command_id, &start_id, jsonl);
            let (_, error) = reply::request_failure(error.as_ref());
            Err(format!(
                "Session {id} was created. Could not confirm research start. {error}\n{recovery}"
            ))
        })?;
    announced?;
    Ok(session)
}

fn has_files(data: &Value) -> bool {
    data["outputs"]["files"]
        .as_array()
        .is_some_and(|files| !files.is_empty())
}

fn earlier_message_hint(data: &Value, command: &str, id: &str) -> Option<String> {
    let item = &data["earlier_step_message"];
    let after = item["seq"].as_u64()?.checked_sub(1)?;
    let kind = if item["kind"] == "response" {
        "answer"
    } else {
        "update"
    };
    Some(format!(
        "\nRead the earlier step {kind} with {command} session history {id} --after {after} --limit 1"
    ))
}

fn missing_answer(data: &Value, command: &str, id: &str) -> String {
    if data["unresolved_publication"].is_string() {
        return format!(
            "The closing message could not be resolved. Inspect {command} session history {id}."
        );
    }
    let mut hint = String::from("No closing text was recorded.");
    if let Some(earlier) = earlier_message_hint(data, command, id) {
        hint.push_str(&earlier);
    } else if let Some(seq) = data["last_communication"]["seq"]
        .as_u64()
        .filter(|n| *n > 0)
    {
        hint.push_str(&format!(
            "\nRead the last step update with {command} session history {id} --after {} --limit 1",
            seq - 1
        ));
    } else {
        hint.push_str(&format!(" Inspect {command} session history {id}."));
    }
    if has_outputs(&data["outputs"]) {
        hint.push_str(&format!(
            "\nInspect output details with {command} session wait {id} --json"
        ));
    }
    if !has_files(data) {
        append_previous_files(&mut hint, data, command, id);
        if let Some(path) = data["working_directory"].as_str() {
            hint.push_str(&format!("\nWorking files: {}", display::plain(path)));
        }
    }
    hint
}

fn append_previous_files(text: &mut String, data: &Value, command: &str, id: &str) {
    if let Some(step) = data["previous_files_step"].as_u64() {
        text.push_str(&format!(
            "\nFor files from Step {step}, open {command} chat --session {id} and enter /outputs {step}."
        ));
    }
}

pub(super) fn finish(
    api: &ResearchApi,
    id: &str,
    json: bool,
    output: Output,
    after: u64,
    initial: Option<&Value>,
) -> Result<()> {
    let mut cursor = Cursor {
        events: after,
        ..Default::default()
    };
    if output.jsonl && initial.is_none() {
        session_line(id, after)?;
    }
    let followed = follow(api, id, json, &output, &mut cursor, initial);
    let command = api.command_prefix();
    let session_id = id;
    let id = super::routing::shell_arg(id);
    // Reading an older page for the closing answer can fail after the last event.
    let resume = |error: Box<dyn std::error::Error>| {
        if error.is::<io::Error>() {
            return error;
        }
        let mode = if output.jsonl {
            format!(" --jsonl --after {}", cursor.events)
        } else if output.print {
            " --print".into()
        } else if json {
            " --json".into()
        } else {
            String::new()
        };
        let resume = format!("{command} session wait {id}{mode}");
        let (code, message) = reply::request_failure(error.as_ref());
        if output.jsonl || json {
            // Keep stdout limited to events and results. Only run has a launch receipt.
            let status = error
                .downcast_ref::<crate::ApiFailure>()
                .map(|e| e.status.as_u16());
            let detail = json!({
                "type": "read_error", "id": session_id, "code": code, "message": message,
                "http_status": status, "start_accepted": initial.map(|_| true),
                "after": output.jsonl.then_some(cursor.events), "resume": resume,
            });
            return detail.to_string().into();
        }
        let accepted = if initial.is_some() {
            "Research start accepted. "
        } else {
            ""
        };
        format!("{accepted}Could not read session {id}. {message}\nResume with {resume}").into()
    };
    let (session, result) = followed.map_err(resume)?;
    if output.jsonl {
        let mut data = summary(api, &session).map_err(resume)?;
        data["type"] = json!("result");
        line(&data)?;
    } else if output.print {
        if result == "completed" {
            let data = summary(api, &session).map_err(resume)?;
            let text = data["answer"]
                .as_str()
                .ok_or_else(|| missing_answer(&data, &command, &id))?;
            writeln!(io::stdout().lock(), "{}", display::plain(text))?;
        }
    } else {
        report(api, &session, json, true).map_err(resume)?;
    }
    if result != "completed" {
        let action = match (result, adjustment_error(&session)) {
            ("budget_exhausted", Some(error))
                if run_shortfall(&session["main_run"], &error["details"]) =>
            {
                let main = &session["main_run"];
                let run = error["details"]["run_id"].as_str().unwrap_or_else(|| field(main, "id"));
                format!("Run {}: {}", display::plain(run), display::plain(field(error, "message")))
            }
            ("budget_exhausted", Some(error)) | ("needs_attention", Some(error))
                if error["code"] != "needs_capacity" =>
            {
                let reason = display::plain(field(error, "message"));
                format!("{reason}\nView limits with {command} session budget {id}")
            }
            ("budget_exhausted", _) => match display::step_limit(&session) {
                Some((_, options)) => format!("To raise the step limits, set new totals with {command} session budget {id} {options}"),
                None => format!("View limits with {command} session budget {id}"),
            },
            ("paused", _) => format!("Resume with {command} session control {id} resume"),
            ("needs_input", _) => format!("Answer in {command} chat --session {id}"),
            ("needs_attention", Some(error)) => {
                let reason = display::plain(field(error, "message"));
                format!("{reason}\nInspect with {command} session show {id}\nCheck the affected role and its model with {command} session models {id}")
            }
            ("needs_attention", _) if handoff_error(&session).is_some() && session["deleted_at"].is_null() => {
                format!("To retry the handoff, use {command} session control {id} retry")
            }
            ("needs_attention", _) if configuration_wait(&session) => {
                let run = &session["main_run"];
                let reason = display::plain(field(&run["error"], "message"));
                let run_id = display::plain(field(run, "id"));
                if let Some(chat) = retry_chat(api, &session) {
                    format!("Run {run_id}: {reason}\nAfter correcting the model connection, use /retry in {chat}")
                } else {
                    format!("Run {run_id}: {reason}\nInspect with {command} session show {id}")
                }
            }
            _ => match unresolved_tool(&session).and_then(|run| run["id"].as_str()) {
                Some(run) if result == "needs_attention" => format!(
                    "Inspect the original call with {command} tools reconciliations {}",
                    super::routing::shell_arg(run)
                ),
                _ => format!("Inspect with {command} session show {id}"),
            },
        };
        let prefix = if json || output.jsonl || output.print {
            format!("{}\n", display::status(&session))
        } else {
            String::new()
        };
        return Err(format!("{prefix}{action}").into());
    }
    Ok(())
}

fn follow(
    api: &ResearchApi,
    id: &str,
    json: bool,
    output: &Output,
    cursor: &mut Cursor,
    initial: Option<&Value>,
) -> Result<(Value, &'static str)> {
    let mut previous = String::new();
    let mut compact = initial.is_some_and(|s| {
        s.get("handoff_status").is_some()
            || (s.get("current_loop").is_some() && s.get("status").is_none())
    });
    loop {
        let mut progress = if compact && output.jsonl {
            api.request(
                &["sessions", id],
                &[
                    ("view", "progress".into()),
                    ("events_after", cursor.events.to_string()),
                ],
                None,
            )
        } else if compact {
            api.progress(id)
        } else {
            api.chat_workspace(id)
        }?;
        let mut events = progress.get_mut("event_page").map(Value::take);
        if compact && outcome(&progress).is_some() {
            progress = api.chat_workspace(id)?;
        }
        compact = progress.get("handoff_status").is_some();
        let stopped = outcome(&progress);
        if output.jsonl {
            let end = if stopped.is_some() {
                number(&progress, "last_event_seq")?
            } else {
                u64::MAX
            };
            // The closing workspace can include events committed after the
            // progress read. Drain through its own cursor, including when the
            // bundled page was empty or an older service omitted it.
            while cursor.events < end {
                let emit = |event: &Value| line(&json!({"type":"event","event":event}));
                if let Some(page) = events.take() {
                    if stopped.is_some() && page.as_array().is_some_and(Vec::is_empty) {
                        continue;
                    }
                    ResearchApi::emit_events(&page, cursor, end, emit)?;
                } else {
                    api.event_page(id, cursor, end, emit)?;
                }
                if !cursor.more_events || stopped.is_none() {
                    break;
                }
            }
        }
        if let Some(done) = stopped {
            return Ok((progress, done));
        }
        if cursor.more_events {
            continue;
        }
        if !json && !output.jsonl && io::stderr().is_terminal() {
            let status = display::status(&progress);
            if status != previous {
                eprintln!("{status}");
                previous = status;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub(super) fn report(
    api: &ResearchApi,
    session: &Value,
    json: bool,
    conversation: bool,
) -> Result<()> {
    if json {
        return print(&summary(api, session)?, true, |_| String::new());
    }
    let completed = conversation && outcome(session) == Some("completed");
    let result = completed.then(|| summary(api, session)).transpose()?;
    print(session, false, |s| {
        let status = api.conversation_status(s);
        if conversation {
            let command = api.command_prefix();
            let mut text = display::session_text(s, &status, false, &command, result.as_ref());
            if let Some(data) = result {
                let id = super::routing::shell_arg(field(s, "id"));
                if data["unresolved_publication"].is_string() {
                    text.push_str("\n\nThe closing message could not be resolved.");
                } else if data["answer"].is_null() {
                    text.push_str(if has_files(&data) {
                        "\n\nNo closing text."
                    } else if display::file_errors(&data).next().is_some() {
                        "\n\nNo closing answer. None of the declared files were available in the snapshot."
                    } else if has_outputs(&data["outputs"]) {
                        "\n\nNo closing text. No workspace files were attached."
                    } else {
                        "\n\nNo closing answer or outputs recorded for this step."
                    });
                    if let Some(earlier) = earlier_message_hint(&data, &command, &id) {
                        text.push_str(&earlier);
                    }
                }
                append_previous_files(&mut text, &data, &command, &id);
                if !has_files(&data) {
                    text.push_str("\nBrowse current files in chat with /files");
                    if display::results_directory(s).is_some() || api.shared.is_some() {
                        text.push_str(" or /results");
                    }
                    text.push('.');
                }
            }
            text
        } else {
            let results = display::results_directory(s)
                .map(|p| format!("Results folder: {}", display::plain(&p)))
                .unwrap_or_default();
            [
                status,
                display::subject(s),
                display::usage(s),
                results,
                display::decisions(s, &api.command_prefix()),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_launch_replies_never_resend_or_follow_another_command() -> Result<()> {
        use axum::{
            extract::Query,
            http::StatusCode,
            routing::{get, post},
            Json, Router,
        };
        use std::{
            collections::HashMap,
            sync::{Arc, Mutex},
        };

        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/", listener.local_addr()?).parse()?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let writes = seen.clone();
        let reads = seen.clone();
        let app = Router::new()
            .route(
                "/v1/research/sessions/S/loops",
                post(move |Json(body): Json<Value>| async move {
                    let id = field(&body, "command_id");
                    writes.lock().unwrap().push(format!("POST {id}"));
                    match id {
                        "ok:start" => (StatusCode::OK, Json(json!({"id":"S","current_loop":"A"}))),
                        "earlier:start" => (
                            StatusCode::CONFLICT,
                            Json(json!({"code":"loop_superseded","message":"An earlier Loop."})),
                        ),
                        "changed:start" => (
                            StatusCode::CONFLICT,
                            Json(json!({"code":"execution_control_conflict","message":"Control changed."})),
                        ),
                        "deny:start" => (StatusCode::CONFLICT, Json(json!({"message":"Rejected"}))),
                        _ => (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({"message":"Reply lost"})),
                        ),
                    }
                }),
            )
            .route(
                "/v1/research/sessions/S",
                get(move |Query(q): Query<HashMap<String, String>>| async move {
                    use axum::response::IntoResponse;
                    if q.is_empty() {
                        reads.lock().unwrap().push("GET session".into());
                        return Json(
                            json!({"id":"S","current_loop":"A","original_goal":"Measure"}),
                        )
                        .into_response();
                    }
                    assert_eq!(q["view"], "loop_receipt");
                    let id = &q["command_id"];
                    let mut seen = reads.lock().unwrap();
                    seen.push(format!("GET {id}"));
                    if id == "queued:start"
                        && seen.iter().filter(|it| *it == "GET queued:start").count() < 3
                    {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"code":"launch_pending"})),
                        )
                            .into_response();
                    }
                    if id == "busy:start" {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"code":"database_busy"})),
                        )
                            .into_response();
                    }
                    Json(match id.as_str() {
                        "moved:start" => {
                            json!({"id":"S","command_id":id,"current_loop":"previous"})
                        }
                        "wrong:start" => json!({"id":"another","command_id":id,"current_loop":"A"}),
                        "legacy:start" => json!({"id":"S","current_loop":"A"}),
                        "other:start" => {
                            json!({"id":"S","command_id":"different","current_loop":"A"})
                        }
                        _ => json!({"id":"S","command_id":id,"current_loop":"A"}),
                    })
                    .into_response()
                }),
            );
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        for key in ["ok", "lost #1", "queued"] {
            assert_eq!(start(&api, "S", key, false, true)?["current_loop"], "A");
        }
        assert_eq!(
            start(&api, "S", "one", false, false)?["original_goal"],
            "Measure"
        );
        assert!(start(&api, "S", "moved", false, false).is_err());
        let earlier = start(&api, "S", "earlier", false, true)
            .unwrap_err()
            .to_string();
        assert!(earlier.contains("session history S"));
        assert!(!earlier.contains("--command-id"));
        let direct = api
            .command(
                &["sessions", "S", "loops"],
                json!({}),
                Some("earlier:start".into()),
            )
            .unwrap_err();
        assert!(matches!(
            start_conflict(direct.as_ref()),
            Some(StartConflict::Superseded)
        ));
        assert!(!direct.to_string().contains("retrying"));
        let changed = start(&api, "S", "changed", false, true)
            .unwrap_err()
            .to_string();
        assert!(changed.contains("status S"));
        assert!(!changed.contains("--command-id") && !changed.contains("Retry"));
        let direct = api
            .command(
                &["sessions", "S", "loops"],
                json!({}),
                Some("changed:start".into()),
            )
            .unwrap_err();
        assert!(matches!(
            start_conflict(direct.as_ref()),
            Some(StartConflict::ControlChanged)
        ));
        assert!(!direct.to_string().contains("retrying"));
        for key in ["deny", "wrong", "legacy", "other", "busy"] {
            let error = start(&api, "S", key, false, true).unwrap_err().to_string();
            assert!(error.contains(if key == "deny" {
                "Rejected"
            } else {
                "Reply lost"
            }));
            assert!(error.contains(&format!("--command-id {key}:start")));
        }
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "POST ok:start",
                "POST lost #1:start",
                "GET lost #1:start",
                "POST queued:start",
                "GET queued:start",
                "GET queued:start",
                "GET queued:start",
                "POST one:start",
                "GET one:start",
                "GET session",
                "POST moved:start",
                "GET moved:start",
                "GET session",
                "POST earlier:start",
                "POST earlier:start",
                "POST changed:start",
                "POST changed:start",
                "POST deny:start",
                "POST wrong:start",
                "GET wrong:start",
                "POST legacy:start",
                "GET legacy:start",
                "POST other:start",
                "GET other:start",
                "POST busy:start",
                "GET busy:start",
            ]
        );
        Ok(())
    }

    #[test]
    fn read_errors_identify_the_session_without_claiming_a_new_start() -> Result<()> {
        use axum::{http::StatusCode, routing::get, Router};
        let server = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = server.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let base = format!("http://{}/?token=private-value", listener.local_addr()?).parse()?;
        let app = Router::new()
            .route(
                "/v1/research/sessions/S",
                get(|| async { (StatusCode::TOO_MANY_REQUESTS, "Read limit") }),
            )
            .route("/v1/research/sessions/T", get(|| async { "{broken" }));
        server.spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let receipt = json!({"id":"S","current_loop":"A"});
        let stream = Output {
            jsonl: true,
            print: false,
        };
        let error = finish(&api, "S", false, stream, 7, Some(&receipt))
            .unwrap_err()
            .to_string();
        assert!(!error.contains("private-value"));
        let detail: Value = serde_json::from_str(&error)?;
        assert_eq!(detail["type"], "read_error");
        assert_eq!(detail["id"], "S");
        assert_eq!(detail["http_status"], 429);
        assert_eq!(detail["start_accepted"], true);
        assert_eq!(detail["after"], 7);
        assert!(field(&detail, "resume").ends_with(" session wait S --jsonl --after 7"));

        let summary = Output {
            jsonl: false,
            print: false,
        };
        let error = finish(&api, "T", true, summary, 0, None)
            .unwrap_err()
            .to_string();
        let detail: Value = serde_json::from_str(&error)?;
        assert_eq!(detail["code"], "invalid_json");
        assert!(detail["start_accepted"].is_null() && detail["after"].is_null());
        assert!(field(&detail, "resume").ends_with(" session wait T --json"));
        Ok(())
    }

    #[test]
    fn completion_does_not_publish_a_file_mentioned_in_a_progress_message() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let session = json!({
            "id":"s", "status":"completed", "current_loop":"l",
            "working_directory":"Projects/Trial 50%", "session_directory":"Sessions/s",
            "steps":[{"id":"step","loop_id":"l","status":"committed","ordinal":1}],
            "conversation":[{"kind":"communication","step_id":"step","actor":"SessionSpirit",
                "content":[{"type":"text","text":"I wrote report.txt"}]}]
        });
        let data = summary(&api, &session).unwrap();
        assert_eq!(data["working_directory"], "Projects/Trial 50%");
        assert_eq!(data["results_directory"], "Sessions/s/deliverables");
        assert!(data["answer"].is_null());
        assert!(data["outputs"].is_null() && data["latest_publication"].is_null());
    }

    #[test]
    fn discussion_files_do_not_supersede_the_loop_or_imply_completion() {
        let base = "https://example.test/".parse().unwrap();
        let client = reqwest::blocking::Client::new();
        let api = ResearchApi::new(&client, &base);
        let mut study = json!({"id":"s", "status":"idle", "conversation":[
            {"kind":"communication","seq":3,"id":"extra","actor":"SessionSpirit",
             "content":[{"type":"text","text":"Additional data"}],
             "outputs":{"source_run_id":"discussion","files":[{"mode":"current","path":"data.csv"}]}}
        ]});
        let initial = summary(&api, &study).unwrap();
        assert_eq!(initial["outcome"], "idle");
        assert!(initial["answer"].is_null());
        assert_eq!(initial["latest_publication"]["message_id"], "extra");
        assert_eq!(
            initial["latest_publication"]["outputs"],
            study["conversation"][0]["outputs"]
        );
        study["status"] = json!("completed");
        study["current_loop"] = json!("a");
        study["steps"] = json!([{"loop_id":"a","id":"s1","status":"committed","run_id":"r"}]);
        study["conversation"].as_array_mut().unwrap().insert(
            0,
            json!({
                "step_id":"s1","source_run_id":"r","seq":1,"kind":"response","actor":"Agent2",
                "content":[{"type":"text","text":"Original result"}],
                "outputs":{"files":[{"mode":"snapshot","path":"paper.pdf"}]}
            }),
        );
        let complete = summary(&api, &study).unwrap();
        assert_eq!(complete["answer"], "Original result");
        assert_eq!(complete["outputs"]["files"][0]["path"], "paper.pdf");
        assert_eq!(complete["latest_publication"]["text"], "Additional data");
        study["conversation"][1]["recipient"] = json!("Agent1");
        assert!(summary(&api, &study)
            .unwrap()
            .get("latest_publication")
            .is_none());
        study["conversation"][1]["recipient"] = Value::Null;
        study["conversation"][1]["outputs"]["source_run_id"] = Value::Null;
        assert!(summary(&api, &study)
            .unwrap()
            .get("latest_publication")
            .is_none());
    }

    #[test]
    fn queue_times_remain_attached_to_their_run_or_reported_step() {
        let base = "https://example.test/".parse().unwrap();
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let mut session = json!({"status":"running","current_loop":"l","steps":[
            {"status":"committed","loop_id":"l","ordinal":1,"model_queue_ms":205}],
            "main_run":{"id":"current","status":"waiting","step_number":2,"waiting_reason":"model_queue",
                "model_queue":{"completed_ms":760,"since":"2026-12-24T18:10:00Z","source":"pool"}}});
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["run_id"], "current");
        assert_eq!(value["model_queue"], session["main_run"]["model_queue"]);
        assert!(value.get("step_model_queue_ms").is_none());
        session["main_run"] = Value::Null;
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["step"], 1);
        assert_eq!(value["step_model_queue_ms"], 205);
        assert!(value.get("model_queue").is_none());
    }

    #[test]
    fn a_requested_stop_keeps_files_without_promoting_the_last_estimate() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({
            "id":"study", "status":"completed", "current_loop":"last",
            "steps":[{"loop_id":"last","status":"committed","id":"s","role":"Agent1",
                      "run_id":"core","meta_trace":{}}],
            "conversation":[{"step_id":"s","kind":"response","actor":"Agent1",
                "source_run_id":"core","content":[{"type":"text","text":"Estimate"}],
                "outputs":{"files":[{"path":"fit.csv"}]}}],
            "stopped_by_message_id":"instruction"
        });
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["outcome"], "stopped");
        assert_eq!(value["stopped_by_message_id"], "instruction");
        assert!(value["answer"].is_null());
        assert_eq!(value["outputs"]["files"][0]["path"], "fit.csv");
        session["handoff_status"] = json!("pending");
        assert_eq!(outcome(&session), None);
        session["handoff_status"] = Value::Null;
        session["stopped_by_message_id"] = Value::Null;
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["outcome"], "completed");
        assert_eq!(value["answer"], "Estimate");
    }

    #[test]
    fn an_unknown_tool_outcome_needs_review_while_ordinary_waits_keep_following() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({"status":"waiting_for_condition","main_run":{
            "id":"current","status":"waiting","waiting_reason":"uncertain_tool"
        }});
        assert_eq!(outcome(&session), Some("needs_attention"));
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["run_id"], "current");
        assert_eq!(value["waiting_reason"], "uncertain_tool");
        assert!(display::status(&session).contains("Tool outcome unknown"));
        session["control"] = json!({"status":"pending"});
        assert_eq!(outcome(&session), None);
        session["control"] = Value::Null;
        session["main_run"]["status"] = json!("running");
        assert_eq!(outcome(&session), None);
        session["main_run"]["status"] = json!("waiting");
        session["main_run"]["waiting_reason"] = json!("external_tools");
        assert_eq!(outcome(&session), None);
    }

    #[test]
    fn follow_stops_for_an_unresolved_tool_at_the_loop_boundary() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({
            "status":"waiting_for_condition", "main_run":null,
            "pending_work":{"runs":[
                {"id":"other","status":"running"},
                {"id":"child","actor":"Verifier","status":"waiting","waiting_reason":"uncertain_tool"}
            ]}
        });
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["outcome"], "needs_attention");
        assert_eq!(value["actor"], "Verifier");
        assert_eq!(value["run_id"], "child");
        assert_eq!(value["waiting_reason"], "uncertain_tool");
        assert!(display::status(&session).contains("Tool outcome unknown"));
        session["execution_control"] = json!({"state":"paused"});
        assert_eq!(outcome(&session), Some("paused"));
        session["execution_control"] = json!({"state":"running"});
        session["pending_work"]["runs"][1]["waiting_reason"] = json!("external_tools");
        assert_eq!(outcome(&session), None);
    }

    #[test]
    fn a_committed_step_can_need_a_new_spirit_handoff() {
        let base = "https://example.test/".parse().unwrap();
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let mut session = json!({
            "id":"study", "status":"needs_attention", "main_run":null, "current_loop":"loop",
            "steps":[{"status":"committed","loop_id":"loop","ordinal":2,"run_id":"core"}],
            "handoff_error":{"step_id":"step","run_id":"spirit","message":"Missing handoff"}
        });
        let result = summary(&api, &session).unwrap();
        assert_eq!(result["outcome"], "needs_attention");
        assert_eq!(result["step"], 2);
        assert_eq!(result["run_id"], "spirit");
        assert_eq!(result["error"]["details"]["step_id"], "step");
        assert_eq!(result["error"]["message"], "Missing handoff");
        assert_eq!(result["retry_command"], "/retry-step");
        let status = display::status(&session);
        assert!(status.contains("Missing handoff") && status.contains("/retry-step"));
        session["execution_control"] = json!({"state":"paused"});
        let paused = summary(&api, &session).unwrap();
        assert_eq!(paused["outcome"], "paused");
        assert!(paused.get("retry_command").is_none());
        assert!(!display::status(&session).contains("/retry-step"));
    }

    #[test]
    fn a_configuration_wait_reports_the_blocked_run_without_retrying_it() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({"status":"needs_attention","main_run":{
            "id":"current","status":"waiting","waiting_reason":"configuration",
            "error":{"code":"configuration_incomplete","message":"Select a model service",
                     "details":{"rejected_routes":["another"]}}
        }});
        let result = summary(&api, &session).unwrap();
        assert_eq!(result["run_id"], "current");
        assert_eq!(
            result["error"],
            json!({
                "code":"configuration_incomplete","message":"Select a model service"
            })
        );
        assert!(result.get("retry_command").is_none());

        session["id"] = json!("session1");
        session["runs"] =
            json!([{"id":"current","kind":"core","actor":"Agent1","status":"waiting"}]);
        session["main_run"]["error"]["details"]["missing_connection_id"] = json!("lab");
        let result = summary(&api, &session).unwrap();
        assert_eq!(
            result["error"]["details"],
            json!({"missing_connection_id":"lab"})
        );
        assert_eq!(result["retry_command"], "/retry");
        assert_eq!(
            result["chat_command"],
            format!("{} chat --session session1", api.command_prefix())
        );

        session["runs"][0]["id"] = json!("newer");
        assert!(summary(&api, &session)
            .unwrap()
            .get("retry_command")
            .is_none());
        session["execution_control"] = json!({"state":"paused"});
        assert!(summary(&api, &session).unwrap().get("error").is_none());
        session["execution_control"] = Value::Null;
        session["main_run"]["delivery_error"] = json!("Delivery pending");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
        session["main_run"]["delivery_error"] = Value::Null;
        session["main_run"]["status"] = json!("ready");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
    }

    #[test]
    fn names_the_blocked_delegation_without_treating_a_reservation_as_spent() {
        let base = "https://example.test/".parse().unwrap();
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let mut session = json!({"status":"needs_attention","main_run":{
        "id":"parent","status":"waiting","waiting_reason":"external_tools",
        "error":{"code":"budget_closing_conflict","message":"Raise the token limit",
        "details":{"run_id":"child","private":"hidden","token_budgets":[
            {"scope":"budget_group","requested_tokens":820,"remaining_tokens_upper_bound":500}
        ]}}}});
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["outcome"], "needs_attention");
        assert_eq!(value["run_id"], "parent");
        assert_eq!(value["waiting_reason"], "external_tools");
        assert_eq!(
            value["error"],
            json!({"code":"budget_closing_conflict",
            "message":"Raise the token limit","waiting_on_run_id":"child",
            "requested_tokens":820,"remaining_tokens_upper_bound":500})
        );
        session["main_run"]["delivery_error"] = json!("unavailable");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
        session["main_run"]["delivery_error"] = Value::Null;
        session["status"] = json!("waiting_for_condition");
        assert_eq!(outcome(&session), None);
        assert!(summary(&api, &session).unwrap().get("error").is_none());
    }

    #[test]
    fn distinguishes_an_oversized_first_input_from_used_up_tokens() {
        let base = "https://example.test/".parse().unwrap();
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let mut session = json!({"status":"budget_exhausted","budget":{"known_tokens_used":20},
            "main_run":{"id":"parent","status":"waiting","waiting_reason":"external_tools",
            "error":{"code":"budget_input_too_large","message":"Not enough room",
            "details":{"run_id":"child","token_budgets":[{"scope":"budget_group","known_total_tokens":10,
                "requested_tokens":5000,"remaining_before_reservations":4000}]}}}});
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["outcome"], "budget_exhausted");
        assert_eq!(value["budget"]["known_tokens_used"], 20);
        assert_eq!(value["error"]["waiting_on_run_id"], "child");
        assert_eq!(value["error"]["requested_tokens"], 5000);
        assert_eq!(value["error"]["remaining_before_reservations"], 4000);
        session["main_run"]["waiting_reason"] = json!("budget_group");
        let value = summary(&api, &session).unwrap();
        assert!(value["error"].get("waiting_on_run_id").is_none());
        session["main_run"]["waiting_reason"] = json!("budget");
        session["main_run"]["error"]["details"]["token_budgets"] = json!([
            {"scope":"budget_group","requested_tokens":5000,"remaining_before_reservations":6000},
            {"scope":"run","requested_tokens":5000,"remaining_before_reservations":1200}
        ]);
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["error"]["remaining_before_reservations"], 1200);
        assert_eq!(value["error"]["requested_tokens"], 5000);
        session["main_run"]["error"]["details"]["budget_scope"] = json!("run");
        for reason in ["external_tools", "context_limit", "context_refresh"] {
            session["main_run"]["waiting_reason"] = json!(reason);
            let value = summary(&api, &session).unwrap();
            assert_eq!(value["error"]["waiting_on_run_id"], "child");
            assert_eq!(value["error"]["budget_scope"], "run");
            assert_eq!(value["error"]["remaining_before_reservations"], 1200);
        }
        session["main_run"]["waiting_reason"] = json!("budget_group");
        session["main_run"]["error"]["code"] = json!("invalid_request");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
    }

    #[test]
    fn reports_the_current_context_shortfall_without_copying_private_run_details() {
        let base = "https://example.test/".parse().unwrap();
        let api = ResearchApi::new(&reqwest::blocking::Client::new(), &base);
        let mut session = json!({"status":"needs_attention","main_run":{
            "id":"core","status":"waiting","waiting_reason":"context_limit",
            "error":{"code":"needs_capacity","message":"Needs more input space",
                     "details":{"job_id":"request","params":"private"}}}});
        let value = summary(&api, &session).unwrap();
        assert_eq!(value["outcome"], "needs_attention");
        assert_eq!(value["run_id"], "core");
        assert_eq!(
            value["error"],
            json!({"code":"needs_capacity","message":"Needs more input space","job_id":"request"})
        );
        session["status"] = json!("running");
        assert_eq!(outcome(&session), None);
        assert!(summary(&api, &session).unwrap().get("error").is_none());
        session["status"] = json!("needs_attention");
        session["main_run"]["error"] = Value::Null;
        assert!(summary(&api, &session).unwrap().get("error").is_none());
    }

    #[test]
    fn older_services_need_the_exact_publication_and_a_related_core_run() {
        let record = json!({"session_id":"s","id":"last","role":"Agent4","run_id":"correction",
        "trace":{"runs":[
            {"id":"correction","kind":"core","actor":"Agent4","step_id":"last","parent_run_id":"first"},
            {"id":"first","kind":"core","actor":"Agent4","step_id":"last","parent_run_id":"branch"},
            {"id":"branch","kind":"branch","actor":"Agent4","step_id":"last"}
        ]}});
        let messages = json!([{"session_id":"s","step_id":"last","actor":"Agent4","kind":"communication",
            "source_run_id":"first","id":"published","active_number":1,"content":[{"type":"text","text":"Final"}]}]);
        for reference in ["1", "published"] {
            assert_eq!(
                legacy_publication(&messages, &record, reference),
                Some((json!("published"), "Final".to_owned()))
            );
            for field in ["session_id", "step_id", "actor", "kind", "source_run_id"] {
                let mut other = messages.clone();
                other[0][field] = json!("branch");
                assert_eq!(legacy_publication(&other, &record, reference), None);
            }
        }
        assert_eq!(legacy_publication(&messages, &record, "2"), None);
        let mut direct = messages;
        direct[0]["source_run_id"] = json!("correction");
        assert!(legacy_publication(&direct, &record, "1").is_some());
    }

    #[test]
    fn same_step_dialogue_cannot_replace_the_closing_response() {
        let step = json!({"id":"s","role":"Agent1","run_id":"core"});
        let messages = json!([
            {"step_id":"s","actor":"Agent1","source_run_id":"core","kind":"response",
             "content":[{"type":"text","text":"Final fit"}],"outputs":{"files":[{"path":"fit.csv"}]}},
            {"step_id":"s","actor":"Agent1","source_run_id":"side","kind":"response",
             "content":[{"type":"text","text":"Side case"}]},
            {"step_id":"s","actor":"Agent2","kind":"response","content":[{"type":"text","text":"Note"}]}
        ]);
        for last in [1, 2] {
            let pair = json!([messages[0], messages[last]]);
            let mut result = json!({});
            assert!(closing_message(&pair, &step, &mut result));
            assert_eq!(result["answer"], "Final fit");
            assert_eq!(result["outputs"], messages[0]["outputs"]);
        }
    }

    #[test]
    fn step_update_is_labeled_once_and_stays_separate_from_later_replies() {
        let result = json!({"step": 3,"answer":null,"last_communication":{
            "id":"original","seq":17,"text":"Read at 5 K","actor":"SessionSpirit"},
            "outputs":{"files":[],"file_errors":[{"artifact_index":1,"path":"lost.csv","code":"missing"}]}});
        let later = json!({"id":"later","actor":"SessionSpirit","kind":"response",
                          "content":[{"type":"text","text":"Later reply"}]});
        let original = json!({"id":"original","actor":"SessionSpirit","kind":"communication",
                             "content":[{"type":"text","text":"Read at 5 K"}]});
        for messages in [json!([later]), json!([original, later])] {
            let text = display::session_text(
                &json!({"conversation":messages}),
                "Complete",
                false,
                "cli",
                Some(&result),
            );
            assert_eq!(text.matches("Read at 5 K").count(), 1);
            assert!(text.contains("Step 3 update · Message 17"));
            assert!(!text.contains("Closing publication"));
            assert!(text.contains(
                "\n\nFiles from Step 3 · artifacts[n]\n[1] Missing from snapshot: lost.csv"
            ));
        }
        let help = missing_answer(&result, "cli", "study");
        assert!(help.contains("session history study --after 16 --limit 1"));
        assert!(!help.contains("Read at 5 K"));
        assert!(!has_files(&result));
    }

    #[test]
    fn closing_file_errors_survive_history_and_wait_without_repeating_the_message() {
        let step = json!({"id":"s","role":"Agent1","run_id":"core"});
        let messages = json!([{"id":"m","step_id":"s","actor":"Agent1","source_run_id":"core",
            "kind":"response","content":[{"type":"text","text":"Fit complete"}],
            "outputs":{"files":[],"file_errors":[{"artifact_index":0,"path":"study/fit.csv",
                "snapshot_id":"saved","snapshot_path":"fit.csv","code":"missing"}]}}]);
        let mut result = json!({});
        assert!(closing_message(&messages, &step, &mut result));
        result["step"] = json!(1);
        assert_eq!(result["answer"], "Fit complete");
        assert_eq!(result["outputs"], messages[0]["outputs"]);
        assert!(display::message(&messages[0]).contains("Missing from snapshot: study/fit.csv"));
        for session in [json!({"conversation":messages}), json!({})] {
            let text = display::session_text(&session, "Complete", false, "cli", Some(&result));
            assert!(!text.contains("Files from Step 1"));
            if session.get("conversation").is_none() {
                assert!(text.contains("Closing publication files"));
            }
            assert_eq!(
                text.matches("Missing from snapshot: study/fit.csv").count(),
                1
            );
        }
    }

    #[test]
    fn a_file_only_closing_points_to_earlier_prose_without_merging_publications() {
        let step = json!({"id":"s","role":"Agent1","run_id":"corrected","trace":{"runs":[
            {"id":"corrected","kind":"core","actor":"Agent1","step_id":"s","parent_run_id":"core"},
            {"id":"core","kind":"core","actor":"Agent1","step_id":"s"},
            {"id":"side","kind":"core","actor":"Agent1","step_id":"s","parent_run_id":"core"}
        ]}});
        for (kind, label) in [("response", "answer"), ("communication", "update")] {
            let mut messages = json!([
                {"id":"first","seq":8,"step_id":"s","actor":"Agent1","source_run_id":"core",
                 "kind":kind,"content":[{"type":"text","text":"Earlier explanation"}],
                 "outputs":{"files":[{"path":"earlier.md"}]}},
                {"id":"last","seq":12,"step_id":"s","kind":"response","actor":"SessionSpirit",
                 "content":[],"outputs":{"files":[{"path":"only.csv"}]}}
            ]);
            let mut data = json!({"outcome":"completed"});
            assert!(closing_message(&messages, &step, &mut data));
            assert!(data["answer"].is_null());
            assert_eq!(data["publication_message_id"], "last");
            assert_eq!(data["outputs"], messages[1]["outputs"]);
            assert_eq!(data["earlier_step_message"]["id"], "first");
            let update = earlier_step_message(messages.as_array().unwrap(), &step, None);
            if kind == "communication" {
                assert_eq!(update.unwrap(), data["earlier_step_message"]);
            } else {
                assert!(update.is_none());
            }
            assert!(missing_answer(&data, "cli", "S").contains(&format!(
                "earlier step {label} with cli session history S --after 7 --limit 1"
            )));
            for (key, invalid) in [
                ("recipient", "Agent2"),
                ("source_run_id", "side"),
                ("session_id", "another"),
                ("step_id", "prior"),
                ("actor", "human"),
            ] {
                let original = messages[0][key].take();
                messages[0][key] = json!(invalid);
                let mut result = json!({"outcome":"completed"});
                assert!(closing_message(&messages, &step, &mut result));
                assert!(result.get("earlier_step_message").is_none());
                messages[0][key] = original;
            }
        }
    }

    #[test]
    fn closing_message_skips_empty_handoffs_without_crossing_steps() {
        let step = json!({"id": "final","run_id":"core"});
        let mut result = json!({"outputs":{"files":[{"path":"prior.csv"}]}});
        let messages = json!([
            {"step_id":"final", "actor":"Agent1", "source_run_id":"core","kind":"response","outputs":{"files":[{"path":"fit.csv"}]}, "content":[
                {"type":"text", "text":"result"}, {"type":"text", "text":"details"}
            ]},
            {"step_id":"final", "actor":"SessionSpirit", "kind":"response", "content":[]},
            {"step_id":"final", "actor":"human", "kind":"response", "content":[{"type":"text", "text":"follow-up"}]},
            {"step_id":"other", "actor":"Agent1", "kind":"response", "content":[{"type":"text", "text":"unrelated"}]}
        ]);
        assert!(closing_message(&messages, &step, &mut result));
        assert_eq!(result["answer"], "result\ndetails");
        assert_eq!(result["outputs"], messages[0]["outputs"]);
        assert!(!closing_message(
            &messages,
            &json!({"id":"empty"}),
            &mut result
        ));
    }

    #[test]
    fn ordinary_file_notices_and_other_runs_cannot_replace_the_final_delivery() {
        let step = json!({"id":"s","run_id":"core","trace":{"runs":[
            {"id":"prior","kind":"spirit","step_id":"earlier"},
            {"id":"discussion","kind":"dialogue","step_id":"s"}
        ]}});
        let messages = json!([
            {"step_id":"s","kind":"response","actor":"SessionSpirit","content":[],
             "outputs":{"artifacts":[{"path":"final.csv"}]}},
            {"step_id":"s","kind":"communication","actor":"SessionSpirit",
             "outputs":{"source_run_id":"prior","artifacts":[{"path":"prior.csv"}]}},
            {"step_id":"s","kind":"communication","actor":"SessionSpirit",
             "outputs":{"source_run_id":"discussion","artifacts":[{"path":"draft.csv"}]}},
            {"step_id":"s","kind":"communication","actor":"SessionSpirit",
             "content":[{"type":"text","text":"See proposal.csv"}]}
        ]);
        let mut result = json!({"answer":"old"});
        assert!(closing_message(&messages, &step, &mut result));
        assert!(result["answer"].is_null());
        assert_eq!(result["outputs"], messages[0]["outputs"]);
    }

    #[test]
    fn only_a_legacy_response_from_the_same_run_inherits_step_files() {
        let step = json!({"id":"final","run_id":"core"});
        let mut message = json!({"step_id":"final","actor":"Agent1","kind":"response",
            "source_run_id":"core","content":[{"type":"text","text":"Report"}]});
        let files = json!({"files":[{"path":"core.csv"}]});
        let mut result = json!({"outputs":files});
        closing_message(&json!([message]), &step, &mut result);
        assert_eq!(result["outputs"], files);
        message["outputs"] = Value::Null;
        closing_message(&json!([message]), &step, &mut result);
        assert!(result.get("outputs").is_none());
        result["outputs"] = files;
        let handoff = json!([{"step_id":"final","actor":"SessionSpirit","kind":"response",
            "source_run_id":"handoff","content":[{"type":"text","text":"Updated"}]}]);
        closing_message(&handoff, &step, &mut result);
        assert!(result.get("outputs").is_none());
    }

    #[test]
    fn lost_start_preserves_the_route_command_and_unread_event_cursor() {
        let base = "https://example.test/lab/".parse().unwrap();
        let api = ResearchApi::scoped(
            &reqwest::blocking::Client::new(),
            &base,
            Some(&super::super::SharedProjectRoute {
                owner: "alice".into(),
                project: "group one".into(),
                session: None,
                area: None,
            }),
        );
        let q = if cfg!(windows) { '"' } else { '\'' };
        let prefix = format!("{} --project-owner=alice --shared-project={q}group one{q} --host https://example.test/lab", crate::command_name());
        let retry = start_recovery(&api, "case-42", "trial 1", "trial 1:start", true);
        assert_eq!(
            retry,
            format!(
                "Retry with {prefix} session start case-42 --command-id {q}trial 1:start{q}\n\
                 Then follow with {prefix} session wait case-42 --jsonl --after 0\n\
                 Or repeat session create --start with --command-id {q}trial 1{q} and the original input."
            )
        );
        let plain = start_recovery(&api, "case-42", "-trial", "-trial:start", false);
        assert!(plain.contains("session start case-42 --command-id=-trial:start"));
        assert!(!plain.contains("session wait"));
    }

    #[test]
    fn resume_targets_the_original_service_path_and_project() {
        let base = "https://user:password@example.test:8800/team/?key=secret"
            .parse()
            .unwrap();
        let api = ResearchApi::scoped(
            &reqwest::blocking::Client::new(),
            &base,
            Some(&super::super::SharedProjectRoute {
                owner: "alice".into(),
                project: "lab".into(),
                session: None,
                area: None,
            }),
        );
        let prefix = format!(
            "{} --project-owner=alice --shared-project=lab --host https://example.test:8800/team",
            crate::command_name()
        );
        let q = if cfg!(windows) { '"' } else { '\'' };
        assert_eq!(api.command_prefix(), prefix);
        assert_eq!(
            api.resume_command("case-42", None),
            format!("{prefix} resume --session=case-42")
        );
        assert_eq!(
            api.resume_command("run two", Some(std::path::Path::new("/lab/client files"))),
            format!("{prefix} --data-dir={q}/lab/client files{q} resume --session={q}run two{q}")
        );
    }

    #[test]
    fn closing_conflict_identifies_both_runs_only_for_the_current_wait() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let error = json!({"code":"budget_closing_conflict","retryable":true,
            "message":"Increase the shared token budget or cancel the waiting task.",
            "details":{"run_id":"child","closing_reservation_run_id":"parent"}});
        let mut session = json!({"status":"needs_attention","main_run":{
            "id":"parent","status":"waiting","waiting_reason":"external_tools","error":error
        }});
        let result = summary(&api, &session).unwrap();
        assert_eq!(result["outcome"], "needs_attention");
        assert_eq!(result["error"], error);
        let text = display::status(&session);
        assert!(text.contains("Run parent is waiting for delegated Run child"));
        assert!(text.contains(field(&error, "message")));

        session["main_run"]["id"] = json!("other");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
        assert!(!display::status(&session).contains("child"));
        session["main_run"]["id"] = json!("parent");
        session["execution_control"] = json!({"state":"paused"});
        assert_eq!(outcome(&session), Some("paused"));
        assert!(summary(&api, &session).unwrap().get("error").is_none());
        session["execution_control"] = json!({"state":"active"});
        session["status"] = json!("waiting_for_condition");
        assert_eq!(outcome(&session), None);
        assert!(!display::status(&session).contains("child"));
    }

    #[test]
    fn shortfall_message_applies_only_to_the_current_budget_stop() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({"status":"budget_exhausted","main_run":{
            "status":"waiting","waiting_reason":"budget_group",
            "error":{"code":"budget_input_too_large","message":"Request needs 201 tokens, 200 available."}
        }});
        assert_eq!(
            summary(&api, &session).unwrap()["error"],
            session["main_run"]["error"]
        );
        session["status"] = json!("waiting_for_condition");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
    }

    #[test]
    fn delegated_shortfall_identifies_the_child_and_its_limit() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({"status":"budget_exhausted","main_run":{
            "id":"parent","status":"waiting","waiting_reason":"external_tools",
            "error":{"code":"budget_input_too_large","message":"Request needs 201 tokens.",
                     "details":{"run_id":"child","budget_scope":"run","private":"hidden"}}
        }});
        let result = summary(&api, &session).unwrap();
        assert_eq!(result["outcome"], "budget_exhausted");
        assert_eq!(result["run_id"], "parent");
        assert_eq!(
            result["error"],
            json!({
                "code":"budget_input_too_large","message":"Request needs 201 tokens.",
                "waiting_on_run_id":"child","budget_scope":"run"
            })
        );
        session["main_run"]["error"]["details"] = json!({"run_id":"child"});
        let group = summary(&api, &session).unwrap();
        assert_eq!(group["error"]["waiting_on_run_id"], "child");
        assert!(group["error"].get("budget_scope").is_none());
        session["main_run"]["id"] = json!("child");
        assert!(summary(&api, &session).unwrap().get("error").is_none());
    }
}
