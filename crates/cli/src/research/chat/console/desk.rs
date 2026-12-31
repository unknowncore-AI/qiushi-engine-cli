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
    terminal::{composer, selected},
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
    (Observer, "Observer", "Ask Copilot separately"),
    (Progress, "Progress", "Findings and next steps"),
    (Files, "Files", "Browse study files"),
    (Results, "Results", "Deliverables and plots"),
    (Calls, "Tools", "Calls and outcomes"),
    (Sessions, "Sessions", "Open or start a study"),
    (Projects, "Projects", "Choose or create"),
    (Knowledge, "Knowledge", "Sources and passages"),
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
        match self {
            Study => "F2",
            Files => "F3",
            Results => "F4",
            Calls => "F6",
            Observer => "F7",
            Progress => "F8",
            _ => "",
        }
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
    view: View,
    indent: usize,
    questions: Vec<String>,
    recall: Option<super::Recall>,
}
impl Editor {
    fn text(&self) -> String {
        self.chars.iter().collect()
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
    fn recall_question(
        &mut self,
        lines: &[(Tone, String)],
        pending: Option<&Question>,
        older: bool,
    ) {
        if let Some(cursor) = self.view.vertical(&self.chars, self.cursor, older) {
            self.cursor = cursor;
            return;
        }
        // Freeze this user's visible questions only during recall. Background
        // refreshes and switching studies must not move the draft underneath it.
        if self.recall.is_none() && older {
            self.questions = lines
                .iter()
                .filter(|(tone, _)| matches!(tone, Tone::Question))
                .map(|(_, text)| text.clone())
                .collect();
            if let Some(question) = pending {
                if self.questions.last() != Some(&question.text) {
                    self.questions.push(question.text.clone());
                }
            }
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
        if self.recall.is_none() {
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
    Conversation(side::Thread),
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
    Browse(PageTurn),
    Ask(Question),
    Stop(String),
    Create(String),
}

#[derive(Clone)]
struct Question {
    text: String,
    command_id: String,
}

type Response = mpsc::Receiver<std::result::Result<Data, String>>;

pub(super) struct ObserverDraft {
    editor: Editor,
    question: Option<Question>,
    submission: Option<Response>,
}

#[derive(Default)]
struct Page {
    catalog: resources::Catalog,
    // Each entry locates the next page and the row to restore when going back.
    trail: Vec<(String, usize)>,
    detail: Option<usize>,
    editor: Editor,
    items: Vec<Item>,
    lines: Vec<(Tone, String)>,
    layout: Vec<String>,
    width: usize,
    position: usize,
    span: usize,
    query: String,
    notice: String,
    pending: Option<Response>,
    question: Option<Question>,
    creating: bool,
    submitting: bool,
    older: Option<u64>,
    before: Option<u64>,
    running_id: Option<String>,
    next_poll: Option<Instant>,
    follow: bool,
}
impl Page {
    fn cursor(&self, turn: PageTurn) -> Option<&str> {
        match turn {
            PageTurn::Forward => self.catalog.next.as_deref(),
            PageTurn::Stay => self.trail.last().map(|(key, _)| key.as_str()),
            PageTurn::Back => self.trail.iter().rev().nth(1).map(|(key, _)| key.as_str()),
        }
    }

    fn accept_catalog(&mut self, mut catalog: resources::Catalog, turn: PageTurn) {
        // Commit navigation only after a successful read, so a retry starts at the same row.
        match turn {
            PageTurn::Forward => {
                if let Some(key) = self.catalog.next.take() {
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
        self.catalog = catalog;
        self.detail = None;
        self.lines.clear();
        self.width = 0;
    }

    fn turn(&self, key: KeyCode) -> Option<PageTurn> {
        match key {
            KeyCode::PageDown
                if self.position + 1 >= self.catalog.entries.len()
                    && self.catalog.next.is_some() =>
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
        let text = self.editor.text();
        if text.trim().is_empty() {
            return None;
        }
        // Supersede only a refresh GET. A late read must not hide the send.
        self.pending = None;
        // The request owns this question. Further input belongs to a new draft,
        // even if confirmation arrives after a switch to another study.
        self.editor = Editor::default();
        Some(Request::Ask(self.question(text)))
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

    fn question(&mut self, text: String) -> Question {
        // A lost response leaves the original question eligible for server-side replay.
        if let Some(previous) = &self.question {
            if previous.text == text {
                return previous.clone();
            }
        }
        let question = Question {
            text,
            command_id: crate::id(None),
        };
        self.question = Some(question.clone());
        question
    }

    fn rows(&mut self, place: Place, w: usize, h: usize) -> Vec<String> {
        if self.width != w {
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
                let chars: Vec<_> = text.chars().collect();
                view.layout(&chars, 0, room.max(1), usize::MAX);
                for (row, range) in view.rows.iter().enumerate() {
                    let text = clip(&chars[range.clone()].iter().collect::<String>(), room);
                    let lead = if row == 0 {
                        std::mem::take(&mut prefix)
                    } else {
                        " ".repeat(indent)
                    };
                    if matches!(tone, Tone::Question) {
                        let pad = " ".repeat(room.saturating_sub(text.width()));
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
        let last = self.layout.len().saturating_sub(h);
        self.position = if self.follow {
            last
        } else {
            self.position.min(last)
        };
        self.layout
            .iter()
            .skip(self.position)
            .take(h)
            .cloned()
            .collect()
    }
    fn list(&self, place: Place) -> Vec<usize> {
        let needle = if self.creating {
            String::new()
        } else {
            self.editor.text().to_lowercase()
        };
        let matches = |s: &str| needle.is_empty() || s.to_lowercase().contains(&needle);
        if place.area().is_some() {
            (0..self.catalog.entries.len()).collect()
        } else if place == Chooser {
            DESTINATIONS
                .iter()
                .enumerate()
                .filter(|(_, (p, name, desc))| {
                    matches(name) || matches(desc) || matches(p.shortcut())
                })
                .map(|(i, _)| i)
                .collect()
        } else {
            self.items
                .iter()
                .enumerate()
                .filter(|(_, item)| matches(&item.label) || matches(&item.id))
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
            Sessions | Projects => {
                let label = self.items[i].label.as_str();
                if place == Sessions {
                    let (name, status) = label.rsplit_once("  ·  ").unwrap_or((label, ""));
                    (name, status.strip_prefix("Research ").unwrap_or(status))
                } else {
                    (label, "")
                }
            }
            _ => {
                let entry = &self.catalog.entries[i];
                (&entry.label, &entry.meta)
            }
        }
    }
    fn render_list(&self, place: Place, choices: &[usize], w: usize, rows: &mut Vec<String>) {
        let top = self
            .position
            .saturating_sub(self.span / 2)
            .min(choices.len().saturating_sub(self.span));
        // Headings never displace a destination or count as a selectable row.
        let grouped = place == Chooser && self.span >= choices.len() + 3;
        let gaps = grouped && self.span >= choices.len() + 5;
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
            Chooser => note_start + 25,
            Extensions | Knowledge => {
                note_start
                    + self
                        .catalog
                        .entries
                        .iter()
                        .map(|e| e.meta.width())
                        .max()
                        .unwrap_or(0)
                    + 2
            }
            _ => w,
        };
        for (index, &i) in choices.iter().enumerate().skip(top).take(self.span) {
            if grouped {
                let next = DESTINATIONS[i].0.group();
                if next != group {
                    if gaps && !group.is_empty() {
                        rows.push(String::new());
                    }
                    rows.push(paint(Tone::Title, clip(next, w)));
                    group = next;
                }
            }
            let active = index == self.position && !self.creating;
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
                line.push_str(&paint(Tone::Muted, value));
            };
            if show_note {
                append(note_start, note);
                if show_key && last_column + key.width() <= w {
                    append(last_column, key);
                } else if matches!(place, Extensions | Knowledge) && last_column + 14 <= w {
                    append(last_column, &self.catalog.entries[i].preview);
                }
            } else if show_key {
                append(note_start, key);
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
        self.follow = place == Observer && self.position == n;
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
        if page.editor.chars.is_empty()
            && page.editor.recall.is_none()
            && page.question.is_none()
            && !page.submitting
        {
            return None;
        }
        // Keep in-flight writes with this study. A read is refreshed on re-entry.
        Some(ObserverDraft {
            editor: page.editor,
            question: page.question,
            submission: if page.submitting { page.pending } else { None },
        })
    }
    pub(super) fn restore_observer(&mut self, draft: ObserverDraft) {
        let page = self.pages.entry(Observer).or_default();
        page.editor = draft.editor;
        page.question = draft.question;
        page.submitting = draft.submission.is_some();
        page.pending = draft.submission;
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
        if page.detail.is_some() {
            return;
        }
        if place == Observer && page.lines.is_empty() {
            page.follow = true;
        }
        if !page.creating {
            self.start(place, Request::Read);
        }
    }
    fn start(&mut self, place: Place, request: Request) {
        let page = self.pages.entry(place).or_default();
        if page.pending.is_some() {
            return;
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
        let before = page.before;
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = !matches!(request, Request::Read | Request::Browse(_));
        page.notice.clear();
        page.next_poll = None;
        thread::spawn(move || {
            let run = || -> Result<Data> {
                match request {
                    Request::Ask(question) => {
                        let running = side::ask(
                            &api,
                            &id,
                            side::Channel::Discuss,
                            &question.text,
                            question.command_id,
                        )?;
                        return Ok(Data::Sent(running));
                    }
                    Request::Stop(answer) => {
                        side::stop(&api, &id, &answer)?;
                        return Ok(Data::Stopped);
                    }
                    _ => {}
                }
                match place {
                    Observer => Ok(Data::Conversation(side::read_thread(&api, &id, before)?)),
                    Progress => Ok(Data::Lines(side::load(&api, &id, side::Channel::Observe)?)),
                    Sessions | Projects => {
                        let owner = scope::from_record(&scope)?;
                        let args = ScopeArgs {
                            user: Some(owner.user_id),
                            workspace: Some(owner.workspace_id),
                            project: None,
                        };
                        if let Request::Create(title) = request {
                            return Ok(Data::Created(projects::create(&api, &title, &args)?));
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
                page.notice = e;
                page.next_poll = None;
                if submitted && place == Observer && page.running_id.is_none() {
                    if let Some(question) = &page.question {
                        if page.editor.chars.is_empty() && page.editor.recall.is_none() {
                            page.editor.insert(&question.text);
                        } else {
                            page.notice =
                                format!("↑ recall unconfirmed question · {}", page.notice);
                        }
                    }
                }
            }
            Ok(Data::Created(item)) => {
                page.creating = false;
                page.editor = Editor::default();
                page.position = 0;
                page.notice = format!("Created {}. Enter to open.", item.label);
                page.items.insert(0, item);
            }
            Ok(Data::Catalog(catalog, turn)) => page.accept_catalog(catalog, turn),
            Ok(Data::List(items)) => {
                page.items = items;
            }
            Ok(Data::Lines(lines)) => {
                page.lines = lines;
                page.width = 0;
            }
            Ok(Data::Conversation(reply)) => {
                page.older = reply.older;
                page.lines = reply.lines;
                page.width = 0;
                page.running_id = reply.running_id;
                if reply.running && page.before.is_none() {
                    page.next_poll = Some(Instant::now() + Duration::from_secs(1));
                }
            }
            Ok(result @ (Data::Sent(_) | Data::Stopped)) => {
                if let Data::Sent(running) = result {
                    page.question = None;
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
            .is_some_and(|page| !page.editor.chars.is_empty() || page.creating)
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
        match key.code {
            Esc | Backspace if page.detail.is_some() => {
                page.position = page.detail.take().unwrap();
                page.width = 0;
                page.lines.clear();
            }
            _ if page.detail.is_some() => page.scroll(key.code, place),
            Esc if page.creating && !page.submitting => {
                page.creating = false;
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
                page.editor
                    .recall_question(&page.lines, page.question.as_ref(), key.code == Up);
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
            Char('r') if ctrl && place != Chooser => self.start(place, Request::Read),
            Char('n') if ctrl && place == Projects && self.api.shared.is_none() => {
                page.creating = true;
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
                page.before = page.older;
                page.follow = true;
                self.start(place, Request::Read);
            }
            Char('l') if ctrl && place == Observer && page.pending.is_none() => {
                page.before = None;
                page.follow = true;
                self.start(place, Request::Read);
            }
            _ if place == Observer && super::line_break(key) => page.editor.insert("\n"),
            Enter if page.pending.is_some() && place != Observer => {
                page.notice = "Loading. Press Enter again when ready.".into();
            }
            Enter if page.creating => {
                let name = page.editor.text();
                if !name.trim().is_empty() {
                    self.start(place, Request::Create(name));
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
            Enter if place == Progress => return Some(Action::Show(Observer)),
            Enter if place.area().is_some() => {
                let query = page.editor.text();
                if page.query == query && page.notice.is_empty() {
                    if let Some(entry) = page.catalog.entries.get(page.position) {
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
                    page.catalog = resources::Catalog::default();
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
            rows.push(paint(Tone::Star, clip(&page.notice, w)));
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
        let catalog = place.area().is_some() && page.detail.is_none();
        let empty = catalog && page.catalog.entries.is_empty();
        if catalog
            && !page.catalog.intro.is_empty()
            && (h > rows.len() + 1 || empty && page.catalog.foot.is_empty() && h > rows.len())
        {
            rows.push(paint(Tone::Muted, clip(&page.catalog.intro, w)));
        }
        if empty && !page.catalog.foot.is_empty() && h > rows.len() {
            rows.push(paint(Tone::Muted, clip(&page.catalog.foot, w)));
            return rows;
        }
        let foot = catalog && !page.catalog.foot.is_empty() && h > rows.len() + 1;
        page.span = h.saturating_sub(rows.len() + usize::from(foot));
        if page.span == 0 {
            return rows;
        }
        if place.list() || catalog {
            let choices = page.list(place);
            if choices.is_empty() && !catalog && page.pending.is_none() && page.notice.is_empty() {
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
        if foot {
            rows.push(paint(Tone::Muted, clip(&page.catalog.foot, w)));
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
        let (name, placeholder, hint) = match place {
            Chooser => (
                " Find › ",
                "Filter views",
                "↑↓ select   Enter open   Esc back",
            ),
            Projects if p.creating => (
                " New project › ",
                "Project title",
                "Enter create   Esc discard",
            ),
            Projects | Sessions if self.api.shared.is_some() => (
                " Find › ",
                "Filter list",
                "Enter open   ↑↓ select   Esc back",
            ),
            Projects => (
                " Find › ",
                "Project name",
                "Enter open   Ctrl+N create   Esc back",
            ),
            Sessions => (
                " Find › ",
                "Session title or ID",
                "Enter open   Ctrl+N new   Esc back",
            ),
            Progress => (
                "",
                "",
                if w < 47 {
                    "Enter ask   Ctrl+R refresh   Esc chat"
                } else {
                    "Enter ask Copilot   Ctrl+R refresh   Esc chat"
                },
            ),
            Observer => {
                let hint = if reading {
                    "↑↓ scroll   Esc edit   End latest"
                } else if p.submitting {
                    "Editing next question   Esc chat"
                } else if p.before.is_some() {
                    "Ctrl+L latest   Ctrl+O older   Esc chat"
                } else if p.running_id.is_some() {
                    "Ctrl+T stop this reply   Esc chat"
                } else if p.older.is_some() && w < 53 {
                    "Enter ask   Ctrl+O older   Esc chat"
                } else if p.older.is_some() {
                    "Enter ask   Ctrl+O older   Ctrl+R refresh   Esc chat"
                } else {
                    "Enter ask   ↑↓ history   Ctrl+R refresh   Esc chat"
                };
                (" Copilot › ", "Ask about this study", hint)
            }
            _ => (
                " Search › ",
                "Type to filter",
                if p.query != p.editor.text() {
                    "Enter search   Ctrl+U clear   Esc chat"
                } else if p.turn(KeyCode::PageDown).is_some() && p.turn(KeyCode::PageUp).is_some() {
                    "PgUp previous   PgDn more   Esc chat"
                } else if p.turn(KeyCode::PageDown).is_some() {
                    "PgDn more   Ctrl+R refresh   Esc chat"
                } else if p.turn(KeyCode::PageUp).is_some() {
                    "PgUp previous   Ctrl+R refresh   Esc chat"
                } else if p.catalog.entries.is_empty() {
                    "Ctrl+R refresh   Esc chat"
                } else if w >= 55 {
                    "↑↓ select   Enter details   Ctrl+R refresh   Esc chat"
                } else {
                    "↑↓ select   Enter details   Esc chat"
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
        if h > 1 {
            rows.push(paint(Tone::Muted, clip(&format!("  {hint}"), w)));
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        chat.workspace = Some(Workspace::new(&api, &Value::Null, String::new()));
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
        editor.recall_question(&history, None, true);
        assert_eq!(editor.cursor, 2);
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&history, None, true);
        assert_eq!(editor.text(), "原问题");
        editor.insert("？");
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&[], None, false);
        assert_eq!(editor.text(), "样本\n第二行");
        assert_eq!(editor.cursor, 2);
        let _ = editor.render("Ask ", "", 40, 3);
        editor.recall_question(&history, None, true);
        assert_eq!(editor.text(), "原问题？");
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
                assert!(page.question.is_none());
                assert!(page.ask_request().is_none());
                assert_eq!(page.running_id.as_deref(), Some("answer"));
            } else {
                reopened.key(Observer, KeyCode::Up.into());
                let page = reopened.pages.get_mut(&Observer).unwrap();
                assert_eq!(page.editor.text(), "第一问");
                assert_eq!(
                    page.question(page.editor.text()).command_id,
                    sent.command_id
                );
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
        let sent = page.question(page.editor.text());
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = true;
        let draft = desk.take_observer().unwrap();
        let mut reopened = Desk::new(&api, &session);
        reopened.restore_observer(draft);
        assert!(tx.send(Err("response lost".into())).is_ok());
        assert!(reopened.poll(Observer));
        let page = reopened.pages.get_mut(&Observer).unwrap();
        assert_eq!(page.editor.text(), "保留问题");
        assert_eq!(page.editor.cursor, 2);
        assert_eq!(
            page.question(page.editor.text()).command_id,
            sent.command_id
        );
        assert_ne!(page.question("新问题".into()).command_id, sent.command_id);
    }
}
