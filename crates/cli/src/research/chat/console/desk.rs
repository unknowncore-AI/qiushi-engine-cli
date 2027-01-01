//! Full-screen destinations. Each owns its input and asynchronous response.
//! The only way out to another study is an explicit selection, never a chat command.
use super::{
    clip, display, paint,
    projects::{self, Item},
    resources::{self, Area},
    side, ResearchApi, Result, Tone, View,
};
use crate::research::{
    scope::{self, ScopeArgs},
    terminal::{clip_with_room, composer, selected},
    Value,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{
    collections::BTreeMap,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(super) enum Place {
    #[default]
    Chat,
    Study,
    Observer,
    Progress,
    Files,
    Results,
    Calls,
    Sessions,
    Projects,
    Knowledge,
    Extensions,
    Environments,
    Schedules,
    Chooser,
}
use Place::*;

pub(super) const MAIN: &[Place] = &[Chat, Study, Observer, Progress, Files, Results];
const DESTINATIONS: &[(Place, &str, &str)] = &[
    (Chat, "Chat", "Main conversation"),
    (Study, "Trajectory", "Steps and decisions"),
    (Observer, "Observer", "Ask Copilot"),
    (Progress, "Progress", "Findings and plans"),
    (Files, "Files", "Browse study files"),
    (Results, "Results", "Deliverables, plots"),
    (Calls, "Tools", "Calls and outcomes"),
    (Sessions, "Sessions", "Open or start"),
    (Projects, "Projects", "Choose or create"),
    (Knowledge, "Knowledge", "Sources, passages"),
    (Extensions, "Extensions", "Skills and plugins"),
    (Environments, "Environments", "Available runtimes"),
    (Schedules, "Schedules", "Scheduled tasks"),
];

impl Place {
    pub(super) fn label(self) -> &'static str {
        DESTINATIONS
            .iter()
            .find(|x| x.0 == self)
            .map_or("Views", |x| x.1)
    }
    fn shortcut_and_terms(self) -> (&'static str, &'static str) {
        match self {
            Chat => ("", "主研究 对话 聊天"),
            Study => ("F2", "研究 轨迹 步骤 智能体"),
            Observer => ("F7", "旁路 观测 提问 separately"),
            Progress => ("F8", "进度 进展 报告 next steps"),
            Files => ("F3", "文件 目录"),
            Results => ("F4", "成果 结果 表格 曲线"),
            Calls => ("F6", "工具 调用"),
            Sessions => ("", "会话 切换 study"),
            Projects => ("", "项目"),
            Knowledge => ("", "知识库 资料"),
            Extensions => ("", "扩展 插件"),
            Environments => ("", "环境 解释器"),
            Schedules => ("", "定时任务 计划"),
            Chooser => ("F1", "视图"),
        }
    }
    fn area(self) -> Option<Area> {
        Some(match self {
            Knowledge => Area::Knowledge,
            Extensions => Area::Extensions,
            Environments => Area::Environments,
            Schedules => Area::Schedules,
            _ => return None,
        })
    }
    fn group(self) -> &'static str {
        match self {
            Sessions | Projects => "Studies",
            p if p.area().is_some() => "Workspace",
            _ => "Research",
        }
    }
    pub(super) fn shortcut(self) -> &'static str {
        self.shortcut_and_terms().0
    }
    pub(super) fn auxiliary(self) -> bool {
        !matches!(self, Chat | Study | Files | Results | Calls)
    }
    fn list(self) -> bool {
        matches!(self, Chooser | Projects | Sessions)
    }
    pub(super) fn command(line: &str) -> Option<Self> {
        Some(match line {
            "/views" => Chooser,
            "/study" => Study,
            "/observe" => Observer,
            "/progress" => Progress,
            "/trace" => Calls,
            "/files" => Files,
            "/results" => Results,
            "/sessions" | "/switch" => Sessions,
            "/projects" => Projects,
            "/knowledge" => Knowledge,
            "/extensions" => Extensions,
            "/env" => Environments,
            "/schedules" => Schedules,
            _ => return None,
        })
    }
}

pub(super) enum Action {
    Show(Place),
    Open(String),
    New(Option<Item>),
}

#[derive(Default)]
struct Editor {
    chars: Vec<char>,
    cursor: usize,
    // The live draft and each edited question have independent retry identities.
    unconfirmed: BTreeMap<Option<usize>, Question>,
    view: View,
    indent: usize,
    questions: Vec<String>,
    recall: Option<super::Recall>,
}
impl Editor {
    fn has_draft(&self) -> bool {
        !self.chars.is_empty() || self.recall.is_some() || !self.unconfirmed.is_empty()
    }
    fn position(&self) -> Option<usize> {
        self.recall.as_ref().and_then(|r| r.index)
    }
    fn pending_history(&self) -> bool {
        self.unconfirmed.keys().any(Option::is_some)
    }
    fn text(&self) -> String {
        self.chars.iter().collect()
    }
    fn retry(&self) -> Option<&Question> {
        self.unconfirmed
            .get(&self.position())
            .filter(|question| question.text.chars().eq(self.chars.iter().copied()))
    }
    fn insert(&mut self, s: &str) {
        self.view.column = None;
        super::paste_text(&mut self.chars, &mut self.cursor, s);
    }
    fn edit(&mut self, key: KeyEvent, place: Place) -> bool {
        self.view.column = None;
        if place == Observer {
            return super::edit_text(&mut self.chars, &mut self.cursor, key);
        }
        // Filters and names are single fields. Ctrl+U clears the entire field.
        match key.code {
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                *self = Self::default()
            }
            KeyCode::Char(_)
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                return false
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.chars.len(),
            _ => return super::edit_text(&mut self.chars, &mut self.cursor, key.code.into()),
        }
        true
    }
    fn recall_question(&mut self, lines: &[(Tone, String)], older: bool) {
        if let Some(cursor) = self.view.vertical(&self.chars, self.cursor, older) {
            self.cursor = cursor;
            return;
        }
        // Freeze this user's visible questions only during recall. Background
        // refreshes and switching studies must not move the draft underneath it.
        if self.recall.is_none() && older && !self.pending_history() {
            self.questions = lines
                .iter()
                .filter(|(tone, _)| matches!(tone, Tone::Question))
                .map(|(_, text)| text.clone())
                .collect();
        }
        super::Recall::navigate(
            &self.questions,
            &mut self.recall,
            &mut self.chars,
            &mut self.cursor,
            older,
            false,
        );
        self.view.column = None;
        if self.recall.is_none() && !self.pending_history() {
            self.questions.clear();
        }
    }

    fn render(
        &mut self,
        prompt: &str,
        placeholder: &str,
        width: usize,
        height: usize,
    ) -> (Vec<String>, (usize, usize)) {
        let prompt = if width > prompt.width() + 5 {
            prompt
        } else if width > 4 {
            "> "
        } else {
            ""
        };
        let room = width.saturating_sub(prompt.width()).max(1);
        self.indent = prompt.width();
        let view = &mut self.view;
        view.layout(
            &self.chars,
            self.cursor,
            room.saturating_sub(1).max(1),
            height,
        );
        let col =
            prompt.width() + super::width_of(&self.chars[view.rows[view.row].start..self.cursor]);
        let mut rows = vec![];
        let indent = " ".repeat(prompt.width());
        for range in view.rows.iter().skip(view.top).take(height) {
            let prefix = if rows.is_empty() { prompt } else { &indent };
            let value = self.chars[range.clone()]
                .iter()
                .map(|&ch| if ch == '\t' { '⇥' } else { ch })
                .collect::<String>();
            let empty = self.chars.is_empty();
            rows.push(composer(
                prefix,
                if empty { placeholder } else { &value },
                width,
                empty,
            ));
        }
        (
            rows,
            (col.min(width.saturating_sub(1)), view.row - view.top),
        )
    }
}

enum Data {
    Catalog(resources::Catalog, PageTurn),
    Lines(Vec<(Tone, String)>),
    List(Vec<Item>),
    Created(Item),
    Conversation(side::Thread, Option<u64>),
    Sent(Option<String>),
    Stopped,
}
#[derive(Clone, Copy)]
enum PageTurn {
    Stay,
    Forward,
    Back,
}

enum Request {
    Read,
    OpenThread(Option<u64>),
    Browse(PageTurn),
    Ask(Question),
    Stop(String),
    Create(projects::Creation),
}

#[derive(Clone)]
struct Question {
    text: String,
    command_id: String,
}

type Response = mpsc::Receiver<std::result::Result<Data, String>>;

