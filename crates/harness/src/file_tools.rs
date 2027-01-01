//! File capabilities share the executor's workspace and run off the async model loop.
use crate::tools::{optional_u64, required_string, tool_value};
use crate::{HarnessError, Result};
use aros_execution::{FileWriteReceipt, LocalExecutor, Workspace};
use aros_protocol::{AssetRef, ContentBlock, ToolCall, ToolResult, ToolSpec};
use serde_json::{json, Value};

#[cfg(test)]
mod tests;

const DEFAULT_READ_BYTES: u64 = 8 * 1024;
const MAX_READ_BYTES: u64 = 32 * 1024;

pub(crate) fn read_spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".into(),
        description: "Read a bounded UTF-8 text page. If truncated is true, continue the same path with offset=next_offset until complete. Paths are relative to the current directory or absolute within the research root.".into(),
        input_schema: json!({"type":"object","properties":{
            "path":{"type":"string"},
            "offset":{"type":"integer","minimum":0,"default":0},
            "max_bytes":{"type":"integer","minimum":1,"default":DEFAULT_READ_BYTES,"maximum":MAX_READ_BYTES,
                "description":"Text bytes per page; larger requests return a capped page with continuation. UTF-8 code points stay intact; budgets below four bytes are raised to four."}
        },"required":["path"],"additionalProperties":false}),
    }
}

pub(crate) fn invoke(executor: &LocalExecutor, workspace: &Workspace, call: &ToolCall) -> Result<ToolResult> {
    let args = &call.arguments;
    let result = match crate::tools::builtin_name(&call.name) {
        "read_file" => {
            let path = required_field(args, "path", &["file_path", "filepath", "filename"], "use exact field path")?;
            if let Some(map) = args.as_object() {
                for key in map.keys() {
                    if !matches!(key.as_str(), "path" | "offset" | "max_bytes" | "limit") {
                        return Err(HarnessError::InvalidRequest(format!(
                            "Unknown read parameter {key}; use max_bytes (bytes, up to {MAX_READ_BYTES}) with offset"
                        )));
                    }
                }
            }
            let offset = optional_u64(args, "offset", 0)?;
            let size = if args.get("limit").is_some() {
                if args.get("max_bytes").is_some() {
                    return Err(HarnessError::InvalidRequest(
                        "Supply one byte count using limit or max_bytes".into(),
                    ));
                }
                "limit"
            } else {
                "max_bytes"
            };
            let limit = optional_u64(args, size, DEFAULT_READ_BYTES)?.min(MAX_READ_BYTES) as usize;
            if limit == 0 {
                return Err(HarnessError::InvalidRequest(format!("{size} must be positive")));
            }
            let chunk = workspace
                .read_text(path, offset, limit)
                .map_err(execution)?;
            tool_value(call, json!({
                "path":chunk.path,"text":chunk.text,"offset":chunk.offset,
                "next_offset":chunk.next_offset,"truncated":chunk.truncated
            }))
        }
        "read_image" => {
            let path = required_string(args, "path")?;
            let dimension = optional_u64(args, "max_dimension", 1600)?.min(4096) as u32;
            let bytes = optional_u64(args, "max_bytes", 2 * 1024 * 1024)?.min(8 * 1024 * 1024) as usize;
            let image = workspace.read_image(path, dimension, bytes).map_err(execution)?;
            let mut result = tool_value(call, json!({"path":image.path,"width":image.width,"height":image.height,"resized":image.resized,"original":asset_view(&image.original)}));
            result.content.push(ContentBlock::Image {source:image.image,detail:None});
            result.assets.push(image.original);
            result
        }
        "write_file" => {
            let path = required_field(args, "path", &["file_path", "filepath", "filename"], "use exact fields path and content")?;
            let content = required_field(args, "content", &["text", "contents", "body"], "use exact fields path and content")?;
            let receipt = executor
                .write_file_in_workspace(
                    workspace,
                    &command_id(call),
                    path,
                    content.as_bytes(),
                    optional_string(args, "expected_sha256")?,
                )
                .map_err(execution)?;
            written(call, receipt)
        }
        "edit_file" => {
            let receipt = executor
                .edit_file_in_workspace(
                    workspace,
                    &command_id(call),
                    required_field(args, "path", &["file_path", "filepath", "filename"], "use exact fields path, old and new")?,
                    required_field(args, "old", &["old_str", "old_string", "target"], "use exact fields path, old and new")?,
                    required_field(args, "new", &["new_str", "new_string", "replacement"], "use exact fields path, old and new")?,
                    optional_string(args, "expected_sha256")?,
                )
                .map_err(execution)?;
            written(call, receipt)
        }
        "list_files" => {
            let path = optional_string(args, "path")?.unwrap_or(".");
            let limit = optional_u64(args, "max_entries", 200)?.min(1_000) as usize;
            let page = match workspace.list_page(path, optional_string(args, "cursor")?, limit) {
                Ok(page) => page,
                Err(error) => return Ok(filesystem_failure(call, path, error)),
            };
            tool_value(call, serde_json::to_value(page)?)
        }
        _ => {
            return Err(HarnessError::InvalidRequest(format!(
                "unknown file capability {}",
                call.name
            )))
        }
    };
    Ok(result)
}

