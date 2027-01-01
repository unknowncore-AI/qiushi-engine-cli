//! A display cursor counts UTF-8 bytes in the saved Arguments and Result view.
//! Stop the encoder after one byte of lookahead, including inside a large field.
use aros_harness::{HarnessError, Result};
use aros_protocol::{ContentBlock, RunToolRecord};
use serde::Serialize;
use serde_json::Value;
use std::io::{self, Write};

const LIMIT: usize = 32 * 1024;
const PREVIEW: usize = 128 * 1024;
const STRUCTURED: usize = 512 * 1024;

// Only the terminal's summary opts in to this view. Never expose a
// shortened record as the original I/O to a client or a model.
#[derive(Serialize)]
pub(super) struct Summary {
    record: RunToolRecord,
    partial: bool,
}

pub(super) fn summary(mut record: RunToolRecord) -> Summary {
    let mut partial = false;
    // A file write is identified by the destination and its receipt.
    if matches!(record.call.name.as_str(), "write" | "write_file") {
        if let Some(fields) = record.call.arguments.as_object_mut() {
            partial = fields.remove("content").is_some();
        }
    }
    // Keep every structured response the CLI parses (up to 512 KiB).
    // Longer text can only contribute to its 128 KiB plain text preview.
    if let Some(result) = &mut record.result {
        for block in &mut result.content {
            if let ContentBlock::Text { text } = block {
                if text.len() > STRUCTURED {
                    text.truncate(text.floor_char_boundary(PREVIEW));
                    // A JSON prefix must never be parsed as a complete result.
                    text.push_str("\n…");
                    partial = true;
                }
            }
        }
    }
    Summary { record, partial }
}

// A JSON string can end mid-scalar or mid-escape at any byte boundary.
// Canonical serde_json emits at most six bytes for a single control code.
// Decode a complete prefix only, expanding the read for escape-heavy text.
fn prefix(
    encoded_len: usize,
    fetch: &dyn Fn(usize, usize) -> Result<Vec<u8>>,
) -> Result<Option<String>> {
    let mut bytes = vec![b'"'];
    let mut target = PREVIEW + 8;
    loop {
        let start = bytes.len() - 1;
        let end = target.min(encoded_len);
        bytes.extend(fetch(start, end - start)?);
        // If the final character was cut, retry from its first byte on
        // the next fetch. No earlier byte needs to be fetched again.
        for _ in 0..=5 {
            bytes.push(b'"');
            let decoded = serde_json::from_slice::<String>(&bytes);
            bytes.pop();
            if let Ok(mut text) = decoded {
                if text.len() >= PREVIEW {
                    text.truncate(text.floor_char_boundary(PREVIEW));
                    text.push_str("\n…");
                    return Ok(Some(text));
                }
                break;
            }
            bytes.pop();
        }
        if end == encoded_len || end >= 6 * PREVIEW + 8 {
            return Ok(None);
        }
        target = (target * 2).min(6 * PREVIEW + 8);
    }
}

pub(super) fn text_summary(
    mut record: RunToolRecord,
    size: usize,
    encoded_len: usize,
    fetch: &dyn Fn(usize, usize) -> Result<Vec<u8>>,
) -> Result<Option<Summary>> {
    if size <= STRUCTURED {
        return Ok(None);
    }
    let Some(text) = prefix(encoded_len, fetch)? else {
        return Ok(None);
    };
    let Some(result) = record.result.as_mut() else {
        return Ok(None);
    };
    result.content[0] = ContentBlock::Text { text };
    let mut preview = summary(record);
    preview.partial = true;
    Ok(Some(preview))
}

struct Window {
    skip: usize,
    bytes: Vec<u8>,
}