pub(super) struct ObserverDraft {
    editor: Editor,
    other: Option<Editor>,
    submission: Option<Response>,
    reading: Option<ObserverReading>,
}

struct ObserverReading {
    last_id: String,
    before: Option<u64>,
    width: usize,
    row: usize,
}

pub(super) struct ProjectDraft(Box<Page>);

#[derive(Default)]
struct Page {
    catalog: Option<resources::Catalog>,
    // Each entry locates the next page and the row to restore when going back.
    trail: Vec<(String, usize)>,
    detail: Option<usize>,
    editor: Editor,
    items: Vec<Item>,
    selection_lost: bool,
    lines: Vec<(Tone, String)>,
    layout: Vec<String>,
    width: usize,
    position: usize,
    span: usize,
    query: String,
    notice: String,
    pending: Option<Response>,
    other: Option<Editor>,
    creation: Option<projects::Creation>,
    submitting: bool,
    older: Option<u64>,
    before: Option<u64>,
    last_id: Option<String>,
    restore: Option<ObserverReading>,
    running_id: Option<String>,
    next_poll: Option<Instant>,
    follow: bool,
    open_answer: Option<usize>,
}
impl Page {
    fn cursor(&self, turn: PageTurn) -> Option<&str> {
        match turn {
            PageTurn::Forward => self.catalog.as_ref()?.next.as_deref(),
            PageTurn::Stay => self.trail.last().map(|(key, _)| key.as_str()),
            PageTurn::Back => self.trail.iter().rev().nth(1).map(|(key, _)| key.as_str()),
        }
    }

    fn accept_catalog(&mut self, mut catalog: resources::Catalog, turn: PageTurn) {
        // Commit navigation only after a successful read, so a retry starts at the same row.
        match turn {
            PageTurn::Forward => {
                if let Some(key) = self.catalog.as_mut().and_then(|c| c.next.take()) {
                    self.trail.push((key, self.position));
                    self.position = 0;
                }
            }
            PageTurn::Back => self.position = self.trail.pop().map_or(0, |(_, row)| row),
            PageTurn::Stay => {}
        }
        if let Some(next) = &catalog.next {
            if self.trail.iter().any(|(key, _)| key == next) {
                catalog.next = None;
            }
        }
        self.position = self.position.min(catalog.entries.len().saturating_sub(1));
        self.catalog = Some(catalog);
        self.detail = None;
        self.lines.clear();
        self.width = 0;
    }

    fn turn(&self, key: KeyCode) -> Option<PageTurn> {
        match key {
            KeyCode::PageDown
                if self.position + 1 >= self.entries().len()
                    && self.cursor(PageTurn::Forward).is_some() =>
            {
                Some(PageTurn::Forward)
            }
            KeyCode::PageUp if self.position == 0 && !self.trail.is_empty() => Some(PageTurn::Back),
            _ => None,
        }
    }

    fn ask_request(&mut self) -> Option<Request> {
        if self.submitting {
            return None;
        }
        if self.running_id.is_some() || self.before.is_some() || self.next_poll.is_some() {
            self.notice = "Read the latest answer before asking again.".into();
            return None;
        }
        if self.editor.chars.iter().all(|ch| ch.is_whitespace()) {
            return None;
        }
        // Supersede only a refresh GET. A late read must not hide the send.
        self.pending = None;
        // The request owns this question. Further input belongs to a new draft,
        // even if confirmation arrives after a switch to another study.
        Some(Request::Ask(self.question()))
    }

    fn stop_request(&mut self) -> Option<Request> {
        if self.submitting || self.before.is_some() {
            return None;
        }
        let id = self.running_id.clone()?;
        // Supersede a polling GET. Its late result cannot retarget this request.
        self.pending = None;
        Some(Request::Stop(id))
    }

    fn swap_draft(&mut self) {
        let mut other = self.other.take().unwrap_or_default();
        std::mem::swap(&mut self.editor, &mut other);
        self.other = other.has_draft().then_some(other);
    }

    fn retry_id(&self) -> Option<&str> {
        self.editor
            .retry()
            .or_else(|| self.other.as_ref()?.retry())
            .map(|q| q.command_id.as_str())
    }

    fn accept_receipt(&mut self, command: &str) {
        if self.editor.retry().is_some_and(|q| q.command_id == command) {
            self.swap_draft();
        }
        if self
            .other
            .as_ref()
            .and_then(Editor::retry)
            .is_some_and(|q| q.command_id == command)
        {
            self.confirm_question();
            self.follow = true;
        }
    }

    fn confirm_question(&mut self) {
        let Some(mut sent) = self.other.take() else {
            return;
        };
        let position = sent.position();
        sent.unconfirmed.remove(&position);
        let (chars, cursor) = super::Recall::submitted(&mut sent.recall);
        // Keep a stable question list while any original command is unresolved.
        if !sent.pending_history() {
            if sent.recall.is_some() {
                sent.questions.push(sent.text());
                super::Recall::limit(&mut sent.questions, &mut sent.recall);
            } else {
                sent.questions.clear();
            }
        }
        sent.chars = chars;
        sent.cursor = cursor;
        if !sent.has_draft() {
            return;
        }
        if !self.editor.has_draft() {
            self.editor = sent;
        } else {
            // The user has already started another question. Ctrl+P still
            // reaches the original draft without taking the new one's focus.
            self.other = Some(sent);
        }
    }

    fn question(&mut self) -> Question {
        // A lost reply can leave two drafts. The retry ID travels with the
        // original question, even when the user edits the next one first.
        let question = if let Some(retry) = self.editor.retry() {
            retry.clone()
        } else {
            let question = Question {
                text: self.editor.text(),
                command_id: crate::id(None),
            };
            let position = self.editor.position();
            self.editor.unconfirmed.insert(position, question.clone());
            question
        };
        self.swap_draft();
        question
    }

