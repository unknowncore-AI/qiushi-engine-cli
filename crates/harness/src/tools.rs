
use aros_protocol::*;
use aros_storage::{params, OptionalExtension, Transaction};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::store::emit;
use crate::{Harness, HarnessError, Result};

#[path = "tool_dispatch.rs"]
mod dispatch;
mod executions;
#[cfg(test)]
mod permissions_tests;

pub(crate) fn protocol_schema() -> &'static Value {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| serde_json::from_str(SCHEMA_JSON).expect("bundled protocol schema"))
}

/// Legacy named schemas for callers that explicitly construct RunSpec.tools.
/// New default catalogs use Harness::available_tools(); stored catalogs remain
/// authoritative, and a model cannot invoke an unadvertised capability.
pub fn builtin_tools() -> Vec<ToolSpec> {
    vec![
        crate::mcp_tools::spec(),
        crate::job_tools::spec(),
        crate::remote_tool::spec(),
        crate::file_tools::search_spec(),
        crate::file_ops::spec(),
        crate::git_tools::spec(),
        ToolSpec {name:"ask".into(),description:"Ask a substantive question and wait for the human reply. Use ordinary messages for nonblocking discoveries and explanations.".into(),input_schema:json!({"type":"object","properties":{"question":{"type":"string"},"choices":{"type":"array","items":{"type":"string"}}},"required":["question"],"additionalProperties":false})},
        crate::job_tools::shell_spec(),
        ToolSpec {name:"read_image".into(),description:"View an image with its original reference; requires a vision-capable model. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string"},"max_dimension":{"type":"integer","minimum":1,"default":1600},"max_bytes":{"type":"integer","minimum":1,"default":2097152}},"required":["path"],"additionalProperties":false})},
        crate::file_tools::read_spec(),
        ToolSpec {name:"write_file".into(),description:"Write UTF-8 text atomically. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"},"expected_sha256":{"type":"string"}},"required":["path","content"],"additionalProperties":false})},
        ToolSpec {name:"edit_file".into(),description:"Replace one unique exact text occurrence. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"},"expected_sha256":{"type":"string"}},"required":["path","old","new"],"additionalProperties":false})},
        ToolSpec {name:"list_files".into(),description:"List directory entries; continue the same path using next_cursor as cursor. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string","default":"."},"max_entries":{"type":"integer","minimum":1},"cursor":{"type":"string"}},"additionalProperties":false})},
    ]
}

fn default_files() -> &'static ToolSpec {
    static FILES: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
    FILES.get_or_init(|| crate::file_ops::spec_for_actions(&[
        "find", "mkdir", "move", "delete", "asset", "upload", "download",
    ]))
}

/// New model catalogs use short names and omit caller-computed write hashes.
/// Existing explicit catalogs retain their schemas; both views reach the same
/// handlers and execution ledger.
pub(crate) fn default_tools() -> Vec<ToolSpec> {
    builtin_tools().into_iter().filter(|tool| !matches!(tool.name.as_str(), "remote_compute" | "read_image")).map(|mut tool| {
        if tool.name == "read_file" {
            return crate::reading::spec();
        }
        if matches!(tool.name.as_str(), "write_file" | "edit_file") {
            tool.input_schema["properties"].as_object_mut()
                .expect("builtin tool properties").remove("expected_sha256");
        }
        if tool.name == "files" {
            return default_files().clone();
        }
        tool.name = match tool.name.as_str() {
            "write_file" => "write",
            "edit_file" => "edit",
            "list_files" => "list",
            "search" => {
                tool.input_schema["properties"]["glob"] = crate::file_tools::glob_pattern();
                tool.input_schema["properties"]["offset"] = crate::file_tools::search_offset();
                tool.description = "Find lines by literal or regex. Continue a page with next_offset. For a clipped line, read its path at byte_offset. Narrow path, glob or pattern if the scan is incomplete.".into();
                "grep"
            }
            name => name,
        }.into();
        tool
    }).chain([crate::file_tools::glob_spec()]).collect()
}