impl Write for Window {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let skipped = self.skip.min(buf.len());
        self.skip -= skipped;
        let count = (buf.len() - skipped).min(LIMIT + 1 - self.bytes.len());
        self.bytes.extend_from_slice(&buf[skipped..skipped + count]);
        Ok(skipped + count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(out: &mut Window, record: &RunToolRecord) -> Result<()> {
    out.write_all(b"Arguments\n")?;
    serde_json::to_writer_pretty(&mut *out, &record.call.arguments)?;
    out.write_all(b"\n\nResult\n")?;
    serde_json::to_writer_pretty(out, &record.result)?;
    Ok(())
}

// Both readers use the shortest round-tripping digits. For decimal
// exponents -9 through -5 Python uses e-09 through e-05 where serde_json
// writes e-9 through e-6 or a fixed decimal. Keep Python's original offsets.
fn needs_python_number(value: &Value) -> bool {
    match value {
        Value::Number(n) => {
            n.is_f64() && n.as_f64().is_some_and(|x| (1e-9..1e-4).contains(&x.abs()))
        }
        Value::Array(items) => items.iter().any(needs_python_number),
        Value::Object(fields) => fields.values().any(needs_python_number),
        _ => false,
    }
}

#[derive(Serialize)]
pub(super) struct Page<'a> {
    name: &'a str,
    status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
    working_directory: &'a str,
    text: String,
    next_offset: Option<usize>,
}

fn needs_python_format(record: &RunToolRecord) -> bool {
    needs_python_number(&record.call.arguments)
        || record.result.iter().flat_map(|r| &r.content).any(
            |block| matches!(block, ContentBlock::Native { data, .. } if needs_python_number(data)),
        )
}

pub(super) fn read(record: &RunToolRecord, offset: usize) -> Result<Option<Page<'_>>> {
    if needs_python_format(record) {
        return Ok(None);
    }
    let mut out = Window {
        skip: offset,
        bytes: Vec::new(),
    };
    let encoded = encode(&mut out, record);
    finish(record, offset, out, encoded)
}

// Pretty JSON changes indentation, but the bytes *inside* the encoded
// string are identical. Splice only the visible interval between the two
// halves of the empty-result rendering, even for deep cursors.
pub(super) fn read_text<'a>(
    record: &'a RunToolRecord,
    offset: usize,
    encoded_len: usize,
    fetch: &dyn Fn(usize, usize) -> Result<Vec<u8>>,
) -> Result<Option<Page<'a>>> {
    if needs_python_number(&record.call.arguments) {
        return Ok(None);
    }
    let result = serde_json::to_string_pretty(&record.result)?;
    let Some(start) = result.find("\"text\": \"\"") else {
        return Ok(None);
    };
    let (prefix, suffix) = result.split_at(start + "\"text\": \"".len());
    let mut out = Window {
        skip: offset,
        bytes: Vec::new(),
    };
    let encoded = (|| -> Result<()> {
        out.write_all(b"Arguments\n")?;
        serde_json::to_writer_pretty(&mut out, &record.call.arguments)?;
        out.write_all(b"\n\nResult\n")?;
        out.write_all(prefix.as_bytes())?;
        let from = out.skip.min(encoded_len);
        out.skip -= from;
        let count = (encoded_len - from).min(LIMIT + 1 - out.bytes.len());
        if count != 0 {
            out.bytes.extend(fetch(from, count)?);
        }
        out.write_all(suffix.as_bytes())?;
        Ok(())
    })();
    finish(record, offset, out, encoded)
}

// Agent source cursors count Unicode characters in compact, key-sorted
// JSON. Keep these distinct from terminal offsets in pretty-printed JSON.
fn source_body(record: &RunToolRecord) -> Value {
    let mut body = serde_json::json!({
        "name": record.call.name, "arguments": record.call.arguments, "result": record.result,
    });
    body.sort_all_objects();
    body
}

fn source_response(
    record: &RunToolRecord,
    offset: usize,
    end: usize,
    total: usize,
    text: String,
) -> Value {
    serde_json::json!({
        "name": record.call.name, "working_directory": record.working_directory,
        "source_page": {"text": text, "total_characters": total, "offset": offset,
                        "next_offset": (end < total).then_some(end)}
    })
}

// Legacy and mixed results have no byte index. Count the entire sorted
// rendering for the caller's cursor, but retain only its requested page.
struct SourceWindow {
    offset: usize,
    end: usize,
    total: usize,
    text: String,
}

impl std::fmt::Write for SourceWindow {
    fn write_str(&mut self, part: &str) -> std::fmt::Result {
        let start = self.total;
        let ascii = part.is_ascii();
        self.total += if ascii {
            part.len()
        } else {
            part.chars().count()
        };
        if self.total > self.offset && start < self.end {
            let skip = self.offset.saturating_sub(start);
            let stop = self.end.min(self.total) - start;
            if ascii {
                self.text.push_str(&part[skip..stop]);
            } else {
                self.text.extend(part.chars().skip(skip).take(stop - skip));
            }
        }
        Ok(())
    }
}

