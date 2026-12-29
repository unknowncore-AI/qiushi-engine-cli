use super::{field, Observation, Value};
use crate::research::{chat::ToolState, terminal::clip};
use std::collections::HashMap;

mod detail;

#[derive(Default)]
pub(super) struct Tools {
    pending: HashMap<String, Call>,
}

struct Call {
    label: String,
    shown: bool,
    document: bool,
    remote_content: bool,
}

impl Call {
    fn new(name: &str, args: &Value) -> Self {
        Self {
            label: describe(name, args),
            shown: false,
            document: detail::document_request(name, args),
            remote_content: name.starts_with("mcp_")
                || matches!(
                    (name, field(args, "action")),
                    ("mcp", "request") | ("extensions", "call")
                ),
        }
    }
}

impl Tools {
    pub(super) fn observe(
        &mut self,
        run: &str,
        actor: &str,
        kind: &str,
        data: &Value,
    ) -> Option<Observation> {
        let (id, label, state) = match kind {
            "turn_started" => {
                self.pending.clear();
                return None;
            }
            "message_added" => {
                for call in data["message"]["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    self.remember(call);
                }
                return None;
            }
            "tool_started" | "tool_requested" => {
                let call = data.get("tool_call").unwrap_or(data);
                let entry = self.remember(call)?;
                if entry.shown {
                    return None;
                }
                entry.shown = true;
                (
                    field(call, "tool_call_id"),
                    entry.label.clone(),
                    ToolState::Active,
                )
            }
            "tool_completed" => {
                let result = &data["result"];
                let id = result["tool_call_id"].as_str()?;
                let call = self.pending.remove(id);
                let (label, state) = if data["reconciliation"]["command_id"].is_string() {
                    let label = call.map(|c| c.label).unwrap_or_else(|| "tool".into());
                    let (outcome, state) = if result["is_error"] == true {
                        ("failure", ToolState::Attention)
                    } else {
                        ("success", ToolState::Reported)
                    };
                    (
                        format!("{label}  · reported {outcome} after an unknown outcome"),
                        state,
                    )
                } else {
                    receipt(call, result)
                };
                (id, label, state)
            }
            _ => return None,
        };
        Some(Observation::Tool {
            run: run.into(),
            call: id.into(),
            text: format!("{} · {label}", clip(actor, 40)),
            state,
        })
    }

    fn remember(&mut self, call: &Value) -> Option<&mut Call> {
        let id = call["tool_call_id"].as_str()?;
        let name = call["name"].as_str()?;
        Some(
            self.pending
                .entry(id.into())
                .or_insert_with(|| Call::new(name, &call["arguments"])),
        )
    }
}

fn describe(name: &str, args: &Value) -> String {
    let mut label = clip(name, 36);
    let action = field(args, "action");
    if !action.is_empty() {
        label.push(' ');
        label.push_str(&clip(action, 24));
    }
    let compact = |s: &&str| !s.is_empty() && !s.contains(['?', '@', '=']);
    let target = if matches!(name, "mcp" | "extensions") && args["server"].is_string() {
        [
            field(args, "server"),
            field(args, "method"),
            field(&args["params"], "name"),
        ]
        .into_iter()
        .filter(compact)
        .map(|part| clip(part, 36))
        .collect::<Vec<_>>()
        .join(" · ")
    } else if let Some(argv) = args["command"].as_array() {
        command(argv)
    } else if let Some(encoded) = args["command"].as_str() {
        serde_json::from_str::<Vec<Value>>(encoded)
            .map(|argv| command(&argv))
            .unwrap_or_default()
    } else {
        [
            "path",
            "execution_id",
            "task_id",
            "operation_id",
            "branch_id",
            "source_id",
            "invocation_id",
            "glob",
        ]
        .iter()
        .find_map(|key| args[*key].as_str())
        .or_else(|| args["ref"]["object_id"].as_str())
        .or_else(|| args["ref"]["task_id"].as_str())
        .or_else(|| args["ref"]["kind"].as_str())
        .or_else(|| (name == "extensions").then(|| field(args, "name")))
        .or_else(|| (name == "glob").then(|| field(args, "pattern")))
        .or_else(|| matches!(name, "list" | "list_files" | "search" | "grep").then_some("."))
        .filter(compact)
        .map(|s| clip(s, 72))
        .unwrap_or_default()
    };
    if !target.is_empty() {
        label.push_str("  ");
        label.push_str(&target);
    }
    if name == "ttcs" && action == "submit" {
        let count = args["branches"]
            .as_array()
            .map(|b| b.len() as u64)
            .or_else(|| {
                let roles = args["roles"].as_array().map_or(1, |r| r.len() as u64);
                roles.checked_mul(args["replicas"].as_u64().unwrap_or(1))
            });
        if let Some(n) = count {
            let unit = if n == 1 { "branch" } else { "branches" };
            label.push_str(&format!("  · {n} {unit}"));
        }
    }
    label
}