pub(crate) fn model_tools(spec: &RunSpec) -> std::borrow::Cow<'_, [ToolSpec]> {
    let mut tools = std::borrow::Cow::Borrowed(spec.tools.as_slice());
    for (index, tool) in spec.tools.iter().enumerate() {
        if let Some(projected) = project_model_tool(&tool.name, &tool.description, &tool.input_schema, &spec.external_tools) {
            tools.to_mut()[index] = projected;
        }
    }
    tools
}

pub(crate) fn project_model_tool(name: &str, description: &str, input_schema: &Value, external_tools: &[String]) -> Option<ToolSpec> {
    static FILES: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
    static REMOTE: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
    if external_tools.iter().any(|tool| tool == name) { return None; }
    let (full, prepare): (&ToolSpec, fn(&[&str]) -> ToolSpec) = match name {
        "files" => (FILES.get_or_init(crate::file_ops::spec), crate::file_ops::spec_for_actions),
        "remote_compute" => (REMOTE.get_or_init(crate::remote_tool::spec), crate::remote_tool::spec_for_actions),
        _ => return None,
    };
    let current = if name == "files" { default_files() } else { full };
    if description == current.description && input_schema == &current.input_schema {
        return None;
    }
    let actions = input_schema.pointer("/properties/action/enum").and_then(Value::as_array)?
        .iter().map(Value::as_str).collect::<Option<Vec<_>>>()?;
    let available = full.input_schema["properties"]["action"]["enum"].as_array().unwrap();
    if actions.iter().any(|action| !available.iter().any(|value| value.as_str() == Some(action)))
        || available.iter().all(|value| actions.contains(&value.as_str().unwrap()))
    { return None; }
    let selected = prepare(&actions);
    let full_properties = full.input_schema["properties"].as_object().unwrap();
    let selected_properties = selected.input_schema["properties"].as_object().unwrap();
    let removed = full_properties.keys().filter(|field| !selected_properties.contains_key(*field)).collect::<Vec<_>>();
    let mut projected = ToolSpec { name: name.into(), description: description.into(), input_schema: input_schema.clone() };
    let properties = projected.input_schema["properties"].as_object_mut().unwrap();
    properties.retain(|field, _| !removed.contains(&field));
    for (field, definition) in selected_properties {
        let Some(property) = properties.get_mut(field).and_then(Value::as_object_mut) else { continue; };
        if [full, current].iter().any(|source| {
            source.input_schema["properties"].get(field)
                .is_some_and(|original| property.get("description") == original.get("description"))
        }) {
            match definition.get("description") {
                Some(description) => { property.insert("description".into(), description.clone()); }
                None => { property.remove("description"); }
            }
        }
    }
    if let Some(required) = projected.input_schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|field| !field.as_str().is_some_and(|field| removed.iter().any(|removed| removed.as_str() == field)));
    }
    if projected.description == full.description || projected.description == current.description {
        projected.description = selected.description;
    }
    (projected.input_schema != *input_schema || projected.description != description).then_some(projected)
}

/// File and remote operations use the action set saved with this Run.
/// Legacy schemas without an enum leave validation to the builtin handler.
fn offers_action(schema: &Value, action: &str) -> bool {
    schema.pointer("/properties/action/enum").is_none_or(|values| {
        values.as_array().is_some_and(|choices| {
            choices.iter().any(|choice| choice.as_str() == Some(action))
        })
    })
}

/// Resolve built-in aliases only at their consumer. Do not rewrite persisted
/// calls, external tool names, or provider-native replay fields.
pub(crate) fn builtin_name(name: &str) -> &str {
    match name {
        "read" => "read_file",
        "write" => "write_file",
        "edit" => "edit_file",
        "list" => "list_files",
        "image" => "read_image",
        name => name,
    }
}

pub(crate) fn execution_environment_schema()->Value {
    json!({"type":"object","properties":{"id":{"type":"string"},"version":{"type":"string"}},"required":["id","version"],"additionalProperties":false})
}

pub(crate) fn execution_limits_schema()->Value {
    let mut schema = protocol_schema()["$defs"]["ExecutionLimits"].clone();
    schema["description"] = json!("Check supported_limits with job action=backends. Local Unix and SSH accept address_space_bytes and cpu_time_seconds. Omit on local Windows. Containers may support memory_bytes, cpu_cores and pids_limit. The lower cap applies.");
    schema
}

