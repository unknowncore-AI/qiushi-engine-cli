mod inline;
mod markdown;
mod table;

use super::{clip, display, paint, width_of, Tone, ToolState, Value, View};
use crate::research::terminal::surface;
use std::{collections::VecDeque, ops::Range};

#[derive(Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Literal,
    Notice,
    Human,
    Answer,
    Files,
}

fn speaker(line: &str) -> Option<(Kind, String)> {
    let name = line.split(" · ").next()?;
    let suffix = &line[name.len()..];
    let label = match name {
        "You" | "human" => format!("You{suffix}"),
        "Human" => {
            let user = suffix.strip_prefix(" · ").unwrap_or_default();
            match user.split(" · ").next()? {
                "local" => format!("You{}", &user["local".len()..]),
                "" => "You".to_owned(),
                _ => user.to_owned(),
            }
        }
        _ => {
            let actor = display::actor(name.trim_end_matches(" (optional)"));
            let mark = if actor == "Spirit" {
                "◆"
            } else if display::CORE.iter().any(|id| display::actor(id) == actor) {
                "◇"
            } else {
                return None;
            };
            let optional = if name.ends_with(" (optional)") {
                " (optional)"
            } else {
                ""
            };
            return Some((Kind::Answer, format!("{mark} {actor}{optional}{suffix}")));
        }
    };
    Some((Kind::Human, format!("› {label}")))
}

// A formatted row keeps its position in the original text. This also lets a
// reader stay in the same paragraph when a stream completes or the pane resizes.
enum Style {
    Text(Tone),
    Human(usize),
    Rendered(String),
}

type Row = (Range<usize>, Style);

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
    kind: Kind,
    rows: Vec<Row>,
    start: usize,
    dirty: bool,
}

// Copilot is a separate conversation, with the same typography as Chat.
pub(super) fn reply(text: &str, width: usize, out: &mut Vec<String>) {
    let mut message = Message::default();
    message.append(text);
    markdown::answer(&message.text, 0, width, true, &mut message.rows);
    out.extend(message.rows.iter().map(|r| message.render(r, width)));
}

impl Message {
    fn append(&mut self, text: &str) {
        self.text.extend(text.chars().filter_map(|ch| match ch {
            '\t' => Some('⇥'),
            '\n' => Some(ch),
            c if c.is_control() => None,
            c => Some(c),
        }));
        self.dirty = true;
    }

    fn new(text: &str, published: bool) -> Self {
        let mut msg = Self::default();
        if published {
            if let Some((kind, header, body)) = text
                .split_once('\n')
                .and_then(|(line, body)| speaker(line).map(|(kind, header)| (kind, header, body)))
            {
                msg.kind = kind;
                msg.append(&header);
                msg.append("\n");
                msg.append(body);
                return msg;
            }
            msg.kind = if text.lines().all(|s| markdown::file(s).is_some()) {
                Kind::Files
            } else {
                Kind::Notice
            };
        }
        msg.append(text);
        msg
    }

    fn layout(&mut self, width: usize, expanded: bool) {
        let human = self.kind == Kind::Human;
        let indent = if human && width >= 6 { 2 } else { 0 };
        let mut view = View::default();
        let mut start = 0;
        if self.run.is_some() && !self.rows.is_empty() {
            // Only the last wrapped row changes when another delta arrives.
            start = self.rows.pop().unwrap().0.start;
        } else {
            self.rows.clear();
            if matches!(self.kind, Kind::Human | Kind::Answer) {
                let end = self.text.iter().position(|&c| c == '\n').unwrap();
                view.layout(&self.text[..end], 0, width, 1);
                for row in view.rows.drain(..) {
                    let style = if human {
                        Style::Human(0)
                    } else {
                        Style::Text(Tone::Brand)
                    };
                    self.rows.push((row, style));
                }
                start = end + 1;
            }
        }
        if self.run.is_none() && matches!(self.kind, Kind::Answer | Kind::Files) {
            markdown::answer(&self.text[start..], start, width, expanded, &mut self.rows);
        } else {
            view.layout(&self.text[start..], 0, width - indent, 1);
            for row in view.rows {
                let span = start + row.start..start + row.end;
                let style = match self.kind {
                    Kind::Human => Style::Human(indent),
                    Kind::Notice => {
                        let line: String = self.text[span.clone()].iter().take(40).collect();
                        let tone = if line == "Objective" || line.starts_with("Step ") {
                            Tone::Title
                        } else if [
                            "Use /history ",
                            "Earlier messages: ",
                            "Type / for ",
                            "Return with ",
                        ]
                        .iter()
                        .any(|s| line.starts_with(s))
                        {
                            Tone::Muted
                        } else {
                            Tone::Normal
                        };
                        Style::Text(tone)
                    }
                    _ => Style::Text(Tone::Normal),
                };
                self.rows.push((span, style));
            }
        }
        self.dirty = false;
    }

