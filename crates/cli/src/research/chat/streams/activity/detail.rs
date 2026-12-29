use super::{field, result_body, Value};
use std::fmt::Write;

const MAX_PREVIEW: usize = 128 * 1024;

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
                if value.is_object() {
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