pub(crate) enum ToolProgress {
    Finished(ToolResult),
    Waiting,
    Deferred,
    Suspended {
        reason: &'static str,
        error: Option<ErrorInfo>,
        evidence: Value,
    },
}

pub(crate) struct ToolContext {
    tools: Vec<ToolSpec>,
    allowed_tools: Option<Vec<String>>,
    external_tools: Vec<String>,
    pub(crate) working_directory: String,
    pub(crate) write_scope: Option<WorkspaceWriteScope>,
    pub(crate) execution_target: Option<SessionExecutionTarget>,
}

impl ToolContext {
    fn reader_route(&self, call: &ToolCall) -> (Option<&ToolSpec>, bool) {
        reader_route(&self.tools, &self.external_tools, call)
    }
}

// A combined reader handles paths natively and defers retained references.
// Apply the same distinction when showing its results to the model.
pub(crate) fn reader_route<'a>(
    tools: &'a [ToolSpec], external_tools: &[String], call: &ToolCall,
) -> (Option<&'a ToolSpec>, bool) {
    let external = external_tools.contains(&call.name);
    let reader = tools.iter().find(|tool| call.name == "read" && tool.name == "read"
        && tool.input_schema.pointer("/properties/pages").is_some()
        && tool.input_schema.pointer("/properties/format/enum").is_some()
        && (!external || tool.input_schema.pointer("/properties/ref").is_some()));
    let deferred = external && (reader.is_none() || call.arguments.get("ref").is_some());
    (reader, deferred)
}

impl Harness {
    pub(crate) fn project_execution_tools(&self, spec: &mut RunSpec) {
        let scoped = spec.write_scope.is_some();
        let delegating = matches!(spec.domain.kind, DomainKind::Spirit | DomainKind::ResearchStep);
        if !scoped && !delegating {
            return;
        }
        let executor = &self.inner.executor;
        let backends = std::cell::LazyCell::new(|| executor.scoped_execution_backends().collect::<Vec<_>>());
        spec.tools.retain_mut(|tool| {
            if scoped && matches!(tool.name.as_str(), "shell" | "job") && !spec.external_tools.contains(&tool.name) {
                let commands = !backends.is_empty();
                if tool.name == "job" {
                    if !crate::job_tools::project_scoped(tool, commands) { return false; }
                } else if !commands {
                    return false;
                }
                if commands && !backends.contains(&executor.policy().default_backend.as_str()) {
                    if let Some(field) = tool.input_schema.pointer_mut("/properties/backend_id/description") {
                        *field = json!(format!("For commands in this directory select {} explicitly. Check availability with job backends.", backends.join(" or ")));
                    }
                }
            }
            if delegating && matches!(tool.name.as_str(), "ttcs" | "knowledge") && spec.external_tools.contains(&tool.name) {
                let action = if tool.name == "ttcs" { "submit" } else { "investigate" };
                if offers_action(&tool.input_schema, action) && backends.is_empty() {
                    tool.description.push_str(" Delegated workers cannot launch commands in their assigned directories on these backends.");
                }
            }
            true
        });
    }