pub(super) fn source_record(record: &RunToolRecord, offset: usize, limit: usize) -> Option<Value> {
    use std::fmt::Write;
    if needs_python_format(record) {
        return None;
    }
    let end = offset.saturating_add(limit);
    let mut page = SourceWindow {
        offset,
        end,
        total: 0,
        text: String::new(),
    };
    write!(page, "{}", source_body(record)).ok()?;
    Some(source_response(record, offset, end, page.total, page.text))
}

pub(super) fn source_page(
    record: &RunToolRecord,
    offset: usize,
    limit: usize,
    encoded: usize,
    stops: &[(usize, usize)],
    fetch: &dyn Fn(usize, usize) -> Result<Vec<u8>>,
) -> Result<Option<Value>> {
    if needs_python_number(&record.call.arguments) {
        return Ok(None);
    }
    let body = source_body(record).to_string();
    // Arguments come before the result. Only the latter contains our placeholder.
    let marker = r#""text":"""#;
    let Some(index) = body.rfind(marker) else {
        return Ok(None);
    };
    let (prefix, suffix) = body.split_at(index + marker.len() - 1);
    let header = prefix.chars().count();
    let (chars, bytes) = stops.last().copied().unwrap_or((encoded, encoded));
    if bytes != encoded {
        return Ok(None);
    }
    let total = header + chars + suffix.chars().count();
    let end = offset.saturating_add(limit).min(total);
    let mut text = String::new();
    if offset < header {
        text.extend(prefix.chars().skip(offset).take(limit));
    }
    let from = offset.saturating_sub(header);
    let to = end.saturating_sub(header).min(chars);
    if from < to {
        let (start, byte_start, byte_end) = if stops.is_empty() {
            (from, from, to)
        } else {
            let n = stops.partition_point(|&(pos, _)| pos <= from);
            let (start, first) = if n == 0 { (0, 0) } else { stops[n - 1] };
            (
                start,
                first,
                stops[stops.partition_point(|&(pos, _)| pos < to)].1,
            )
        };
        let part = fetch(byte_start, byte_end - byte_start)?;
        let Ok(chunk) = std::str::from_utf8(&part) else {
            return Ok(None);
        };
        text.extend(chunk.chars().skip(from - start).take(to - from));
    }
    if end > header + chars {
        text.extend(
            suffix
                .chars()
                .skip(from.saturating_sub(chars))
                .take(end.saturating_sub(offset.max(header + chars))),
        );
    }
    Ok(Some(source_response(record, offset, end, total, text)))
}