// Only project the executable, script or input path and numeric parameters.
// Never echo script bodies, environment variables, headers or option values.
fn command(argv: &[Value]) -> String {
    let Some(program) = argv.first().and_then(Value::as_str) else {
        return String::new();
    };
    if program.contains(['?', '=', '@', '\n']) {
        return "…".into();
    }
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let mut preview = clip(name, 36);
    if let [_, Value::String(flag), Value::String(script), ..] = argv {
        if matches!(flag.as_str(), "-c" | "-lc" | "-Command" | "/c") {
            preview.push(' ');
            preview.push_str(flag);
            // A shell wrapper is common. Identify only the first simple command.
            if matches!(name, "sh" | "bash" | "zsh" | "dash") {
                if let Some(word) = script.split_whitespace().next() {
                    if word
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
                    {
                        preview.push(' ');
                        preview.push_str(&clip(word, 36));
                    }
                }
            }
            return format!("{preview} …");
        }
    }
    for arg in &argv[1..] {
        let s = arg.as_str().unwrap_or("");
        let path = s.contains(['/', '\\'])
            || [".py", ".sh", ".jl", ".R", ".ps1"]
                .iter()
                .any(|suffix| s.ends_with(suffix));
        let safe_path = path && !s.starts_with('-') && !s.contains(['?', '=', '@', ':', '\n']);
        if preview.len() > 72 || (!safe_path && s.parse::<f64>().is_err()) {
            preview.push_str(" …");
            break;
        }
        preview.push(' ');
        preview.push_str(&clip(s, 64));
    }
    clip(&preview, 80)
}

pub(in crate::research::chat) fn saved_tool(record: &Value) -> String {
    let call = &record["call"];
    let name = field(call, "name");
    let saved = Call::new(name, &call["arguments"]);
    let result = &record["result"];
    let body = result_body(field(&result["content"][0], "text"));
    let mut summary = if result.is_null() {
        format!("{}  · {}", saved.label, field(record, "status"))
    } else {
        let (text, state) = outcome(Some(saved), result, &body);
        format!("{} {text}", state.marker())
    };
    if matches!(
        name,
        "read"
            | "read_file"
            | "read_image"
            | "image"
            | "read_source"
            | "grep"
            | "glob"
            | "search"
            | "extensions"
            | "mcp"
    ) || name.starts_with("mcp_")
        || name == "files"
            && matches!(
                field(&call["arguments"], "action"),
                "read_pdf" | "read_document" | "find"
            )
    {
        detail::append(&mut summary, call, result, &body);
    }
    if let Some(id) = result["execution_id"].as_str() {
        summary.push_str(&format!(
            "\nExecution {}",
            crate::research::display::plain(id)
        ));
    }
    if matches!(name, "shell" | "job") {
        detail::execution(&mut summary, call, &body, result["is_error"] == true);
    }
    summary
}

// Do not deserialize a full exported dataset to render one line.
fn result_body(text: &str) -> Value {
    if text.len() > 512 * 1024 {
        return Value::Null;
    }
    serde_json::from_str(text).unwrap_or_default()
}

