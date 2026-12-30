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
    (Study, "Trajectory", "Steps, agents and decisions"),
    (Observer, "Observer", "Ask Copilot independently"),
    (Progress, "Progress", "Findings and next steps"),
    (Files, "Files", "Browse the session"),
    (Results, "Results", "Read deliverables and plots"),
    (Calls, "Tools", "Inspect calls and outcomes"),
    (Sessions, "Sessions", "Open or start a study"),
    (Projects, "Projects", "Choose or create a project"),
    (Knowledge, "Knowledge", "Find sources and passages"),
    (Extensions, "Extensions", "Inspect session capabilities"),
    (Environments, "Environments", "View available runtimes"),
    (Schedules, "Schedules", "Inspect scheduled work"),
];

impl Place {
    pub(super) fn label(self) -> &'static str {
        DESTINATIONS
            .iter()
            .find(|x| x.0 == self)
            .map_or("Views", |x| x.1)
    }
    fn shortcut(self) -> (&'static str, &'static str) {
        match self {
            Chat => ("", "主研究 对话 聊天"),
            Study => ("F2", "研究 轨迹 步骤 智能体"),
            Observer => ("F7", "旁路 观测 提问"),
            Progress => ("F8", "进度 进展 报告"),
            Files => ("F3", "文件 目录"),
            Results => ("F4", "成果 结果 表格 曲线"),
            Calls => ("F6", "工具 调用"),
            Sessions => ("", "会话 切换"),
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
    unconfirmed: Option<Question>,
}
impl Editor {
    fn text(&self) -> String {
        self.chars.iter().collect()
    }
    fn insert(&mut self, s: &str) {
        let s: Vec<_> = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', " ")
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .collect();
        let n = s.len();
        self.chars.splice(self.cursor..self.cursor, s);
        self.cursor += n;
    }
    fn edit(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            Char('u') if ctrl => {
                self.chars.clear();
                self.cursor = 0;
            }
            Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.chars.insert(self.cursor, ch);
                self.cursor += 1;
            }
            Left if self.cursor > 0 => self.cursor = super::previous(&self.chars, self.cursor),
            Right if self.cursor < self.chars.len() => {
                self.cursor = super::following(&self.chars, self.cursor)
            }
            Home => self.cursor = 0,
            End => self.cursor = self.chars.len(),
            Backspace if self.cursor > 0 => {
                let at = super::previous(&self.chars, self.cursor);
                self.chars.drain(at..self.cursor);
                self.cursor = at;
            }
            Delete if self.cursor < self.chars.len() => {
                let end = super::following(&self.chars, self.cursor);
                self.chars.drain(self.cursor..end);
            }
            _ => return false,
        }
        true
    }
    fn render(
        &self,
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
        let mut view = View::default();
        view.layout(
            &self.chars,
            self.cursor,
            room.saturating_sub(1).max(1),
            height,
        );
        let col =
            prompt.width() + super::width_of(&self.chars[view.rows[view.row].start..self.cursor]);
        let mut rows = vec![];
        for range in view.rows.iter().skip(view.top).take(height) {
            let prefix = if rows.is_empty() {
                paint(Tone::Accent, prompt)
            } else {
                " ".repeat(prompt.width())
            };
            let value = if self.chars.is_empty() {
                paint(Tone::Muted, clip(placeholder, room))
            } else {
                clip(&self.chars[range.clone()].iter().collect::<String>(), room)
            };
            rows.push(prefix + &value);
        }
        (
            rows,
            (col.min(width.saturating_sub(1)), view.row - view.top),
        )
    }
}

enum Data {
    Catalog(resources::Catalog),
    Lines(Vec<String>),
    List(Vec<Item>),
    Created(Item),
    Conversation(side::Thread),
    Sent,
    Stopped,
}
enum Request {
    Read,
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
}

pub(super) struct ProjectDraft(Box<Page>);

