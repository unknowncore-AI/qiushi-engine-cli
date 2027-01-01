use super::super::{field, Navigation, Opened, ResearchApi, Value};
use super::{
    browser::Browser,
    clip,
    desk::{Action, Desk, Place, MAIN},
    paint,
    publications::Publications,
    status::Status,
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
use std::{
    io::{self, Write},
    path::PathBuf,
    sync::mpsc,
    thread,
};
use unicode_width::UnicodeWidthStr;

use super::super::views::FileRoot;
use Place::*;

/// All views share one session snapshot. Only Chat edits the main draft.
pub(super) struct Workspace {
    api: ResearchApi,
    roots: Value,
    decisions: Value,
    status: Status,
    pub transcript: Transcript,
    study: Study,
    show_preparation: bool,
    trace: Option<Trace>,
    trace_back: Place,
    offset: usize,
    page: usize,
    place: Place,
    reading: bool,
    body_rows: std::ops::Range<usize>,
    tabs: Vec<(usize, std::ops::Range<usize>, Place)>,
    input_rows: std::ops::Range<usize>,
    input_indent: usize,
    pub(super) desk: Desk,
    files: Option<Browser>,
    personal: Option<Browser>,
    show_personal: bool,
    results: Option<Browser>,
    publications: Option<Publications>,
    previous: Vec<String>,
    pub resume: String,
    state: PathBuf,
    opening: Option<mpsc::Receiver<Result<Box<Opened>, String>>>,
    navigation: Option<Navigation>,
}

impl Workspace {
    pub(super) fn new(api: &ResearchApi, session: &Value, resume: String, state: PathBuf) -> Self {
        let roots = serde_json::json!({"id":session["id"],"scope":session["scope"],"steps":committed(session),
            "working_directory":session["working_directory"],"session_directory":session["session_directory"]});
        Self {
            api: api.clone(),
            roots,
            decisions: session["decisions"].clone(),
            status: Status::new(session),
            transcript: Transcript::open(session),
            study: Study::new(session),
            show_preparation: false,
            trace: None,
            trace_back: Chat,
            offset: 0,
            page: 1,
            place: Chat,
            reading: false,
            body_rows: 0..0,
            tabs: Vec::new(),
            input_rows: 0..0,
            input_indent: 0,
            desk: Desk::new(api, session),
            files: None,
            personal: None,
            show_personal: false,
            results: None,
            publications: None,
            previous: Vec::new(),
            resume,
            state,
            opening: None,
            navigation: None,
        }
    }
    pub(super) fn focused(&self) -> bool {
        self.place != Chat
    }
    pub(super) fn turn_path(&self) -> Option<&str> {
        if self.place != Files || self.show_personal {
            return None;
        }
        self.files.as_ref()?.turn_path()
    }
    fn input_path(&self) -> Option<&str> {
        if self.place != Files || self.show_personal {
            return None;
        }
        self.files.as_ref()?.input_path()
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
            self.personal = None;
            self.show_personal = false;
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
        self.status = Status::new(session);
        self.study.update(session);
    }
    pub(super) fn answer_id(&self) -> Option<&str> {
        self.study.answer_id.as_deref()
    }
    pub(super) fn poll(&mut self) -> bool {
        match self.place {
            Chat => self.transcript.poll(&self.decisions),
            Calls => self.trace.as_mut().is_some_and(Trace::poll),
            Files if self.show_personal => self.personal.as_mut().is_some_and(Browser::poll),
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
        self.cancel_opening();
        self.tabs.clear();
        self.body_rows = 0..0;
        self.input_rows = 0..0;
        self.reading = false;
        let old = std::mem::replace(&mut self.place, place);
        match place {
            Calls => {
                if self.trace.is_none() || old != Chooser || self.desk.back != Calls {
                    let source = if old == Chooser { self.desk.back } else { old };
                    self.trace_back = if source == Study { Study } else { Chat };
                    self.trace = Some(Trace::open(&self.api, field(&self.roots, "id")));
                }
            }
            Results if self.publications.is_some() => {}
            Files | Results => {
                let (browser, root) = if place == Results {
                    (&mut self.results, FileRoot::Results)
                } else if self.show_personal {
                    (&mut self.personal, FileRoot::Personal)
                } else {
                    (&mut self.files, FileRoot::Session)
                };
                if let Some(browser) = browser {
                    if old != Chooser {
                        browser.refresh();
                    }
                } else {
                    *browser = Some(Browser::new(self.api.clone(), &self.roots, root, None));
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
            FileRoot::Results,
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
        self.tabs.clear();
        self.body_rows = 0..0;
        self.input_rows = 0..0;
        self.previous.clear();
    }
    pub(super) fn reading(&self) -> bool {
        self.reading
    }

    // Hit-test the rendered rows. The command list, footer and blank separator
    // do not belong to either the transcript or the editor.
    pub(super) fn click(&mut self, row: usize, column: usize) -> Option<(usize, usize)> {
        if let Some((_, _, place)) = self
            .tabs
            .iter()
            .find(|(y, span, _)| row == *y && span.contains(&column))
        {
            if self.place != *place {
                self.select(*place);
            }
            return None;
        }
        if self.body_rows.contains(&row) {
            let browser = match self.place {
                Files if self.show_personal => self.personal.as_mut(),
                Files => self.files.as_mut(),
                Results => self.results.as_mut(),
                _ => None,
            };
            if let Some(browser) = browser {
                browser.click(row - self.body_rows.start);
                return None;
            }
        }
        if matches!(self.place, Chat | Observer) {
            if self.body_rows.contains(&row) {
                self.reading = true;
            } else if self.input_rows.contains(&row) {
                self.reading = false;
                let line = row - self.input_rows.start;
                if self.place == Observer {
                    self.desk.click_observer(line, column);
                } else {
                    return Some((line, column.saturating_sub(self.input_indent)));
                }
            }
        } else if self.place == Calls && self.body_rows.contains(&row) {
            if let Some(trace) = &mut self.trace {
                trace.click(
                    row - self.body_rows.start,
                    &self.api,
                    field(&self.roots, "id"),
                );
            }
        }
        None
    }

    pub(super) fn paste(&mut self, text: &str) -> bool {
        self.cancel_opening();
        self.reading = false;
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
        self.cancel_opening();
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
        let offset = match key {
            Up => self.offset.saturating_sub(n),
            Down => self.offset.saturating_add(n),
            PageUp => self.offset.saturating_sub(self.page),
            PageDown => self.offset.saturating_add(self.page),
            Home => 0,
            End => usize::MAX,
            Char('0') if self.study.has_preparation() => {
                self.show_preparation = true;
                return;
            }
            _ => return,
        };
        self.show_preparation = false;
        self.offset = offset;
    }
    fn switching(&self) -> bool {
        self.opening.is_some() || matches!(self.navigation, Some(Navigation::Open(_)))
    }
    fn cancel_opening(&mut self) {
        if self.switching() {
            self.opening = None;
            self.navigation = None;
            self.desk.sessions_notice(String::new());
        }
    }
    pub(super) fn send_error(&mut self, text: &str) {
        if self.place == Sessions {
            self.cancel_opening();
            let reason = text.lines().next().unwrap_or_default();
            self.desk
                .sessions_notice(format!("Return to Chat for details.\n{reason}"));
        }
    }
    pub(super) fn take_navigation(
        &mut self,
        can_leave: bool,
        dirty: &mut bool,
    ) -> Option<Navigation> {
        if let Some(rx) = &self.opening {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(_) => Err("Read interrupted".into()),
            };
            self.opening = None;
            *dirty = true;
            match result {
                Ok(next) => {
                    self.navigation = Some(Navigation::Open(next));
                    if !can_leave {
                        self.desk
                            .sessions_notice("Finishing send…  Esc back".into());
                    }
                }
                Err(error) => self.desk.sessions_notice(error),
            }
        }
        if !can_leave && self.switching() {
            return None;
        }
        self.navigation.take()
    }
    fn navigate(&mut self, action: Action) {
        match action {
            Action::Show(place) => self.select(place),
            Action::Open(id) => {
                if self.api.shared.as_ref().is_none_or(|r| r.session.is_none()) {
                    let (tx, rx) = mpsc::channel();
                    self.opening = Some(rx);
                    self.desk.sessions_notice(format!(
                        "Opening {}…  Esc back",
                        super::display::plain(&id)
                    ));
                    let api = self.api.clone();
                    let state = self.state.clone();
                    thread::spawn(move || {
                        let _ =
                            tx.send(Opened::selected(&api, &id, &state).map_err(|e| e.to_string()));
                    });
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
        if self.switching() && key.code == Enter {
            return true;
        }
        self.cancel_opening();
        if self.reading {
            match key.code {
                Up | Down => {
                    if self.place == Chat {
                        self.scroll_chat(key.code == Up, Some(1));
                    } else {
                        self.desk.scroll(self.place, key.code);
                    }
                    return true;
                }
                End | Esc => {
                    self.reading = false;
                    if key.code == End {
                        if self.place == Chat {
                            self.transcript.latest();
                        } else {
                            self.desk.scroll(self.place, End);
                        }
                    }
                    return true;
                }
                PageUp | PageDown => {}
                _ => self.reading = false,
            }
        }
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
            F(6) => self.select(if self.place == Calls {
                self.trace_back
            } else {
                Calls
            }),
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
                        self.select(self.trace_back);
                    }
                }
            }
            _ if self.place.auxiliary() => {
                if let Some(action) = self.desk.key(self.place, key) {
                    self.navigate(action);
                }
            }
            Char('/') if !editing && matches!(self.place, Files | Results) => {
                self.select(Chat);
                return false;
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
            Enter
                if self.place == Results
                    && key.modifiers.is_empty()
                    && self
                        .results
                        .as_ref()
                        .is_some_and(Browser::can_check_working_files) =>
            {
                self.show_personal = false;
                self.files = Some(Browser::working_files(self.api.clone(), &self.roots));
                self.select(Files);
            }
            Char('i' | 'I')
                if self.input_path().is_some()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(view) = &mut self.files {
                    view.open_input();
                }
            }
            Char('w' | 'W')
                if self.place == Files
                    && self.api.shared.is_none()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.show_personal = !self.show_personal;
                self.select(Files);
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
                let browser = if self.place == Results {
                    &mut self.results
                } else if self.show_personal {
                    &mut self.personal
                } else {
                    &mut self.files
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
    pub(super) fn prompt(&self, room: usize) -> String {
        if let Some(hint) = self.transcript.reading_hint() {
            return hint;
        }
        if self.reading {
            return "↑↓ scroll   Esc edit   End latest".to_owned();
        }
        if self.transcript.scrolled() {
            return if room >= 36 {
                " End latest   ↑↓ history   PgUp PgDn"
            } else {
                " End latest   ↑↓ history"
            }
            .to_owned();
        }
        let message = if room >= 55 {
            " Message the team   / commands"
        } else if room >= 24 {
            " Message   / commands"
        } else {
            " Message"
        };
        for keys in [
            "↑↓ history   ← → views   F1 all   F6 tools   F7 Copilot",
            "↑↓ history   ← → views   F1 all",
            "← → views   F1 all",
            "F1 views",
            "F1",
        ] {
            if message.len() + keys.chars().count() + 4 <= room {
                let spaces = " ".repeat(room - message.len() - keys.chars().count() - 2);
                return format!("{message}{spaces}{keys}");
            }
        }
        message.to_owned()
    }
    fn tabs(&mut self, width: usize, row: usize, pad: usize) -> String {
        const COMPACT: &[Place] = &[Chat, Study, Progress];
        const ALL: &str = "F1 All";
        let names = |places: &[Place]| places.iter().map(|p| p.label().width() + 2).sum::<usize>();
        let one = [self.place];
        let choices = [MAIN, COMPACT]
            .into_iter()
            .find(|places| places.contains(&self.place) && names(places) + ALL.len() + 2 <= width)
            .unwrap_or(&one);
        if names(choices) > width || !MAIN.contains(&self.place) {
            return paint(Tone::Brand, clip(self.place.label(), width));
        }
        let keys = choices
            .iter()
            .map(|p| match p.shortcut() {
                "" => 0,
                key => key.len() + 1,
            })
            .sum::<usize>();
        let show_keys = names(choices) + keys + ALL.len() + 2 <= width;
        let mut text = String::new();
        let mut used = 0;
        for place in choices {
            let label = if show_keys && !place.shortcut().is_empty() {
                format!("{} {}", place.shortcut(), place.label())
            } else {
                place.label().to_owned()
            };
            let start = pad + used;
            used += label.width() + 2;
            self.tabs.push((row, start..pad + used, *place));
            if *place == self.place {
                text.push_str(&paint(Tone::Brand, format!("›{label} ")));
            } else {
                text.push_str(&paint(Tone::Muted, format!(" {label} ")));
            }
        }
        if used + 2 + ALL.len() <= width {
            let start = pad + used + 2;
            self.tabs.push((row, start..start + ALL.len(), Chooser));
            text.push_str(&paint(Tone::Muted, format!("  {ALL}")));
        }
        text
    }
    fn body(&mut self, width: usize, height: usize) -> Vec<String> {
        match self.place {
            Chat => self.transcript.rows(width, height),
            Study => {
                let total = self.study.height(width);
                self.page = height.saturating_sub(1).max(1);
                if self.show_preparation {
                    self.offset = self.study.preparation_row(width).unwrap_or(0);
                }
                self.offset = self.offset.min(total.saturating_sub(height));
                self.study.rows(width, height, self.offset)
            }
            Files if self.show_personal => self.personal.as_mut().unwrap().rows(width, height),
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
        input: (std::ops::Range<usize>, usize),
    ) -> io::Result<()> {
        let w = width.saturating_sub(1).max(1);
        let (bottom, cursor) = match self.place {
            Chat => (bottom, Some(cursor)),
            p if p.auxiliary() => self.desk.bottom(p, w, height, self.reading),
            _ => {
                let hint = match self.place {
                    Calls => self.trace.as_ref().unwrap().hint(w.saturating_sub(2)),
                    Study if self.study.has_preparation() && w < 44 => {
                        "0 Spirit   Enter tools   Esc chat"
                    }
                    Study if self.study.has_preparation() && w < 71 => {
                        "0 Spirit   Home latest   Enter all tools   Esc chat"
                    }
                    Study if self.study.has_preparation() => {
                        "0 Preparation   Home latest   Enter all tools   ↑↓ scroll   Esc chat"
                    }
                    Study if w < 49 => "Enter tools   ↑↓ scroll   Esc chat",
                    Study => "Enter tools   ↑↓ scroll   ← → views   Esc chat",
                    Files
                        if !self.show_personal
                            && self.files.as_ref().is_some_and(Browser::reading_input) =>
                    {
                        if w < 44 {
                            "Original input   Esc back"
                        } else {
                            "Original input   PgUp PgDn scroll   Esc back"
                        }
                    }
                    Files if self.input_path().is_some() && self.turn_path().is_some() => {
                        "I original input   T tool call   Esc back"
                    }
                    Files if self.input_path().is_some() => "I original input   Esc back",
                    Files if self.turn_path().is_some() => "T /tool   type call number   Esc back",
                    Results if self.publications.is_some() => {
                        self.publications.as_ref().unwrap().hint()
                    }
                    Results => self.results.as_ref().unwrap().hint(true, w),
                    Files if self.show_personal && w < 49 => "Workspace   W session   Esc back",
                    Files if self.show_personal => "Workspace   W session   Esc back   ← → views",
                    Files
                        if self.api.shared.is_none()
                            && self.files.as_ref().is_some_and(Browser::in_workspace) =>
                    {
                        if w < 38 {
                            "Working files  Esc back"
                        } else {
                            "Working files  W workspace  Esc back"
                        }
                    }
                    Files if self.api.shared.is_none() && w < 49 => {
                        "Session   W workspace   Esc back"
                    }
                    Files if self.api.shared.is_none() => {
                        "Session   W workspace   Esc back   ← → views"
                    }
                    Files => self.files.as_ref().unwrap().hint(false, w),
                    _ => unreachable!(),
                };
                (
                    vec![paint(Tone::Muted, clip(&format!("  {hint}"), w))],
                    None,
                )
            }
        };
        let pad = usize::from(w >= 12);
        let inner = w - 2 * pad;
        let margin = " ".repeat(pad);
        let remaining = height.saturating_sub(bottom.len());
        let show_status = remaining >= 4;
        let h = remaining - usize::from(show_status);
        let mut frame = Vec::with_capacity(height);
        if h >= 2 {
            frame.push(format!("{margin}{}", self.status.header(inner)));
        }
        let scope = self.api.shared.as_ref().filter(|_| h >= 4).map(|route| {
            let label = format!("Shared  {}/{}", route.owner, route.project);
            format!("{margin}{}", paint(Tone::Muted, clip(&label, inner)))
        });
        let body_end = h - usize::from(scope.is_some());
        self.tabs.clear();
        if h >= 13 || self.focused() && h >= 4 {
            frame.push(format!("{margin}{}", self.tabs(inner, frame.len(), pad)));
        }
        let space = h >= 13 || self.place == Chat && h >= 11;
        if space {
            frame.push(String::new());
        }
        self.body_rows = frame.len()..body_end;
        self.input_indent = input.1;
        self.input_rows = match self.place {
            Chat => h + input.0.start..h + input.0.end,
            Observer if cursor.is_some() => h..h + bottom.len().saturating_sub(1),
            _ => 0..0,
        };
        let body = self.body_rows.len();
        if body > 0 {
            frame.extend(
                self.body(inner, body)
                    .into_iter()
                    .take(body)
                    .map(|s| format!("{margin}{s}")),
            );
        }
        if space && self.place == Chat {
            if let Some(speaker) = self.transcript.continued_speaker(inner) {
                frame[1] = format!("{margin}{speaker}");
            }
        }
        frame.resize(body_end, String::new());
        frame.extend(scope);
        frame.extend(bottom);
        if show_status {
            frame.push(format!("{margin}{}", self.status.footer(inner, status)));
        }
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
        if let Some((x, y)) = cursor.filter(|(_, y)| !self.reading && h + y < height) {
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

#[test]
fn clicks_select_the_transcript_or_the_visible_editor_rows() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let mut w = Workspace::new(&api, &Value::Null, String::new(), PathBuf::new());
    w.body_rows = 1..6;
    w.input_rows = 7..9;
    w.input_indent = 5;
    w.transcript.push(&"long message\n".repeat(20));
    w.transcript.rows(30, 5);
    assert!(!w.key(KeyCode::Up.into(), false));
    assert_eq!(w.click(4, 12), None);
    assert!(w.key(KeyCode::Up.into(), true));
    assert!(w.transcript.scrolled());
    assert_eq!(w.click(8, 10), Some((1, 5)));
    assert!(!w.key(KeyCode::Up.into(), false));
    assert!(w.transcript.scrolled());
    w.click(4, 12);
    assert!(!w.key(KeyCode::Char('z').into(), true));
    assert!(!w.reading());
}

#[test]
fn preparation_follows_the_wrapped_trajectory_without_inventing_a_step_for_direct_runs() {
    use serde_json::json;
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let mut session = json!({
        "run_history":{"sections":{"initial":{"total":1,"statuses":{"completed":1}}}},
        "steps":[{"ordinal":1,"id":"s","run_id":"r","role":"Agent1","status":"committed"}],
        "conversation":[
            {"source_run_id":"r","content":[{"type":"text","text":"First calculation."}]},
            {"step_id":"s","actor":"Agent1","content":[{"type":"text","text":"Revised calculation."}]},
            {"step_id":"s","actor":"SessionSpirit","content":[{"type":"text","text":"Review."}]}
        ]
    });
    let mut w = Workspace::new(&api, &session, String::new(), PathBuf::new());
    w.select(Study);
    assert!(w.body(50, 4).join("\n").contains("Revised calculation."));
    w.key(KeyCode::Char('0').into(), false);
    for width in [50, 18, 79] {
        assert!(w.body(width, 1)[0].contains("✓ Step 0"));
    }
    session["steps"]
        .as_array_mut()
        .unwrap()
        .push(json!({"ordinal":2,"role":"Agent3","status":"running"}));
    w.update(&session);
    assert!(w.body(50, 1)[0].contains("✓ Step 0"));
    w.key(KeyCode::Home.into(), false);
    assert!(w.body(50, 2)[1].contains("Step 2"));
    session["run_history"] = Value::Null;
    w.update(&session);
    w.key(KeyCode::Char('0').into(), false);
    assert!(!w.body(50, 12).join("\n").contains("Step 0"));
}

#[test]
fn only_visible_tabs_accept_clicks() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let mut w = Workspace::new(&api, &Value::Null, String::new(), PathBuf::new());
    let tabs = w.tabs(77, 1, 1);
    assert!(tabs.contains("F2 Trajectory") && tabs.contains("F8 Progress"));
    w.click(1, 11);
    assert_eq!(w.place, Study);
    w.select(Chat);
    let tabs = w.tabs(37, 1, 1);
    assert!(tabs.contains("Trajectory") && tabs.contains("Progress") && tabs.contains("F1 All"));
    w.click(1, 34);
    assert_eq!(w.place, Chooser);
    w.select(Study);
    w.tabs(80, 1, 1);
    w.click(0, 3);
    assert_eq!(w.place, Study);
    w.click(1, 3);
    assert_eq!(w.place, Chat);
    w.select(Study);
    w.tabs(26, 1, 1);
    w.click(1, 3);
    assert_eq!(w.place, Study);
    w.tabs(80, 1, 1);
    w.resize();
    w.click(1, 3);
    assert_eq!(w.place, Study);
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
        PathBuf::new(),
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
    let title = w
        .status
        .footer(40, "Research in progress · Step 1 · Explore · Orchestrator");
    assert!(title.contains("Step 1") && title.contains("Orchestrator"));
}

#[test]
fn changing_the_selected_study_abandons_only_its_read() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let mut w = Workspace::new(
        &api,
        &serde_json::json!({"id":"A"}),
        String::new(),
        PathBuf::new(),
    );
    w.place = Sessions;
    w.desk.sessions_notice("Opening B".into());
    let (old, receive) = mpsc::channel();
    w.opening = Some(receive);
    w.key(KeyCode::Enter.into(), false);
    assert!(w.switching());
    w.key(KeyCode::Down.into(), false);
    assert!(old.send(Err("Late reply from B".into())).is_err());

    let (late, receive) = mpsc::channel();
    w.opening = Some(receive);
    w.send_error("Goal changed\nUnapplied edit");
    assert!(late.send(Err("Late reply".into())).is_err());
    assert!(!w.switching());
    let notice = w.desk.body(Sessions, 40, 5).join(" ");
    assert!(notice.contains("Goal changed") && !notice.contains("Unapplied edit"));

    let (next, receive) = mpsc::channel();
    w.opening = Some(receive);
    next.send(Err("C unavailable".into())).unwrap();
    let mut dirty = false;
    assert!(w.take_navigation(true, &mut dirty).is_none());
    assert!(dirty && !w.switching());
    assert!(w
        .desk
        .body(Sessions, 40, 4)
        .join(" ")
        .contains("C unavailable"));
    w.key(KeyCode::Esc.into(), false);
    assert_eq!(w.place, Chat);
    assert_eq!(w.roots["id"], "A");
}