fn receipt(call: Option<Call>, result: &Value) -> (String, ToolState) {
    let body = result_body(field(&result["content"][0], "text"));
    outcome(call, result, &body)
}

fn outcome(call: Option<Call>, result: &Value, body: &Value) -> (String, ToolState) {
    let text = field(&result["content"][0], "text");
    let known = call.is_some();
    let document = call.as_ref().is_some_and(|call| call.document);
    let mut label = match call {
        Some(remote) if remote.remote_content && result["is_error"] != true => {
            return (remote.label, ToolState::Succeeded);
        }
        Some(remote) if remote.remote_content => {
            let why = reason(body, text).unwrap_or("failed");
            return (format!("{}  · {why}", remote.label), ToolState::Attention);
        }
        Some(call) => call.label,
        None if body["path"].is_string() => {
            describe(body["operation"].as_str().unwrap_or("tool"), body)
        }
        None if body["execution_id"].is_string() => {
            format!("execution  {}", clip(field(body, "execution_id"), 48))
        }
        None => "tool".into(),
    };
    let task = if body["result"]["task_id"].is_string() {
        &body["result"]
    } else {
        body
    };
    if let Some(id) = task["task_id"].as_str().filter(|id| !label.contains(*id)) {
        label.push_str("  · ");
        label.push_str(&clip(id, 48));
    }

    // A successful query can report a failed execution or unfinished work.
    let status = field(task, "status");
    let exit = body["exit_code"].as_i64();
    let skipped = body["executed"] == false;
    let stopped = matches!(status, "failed" | "timed_out" | "unknown" | "cancelled");
    let failed = result["is_error"] == true
        || !body["error"].is_null()
        || skipped
        || stopped
        || exit.is_some_and(|code| code != 0);
    let waiting = task["terminal"] == false
        || task["completed_branches"].is_array()
        || body["waiting_reason"] == "resources"
        || task["integration"]["status"] == "running"
        || matches!(
            status,
            "input_pending" | "running" | "queued" | "waiting" | "paused"
        );

    if skipped {
        label.push_str("  · not executed");
    } else if stopped && status != "failed" {
        label.push_str(&format!("  · {}", status.replace('_', " ")));
    } else if let Some(code) = exit {
        label.push_str(&format!("  · exit {code}"));
    }
    if failed {
        if status == "completed"
            && exit == Some(0)
            && body["output_errors"]
                .as_object()
                .is_some_and(|e| !e.is_empty())
        {
            label.push_str(" · output read failed");
        } else if let Some(reason) = reason(body, text) {
            label.push_str(" · ");
            label.push_str(reason);
        } else if !skipped
            && (!stopped || status == "failed")
            && !exit.is_some_and(|code| code != 0)
        {
            label.push_str("  · failed");
        }
        return (label, ToolState::Attention);
    }
    if document && status == "partial" && !waiting && detail::is_document(body) {
        return (format!("{label}  · partial"), ToolState::Reported);
    }
    if body["waiting_reason"] == "resources" {
        label.push_str("  · waiting for resources");
    } else if status == "input_pending" {
        label.push_str("  · new input pending");
    } else if let Some(fresh) = task["completed_branches"].as_array() {
        let unit = if fresh.len() == 1 {
            "result"
        } else {
            "results"
        };
        label.push_str(&format!("  · {} new branch {unit}", fresh.len()));
    } else if let Some(branches) = task["branches"].as_array() {
        let n = branches
            .iter()
            .filter(|b| b["status"] == "completed")
            .count();
        label.push_str(&format!("  · {n}/{} completed", branches.len()));
        if task["integration"]["status"] == "running" {
            label.push_str(" · integrating");
        }
    } else if matches!(status, "running" | "queued" | "waiting" | "paused") {
        label.push_str(&format!("  · {status}"));
    } else if waiting {
        label.push_str("  · interim update");
    }
    if waiting {
        (label, ToolState::Waiting)
    } else if !known
        && exit.is_none()
        && status != "completed"
        && task["terminal"] != true
        && body["path"].is_null()
    {
        if result["content"]
            .as_array()
            .is_some_and(|blocks| !blocks.is_empty())
        {
            (
                format!("{label} result received  · /trace"),
                ToolState::Reported,
            )
        } else {
            (
                format!("{label}  · result details unavailable"),
                ToolState::Attention,
            )
        }
    } else {
        (label, ToolState::Succeeded)
    }
}

