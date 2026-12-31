//! A display cursor counts UTF-8 bytes in the saved Arguments and Result view.
//! Stop the encoder after one byte of lookahead, including inside a large field.
use aros_harness::{HarnessError, Result};
use aros_protocol::{ContentBlock, RunToolRecord};
use serde::Serialize;
use serde_json::Value;
use std::io::{self, Write};

const LIMIT: usize = 32 * 1024;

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

// Python can spell an exponent differently (1e-07 vs 1e-7). For these
// receipts let the original reader format every page, including old cursors.
fn has_float(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.is_f64(),
        Value::Array(items) => items.iter().any(has_float),
        Value::Object(fields) => fields.values().any(has_float),
        _ => false,
    }
}

#[derive(Serialize)]
pub(super) struct Page<'a> {
    name: &'a str,
    status: &'a str,
    working_directory: &'a str,
    text: String,
    next_offset: Option<usize>,
}

pub(super) fn read(record: &RunToolRecord, offset: usize) -> Result<Option<Page<'_>>> {
    if has_float(&record.call.arguments)
        || record
            .result
            .iter()
            .flat_map(|r| &r.content)
            .any(|block| matches!(block, ContentBlock::Native { data, .. } if has_float(data)))
    {
        return Ok(None);
    }
    let mut out = Window {
        skip: offset,
        bytes: Vec::new(),
    };
    let encoded = encode(&mut out, record);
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
        record.call.arguments = json!(null);
        record.result = Some(ToolResult {
            content: vec![ContentBlock::Native {
                provider: "test".into(),
                data: json!(1e-7),
            }],
            ..ToolResult::default()
        });
        assert!(read(&record, 0).unwrap().is_none());
    }
}
