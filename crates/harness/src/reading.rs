//! New Runs advertise one reader. Resolve the target only at execution so
//! provider messages, stored calls and retained observations keep their IDs.
use crate::{file_ops, tools::required_string, HarnessError, Result};
use aros_protocol::{ToolCall, ToolSpec};
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn spec() -> ToolSpec {
    let mut tool = file_ops::spec_for_actions(&["read_pdf", "read_document"]);
    tool.name = "read".into();
    tool.description = "Read text, images, PDF, Office, EPUB or HTML by path. Resume text at offset=next_offset, documents with cursor=next_cursor, PDF with source_id and start_page=next_page. Images need vision.".into();
    let fields = tool.input_schema["properties"].as_object_mut().unwrap();
    fields.remove("action");
    for value in fields.values_mut() {
        if let Some(field) = value.as_object_mut() {
            field.remove("description");
            field.remove("default");
        }
    }
    fields.insert("format".into(),json!({"type":"string","enum":["text","image","pdf","document"],"description":"Override file type or identify a retained source_id."}));
    fields.get_mut("sheet").unwrap()["description"] =
        json!("Exact XLSX worksheet name. The next cursor retains this selection.");
    fields.insert("pages".into(),json!({"type":"string","description":"PDF page or inclusive range, e.g. 3-8 (up to 16 pages)."}));
    fields.insert(
        "max_dimension".into(),
        json!({"type":"integer","minimum":1,"maximum":4096}),
    );
    fields.insert(
        "max_bytes".into(),
        json!({"type":"integer","minimum":1,"description":"Alias for limit on text and images."}),
    );
    fields.insert("limit".into(), json!({"type":"integer","minimum":1,"description":"Bytes of text (32 KiB max), image or extracted document content."}));
    fields.insert("offset".into(),json!({"type":"integer","minimum":0,"description":"Byte position in text or extracted documents."}));
    tool.input_schema
        .as_object_mut()
        .unwrap()
        .remove("required");
    tool
}

fn invalid(message: &str) -> HarnessError {
    HarnessError::InvalidRequest(message.into())
}

fn pages(value: &Value) -> Result<(u64, u64)> {
    let parse = |s: &str| {
        s.trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("pages must be a PDF page or range starting at 1 or later"))
    };
    let text = value
        .as_str()
        .ok_or_else(|| invalid("Use pages=\"3-8\" or start_page and page_count"))?;
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    let first = parse(first)?;
    let last = parse(last)?;
    if last < first || last - first >= 16 {
        return Err(invalid(
            "Select 1 to 16 consecutive PDF pages in ascending order",
        ));
    }
    Ok((first, last - first + 1))
}

pub(crate) fn detect(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => "pdf",
        "docx" | "pptx" | "xlsx" | "epub" | "htm" | "html" => "document",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tiff" | "tif" => "image",
        _ => "text",
    }
}