// Errors and stderr can contain the full command, file contents or credentials.
fn reason(body: &Value, text: &str) -> Option<&'static str> {
    let error = &body["error"];
    let code = body["code"]
        .as_str()
        .or_else(|| error["code"].as_str())
        .or_else(|| error.as_str())
        .unwrap_or("");
    match code {
        "permission_denied" => Some("permission denied"),
        "path_not_found" | "not_found" => Some("not found"),
        "invalid_path" => Some("invalid path"),
        "not_a_directory" => Some("not a directory"),
        "input_correction" => Some("new input"),
        "dependency_not_ready" => Some("dependency not ready"),
        "tool_unavailable" => Some("tool unavailable"),
        "timeout" => Some("timed out"),
        "invalid_request" | "invalid_input" => Some("invalid request"),
        _ => {
            let detail = if body.is_null() {
                text.get(..text.len().min(4096)).unwrap_or_default()
            } else {
                field(body, "stderr")
            };
            let detail = body.as_str().unwrap_or(detail);
            let message =
                format!("{code} {} {}", field(error, "message"), detail).to_ascii_lowercase();
            if message.contains("拒绝访问") || message.contains("os error 13)") {
                return Some("permission denied");
            }
            if message.contains("系统找不到指定") || message.contains("os error 2)") {
                return Some("not found");
            }
            [
                "permission denied",
                "access is denied",
                "operation not permitted",
                "no such file or directory",
                "command not found",
                "timed out",
                "tool was not offered",
            ]
            .into_iter()
            .find(|s| message.contains(s))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(id: &str, failed: bool, body: Value) -> Value {
        json!({"result": {"tool_call_id": id, "is_error": failed,
            "content": [{"type": "text", "text": body.to_string()}]}})
    }

    #[test]
    fn parallel_tools_keep_identity_when_deferred_and_completed_out_of_order() {
        let mut tools = Tools::default();
        let read = json!({"tool_call": {"tool_call_id":"a", "name":"read",
            "arguments":{"path":"资料/report.md"}}});
        let shell = json!({"tool_call": {"tool_call_id":"b", "name":"shell",
            "arguments":{"command":["python","fit.py","20","--token","private"]}}});
        let mut send = |kind, data: &Value| tools.observe("r", "Spirit", kind, data);
        assert!(
            matches!(send("tool_started", &read), Some(Observation::Tool {
            text, state: ToolState::Active, ..
        }) if text.contains("资料/report.md"))
        );
        assert!(send("tool_requested", &read).is_none());
        assert!(
            matches!(send("tool_started", &shell), Some(Observation::Tool {
            text, ..
        }) if text.contains("python fit.py 20") && !text.contains("private"))
        );
        let failure = result(
            "b",
            true,
            json!({
                "exit_code":1, "stderr":"Permission denied\nsecret", "stdout":"secret"
            }),
        );
        assert!(
            matches!(send("tool_completed", &failure), Some(Observation::Tool {
            text, run, call, state: ToolState::Attention
        }) if run == "r" && call == "b" && text.contains("exit 1 · permission denied")
            && text.contains("fit.py") && !text.contains("secret"))
        );
        let success = result("a", false, json!({"text":"private"}));
        assert!(
            matches!(send("tool_completed", &success), Some(Observation::Tool {
            text, call, state: ToolState::Succeeded, ..
        }) if call == "a" && text == "Spirit · read  资料/report.md")
        );
        assert!(tools.pending.is_empty());
    }

    #[test]
    fn waiting_for_parallel_work_does_not_imply_completion_of_the_assignment() {
        let mut tools = Tools::default();
        let wait = json!({"tool_call":{"name":"ttcs","tool_call_id":"a",
            "arguments":{"action":"wait","task_id":"t-6"}}});
        let update = result(
            "a",
            false,
            json!({
                "task_id":"t-6", "terminal":false, "completed_branches":[{"branch_id":"b"}]
            }),
        );
        assert!(matches!(
            tools.observe("r", "Spirit", "tool_requested", &wait),
            Some(Observation::Tool {
                state: ToolState::Active,
                ..
            })
        ));
        assert!(
            matches!(tools.observe("r", "Spirit", "tool_completed", &update),
            Some(Observation::Tool { text, state: ToolState::Waiting, .. })
                if text == "Spirit · ttcs wait  t-6  · 1 new branch result")
        );
        let queued = result(
            "b",
            false,
            json!({
                "status":"queued","waiting_reason":"resources","execution_id":"e1"
            }),
        );
        assert!(
            matches!(tools.observe("r", "Spirit", "tool_completed", &queued),
            Some(Observation::Tool { text, state: ToolState::Waiting, .. }) if text.contains("e1  · waiting for resources"))
        );
    }

    #[test]
    fn correction_before_start_and_join_after_start_retain_the_outcome() {
        let mut tools = Tools::default();
        let proposal = json!({"message": {"tool_calls":[{
            "tool_call_id":"x", "name":"shell", "arguments":{"command":["sh","-c","echo private"]}
        }]}});
        assert!(tools
            .observe("r", "Spirit", "message_added", &proposal)
            .is_none());
        let skip = result(
            "x",
            true,
            json!({"executed":false, "error":{"code":"input_correction"}}),
        );
        assert!(
            matches!(tools.observe("r", "Spirit", "tool_completed", &skip),
            Some(Observation::Tool { text, state: ToolState::Attention, .. }) if text.contains("sh -c echo …  · not executed · new input")
                && !text.contains("private"))
        );
        let missed = result(
            "y",
            true,
            json!({
                "operation":"read","path":"data/input.csv","code":"permission_denied"
            }),
        );
        assert!(
            matches!(tools.observe("r", "Spirit", "tool_completed", &missed),
            Some(Observation::Tool { text, .. }) if text.contains("data/input.csv · permission denied"))
        );
    }

    #[test]
    fn output_is_only_shown_for_the_requested_native_command() {
        let mut event = result(
            "call",
            false,
            json!({
                "exit_code":0, "stdout":"sample = 0.342", "stderr":"calibration pending", "stderr_truncated":true
            }),
        );
        event["result"]["execution_id"] = json!("exp-34");
        let mut tools = Tools::default();
        let call = json!({"tool_call_id":"call","name":"shell","arguments":{"command":["fit"]}});
        tools.observe("a", "Spirit", "tool_started", &call);
        assert!(
            matches!(tools.observe("a", "Spirit", "tool_completed", &event),
            Some(Observation::Tool {text,..}) if !text.contains("sample"))
        );
        let saved = saved_tool(&json!({"call":call,"result":event["result"]}));
        assert!(saved.contains("exp-34") && saved.contains("sample = 0.342"));
        assert!(saved.contains("calibration pending") && saved.contains("partial output"));
        event["reconciliation"] = json!({"command_id":"original-report"});
        assert!(
            matches!(tools.observe("a", "Spirit", "tool_completed", &event),
            Some(Observation::Tool {text,state: ToolState::Reported,..})
                if text.contains("reported success") && !text.contains("original-report"))
        );
    }

    #[test]
    fn selected_job_pages_keep_the_stream_and_byte_position_out_of_live_rows() {
        let mut event = result(
            "page",
            false,
            json!({
                "status":"running", "stdout":{"uri":"private-asset"},
                "output":{"stream":"stderr","text":"研究🙂","offset":12,"next_offset":22,
                    "more_available":true,"capture_truncated":true,"lossy":true}
            }),
        );
        event["result"]["execution_id"] = json!("job-4");
        event["call"] = json!({"name":"job","arguments":{
            "action":"output","execution_id":"job-4","stream":"stderr","offset":12
        }});
        let (label, state) = receipt(
            Some(Call::new("job", &event["call"]["arguments"])),
            &event["result"],
        );
        assert!(matches!(state, ToolState::Waiting));
        assert!(!label.contains("研究") && !label.contains("private-asset"));
        let detail = saved_tool(&event);
        assert!(detail.contains("stderr · bytes [12, 22) · more at offset 22"));
        assert!(detail.contains("capture truncated") && detail.contains("lossy decoding"));
        assert!(detail.contains("研究🙂") && !detail.contains("private-asset"));
    }

    #[test]
    fn collecting_a_job_distinguishes_a_failed_read_from_a_failed_process() {
        let mut event = result(
            "collect",
            true,
            json!({
                "status":"completed","exit_code":0,"ready":true,
                "stdout_output":{"stream":"stdout","text":"fit = 2.72","offset":0,"next_offset":10},
                "stderr_output":null,
                "output_errors":{"stderr":{"code":"execution_output_unavailable",
                    "message":"remote log missing","details":{"private":"unrelated"}}}
            }),
        );
        event["result"]["execution_id"] = json!("job-3");
        event["call"] =
            json!({"name":"job","arguments":{"action":"collect","execution_id":"job-3"}});
        let saved = saved_tool(&event);
        assert!(saved.starts_with("! job collect  job-3  · exit 0 · output read failed"));
        assert!(saved.contains("stdout · bytes [0, 10)\nfit = 2.72"));
        assert!(saved.contains("stderr unavailable: remote log missing"));
        assert!(!saved.contains("unrelated"));

        let mut failed = result(
            "collect",
            true,
            json!({
                "status":"failed","exit_code":1,"ready":true,
                "stdout_output":{"stream":"stdout","text":"previous iterations"},
                "stderr_output":{"stream":"stderr","text":"singular matrix"}
            }),
        );
        failed["call"] = event["call"].take();
        let failure = saved_tool(&failed);
        assert!(failure.contains("exit 1") && !failure.contains("output read failed"));
        assert!(
            failure.find("singular matrix").unwrap() < failure.find("previous iterations").unwrap()
        );
    }

    #[test]
    fn launch_errors_are_readable_before_an_execution_exists() {
        for name in ["shell", "job"] {
            let mut args = json!({"command":["sh","-c","echo private"],"env":{"KEY":"secret"}});
            if name == "job" {
                args["action"] = json!("start");
            }
            for error in [
                json!("no interpreter configured"),
                json!({"code":"invalid_request","message":"no interpreter configured"}),
            ] {
                let mut event = result("start", true, json!({"error":error}));
                event["call"] = json!({"name":name,"arguments":args});
                let (label, state) = receipt(Some(Call::new(name, &args)), &event["result"]);
                assert!(matches!(state, ToolState::Attention));
                assert!(!label.contains("interpreter"));
                let saved = saved_tool(&event);
                assert!(saved.contains("Error: no interpreter configured"));
                assert!(!saved.contains("private") && !saved.contains("secret"));
            }
        }
    }

    #[test]
    fn extension_payload_is_not_a_process_status() {
        for (name, action) in [("extensions", "call"), ("mcp", "request")] {
            let args = json!({"action":action,"server":"spectra","method":"tools/call",
                "params":{"name":"fit","arguments":{"zone":"R6"}}});
            let mut event = result("fit", false, json!({"exit_code":8,"status":"failed"}));
            let content = event["result"]["content"].as_array_mut().unwrap();
            content.push(json!({"type":"image","source":{"media_type":"image/png","uri":"data:image/png;base64,hidden"}}));
            content.push(json!({"type":"text","text":"{\"mcp_receipt\":\"received\"}"}));
            let (label, state) = receipt(Some(Call::new(name, &args)), &event["result"]);
            assert!(matches!(state, ToolState::Succeeded));
            assert!(label.contains("spectra") && label.contains("fit") && !label.contains("R6"));
            event["call"] = json!({"name":name,"arguments":args});
            let saved = saved_tool(&event);
            assert!(saved.contains("R6") && saved.contains("status: failed"));
            assert!(saved.contains("image/png") && !saved.contains("hidden"));
            assert!(saved.contains("mcp_receipt: received"));
        }
    }

    #[test]
    fn document_detail_prioritizes_content_and_keeps_locations_and_continuation() {
        let mut record = result(
            "x",
            false,
            json!({"parser":{"format":"xlsx"},"coverage":{"truncated":true},
            "text":"beam 19.375","units":[{"locator":"sheet:output/row:2","source_unit":15,"source_start":4,"source_end":15}],
            "next_cursor":"next-table","execution_id":"internal"}),
        );
        record["call"] = json!({"name":"read","arguments":{"path":"data.xlsx"}});
        let text = saved_tool(&record);
        assert!(
            text.contains("Result\nbeam 19.375") && text.contains("sheet:output/row:2  [4, 15)")
        );
        assert!(text.contains("truncated: true") && text.contains("next-table"));
        assert!(!text.contains("internal") && !text.contains("source_unit"));
    }

    #[test]
    fn partial_pdf_keeps_page_errors_and_the_continuation_source() {
        let mut record = result(
            "p",
            false,
            json!({"reader":{},"execution_id":"local","status":"partial",
            "pages":[{"page_number":3,"text":"a paragraph","text_status":"partial","text_coverage":{"truncated":true},
                "errors":[{"code":"page_limit"}]}],"source_id":"source-5","next_page":4,"coverage":{"selected_pages":[3]}}),
        );
        record["call"] =
            json!({"name":"files","arguments":{"action":"read_pdf","path":"report.pdf"}});
        let saved = saved_tool(&record);
        assert!(saved.lines().next().unwrap().ends_with("· partial"));
        assert!(saved.contains("Page 3\na paragraph") && saved.contains("page_limit"));
        assert!(saved.contains("partial") && saved.contains("truncated"));
        assert!(saved.contains("source-5") && saved.contains("next_page: 4"));
        record["call"] = json!({"name":"read","arguments":{"ref":{"kind":"asset"}}});
        assert!(!saved_tool(&record).starts_with("↳"));
    }

    #[test]
    fn selected_search_keeps_parameters_matches_and_continuation() {
        for name in ["grep", "search"] {
            let mut record = result(
                "x",
                false,
                json!({"next_offset":14, "matches":[
                    {"path":"data.csv","line_number":7,"text":"oxygen","text_truncated":true}
                ]}),
            );
            record["call"] = json!({"name":name, "arguments":{"pattern":"oxy.*"}});
            let saved = saved_tool(&record);
            assert!(saved.contains("pattern: oxy.*") && saved.contains("data.csv:7  oxygen…"));
            assert!(saved.contains("next_offset: 14"));
        }
        let pending = saved_tool(&json!({"status":"running","call":{"name":"read_source",
            "arguments":{"ref":{"object_id":"document-3"}}}}));
        assert!(pending.contains("document-3") && !pending.contains("Result"));
    }

    #[test]
    fn a_job_status_query_can_succeed_while_the_job_itself_did_not() {
        for body in [
            json!({"exit_code": 2}),
            json!({"status":"unknown"}),
            json!({"status":"timed_out"}),
            json!({"status":"failed"}),
            json!({"executed":false}),
        ] {
            let call = Call::new("job", &json!({"action":"status"}));
            let data = result("a", false, body);
            assert!(matches!(
                receipt(Some(call), &data["result"]).1,
                ToolState::Attention
            ));
        }
        let late = result("x", false, json!({"status":"recorded"}));
        assert!(matches!(
            receipt(None, &late["result"]).1,
            ToolState::Reported
        ));
        let missing = json!({"is_error": false, "content":[]});
        assert!(matches!(receipt(None, &missing).1, ToolState::Attention));
        let raw = json!({"is_error":true,"content":[{"text":"private: Permission denied (os error 13)"}]});
        let (label, state) = receipt(None, &raw);
        assert!(matches!(state, ToolState::Attention));
        assert!(label.contains("permission denied") && !label.contains("private"));
    }
}
