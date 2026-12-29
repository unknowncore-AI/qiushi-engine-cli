use super::{clip, display, paint, Tone, ToolState, Value, View};
use std::{collections::VecDeque, ops::Range};

#[derive(Clone, Copy)]
enum Style {
    Text,
    Speaker,
    User,
    Note,
    Heading,
    Fence,
    Code,
    Tool(Tone),
}

impl Style {
    fn next(self, chars: &[char]) -> Self {
        let code = matches!(self, Self::Fence | Self::Code);
        let line: String = chars.iter().take(64).collect();
        if line.trim_start().starts_with("```") {
            return if code { Self::Note } else { Self::Fence };
        }
        if code {
            return Self::Code;
        }
        let name = line.split(" · ").next().unwrap_or_default();
        match name {
            "You" | "Human" => Self::User,
            "Spirit" | "Orchestrator" | "Constructor" | "Actuator" | "Preceptor" => {
                if name == line {
                    Self::Speaker
                } else {
                    Self::Note
                }
            }
            _ if line == "Objective"
                || line.starts_with("Step ")
                || line.starts_with('#') && line.trim_start_matches('#').starts_with(' ') =>
            {
                Self::Heading
            }
            _ if line.starts_with("Use /history ")
                || line.starts_with("Earlier messages: ")
                || line.starts_with("Type / for ")
                || line.starts_with("Return with ") =>
            {
                Self::Note
            }
            _ => Self::Text,
        }
    }

    fn render(self, chars: &[char], width: usize) -> String {
        let text = clip(&chars.iter().collect::<String>(), width);
        match self {
            Self::Text => text,
            Self::Heading => paint(Tone::Title, text.trim_start_matches('#').trim_start()),
            Self::Tool(tone) => paint(tone, text),
            Self::Speaker if text.chars().count() + 2 <= width => {
                if text == "Spirit" {
                    return paint(Tone::Star, "◇ Spirit");
                }
                let mut label =
                    format!("{}{}", paint(Tone::Brand, "› "), paint(Tone::Accent, &text));
                if let Some(id) = display::CORE.iter().find(|&&id| display::actor(id) == text) {
                    if text.len() + 4 + id.len() <= width {
                        label.push_str(&paint(Tone::Muted, format!("  {id}")));
                    }
                }
                label
            }
            Self::Speaker | Self::Code => paint(Tone::Accent, text),
            Self::User => paint(Tone::Star, text),
            Self::Note | Self::Fence => paint(Tone::Muted, text),
        }
    }
}

struct Tool {
    run: String,
    call: String,
    state: ToolState,
    // None shows the action. A folded range uses just its first row for the count.
    folded: Option<usize>,
}

#[derive(Default)]
struct Message {
    tool: Option<Tool>,
    run: Option<String>,
    text: Vec<char>,
    rows: Vec<(Range<usize>, Style)>,
    start: usize,
    dirty: bool,
}

impl Message {
    fn append(&mut self, text: &str) {
        self.text
            .extend(text.chars().map(|c| if c == '\t' { '⇥' } else { c }));
        self.dirty = true;
    }

