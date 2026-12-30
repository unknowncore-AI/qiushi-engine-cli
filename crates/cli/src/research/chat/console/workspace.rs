use super::super::{display, field, Navigation, ResearchApi, Value};
use super::{
    browser::Browser,
    clip,
    desk::{Action, Desk, Place, MAIN},
    paint,
    publications::Publications,
    study::Study,
    trace::Trace,
    transcript::Transcript,
    Tone,
};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{KeyCode, KeyEvent, KeyModifiers},
    queue,
    terminal::{Clear, ClearType},
};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;
use Place::*;

/// All views share one session snapshot. Only Chat edits the main draft.
pub(super) struct Workspace {
    api: ResearchApi,
    roots: Value,
    decisions: Value,
    title: String,
    issue: String,
    usage: String,
    pub transcript: Transcript,
    study: Study,
    trace: Option<Trace>,
    offset: usize,
    page: usize,
    place: Place,
    pub(super) desk: Desk,
    files: Option<Browser>,
    results: Option<Browser>,
    publications: Option<Publications>,
    previous: Vec<String>,
    pub resume: String,
    pub(super) navigation: Option<Navigation>,
}

impl Workspace {
    pub(super) fn new(api: &ResearchApi, session: &Value, resume: String) -> Self {
        let roots = serde_json::json!({"id":session["id"],"scope":session["scope"],"steps":committed(session),
            "working_directory":session["working_directory"],"session_directory":session["session_directory"]});
        Self {
            api: api.clone(),
            roots,
            decisions: session["decisions"].clone(),
            title: headline(session),
            issue: issue_hint(session),
            usage: statistics(session),
            transcript: Transcript::open(session),
            study: Study::new(session),
            trace: None,
            offset: 0,
            page: 1,
            place: Chat,
            desk: Desk::new(api, session),
            files: None,
            results: None,
            publications: None,
            previous: Vec::new(),
            resume,
            navigation: None,
        }
    }
    pub(super) fn focused(&self) -> bool {
        self.place != Chat
    }
    pub(super) fn update(&mut self, session: &Value) {
        if session["steps"].is_array() {
            self.roots["steps"] = committed(session);
        }
        if self.roots["working_directory"] != session["working_directory"]
            || self.roots["session_directory"] != session["session_directory"]
        {
            self.roots["working_directory"] = session["working_directory"].clone();
            self.roots["session_directory"] = session["session_directory"].clone();
            self.files = None;
            self.results = None;
            self.publications = None;
            if matches!(self.place, Files | Results) {
                self.select(self.place);
            }
        }
        if session["scope"].is_object() {
            self.roots["scope"] = session["scope"].clone();
        }
        self.decisions = session["decisions"].clone();
        self.title = headline(session);
        self.issue = issue_hint(session);
        self.usage = statistics(session);
        self.study.update(session);
    }
    pub(super) fn answer_id(&self) -> Option<&str> {
        self.study.answer_id.as_deref()
    }
    pub(super) fn poll(&mut self) -> bool {
        match self.place {
            Chat => self.transcript.poll(&self.decisions),
            Calls => self.trace.as_mut().is_some_and(Trace::poll),
            Files => self.files.as_mut().is_some_and(Browser::poll),
            Results => {
                if let Some(list) = &mut self.publications {
                    list.poll()
                } else {
                    self.results.as_mut().is_some_and(Browser::poll)
                }
            }
            p => self.desk.poll(p),
        }
    }
    pub(super) fn select(&mut self, place: Place) {
        let old = std::mem::replace(&mut self.place, place);
        match place {
            Calls => {
                if self.trace.is_none() || old != Chooser {
                    self.trace = Some(Trace::open(&self.api, field(&self.roots, "id")));
                }
            }
            Results if self.publications.is_some() => {}
            Files | Results => {
                let browser = if place == Files {
                    &mut self.files
                } else {
                    &mut self.results
                };
                if let Some(browser) = browser {
                    if old != Chooser {
                        browser.refresh();
                    }
                } else {
                    *browser = Some(Browser::new(
                        self.api.clone(),
                        &self.roots,
                        place == Results,
                        None,
                    ));
                }
            }
            _ => self.desk.enter(place, old),
        }
    }
    pub(super) fn open_result(&mut self, path: &str) {
        self.place = Results;
        self.publications = None;
        self.results = Some(Browser::new(
            self.api.clone(),
            &self.roots,
            true,
            Some(path),
        ));
    }
    pub(super) fn command(&mut self, line: &str) -> bool {
        if line == "/activity" {
            self.transcript.toggle_tools();
        } else if let Some(place) = Place::command(line) {
            self.select(place);
        } else {
            return false;
        }
        true
    }
    pub(super) fn resize(&mut self) {
        self.previous.clear();
    }
    pub(super) fn paste(&mut self, text: &str) -> bool {
        if self.place.auxiliary() {
            self.desk.paste(self.place, text);
        }
        self.focused()
    }
    pub(super) fn scroll_chat(&mut self, older: bool, lines: Option<usize>) {
        self.transcript
            .read_back(&self.api, field(&self.roots, "id"), older, lines);
    }
    pub(super) fn wheel(&mut self, _column: usize, older: bool) {
        let key = if older { KeyCode::Up } else { KeyCode::Down };
        match self.place {
            Chat => self.scroll_chat(older, Some(3)),
            Study => self.move_study(key, 3),
            p if p.auxiliary() => self.desk.scroll(p, key),
            _ => {
                self.key(key.into(), false);
            }
        }
    }
    fn move_study(&mut self, key: KeyCode, n: usize) {
        use KeyCode::*;
        self.offset = match key {
            Up => self.offset.saturating_sub(n),
            Down => self.offset.saturating_add(n),
            PageUp => self.offset.saturating_sub(self.page),
            PageDown => self.offset.saturating_add(self.page),
            Home => 0,
            End => usize::MAX,
            _ => self.offset,
        };
    }
    fn navigate(&mut self, action: Action) {
        match action {
            Action::Show(place) => self.select(place),
            Action::Open(id) => {
                if self.api.shared.as_ref().is_none_or(|r| r.session.is_none()) {
                    self.navigation = Some(Navigation::Open(id));
                }
            }
            Action::New(project) if self.api.shared.is_none() => {
                if let Ok(mut scope) = crate::research::scope::from_record(&self.roots["scope"]) {
                    scope.project_id = project.as_ref().map(|p| p.id.clone());
                    let label = project.map(|p| p.label);
                    self.navigation = Some(Navigation::New(scope, label));
                }
            }
            _ => {}
        }
    }
    // When a local editor contains a draft, arrows move the caret. The view
    // picker remains reachable with F1. Trace keeps its own paging shortcuts.
    pub(super) fn key(&mut self, key: KeyEvent, editing: bool) -> bool {
        use KeyCode::*;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let arrows = key.modifiers.is_empty()
            && !self.desk.has_text(self.place)
            && (self.focused() || !editing);
        match key.code {
            Char('c') if control => return false,
            F(1) | Tab if self.place == Chooser => self.select(self.desk.back),
            Tab if self.place == Chat && editing => return false,
            F(1) | Tab => self.select(Chooser),
            Char('b') if control => self.select(if self.place == Chooser {
                self.desk.back
            } else {
                Chooser
            }),
            F(2) => self.select(Study),
            F(3) => self.select(Files),
            F(4) => self.select(Results),
            F(5) => {
                self.select(Chat);
                self.transcript.toggle_tools();
            }
            F(6) => self.select(if self.place == Calls { Chat } else { Calls }),
            F(7) => self.select(Observer),
            F(8) => self.select(Progress),
            Left | Right if arrows && MAIN.contains(&self.place) => {
                let index = MAIN.iter().position(|p| *p == self.place).unwrap();
                let step = if key.code == Right { 1 } else { MAIN.len() - 1 };
                self.select(MAIN[(index + step) % MAIN.len()]);
            }
            _ if self.place == Calls => {
                if let Some(trace) = &mut self.trace {
                    if !trace.key(key.code, &self.api, field(&self.roots, "id")) {
                        self.select(Chat);
                    }
                }
            }
            _ if self.place.auxiliary() => {
                if let Some(action) = self.desk.key(self.place, key) {
                    self.navigate(action);
                }
            }
            Char('s') if self.place == Results && key.modifiers.is_empty() => {
                if self.publications.take().is_none() {
                    self.publications = Some(Publications::open(&self.api, &self.roots));
                }
            }
            _ if self.place == Results && self.publications.is_some() => {
                if !self
                    .publications
                    .as_mut()
                    .unwrap()
                    .key(key, &self.api, &self.roots)
                {
                    self.publications = None;
                }
            }
            Esc if self.place == Study => self.select(Chat),
            _ if self.place == Study => match key.code {
                Enter => self.select(Calls),
                Char('/') => {
                    self.select(Chat);
                    return false;
                }
                _ => self.move_study(key.code, 1),
            },
            _ if matches!(self.place, Files | Results) => {
                let browser = if self.place == Files {
                    &mut self.files
                } else {
                    &mut self.results
                };
                if let Some(view) = browser {
                    if !view.key(key) && key.code == Esc {
                        self.select(Chat);
                    }
                }
            }
            PageUp | PageDown => self.scroll_chat(key.code == PageUp, None),
            Up | Down if key.modifiers == KeyModifiers::SHIFT => {
                self.scroll_chat(key.code == Up, Some(1))
            }
            End | Esc if self.transcript.scrolled() && !editing => self.transcript.latest(),
            _ => return false,
        }
        true
    }
    fn header(&self, width: usize, status: &str) -> Vec<String> {
        let id = clip(field(&self.roots, "id"), width.min(20));
        let brand = crate::PRODUCT;
        let badge = if brand.width() + id.width() + 2 <= width {
            format!(
                "{}  {}",
                paint(Tone::Title, brand),
                paint(Tone::Accent, &id)
            )
        } else {
            paint(Tone::Title, &id)
        };
        let used = if brand.width() + id.width() + 2 <= width {
            brand.width() + id.width() + 2
        } else {
            id.width()
        };
        let title = if width > used + 5 {
            format!("   {}", clip(&self.title, width - used - 3))
        } else {
            String::new()
        };
        let status = status
            .strip_suffix(" · Ready for your next message")
            .unwrap_or(status);
        let needs = status.contains("needs attention");
        let status = if status.ends_with(" · /retry-step") {
            clip(&super::compact_inline_status(status, width), width)
        } else if needs {
            attention_status(status, &self.issue, width)
        } else {
            if status.width() > width && status.starts_with("Research in progress · ") {
                let parts: Vec<_> = status.split(" · ").collect();
                let mut compact = vec!["Running"];
                if let Some(step) = parts.iter().find(|p| p.starts_with("Step ")) {
                    compact.push(*step);
                }
                if let Some(last) = parts.last().filter(|p| !p.starts_with("Step ")) {
                    compact.push(*last);
                }
                clip(&compact.join(" · "), width)
            } else {
                clip(status, width)
            }
        };
        let tone = if needs
            || status.starts_with("Waiting for your")
            || status.starts_with("Reconnecting")
            || status.ends_with("/retry-step")
        {
            Tone::Star
        } else if status == "Research complete" {
            Tone::Success
        } else {
            Tone::Accent
        };
        let mut line = paint(tone, &status);
        let room = width.saturating_sub(status.width());
        if !self.usage.is_empty() && room >= self.usage.width() + 2 {
            line.push_str(&" ".repeat(room - self.usage.width()));
            line.push_str(&paint(Tone::Muted, &self.usage));
        }
        vec![badge + &title, line]
    }
    pub(super) fn hint(&self, width: usize, editing: bool) -> &'static str {
        if editing {
            if width >= 64 {
                "Enter send   Alt+Enter newline   PgUp PgDn read   F1/Tab views"
            } else {
                "Enter send   PgUp PgDn read"
            }
        } else if self.transcript.scrolled() {
            "End latest   ↑↓ scroll   PgUp PgDn"
        } else if width >= 76 {
            "← → views   F1/Tab all   ↑↓ scroll   F6 tools   F7 Copilot   / commands"
        } else if width >= 36 {
            "← → views  F1/Tab all  ↑↓ scroll"
        } else {
            "F1/Tab views   ↑↓ scroll"
        }
    }
    fn tabs(&self, width: usize) -> String {
        let mut text = String::new();
        let mut used = 0;
        for place in MAIN {
            let label = place.label();
            if used + label.len() + 2 > width || !MAIN.contains(&self.place) {
                return paint(Tone::Title, clip(self.place.label(), width));
            }
            used += label.len() + 2;
            if *place == self.place {
                text.push_str(&paint(Tone::Selected, format!("[{label}]")));
            } else {
                text.push_str(&paint(Tone::Muted, format!(" {label} ")));
            }
        }
        if used + 10 <= width {
            text.push_str(&paint(Tone::Muted, "   F1 All"));
        }
        text
    }
    fn body(&mut self, width: usize, height: usize) -> Vec<String> {
        match self.place {
            Chat => self.transcript.rows(width, height),
            Study => {
                let total = self.study.height(width);
                self.page = height.saturating_sub(1).max(1);
                self.offset = self.offset.min(total.saturating_sub(height));
                self.study.rows(width, height, self.offset)
            }
            Files => self.files.as_mut().unwrap().rows(width, height),
            Results => {
                if let Some(list) = &mut self.publications {
                    list.rows(width, height)
                } else {
                    self.results.as_mut().unwrap().rows(width, height)
                }
            }
            Calls => self.trace.as_mut().unwrap().rows(width, height),
            place => self.desk.body(place, width, height),
        }
    }
    pub(super) fn draw(
        &mut self,
        width: usize,
        height: usize,
        status: &str,
        bottom: Vec<String>,
        cursor: (usize, usize),
    ) -> io::Result<()> {
        let w = width.saturating_sub(1).max(1);
        let (bottom, cursor) = match self.place {
            Chat => (bottom, Some(cursor)),
            p if p.auxiliary() => self.desk.bottom(p, w, height),
            _ => {
                let hint = match self.place {
                    Calls => self.trace.as_ref().unwrap().hint(width),
                    Study if w < 52 => "↑↓ read   Enter tools   Esc chat",
                    Study => "Enter tools   ↑↓ scroll   ← → views   Esc chat",
                    Results if self.publications.is_some() => {
                        self.publications.as_ref().unwrap().hint()
                    }
                    Results if w < 55 => "Current folder · s step files · Esc",
                    Results => "Current folder   s step files   ← → views   Esc chat",
                    Files if w < 55 => "Current files   ↑↓ move   Esc chat",
                    Files => "Current files   ↑↓ move   ← → views   Esc chat",
                    _ => unreachable!(),
                };
                (
                    vec![paint(Tone::Muted, clip(&format!("  {hint}"), w))],
                    None,
                )
            }
        };
        let h = height.saturating_sub(bottom.len());
        let pad = usize::from(w >= 12);
        let inner = w - 2 * pad;
        let margin = " ".repeat(pad);
        let mut frame = Vec::with_capacity(height);
        if h >= 3 {
            frame.extend(
                self.header(inner, status)
                    .into_iter()
                    .map(|s| format!("{margin}{s}")),
            );
        }
        if h > 5 && (height >= 15 || self.api.shared.is_some()) {
            let label = if let Some(route) = &self.api.shared {
                clip(&format!("─ Shared {}/{} ", route.owner, route.project), w)
            } else {
                String::new()
            };
            frame.push(paint(
                Tone::Muted,
                format!("{label}{}", "─".repeat(w.saturating_sub(label.width()))),
            ));
        }
        if self.focused() && h >= 5 {
            frame.push(format!("{margin}{}", self.tabs(inner)));
        }
        let body = h.saturating_sub(frame.len());
        if body > 0 {
            frame.extend(
                self.body(inner, body)
                    .into_iter()
                    .take(body)
                    .map(|s| format!("{margin}{s}")),
            );
        }
        frame.resize(h, String::new());
        frame.extend(bottom);
        let mut out = Vec::new();
        queue!(out, Hide)?;
        if self.previous.is_empty() {
            queue!(out, Clear(ClearType::All))?;
        }
        for (i, row) in frame.iter().enumerate().take(height) {
            if self.previous.get(i) == Some(row) {
                continue;
            }
            queue!(out, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
            out.extend_from_slice(row.as_bytes());
        }
        if let Some((x, y)) = cursor.filter(|(_, y)| h + y < height) {
            queue!(out, MoveTo(x as u16, (h + y) as u16), Show)?;
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        self.previous = frame;
        Ok(())
    }
}
fn committed(session: &Value) -> Value {
    session["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["status"] == "committed")
        .map(|s| serde_json::json!({"id":s["id"],"run_id":s["run_id"],"ordinal":s["ordinal"]}))
        .collect()
}

fn headline(session: &Value) -> String {
    let subject = display::subject(session);
    let goal = field(session, "goal").trim();
    if field(session, "title").is_empty()
        || goal.is_empty()
        || goal.starts_with(subject.trim_end_matches('…'))
    {
        return subject;
    }
    let brief = goal
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty() && !s.starts_with('#'))
        .unwrap_or("");
    if brief.is_empty() || brief == subject {
        return subject;
    }
    format!("{}  ·  {}", subject, clip(&display::plain(brief), 128))
}

fn statistics(s: &Value) -> String {
    let count = display::active_runs(s).count();
    let mut parts = vec![];
    if count > 1 {
        parts.push(format!("{count} active"));
    }
    if let Some(usage) = display::token_usage(s) {
        parts.push(usage);
    }
    parts.join(" · ")
}

fn issue_hint(session: &Value) -> String {
    let main = &session["main_run"];
    let code = main["delivery_error"]["code"]
        .as_str()
        .or_else(|| main["error"]["code"].as_str())
        .or_else(|| main["error_code"].as_str())
        .unwrap_or_default();
    clip(&code.replace('_', " "), 36)
}

fn attention_status(status: &str, issue: &str, room: usize) -> String {
    let cause = if issue.is_empty() {
        status.strip_prefix("Research ").unwrap_or(status)
    } else {
        issue
    };
    let detail = if issue.is_empty() {
        format!("{status} · /status")
    } else {
        format!("{status} · {issue} · /status")
    };
    if detail.width() <= room {
        detail
    } else if room >= 14 {
        format!("{} · /status", clip(cause, room - " · /status".width()))
    } else {
        "/status".to_owned()
    }
}

#[test]
fn small_headers_keep_the_action_and_never_invent_a_cause() {
    let state = "Research needs attention";
    assert_eq!(
        attention_status(state, "rate limited", 30),
        "rate limited · /status"
    );
    assert_eq!(attention_status(state, "", 30), "needs attention · /status");
    assert_eq!(attention_status(state, "", 10), "/status");
    let issue = issue_hint(&serde_json::json!({"main_run":{"error":{"code":"invalid_request"}}}));
    assert_eq!(
        attention_status(state, &issue, 90),
        "Research needs attention · invalid request · /status"
    );
}

#[test]
fn views_leave_editing_and_the_main_route_alone() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let mut w = Workspace::new(
        &api,
        &serde_json::json!({"id":"A","goal":"光谱测量"}),
        String::new(),
    );
    assert!(!w.key(KeyCode::Right.into(), true));
    assert_eq!(w.place, Chat);
    assert!(w.key(KeyCode::Right.into(), false));
    assert_eq!(w.place, Study);
    assert!(w.paste("cannot be the main message"));
    assert!(w.key(KeyCode::F(1).into(), false));
    assert!(w.paste("trajectory"));
    assert!(w.key(KeyCode::Enter.into(), false));
    assert_eq!(w.place, Study);
    assert!(w.key(KeyCode::Esc.into(), false));
    assert_eq!(w.place, Chat);
    assert!(w.navigation.is_none());
    w.roots["scope"] = serde_json::json!({"user_id":"U","workspace_id":"W","project_id":"old"});
    w.navigate(Action::New(None));
    assert!(
        matches!(w.navigation.take(), Some(Navigation::New(scope, None)) if scope.project_id.is_none())
    );
    let title = w.header(40, "Research in progress · Step 1 · Explore · Orchestrator");
    assert!(title[1].contains("Step 1") && title[1].contains("Orchestrator"));
}
