use super::{clip, display, paint, ResearchApi, Tone, ToolState, Value, View};
use std::{collections::VecDeque, ops::Range, sync::mpsc, thread};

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

    // Format only a completed answer. Deltas may end inside a UTF-8 escape
    // or a Markdown link. Never reinterpret tool output, drafts or file previews.
    fn finish_answer(&mut self) {
        let Some(end) = self.text.iter().take(64).position(|&ch| ch == '\n') else {
            return;
        };
        if !matches!(Style::Text.next(&self.text[..end]), Style::Speaker) {
            return;
        }
        if !self.text.contains(&'%') && !self.text.contains(&'[') && !self.text.contains(&'*') {
            return;
        }
        let mut fence = None;
        let mut rendered = Vec::with_capacity(self.text.len());
        for line in self.text.split_inclusive(|&ch| ch == '\n') {
            let line: String = line.iter().collect();
            let start = line.trim_start();
            if let Some(mark) = ["```", "~~~"]
                .into_iter()
                .find(|mark| start.starts_with(mark))
            {
                if fence == Some(mark) {
                    fence = None;
                } else if fence.is_none() {
                    fence = Some(mark);
                }
                rendered.extend(line.chars());
            } else if fence.is_some() || line.starts_with("    ") || line.contains('`') {
                rendered.extend(line.chars());
            } else {
                let mut rest = line.as_str();
                if let Some((title, tail)) =
                    rest.strip_prefix("**").and_then(|s| s.split_once("**"))
                {
                    if !title.is_empty() && (tail.trim().is_empty() || title.ends_with([':', '：']))
                    {
                        rendered.extend(title.chars());
                        rest = tail;
                    }
                }
                workspace_links(rest, &mut rendered);
            }
        }
        if rendered != self.text {
            self.text = rendered;
            self.rows.clear();
            self.dirty = true;
        }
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

// Preserve the complete session-relative location, including the directory
// of identically named files. Never turn escaped separators into new paths.
fn workspace_links(mut rest: &str, out: &mut Vec<char>) {
    while let Some((before, target)) = rest.split_once("](workspace:///") {
        let Some((path, after)) = target.split_once(')') else {
            break;
        };
        let decoded = percent_encoding::percent_decode_str(path).decode_utf8();
        let literal = || {
            path.is_empty()
                || path.contains(['(', ' '])
                || path
                    .as_bytes()
                    .windows(3)
                    .any(|w| w.eq_ignore_ascii_case(b"%2f"))
                || decoded.as_ref().map_or(true, |name| {
                    name.contains('\\') || name.chars().any(char::is_control)
                })
        };
        let (Some((prefix, label)), Ok(decoded)) =
            (before.rsplit_once('[').filter(|_| !literal()), decoded)
        else {
            out.extend(rest[..rest.len() - after.len()].chars());
            rest = after;
            continue;
        };
        out.extend(prefix.chars());
        if !label.is_empty() && decoded.rsplit('/').next() != Some(label) {
            out.extend(label.chars());
            out.push(' ');
        }
        out.push('‹');
        out.extend(decoded.chars());
        out.push('›');
        rest = after;
    }
    out.extend(rest.chars());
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
    before: Option<u64>,
    pending: Option<mpsc::Receiver<Result<Value, String>>>,
    history_error: Option<String>,
    // Only apply the unconsumed scroll if the reader is still at the edge.
    back: usize,
}

impl Transcript {
    pub(super) fn open(session: &Value) -> Self {
        let mut log = Self::default();
        let messages = session["conversation"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        if session["conversation_has_more"] == true {
            log.before = session["conversation_before"].as_u64();
            if log.before.is_none() {
                log.push("Use /history for earlier messages.");
            }
        }
        for message in messages {
            if !display::pending_message(session, message) {
                log.push(&display::chat_message(message, &session["decisions"]));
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

    pub(super) fn push(&mut self, text: &str) {
        self.add(text, true);
    }

    fn add(&mut self, text: &str, answer: bool) {
        let text = text.trim_matches('\n');
        if !text.is_empty() {
            self.dirty = true;
            let mut message = Message::default();
            message.append(text);
            if answer {
                message.finish_answer();
            }
            self.chars += message.text.len();
            self.messages.push_back(message);
        }
    }

    pub(super) fn inspect(&mut self, text: &str) {
        let next = self.messages.len();
        self.add(text, false);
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
            // Rewriting the item under a reader would invalidate its line anchor.
            if !self
                .top
                .is_some_and(|top| top >= message.start && top < message.start + message.rows.len())
            {
                self.chars -= message.text.len();
                message.finish_answer();
                self.chars += message.text.len();
                self.dirty |= message.dirty;
            }
        }
    }

    pub(super) fn read_back(
        &mut self,
        api: &ResearchApi,
        id: &str,
        older: bool,
        lines: Option<usize>,
    ) {
        let lines = lines.unwrap_or_else(|| self.height.saturating_sub(1).max(1));
        let old = self.top.unwrap_or(self.total.saturating_sub(self.height));
        self.scroll(older, lines);
        if !older {
            self.back = 0;
            return;
        }
        let Some(before) = self.before else { return };
        if old > lines {
            return;
        }
        // Keep wheel motion at the edge while a single older page is in flight.
        self.back = (self.back + lines - old).min(self.height.max(1));
        if self.pending.is_some() {
            return;
        }
        self.history_error = None;
        let api = api.clone();
        let id = id.to_owned();
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        thread::spawn(move || {
            let query = vec![
                ("before", before.to_string()),
                ("limit", "32".into()),
                ("include_selections", "true".into()),
            ];
            let _ = tx.send(api.messages(&id, query).map_err(|e| e.to_string()));
        });
    }

    pub(super) fn poll(&mut self, decisions: &Value) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        let page = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("Read interrupted".into()),
            Ok(result) => result,
        };
        self.pending = None;
        if self.before.is_some() {
            if let Err(error) = page.and_then(|page| self.prepend(&page, decisions)) {
                self.history_error = Some(display::plain(&error));
                self.back = 0;
            }
        }
        true
    }

    fn prepend(&mut self, page: &Value, decisions: &Value) -> Result<(), String> {
        let items = page["items"].as_array().ok_or("Missing messages")?;
        let next = if page["has_more"] == true {
            Some(
                page["next_before"]
                    .as_u64()
                    .filter(|n| Some(*n) < self.before && !items.is_empty())
                    .ok_or("Missing earlier message cursor")?,
            )
        } else {
            None
        };
        self.before = next;
        // Existing rows retain their old coordinates until layout reflows the page.
        if self.back > 0 && self.total <= self.height {
            self.top = Some(0);
        }
        self.reveal = self.reveal.map(|i| i + items.len());
        for item in items.iter().rev() {
            let mut m = Message::default();
            m.append(&display::chat_message(item, decisions));
            m.finish_answer();
            self.chars += m.text.len();
            self.messages.push_front(m);
        }
        self.dirty = true;
        Ok(())
    }

    pub(super) fn reading_hint(&self) -> Option<String> {
        if self.top == Some(0) || self.total <= self.height {
            if let Some(error) = &self.history_error {
                return Some(if self.before.is_some() {
                    format!("↑ retry · {error}")
                } else {
                    error.clone()
                });
            }
            if self.pending.is_some() {
                return Some("Loading earlier messages…".into());
            }
        }
        None
    }

    pub(super) fn scroll(&mut self, older: bool, lines: usize) {
        let end = self.total.saturating_sub(self.height);
        let pos = self.top.unwrap_or(end);
        let next = if older {
            pos.saturating_sub(lines)
        } else {
            pos.saturating_add(lines)
        };
        self.top = (next < end).then_some(next);
    }

    pub(super) fn latest(&mut self) {
        self.back = 0;
        self.top = None;
        self.reveal = None;
    }

    pub(super) fn scrolled(&self) -> bool {
        self.top.is_some()
    }

    fn layout(&mut self, width: usize) {
        // Keep the terminal's scrollback finite. Older messages remain available via /history.
        while self.messages.len() > 2048 || self.chars > 2_000_000 && self.messages.len() > 1 {
            self.before = None;
            self.history_error = Some("Scrollback full · /history for more".into());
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
            .or_else(|| {
                anchor.map(|top| {
                    if self.pending.is_some() {
                        top
                    } else {
                        top.saturating_sub(self.back)
                    }
                })
            });
        if self.pending.is_none() {
            self.back = 0;
        }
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
fn scrolling_keeps_the_reading_position_until_following_again() {
    let mut log = Transcript::default();
    log.push("一\n二\n三\n四\n五\n六\n七\n八");
    assert_eq!(log.rows(40, 3), ["六", "七", "八"]);
    log.scroll(true, 1);
    assert_eq!(log.rows(40, 3), ["五", "六", "七"]);
    log.scroll(true, 3);
    log.stream("run", "Spirit", "later");
    assert_eq!(log.rows(40, 3), ["二", "三", "四"]);
    log.scroll(false, 1);
    assert_eq!(log.rows(28, 3), ["三", "四", "五"]);
    log.latest();
    assert_eq!(log.rows(28, 3).last().unwrap(), "later");
    assert!(!log.scrolled());
}

#[test]
fn completed_links_keep_their_directories_and_raw_views_stay_literal() {
    let body = "**成果：** [图](workspace:///Sessions/S/plots/%E5%9B%BE%201.csv) [图](workspace:///Sessions/S/raw/%E5%9B%BE%201.csv)\n```\n[code](workspace:///a/b)\n```\nx**2 + y**2\n[x](workspace:///a%2Fb)\n[y](workspace:///a%1B%5B) [gain](workspace:///a/%23A%20%2850%25%29.csv) [z](workspace:///a%5Cb)";
    let text = format!("Spirit\n{body}");
    let mut log = Transcript::default();
    log.push(&text);
    let readable = log.rows(160, 20);
    assert!(
        readable[1].contains("成果： 图 ‹Sessions/S/plots/图 1.csv› 图 ‹Sessions/S/raw/图 1.csv›")
    );
    assert_eq!(readable[5], "x**2 + y**2");
    assert!(readable[3].contains("[code](workspace:///a/b)"));
    assert!(readable[6].contains("%2F"));
    assert!(readable[7].contains("%1B"));
    assert!(readable[7].contains("gain ‹a/#A (50%).csv›"));
    assert!(readable[7].contains("%5C"));
    let mut stream = Transcript::default();
    let (start, end) = body.split_at(body.find("%E5").unwrap() + 2);
    stream.stream("r", "Spirit", start);
    stream.rows(160, 20);
    stream.stream("r", "Spirit", end);
    stream.finish("r");
    assert_eq!(stream.rows(160, 20), readable);
    let mut raw = Transcript::default();
    raw.inspect(&text);
    assert!(raw.rows(160, 20)[1].contains("%E5"));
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
            t.scroll(true, t.height.saturating_sub(1));
        }
        t.latest();
        t.toggle_tools();
    }
}

#[test]
fn scrollback_extends_the_same_conversation_without_stealing_focus() {
    use serde_json::json;
    let message = |seq: u64| {
        json!({"actor":"human","seq":seq,
        "content":[{"type":"text","text":format!("measurement-{seq:02}")}]})
    };
    let session = json!({"conversation":(33..=112).map(message).collect::<Vec<_>>(),
        "conversation_before":33, "conversation_has_more":true});
    let mut t = Transcript::open(&session);
    assert_eq!(t.messages.len(), 80);
    t.rows(60, 5);
    t.scroll(true, 500);
    let first = t.rows(60, 5);
    assert_eq!(first[1], "measurement-33");
    let page =
        json!({"items":(2..33).map(message).collect::<Vec<_>>(),"has_more":true,"next_before":2});
    t.prepend(&page, &Value::Null).unwrap();
    assert_eq!(t.rows(60, 5), first);
    assert_eq!(t.before, Some(2));
    assert!(t.prepend(&page, &Value::Null).is_err());
    t.scroll(true, 3);
    assert_eq!(t.rows(60, 5)[1], "measurement-32");
    t.latest();
    t.prepend(
        &json!({"items":[message(1)],"has_more":false}),
        &Value::Null,
    )
    .unwrap();
    assert_eq!(t.rows(42, 5).last().unwrap(), "measurement-112");
    assert!(!t.scrolled());
    assert_eq!(t.before, None);
}
