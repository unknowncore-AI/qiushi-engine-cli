use super::{field, result_body, Value};
use std::fmt::Write;

const MAX_PREVIEW: usize = 128 * 1024;

pub(super) fn document_request(name: &str, args: &Value) -> bool {
    args.get("ref").is_none()
        && (name == "read"
            || name == "files" && matches!(field(args, "action"), "read_pdf" | "read_document"))
}

pub(super) fn is_document(value: &Value) -> bool {
    value["execution_id"].is_string()
        && value["coverage"].is_object()
        && (value["parser"].is_object() || value["reader"].is_object())
}

pub(super) fn append(out: &mut String, call: &Value, result: &Value, first: &Value) {
    let name = field(call, "name");
    out.push_str("\nArguments\n");
    fields(out, &call["arguments"], "");
    if result.is_null() {
        return;
    }
    out.push_str("\nResult");
    let blocks = result["content"].as_array().map_or(&[][..], Vec::as_slice);
    if blocks.is_empty() {
        out.push_str(" (empty)");
    }
    for (index, block) in blocks.iter().enumerate() {
        if out.len() >= MAX_PREVIEW {
            break;
        }
        out.push('\n');
        match field(block, "type") {
            "text" | "" => {
                let raw = field(block, "text");
                let other;
                let value = if index == 0 {
                    first
                } else {
                    other = result_body(raw);
                    &other
                };
                if document_request(name, &call["arguments"]) && is_document(value) {
                    document(out, value);
                } else if value.is_object() {
                    fields(out, value, name);
                } else {
                    text(out, raw);
                }
            }
            kind => {
                let source = &block["source"];
                let _ = write!(out, "[{kind}] {}", field(source, "media_type"));
                if let Some(size) = source["size_bytes"].as_u64() {
                    let _ = write!(out, " · {size} bytes");
                }
                if let Some(transcript) = block["transcript"].as_str() {
                    out.push('\n');
                    text(out, transcript);
                }
            }
        }
    }
    if out.len() >= MAX_PREVIEW {
        out.push_str("\n… (partial output)");
    }
}

fn text(out: &mut String, s: &str) {
    if s.starts_with("data:") && s.contains(";base64,") {
        out.push_str("[inline media]");
    } else {
        out.push_str(&s[..s.floor_char_boundary(MAX_PREVIEW.saturating_sub(out.len()))]);
    }
}

// Only an explicit inspection shows the saved output. Keep launch arguments
// out of the transcript and distinguish a read failure from a process error.
pub(super) fn execution(out: &mut String, call: &Value, body: &Value, failed: bool) {
    let mut note = |label: &str, value: &Value| {
        if let Some(message) = value
            .as_str()
            .or_else(|| value["message"].as_str())
            .or_else(|| value["code"].as_str())
            .filter(|s| !s.is_empty())
        {
            let _ = write!(out, "\n{label}: ");
            text(out, message);
        }
    };
    // A launch can fail before an execution ID is assigned.
    note("Error", &body["error"]);
    note("Hint", &body["hint"]);
    note("stdout unavailable", &body["output_errors"]["stdout"]);
    note("stderr unavailable", &body["output_errors"]["stderr"]);

    // Keep a failure visible above a long log when the detail opens.
    let streams = if failed {
        ["stderr", "stdout"]
    } else {
        ["stdout", "stderr"]
    };
    match (field(call, "name"), field(&call["arguments"], "action")) {
        ("shell", _) => {
            for stream in streams {
                if let Some(output) = body[stream].as_str().filter(|s| !s.is_empty()) {
                    let _ = write!(out, "\n{stream}\n");
                    text(out, output.trim_end_matches(['\r', '\n']));
                }
                if body[format!("{stream}_truncated")] == true {
                    let _ = write!(out, "\n… (partial output · {stream})");
                }
            }
        }
        ("job", "output") => output_page(out, &body["output"]),
        ("job", "collect") => {
            for stream in streams {
                output_page(out, &body[format!("{stream}_output")]);
            }
        }
        _ => (),
    }
    if out.len() >= MAX_PREVIEW {
        out.push_str("\n… (partial output)");
    }
}

fn output_page(out: &mut String, page: &Value) {
    let Some(content) = page["text"].as_str() else {
        return;
    };
    let _ = write!(out, "\n{}", field(page, "stream"));
    if let (Some(start), Some(end)) = (page["offset"].as_u64(), page["next_offset"].as_u64()) {
        let _ = write!(out, " · bytes [{start}, {end})");
        if page["more_available"] == true {
            let _ = write!(out, " · more at offset {end}");
        }
    }
    if page["capture_truncated"] == true {
        out.push_str(" · capture truncated");
    }
    if page["lossy"] == true {
        out.push_str(" · lossy decoding");
    }
    if content.is_empty() {
        out.push_str(" · empty");
    } else {
        out.push('\n');
        text(out, content.trim_end_matches(['\r', '\n']));
    }
}