fn command_id(call: &ToolCall) -> String {
    format!("tool-{}", call.tool_call_id)
}

impl crate::Harness {
    /// Recovery reattaches a recorded filesystem outcome; older writes without
    /// a journal and interrupted mutations still require reconciliation.
    pub(crate) fn file_tool_has_result(&self, call: &ToolCall) -> Result<bool> {
        self.inner.executor.file_command_has_result(&command_id(call)).map_err(execution)
    }

    pub(crate) fn collect_file_tool_results(&self, id: &str) -> Result<()> {
        let calls = {
            let connection = self.inner.store.reader()?;
            connection.prepare(crate::store::queries::DISPATCH_TOOLS)?
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for call in calls {
            let call: ToolCall = serde_json::from_str(&call)?;
            if let Some(result) = self.recorded_file_tool_result(id, &call)? {
                self.commit_tool_result(id, &call, &result)?;
            }
        }
        Ok(())
    }

    fn recorded_file_tool_result(&self, id: &str, call: &ToolCall) -> Result<Option<ToolResult>> {
        let name = crate::tools::builtin_name(&call.name);
        let action = call.arguments["action"].as_str();
        if !matches!(name, "write_file" | "edit_file")
            && !(name == "files" && matches!(action, Some("move" | "delete" | "download")))
            && !(name == "remote_compute" && action == Some("download"))
        {
            return Ok(None);
        }
        let Some(outcome) = self.inner.executor.file_command_outcome(&command_id(call)).map_err(execution)? else {
            return Ok(None);
        };
        let mut result = match outcome.result {
            Err(error) => {
                let mut result = tool_value(call, json!({"error":error}));
                result.is_error = true;
                result
            }
            Ok(receipt) if matches!(name, "write_file" | "edit_file") => {
                written(call, serde_json::from_value(receipt)?)
            }
            Ok(receipt) if matches!(action, Some("move" | "delete")) => {
                tool_value(call, crate::file_ops::operation_view(&serde_json::from_value(receipt)?))
            }
            Ok(receipt) => {
                let receipt: FileWriteReceipt = serde_json::from_value(receipt)?;
                let identity = if name == "files" { "backend_id" } else { "target_id" };
                tool_value(
                    call,
                    json!({
                        identity: outcome.request["download"]["backend_id"],
                        "result": crate::remote_tool::download_view(
                            &outcome.request["download"]["path"],
                            &call.arguments["local_path"],
                            &receipt,
                        ),
                    }),
                )
            }
        };
        let directory = self.tool_context(id)?.working_directory;
        crate::scope_paths::result(self.inner.executor.workspace().root(), &directory, &call.name, &mut result, false);
        Ok(Some(result))
    }
}

pub(crate) fn outcome_unknown(executor: &LocalExecutor, call: &ToolCall) -> Result<bool> {
    executor.file_command_pending(&command_id(call)).map_err(execution)
}

fn written(call: &ToolCall, receipt: FileWriteReceipt) -> ToolResult {
    let uri = aros_execution::workspace_uri(&receipt.path);
    let mut result = tool_value(
        call,
        json!({"path":receipt.path,"uri":uri,"size_bytes":receipt.size_bytes}),
    );
    result.assets.push(AssetRef {
        asset_id: format!("file-{}", call.tool_call_id),
        uri,
        media_type: "text/plain; charset=utf-8".into(),
        sha256: Some(receipt.sha256),
        size_bytes: Some(receipt.size_bytes),
    });
    result
}

/// File-tool prose needs a usable location; the complete reference stays in
/// ToolResult.assets or the native image block for storage and transport.
pub(crate) fn asset_view(asset: &AssetRef) -> Value {
    let mut view = json!({"media_type":asset.media_type,"size_bytes":asset.size_bytes});
    if let Some(path) = asset.uri.strip_prefix("workspace:///") {
        view["path"] = json!(percent_encoding::percent_decode_str(path).decode_utf8_lossy());
    } else {
        view["uri"] = json!(asset.uri);
    }
    view
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(error.to_string())
}

pub(crate) fn filesystem_failure(call: &ToolCall, path: &str, error: aros_execution::ExecutionError) -> ToolResult {
    use aros_execution::ExecutionError;
    use std::io::ErrorKind;

    let (code, next_action) = match &error {
        ExecutionError::Io(error) => match error.kind() {
            ErrorKind::NotFound => ("path_not_found", Some("List the parent directory and retry an existing path.")),
            ErrorKind::NotADirectory => ("not_a_directory", Some("Check which path components must be directories.")),
            ErrorKind::PermissionDenied => ("permission_denied", Some("Check filesystem access for this path.")),
            ErrorKind::InvalidInput => ("invalid_input", Some("Correct the supplied tool arguments.")),
            _ => ("filesystem_error", None),
        },
        ExecutionError::InvalidPath(_) => ("invalid_path", Some("Use the intended path in the research workspace.")),
        _ => ("filesystem_error", None),
    };
    let mut value = json!({"error":execution(error).to_string(), "code":code,
        "operation":call.name, "path":path});
    if let Some(next_action) = next_action { value["next_action"] = json!(next_action); }
    let mut result = tool_value(call, value);
    result.is_error = true;
    result
}

fn required_field<'a>(args: &'a Value, key: &str, aliases: &[&str], usage: &str) -> Result<&'a str> {
    if args.get(key).is_none() && aliases.iter().any(|alias| args.get(*alias).is_some()) {
        return Err(HarnessError::InvalidRequest(format!("{key} is required ({usage})")));
    }
    required_string(args, key)
}

fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    value
        .get(key)
        .map(|v| {
            v.as_str()
                .ok_or_else(|| HarnessError::InvalidRequest(format!("{key} must be a string")))
        })
        .transpose()
}


pub(crate) fn glob_pattern() -> Value {
    json!({"type":"string","description":"File pattern relative to path. *.cpp matches at any depth, src/**/*.cpp only under src. Use / between directories."})
}

pub(crate) fn search_offset() -> Value {
    json!({"type":"integer","minimum":0,"maximum":1000,
           "description":"Use next_offset with the same query on unchanged files. Counts matches within max_results."})
}

pub(crate) fn glob_spec() -> ToolSpec {
    ToolSpec {
        name: "glob".into(),
        description: "Find files by path pattern without reading contents. path defaults to the current directory. Narrow path or pattern if incomplete.".into(),
        input_schema: json!({"type":"object","properties":{
            "pattern":glob_pattern(),"path":{"type":"string","default":"."},
            "offset":search_offset(),
            "respect_ignore":{"type":"boolean","default":true},
            "include_hidden":{"type":"boolean","default":false},
            "max_results":{"type":"integer","minimum":1,"default":200,"maximum":1000}
        },"required":["pattern"],"additionalProperties":false}),
    }
}

pub(crate) fn search_spec() -> aros_protocol::ToolSpec {
    aros_protocol::ToolSpec {
        name: "search".into(),
        description: "Search file contents by literal or regex, returning line numbers and byte offsets. path is relative to the current directory or absolute within the research root; glob selects files before content search. Narrow pattern/path/glob if results are incomplete or truncated.".into(),
        input_schema: json!({"type":"object","properties":{
            "pattern":{"type":"string"},"path":{"type":"string","default":"."},
            "regex":{"type":"boolean","default":false},"case_sensitive":{"type":"boolean","default":true},
            "glob":{"type":"string","description":"File glob relative to the user workspace root; basename patterns such as *.py match at any depth."},"respect_ignore":{"type":"boolean","default":true},
            "include_hidden":{"type":"boolean","default":false},
            "max_results":{"type":"integer","minimum":1,"default":200},
            "max_line_bytes":{"type":"integer","minimum":1,"default":4096}
        },"required":["pattern"],"additionalProperties":false}),
    }
}

