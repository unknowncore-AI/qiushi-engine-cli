//! Background computations use execution receipts, not another job database.
//! A completed start tool result releases the model loop while its process stays
//! supervised. Later Runs in the same Scope can observe it; control remains
//! with the original Session/Loop even when the owning Step has completed.
//! Run cancellation owns only execution IDs admitted by that Run's start calls;
//! execution_id on a later status/output ToolResult is a reference, not adoption.
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use aros_execution::{LocalExecutor, OutputStream};
use aros_protocol::{
    ExecutionLimits, ExecutionReceipt, ExecutionRequest, ExecutionResources, ExecutionStatus,
    RunStatus, ToolCall, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::tools::tool_value;
use crate::{Harness, HarnessError, Result};

const USAGE: &str = "Start and observe background computation in this research workspace. environments lists interpreter/toolchain versions; backends lists execution targets; resources inspects the local resource pool; start.resources reserves CPU, memory and GPUs (GPU default 0). Explicit CPU/memory amounts also cap that container job; limits may restrict it further. Pass an exact environment_ref to start or shell to select an interpreter/toolchain version. start returns an execution_id immediately so you can continue other work; it requires command (explicit argv), with optional cwd, env, timeout_ms and max_output_bytes (optional retained bytes per stream; omitted output is kept on disk). Use execution_id for status, output, wait or collect within the same user/workspace/project scope. Only the originating Session and Loop can extend or cancel, including after a Step handoff. output reads stdout or stderr using byte offset; continue with next_offset. status returns the latest stored observation and requests a native refresh. wait is observation only (default 1000 ms, capped at 30000 ms); a timeout does not cancel. collect returns bounded terminal output and artifact references without acknowledging automatic delivery. Terminal results enter this Run once at its next safe model boundary; results from finished Runs remain in the session inbox. extend increases timeout_ms to a new total running time for a live local or container background job, excluding confirmed pauses; it never restarts one. cancel requests process-tree cancellation; observe the receipt for actual exit. Unknown process outcomes are reported without replay.";

const MAX_PAGE: usize = 65_536;
const MAX_WAIT_MS: u64 = 30_000;
const WAIT_SLICE: Duration = Duration::from_millis(100);
const EXISTING_JOBS: &str = "Commands cannot run in this directory. Inspect backends, resources or software. Use execution_id for status, output, wait or collect. Only the originating Session and Loop can extend or cancel.";
const SCOPED_PREPARATION: &str = "environment_prepare creates a background job. Collect its environment_file and return the path to the caller for registration.";

fn command_schema() -> Value {
    json!({
        "type": "array", "items": {"type": "string"}, "minItems": 1,
        "description": r#"Run one program per command array. Use separate calls for independent programs. Keep the executable path in command[0] even with spaces. Pass each argument separately, e.g. ["python3","-c","print(2+2)"]. For pipes, redirects or heredocs, invoke a shell explicitly, e.g. ["sh","-c","printf x | wc -c"] on POSIX or ["powershell.exe","-NoProfile","-Command","1..3 | Measure-Object"] on Windows."#
    })
}

fn missing_python(text: &str) -> bool {
    text.lines().any(|line| {
        let mut fields = line.rsplit(": ");
        matches!(
            (fields.next(), fields.next()),
            (Some("not found" | "command not found"), Some("python" | "python3"))
                | (Some("No such file or directory"), Some("cannot run python" | "cannot run python3"))
        )
    })
}

pub(crate) fn command_failure(
    policy: &aros_execution::ExecutionPolicy,
    request: &ExecutionRequest,
    receipt: &ExecutionReceipt,
    summary: &mut Value,
    stderr: Option<&mut Value>,
    truncated: bool,
) {
    let Some((program, args)) = request.command.split_first() else { return; };
    let text = stderr.as_deref().and_then(Value::as_str).unwrap_or_default();
    if args.first().and_then(|arg| arg.strip_prefix('-')).is_some_and(|arg| arg.trim_start().starts_with("<<"))
        && text.starts_with("Unknown option: -")
    {
        summary["hint"] = json!(r#"A heredoc needs a shell. For inline Python use ["python3","-c","print(2+2)"]."#);
        return;
    }
    // A program name can also be a file. Require both a misplaced option and
    // a diagnostic for that operand before suggesting separate invocations.
    if receipt.exit_code.is_some_and(|code| code != 0)
        && !args.iter().any(|arg| arg == "--")
        && args.windows(2).any(|pair| {
            let operand = &pair[0];
            pair[1].starts_with('-') && !operand.starts_with('-')
                && ((program == "pwd" && text.contains("invalid option"))
                    || (operand == program && (text.contains(&format!("'{operand}': No such file"))
                        || text.contains(&format!("{operand}: No such file")))))
        })
    {
        summary["hint"] = json!(r#"If these are separate commands, run one program per array. Use separate calls or an explicit shell, e.g. ["sh","-c","pwd && ls -la"]."#);
        return;
    }
    if receipt.exit_code == Some(127) && request.environment_ref.is_none() && missing_python(text) {
        summary["hint"] = json!(r#"Invoke ["python","-c","..."] directly, or select an environment_ref from job(action="environments") and keep its PATH in the shell."#);
        return;
    }
    if !program.split_whitespace().skip(1).any(|word| word.len() > 1 && word.starts_with('-') || word.starts_with("<<")) {
        return;
    }
    if receipt.started_at.is_none() && receipt.pid.is_none() && receipt.exit_code.is_none() {
        let Some(error) = receipt.error.as_deref() else { return; };
        if let Some(rest) = error.strip_prefix("Program '").and_then(|s| s.strip_prefix(program))
            .and_then(|s| s.strip_prefix("' was not found on this Windows execution host's PATH."))
        {
            summary["error"] = json!(format!("Executable command[0] was not found on this Windows execution host's PATH.{rest}"));
        } else if !error.contains(" (os error ") {
            return;
        }
    } else {
        if receipt.backend_id.as_deref() != Some("local") || receipt.exit_code != Some(1)
            || (request.write_scope.is_none() && !policy.native_boundary())
        {
            return;
        }
        let Some(stderr) = stderr else { return; };
        let Some(echo) = stderr.as_str().and_then(|s| s.strip_prefix("bwrap: execvp ")) else { return; };
        let detail = match echo.strip_prefix(program) {
            Some(suffix) if suffix.starts_with(": ") => suffix,
            _ if truncated && !echo.is_empty() && program.starts_with(echo) => " (see job output for full stderr)",
            _ => return,
        };
        *stderr = json!(format!("bwrap: execvp command[0]{detail}"));
    }
    summary["hint"] = json!(r#"command[0] is one executable path. Pass arguments separately, e.g. ["python3","-c","print(2+2)"]."#);
}

pub(crate) fn command_arguments(value: Value) -> serde_json::Result<Vec<String>> {
    match value {
        Value::String(encoded) => serde_json::from_str(&encoded).map_err(|_| {
            serde::de::Error::custom(
                r#"command received a string. Send a JSON array with separate entries for the executable path and each argument, e.g. ["program","arg"]."#,
            )
        }),
        value => serde_json::from_value(value),
    }
}

fn deserialize_command<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    command_arguments(Value::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

pub(crate) fn action_schema(actions: &[&str], required: &[&str], optional: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert("action".into(), json!({"enum":actions}));
    for field in required.iter().chain(optional) {
        properties.insert((*field).into(), json!({}));
    }
    let required = std::iter::once("action").chain(required.iter().copied()).collect::<Vec<_>>();
    json!({"properties":properties,"required":required,"additionalProperties":false})
}

fn launch_properties() -> Value {
    let mut fields = json!({
        "command":command_schema(),
        "cwd":{"type":"string","default":".","description":"Relative to the Run's directory or remote workspace for this call."},
        "env":{"type":"object","additionalProperties":{"type":"string"}},
        "timeout_ms":{"type":"integer","minimum":1,"description":"Total running time excluding admission waits and confirmed pauses. Omit for no fixed deadline."},
        "max_output_bytes":crate::tools::protocol_schema()["$defs"]["ExecutionRequest"]["properties"]["max_output_bytes"],
        "backend_id":{"type":"string","description":"Defaults to the assigned backend. Use job backends to find a registered server."},
        "environment_ref":crate::tools::execution_environment_schema(),
        "environment_scope":{"type":"string","description":"Toolchain write scope relative to the research directory. Defaults to cwd. Use the project directory for project-specific state."},
        "limits":crate::tools::execution_limits_schema(),
        "resources":crate::tools::protocol_schema()["$defs"]["ExecutionResources"]
    });
    fields["resources"]["description"] = json!("Reserve CPU, memory and optional GPUs. Explicit CPU and memory also cap container jobs. See job resources for defaults and capacity.");
    fields
}

pub(crate) fn invalid_launch_environment(
    error: serde_path_to_error::Error<serde_json::Error>,
) -> HarnessError {
    let launch = launch_properties();
    let fields = launch["environment_ref"]["properties"].as_object().expect("environment fields");
    let expected = fields.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
    let full = &crate::tools::protocol_schema()["$defs"]["ExecutionEnvironmentRef"]["properties"];
    let detail = match error.path().iter().next() {
        Some(serde_path_to_error::Segment::Map { key }) if full.get(key).is_none() => {
            let mut message = format!("unknown field `environment_ref.{key}`");
            if launch.get(key).is_some() {
                message.push_str(&format!(". `{key}` belongs at the top level"));
            }
            message
        }
        _ => format!("invalid environment_ref: {error}"),
    };
    HarnessError::InvalidRequest(format!("{detail}. Use an environment_ref object with fields {expected}."))
}

pub(crate) fn shell_spec() -> ToolSpec {
    let mut fields = launch_properties();
    fields["environment_ref"]["description"] = json!("Select {id,version} from job environments. Use backend_id if the same version exists on multiple backends.");
    ToolSpec {
        name: "shell".into(),
        description: "Run a program. Save files for other tools in the workspace before exit. System temp directories may be private to this execution. Saved connections provide network access and login. A command waiting for capacity returns its queued execution_id. Its output arrives through the job inbox. Continue other work or control that execution with job. Do not resubmit it.".into(),
        input_schema: json!({"type":"object","properties":fields,"required":["command"],"additionalProperties":false}),
    }
}

pub(crate) fn spec() -> ToolSpec {
    let definitions = &crate::tools::protocol_schema()["$defs"];
    let mut launch = launch_properties();
    launch["backend_id"]["description"] = json!("Execution target or environments filter. Defaults to the assigned backend.");
    launch["timeout_ms"]["description"] = json!("Total running time excluding admission waits and confirmed pauses. Use extend to increase it without restarting.");
    let launch = launch.as_object_mut().expect("launch fields");
    let options = launch.keys().map(String::as_str).filter(|&name| name != "command").collect::<Vec<_>>();
    let mut spec = ToolSpec {
        name: "job".into(),
        description: "Start a background command once. Use status for progress, output for pages, collect for results and help for delivery.".into(),
        input_schema: json!({
            "type":"object", "properties":{
                "action":{"type":"string"},
                "query":{"type":"string","description":"software only. Omit for domains, search capabilities or supply an exact program or ID for commands."},
                "include_unavailable":{"type":"boolean","default":false,"description":"environments only. Include disabled or unavailable versions."},
                "execution_id":{"type":"string","description":"ID returned by start."},
                "stream":{"type":"string","enum":["stdout","stderr"],"default":"stdout"},
                "offset":{"type":"integer","minimum":0,"default":0},
                "max_bytes":{"type":"integer","minimum":1,"maximum":65536,"default":32768},
                "wait_ms":{"type":"integer","minimum":0,"maximum":30000,"default":1000,"description":"wait only. A timeout does not cancel the job."}
            }, "required":["action"], "additionalProperties":false,
            "anyOf":[
                action_schema(&["help","backends","resources"], &[], &[]),
                action_schema(&["software"], &[], &["query"]),
                action_schema(&["environments"], &[], &["refresh","include_unavailable","environment_ref","backend_id"]),
                action_schema(&["start"], &["command"], &options),
                action_schema(&["status","collect","cancel"], &["execution_id"], &[]),
                action_schema(&["output"], &["execution_id"], &["stream","offset","max_bytes"]),
                action_schema(&["wait"], &["execution_id"], &["wait_ms"]),
                action_schema(&["extend"], &["execution_id","timeout_ms"], &[])
            ]
        }),
    };
    spec.input_schema["properties"].as_object_mut().expect("job fields").append(launch);
    spec.input_schema["properties"]["refresh"] = definitions["ExecutionEnvironmentQuery"]["properties"]["refresh"].clone();
    spec.input_schema["properties"]["refresh"]["description"] =
        json!("environments only. Rescan local software on request.");
    crate::environment_tools::extend_spec(&mut spec);
    spec.input_schema["properties"]["action"]["enum"] = spec.input_schema["anyOf"]
        .as_array().expect("job actions").iter()
        .flat_map(|branch| branch["properties"]["action"]["enum"].as_array().expect("action names").iter().cloned())
        .collect();
    spec
}

pub(crate) fn project_scoped(tool: &mut ToolSpec, commands: bool) -> bool {
    let allowed = |action: &Value| match action.as_str() {
        Some("start" | "environment_prepare") => commands,
        Some("environment_register" | "environment_disable" | "environment_enable") => false,
        _ => true,
    };
    let schema = &mut tool.input_schema;
    if let Some(actions) = schema.pointer_mut("/properties/action/enum").and_then(Value::as_array_mut) {
        actions.retain(allowed);
        if actions.is_empty() { return false; }
    }
    if let Some(branches) = schema.get_mut("anyOf").and_then(Value::as_array_mut) {
        branches.retain_mut(|branch| {
            if let Some(fields) = branch.get_mut("properties").and_then(Value::as_object_mut) {
                fields.remove("refresh");
            }
            let Some(names) = branch.pointer_mut("/properties/action/enum").and_then(Value::as_array_mut) else { return true; };
            names.retain(allowed);
            !names.is_empty()
        });
        if branches.is_empty() { return false; }
    }
    if let Some(fields) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        fields.remove("refresh");
        fields.remove("environment_file");
        if let Some(reference) = fields.get_mut("environment_ref").and_then(Value::as_object_mut) {
            reference.insert("description".into(), json!("Select a version from software or environments. Use backend_id to disambiguate."));
        }
        if !commands {
            for name in ["command", "cwd", "env", "max_output_bytes", "environment_scope", "limits", "resources", "preparation"] {
                fields.remove(name);
            }
        }
    }
    if !commands {
        tool.description = EXISTING_JOBS.into();
    } else if let Some(description) = schema.pointer_mut("/properties/preparation/description") {
        *description = json!(SCOPED_PREPARATION);
    }
    true
}

pub(crate) fn invalid_arguments(arguments: &Value, error: serde_json::Error) -> HarnessError {
    let mut message = format!("invalid job arguments: {error}");
    let schema = spec().input_schema;
    let actions = schema["anyOf"].as_array().expect("job actions");
    if let (Some(fields), Some(selected)) = (arguments.as_object(), actions.iter().find(|branch| {
        branch["properties"]["action"]["enum"].as_array().expect("action names").contains(&arguments["action"])
    })) {
        for field in fields.keys().filter(|field| selected["properties"].get(*field).is_none()) {
            let alternatives = actions.iter().filter(|branch| branch["properties"].get(field).is_some())
                .flat_map(|branch| branch["properties"]["action"]["enum"].as_array().expect("action names"))
                .map(|action| format!("action={action}"))
                .collect::<Vec<_>>();
            if !alternatives.is_empty() {
                message.push_str(&format!("; {field} is available with {}", alternatives.join(" or ")));
            }
        }
    }
    argument_error(arguments, message)
}

fn argument_error(arguments: &Value, message: String) -> HarnessError {
    if arguments.pointer("/arguments/command").is_some() && arguments.get("command").is_none() {
        return HarnessError::InvalidRequest(
            "Pass command and the other fields at the top level, without an arguments wrapper.".into(),
        );
    }
    HarnessError::InvalidRequest(message)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Launch {
    #[serde(deserialize_with = "deserialize_command")]
    command: Vec<String>,
    #[serde(default = "default_cwd")]
    cwd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    max_output_bytes: Option<u64>,
    #[serde(default)]
    backend_id: Option<String>,
    #[serde(default)]
    environment_ref: Option<crate::environment_tools::EnvironmentSelection>,
    #[serde(default)]
    environment_scope: Option<String>,
    #[serde(default)]
    limits: ExecutionLimits,
    #[serde(default)]
    resources: Option<ExecutionResources>,
}

impl Launch {
    pub(crate) fn shell(arguments: &Value) -> Result<Self> {
        // Explicit null never meant an unbounded shell request.
        if let Some((key, _)) = arguments.as_object().and_then(|args| args.iter().find(|(_, v)| v.is_null())) {
            return Err(HarnessError::InvalidRequest(format!("omit {key} instead of passing null")));
        }
        serde_path_to_error::deserialize(arguments).map_err(|error| {
            argument_error(arguments, format!("invalid shell arguments: {error}"))
        })
    }

    pub(crate) fn into_request(
        self,
    ) -> Result<(ExecutionRequest, Option<crate::environment_tools::EnvironmentSelection>)> {
        if self.command.first().is_none_or(String::is_empty) {
            return Err(HarnessError::InvalidRequest("command must include a program".into()));
        }
        if self.timeout_ms == Some(0) {
            return Err(HarnessError::InvalidRequest("timeout_ms must be positive or omitted".into()));
        }
        Ok((ExecutionRequest {
            command: self.command,
            cwd: self.cwd,
            env: self.env,
            timeout_ms: self.timeout_ms,
            max_output_bytes: self.max_output_bytes,
            backend_id: self.backend_id,
            environment_scope: self.environment_scope,
            limits: self.limits,
            resources: self.resources,
            ..ExecutionRequest::default()
        }, self.environment_ref))
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Help,
    Software { #[serde(default)] query: String },
    Environments {
        #[serde(default)] refresh: bool,
        #[serde(default)] include_unavailable: bool,
        #[serde(default)] environment_ref: Option<crate::environment_tools::EnvironmentSelection>,
        #[serde(default)] backend_id: Option<String>,
    },
    Backends,
    Resources,
    Start(Launch),
    Status {
        execution_id: String,
    },
    Output {
        execution_id: String,
        #[serde(default)]
        stream: OutputStream,
        #[serde(default)]
        offset: u64,
        #[serde(default = "default_page")]
        max_bytes: u64,
    },
    Wait {
        execution_id: String,
        #[serde(default = "default_wait")]
        wait_ms: u64,
    },
    Collect {
        execution_id: String,
    },
    Extend {
        execution_id: String,
        timeout_ms: u64,
    },
    Cancel {
        execution_id: String,
    },
}

fn default_cwd() -> String {
    ".".into()
}
fn default_page() -> u64 {
    32_768
}
fn default_wait() -> u64 {
    1000
}

pub(crate) async fn invoke(harness: &Harness, run_id: &str, call: &ToolCall) -> Result<ToolResult> {
    if let Some(result) = crate::environment_tools::invoke(harness,run_id,call).await? { return Ok(result); }
    let action: Action = serde_json::from_value(call.arguments.clone())
        .map_err(|error| invalid_arguments(&call.arguments, error))?;
    // Waiting yields both async and blocking workers between receipt samples.
    // Other file/receipt operations run off the reactor.
    if let Action::Wait {
        execution_id,
        wait_ms,
    } = action
    {
        return wait(
            harness,
            run_id,
            call,
            &execution_id,
            wait_ms.min(MAX_WAIT_MS),
        )
        .await;
    }
    let harness = harness.clone();
    let run_id = run_id.to_string();
    let call = call.clone();
    tokio::task::spawn_blocking(move || invoke_blocking(&harness, &run_id, &call, action))
        .await
        .map_err(|error| HarnessError::Execution(error.to_string()))?
}

fn invoke_blocking(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    action: Action,
) -> Result<ToolResult> {
    let executor = &harness.inner.executor;
    match action {
        Action::Help => {
            let scoped = harness.tool_context(run_id)?.write_scope.is_some();
            let help = if !scoped {
                json!({"usage": USAGE, "environment_usage": crate::environment_tools::USAGE})
            } else if executor.scoped_execution_backends().next().is_some() {
                json!({"usage": USAGE, "environment_usage": SCOPED_PREPARATION})
            } else {
                json!({"usage": EXISTING_JOBS})
            };
            Ok(tool_value(call, help))
        }
        Action::Software { query } => {
            harness.run_identity(run_id)?;
            let state = harness.inner.store.get_state(run_id)?;
            let mut view = executor.lookup_software(&query).map_err(execution)?;
            view["catalog"] = json!(crate::scope_paths::display(&state.spec.working_directory, "System/software/catalog.json"));
            Ok(tool_value(call, view))
        }
        Action::Environments { refresh, include_unavailable, environment_ref, backend_id } => {
            harness.run_identity(run_id)?;
            let context = harness.tool_context(run_id)?;
            let directory = context.working_directory;
            let scope = context.write_scope;
            if refresh && scope.is_some() {
                return Err(HarnessError::InvalidRequest("write_scope does not permit refreshing shared software catalogs".into()));
            }
            if refresh { executor.refresh_local_software().map_err(execution)?; }
            let reference = environment_ref.map(|selection| selection.resolve(executor, backend_id.as_deref())).transpose()?;
            let environments = executor.execution_environments_for_scope(scope.as_ref()).map_err(execution)?;
            let matching = environments.iter().filter(|item| {
                backend_id.as_ref().is_none_or(|backend| backend == &item.backend_id)
                    && reference.as_ref().is_none_or(|reference| reference == &item.reference)
            }).collect::<Vec<_>>();
            let unavailable_count = matching.iter().filter(|item| !item.available).count();
            let visible = matching.into_iter().filter(|item| {
                item.available || include_unavailable || reference.is_some()
            }).map(|item| crate::environment_tools::descriptor_view(executor, item)).collect::<Vec<_>>();
            let mut software = json!({
                "commands": crate::scope_paths::display(&directory, "System/software/catalog.json"),
                "python": crate::scope_paths::display(&directory, "System/env/discovered.json"),
                "refreshed": refresh
            });
            if scope.is_none() {
                software["refresh"] = json!("job(action=\"environments\", refresh=true)");
            }
            Ok(tool_value(call, json!({
                "environments": visible, "unavailable_count": unavailable_count, "local_software": software
            })))
        }
        Action::Backends => {
            harness.run_identity(run_id)?;
            let directory = harness.inner.store.get_state(run_id)?.spec.working_directory.clone();
            let backends = executor.backend_capabilities().map_err(execution)?;
            Ok(tool_value(
                call,
                json!({"backends":backends.iter().map(|backend| model_backend(backend, &directory)).collect::<Vec<_>>()}),
            ))
        }
        Action::Resources => {
            harness.run_identity(run_id)?;
            let snapshot = executor.resource_snapshot().map_err(execution)?.map(|snapshot| {
                let mut view = serde_json::to_value(snapshot).expect("resource snapshot is JSON");
                view.as_object_mut().expect("resource snapshot").remove("pool_id");
                for section in ["capacity", "used"] {
                    for gpu in view[section]["gpus"].as_array_mut().expect("resource GPUs") {
                        gpu.as_object_mut().expect("resource GPU").remove("device_id");
                    }
                }
                view
            });
            let mut value = json!({"configured":snapshot.is_some(),"scope":"local_host","snapshot":snapshot});
            if snapshot.is_some() {
                value["message"] = json!("snapshot.used reports reservations. Its processes field counts job slots. A default CPU grant can use a fraction of a core. Specify resources.cpu_millis if you need a fixed reservation.");
            }
            Ok(tool_value(call, value))
        }
        Action::Start(launch) => {
            harness.run_identity(run_id)?;
            let (request, environment) = launch.into_request()?;
            start_background(harness, run_id, call, "start", request, environment)
        }
        Action::Collect { execution_id } => {
            let receipt = scoped_receipt(harness, run_id, &execution_id)?;
            if !receipt.status.is_terminal() {
                return receipt_result(call, "collect", receipt, Some(json!({"ready":false})));
            }
            let mut details = json!({"ready":true});
            let mut errors = BTreeMap::new();
            for (stream, field) in [(OutputStream::Stdout, "stdout_output"), (OutputStream::Stderr, "stderr_output")] {
                match output_page(executor, &receipt, stream, 0, 8192) {
                    Ok(output) => details[field] = output,
                    Err(error) => {
                        details[field] = Value::Null;
                        errors.insert(stream.as_str(), error);
                    }
                }
            }
            if !errors.is_empty() {
                details["output_errors"] = json!(errors);
            }
            receipt_result(call, "collect", receipt, Some(details))
        }
        Action::Extend {
            execution_id,
            timeout_ms,
        } => {
            scoped_control_receipt(harness, run_id, &execution_id)?;
            let extension = executor
                .extend(&execution_id, timeout_ms)
                .map_err(execution)?;
            let receipt = scoped_receipt(harness, run_id, &execution_id)?;
            receipt_result(
                call,
                "extend",
                receipt,
                Some(json!({"extension":extension})),
            )
        }
        Action::Status { execution_id } => receipt_result(
            call,
            "status",
            scoped_receipt(harness, run_id, &execution_id)?,
            None,
        ),
        Action::Cancel { execution_id } => {
            scoped_control_receipt(harness, run_id, &execution_id)?;
            let receipt = executor.request_cancel(&execution_id).map_err(execution)?;
            receipt_result(call, "cancel", receipt, None)
        }
        Action::Output {
            execution_id,
            stream,
            offset,
            max_bytes,
        } => {
            if max_bytes == 0 {
                return Err(HarnessError::InvalidRequest(
                    "max_bytes must be positive".into(),
                ));
            }
            let receipt = scoped_receipt(harness, run_id, &execution_id)?;
            let output = output_page(
                executor,
                &receipt,
                stream,
                offset,
                max_bytes.min(MAX_PAGE as u64) as usize,
            );
            let details = match output {
                Ok(output) => json!({"output":output}),
                Err(error) => json!({"output":null,"output_errors":{stream.as_str():error}}),
            };
            receipt_result(call, "output", receipt, Some(details))
        }
        Action::Wait { .. } => unreachable!("wait handled asynchronously"),
    }
}

/// Both ordinary jobs and environment preparation use the same stable identity,
/// cancellation ownership and recoverable result inbox.
pub(crate) fn start_background(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    action: &str,
    mut request: ExecutionRequest,
    environment: Option<crate::environment_tools::EnvironmentSelection>,
) -> Result<ToolResult> {
    let execution_id = format!("job-{}", call.tool_call_id);
    request.execution_id = execution_id.clone();
    request.run_id = Some(run_id.into());
    request.tool_call_id = Some(call.tool_call_id.clone());
    let context = harness.tool_context(run_id)?;
    request.write_scope = context.write_scope;
    let request = crate::environment_tools::execution_request(&harness.inner.executor, request, environment)?;
    harness.watch_job(run_id, call, &execution_id)?;
    match harness.inner.executor.start_background(request) {
        Ok(receipt) => receipt_result(call, action, receipt, None),
        Err(error) => {
            harness.forget_unstarted_job(&execution_id)?;
            Err(execution(error))
        }
    }
}

/// Execution ownership is immutable. Current receipt state comes from execution;
/// scope identity comes from the owning persisted Run, including across resumes.
/// Resolve scope before native observation; a slow backend cannot consume an
/// observation wait before its requested duration even starts.
pub(crate) fn scoped_receipt(harness: &Harness, run_id: &str, id: &str) -> Result<ExecutionReceipt> {
    scoped_receipt_snapshot(harness, run_id, id)?;
    harness.inner.executor.receipt_observed(id).map_err(execution)?
        .ok_or_else(|| HarnessError::InvalidRequest(format!("job execution not found: {id}")))
}

pub(crate) fn scoped_receipt_snapshot(harness: &Harness, run_id: &str, id: &str) -> Result<ExecutionReceipt> {
    let (caller, _) = harness.run_identity(run_id)?;
    let receipt = harness
        .inner
        .executor
        .receipt_snapshot(id)
        .map_err(execution)?
        .ok_or_else(|| HarnessError::InvalidRequest(format!("job execution not found: {id}")))?;
    let owner_id = receipt
        .run_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            HarnessError::InvalidRequest(
                "manual execution has no Run scope and is not available to job tools".into(),
            )
        })?;
    if receipt.tool_call_id.is_none() {
        return Err(HarnessError::InvalidRequest(
            "execution was not started by an automatic tool call".into(),
        ));
    }
    let (owner, _) = harness.run_identity(owner_id)?;
    if owner != caller {
        return Err(HarnessError::InvalidRequest(
            "job execution belongs to a different Run scope".into(),
        ));
    }
    Ok(receipt)
}

fn scoped_control_receipt(harness: &Harness, run_id: &str, id: &str) -> Result<ExecutionReceipt> {
    let receipt = scoped_receipt(harness, run_id, id)?;
    let (_, caller) = harness.run_identity(run_id)?;
    let (_, owner) = harness.run_identity(receipt.run_id.as_deref().expect("scoped receipt owner"))?;
    if !crate::jobs::same_loop(&owner, &caller) {
        return Err(HarnessError::InvalidRequest("job control belongs to the original Session and research Loop".into()));
    }
    Ok(receipt)
}

async fn wait(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    id: &str,
    wait_ms: u64,
) -> Result<ToolResult> {
    let scope_harness = harness.clone();
    let scope_run = run_id.to_string();
    let scope_id = id.to_string();
    let mut receipt =
        tokio::task::spawn_blocking(move || scoped_receipt(&scope_harness, &scope_run, &scope_id))
            .await
            .map_err(|error| HarnessError::Execution(error.to_string()))??;
    let started = Instant::now();
    let limit = Duration::from_millis(wait_ms);
    let mut interrupted = false;
    let changed = harness.inner.store.state_notify_for(run_id)?;
    let notified = changed.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let observe = || harness.wait_execution(id, WAIT_SLICE.min(limit.saturating_sub(started.elapsed())));
    let waiting = observe();
    tokio::pin!(waiting);
    let mut check_input = true;
    while !receipt.status.is_terminal()
        && receipt.status != ExecutionStatus::Unknown
        && started.elapsed() < limit
    {
        let stop = harness.blocking_run(run_id, move |harness, id| {
            let status = harness.control_state(id)?.0;
            Ok(matches!(status, RunStatus::Paused | RunStatus::Cancelling | RunStatus::Cancelled)
                || harness.inner.shutting_down.load(Ordering::Acquire)
                || (check_input && crate::tools::pending_correction(&*harness.inner.store.reader()?, id)?))
        }).await?;
        if stop {
            interrupted = true;
            break;
        }
        tokio::select! {
            next = &mut waiting => {
                receipt = next?;
                waiting.set(observe());
                check_input = false;
            }
            _ = &mut notified => {
                notified.set(changed.notified());
                notified.as_mut().enable();
                check_input = true;
            }
        }
    }
    receipt_result(
        call,
        "wait",
        receipt,
        Some(json!({
            "wait_ms":wait_ms,"waited_ms":started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            "wait_interrupted":interrupted
        })),
    )
}

fn model_backend(backend: &aros_protocol::ExecutionBackendCapabilities, directory: &str) -> Value {
    let mut value = serde_json::to_value(backend).expect("backend capability is JSON");
    if backend.kind == "local" {
        value["workspace_root"] = json!(crate::scope_paths::display(directory, "."));
    }
    value
}

/// Model receipts keep usable locations and environment selectors. The ledger
/// and product APIs retain physical workspace roots and full material references.
pub(crate) fn model_receipt(receipt: &ExecutionReceipt) -> Value {
    let mut projected = json!({"execution_id":receipt.execution_id,"status":receipt.status});
    for (key, value) in [
        ("exit_code", receipt.exit_code.map(|value| json!(value))),
        ("started_at", receipt.started_at.as_ref().map(|value| json!(value))),
        ("completed_at", receipt.completed_at.as_ref().map(|value| json!(value))),
        ("error", receipt.error.as_ref().map(|value| json!(value))),
        ("backend_id", receipt.backend_id.as_ref().map(|value| json!(value))),
        ("stdout", receipt.stdout.as_ref().map(crate::file_tools::asset_view)),
        ("stderr", receipt.stderr.as_ref().map(crate::file_tools::asset_view)),
    ] {
        if let Some(value) = value { projected[key] = value; }
    }
    if receipt.stdout_truncated { projected["stdout_truncated"] = json!(true); }
    if receipt.stderr_truncated { projected["stderr_truncated"] = json!(true); }
    if let Some(environment) = &receipt.environment {
        projected["environment"] = crate::environment_tools::binding_view(environment);
    }
    if let Some(resources) = &receipt.resources {
        projected["resources"] = model_resources(resources);
    }
    projected
}

pub(crate) fn model_resources(resources: &aros_protocol::ExecutionResourceBinding) -> Value {
    json!({"cpu_millis":resources.cpu_millis,"memory_bytes":resources.memory_bytes,
        "gpu_count":resources.gpus.len(),
        "gpus":resources.gpus.iter().map(|gpu| json!({"memory_bytes":gpu.memory_bytes,"exclusive":gpu.exclusive})).collect::<Vec<_>>(),
        "enforcement":resources.enforcement})
}

fn receipt_result(
    call: &ToolCall,
    action: &str,
    receipt: ExecutionReceipt,
    details: Option<Value>,
) -> Result<ToolResult> {
    let mut value = model_receipt(&receipt);
    value["action"] = json!(action);
    if let Some(Value::Object(details)) = details {
        value
            .as_object_mut()
            .expect("receipt is an object")
            .extend(details);
    }
    let output_failed = value.get("output_errors").and_then(Value::as_object).is_some_and(|errors| !errors.is_empty());
    let mut result = tool_value(call, value);
    result.execution_id = Some(receipt.execution_id);
    result.is_error = matches!(
        receipt.status,
        ExecutionStatus::Failed | ExecutionStatus::TimedOut | ExecutionStatus::Unknown
    ) || output_failed;
    result.assets = receipt.stdout.into_iter().chain(receipt.stderr).collect();
    Ok(result)
}

fn output_page(
    executor: &LocalExecutor,
    receipt: &ExecutionReceipt,
    stream: OutputStream,
    offset: u64,
    max_bytes: usize,
) -> std::result::Result<Value, aros_protocol::ErrorInfo> {
    // A nonzero small budget must fit one complete UTF-8 scalar value.
    let chunk = crate::execution_output::read(executor, &receipt.execution_id, stream, offset, max_bytes.max(4))?;
    if offset > chunk.total_bytes {
        return Err(HarnessError::InvalidRequest(format!(
            "offset {offset} is beyond the {} retained output bytes",
            chunk.total_bytes
        )).info());
    }
    let decoded = crate::output_text::output_text(executor, receipt, stream, &chunk);
    let next_offset = offset + decoded.consumed as u64;
    let capture_truncated = match stream {
        OutputStream::Stdout => receipt.stdout_truncated,
        OutputStream::Stderr => receipt.stderr_truncated,
    };
    Ok(json!({
        "stream":stream,"text":decoded.text,"offset":offset,"next_offset":next_offset,
        "retained_bytes":chunk.total_bytes,"more_available":next_offset < chunk.total_bytes,
        "eof":receipt.status.is_terminal() && next_offset == chunk.total_bytes,
        "lossy":decoded.lossy,"encoding":decoded.encoding,"capture_truncated":capture_truncated
    }))
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(error.to_string())
}

#[cfg(test)]
#[path = "job_tools/tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "job_tools/remote_tests.rs"]
mod remote_tests;