    fn render(&self, (span, style): &Row, width: usize) -> String {
        if let Style::Rendered(row) = style {
            return row.clone();
        }
        let chars = &self.text[span.clone()];
        let text: String = chars.iter().collect();
        if let Style::Human(indent) = style {
            let indent = " ".repeat(*indent);
            let room = width - indent.len();
            let pad = " ".repeat(room.saturating_sub(width_of(chars)));
            return surface(&format!("{indent}{}{pad}", clip(&text, room)));
        }
        let tone = match &self.tool {
            Some(tool) if tool.state == ToolState::Attention => Tone::Star,
            Some(tool) if tool.state != ToolState::Succeeded => Tone::Accent,
            Some(_) => Tone::Muted,
            None => match style {
                Style::Text(tone) => *tone,
                _ => unreachable!(),
            },
        };
        paint(tone, clip(&text, width))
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
    dirty_from: Option<usize>,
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

    pub(super) fn push(&mut self, text: &str) {
        self.add(text, true);
    }

    fn invalidate(&mut self, index: usize) {
        self.dirty_from = Some(self.dirty_from.map_or(index, |old| old.min(index)));
    }

    fn add(&mut self, text: &str, answer: bool) {
        let text = text.trim_matches('\n');
        if !text.is_empty() {
            self.invalidate(self.messages.len());
            let message = Message::new(text, answer);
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
        // A completion can merge or split earlier groups.
        self.invalidate(0);
    }

    pub(super) fn toggle_tools(&mut self) {
        self.expanded = !self.expanded;
        for message in &mut self.messages {
            if matches!(message.kind, Kind::Answer | Kind::Files)
                && message
                    .text
                    .windows(6)
                    .any(|w| w == ['F', 'i', 'l', 'e', ' ', '('])
            {
                message.dirty = true;
            }
        }
        self.invalidate(0);
    }

    // Collapse only contiguous successes. A failure, an outstanding operation
    // or a publication is always a boundary, even across parallel runs.
    fn fold_tools(&mut self) {
        let mut successes = 0;
        let mut next_run: Option<&str> = None;
        let mut next_folded: Option<&mut Option<usize>> = None;
        for msg in self.messages.iter_mut().rev() {
            if let Some(tool) = &mut msg.tool {
                tool.folded = None;
                if !self.expanded && tool.state == ToolState::Succeeded {
                    if next_run != Some(&tool.run) {
                        successes = 0;
                        next_folded = None;
                    }
                    next_run = Some(&tool.run);
                    successes += 1;
                    if successes > 3 {
                        if let Some(next) = next_folded {
                            *next = Some(0);
                        }
                        tool.folded = Some(successes - 3);
                        next_folded = Some(&mut tool.folded);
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
        let at = self
            .messages
            .iter()
            .rposition(|m| m.run.as_deref() == Some(id))
            .unwrap_or(self.messages.len());
        self.invalidate(at);
        if let Some(message) = self.messages.get_mut(at) {
            let before = message.text.len();
            message.append(text);
            self.chars += message.text.len() - before;
        } else {
            let mut message = Message::new(&format!("{actor}\n{text}"), true);
            message.run = Some(id.into());
            self.chars += message.text.len();
            self.messages.push_back(message);
        }
    }

    pub(super) fn finish(&mut self, id: &str) {
        // A burst can finish a run before the next paint.
        self.trim();
        if let Some(at) = self
            .messages
            .iter()
            .rposition(|m| m.run.as_deref() == Some(id))
        {
            let message = &mut self.messages[at];
            message.run = None;
            message.dirty = true;
            self.invalidate(at);
        }
    }

    pub(super) fn page(&mut self, older: bool) {
        self.scroll(older, self.height.saturating_sub(1).max(1));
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
        self.top = None;
        self.reveal = None;
    }

    pub(super) fn scrolled(&self) -> bool {
        self.top.is_some()
    }

    fn trim(&mut self) {
        // A delta is not a complete message. Move an expiring live reply into
        // the retained window until it settles, even when every run is live.
        for _ in 0..self.messages.len() {
            if self.messages.len() <= 2048 && (self.chars <= 2_000_000 || self.messages.len() <= 1)
            {
                break;
            }
            let old = self.messages.pop_front().unwrap();
            if old.run.is_some() {
                self.messages.push_back(old);
            } else {
                self.chars -= old.text.len();
            }
            self.reveal = self.reveal.and_then(|i| i.checked_sub(1));
            self.invalidate(0);
        }
    }

    fn layout(&mut self, width: usize) {
        self.trim();
        let from = self.dirty_from.take().unwrap_or(0);
        let from = if self.width == width { from } else { 0 };
        // Text deltas only move their message and the following rows. Keep the
        // prefix intact, including any folded tool group before this reply.
        let (mut start, mut previous_tool) = if from == 0 {
            self.fold_tools();
            (0, false)
        } else {
            let previous = &self.messages[from - 1];
            (
                previous.start + previous.rows.len(),
                previous.tool.is_some(),
            )
        };
        let mut anchor = self.top.map(|top| if from == 0 { 0 } else { top });
        for message in self.messages.range_mut(from..) {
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
                .map(|i| (i, message.rows.get(i).map_or(usize::MAX, |(r, _)| r.start)));
            if self.width != width {
                message.rows.clear();
            }
            if message.rows.is_empty() || message.dirty {
                message.layout(width, self.expanded);
            }
            if let Some((i, ch)) = offset {
                let row = if ch == usize::MAX {
                    message.rows.len()
                } else if message.rows.get(i).is_some_and(|(r, _)| r.start == ch) {
                    i
                } else {
                    message
                        .rows
                        .partition_point(|(r, _)| r.start <= ch)
                        .saturating_sub(1)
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
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        if self.dirty_from.is_some() || self.width != width {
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
            for row in message.rows.iter().skip(skip) {
                lines.push(message.render(row, width));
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

#[cfg(test)]
fn visible(row: &str) -> String {
    let mut sgr = false;
    row.chars()
        .filter(|&ch| {
            if ch == '\x1b' {
                sgr = true;
            } else if !sgr {
                return true;
            } else if ch == 'm' {
                sgr = false;
            }
            false
        })
        .collect()
}

#[test]
fn completed_links_keep_their_directories_and_raw_views_stay_literal() {
    let body = "**成果：** [图](workspace:///Sessions/S/plots/%E5%9B%BE%201.csv) [图](workspace:///Sessions/S/raw/%E5%9B%BE%201.csv)\n```\n[code](workspace:///a/b)\n```\nx**2 + y**2\n[x](workspace:///a%2Fb)\n[y](workspace:///a%1B%5B)";
    let text = format!("Spirit\n{body}");
    let mut log = Transcript::default();
    log.push(&text);
    let readable = log.rows(160, 20);
    assert!(visible(&readable[1])
        .contains("成果： 图 ‹Sessions/S/plots/图 1.csv› 图 ‹Sessions/S/raw/图 1.csv›"));
    assert_eq!(readable[5], "x**2 + y**2");
    assert!(readable[3].contains("[code](workspace:///a/b)"));
    assert!(readable[6].contains("%2F"));
    assert!(readable[7].contains("%1B"));
    assert_eq!(
        visible(
            &inline::Inline::parse("[样品](workspace:///a%23b%25%2B.csv)", Tone::Normal).wrap(40)
                [0]
            .text
        ),
        "样品 ‹a#b%+.csv›"
    );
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
            t.page(true);
        }
        t.latest();
        t.toggle_tools();
    }
}

#[test]
fn wide_and_narrow_tables_keep_their_values_and_align_by_cells() {
    use unicode_width::UnicodeWidthStr;
    let mut log = Transcript::default();
    log.push("Spirit\n| 样品 | 标记 | 效率 |\n|:---|:---:|---:|\n| 甲 | `a|b` | 9 |\n| **长波样品** | x\\|y | 71.25 |");
    let wide: Vec<_> = log.rows(32, 24).iter().map(|s| visible(s)).collect();
    assert_eq!(wide.len(), 5);
    assert_eq!(wide[2], "────────  ────  ─────");
    for row in [&wide[1], &wide[3], &wide[4]] {
        assert_eq!(row.width(), wide[2].width());
        assert!(!row.contains('│'));
    }
    assert!(wide[3].ends_with("     9") && wide[3].contains("a|b"));
    assert!(wide[4].contains("长波样品") && wide[4].ends_with("71.25"));
    let narrow = visible(&log.rows(12, 24).join("\n"));
    assert!(narrow.contains("效率  71.25"));
    assert!(narrow.contains("标记  x|y"));
    assert_eq!(narrow.matches("样品  ").count(), 2);
    for width in 2..48 {
        for line in log.rows(width, 120) {
            assert!(visible(&line).width() <= width, "{width}  {line}");
        }
    }
}

#[test]
fn roles_are_local_to_a_turn_and_code_and_human_input_stay_literal() {
    let mut log = Transcript::default();
    log.push("Human · local · #3\n## **我的问题**\nSpirit\n`code`");
    log.push("Orchestrator · #3\n## 答复\n- **含有**`字段`\n~~~rs\n**raw**\n~~~\nFile (current): data/一.csv\nFile (current): data/二.csv\nFile (snapshot old): data/三.csv");
    let text = visible(&log.rows(48, 80).join("\n"));
    assert!(text.contains("› You · #3") && !text.contains("local"));
    assert!(text.contains("## **我的问题**") && text.contains("`code`"));
    assert!(text.contains("◇ Orchestrator · #3") && !text.contains("Agent1"));
    assert!(text.contains("答复\n• 含有字段") && text.contains("│ **raw**"));
    assert!(!text.contains("~~~") && !text.contains("## 答复"));
    assert_eq!(text.matches("current").count(), 1);
    assert!(
        text.contains("snapshot")
            && !text.contains("snapshot old")
            && text.matches("data/").count() == 3
    );
}

#[test]
fn compact_cells_and_paths_wrap_without_splitting_a_measurement() {
    let mut log = Transcript::default();
    log.push("Spirit\n| 样品 | 拟合峰位 | 已测次数 | 下一步 |\n|---|---:|---:|---|\n| 样品 A | 1524.3 nm | 3 | 保留原始读数 |");
    let lines = log.rows(39, 32);
    assert_eq!(lines.len(), 4);
    assert!(visible(&lines[3]).contains("保留原始读数"));
    let link = inline::Inline::parse(
        "[查看测量数据](workspace:///Sessions/DEMO01/deliverables/测量%20B.csv)",
        Tone::Normal,
    );
    let lines = link.wrap(39);
    assert_eq!(lines.len(), 2);
    assert!(visible(&lines[1].text).contains("deliverables/测量 B.csv"));
}

#[test]
fn compact_file_groups_expand_without_mixing_sources_or_exposing_storage_keys() {
    let mut log = Transcript::default();
    log.push("Spirit\nReady.\nFile (snapshot key-one): a.pdf\nFile (snapshot key-one): b.md\nFile (snapshot key-one): c.csv\nFile (snapshot key-one): d.py\nFile (snapshot key-two): other.csv\nFile (snapshot): separate.csv\nFile (current): now.csv");
    for expanded in [false, true, false] {
        let text = visible(&log.rows(60, 80).join("\n"));
        assert_eq!(text.contains("d.py"), expanded);
        assert_eq!(text.contains("+2 more  F5 expand"), !expanded);
        assert!(text.contains("a.pdf") && text.contains("other.csv") && text.contains("now.csv"));
        assert!(text.contains("separate.csv") && !text.contains("key-"));
        log.toggle_tools();
    }
}

#[test]
fn live_replies_survive_scrollback_eviction_and_a_batched_finish() {
    for paint in [true, false] {
        let mut log = Transcript::default();
        log.stream("a", "Spirit", "第一段");
        log.stream("b", "Agent1", "报告");
        for _ in 0..2048 {
            log.push("note");
        }
        if paint {
            log.rows(80, 22);
        }
        log.stream("a", "Spirit", "第二段");
        log.finish("a");
        log.stream("b", "Agent1", "完成");
        log.finish("b");
        let rows = log.rows(80, 22).join("\n");
        assert!(rows.contains("第一段第二段"));
        assert!(rows.contains("报告完成"));
        assert_eq!(log.messages.len(), 2048);
    }
}

#[test]
fn appending_deltas_keeps_the_reading_anchor_and_does_not_mix_tool_runs() {
    let mut log = Transcript::default();
    for run in ["a", "b"] {
        for i in 0..4 {
            log.tool(run, &i.to_string(), run, ToolState::Succeeded);
        }
    }
    log.stream("a", "Spirit", "第一行");
    log.push("固定行\n第二行\n第三行");
    log.stream("b", "Agent1", "draft");
    let rows = log.rows(80, 20);
    assert_eq!(rows.join("\n").matches("1 earlier action").count(), 2);
    let anchor = rows.iter().position(|s| s == "固定行").unwrap();
    log.rows(80, 3);
    log.scroll(true, rows.len() - 3 - anchor);
    for width in [80, 80, 40] {
        log.stream("b", "Agent1", "text");
        log.stream("a", "Spirit", "\n测量值");
        assert_eq!(log.rows(width, 3), ["固定行", "第二行", "第三行"]);
    }
}
