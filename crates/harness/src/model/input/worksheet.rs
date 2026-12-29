//! Only the provider view abbreviates locations. Within a range every row is
//! complete and the original offsets can be recovered from the exact UTF-8 text.
use aros_protocol::{ContentBlock, Message, RunSpec, ToolCall};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn render(spec: &RunSpec, calls: &[ToolCall], message: &Message) -> Option<Message> {
    let [ContentBlock::Text { text }, tail @ ..] = message.content.as_slice() else {
        return None;
    };
    if !text.contains("\"format\":\"xlsx\"") || !message.tool_calls.is_empty() {
        return None;
    }
    let id = message.tool_call_id.as_ref()?;
    let call = calls.iter().find(|call| &call.tool_call_id == id)?;
    let document = match call.name.as_str() {
        "read" => {
            call.arguments.get("ref").is_none()
                && crate::file_tools::reading::schema(call, &spec.tools).is_some()
        }
        "files" => call.arguments["action"] == "read_document",
        _ => false,
    };
    if !document || crate::file_tools::reading::external(call, &spec.tools, &spec.external_tools) {
        return None;
    }
    let mut view: Value = serde_json::from_str(text).ok()?;
    abbreviate(&mut view)?;
    let mut result = Message::text(&message.message_id, message.role, view.to_string());
    result.content.extend_from_slice(tail);
    result.tool_call_id = message.tool_call_id.clone();
    result.provider_extensions = message.provider_extensions.clone();
    Some(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row<'a> {
    locator: &'a str,
    source_unit: u64,
    source_start: usize,
    source_end: usize,
    start: usize,
    end: usize,
    byte_start: usize,
    byte_end: usize,
    page_byte_start: usize,
    page_byte_end: usize,
}

impl<'a> Row<'a> {
    fn position(&self) -> Option<(&'a str, u64)> {
        let (sheet, row) = self.locator.strip_prefix("sheet:")?.rsplit_once("/row:")?;
        if row.starts_with(['0', '+']) {
            return None;
        }
        Some((sheet, row.parse().ok()?))
    }

    fn complete(value: &'a Value, page: &str, offset: usize) -> Option<Self> {
        let row = Self::deserialize(value).ok()?;
        let text = page.get(row.page_byte_start..row.page_byte_end)?;
        (!text.is_empty()
            && !text.contains(['\r', '\n'])
            && row.source_start == 0
            && row.source_end == text.chars().count()
            && row.end.checked_sub(row.start) == Some(row.source_end)
            && row.byte_start.checked_sub(offset) == Some(row.page_byte_start)
            && row.byte_end.checked_sub(offset) == Some(row.page_byte_end))
        .then_some(row)
    }

    fn follows(&self, last: &Self, page: &str) -> bool {
        let (Some((sheet, row)), Some((previous, number))) = (self.position(), last.position())
        else {
            return false;
        };
        sheet == previous
            && row.checked_sub(number) == Some(1)
            && self.source_unit.checked_sub(last.source_unit) == Some(1)
            && self.start.checked_sub(last.end) == Some(2)
            && page.get(last.page_byte_end..self.page_byte_start) == Some("\n\n")
    }
}

fn abbreviate(view: &mut Value) -> Option<()> {
    if view["parser"]["format"] != "xlsx"
        || view.get("consecutive_rows").is_some()
        || view.get("row_separator").is_some()
    {
        return None;
    }
    let text = view["text"].as_str()?;
    let offset = usize::try_from(view["offset"].as_u64()?).ok()?;
    let units = view["units"].as_array()?;
    let source_end = &view["coverage"]["source_range"]["end"];
    let incomplete = source_end["character"].as_u64().is_some_and(|n| n > 0)
        && units.last()?["source_unit"] == source_end["unit"];
    let eligible = &units[..units.len() - usize::from(incomplete)];
    let mut ranges = Vec::new();
    let mut kept = Vec::new();
    let mut pending = 0;
    let mut start = 0;
    while start < eligible.len() {
        let Some(mut last) = Row::complete(&units[start], text, offset) else {
            start += 1;
            continue;
        };
        let mut end = start;
        while let Some(next) = eligible
            .get(end + 1)
            .and_then(|unit| Row::complete(unit, text, offset))
        {
            if !next.follows(&last, text) {
                break;
            }
            end += 1;
            last = next;
        }
        if end >= start + 2 {
            kept.extend_from_slice(&units[pending..=start]);
            ranges.push(json!({"first":units[start]["locator"],"last":last.locator}));
            pending = end;
        }
        start = end + 1;
    }
    if ranges.is_empty() {
        return None;
    }
    kept.extend_from_slice(&units[pending..]);
    view["units"] = Value::Array(kept);
    view["consecutive_rows"] = Value::Array(ranges);
    view["row_separator"] = json!("\n\n");
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        let units: Vec<_> = (0..4)
            .map(|i| {
                json!({
                    "locator":format!("sheet:Run Δ/row:{}",i+7),
                    "source_unit":i+6, "source_start":0,"source_end":3,
                    "start":5*i+20,"end":5*i+23,"byte_start":6*i+30,"byte_end":6*i+34,
                    "page_byte_start":6*i,"page_byte_end":6*i+4
                })
            })
            .collect();
        json!({"parser":{"format":"xlsx"},"offset":30,
               "text":"α\t1\n\nβ\t2\n\nγ\t3\n\nδ\t4","units":units})
    }

    #[test]
    fn keep_worksheet_boundaries_offsets_and_partial_rows() {
        let original = sample();
        let mut view = original.clone();
        abbreviate(&mut view).unwrap();
        assert_eq!(view["text"], original["text"]);
        assert_eq!(
            view["units"],
            json!([original["units"][0], original["units"][3]])
        );
        assert_eq!(
            view["consecutive_rows"],
            json!([{"first":"sheet:Run Δ/row:7","last":"sheet:Run Δ/row:10"}])
        );

        for field in [
            "source_start",
            "start",
            "byte_start",
            "page_byte_end",
            "source_unit",
            "new_field",
        ] {
            let mut changed = sample();
            changed["units"][1][field] = json!(88);
            assert!(abbreviate(&mut changed).is_none(), "{field}");
        }
        for locator in ["sheet:Other/row:8", "sheet:Run Δ/row:12"] {
            let mut changed = sample();
            changed["units"][1]["locator"] = json!(locator);
            assert!(abbreviate(&mut changed).is_none());
        }
        let mut multiline = sample();
        multiline["text"] = json!("α\t1\n\nβ\n2\n\nγ\t3\n\nδ\t4");
        assert!(abbreviate(&mut multiline).is_none());

        let mut truncated = sample();
        truncated["coverage"] = json!({"source_range":{"end":{"unit":9,"character":3}}});
        abbreviate(&mut truncated).unwrap();
        assert_eq!(truncated["units"][2], original["units"][3]);
        assert_eq!(
            truncated["consecutive_rows"][0]["last"],
            "sheet:Run Δ/row:9"
        );
    }

    #[test]
    fn project_only_native_results_and_keep_appended_observations() {
        let mut run = RunSpec::default();
        let mut call = ToolCall {
            name: "files".into(),
            tool_call_id: "source".into(),
            arguments: json!({"action":"read_document","path":"trial.xlsx"}),
            ..Default::default()
        };
        let mut msg = Message::text("r", aros_protocol::MessageRole::Tool, sample().to_string());
        msg.tool_call_id = Some(call.tool_call_id.clone());
        msg.content.push(ContentBlock::Text {
            text: "Usage observation".into(),
        });
        let view = |spec: &RunSpec, call: &ToolCall| render(spec, std::slice::from_ref(call), &msg);
        let rendered = view(&run, &call).unwrap();
        assert_eq!(rendered.content[1..], msg.content[1..]);
        assert_ne!(rendered.content[0], msg.content[0]);
        run.external_tools.push("files".into());
        assert!(view(&run, &call).is_none());
        call.name = "read".into();
        call.arguments = json!({"ref":{"step":1}});
        assert!(view(&run, &call).is_none());
        let mut doc = sample();
        doc["parser"]["format"] = json!("docx");
        assert!(abbreviate(&mut doc).is_none());
    }
}