pub(crate) fn resolve(call: &ToolCall, schema: &Value) -> Result<ToolCall> {
    let fields = &schema["properties"];
    let mut routed = call.clone();
    let args = routed
        .arguments
        .as_object_mut()
        .ok_or_else(|| invalid("read needs an object"))?;
    for key in args.keys() {
        if fields.get(key).is_none() {
            return Err(invalid(&format!(
                "Unknown read parameter {key}; use limit (bytes, up to 32768) with offset, pages for PDF, or cursor for documents"
            )));
        }
    }
    let targets = ["path", "cursor", "source_id", "ref"];
    if targets
        .iter()
        .filter(|key| args.contains_key(**key))
        .count()
        != 1
    {
        let available = targets
            .into_iter()
            .filter(|key| fields.get(*key).is_some())
            .collect::<Vec<_>>();
        return Err(invalid(&format!(
            "Use exactly one of {} for read",
            available.join(", ")
        )));
    }
    if let Some(reference) = args.get("ref") {
        if reference.as_object().is_none_or(|value| value.is_empty())
            || args.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "ref" | "offset" | "limit" | "pointer" | "original" | "query"
                )
            })
        {
            return Err(invalid(
                "Use a retained ref object with only its source paging options",
            ));
        }
        return Ok(routed);
    }
    if args.contains_key("pointer") || args.contains_key("original") {
        return Err(invalid("Use pointer or original only with a retained ref"));
    }
    if args.contains_key("query") {
        return Err(invalid("Use query with a retained native observation ref"));
    }
    let format = if let Some(format) = args.remove("format") {
        format
            .as_str()
            .ok_or_else(|| invalid("format must be a string"))?
            .to_owned()
    } else if args.contains_key("path") {
        detect(required_string(&call.arguments, "path")?).into()
    } else if args.contains_key("cursor") || args.contains_key("sheet") {
        "document".into()
    } else if args.contains_key("pages")
        || args.contains_key("start_page")
        || args.contains_key("page_count")
    {
        "pdf".into()
    } else {
        return Err(invalid("Specify format=pdf or document with source_id"));
    };
    if !fields["format"]["enum"]
        .as_array()
        .is_some_and(|choices| choices.iter().any(|v| v == &format))
    {
        return Err(invalid("Choose an available read format"));
    }
    if args.get("sheet").is_some_and(|sheet| format != "document" || sheet.as_str().is_none_or(str::is_empty)) {
        return Err(invalid("Use sheet with the exact name of an XLSX worksheet"));
    }
    match format.as_str() {
        "text" | "image" => {
            if let Some(limit) = args.remove("limit") {
                if args.contains_key("max_bytes") || limit.as_u64().is_none_or(|n| n == 0) {
                    return Err(invalid(
                        "Supply one positive byte limit using limit or max_bytes",
                    ));
                }
                args.insert("max_bytes".into(), limit);
            }
            let option = if format == "text" {
                "offset"
            } else {
                "max_dimension"
            };
            if args
                .keys()
                .any(|key| key != "path" && key != "max_bytes" && key != option)
            {
                return Err(invalid(&format!(
                    "Use path, {option} and limit for {format}"
                )));
            }
            if format == "image" {
                routed.name = "image".into();
            }
        }
        "pdf" | "document" => {
            if let Some(value) = args.remove("pages") {
                if format != "pdf"
                    || args.contains_key("start_page")
                    || args.contains_key("page_count")
                {
                    return Err(invalid(
                        "Use pages only for PDF, instead of start_page and page_count",
                    ));
                }
                let (page, count) = pages(&value)?;
                args.insert("start_page".into(), json!(page));
                args.insert("page_count".into(), json!(count));
            }
            routed.name = "files".into();
            args.insert("action".into(), json!(format!("read_{format}")));
        }
        _ => return Err(invalid("Unsupported read format")),
    }
    Ok(routed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(arguments: Value) -> ToolCall {
        ToolCall {
            name: "read".into(),
            tool_call_id: "unique".into(),
            provider_call_id: Some("remote".into()),
            arguments,
        }
    }

    #[test]
    fn routes_media_and_continuations_without_changing_the_original_call() {
        let schema = spec().input_schema;
        for (args, handler) in [
            (json!({"path":"硅片.PNG"}), "image"),
            (json!({"path":"plot","format":"image"}), "image"),
            (json!({"path":"note.txt","offset":20}), "read"),
            (json!({"path":"sample.docx"}), "files"),
            (json!({"cursor":"original"}), "files"),
            (json!({"source_id":"fixed","start_page":7}), "files"),
        ] {
            let call = request(args.clone());
            let routed = resolve(&call, &schema).unwrap();
            assert_eq!(routed.name, handler);
            assert_eq!(routed.tool_call_id, call.tool_call_id);
            assert_eq!(routed.provider_call_id, call.provider_call_id);
            assert_eq!(call.arguments, args);
        }
        let call = request(json!({"path":"figure.PDF","pages":"3-8"}));
        assert_eq!(
            resolve(&call, &schema).unwrap().arguments,
            json!({"action":"read_pdf","path":"figure.PDF","start_page":3,"page_count":6})
        );
    }

    #[test]
    fn file_limits_keep_the_original_call_and_the_native_byte_unit() {
        let schema = spec().input_schema;
        for path in ["briefing/diffraction.csv", "sample.png"] {
            let original = request(json!({"path":path,"limit":20}));
            let bytes = request(json!({"path":path,"max_bytes":20}));
            assert_eq!(
                resolve(&original, &schema).unwrap(),
                resolve(&bytes, &schema).unwrap()
            );
            assert_eq!(original.arguments["limit"], 20);
        }
        let sheet = request(json!({"path":"results.xlsx","limit":256,"sheet":"Data"}));
        assert_eq!(resolve(&sheet, &schema).unwrap().arguments["limit"], 256);
    }

    #[test]
    fn requires_one_available_target_and_rejects_ambiguous_arguments() {
        let mut schema = spec().input_schema;
        let retained = request(json!({"ref":{"kind":"native_observation"}}));
        assert!(resolve(&retained, &schema).is_err());
        let missing = request(json!({}));
        let error = resolve(&missing, &schema).unwrap_err().to_string();
        assert!(error.contains("path, cursor, source_id") && !error.contains("ref"));
        schema["properties"]["ref"] = json!({"type":"object"});
        assert_eq!(resolve(&retained, &schema).unwrap(), retained);
        let locate = request(json!({"ref":{"kind":"native_observation"}, "query":"λ", "offset":3}));
        assert!(resolve(&locate, &schema).is_err());
        schema["properties"]["query"] = json!({"type":"string"});
        assert_eq!(resolve(&locate, &schema).unwrap(), locate);
        let ambiguous = request(json!({"path":"one","ref":{}}));
        assert!(resolve(&ambiguous, &schema)
            .unwrap_err()
            .to_string()
            .contains("path, cursor, source_id, ref"));
        for args in [
            json!({"path":"spectrum.pdf","query":"λ"}),
            json!({"path":"notes","limit":0}),
            json!({"path":"notes","limit":20,"max_bytes":25}),
            json!({"cursor":"old","path":"live"}),
            json!({"path":"data","action":"delete"}),
            json!({"ref":{},"format":"text"}),
            json!({"path":"fig.pdf","pages":"0"}),
            json!({"path":"fig.pdf","pages":"8-3"}),
            json!({"path":"fig.pdf","pages":"2-18"}),
            json!({"path":"fig.pdf","pages":"3","start_page":5}),
            json!({"path":"fig.png","offset":1024}),
            json!({"path":"report.docx","pages":"3"}),
        ] {
            assert!(resolve(&request(args.clone()), &schema).is_err(), "{args}");
        }
        let max_chars = resolve(&request(json!({"path":"notes.md","max_chars":1200})), &schema)
            .unwrap_err()
            .to_string();
        assert!(max_chars.contains("Unknown read parameter max_chars") && max_chars.contains("limit"));
    }
}