    /// Tool dispatch needs its declared capabilities and file scope, not the
    /// complete model history. Missing legacy fields use RunSpec's defaults;
    /// explicit nulls, invalid JSON and wrong types remain read errors.
    pub(crate) fn tool_context(&self, id: &str) -> Result<ToolContext> {
        let row: Option<(Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)> = {
            let connection = self.inner.store.connection.lock().map_err(|_| HarnessError::LockPoisoned)?;
            connection.query_row(
                crate::store::queries::TOOL_CONTEXT,
                [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            ).optional()?
        };
        let (tools, external, directory, write_scope, allowed_tools, execution_target) = row.ok_or_else(|| HarnessError::NotFound(id.into()))?;
        let defaults = RunSpec::default();
        Ok(ToolContext {
            tools: tools.map(|value| serde_json::from_str(&value)).transpose()?.unwrap_or(defaults.tools),
            allowed_tools: allowed_tools.map(|value| serde_json::from_str(&value)).transpose()?.flatten(),
            external_tools: external.map(|value| serde_json::from_str(&value)).transpose()?.unwrap_or(defaults.external_tools),
            working_directory: directory.map(|value| serde_json::from_str(&value)).transpose()?.unwrap_or(defaults.working_directory),
            write_scope: write_scope.map(|value| serde_json::from_str(&value)).transpose()?.flatten(),
            execution_target: execution_target.map(|value| serde_json::from_str(&value)).transpose()?.flatten(),
        })
    }

    pub(crate) async fn process_pending_tools(&self, id: &str) -> Result<bool> {
        dispatch::process(self, id).await
    }

    #[cfg(test)]
    async fn invoke_tool(&self, id: &str, call: &ToolCall) -> Result<ToolProgress> {
        let context = self.blocking_run(id, Self::tool_context).await?;
        self.invoke_with_context(id, call, &context).await
    }

    // Share the Turn's tool definitions and scope. Live stop and execution
    // state are still checked independently for each admitted call.
    async fn invoke_with_context(&self, id: &str, call: &ToolCall, context: &ToolContext) -> Result<ToolProgress> {
        let stopped = self.inner.store.tool_stop_signal(id)?;
        if self.blocking_run(id, Self::control_state).await?.0 != RunStatus::Running {
            let call_id = call.tool_call_id.clone();
            self.blocking_run(id, move |harness, id| harness.inner.store.mutate_state(id,|transaction,_| {
                transaction.execute(crate::store::queries::RETRY_TOOL_WITHOUT_EXECUTION,[&call_id])?;
                Ok(())
            })).await?;
            return Ok(ToolProgress::Waiting);
        }
        if call.arguments.get("_invalid_json_arguments").is_some() {
            return Err(HarnessError::InvalidRequest(
                "tool arguments were not valid JSON; pass one JSON object matching the tool schema (e.g. {} when all fields are optional)".into(),
            ));
        }
        let (reader, defer) = context.reader_route(call);
        let routed = reader.map(|tool| crate::reading::resolve(call, &tool.input_schema)).transpose()?;
        if crate::mcp_tools::service_action(call).is_some() && context.tools.iter().any(|tool|
            tool.name == "extensions" && tool.input_schema.pointer("/properties/server").is_some())
        {
            let action = required_string(&call.arguments, "action")?;
            let declared = context.tools.iter().any(|tool| tool.name == "extensions"
                && tool.input_schema.pointer("/properties/action/enum").is_some()
                && offers_action(&tool.input_schema, action));
            if !declared {
                return Err(HarnessError::InvalidRequest(format!("extensions action {action} is not available for this Run")));
            }
            return self.mcp_tool(id, call, &context.tools).await;
        }
        if defer {
            let call = call.clone();
            self.blocking_run(id, move |harness, id| harness.defer_tool(id, &call, false)).await?;
            return Ok(ToolProgress::Deferred);
        }
        if matches!(call.name.as_str(), "files" | "remote_compute") {
            let action = required_string(&call.arguments, "action")?;
            if !context.tools.iter().any(|tool| {
                tool.name == call.name && offers_action(&tool.input_schema, action)
            }) {
                return Err(HarnessError::InvalidRequest(format!(
                    "{} action {action} is not available for this Run", call.name
                )));
            }
        }
        let directory=crate::scope_paths::directory(&context.working_directory)?;
        let scoped_call=crate::scope_paths::call(&self.inner.executor,&directory,routed.as_ref().unwrap_or(call))?;
        let call=&scoped_call;
        let mut progress=match builtin_name(&call.name) {
            "mcp" => self.mcp_tool(id,call,&context.tools).await,
            "ask" => {
                required_string(&call.arguments, "question")?;
                let call = call.clone();
                self.blocking_run(id, move |harness, id| harness.defer_tool(id, &call, true)).await?;
                Ok(ToolProgress::Deferred)
            }
            "shell" => self.shell_tool(id, call, context.write_scope.clone()).await,
            "glob" | "grep" | "search" => {
                let call_id = call.tool_call_id.clone();
                let limit = self.blocking_run(id, move |owner, id| owner.search_page_bytes(id, &call_id)).await?;
                Ok(ToolProgress::Finished(crate::file_tools::search(self, id, call, stopped, limit).await?))
            }
            "job" => Ok(ToolProgress::Finished(crate::job_tools::invoke(self,id,call).await?)),
            "remote_compute" => Ok(ToolProgress::Finished(crate::remote_tool::invoke(self, id, call).await?)),
            "files" => {
                Ok(ToolProgress::Finished(crate::file_ops::invoke_async(self, id, call, stopped).await?))
            }
            "read_file" | "write_file" | "edit_file" | "list_files" | "read_image" | "git" => {
                let workspace = self.inner.executor.workspace().with_write_scope(context.write_scope.as_ref())
                    .map_err(|error| HarnessError::Execution(error.to_string()))?;
                let executor = self.inner.executor.clone();
                let original_call = call;
                let call = call.clone();
                let result = tokio::task::spawn_blocking(move || {
                    if call.name=="git" {crate::git_tools::invoke(&workspace,&call)} else {crate::file_tools::invoke(&executor, &workspace, &call)}
                })
                .await
                .map_err(|error| HarnessError::Execution(error.to_string()))
                .and_then(|result| result);
                if result.is_err() && matches!(builtin_name(&original_call.name), "write_file" | "edit_file")
                    && crate::file_tools::outcome_unknown(&self.inner.executor, original_call)? {
                    let uncertain = original_call.clone();
                    self.blocking_run(id, move |harness, id| harness.mark_tool_uncertain(id, &uncertain)).await?;
                    Ok(ToolProgress::Suspended {
                        reason: "uncertain_tool", error: result.err().map(|error| error.info()),
                        evidence: json!({"tool_call_id":original_call.tool_call_id}),
                    })
                } else {
                    Ok(ToolProgress::Finished(result?))
                }
            }
            name if name.starts_with("mcp_") => self.mcp_tool(id,call,&context.tools).await,
            _ => Err(HarnessError::InvalidRequest(format!(
                "no installed handler for tool {}",
                call.name
            ))),
        }?;
        if let ToolProgress::Finished(ref mut result)=progress {
            let remote = crate::scope_paths::remote_execution(&self.inner.executor, call)?;
            crate::scope_paths::result(self.inner.executor.workspace().root(),&directory,&call.name,result,remote);
        }
        Ok(progress)
    }

    pub(super) fn commit_tool_result(&self, id: &str, call: &ToolCall, result: &ToolResult) -> Result<()> {
        self.inner.store.append_messages(id, |transaction, snapshot| {
            commit_result(transaction, snapshot, call, result)
        })
    }
}

pub(crate) fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .ok_or_else(|| HarnessError::InvalidRequest(format!("{key} is required")))?
        .as_str()
        .ok_or_else(|| HarnessError::InvalidRequest(format!("{key} must be a string")))
}