fn finish(
    record: &RunToolRecord,
    offset: usize,
    mut out: Window,
    encoded: Result<()>,
) -> Result<Option<Page<'_>>> {
    let more = out.bytes.len() > LIMIT;
    if !more {
        encoded?;
    } else {
        // A full window makes write_all stop. The lookahead byte can be
        // the middle of a code point, so back up to its leading byte.
        let mut end = LIMIT;
        while end > 0 && out.bytes[end] & 0xc0 == 0x80 {
            end -= 1;
        }
        out.bytes.truncate(end);
    }
    let invalid = || HarnessError::InvalidRequest("Use the next offset from a tool page".into());
    if out.bytes.is_empty() {
        return Err(invalid());
    }
    let text = String::from_utf8(out.bytes).map_err(|_| invalid())?;
    Ok(Some(Page {
        name: &record.call.name,
        status: &record.status,
        is_error: record.result.as_ref().map(|result| result.is_error),
        working_directory: &record.working_directory,
        next_offset: more.then_some(offset + text.len()),
        text,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_protocol::ToolResult;
    use serde_json::json;

    #[test]
    fn summaries_drop_file_bodies_and_keep_complete_small_structured_results() {
        let mut record = RunToolRecord::default();
        record.call.name = "write".into();
        record.call.arguments = json!({"path":"测量.csv","content":"abc".repeat(400000)});
        let mut result = ToolResult {
            is_error: true,
            ..Default::default()
        };
        let small = format!(r#"{{"error":"{}"}}"#, "a".repeat(200000));
        result.content.push(ContentBlock::Text {
            text: small.clone(),
        });
        record.result = Some(result);
        let saved = summary(record.clone());
        assert!(saved.partial);
        assert_eq!(saved.record.call.arguments, json!({"path":"测量.csv"}));
        assert_eq!(saved.record.result, record.result);
        assert!(record.call.arguments["content"].is_string());

        record.call.name = "read".into();
        record.call.arguments = json!({"path":"测量.csv"});
        assert!(!summary(record.clone()).partial);
        let long = format!("λ{}end", "测量🔭".repeat(90000));
        record.result.as_mut().unwrap().content[0] = ContentBlock::Text { text: long.clone() };
        let preview = summary(record.clone());
        assert!(preview.partial);
        let result = preview.record.result.unwrap();
        assert!(result.is_error);
        let ContentBlock::Text { text } = &result.content[0] else {
            panic!()
        };
        assert!(text.len() <= 128 * 1024 + "\n…".len());
        assert!(long.starts_with(text.strip_suffix("\n…").unwrap()));
        let mut offset = 0;
        let mut joined = String::new();
        loop {
            let page = read(&record, offset).unwrap().unwrap();
            assert_eq!(page.is_error, Some(true));
            joined.push_str(&page.text);
            let Some(next) = page.next_offset else { break };
            offset = next;
        }
        assert!(joined.contains(&long));
    }

    #[test]
    fn windows_join_to_the_complete_rendering_even_inside_a_string() {
        let mut record = RunToolRecord::default();
        record.call.arguments = json!({"from": "λ\t\"\\\n🔭".repeat(9000), "list":[null,1,{},[]]});
        record.result = Some(ToolResult {
            content: vec![ContentBlock::Text {
                text: "测试🔬".repeat(11000),
            }],
            ..ToolResult::default()
        });
        let expected = format!(
            "Arguments\n{}\n\nResult\n{}",
            serde_json::to_string_pretty(&record.call.arguments).unwrap(),
            serde_json::to_string_pretty(&record.result).unwrap()
        );
        let mut all = String::new();
        loop {
            let page = read(&record, all.len()).unwrap().unwrap();
            assert!((1..=LIMIT).contains(&page.text.len()));
            all.push_str(&page.text);
            if page.next_offset.is_none() {
                break;
            }
            assert_eq!(page.next_offset, Some(all.len()));
        }
        assert_eq!(all, expected);
        assert!(read(&record, expected.find('λ').unwrap() + 1).is_err());
        assert!(read(&record, expected.len()).is_err());
    }

    #[test]
    fn partial_previews_never_split_unicode_or_escapes() {
        for pattern in ["λ、光谱🔭", "\\\n\\\t\"", "\0", "x"] {
            let text = pattern.repeat(STRUCTURED / pattern.len() + 1);
            let json = serde_json::to_vec(&text).unwrap();
            let body = &json[1..json.len() - 1];
            let actual = prefix(body.len(), &|start, count| {
                assert!(start + count < body.len());
                Ok(body[start..start + count].to_vec())
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                actual,
                format!("{}\n…", &text[..text.floor_char_boundary(PREVIEW)])
            );
        }
    }

    #[test]
    fn text_windows_only_fetch_the_visible_bytes() {
        let text = "Δλ🔬\\\n\t\"\0".repeat(26000);
        let json = serde_json::to_vec(&text).unwrap();
        let body = &json[1..json.len() - 1];
        let mut record = RunToolRecord::default();
        record.call.arguments = json!({"text":"", "path":"Δ.csv"});
        record.result = Some(ToolResult {
            content: vec![ContentBlock::Text { text: text.clone() }],
            ..ToolResult::default()
        });
        let mut empty = record.clone();
        empty.result.as_mut().unwrap().content[0] = ContentBlock::Text {
            text: String::new(),
        };
        let mut offset = 0;
        loop {
            let page = read_text(&empty, offset, body.len(), &|i, n| {
                assert!(n <= LIMIT + 1);
                Ok(body[i..i + n].to_vec())
            })
            .unwrap()
            .unwrap();
            let original = read(&record, offset).unwrap().unwrap();
            assert_eq!(page.text, original.text);
            assert_eq!(page.next_offset, original.next_offset);
            let Some(next) = page.next_offset else { break };
            offset = next;
        }
    }

    #[test]
    fn agent_windows_preserve_sorted_json_and_character_offsets() {
        let mut record = RunToolRecord::default();
        record.call.name = "read".into();
        record.call.arguments = json!({"text":"","path":"λ.csv"});
        record.result = Some(ToolResult {
            content: vec![ContentBlock::Text {
                text: String::new(),
            }],
            ..ToolResult::default()
        });
        let encoded = r#"测🔬\n\""#.repeat(15000);
        let stops: Vec<_> = (1..=5)
            .map(|i| (18000 * i, encoded.len() / 5 * i))
            .collect();
        let mut original =
            json!({"name": "read", "arguments": record.call.arguments, "result": record.result});
        original.sort_all_objects();
        original["result"]["content"][0]["text"] = json!("测🔬\n\"".repeat(15000));
        let expected = original.to_string();
        let mut offset = 0;
        let mut joined = String::new();
        loop {
            let page = source_page(&record, offset, 8192, encoded.len(), &stops, &|i, n| {
                assert!(n <= encoded.len() * 2 / 5);
                Ok(encoded.as_bytes()[i..i + n].to_vec())
            })
            .unwrap()
            .unwrap();
            let source = &page["source_page"];
            assert_eq!(source["total_characters"], expected.chars().count());
            joined.push_str(source["text"].as_str().unwrap());
            let Some(next) = source["next_offset"].as_u64() else {
                break;
            };
            offset = next as usize;
        }
        assert_eq!(joined, expected);
    }

    #[test]
    fn mixed_source_pages_keep_original_assets_and_unicode_offsets() {
        let mut record = RunToolRecord::default();
        record.call.name = "read".into();
        record.call.arguments = json!({"path":"α","offset":0});
        record.result = Some(
            serde_json::from_value(json!({
                "tool_call_id":"tool",
                "content":[{"type":"text","text":"λ🧪\n\0"},
                           {"type":"native","provider":"table","data":{"z":1,"a":false}}],
                "assets":[{"uri":"a/测","asset_id":"a","media_type":"text/plain"}]
            }))
            .unwrap(),
        );
        let expected = concat!(
            r#"{"arguments":{"offset":0,"path":"α"},"name":"read","result":{"assets":["#,
            r#"{"asset_id":"a","media_type":"text/plain","uri":"a/测"}],"content":["#,
            r#"{"text":"λ🧪\n\u0000","type":"text"},"#,
            r#"{"data":{"a":false,"z":1},"provider":"table","type":"native"}],"#,
            r#""is_error":false,"tool_call_id":"tool"}}"#,
        );
        let total = expected.chars().count();
        for offset in (0..=total).step_by(7).chain([total, total + 1]) {
            let response = source_record(&record, offset, 7).unwrap();
            let page = &response["source_page"];
            assert_eq!(
                page["text"],
                expected.chars().skip(offset).take(7).collect::<String>()
            );
            assert_eq!(page["total_characters"], total);
            assert_eq!(
                page["next_offset"],
                json!((offset + 7 < total).then_some(offset + 7))
            );
        }
    }

    #[test]
    fn numeric_pages_retain_the_saved_python_spelling() {
        let mut record = RunToolRecord::default();
        record.call.arguments = json!([-0.0, 0.0001, -1e-10, 1e16, 5e-324]);
        let expected = "[-0.0,0.0001,-1e-10,1e+16,5e-324]";
        let source = source_record(&record, r#"{"arguments":"#.len(), expected.len()).unwrap();
        assert_eq!(source["source_page"]["text"], expected);
        let page = read(&record, 0).unwrap().unwrap();
        assert_eq!(
            page.text,
            "Arguments\n[\n  -0.0,\n  0.0001,\n  -1e-10,\n  1e+16,\n  5e-324\n]\n\nResult\nnull"
        );

        for number in [1e-9, -1e-8, 5.960464477539062e-7, -1e-6, 1e-5] {
            record.call.arguments = json!({"values": [number]});
            assert!(read(&record, 0).unwrap().is_none());
            assert!(source_record(&record, 10, 20).is_none());
        }
    }

    #[test]
    fn full_last_page_and_float_fallback() {
        let mut record = RunToolRecord::default();
        record.call.arguments = json!("");
        let overhead = read(&record, 0).unwrap().unwrap().text.len();
        record.call.arguments = json!("a".repeat(LIMIT - overhead));
        let page = read(&record, 0).unwrap().unwrap();
        assert_eq!(page.text.len(), LIMIT);
        assert_eq!(page.next_offset, None);
        record.call.arguments = json!({"data": [1e-7]});
        assert!(read(&record, 0).unwrap().is_none());
        assert!(source_record(&record, 0, 20).is_none());
        record.call.arguments = json!(null);
        record.result = Some(ToolResult {
            content: vec![ContentBlock::Native {
                provider: "test".into(),
                data: json!(1e-7),
            }],
            ..ToolResult::default()
        });
        assert!(read(&record, 0).unwrap().is_none());
        assert!(source_record(&record, 0, 20).is_none());
    }
}
