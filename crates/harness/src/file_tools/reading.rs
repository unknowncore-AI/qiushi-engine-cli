//! Resolve a combined read against the Run's saved catalog. Only the dispatch
//! copy changes, so the provider call and stored arguments stay as submitted.
use crate::{HarnessError, Result};
use aros_protocol::{ToolCall, ToolSpec};
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn spec() -> ToolSpec {
    let mut tool = crate::file_ops::spec_for_actions(&["read_pdf", "read_document"]);
    tool.name = "read".into();
    tool.description = "Read a path as UTF-8 text, image, PDF, Office, EPUB or HTML. Continue text with offset=next_offset, documents with cursor=next_cursor, PDF with format=pdf, source_id and start_page=next_page. Image previews require vision.".into();
    let schema = tool.input_schema.as_object_mut().unwrap();
    schema.remove("required");
    let fields = schema["properties"].as_object_mut().unwrap();
    fields.remove("action");
    for property in fields.values_mut() {
        if let Some(object) = property.as_object_mut() {
            object.remove("description");
            object.remove("default");
        }
    }
    fields.insert(
        "format".into(),
        json!({"type":"string","enum":["text","image","pdf","document"],
        "description":"Override path detection. Required to identify a retained source_id."}),
    );
    fields.insert("pages".into(), json!({"type":"string","description":"One PDF page or an inclusive range, e.g. 2-5 (at most 16)."}));
    fields["sheet"]["description"] = json!("Exact XLSX worksheet name. The next cursor retains this selection.");
    fields.insert("limit".into(), json!({"type":"integer","minimum":1,"description":"Page bytes for UTF-8 text (up to 32 KiB), image or extracted document."}));
    fields.insert(
        "max_bytes".into(),
        json!({"type":"integer","minimum":1,"description":"Alias of limit for text and images."}),
    );
    fields.insert(
        "max_dimension".into(),
        json!({"type":"integer","minimum":1,"maximum":4096}),
    );
    tool
}

pub(crate) fn schema<'a>(call: &ToolCall, tools: &'a [ToolSpec]) -> Option<&'a Value> {
    if call.name != "read" {
        return None;
    }
    let definition = tools.iter().find(|tool| tool.name == "read")?;
    let fields = definition.input_schema.get("properties")?;
    fields["format"]["enum"].is_array().then_some(fields)
}

pub(crate) fn external(call: &ToolCall, tools: &[ToolSpec], external: &[String]) -> bool {
    external.contains(&call.name)
        && (call.arguments.get("ref").is_some()
            || !schema(call, tools)
                .is_some_and(|fields| fields.get("path").is_some() && fields.get("ref").is_some()))
}

pub(crate) fn validate_reference(args: &Value, fields: &Value) -> Result<()> {
    if fields.get("ref").is_none() || fields.get("path").is_none() {
        return Ok(());
    }
    if args["ref"].as_object().is_none_or(|v| v.is_empty()) {
        return Err(invalid("read.ref must be a nonempty reference object"));
    }
    for key in args.as_object().unwrap().keys() {
        if !matches!(
            key.as_str(),
            "ref" | "pointer" | "original" | "query" | "offset" | "limit"
        ) || fields.get(key).is_none()
        {
            return Err(invalid(format!("read.ref cannot be combined with {key}")));
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> HarnessError {
    HarnessError::InvalidRequest(message.into())
}

pub(crate) fn path_format(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" | "jpg" | "jpeg" | "webp" => "image",
        "pdf" => "pdf",
        "docx" | "xlsx" | "pptx" | "epub" | "html" | "htm" => "document",
        _ => "text",
    }
}

pub(crate) fn prepare(call: &mut ToolCall, fields: &Value) -> Result<()> {
    let args = call
        .arguments
        .as_object_mut()
        .ok_or_else(|| invalid("read expects an object"))?;
    for key in args.keys() {
        if fields.get(key).is_none()
            || matches!(
                key.as_str(),
                "action" | "ref" | "pointer" | "original" | "query"
            )
        {
            return Err(invalid(format!("Unknown read parameter {key}; use limit (bytes) with offset, pages for PDF, or cursor for documents")));
        }
    }
    if ["path", "source_id", "cursor"]
        .iter()
        .filter(|key| args.contains_key(**key))
        .count()
        != 1
    {
        return Err(invalid(
            "read requires exactly one of path, source_id or cursor",
        ));
    }
    let format = args.remove("format");
    let format = match &format {
        Some(value) => value
            .as_str()
            .ok_or_else(|| invalid("read.format must be a string"))?,
        None if args.contains_key("cursor") => "document",
        None if args.contains_key("pages") => "pdf",
        None if args.contains_key("source_id") => {
            return Err(invalid("Specify format=pdf or document with source_id"))
        }
        None => path_format(
            args["path"]
                .as_str()
                .ok_or_else(|| invalid("path must be a string"))?,
        ),
    };
    if !fields["format"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == format)
    {
        return Err(invalid(format!(
            "read format {format} is not available in this Run"
        )));
    }
    if let Some(sheet) = args.get("sheet") {
        if format != "document" || sheet.as_str().is_none_or(str::is_empty) {
            return Err(invalid("sheet requires a nonempty XLSX worksheet name"));
        }
    }
    match format {
        "pdf" | "document" => {
            if let Some(pages) = args.remove("pages") {
                if format != "pdf"
                    || args.contains_key("start_page")
                    || args.contains_key("page_count")
                {
                    return Err(invalid(
                        "Use pages alone or start_page and page_count for PDF",
                    ));
                }
                let pages = pages
                    .as_str()
                    .ok_or_else(|| invalid("pages must be a page or range such as 2-5"))?;
                let (first, last) = pages.split_once('-').unwrap_or((pages, pages));
                let parse = |s: &str| {
                    s.trim()
                        .parse::<u64>()
                        .map_err(|_| invalid("Invalid PDF page number"))
                };
                let (first, last) = (parse(first)?, parse(last)?);
                if first == 0 || last < first || last - first >= 16 {
                    return Err(invalid(
                        "Select 1 to 16 consecutive PDF pages in ascending order",
                    ));
                }
                args.insert("start_page".into(), json!(first));
                args.insert("page_count".into(), json!(last - first + 1));
            }
            call.name = "files".into();
            args.insert("action".into(), json!(format!("read_{format}")));
        }
        "image" => {
            if let Some(limit) = args.remove("limit") {
                if args.insert("max_bytes".into(), limit).is_some() {
                    return Err(invalid(
                        "Supply one image byte count using limit or max_bytes",
                    ));
                }
            }
            if let Some(key) = args
                .keys()
                .find(|key| !matches!(key.as_str(), "path" | "max_bytes" | "max_dimension"))
            {
                return Err(invalid(format!("Image read does not accept {key}")));
            }
            call.name = "image".into();
        }
        "text" => (),
        _ => return Err(invalid("Unknown read format")),
    }
    Ok(())
}