pub(crate) fn optional_u64(value: &Value, key: &str, default: u64) -> Result<u64> {
    value
        .get(key)
        .map(|value| {
            value.as_u64().ok_or_else(|| {
                HarnessError::InvalidRequest(format!("{key} must be an unsigned integer"))
            })
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

pub(crate) fn tool_value(call: &ToolCall, value: Value) -> ToolResult {
    ToolResult {
        tool_call_id: call.tool_call_id.clone(),
        content: vec![ContentBlock::Text {
            text: value.to_string(),
        }],
        ..Default::default()
    }
}

fn tool_error(call: &ToolCall, message: &str) -> ToolResult {
    let mut result = tool_value(call, json!({"error":message}));
    result.is_error = true;
    result
}

pub(crate) fn correction_source(message: &Message) -> Option<&str> {
    message.provider_extensions.get("aros")?.get("reconsider_for")?.as_str()
}

// A dialogue reply may arrive several turns late. It can only affect work
// planned before the original Run took in the human input it answers.
pub(crate) fn pending_correction(tx: &aros_storage::Connection, id: &str) -> Result<bool> {
    let mut inputs = tx.prepare(crate::store::queries::PENDING_INPUTS)?;
    let mut pending = std::collections::BTreeSet::new();
    for row in inputs.query_map([id], |row| row.get::<_, String>(0))? {
        let message: Message = serde_json::from_str(&row?)?;
        if correction_source(&message).is_some_and(|source| pending.contains(source)) {
            return Ok(true);
        }
        pending.insert(message.message_id);
    }
    Ok(false)
}

/// Input and tool admission serialize on the same Run. A recovered call can
/// be pending again even though it already ran, so keep its original outcome.
pub(crate) fn reconsider_pending(tx: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    use crate::store::queries::{STARTED_TOOLS_IN_TURN, UNSTARTED_CANDIDATES};
    let id = &snapshot.spec.run_id;
    let pending = tx.prepare(UNSTARTED_CANDIDATES)?
        .query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let turns = pending.iter().map(|(turn, _)| turn).collect::<std::collections::BTreeSet<_>>();
    let mut started = std::collections::BTreeSet::new();
    for turn in turns {
        let mut stmt = tx.prepare(STARTED_TOOLS_IN_TURN)?;
        for row in stmt.query_map(params![id, turn], |row| row.get::<_, String>(0))? {
            let event: RunEvent = serde_json::from_str(&row?)?;
            let call: ToolCall = serde_json::from_value(event.data["tool_call"].clone())?;
            started.insert(call.tool_call_id);
        }
    }
    for (_, body) in pending {
        let call: ToolCall = serde_json::from_str(&body)?;
        if !started.contains(&call.tool_call_id) {
            return_for_reconsideration(tx, snapshot, &call)?;
        }
    }
    Ok(())
}

pub(crate) fn return_for_reconsideration(
    tx: &Transaction<'_>, snapshot: &mut RunSnapshot, call: &ToolCall,
) -> Result<()> {
    let mut result = tool_value(call, json!({
        "executed": false,
        "error": {"code": "input_correction",
            "message": "Not started. Reconsider this action in light of the new human input. Preserve completed work."}
    }));
    result.is_error = true;
    commit_result(tx, snapshot, call, &result)
}

/// One commit path for builtin, human and research-worker results.
pub(crate) fn commit_result(
    transaction: &Transaction<'_>,
    snapshot: &mut RunSnapshot,
    call: &ToolCall,
    result: &ToolResult,
) -> Result<()> {
    commit_result_recorded(transaction, snapshot, call, result, None)
}

pub(crate) fn commit_result_recorded(
    transaction: &Transaction<'_>, snapshot: &mut RunSnapshot, call: &ToolCall,
    result: &ToolResult, reconciliation: Option<&str>,
) -> Result<()> {
    let changed=transaction.execute(crate::store::queries::COMPLETE_TOOL,params![call.tool_call_id,serde_json::to_string(result)?,crate::store::content_index::tool(call, Some(result))?])?;
    if changed == 0 {
        return Ok(());
    }
    let provider = if snapshot.model_index == 0 {
        &snapshot.spec.model.provider
    } else {
        &snapshot.spec.fallback_models[(snapshot.model_index - 1) as usize].provider
    };
    let mut message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: MessageRole::Tool,
        content: result.content.clone(),
        tool_calls: Vec::new(),
        tool_call_id: Some(call.tool_call_id.clone()),
        provider_extensions: crate::model::tool_result_extensions(provider, call, result),
    };
    if reconciliation.is_some() {
        // Preserve the supplied payload for replay. Only the conversation needs
        // the distinction between a later report and a tool observation.
        let outcome = if result.is_error { "failure" } else { "success" };
        message.content.insert(0, ContentBlock::Text {
            text: format!("An unknown tool outcome was later reported as a {outcome}.\n"),
        });
        message.provider_extensions.entry("aros".into()).or_default()["reconciled"] = json!(true);
    }
    snapshot.messages.push(message.clone());
    emit(
        transaction,
        snapshot,
        RunEventKind::ToolCompleted,
        match reconciliation {
            Some(command_id) => json!({"result":result,"reconciliation":{"command_id":command_id}}),
            None => json!({"result":result}),
        },
    )?;
    emit(
        transaction,
        snapshot,
        RunEventKind::MessageAdded,
        json!({"message":message}),
    )?;
    Ok(())
}