    fn layout(&mut self, width: usize) {
        // Appending a delta can only change the last wrapped row.
        let start = self.rows.pop().map_or(0, |(row, _)| row.start);
        let mut view = View::default();
        view.layout(&self.text[start..], 0, width, 1);
        for row in view.rows {
            let span = start + row.start..start + row.end;
            let style = match self.rows.last() {
                Some((prev, style)) if prev.end == span.start => *style,
                prev => prev
                    .map_or(Style::Text, |(_, s)| *s)
                    .next(&self.text[span.clone()]),
            };
            self.rows.push((span, style));
        }
        self.dirty = false;
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    messages: VecDeque<Message>,
    width: usize,
    height: usize,
    total: usize,
    top: Option<usize>,
    chars: usize,
    dirty: bool,
    reveal: Option<usize>,
    expanded: bool,
}

impl Transcript {
    pub(super) fn open(session: &Value) -> Self {
        let mut log = Self::default();
        let messages = session["conversation"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let start = messages.len().saturating_sub(16);
        if start > 0 || session["conversation_has_more"] == true {
            log.push("Use /history for earlier messages.");
        }
        for message in &messages[start..] {
            if !display::pending_message(session, message) {
                log.push(&display::history_message(message, &session["decisions"]));
            }
        }
        log.push(&display::panel_questions(session));
        if log.messages.is_empty() {
            let goal = session["goal"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(display::plain)
                .unwrap_or_else(|| display::subject(session));
            log.push(&format!("Objective\n{goal}"));
        }
        log
    }

    // Only the originating run can supersede streamed text (see Streams).
    // Equal words from two different authors are still two publications.
    pub(super) fn push(&mut self, text: &str) {
        let text = text.trim_matches('\n');
        if !text.is_empty() {
            self.dirty = true;
            let mut message = Message::default();
            message.append(text);
            self.chars += message.text.len();
            self.messages.push_back(message);
        }
    }

    pub(super) fn inspect(&mut self, text: &str) {
        let next = self.messages.len();
        self.push(text);
        if self.messages.len() > next {
            self.reveal = Some(next);
        }
    }

    pub(super) fn tool(&mut self, run: &str, call: &str, text: &str, state: ToolState) {
        let old = self.messages.iter_mut().rev().find(|m| {
            m.tool
                .as_ref()
                .is_some_and(|t| t.run == run && t.call == call)
        });
        let msg = if let Some(msg) = old {
            if msg
                .tool
                .as_ref()
                .is_some_and(|t| t.state != ToolState::Active)
            {
                return;
            }
            self.chars -= msg.text.len();
            msg.text.clear();
            msg.rows.clear();
            msg
        } else {
            self.messages.push_back(Message::default());
            self.messages.back_mut().unwrap()
        };
        msg.tool = Some(Tool {
            run: run.into(),
            call: call.into(),
            state,
            folded: None,
        });
        msg.append(&format!("{} {text}", state.marker()));
        self.chars += msg.text.len();
        self.dirty = true;
    }

    pub(super) fn toggle_tools(&mut self) {
        self.expanded = !self.expanded;
        self.dirty = true;
    }

    // Collapse only contiguous successes. A failure, an outstanding operation
    // or a publication is always a boundary, even across parallel runs.
    fn fold_tools(&mut self) {
        let mut successes = 0;
        let mut next_folded: Option<&mut Tool> = None;
        for msg in self.messages.iter_mut().rev() {
            if let Some(tool) = &mut msg.tool {
                tool.folded = None;
                if !self.expanded && tool.state == ToolState::Succeeded {
                    successes += 1;
                    if successes > 3 {
                        if let Some(next) = next_folded {
                            next.folded = Some(0);
                        }
                        tool.folded = Some(successes - 3);
                        next_folded = Some(tool);
                    }
                    continue;
                }
            }
            successes = 0;
            next_folded = None;
        }
    }

    pub(super) fn stream(&mut self, id: &str, actor: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        self.dirty = true;
        if let Some(message) = self
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.run.as_deref() == Some(id))
        {
            let before = message.text.len();
            message.append(text);
            self.chars += message.text.len() - before;
        } else {
            let mut message = Message {
                run: Some(id.into()),
                ..Default::default()
            };
            message.append(actor);
            message.append("\n");
            message.append(text);
            self.chars += message.text.len();
            self.messages.push_back(message);
        }
    }

    pub(super) fn finish(&mut self, id: &str) {
        if let Some(message) = self
            .messages
            .iter_mut()
            .rev()
            .find(|m| m.run.as_deref() == Some(id))
        {
            message.run = None;
        }
    }

    pub(super) fn page(&mut self, older: bool) {
        let end = self.total.saturating_sub(self.height);
        let pos = self.top.unwrap_or(end);
        let stride = self.height.saturating_sub(1).max(1);
        let next = if older {
            pos.saturating_sub(stride)
        } else {
            pos + stride
        };
        self.top = (next < end).then_some(next);
    }

    pub(super) fn latest(&mut self) {
        self.top = None;
        self.reveal = None;
    }

    pub(super) fn scrolled(&self) -> bool {
        self.top.is_some()
    }

    fn layout(&mut self, width: usize) {
        // Keep the terminal's scrollback finite. Older messages remain available via /history.
        while self.messages.len() > 2048 || self.chars > 2_000_000 && self.messages.len() > 1 {
            let old = self.messages.pop_front().unwrap();
            self.chars -= old.text.len();
            self.reveal = self.reveal.and_then(|i| i.checked_sub(1));
        }
        self.fold_tools();
        let mut previous_tool = false;
        let mut start = 0;
        let mut anchor = self.top.map(|_| 0);
        for message in &mut self.messages {
            let is_tool = message.tool.is_some();
            if start > 0 && !(is_tool && previous_tool) {
                start += 1;
            }
            previous_tool = is_tool;
            if let Some(count) = message.tool.as_ref().and_then(|t| t.folded) {
                message.start = start;
                message.rows.clear();
                start += usize::from(count != 0);
                continue;
            }
            // Anchor the first visible character across reflow or an earlier stream growing.
            let offset = self
                .top
                .and_then(|top| top.checked_sub(message.start))
                .filter(|&i| !message.rows.is_empty() && i <= message.rows.len())
                .map(|i| message.rows.get(i).map_or(usize::MAX, |(r, _)| r.start));
            if self.width != width {
                message.rows.clear();
            }
            if message.rows.is_empty() || message.dirty {
                message.layout(width);
            }
            if let Some(ch) = offset {
                let row = if ch == usize::MAX {
                    message.rows.len()
                } else {
                    message.rows.partition_point(|(r, _)| r.start <= ch) - 1
                };
                anchor = Some(start + row);
            }
            message.start = start;
            start += message.rows.len();
        }
        self.width = width;
        self.total = start;
        self.top = self
            .reveal
            .take()
            .map(|i| self.messages[i].start)
            .or(anchor);
        self.dirty = false;
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        if self.dirty || self.width != width {
            self.layout(width);
        }
        self.height = height;
        let end = self.total.saturating_sub(height);
        self.top = self.top.filter(|&top| top < end);
        let top = self.top.unwrap_or(end);
        let first = self
            .messages
            .partition_point(|m| m.start <= top)
            .saturating_sub(1);
        let mut lines = Vec::new();
        for message in self.messages.iter().skip(first) {
            if message.start >= top + height {
                break;
            }
            if message.start > top + lines.len() {
                lines.push(String::new());
            }
            if let Some(count) = message.tool.as_ref().and_then(|t| t.folded) {
                if count > 0 && message.start >= top {
                    let noun = if count == 1 { "action" } else { "actions" };
                    let label = format!("  … {count} earlier {noun}   F5 expand");
                    lines.push(paint(Tone::Muted, clip(&label, width)));
                }
                continue;
            }
            let skip = top.saturating_sub(message.start);
            for (span, style) in message.rows.iter().skip(skip) {
                let mut chars = &message.text[span.clone()];
                if matches!(style, Style::Text)
                    && span.start > 0
                    && message.text[span.start - 1] != '\n'
                {
                    chars = chars.strip_prefix(&[' ']).unwrap_or(chars);
                }
                let style = match &message.tool {
                    Some(tool) if tool.state == ToolState::Attention => Style::Tool(Tone::Star),
                    Some(tool) if tool.state != ToolState::Succeeded => Style::Tool(Tone::Accent),
                    Some(_) => Style::Tool(Tone::Muted),
                    None => *style,
                };
                lines.push(style.render(chars, width));
                if lines.len() == height {
                    return lines;
                }
            }
        }
        lines
    }
}

#[test]
fn opening_a_study_shows_each_pending_question_once_and_preserves_extra_content() {
    use serde_json::json;
    let mut session = json!({
        "conversation": [{"kind":"decision_request", "actor":"Agent1", "id":"m1",
            "content":[{"type":"text", "text":"Language?"}]}],
        "decisions": [{"status":"pending", "actor":"Agent1", "message_id":"m1",
            "id":"d1", "question":"Language?", "options":["French","English"]}]
    });
    let log = Transcript::open(&session);
    assert_eq!(log.messages.len(), 1);
    let row: String = log.messages[0].text.iter().collect();
    assert_eq!(row.matches("Language?").count(), 1);
    assert!(row.contains("French · English"));
    session["conversation"][0]["sources"] = json!([{"title":"Instructions"}]);
    assert_eq!(Transcript::open(&session).messages.len(), 2);
    session["conversation"][0]["sources"] = json!([]);
    session["decisions"][0]["message_id"] = json!("m2");
    assert_eq!(Transcript::open(&session).messages.len(), 2);
}

#[test]
fn reopening_a_recent_study_preserves_the_request_and_its_sources_before_the_reply() {
    let snapshot = serde_json::json!({
        "goal":"Use the later calibration.",
        "conversation":[
            {"actor":"human","kind":"original_goal",
             "content":[{"type":"text","text":"Compare both samples."}],
             "sources":[{"title":"Calibration sheet","ref":{"origin":"workspace","object_id":"sheet","version_id":"1"}}]},
            {"actor":"SessionSpirit","kind":"response","content":[{"type":"text","text":"Which units?"}]}
        ]
    });
    let text = Transcript::open(&snapshot).rows(40, 18).join("\n");
    assert_eq!(text.matches("Compare both samples.").count(), 1);
    assert!(text.find("Calibration sheet").unwrap() < text.find("Which units?").unwrap());
    assert!(!text.contains("Use the later calibration."));
}

#[test]
fn preceptor_and_spirit_keep_their_own_publications_even_when_identical() {
    use serde_json::json;
    let snapshot = json!({"conversation": [
        {"actor":"Agent4","source_run_id":"a","kind":"response",
         "content":[{"type":"text","text":"The forward lobe remains."}]},
        {"actor":"SessionSpirit","source_run_id":"s","kind":"response",
         "content":[{"type":"text","text":"The forward lobe remains."}]}
    ]});
    let mut history = Transcript::open(&snapshot);
    let mut live = Transcript::default();
    live.stream("a", "Preceptor", "The forward lobe remains.");
    live.finish("a");
    live.push("Spirit\nThe forward lobe remains.");
    for width in [60, 16, 42] {
        let rows = history.rows(width, 22);
        assert_eq!(rows, live.rows(width, 22));
        assert!(rows[0].contains("Preceptor"));
        assert_eq!(rows.iter().filter(|s| s.contains("Spirit")).count(), 1);
        assert!(!rows[0].contains("Spirit"));
        assert_eq!(rows.iter().filter(|s| s.contains("The forward")).count(), 2);
    }
}

#[test]
fn tool_rows_follow_the_call_and_keep_failures_visible() {
    let mut t = Transcript::default();
    t.push("Objective\n比较两组测量");
    t.tool("a", "1", "read data.csv", ToolState::Active);
    t.tool("b", "1", "read reference.csv", ToolState::Active);
    t.tool(
        "a",
        "1",
        "read data.csv · permission denied",
        ToolState::Attention,
    );
    t.tool("a", "1", "stale start", ToolState::Active);
    for i in 0..8 {
        t.tool(
            "c",
            &i.to_string(),
            &format!("fit {i}"),
            ToolState::Succeeded,
        );
    }
    t.push("Spirit\nWorking with the second measurement.");
    let rows = t.rows(70, 30).join("\n");
    assert_eq!(rows.matches("data.csv").count(), 1);
    assert!(rows.contains("! read data.csv · permission denied"));
    assert!(!rows.contains("stale start"));
    assert!(rows.contains("› read reference.csv"));
    assert!(rows.contains("5 earlier actions"));
    assert_eq!(rows.matches("✓ fit").count(), 3);
    t.toggle_tools();
    let all = t.rows(70, 30).join("\n");
    assert_eq!(all.matches("✓ fit").count(), 8);
    assert!(!all.contains("earlier actions"));
    assert!(all.contains("fit 7"));
    for width in [8, 24, 40, 72] {
        for _ in 0..6 {
            assert_eq!(t.rows(width, 5).len(), 5);
            t.page(true);
        }
        t.latest();
        t.toggle_tools();
    }
}