struct CancelSearch(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelSearch {
    fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::Release); }
}

pub(crate) async fn search(
    harness: &crate::Harness, id: &str, call: &ToolCall,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>, limit: usize,
) -> Result<ToolResult> {
    use std::sync::atomic::Ordering;
    let workspace = harness.inner.executor.workspace().clone();
    let _cancel = CancelSearch(cancelled.clone());
    let signal = cancelled.clone();
    let stopped = move || signal.load(Ordering::Acquire);
    let invalid = |e: serde_json::Error| HarnessError::InvalidRequest(e.to_string());
    let mut args = call.arguments.clone();
    let legacy = call.name == "search";
    let offset = if legacy {
        0
    } else {
        let n = optional_u64(&args, "offset", 0)?;
        if n > 1000 {
            return Err(HarnessError::InvalidRequest("offset exceeds the search limit of 1000".into()));
        }
        if let Some(fields) = args.as_object_mut() {
            fields.remove("offset");
        }
        n as usize
    };
    let mut task = if call.name == "glob" {
        let request = serde_json::from_value(args).map_err(invalid)?;
        tokio::task::spawn_blocking(move || {
            workspace.glob_with_cancel(&request, stopped)
                .map(|found| search_page(json!(found), "entries", offset, false, limit))
        })
    } else {
        let request = serde_json::from_value(args).map_err(invalid)?;
        tokio::task::spawn_blocking(move || {
            if legacy {
                workspace.search_with_cancel(&request, stopped)
            } else {
                workspace.grep_with_cancel(&request, stopped)
            }.map(|found| search_page(json!(found), "matches", offset, legacy, limit))
        })
    };
    let result = tokio::select! {
        result = &mut task => result,
        stopped = harness.wait_for_tool_stop(id) => {
            stopped?;
            cancelled.store(true, Ordering::Release);
            task.await
        }
    };
    match result.map_err(|e| HarnessError::Execution(e.to_string()))? {
        Ok(page) => Ok(tool_value(call, page?)),
        Err(error) => {
            let path = call.arguments["path"].as_str().unwrap_or(".");
            Ok(filesystem_failure(call, path, error))
        }
    }
}

fn search_page(mut result: Value, key: &str, offset: usize, legacy: bool, limit: usize) -> Result<Value> {
    let Value::Array(rows) = result[key].take() else {
        return Err(HarnessError::Execution("Missing search results".into()));
    };
    let total = rows.len();
    if offset > total {
        return Err(HarnessError::InvalidRequest("offset exceeds current matches. Restart the search.".into()));
    }
    // Keep the first failure visible even if many inaccessible paths would
    // otherwise exhaust the page before a single match could be shown.
    if let Some(issues) = result["issues"].as_array_mut() {
        let count = issues.len();
        if count > 1 && serde_json::to_vec(issues)?.len() > limit / 2 {
            issues.truncate(1);
            result["omitted_issues"] = json!(count - 1);
        }
    }
    let mut room = limit.saturating_sub(serde_json::to_vec(&result)?.len() + 32);
    let mut page = Vec::new();
    for mut row in rows.into_iter().skip(offset) {
        let size = serde_json::to_vec(&row)?.len() + 1;
        if size > room {
            if page.is_empty() {
                if let Some(Value::String(text)) = row.get_mut("text") {
                    let mut encoded = serde_json::to_vec(text)?.len();
                    let available = room.saturating_sub(size - encoded);
                    while encoded > available && !text.is_empty() {
                        let mut end = text.len() * available / encoded;
                        while !text.is_char_boundary(end) { end -= 1; }
                        text.truncate(end);
                        encoded = serde_json::to_vec(text)?.len();
                    }
                    row["text_truncated"] = json!(true);
                }
                page.push(row);
            }
            break;
        }
        room -= size;
        page.push(row);
    }
    let next = offset + page.len();
    if next < total {
        result["truncated"] = json!(true);
        if !legacy {
            result["next_offset"] = json!(next);
        }
    }
    result[key] = Value::Array(page);
    Ok(result)
}