    fn rows(&mut self, place: Place, w: usize, h: usize) -> Vec<String> {
        if self.width != w {
            if !self.lines.is_empty() {
                if let Some(saved) = self.restore.take().filter(|saved| {
                    saved.width == w && self.last_id.as_ref() == Some(&saved.last_id)
                }) {
                    self.position = saved.row;
                    self.follow = false;
                    self.open_answer = None;
                }
            }
            self.layout.clear();
            self.width = w;
            let mut view = View::default();
            let labels = if self.detail.is_some() {
                self.lines
                    .iter()
                    .skip(1)
                    .filter_map(|(_, s)| s.split_once("  "))
                    .map(|(key, _)| key.width() + 2)
                    .max()
                    .unwrap_or(0)
            } else {
                0
            };
            for (i, (tone, line)) in self.lines.iter().enumerate() {
                if self.open_answer == Some(i) {
                    // Keep the question in view when possible, but start a long answer
                    // at its heading even when the question itself spans many screens.
                    self.position = self.layout.len().saturating_sub(3.min(h / 4));
                    self.follow = false;
                    self.open_answer = None;
                }
                if matches!(tone, Tone::Reply) {
                    super::transcript::reply(line, w, &mut self.layout);
                    continue;
                }
                let mut text = line.as_str();
                let mut prefix = String::new();
                let mut indent = 0;
                if matches!(tone, Tone::Question) && w >= 6 {
                    indent = 2;
                    prefix = "  ".to_owned();
                } else if i > 0 && labels > 0 {
                    if let Some((key, value)) = line.split_once("  ") {
                        text = value;
                        if labels <= w / 2 {
                            prefix = paint(Tone::Muted, format!("{key:<labels$}"));
                            indent = labels;
                        } else {
                            self.layout.push(paint(Tone::Muted, clip(key, w)));
                        }
                    }
                } else if place == Progress && w > 8 && line.starts_with("  ") {
                    let bullet = ["✓ ", "› ", "! ", "· "]
                        .into_iter()
                        .find(|&m| line[2..].starts_with(m))
                        .unwrap_or("");
                    indent = 2 + bullet.width();
                    prefix = paint(*tone, format!("  {bullet}"));
                    text = &line[2 + bullet.len()..];
                }
                let room = w.saturating_sub(indent);
                let expanded;
                if self.detail.is_some() && text.contains('\t') {
                    expanded = resources::expand_tabs(text, room);
                    text = &expanded;
                }
                let chars: Vec<_> = text.chars().collect();
                view.layout(&chars, 0, room.max(1), usize::MAX);
                for (row, range) in view.rows.iter().enumerate() {
                    let (text, left) =
                        clip_with_room(&chars[range.clone()].iter().collect::<String>(), room);
                    let lead = if row == 0 {
                        std::mem::take(&mut prefix)
                    } else {
                        " ".repeat(indent)
                    };
                    if matches!(tone, Tone::Question) {
                        let pad = " ".repeat(left);
                        self.layout
                            .push(crate::research::terminal::surface(&format!(
                                "{lead}{text}{pad}"
                            )));
                    } else {
                        self.layout.push(lead + &paint(*tone, text));
                    }
                }
            }
        }
        let total = self.layout.len();
        let paged = total > h && h >= 4;
        self.span = h - usize::from(paged);
        let last = total.saturating_sub(self.span);
        self.position = if self.follow {
            last
        } else {
            self.position.min(last)
        };
        let mut rows: Vec<_> = self
            .layout
            .iter()
            .skip(self.position)
            .take(self.span)
            .cloned()
            .collect();
        if paged {
            let first = self.position + 1;
            let end = self.position + self.span;
            let keys = if first == 1 {
                "PgDn ↓"
            } else if end == total {
                "PgUp ↑"
            } else {
                "PgUp ↑   PgDn ↓"
            };
            rows.push(paint(
                Tone::Muted,
                clip(&format!("{first}–{end} / {total}   {keys}"), w),
            ));
        }
        rows
    }
    fn replace_items(&mut self, items: Vec<Item>) {
        let previous = std::mem::replace(&mut self.items, items);
        if previous.is_empty() || self.creation.is_some() {
            return;
        }
        // The user may have scrolled or filtered while the refresh was in flight.
        let needle = self.editor.text().to_lowercase();
        let Some(selected) = previous
            .iter()
            .filter(|i| i.matches(&needle))
            .nth(self.position)
        else {
            return;
        };
        if let Some(next) = self
            .items
            .iter()
            .filter(|i| i.matches(&needle))
            .position(|i| i.id == selected.id)
        {
            self.position = next;
        } else {
            self.position = 0;
            self.selection_lost = true;
            self.notice = "Selection no longer listed. Choose again.".into();
        }
    }
    fn entries(&self) -> &[resources::Entry] {
        self.catalog.as_ref().map_or(&[], |c| &c.entries)
    }
    fn list(&self, place: Place) -> Vec<usize> {
        let needle = if self.creation.is_some() {
            String::new()
        } else {
            self.editor.text().to_lowercase()
        };
        let matches = |s: &str| needle.is_empty() || s.to_lowercase().contains(&needle);
        if place.area().is_some() {
            (0..self.entries().len()).collect()
        } else if place == Chooser {
            DESTINATIONS
                .iter()
                .enumerate()
                .filter(|(_, (target, name, desc))| {
                    let (key, words) = target.shortcut_and_terms();
                    matches(name) || matches(desc) || matches(key) || matches(words)
                })
                .map(|(i, _)| i)
                .collect()
        } else {
            self.items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.matches(&needle))
                .map(|(i, _)| i)
                .collect()
        }
    }
    fn choice(&self, place: Place, i: usize) -> (&str, &str) {
        match place {
            Chooser => {
                let (_, name, desc) = DESTINATIONS[i];
                (name, desc)
            }
            Projects => (&self.items[i].label, ""),
            _ => {
                let entry = &self.entries()[i];
                (&entry.label, &entry.meta)
            }
        }
    }
    fn render_list(&self, place: Place, choices: &[usize], w: usize, rows: &mut Vec<String>) {
        let top = self
            .position
            .saturating_sub(self.span / 2)
            .min(choices.len().saturating_sub(self.span));
        let visible = choices.iter().enumerate().skip(top).take(self.span);
        if place == Sessions {
            let room = w.saturating_sub(2).min(100);
            for (index, &i) in visible {
                let item = &self.items[i];
                let active = index == self.position;
                let marker = if active {
                    paint(Tone::Brand, "› ")
                } else {
                    "  ".into()
                };
                rows.push(
                    marker
                        + &projects::study_row(&item.id, &item.label, &item.status, room, active),
                );
            }
            return;
        }
        // Headings never displace a destination or count as a selectable row.
        let grouped = place == Chooser && self.span >= choices.len() + 3;
        let gaps = place == Chooser && self.span >= choices.len() + if grouped { 5 } else { 2 };
        let mut group = "";
        let widest = choices
            .iter()
            .map(|&i| self.choice(place, i).0.width())
            .max()
            .unwrap_or(0);
        let column = if place == Chooser {
            14
        } else {
            (widest + 2).min(w / 2).min(48)
        };
        let note_start = column + 2;
        let last_column = match place {
            Extensions | Knowledge => {
                note_start
                    + self
                        .entries()
                        .iter()
                        .map(|e| e.meta.width())
                        .max()
                        .unwrap_or(0)
                    + 2
            }
            _ => w,
        };
        for (index, &i) in visible {
            if grouped || gaps {
                let next = DESTINATIONS[i].0.group();
                if next != group {
                    if gaps && !group.is_empty() {
                        rows.push(String::new());
                    }
                    if grouped {
                        rows.push(paint(Tone::Title, clip(next, w)));
                    }
                    group = next;
                }
            }
            let active = index == self.position && self.creation.is_none();
            let (name, note) = self.choice(place, i);
            let key = if place == Chooser {
                DESTINATIONS[i].0.shortcut()
            } else {
                ""
            };
            let show_note = w >= note_start + 8;
            let show_key = !key.is_empty() && w >= note_start + key.width();
            let room = if (show_note && !note.is_empty()) || show_key {
                column
            } else {
                w
            };
            let marker = if active { "›" } else { " " };
            let title = clip(&format!("{marker} {name}"), room);
            let mut used = title.width();
            let mut line = if active { selected(&title) } else { title };
            let mut append = |column: usize, text: &str| {
                if text.is_empty() || column >= w || column < used {
                    return;
                }
                line.push_str(&" ".repeat(column - used));
                let value = clip(text, w - column);
                used = column + value.width();
                let tone = if active && place == Chooser && column == note_start {
                    Tone::Brand
                } else {
                    Tone::Muted
                };
                line.push_str(&paint(tone, value));
            };
            if place == Chooser {
                // Shortcuts stay aligned and visible before the optional description.
                if show_key {
                    append(note_start, key);
                }
                if w >= note_start + 12 {
                    append(note_start + 4, note);
                }
            } else if show_note {
                append(note_start, note);
                if matches!(place, Extensions | Knowledge) && last_column + 14 <= w {
                    append(last_column, &self.entries()[i].preview);
                }
            }
            rows.push(line);
        }
    }
    fn scroll(&mut self, key: KeyCode, place: Place) {
        use KeyCode::*;
        let n = if place.list() || place.area().is_some() && self.detail.is_none() {
            self.list(place).len().saturating_sub(1)
        } else {
            self.layout.len().saturating_sub(self.span)
        };
        let stride = self.span.saturating_sub(1).max(1);
        let i = self.position;
        self.position = match key {
            Up => i.saturating_sub(1),
            Down => i.saturating_add(1),
            PageUp => i.saturating_sub(stride),
            PageDown => i.saturating_add(stride),
            Home => 0,
            End => n,
            _ => return,
        }
        .min(n);
        self.open_answer = None;
        self.follow = place == Observer && self.position == n && self.running_id.is_some();
    }
}

