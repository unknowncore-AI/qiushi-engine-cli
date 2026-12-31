mod inline;
mod markdown;
mod table;

use super::{clip, display, paint, width_of, ResearchApi, Tone, ToolState, Value, View};
use crate::research::terminal::surface;
use std::{collections::VecDeque, ops::Range, sync::mpsc, thread};

#[derive(Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Literal,
    Notice,
    Human,
    Answer {
        spirit: bool,
    },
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
            return Some((
                Kind::Answer {
                    spirit: actor == "Spirit",
                },
                format!("{mark} {actor}{optional}{suffix}"),
            ));
        }
    };
    Some((Kind::Human, format!("› {label}")))
}

// A formatted row keeps its position in the original text. This also lets a
// reader stay in the same paragraph when a stream completes or the pane resizes.
enum Style {
    Text(Tone),
    Human(usize),
    Folded(usize),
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
    run: Option<Box<markdown::Stream>>,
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
        if let Some(tool) = &self.tool {
            self.rows.clear();
            let tone = match tool.state {
                ToolState::Attention => Tone::Star,
                s if s != ToolState::Succeeded => Tone::Accent,
                _ => Tone::Muted,
            };
            if width >= 8 && self.text.len() > 2 {
                let head: String = self.text[..2].iter().collect();
                view.layout(&self.text[2..], 0, width - 4, 1);
                for (i, row) in view.rows.into_iter().enumerate() {
                    let body: String = self.text[2 + row.start..2 + row.end].iter().collect();
                    let line = if i == 0 {
                        format!("  {head}{}", clip(&body, width - 4))
                    } else {
                        format!("    {}", clip(&body, width - 4))
                    };
                    let start = if i == 0 { 0 } else { 2 + row.start };
                    self.rows
                        .push((start..2 + row.end, Style::Rendered(paint(tone, line))));
                }
            } else {
                view.layout(&self.text, 0, width, 1);
                for row in view.rows {
                    self.rows.push((row, Style::Text(tone)));
                }
            }
            self.dirty = false;
            return;
        }
        let fresh = self.run.is_none() || self.rows.is_empty();
        if fresh {
            self.rows.clear();
            if matches!(self.kind, Kind::Human | Kind::Answer { .. }) {
                let end = self.text.iter().position(|&c| c == '\n').unwrap();
                if human {
                    view.layout(&self.text[..end], 0, width, 1);
                    for row in view.rows.drain(..) {
                        self.rows.push((row, Style::Human(0)));
                    }
                } else {
                    let header: String = self.text[..end].iter().collect();
                    let split = header
                        .find(" (")
                        .or_else(|| header.find(" · "))
                        .unwrap_or(header.len());
                    let tone = if matches!(self.kind, Kind::Answer { spirit: false }) {
                        Tone::Heading
                    } else {
                        Tone::Brand
                    };
                    let mut head = inline::Inline::literal(&header[..split], tone);
                    head.push(&header[split..], Tone::Muted);
                    for piece in head.wrap(width) {
                        self.rows
                            .push((piece.start..piece.start, Style::Rendered(piece.text)));
                    }
                }
                start = end + 1;
            }
        }
        if let Some(stream) = &mut self.run {
            if matches!(self.kind, Kind::Answer { .. }) {
                start = stream.layout(&self.text, fresh.then_some(start), width, &mut self.rows);
                if start == self.text.len() {
                    self.dirty = false;
                    return;
                }
            } else if !fresh {
                start = self.rows.pop().unwrap().0.start;
            }
        }
        if self.run.is_none() && matches!(self.kind, Kind::Answer { .. } | Kind::Files) {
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
        if let Style::Folded(count) = style {
            let noun = if *count == 1 { "action" } else { "actions" };
            let label = format!("  … {count} earlier {noun}   F5 expand");
            return paint(Tone::Muted, clip(&label, width));
        }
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
        let Style::Text(tone) = style else {
            unreachable!()
        };
        paint(*tone, clip(&text, width))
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
            // Keep the previous row offsets until layout restores the reading position.
            self.chars -= msg.text.len();
            msg.text.clear();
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
            if matches!(message.kind, Kind::Answer { .. } | Kind::Files)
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
        let mut previous = None;
        let mut successes = 0;
        let mut next_folded: Option<&mut Option<usize>> = None;
        for msg in self.messages.iter_mut().rev() {
            if let Some(tool) = &mut msg.tool {
                tool.folded = None;
                if !self.expanded && tool.state == ToolState::Succeeded {
                    if previous != Some(tool.run.as_str()) {
                        successes = 0;
                        next_folded = None;
                        previous = Some(tool.run.as_str());
                    }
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
            .rposition(|m| m.run.as_ref().is_some_and(|r| r.id == id))
            .unwrap_or(self.messages.len());
        self.invalidate(at);
        if let Some(message) = self.messages.get_mut(at) {
            let before = message.text.len();
            message.append(text);
            self.chars += message.text.len() - before;
        } else {
            let mut message = Message::new(&format!("{actor}\n{text}"), true);
            message.run = Some(Box::new(markdown::Stream::new(id)));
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
            .rposition(|m| m.run.as_ref().is_some_and(|r| r.id == id))
        {
            let message = &mut self.messages[at];
            message.run = None;
            message.dirty = true;
            self.invalidate(at);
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
                ("include_work", "false".into()),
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
            let m = Message::new(&display::history_message(item, decisions), true);
            self.chars += m.text.len();
            self.messages.push_front(m);
        }
        self.invalidate(0);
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
                self.before = None;
                self.history_error = Some("Scrollback full · /history for more".into());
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
            // Anchor the first visible character across reflow or an earlier stream growing.
            let offset = self
                .top
                .and_then(|top| top.checked_sub(message.start))
                .filter(|&i| !message.rows.is_empty() && i <= message.rows.len())
                .map(|i| (i, message.rows.get(i).map_or(usize::MAX, |(r, _)| r.start)));
            if let Some(count) = message.tool.as_ref().and_then(|t| t.folded) {
                if offset.is_some() {
                    // A newly hidden action belongs to the preceding summary row.
                    anchor = Some(if count == 0 { start - 1 } else { start });
                }
                message.start = start;
                message.rows.clear();
                if count != 0 {
                    message.rows.push((0..0, Style::Folded(count)));
                    message.dirty = true; // Rewrap the original action on expansion.
                    start += 1;
                }
                continue;
            }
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
    }

    pub(super) fn continued_speaker(&self, width: usize) -> Option<String> {
        let top = self
            .top
            .unwrap_or_else(|| self.total.saturating_sub(self.height));
        let index = self
            .messages
            .partition_point(|m| m.start <= top)
            .checked_sub(1)?;
        let message = &self.messages[index];
        if !matches!(message.kind, Kind::Answer { .. } | Kind::Human)
            || top == message.start
            || top >= message.start + message.rows.len()
        {
            return None;
        }
        let name: String = message
            .text
            .iter()
            .take_while(|&&c| c != '\n')
            .take(width)
            .collect();
        Some(paint(
            Tone::Muted,
            clip(&format!("{name} · continued"), width),
        ))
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
    let body = "**成果：** [图](workspace:///Sessions/S/plots/%E5%9B%BE%201.csv) [图](workspace:///Sessions/S/raw/%E5%9B%BE%201.csv)\n```\n[code](workspace:///a/b)\n```\nx**2 + y**2\n[x](workspace:///a%2Fb)\n[y](workspace:///a%1B%5B) [gain](workspace:///a/%23A%20%2850%25%29.csv) [z](workspace:///a%5Cb)";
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
    assert!(visible(&readable[7]).contains("gain ‹a/#A (50%).csv›"));
    assert!(readable[7].contains("%5C"));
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
fn folded_tool_rows_anchor_updates_resize_and_expansion() {
    let mut log = Transcript::default();
    log.push("Before\nLong history\nOther text");
    for i in 1..=6 {
        log.tool(
            "r",
            &i.to_string(),
            &format!("read sample {i}"),
            ToolState::Succeeded,
        );
    }
    log.push("Following\nmore\nand more");
    let rows = log.rows(50, 24);
    let top = rows
        .iter()
        .position(|s| s.contains("3 earlier actions"))
        .unwrap();
    log.rows(50, 3);
    log.scroll(true, rows.len() - 3 - top);
    assert!(log.rows(50, 3)[0].contains("3 earlier actions"));
    log.tool("r", "7", "fit", ToolState::Active);
    assert!(log.rows(50, 3)[0].contains("3 earlier actions"));
    assert!(log.rows(32, 3)[0].contains("3 earlier actions"));
    log.toggle_tools();
    assert!(log.rows(32, 3)[0].contains("read sample 1"));
    log.scroll(false, 1);
    assert!(log.rows(32, 3)[0].contains("read sample 2"));
    log.toggle_tools();
    assert!(log.rows(32, 3)[0].contains("3 earlier actions"));
}

#[test]
fn completing_a_tool_preserves_its_position_while_reading() {
    let mut log = Transcript::default();
    log.push("Before\nLong history");
    log.tool("r", "1", "read data", ToolState::Active);
    log.push("Following\nmore\nand more");
    log.rows(40, 2);
    log.scroll(true, 3);
    assert!(log.rows(40, 2)[0].contains("read data"));
    log.tool("r", "1", "read data · denied", ToolState::Attention);
    assert!(log.rows(40, 2)[0].contains("read data · denied"));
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
    assert_eq!(visible(&first[1]).trim(), "measurement-33");
    let page =
        json!({"items":(2..33).map(message).collect::<Vec<_>>(),"has_more":true,"next_before":2});
    t.prepend(&page, &Value::Null).unwrap();
    assert_eq!(t.rows(60, 5), first);
    assert_eq!(t.before, Some(2));
    assert!(t.prepend(&page, &Value::Null).is_err());
    t.scroll(true, 3);
    assert_eq!(visible(&t.rows(60, 5)[1]).trim(), "measurement-32");
    t.latest();
    t.prepend(
        &json!({"items":[message(1)],"has_more":false}),
        &Value::Null,
    )
    .unwrap();
    assert_eq!(
        visible(t.rows(42, 5).last().unwrap()).trim(),
        "measurement-112"
    );
    assert!(!t.scrolled());
    assert_eq!(t.before, None);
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
fn a_live_reply_formats_closed_blocks_without_reinterpreting_code_or_waiting_for_finish() {
    let mut t = Transcript::default();
    let mut all = String::new();
    let mut send = |part: &str, t: &mut Transcript| {
        all.push_str(part);
        t.stream("run", "Spirit", part);
        visible(&t.rows(44, 100).join("\n"))
    };
    send("## 峰值\n", &mut t);
    let live = send("\n**候选**\n\n| A | B |\n|--|--|\n| 2 | 3 |", &mut t);
    assert!(live.contains("峰值") && !live.contains("##") && !live.contains("**"));
    assert!(live.contains("| 2 | 3 |"));
    let live = send("\n\n~~~py\n\n**literal**\n\n", &mut t);
    assert!(live.contains("**literal**") && !live.contains("| 2 | 3 |"));
    send("~~~\n> 一\n>\n> 二\n\n", &mut t);
    for delta in ["长", "度", " 42 ", "nm"] {
        send(delta, &mut t);
    }
    let mut saved = Transcript::default();
    saved.push(&format!("Spirit\n{all}"));
    for width in [44, 24, 65] {
        let live = t.rows(width, 100);
        assert!(live.iter().any(|line| visible(line) == "│"));
        assert_eq!(live, saved.rows(width, 100));
    }
    t.finish("run");
    assert_eq!(t.rows(65, 100), saved.rows(65, 100));
}

#[test]
fn separate_tools_and_speakers_remain_identifiable_in_scrollback() {
    let mut t = Transcript::default();
    for run in ["first", "second"] {
        for i in 0..3 {
            t.tool(run, &i.to_string(), "read sample", ToolState::Succeeded);
        }
    }
    assert_eq!(t.rows(60, 20).join("\n").matches("read sample").count(), 6);
    t.push(&format!("Constructor\n{}", "Data point\n".repeat(30)));
    t.rows(40, 8);
    assert!(t.continued_speaker(40).unwrap().contains("Constructor"));
    t.rows(40, 50);
    assert!(t.continued_speaker(40).is_none());
}

#[test]
fn chinese_prose_after_a_sample_name_uses_the_whole_line() {
    let text = "样品 B 的峰向长波方向移动。还不能归因于材料差异，两组测量之间缺少校准记录。";
    let rows = inline::Inline::parse(text, Tone::Normal).wrap(72);
    assert_eq!(rows.len(), 2);
    assert!(rows[0].width >= 70);
    assert_eq!(rows[0].text.clone() + &rows[1].text, text);
}

#[test]
fn inline_triple_backticks_indented_code_quotes_and_wrapped_tools_keep_their_structure() {
    let body = "```python -m pytest``` 无需重装。\n\n## 校准结论\n    # 缩进代码中的注释\n    ---\n>第一段引用\n>   \n> 第二段引用\n\n待复测";
    let mut live = Transcript::default();
    live.stream("r", "Orchestrator · #3", body);
    let streamed: Vec<_> = live.rows(44, 40).into_iter().map(|s| visible(&s)).collect();
    assert_eq!(streamed[0], "◇ Orchestrator · #3");
    assert!(streamed
        .iter()
        .any(|s| s.contains("python -m pytest 无需重装。")));
    assert!(streamed.iter().any(|s| s == "校准结论"));
    assert!(streamed.iter().any(|s| s == "    # 缩进代码中的注释"));
    assert!(streamed.iter().any(|s| s == "    ---"));
    assert!(streamed.iter().any(|s| s == "│ 第一段引用"));
    assert!(streamed.iter().any(|s| s == "│"));
    assert!(streamed.iter().any(|s| s == "│ 第二段引用"));
    assert!(streamed.iter().any(|s| s == "待复测"));
    assert!(!streamed.iter().any(|s| s.contains("╭─")));
    live.finish("r");
    let finished: Vec<_> = live.rows(44, 40).into_iter().map(|s| visible(&s)).collect();
    assert_eq!(streamed, finished);

    let mut tools = Transcript::default();
    tools.tool(
        "t",
        "1",
        "read Sessions/DEMO01/deliverables/spectrum_calibrated.csv",
        ToolState::Succeeded,
    );
    let wrapped: Vec<_> = tools
        .rows(28, 10)
        .into_iter()
        .map(|s| visible(&s))
        .collect();
    assert!(wrapped[0].starts_with("  ✓ read "));
    assert!(wrapped[1].starts_with("    "));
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