fn fields(out: &mut String, value: &Value, name: &str) {
    let Some(object) = value.as_object().filter(|o| !o.is_empty()) else {
        text(out, &value.to_string());
        return;
    };
    let mut first = true;
    for (key, item) in object {
        if out.len() >= MAX_PREVIEW {
            break;
        }
        if matches!(name, "glob" | "grep" | "search")
            && match key.as_str() {
                "incomplete" | "truncated" => item == false,
                "files_failed" | "files_skipped_symlink" | "files_skipped_binary" => item == 0,
                "issues" => item.as_array().is_some_and(Vec::is_empty),
                _ => false,
            }
        {
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        let _ = write!(out, "{key}: ");
        if let Some(rows) = item.as_array().filter(|_| {
            matches!(
                (name, key.as_str()),
                ("grep" | "search", "matches") | ("glob" | "files", "entries")
            )
        }) {
            matches_list(out, rows);
        } else if key == "data_base64" {
            out.push_str("[inline media]");
        } else if let Some(s) = item.as_str() {
            text(out, s);
        } else {
            text(out, &item.to_string());
        }
    }
}

fn document(out: &mut String, value: &Value) {
    let mut show = |label: &str, v: &Value| {
        if out.len() >= MAX_PREVIEW
            || v.is_null()
            || v == ""
            || v.as_array().is_some_and(Vec::is_empty)
        {
            return;
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(label);
        if let Some(s) = v.as_str() {
            text(out, s);
        } else {
            text(out, &v.to_string());
        }
    };
    show("error: ", &value["error"]);
    show("missing: ", &value["missing_dependencies"]);
    show("", &value["title"]);
    show("", &value["text"]);
    for page in value["pages"].as_array().into_iter().flatten() {
        show("Page ", &page["page_number"]);
        show("", &page["text"]);
        show("errors: ", &page["errors"]);
        show("page status: ", &page["status"]);
        show("text status: ", &page["text_status"]);
        show("coverage: ", &page["text_coverage"]);
    }
    show("status: ", &value["status"]);
    show("pages: ", &value["total_pages"]);
    let coverage = &value["coverage"];
    if let (Some(offset), Some(count)) = (
        value["offset"].as_u64(),
        coverage["returned_bytes"].as_u64(),
    ) {
        let end = offset.saturating_add(count);
        show("bytes: ", &Value::String(format!("[{offset}, {end})")));
    } else if value["offset"].as_u64().is_some_and(|offset| offset > 0) {
        show("offset: ", &value["offset"]);
    }
    if value.get("next_page").is_some() {
        show("source_id: ", &value["source_id"]);
    }
    show("next_page: ", &value["next_page"]);
    show("next_cursor: ", &value["next_cursor"]);
    show("next_offset: ", &value["next_offset"]);
    for (key, item) in coverage.as_object().into_iter().flatten() {
        match key.as_str() {
            "characters" | "empty_units" | "extracted_units" | "returned_units"
            | "expected_units" => continue,
            "returned_bytes" if value["offset"].is_u64() => continue,
            "truncated" | "incomplete" if item == false => continue,
            "source_exhausted" | "document_complete" | "representation_complete"
                if item == true =>
            {
                continue
            }
            _ => show(&format!("{key}: "), item),
        }
    }
    for unit in value["units"].as_array().into_iter().flatten() {
        if let (Some(locator), Some(start), Some(end)) = (
            unit["locator"].as_str(),
            unit["source_start"].as_u64(),
            unit["source_end"].as_u64(),
        ) {
            show("", &Value::String(format!("{locator}  [{start}, {end})")));
        } else if unit["locator"].is_string() {
            show("", &unit["locator"]);
        } else {
            show("", unit);
        }
    }
}

fn matches_list(out: &mut String, rows: &[Value]) {
    let _ = write!(out, "{}", rows.len());
    for row in rows {
        if out.len() >= MAX_PREVIEW {
            break;
        }
        out.push('\n');
        let Some(path) = row["path"].as_str() else {
            text(out, &row.to_string());
            continue;
        };
        text(out, path);
        if let Some(line) = row["line_number"].as_u64() {
            let _ = write!(out, ":{line}  ");
            text(out, field(row, "text").trim_end_matches(['\r', '\n']));
            if row["text_truncated"] == true {
                out.push('…');
            }
        } else if let Some(size) = row["size_bytes"].as_u64() {
            let _ = write!(out, "  {size} bytes");
        }
    }
}