pub(super) struct Desk {
    api: ResearchApi,
    id: String,
    scope: Value,
    pages: BTreeMap<Place, Page>,
    project: Option<Item>,
    pub(super) back: Place,
}
impl Desk {
    pub(super) fn new(api: &ResearchApi, session: &Value) -> Self {
        Self {
            api: api.clone(),
            id: super::super::field(session, "id").into(),
            scope: session["scope"].clone(),
            pages: BTreeMap::new(),
            project: None,
            back: Chat,
        }
    }
    pub(super) fn take_observer(&mut self) -> Option<ObserverDraft> {
        let page = self.pages.remove(&Observer)?;
        let reading = page.restore.or_else(|| {
            if page.submitting || page.running_id.is_some() || page.follow && page.before.is_none()
            {
                return None;
            }
            Some(ObserverReading {
                last_id: page.last_id?,
                before: page.before,
                width: page.width,
                row: page.position,
            })
        });
        if !page.editor.has_draft() && page.other.is_none() && !page.submitting && reading.is_none()
        {
            return None;
        }
        // Keep in-flight writes with this study. A read is refreshed on re-entry.
        Some(ObserverDraft {
            editor: page.editor,
            other: page.other,
            submission: if page.submitting { page.pending } else { None },
            reading,
        })
    }
    pub(super) fn restore_observer(&mut self, draft: ObserverDraft) {
        let page = self.pages.entry(Observer).or_default();
        page.editor = draft.editor;
        page.other = draft.other;
        page.submitting = draft.submission.is_some();
        page.pending = draft.submission;
        page.before = draft.reading.as_ref().and_then(|saved| saved.before);
        page.restore = draft.reading;
    }
    pub(super) fn take_project(&mut self) -> Option<ProjectDraft> {
        let page = self.pages.remove(&Projects)?;
        page.creation.as_ref()?;
        Some(ProjectDraft(Box::new(page)))
    }
    pub(super) fn restore_project(&mut self, draft: ProjectDraft) {
        self.pages.insert(Projects, *draft.0);
    }
    pub(super) fn sessions_notice(&mut self, notice: String) {
        self.pages.entry(Sessions).or_default().notice = notice;
    }
    pub(super) fn enter(&mut self, place: Place, from: Place) {
        if place == Chooser {
            self.back = from;
            let page = self.pages.entry(Chooser).or_default();
            *page = Page::default();
            page.position = DESTINATIONS.iter().position(|d| d.0 == from).unwrap_or(0);
            return;
        }
        if !place.auxiliary() || from == Chooser && self.back == place {
            return;
        }
        if place == Sessions && from != Projects {
            self.project = None;
            self.pages.remove(&Sessions);
        }
        let page = self.pages.entry(place).or_default();
        if place == Knowledge {
            // Another client may have moved this study while we were away.
            // Keep the search, but detach any read from the previous project.
            page.pending = None;
            page.trail.clear();
            page.position = 0;
        } else if page.detail.is_some() {
            return;
        }
        if place == Observer && page.lines.is_empty() {
            page.follow = true;
        }
        if page.creation.is_none() {
            self.start(place, Request::Read);
        }
    }
    fn start(&mut self, place: Place, request: Request) {
        let page = self.pages.entry(place).or_default();
        if page.pending.is_some() {
            return;
        }
        if place.area().is_some() && !matches!(request, Request::Browse(_)) {
            page.catalog = None;
            page.detail = None;
            page.lines.clear();
            page.width = 0;
        }
        let api = self.api.clone();
        let id = self.id.clone();
        let scope = self.scope.clone();
        let query = page.query.clone();
        let turn = match request {
            Request::Browse(turn) => turn,
            _ => PageTurn::Stay,
        };
        let cursor = page.cursor(turn).map(str::to_owned);
        let project = self.project.as_ref().map(|p| p.id.clone());
        let before = match request {
            Request::OpenThread(before) => before,
            _ => page.before,
        };
        let confirm = match (&request, place) {
            (Request::Read | Request::OpenThread(None), Observer) => {
                page.retry_id().map(str::to_owned)
            }
            _ => None,
        };
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = matches!(
            request,
            Request::Ask(_) | Request::Stop(_) | Request::Create(_)
        );
        page.notice.clear();
        page.next_poll = None;
        thread::spawn(move || {
            let run = || -> Result<Data> {
                match request {
                    Request::Ask(question) => {
                        return side::ask(
                            &api,
                            &id,
                            side::Channel::Discuss,
                            &question.text,
                            question.command_id.clone(),
                        )
                        .map(Data::Sent)
                        .or_else(|error| {
                            side::read_thread(&api, &id, None, Some(&question.command_id))
                                .ok()
                                .filter(|thread| thread.confirmed_command_id.is_some())
                                .map(|thread| Data::Conversation(thread, None))
                                .ok_or(error)
                        });
                    }
                    Request::Stop(answer) => {
                        side::stop(&api, &id, &answer)?;
                        return Ok(Data::Stopped);
                    }
                    _ => {}
                }
                match place {
                    Observer => Ok(Data::Conversation(
                        side::read_thread(&api, &id, before, confirm.as_deref())?,
                        before,
                    )),
                    Progress => Ok(Data::Lines(side::load(&api, &id, side::Channel::Observe)?)),
                    Sessions | Projects => {
                        let owner = scope::from_record(&scope)?;
                        let args = ScopeArgs {
                            user: Some(owner.user_id),
                            workspace: Some(owner.workspace_id),
                            project: None,
                        };
                        if let Request::Create(creation) = request {
                            return Ok(Data::Created(creation.submit(&api, &args)?));
                        }
                        if place == Projects {
                            Ok(Data::List(projects::projects(&api, &args)?))
                        } else {
                            Ok(Data::List(projects::sessions(
                                &api,
                                project.as_deref(),
                                &args,
                            )?))
                        }
                    }
                    _ => Ok(Data::Catalog(
                        resources::load(
                            &api,
                            &id,
                            place.area().ok_or("Unknown view")?,
                            &query,
                            cursor.as_deref(),
                        )?,
                        turn,
                    )),
                }
            };
            let _ = tx.send(run().map_err(|e| display::plain(&e.to_string())));
        });
    }
    pub(super) fn poll(&mut self, place: Place) -> bool {
        let Some(page) = self.pages.get_mut(&place) else {
            return false;
        };
        let Some(rx) = &page.pending else {
            if page.next_poll.is_some_and(|t| Instant::now() >= t) {
                self.start(place, Request::Read);
            }
            return false;
        };
        let data = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => Err("View closed before returning data.".to_owned()),
        };
        page.pending = None;
        let submitted = std::mem::take(&mut page.submitting);
        page.notice.clear();
        match data {
            Err(e) => {
                if submitted
                    && place == Observer
                    && page.running_id.is_none()
                    && page.editor.chars.is_empty()
                    && page.editor.recall.is_none()
                    && page.other.is_some()
                {
                    page.swap_draft();
                }
                page.notice = e;
                page.next_poll = None;
            }
            Ok(Data::Created(item)) => {
                page.creation = None;
                page.editor = Editor::default();
                page.position = 0;
                page.notice = format!("Created {}. Enter to open.", item.label);
                page.items.retain(|old| old.id != item.id);
                page.items.insert(0, item);
            }
            Ok(Data::Catalog(catalog, turn)) => page.accept_catalog(catalog, turn),
            Ok(Data::List(items)) => {
                page.replace_items(items);
            }
            Ok(Data::Lines(lines)) => {
                page.lines = lines;
                page.width = 0;
            }
            Ok(Data::Conversation(reply, before)) => {
                page.follow |= page.before != before;
                page.before = before;
                if let Some(command_id) = &reply.confirmed_command_id {
                    page.accept_receipt(command_id);
                }
                page.older = reply.older;
                page.last_id = reply.last_id;
                if page.follow && page.before.is_none() && !reply.running {
                    page.open_answer = reply.last_answer;
                }
                page.lines = reply.lines;
                page.width = 0;
                page.running_id = reply.running_id;
                if reply.running && page.before.is_none() {
                    page.next_poll = Some(Instant::now() + Duration::from_secs(1));
                }
            }
            Ok(result @ (Data::Sent(_) | Data::Stopped)) => {
                if let Data::Sent(running) = result {
                    page.confirm_question();
                    page.running_id = running;
                } else {
                    page.running_id = None;
                }
                page.before = None;
                page.follow = true;
                self.start(place, Request::Read);
            }
        }
        true
    }
    pub(super) fn has_text(&self, place: Place) -> bool {
        self.pages
            .get(&place)
            .is_some_and(|page| !page.editor.chars.is_empty() || page.creation.is_some())
    }
    pub(super) fn paste(&mut self, place: Place, text: &str) {
        if place == Progress {
            return;
        }
        let page = self.pages.entry(place).or_default();
        if (place == Observer || !page.submitting) && page.detail.is_none() {
            if place != Observer && text.contains('\t') {
                page.editor.insert(&text.replace('\t', " "));
            } else {
                page.editor.insert(text);
            }
            if place.list() {
                page.position = 0;
            }
        }
    }
    pub(super) fn click_observer(&mut self, row: usize, column: usize) {
        let Some(page) = self.pages.get_mut(&Observer) else {
            return;
        };
        let editor = &mut page.editor;
        if let Some(cursor) = editor.view.at_column(
            &editor.chars,
            editor.view.top + row,
            column.saturating_sub(editor.indent),
        ) {
            editor.cursor = cursor;
            editor.view.column = None;
        }
    }

    pub(super) fn scroll(&mut self, place: Place, key: KeyCode) {
        self.pages.entry(place).or_default().scroll(key, place);
    }
    pub(super) fn key(&mut self, place: Place, key: KeyEvent) -> Option<Action> {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.pages.get_mut(&place)?;
        if std::mem::take(&mut page.selection_lost) {
            page.notice.clear();
            if key.code == Enter {
                return None;
            }
        }
        match key.code {
            Esc | Backspace if page.detail.is_some() => {
                page.position = page.detail.take().unwrap();
                page.width = 0;
                page.lines.clear();
            }
            _ if page.detail.is_some() => page.scroll(key.code, place),
            Esc if page.creation.is_some() && !page.submitting => {
                page.creation = None;
                page.editor = Editor::default();
                page.notice.clear();
            }
            Esc if place == Sessions && self.project.is_some() => {
                return Some(Action::Show(Projects))
            }
            Esc => {
                return Some(Action::Show(if place == Chooser {
                    self.back
                } else {
                    Chat
                }))
            }
            Up | Down if place == Observer => {
                let older = key.code == Up;
                // The unconfirmed send is itself a draft. Switch to it at the
                // edge of the editor so retry keeps the original command ID.
                let switch = !page.submitting
                    && page.editor.recall.is_none()
                    && page.other.as_ref().is_some_and(|other| {
                        if older {
                            other.retry().is_some() && page.editor.retry().is_none()
                        } else {
                            page.editor.retry().is_some()
                        }
                    });
                if switch
                    && page
                        .editor
                        .view
                        .vertical(&page.editor.chars, page.editor.cursor, older)
                        .is_none()
                {
                    page.swap_draft();
                } else {
                    page.editor.recall_question(&page.lines, older);
                }
            }
            PageUp | PageDown if place.area().is_some() => {
                if let Some(turn) = page.turn(key.code) {
                    self.start(place, Request::Browse(turn));
                } else {
                    page.scroll(key.code, place);
                }
            }
            Up | Down | PageUp | PageDown => page.scroll(key.code, place),
            Home | End if page.editor.chars.is_empty() => page.scroll(key.code, place),
            Char('t') if ctrl && place == Observer => {
                if let Some(request) = page.stop_request() {
                    self.start(place, request);
                }
            }
            _ if page.submitting && place != Observer => {}
            Char('p') if ctrl && place == Observer && !page.submitting && page.other.is_some() => {
                page.swap_draft();
            }
            Char('r') if ctrl && place != Chooser => self.start(place, Request::Read),
            Char('n') if ctrl && place == Projects && self.api.shared.is_none() => {
                page.creation.get_or_insert_default();
                page.notice.clear();
            }
            Char('n') if ctrl && place == Sessions => {
                if self.api.shared.is_some() {
                    page.notice = self.api.start_hint();
                } else {
                    return Some(Action::New(self.project.clone()));
                }
            }
            Char('o')
                if ctrl && place == Observer && page.pending.is_none() && page.older.is_some() =>
            {
                let before = page.older;
                self.start(place, Request::OpenThread(before));
            }
            Char('l') if ctrl && place == Observer && page.pending.is_none() => {
                page.follow |= page.before.is_none();
                self.start(place, Request::OpenThread(None));
            }
            Enter if place == Progress => return Some(Action::Show(Observer)),
            _ if place == Observer && super::line_break(key) => page.editor.insert("\n"),
            Enter if page.pending.is_some() && place != Observer => {
                page.notice = "Loading. Press Enter again when ready.".into();
            }
            Enter if page.creation.is_some() => {
                let name = page.editor.text();
                if !name.trim().is_empty() {
                    let request = page.creation.as_mut()?.prepare(&name);
                    self.start(place, Request::Create(request));
                }
            }
            Enter if place.list() => {
                let list = page.list(place);
                let &i = list.get(page.position)?;
                if place == Chooser {
                    return Some(Action::Show(DESTINATIONS[i].0));
                }
                let item = page.items[i].clone();
                if place == Projects {
                    self.project = Some(item);
                    self.pages.remove(&Sessions);
                    return Some(Action::Show(Sessions));
                }
                return Some(if item.id == self.id {
                    Action::Show(Chat)
                } else {
                    Action::Open(item.id)
                });
            }
            Enter if place == Observer => {
                if let Some(request) = page.ask_request() {
                    self.start(place, request);
                }
            }
            Enter if place.area().is_some() => {
                let query = page.editor.text();
                if let Some(catalog) = page.catalog.as_ref().filter(|_| page.query == query) {
                    if let Some(entry) = catalog.entries.get(page.position) {
                        page.lines = entry
                            .lines
                            .iter()
                            .enumerate()
                            .map(|(i, text)| {
                                (
                                    if i == 0 { Tone::Title } else { Tone::Normal },
                                    text.clone(),
                                )
                            })
                            .collect();
                        page.detail = Some(page.position);
                        page.position = 0;
                        page.width = 0;
                    }
                } else {
                    page.query = query;
                    page.trail.clear();
                    page.catalog = None;
                    page.position = 0;
                    self.start(place, Request::Read);
                }
            }
            _ if place != Progress => {
                if page.editor.edit(key, place) && place.list() {
                    page.position = 0;
                }
            }
            _ => {}
        }
        None
    }
    pub(super) fn body(&mut self, place: Place, w: usize, h: usize) -> Vec<String> {
        let page = self.pages.entry(place).or_default();
        let mut rows = vec![];
        if h > 1 && place == Sessions {
            rows.push(paint(
                Tone::Title,
                clip(
                    self.project
                        .as_ref()
                        .map_or("All projects", |p| p.label.as_str()),
                    w,
                ),
            ));
        }
        if !page.notice.is_empty() && h > rows.len() {
            let available = h - rows.len();
            rows.extend(
                View::notice(&page.notice, w, Tone::Star)
                    .into_iter()
                    .take(available),
            );
        }
        if page.pending.is_some()
            && (page.submitting || page.items.is_empty() && page.lines.is_empty())
            && h > rows.len()
        {
            rows.push(paint(
                Tone::Muted,
                if page.submitting {
                    "Sending…"
                } else {
                    "Loading…"
                },
            ));
        }
        let catalog = page.catalog.as_ref().filter(|_| page.detail.is_none());
        if let Some(catalog) = catalog {
            let empty = catalog.entries.is_empty();
            if !catalog.intro.is_empty()
                && (h > rows.len() + 1 || empty && catalog.foot.is_empty() && h > rows.len())
            {
                rows.push(paint(Tone::Muted, clip(&catalog.intro, w)));
            }
            if empty && !catalog.foot.is_empty() && h > rows.len() {
                rows.push(paint(Tone::Muted, clip(&catalog.foot, w)));
                return rows;
            }
        }
        let foot = catalog
            .filter(|c| !c.foot.is_empty() && h > rows.len() + 1)
            .map(|c| paint(Tone::Muted, clip(&c.foot, w)));
        page.span = h.saturating_sub(rows.len() + usize::from(foot.is_some()));
        if page.span == 0 {
            return rows;
        }
        if place.list() || catalog.is_some() {
            let choices = page.list(place);
            if choices.is_empty()
                && place.list()
                && page.pending.is_none()
                && page.notice.is_empty()
            {
                rows.push(paint(
                    Tone::Muted,
                    clip(
                        match place {
                            Sessions if self.api.shared.is_none() => {
                                "No matching studies. Ctrl+N to start."
                            }
                            Projects if self.api.shared.is_none() => {
                                "No matching projects. Ctrl+N to create."
                            }
                            _ => "No matches.",
                        },
                        w,
                    ),
                ));
            }
            page.position = page.position.min(choices.len().saturating_sub(1));
            page.render_list(place, &choices, w, &mut rows);
        } else {
            rows.extend(page.rows(place, w, page.span));
        }
        if let Some(foot) = foot {
            rows.push(foot);
        }
        rows
    }
    pub(super) fn bottom(
        &mut self,
        place: Place,
        w: usize,
        h: usize,
        reading: bool,
    ) -> (Vec<String>, Option<(usize, usize)>) {
        let p = self.pages.entry(place).or_default();
        if p.detail.is_some() {
            return (
                vec![paint(
                    Tone::Muted,
                    clip("  ↑↓ scroll   PgUp PgDn page   Esc list", w),
                )],
                None,
            );
        }
        let (name, placeholder, actions): (_, _, &[&str]) = match place {
            Chooser => (
                " Find › ",
                "Filter views",
                &["↑↓ select", "Enter open", "F1/Esc back"],
            ),
            Projects if p.creation.is_some() => (
                " New project › ",
                "Project title",
                &["Enter create", "Esc discard"],
            ),
            Projects | Sessions if self.api.shared.is_some() => (
                " Find › ",
                "Filter list",
                &["Enter open", "↑↓ select", "Esc back"],
            ),
            Projects => (
                " Find › ",
                "Project name",
                &["Enter open", "Ctrl+N create", "Esc back"],
            ),
            Sessions => (
                " Find › ",
                "Session title or ID",
                &["Enter open", "Ctrl+N new", "Esc back"],
            ),
            Progress => ("", "", &["Enter ask Copilot", "Ctrl+R refresh", "Esc chat"]),
            Observer => {
                let keys: &[&str] = if reading {
                    &["↑↓ scroll", "Esc edit", "End latest"]
                } else if p.submitting {
                    &["Editing next question", "Esc chat"]
                } else if p.before.is_some() {
                    if p.older.is_some() {
                        &["Ctrl+L latest", "Ctrl+O older", "Esc chat"]
                    } else {
                        &["Ctrl+L latest", "Esc chat"]
                    }
                } else if p.editor.retry().is_some() && p.running_id.is_none() {
                    if p.other.is_some() {
                        &["Enter retry", "Ctrl+P switch drafts", "Esc chat"]
                    } else {
                        &["Enter retry", "Ctrl+R refresh", "Esc chat"]
                    }
                } else if p.other.is_some() {
                    &["Ctrl+P switch drafts", "Esc chat", "Ctrl+R refresh"]
                } else if p.running_id.is_some() {
                    &["Ctrl+T stop this reply", "Esc chat"]
                } else if p.older.is_some() {
                    &["Enter ask", "Ctrl+O older", "Esc chat", "Ctrl+R refresh"]
                } else {
                    &["Enter ask", "↑↓ history", "Esc chat", "Ctrl+R refresh"]
                };
                (" Copilot › ", "Ask about this study", keys)
            }
            _ => (
                " Search › ",
                "Type to filter",
                match &p.catalog {
                    _ if p.pending.is_some() => &["Esc chat"],
                    _ if p.query != p.editor.text() => {
                        &["Enter search", "Ctrl+U clear", "Esc chat"]
                    }
                    None => &["Enter retry", "Ctrl+R refresh", "Esc chat"],
                    Some(_)
                        if p.turn(KeyCode::PageDown).is_some()
                            && p.turn(KeyCode::PageUp).is_some() =>
                    {
                        &["PgUp previous", "PgDn more", "Esc chat"]
                    }
                    Some(_) if p.turn(KeyCode::PageDown).is_some() => {
                        &["PgDn more", "Ctrl+R refresh", "Esc chat"]
                    }
                    Some(_) if p.turn(KeyCode::PageUp).is_some() => {
                        &["PgUp previous", "Ctrl+R refresh", "Esc chat"]
                    }
                    Some(c) if c.entries.is_empty() => &["Ctrl+R refresh", "Esc chat"],
                    Some(_) => &["↑↓ select", "Enter details", "Esc chat", "Ctrl+R refresh"],
                },
            ),
        };
        let mut rows = vec![];
        let mut cursor = None;
        if place != Progress && h >= 3 {
            let height = if place == Observer {
                (h / 3).clamp(1, 8)
            } else if h > 12 {
                3
            } else {
                1
            };
            let (input, (col, row)) = p.editor.render(name, placeholder, w, height);
            if place == Observer || !p.submitting {
                cursor = Some((col, rows.len() + row));
            }
            rows.extend(input);
        }
        if h > 1 && w > 2 {
            let hint = projects::hints(w.saturating_sub(2), actions);
            rows.push(paint(Tone::Muted, format!("  {hint}")));
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_survive_a_narrow_menu_and_search() {
        let mut page = Page {
            span: 14,
            ..Default::default()
        };
        for query in ["", "旁路", "F7"] {
            page.editor = Editor::default();
            page.editor.insert(query);
            let mut rows = Vec::new();
            page.render_list(Chooser, &page.list(Chooser), 39, &mut rows);
            assert!(rows.len() <= page.span);
            let observer = rows.iter().find(|s| s.contains("Observer")).unwrap();
            assert!(observer.contains("F7") && observer.contains("Ask Copilot"));
        }
    }

    #[test]
    fn browsing_restores_the_selected_row_across_empty_and_last_pages() {
        let catalog = |n, key: &str| resources::Catalog {
            entries: (0..n).map(|_| resources::Entry::default()).collect(),
            next: (!key.is_empty()).then(|| key.to_string()),
            ..Default::default()
        };
        let mut page = Page::default();
        page.accept_catalog(catalog(5, "after5"), PageTurn::Stay);
        assert!(page.turn(KeyCode::PageDown).is_none());
        page.position = 4;
        let next = page.turn(KeyCode::PageDown).unwrap();
        assert_eq!(page.cursor(next), Some("after5"));
        assert!(page.trail.is_empty());
        page.accept_catalog(catalog(0, "after10"), next);
        assert_eq!(page.cursor(PageTurn::Back), None);
        assert_eq!(page.cursor(PageTurn::Stay), Some("after5"));
        page.accept_catalog(catalog(1, ""), page.turn(KeyCode::PageDown).unwrap());
        assert!(page.turn(KeyCode::PageDown).is_none());
        assert_eq!(page.cursor(PageTurn::Back), Some("after5"));
        page.accept_catalog(catalog(0, "after10"), page.turn(KeyCode::PageUp).unwrap());
        page.accept_catalog(catalog(5, "after5"), page.turn(KeyCode::PageUp).unwrap());
        assert_eq!(page.position, 4);
        assert!(page.trail.is_empty());
    }

    #[test]
    fn chat_and_copilot_edit_the_same_multiline_draft() {
        use super::super::{Console, Workspace};
        use crossterm::event::Event;
        use KeyCode::*;
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut chat = Console::default();
        chat.workspace = Some(Workspace::new(
            &api,
            &Value::Null,
            String::new(),
            Default::default(),
        ));
        let mut desk = Desk::new(&api, &Value::Null);
        let paste = "首行\r\n校准\te\u{301} 样品";
        chat.handle(Event::Paste(paste.into())).unwrap();
        desk.paste(Observer, paste);
        let ctrl = KeyModifiers::CONTROL;
        let plain = KeyModifiers::NONE;
        for (code, modifiers, expected) in [
            (Home, plain, "首行\n|校准\te\u{301} 样品"),
            (Right, ctrl, "首行\n校准\t|e\u{301} 样品"),
            (Right, plain, "首行\n校准\te\u{301}| 样品"),
            (Backspace, plain, "首行\n校准\t| 样品"),
            (Char('u'), ctrl, "首行\n| 样品"),
            (Char('e'), ctrl, "首行\n 样品|"),
            (Backspace, ctrl, "首行\n |"),
            (Char('校'), plain, "首行\n 校|"),
            (Char('w'), ctrl, "首行\n |"),
            (Char('a'), ctrl, "首行\n| "),
            (Char('k'), ctrl, "首行\n|"),
            (Home, ctrl, "|首行\n"),
            (End, ctrl, "首行\n|"),
            (Left, plain, "首行|\n"),
            (Left, plain, "首|行\n"),
            (End, plain, "首行|\n"),
            (Char('k'), ctrl, "首行|"),
            (Char('j'), ctrl, "首行\n|"),
            (Char('末'), plain, "首行\n末|"),
            (Left, ctrl, "首行\n|末"),
            (Delete, ctrl, "首行\n|"),
            (Enter, KeyModifiers::ALT, "首行\n\n|"),
            (Enter, KeyModifiers::SHIFT, "首行\n\n\n|"),
        ] {
            let key = KeyEvent::new(code, modifiers);
            chat.handle(Event::Key(key)).unwrap();
            desk.key(Observer, key);
            let other = &desk.pages[&Observer].editor;
            assert_eq!(
                (&chat.text, chat.cursor),
                (&other.chars, other.cursor),
                "{key:?}"
            );
            let mut marked = chat.text.clone();
            marked.insert(chat.cursor, '|');
            assert_eq!(marked.iter().collect::<String>(), expected, "{key:?}");
        }
    }

    #[test]
    fn copilot_only_leaves_history_after_the_latest_page_arrives() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"about:blank".parse().unwrap(),
        );
        let mut desk = Desk::new(&api, &serde_json::json!({"id":"A"}));
        desk.paste(Observer, "Next question");
        desk.pages.get_mut(&Observer).unwrap().before = Some(3);
        desk.key(
            Observer,
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
        );
        let (tx, rx) = mpsc::channel();
        desk.pages.get_mut(&Observer).unwrap().pending = Some(rx);
        tx.send(Err("Page unavailable".into())).unwrap();
        assert!(desk.poll(Observer));
        let hint = desk.bottom(Observer, 39, 12, false).0.pop().unwrap();
        assert!(hint.contains("Ctrl+L latest") && !hint.contains("Ctrl+O"));
        desk.key(Observer, KeyCode::Enter.into());
        let page = desk.pages.get_mut(&Observer).unwrap();
        assert!(page.pending.is_none());
        assert_eq!(page.editor.text(), "Next question");

        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        let data = serde_json::json!({"items":[{"actor":"human","content":"Earlier"}]});
        tx.send(Ok(Data::Conversation(
            side::conversation(&data).unwrap(),
            None,
        )))
        .unwrap();
        assert!(desk.poll(Observer));
        let hint = desk.bottom(Observer, 39, 12, false).0.pop().unwrap();
        assert!(hint.contains("Enter ask") && !hint.contains('…'));
        assert!(desk
            .pages
            .get_mut(&Observer)
            .unwrap()
            .ask_request()
            .is_some());
    }

    #[test]
    fn long_answer_opens_at_its_start_and_refresh_keeps_the_readers_place() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut desk = Desk::new(&api, &serde_json::json!({"id":"A"}));
        desk.pages.entry(Observer).or_default().follow = true;
        let receive = |desk: &mut Desk, id: &str| {
            let (tx, rx) = mpsc::channel();
            desk.pages.get_mut(&Observer).unwrap().pending = Some(rx);
            let data = serde_json::json!({"items":[
                {"actor":"human","content":"earlier"},
                {"actor":"copilot","state":"complete","content":"old text\n".repeat(30)},
                {"actor":"human","content":"Which batch?"},
                {"actor":"copilot","state":"complete","id":id,
                 "content":format!("## First batch\n\n{}Last detail", "note\n\n".repeat(20))}
            ]});
            tx.send(Ok(Data::Conversation(
                side::conversation(&data).unwrap(),
                None,
            )))
            .unwrap();
            assert!(desk.poll(Observer));
            desk.body(Observer, 40, 14)
        };
        let start = receive(&mut desk, "first").join("\n");
        assert!(start.contains("Which batch?") && start.contains("First batch"));
        assert!(start.contains("PgDn") && !start.contains("Last detail"));
        desk.scroll(Observer, KeyCode::PageDown);
        let middle = desk.body(Observer, 40, 14);
        assert_eq!(receive(&mut desk, "first"), middle);
        let reopen = |desk: &mut Desk, id: &str| {
            let saved = desk.take_observer().unwrap();
            desk.restore_observer(saved);
            desk.pages.get_mut(&Observer).unwrap().follow = true;
            assert!(desk.body(Observer, 40, 14).is_empty());
            receive(desk, id)
        };
        assert_eq!(reopen(&mut desk, "first"), middle);
        assert_eq!(reopen(&mut desk, "second").join("\n"), start);
        desk.scroll(Observer, KeyCode::End);
        assert!(receive(&mut desk, "second")
            .join("\n")
            .contains("Last detail"));
    }

    #[test]
    fn sessions_keep_the_id_and_distinct_title_endings_on_screen() {
        let mut page = Page {
            span: 2,
            position: 1,
            ..Default::default()
        };
        for suffix in ["A01", "A02"] {
            page.items.push(Item {
                id: format!("S1231{suffix}"),
                label: format!("{} · {suffix}", "Calibration at low temperature ".repeat(4)),
                status: "Research in progress · Step 5".into(),
            });
        }
        page.editor.insert("running");
        let choices = page.list(Sessions);
        assert_eq!(choices, [0, 1]);
        let mut rows = Vec::new();
        page.render_list(Sessions, &choices, 37, &mut rows);
        for (row, suffix) in rows.iter().zip(["A01", "A02"]) {
            assert!(row.contains(&format!("S1231{suffix}")) && row.contains("Running"));
            assert_eq!(row.matches(suffix).count(), 2, "{row}");
        }
        assert!(rows[1].contains('›'));
    }

    #[test]
    fn refreshing_a_filtered_list_keeps_the_selected_id_or_requires_a_new_choice() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut desk = Desk::new(&api, &serde_json::json!({"id": "current"}));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let items = |ids: &[&str]| {
            ids.iter()
                .map(|id| Item {
                    id: id.to_string(),
                    label: id.to_string(),
                    status: "Research in progress".into(),
                })
                .collect()
        };
        let page = desk.pages.entry(Sessions).or_default();
        page.editor.insert("ALPHA");
        page.replace_items(items(&["beta", "alpha1", "alpha2", "alpha3"]));
        page.position = 1;
        page.replace_items(items(&["beta", "alpha2", "alpha3"]));
        assert!(matches!(desk.key(Sessions, enter), Some(Action::Open(id)) if id == "alpha2"));
        desk.pages
            .get_mut(&Sessions)
            .unwrap()
            .replace_items(items(&["alpha3"]));
        assert!(desk.key(Sessions, enter).is_none());
        assert!(matches!(desk.key(Sessions, enter), Some(Action::Open(id)) if id == "alpha3"));
    }

    #[test]
    fn a_project_receipt_stays_with_its_editor_across_a_visit() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let session = serde_json::json!({"id": "A"});
        let mut desk = Desk::new(&api, &session);
        let page = desk.pages.entry(Projects).or_default();
        page.editor.insert("My study");
        page.creation = Some(projects::Creation::default());
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = true;
        let item = Item {
            id: "project-1".into(),
            label: "My study".into(),
            status: String::new(),
        };
        page.items.push(item.clone());
        let draft = desk.take_project().unwrap();
        assert!(tx.send(Ok(Data::Created(item))).is_ok());
        let mut reopened = Desk::new(&api, &session);
        reopened.restore_project(draft);
        assert!(reopened.poll(Projects));
        let page = &reopened.pages[&Projects];
        assert_eq!(page.items.len(), 1);
        assert!(page.creation.is_none());
        assert!(reopened.project.is_none());
    }

    #[test]
    fn knowledge_reopens_in_the_current_project_unless_only_the_chooser_closed() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"about:blank".parse().unwrap(),
        );
        let mut desk = Desk::new(&api, &serde_json::json!({"id": "study"}));
        let page = desk.pages.entry(Knowledge).or_default();
        page.editor.insert("? sample");
        page.query = page.editor.text();
        page.catalog = Some(resources::Catalog {
            entries: vec![resources::Entry {
                label: "Same title".into(),
                lines: vec!["Old project".into()],
                ..Default::default()
            }],
            ..Default::default()
        });
        desk.key(Knowledge, KeyCode::Enter.into());
        desk.enter(Chooser, Knowledge);
        desk.enter(Knowledge, Chooser);
        let page = &desk.pages[&Knowledge];
        assert_eq!(page.lines[0].1, "Old project");
        assert!(page.pending.is_none());

        desk.enter(Knowledge, Progress);
        let page = desk.pages.get_mut(&Knowledge).unwrap();
        assert!(page.pending.is_some());
        assert!(page.detail.is_none() && page.lines.is_empty() && page.catalog.is_none());
        assert_eq!(page.editor.text(), "? sample");
        assert_eq!(page.query, "? sample");

        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        desk.enter(Knowledge, Observer);
        assert!(tx
            .send(Ok(Data::Catalog(Default::default(), PageTurn::Stay)))
            .is_err());
        let (tx, rx) = mpsc::channel();
        desk.pages.get_mut(&Knowledge).unwrap().pending = Some(rx);
        tx.send(Err("Lookup unavailable".into())).unwrap();
        assert!(desk.poll(Knowledge));
        assert!(desk
            .bottom(Knowledge, 80, 10, false)
            .0
            .join(" ")
            .contains("Enter retry"));
        assert!(desk.pages[&Knowledge].list(Knowledge).is_empty());
    }

    #[test]
    fn picker_keeps_shortcuts_and_clears_the_whole_filter() {
        let mut editor = Editor::default();
        editor.insert("研究");
        editor.edit(KeyCode::Left.into(), Chooser);
        let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
        assert!(!editor.edit(ctrl('j'), Chooser));
        assert_eq!(editor.text(), "研究");
        assert!(editor.edit(ctrl('u'), Chooser));
        assert_eq!(editor.text(), "");
        assert_eq!(editor.cursor, 0);
    }

    #[test]
    fn copilot_recalls_only_questions_and_restores_the_multiline_draft() {
        let mut editor = Editor::default();
        editor.insert("样本\n第二行");
        let history = vec![
            (Tone::Question, "原问题".into()),
            (Tone::Reply, "回答".into()),
        ];
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&history, true);
        assert_eq!(editor.cursor, 2);
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&history, true);
        assert_eq!(editor.text(), "原问题");
        editor.insert("？");
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&[], false);
        assert_eq!(editor.text(), "样本\n第二行");
        assert_eq!(editor.cursor, 2);
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&history, true);
        assert_eq!(editor.text(), "原问题？");
    }

    #[test]
    fn confirming_a_recalled_question_retains_edits_and_the_new_question() {
        let mut page = Page::default();
        let old = [
            (Tone::Question, "时间".into()),
            (Tone::Question, "温度".into()),
        ];
        page.editor.insert("原稿");
        page.editor.recall_question(&old, true);
        page.editor.insert("上限");
        page.editor.recall_question(&old, true);
        page.editor.insert("范围");
        assert_eq!(page.question().text, "时间范围");
        page.editor.insert("下一问");
        page.confirm_question();
        assert_eq!(page.editor.text(), "下一问");
        page.swap_draft();
        assert_eq!(page.editor.text(), "原稿");
        page.editor.recall_question(&[], true);
        assert_eq!(page.editor.text(), "时间范围");
        page.editor.recall_question(&[], true);
        assert_eq!(page.editor.text(), "温度上限");
        page.swap_draft();
        assert_eq!(page.editor.text(), "下一问");
    }

    #[test]
    fn confirming_a_different_edit_preserves_the_original_retry_id() {
        let mut page = Page::default();
        page.editor.insert("观察");
        let lost = page.question();
        page.swap_draft();
        page.editor
            .recall_question(&[(Tone::Question, "此前".into())], true);
        page.editor.insert("温度");
        let other = page.question();
        assert_ne!(other.command_id, lost.command_id);
        page.confirm_question();
        assert_eq!(page.editor.text(), "观察");
        assert_eq!(page.question().command_id, lost.command_id);
    }

    #[test]
    fn asking_supersedes_a_refresh_but_never_an_in_flight_write() {
        let (tx, rx) = mpsc::channel();
        let mut page = Page {
            pending: Some(rx),
            submitting: true,
            ..Default::default()
        };
        page.editor.insert("问题");
        assert!(page.ask_request().is_none());
        assert!(page.pending.is_some());
        page.submitting = false;
        assert!(matches!(page.ask_request(), Some(Request::Ask(q)) if q.text == "问题"));
        assert!(tx.send(Err("late refresh".into())).is_err());
    }

    #[test]
    fn stop_targets_the_displayed_answer_even_while_polling() {
        let (tx, rx) = mpsc::channel();
        let mut page = Page {
            pending: Some(rx),
            running_id: Some("shown".into()),
            ..Default::default()
        };
        page.before = Some(12);
        assert!(page.stop_request().is_none());
        page.before = None;
        page.submitting = true;
        assert!(page.stop_request().is_none());
        assert!(page.pending.is_some());
        page.submitting = false;
        assert!(matches!(page.stop_request(), Some(Request::Stop(id)) if id == "shown"));
        assert!(tx.send(Err("late poll".into())).is_err());
    }

    #[test]
    fn progress_does_not_hold_the_observer_editor_while_loading() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut desk = Desk::new(&api, &serde_json::json!({"id": "A"}));
        let (tx, rx) = mpsc::channel();
        desk.pages.entry(Progress).or_default().pending = Some(rx);
        assert!(matches!(
            desk.key(Progress, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Show(Observer))
        ));
        desk.paste(Observer, "new question");
        tx.send(Ok(Data::Lines(vec![(
            Tone::Normal,
            "earlier report".into(),
        )])))
        .unwrap();
        assert!(desk.poll(Progress));
        assert_eq!(desk.pages[&Observer].editor.text(), "new question");
        assert_eq!(desk.pages[&Progress].lines[0].1, "earlier report");
    }

    #[test]
    fn delayed_copilot_confirmation_never_overwrites_the_next_question() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1:0/".parse().unwrap(),
        );
        let session = serde_json::json!({"id": "A"});
        for success in [true, false] {
            let mut desk = Desk::new(&api, &session);
            desk.paste(Observer, "第一问");
            let page = desk.pages.get_mut(&Observer).unwrap();
            let Some(Request::Ask(sent)) = page.ask_request() else {
                panic!()
            };
            let (tx, rx) = mpsc::channel();
            page.pending = Some(rx);
            page.submitting = true;
            desk.paste(Observer, "下一");
            desk.key(Observer, KeyCode::Char('问').into());
            desk.key(Observer, KeyCode::Enter.into());
            let mut reopened = Desk::new(&api, &session);
            reopened.restore_observer(desk.take_observer().unwrap());
            let result = if success {
                Ok(Data::Sent(Some("answer".into())))
            } else {
                Err("lost".to_owned())
            };
            assert!(tx.send(result).is_ok());
            assert!(reopened.poll(Observer));
            let page = reopened.pages.get_mut(&Observer).unwrap();
            assert_eq!(page.editor.text(), "下一问");
            if success {
                assert!(page.other.is_none());
                assert!(page.ask_request().is_none());
                assert_eq!(page.running_id.as_deref(), Some("answer"));
            } else {
                reopened.key(Observer, KeyCode::Up.into());
                let page = reopened.pages.get_mut(&Observer).unwrap();
                assert_eq!(page.editor.text(), "第一问");
                assert_eq!(page.editor.retry().unwrap().command_id, sent.command_id);
                reopened.key(Observer, KeyCode::Down.into());
                assert_eq!(reopened.pages[&Observer].editor.text(), "下一问");
            }
        }
    }

    #[test]
    fn switching_preserves_the_observer_draft_and_unconfirmed_send() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let session = serde_json::json!({"id": "A"});
        let mut desk = Desk::new(&api, &session);
        desk.paste(Observer, "保留问题");
        let page = desk.pages.get_mut(&Observer).unwrap();
        page.editor.cursor = 2;
        let sent = page.question();
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = true;
        let draft = desk.take_observer().unwrap();
        let mut reopened = Desk::new(&api, &session);
        reopened.restore_observer(draft);
        assert!(tx
            .send(Err("response lost\nKeep the original command.".into()))
            .is_ok());
        assert!(reopened.poll(Observer));
        let rows = reopened.body(Observer, 39, 10);
        assert!(rows[0].contains("response lost"));
        assert!(rows[1].contains("Keep the original command."));
        assert!(reopened
            .bottom(Observer, 42, 18, false)
            .0
            .join(" ")
            .contains("Enter retry"));
        let page = reopened.pages.get_mut(&Observer).unwrap();
        assert_eq!(page.editor.text(), "保留问题");
        assert_eq!(page.editor.cursor, 2);
        assert_eq!(page.question().command_id, sent.command_id);
        page.swap_draft();
        page.editor.insert("新问题");
        assert!(page.editor.retry().is_none());
        assert_ne!(page.question().command_id, sent.command_id);
    }

    #[test]
    fn a_receipt_only_clears_the_original_unedited_question() {
        let mut page = Page::default();
        page.editor.insert("Same question");
        let first = page.question();
        page.editor.insert(&first.text);
        page.accept_receipt("unrelated");
        assert_eq!(page.retry_id(), Some(first.command_id.as_str()));
        page.accept_receipt(&first.command_id);
        assert_eq!(page.editor.text(), first.text);
        assert!(page.other.is_none());
        let second = page.question();
        assert_ne!(first.command_id, second.command_id);
        page.swap_draft();
        page.accept_receipt(&first.command_id);
        assert_eq!(page.retry_id(), Some(second.command_id.as_str()));
        page.editor.insert(" edited");
        page.accept_receipt(&second.command_id);
        assert_eq!(page.editor.text(), "Same question edited");
        assert!(page.retry_id().is_none());
    }

    #[test]
    fn lost_reply_keeps_the_next_draft_and_the_original_retry_id() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let session = serde_json::json!({"id": "A"});
        let mut desk = Desk::new(&api, &session);
        desk.paste(Observer, "first");
        let page = desk.pages.get_mut(&Observer).unwrap();
        let sent = page.question();
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = true;
        desk.paste(Observer, "next ");
        desk.key(
            Observer,
            KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE),
        );
        desk.key(Observer, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut reopened = Desk::new(&api, &session);
        reopened.restore_observer(desk.take_observer().unwrap());
        tx.send(Err("reply lost".into())).unwrap();
        assert!(reopened.poll(Observer));
        assert_eq!(reopened.pages[&Observer].editor.text(), "next Q");
        reopened.key(
            Observer,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        let page = reopened.pages.get_mut(&Observer).unwrap();
        assert_eq!(page.editor.text(), "first");
        assert_eq!(page.question().command_id, sent.command_id);
        assert_eq!(page.editor.text(), "next Q");
    }
}