#[derive(Default)]
struct Page {
    catalog: Option<resources::Catalog>,
    detail: Option<usize>,
    editor: Editor,
    items: Vec<Item>,
    selection_lost: bool,
    lines: Vec<String>,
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
    running_id: Option<String>,
    next_poll: Option<Instant>,
    follow: bool,
}
impl Page {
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
        self.other = (!other.chars.is_empty()).then_some(other);
    }

    fn question(&mut self, text: String) -> Question {
        // A lost reply can leave two drafts. The retry ID travels with the
        // original question, even when the user edits the next one first.
        let question = self
            .editor
            .unconfirmed
            .take()
            .filter(|q| q.text == text)
            .unwrap_or_else(|| Question {
                text,
                command_id: crate::id(None),
            });
        self.editor.unconfirmed = Some(question.clone());
        self.swap_draft();
        question
    }

    fn rows(&mut self, w: usize, h: usize) -> Vec<String> {
        if self.width != w {
            self.layout.clear();
            self.width = w;
            let mut view = View::default();
            for line in &self.lines {
                let chars: Vec<_> = display::plain(line).chars().collect();
                view.layout(&chars, 0, w.max(1), usize::MAX);
                for range in &view.rows {
                    let text = clip(&chars[range.clone()].iter().collect::<String>(), w);
                    self.layout.push(
                        if text == "You" || text.starts_with("Copilot ·") || text == "Copilot" {
                            paint(Tone::Accent, text)
                        } else {
                            text
                        },
                    );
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
    fn list(&self, place: Place) -> Vec<(usize, String)> {
        let needle = if self.creation.is_some() {
            String::new()
        } else {
            self.editor.text().to_lowercase()
        };
        let matches = |s: &str| needle.is_empty() || s.to_lowercase().contains(&needle);
        if place.area().is_some() {
            self.catalog
                .iter()
                .flat_map(|catalog| &catalog.entries)
                .enumerate()
                .map(|(i, e)| (i, e.label.clone()))
                .collect()
        } else if place == Chooser {
            DESTINATIONS
                .iter()
                .enumerate()
                .filter(|(_, (target, name, desc))| {
                    let (key, words) = target.shortcut();
                    matches(name) || matches(desc) || matches(key) || matches(words)
                })
                .map(|(i, (target, name, desc))| {
                    (i, format!("{name:14} {:3} {desc}", target.shortcut().0))
                })
                .collect()
        } else {
            self.items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.matches(&needle))
                .map(|(i, item)| (i, item.label.clone()))
                .collect()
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
            && page.editor.unconfirmed.is_none()
            && page.other.is_none()
            && !page.submitting
        {
            return None;
        }
        // Keep in-flight writes with this study. A read is refreshed on re-entry.
        Some(ObserverDraft {
            editor: page.editor,
            other: page.other,
            submission: if page.submitting { page.pending } else { None },
        })
    }
    pub(super) fn restore_observer(&mut self, draft: ObserverDraft) {
        let page = self.pages.entry(Observer).or_default();
        page.editor = draft.editor;
        page.other = draft.other;
        page.submitting = draft.submission.is_some();
        page.pending = draft.submission;
    }
    pub(super) fn take_project(&mut self) -> Option<ProjectDraft> {
        let page = self.pages.remove(&Projects)?;
        page.creation.as_ref()?;
        Some(ProjectDraft(Box::new(page)))
    }
    pub(super) fn restore_project(&mut self, draft: ProjectDraft) {
        self.pages.insert(Projects, *draft.0);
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
        if place.area().is_some() {
            page.catalog = None;
            page.detail = None;
            page.lines.clear();
            page.width = 0;
        }
        let api = self.api.clone();
        let id = self.id.clone();
        let scope = self.scope.clone();
        let query = page.query.clone();
        let project = self.project.as_ref().map(|p| p.id.clone());
        let before = page.before;
        let (tx, rx) = mpsc::channel();
        page.pending = Some(rx);
        page.submitting = !matches!(request, Request::Read);
        page.notice.clear();
        page.next_poll = None;
        thread::spawn(move || {
            let run = || -> Result<Data> {
                match request {
                    Request::Ask(question) => {
                        side::ask(
                            &api,
                            &id,
                            side::Channel::Discuss,
                            &question.text,
                            question.command_id,
                        )?;
                        return Ok(Data::Sent);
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
                    _ => Ok(Data::Catalog(resources::load(
                        &api,
                        &id,
                        place.area().ok_or("Unknown view")?,
                        &query,
                    )?)),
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
                if submitted && page.editor.chars.is_empty() && page.other.is_some() {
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
            Ok(Data::Catalog(catalog)) => page.catalog = Some(catalog),
            Ok(Data::List(items)) => {
                page.replace_items(items);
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
            Ok(result @ (Data::Sent | Data::Stopped)) => {
                if matches!(result, Data::Sent) {
                    page.other = None;
                }
                page.running_id = None;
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
            page.editor.insert(text);
            if place.list() {
                page.position = 0;
            }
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
                page.before = page.older;
                page.follow = true;
                self.start(place, Request::Read);
            }
            Char('l') if ctrl && place == Observer && page.pending.is_none() => {
                page.before = None;
                page.follow = true;
                self.start(place, Request::Read);
            }
            Enter if place == Observer && key.modifiers.contains(KeyModifiers::ALT) => {
                page.editor.insert("\n")
            }
            Enter if place == Progress => return Some(Action::Show(Observer)),
            Enter if page.pending.is_some() => {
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
                let &(i, _) = list.get(page.position)?;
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
                let q = page.editor.text();
                if page.running_id.is_some() || page.before.is_some() || page.next_poll.is_some() {
                    page.notice = "Read the latest answer before asking again.".into();
                } else if !q.trim().is_empty() {
                    let question = page.question(q);
                    self.start(place, Request::Ask(question));
                }
            }
            Enter if place.area().is_some() => {
                let query = page.editor.text();
                if let Some(catalog) = page.catalog.as_ref().filter(|_| page.query == query) {
                    if let Some(entry) = catalog.entries.get(page.position) {
                        page.lines = entry.lines.clone();
                        page.detail = Some(page.position);
                        page.position = 0;
                        page.width = 0;
                    }
                } else {
                    page.query = query;
                    page.position = 0;
                    self.start(place, Request::Read);
                }
            }
            _ if place != Progress => {
                if page.editor.edit(key) && place.list() {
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
        if h > 1 && place == Observer {
            rows.push(paint(
                Tone::Muted,
                clip(
                    "Only Copilot receives these questions. The main conversation stays separate.",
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
        let catalog = page.catalog.as_ref().filter(|_| page.detail.is_none());
        if let Some(catalog) = catalog {
            if !catalog.intro.is_empty() && h > rows.len() + 1 {
                rows.push(paint(Tone::Muted, clip(&catalog.intro, w)));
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
                                "No matching studies. Ctrl+N starts a study."
                            }
                            Projects if self.api.shared.is_none() => {
                                "No matching projects. Ctrl+N creates a project."
                            }
                            _ => "No matches.",
                        },
                        w,
                    ),
                ));
            }
            page.position = page.position.min(choices.len().saturating_sub(1));
            let top = page
                .position
                .saturating_sub(page.span / 2)
                .min(choices.len().saturating_sub(page.span));
            for (i, (_, text)) in choices.into_iter().enumerate().skip(top).take(page.span) {
                let selected = i == page.position && page.creation.is_none();
                let label = clip(&format!("{} {text}", if selected { "›" } else { " " }), w);
                rows.push(if selected {
                    paint(Tone::Selected, label)
                } else {
                    label
                });
            }
        } else {
            rows.extend(page.rows(w, page.span));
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
    ) -> (Vec<String>, Option<(usize, usize)>) {
        let p = self.pages.entry(place).or_default();
        if p.detail.is_some() {
            return (
                vec![paint(
                    Tone::Muted,
                    clip("  Esc list   ↑↓ scroll   PgUp PgDn page", w),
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
            Projects if p.creation.is_some() => (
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
                "Enter open   Ctrl+N new project   Esc back",
            ),
            Sessions => (
                " Find › ",
                "Session title or ID",
                "Enter open   Ctrl+N new study   Esc back",
            ),
            Progress => ("", "", "Enter ask Copilot   Ctrl+R refresh   Esc chat"),
            Observer => {
                let hint = if p.submitting {
                    "Editing next question   Esc chat"
                } else if p.other.is_some() {
                    "Ctrl+P switch drafts   Ctrl+R refresh   Esc chat"
                } else if p.before.is_some() {
                    "Ctrl+L latest   Ctrl+O older   Esc chat"
                } else if p.running_id.is_some() {
                    "Ctrl+T stop this reply   Esc chat"
                } else if p.older.is_some() {
                    "Enter ask   Ctrl+O older   Ctrl+R refresh   Esc chat"
                } else {
                    "Enter ask   Ctrl+R refresh   Esc chat"
                };
                (" Copilot › ", "Ask about this study", hint)
            }
            _ => (
                " Search › ",
                "Type to filter",
                match &p.catalog {
                    _ if p.pending.is_some() => "Esc chat",
                    _ if p.query != p.editor.text() => "Enter search   Ctrl+U clear   Esc chat",
                    None => "Enter retry   Ctrl+R refresh   Esc chat",
                    Some(c) if c.entries.is_empty() => "Ctrl+R refresh   Esc chat",
                    Some(_) => "↑↓ select   Enter details   Ctrl+R refresh   Esc chat",
                },
            ),
        };
        let mut rows = vec![];
        if h >= 6 {
            rows.push(paint(Tone::Muted, "─".repeat(w)))
        }
        let mut cursor = None;
        if place != Progress && h >= 3 {
            let (input, (col, row)) =
                p.editor
                    .render(name, placeholder, w, if h > 12 { 3 } else { 1 });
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
            }],
            ..Default::default()
        });
        desk.key(Knowledge, KeyCode::Enter.into());
        desk.enter(Chooser, Knowledge);
        desk.enter(Knowledge, Chooser);
        let page = &desk.pages[&Knowledge];
        assert_eq!(page.lines, ["Old project"]);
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
        assert!(tx.send(Ok(Data::Catalog(Default::default()))).is_err());
        let (tx, rx) = mpsc::channel();
        desk.pages.get_mut(&Knowledge).unwrap().pending = Some(rx);
        tx.send(Err("Lookup unavailable".into())).unwrap();
        assert!(desk.poll(Knowledge));
        assert!(desk
            .bottom(Knowledge, 80, 10)
            .0
            .join(" ")
            .contains("Enter retry"));
        assert!(desk.pages[&Knowledge].list(Knowledge).is_empty());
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
        tx.send(Ok(Data::Lines(vec!["earlier report".into()])))
            .unwrap();
        assert!(desk.poll(Progress));
        assert_eq!(desk.pages[&Observer].editor.text(), "new question");
        assert_eq!(desk.pages[&Progress].lines, ["earlier report"]);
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
        page.swap_draft();
        page.editor.insert("新问题");
        assert_ne!(
            page.question(page.editor.text()).command_id,
            sent.command_id
        );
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
        let sent = page.question(page.editor.text());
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
        assert_eq!(
            page.question(page.editor.text()).command_id,
            sent.command_id
        );
        assert_eq!(page.editor.text(), "next Q");
    }
}
