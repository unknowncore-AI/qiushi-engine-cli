use super::{
    chat::console::{
        mouse_capture,
        projects::{self, Item},
    },
    chat::Opened,
    display, field,
    scope::ScopeArgs,
    terminal::{clip, paint, Tone},
    ResearchApi, Result,
};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event, KeyCode,
        KeyEventKind, KeyModifiers, MouseEventKind,
    },
    execute, queue,
    style::{Attribute, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    io::{self, IsTerminal, Write},
    sync::mpsc,
    thread,
    time::Duration,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

struct Screen {
    query: String,
    previous: Vec<String>,
}

impl Screen {
    fn open() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let screen = Self {
            query: String::new(),
            previous: Vec::new(),
        };
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Hide,
            EnableBracketedPaste,
            mouse_capture()
        )?;
        Ok(screen)
    }

    fn draw(&mut self, pad: &str, rows: Vec<String>) -> io::Result<()> {
        let mut frame = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if self.previous.get(i) != Some(row) {
                queue!(frame, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
                write!(frame, "{pad}{row}")?;
            }
        }
        if rows.len() < self.previous.len() {
            queue!(
                frame,
                MoveTo(0, rows.len() as u16),
                Clear(ClearType::FromCursorDown)
            )?;
        }
        self.previous = rows;
        let mut out = io::stdout().lock();
        out.write_all(&frame)?;
        out.flush()
    }

    // Only reads may outlive a visit. The receiver belongs to this screen,
    // so a late result cannot replace the next project's list.
    fn load<T: Send + 'static>(
        &mut self,
        label: &str,
        selected_filter: Option<&str>,
        fetch: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        let (send, recv) = mpsc::channel();
        thread::spawn(move || {
            let _ = send.send(fetch().map_err(|error| error.to_string()));
        });
        let mut dirty = true;
        loop {
            let reply = recv.recv_timeout(Duration::from_millis(40));
            // Process a queued filter edit before accepting a session. Otherwise
            // the search term (and Enter) could land in the previous selection's chat.
            while (selected_filter.is_some() || reply.is_err()) && event::poll(Duration::ZERO)? {
                let input = event::read()?;
                if back(&input) {
                    return Ok(None);
                }
                dirty |= self.edit(&input);
                if selected_filter.is_some_and(|filter| filter != self.query) {
                    return Ok(None);
                }
                if matches!(input, Event::Resize(..)) {
                    self.previous.clear();
                    dirty = true;
                }
            }
            match reply {
                Ok(result) => return Ok(Some(result?)),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("Read interrupted".into()),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            if dirty {
                let (width, height) = display::terminal_size();
                let back = if width < 32 { "  Esc" } else { "  Esc back" };
                let space = usize::from(width).saturating_sub(back.len() + 1);
                let mut rows = vec![format!(
                    "{}{}",
                    paint(Tone::Brand, clip(label, space)),
                    paint(Tone::Muted, back)
                )];
                if height > 1 && !self.query.is_empty() {
                    rows.push(filter_line(&self.query, width));
                }
                self.draw("", rows)?;
                dirty = false;
            }
        }
    }

    fn edit(&mut self, input: &Event) -> bool {
        match input {
            Event::Paste(text) => self.query.push_str(&phrase(text)),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Char('u') if ctrl => self.query.clear(),
                    KeyCode::Backspace => {
                        self.query.pop();
                    }
                    KeyCode::Char(c) if !ctrl && !c.is_control() => self.query.push(c),
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }
}

fn back(input: &Event) -> bool {
    matches!(input, Event::Key(key) if key.kind != KeyEventKind::Release
        && (key.code == KeyCode::Esc || key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)))
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            SetAttribute(Attribute::Reset),
            DisableBracketedPaste,
            DisableMouseCapture,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

struct Study {
    id: String,
    subject: String,
    status: String,
    goal: String,
    search: String,
}

impl Study {
    fn session(row: &serde_json::Value) -> Self {
        let id = field(row, "id");
        let title = field(row, "title");
        let goal = phrase(field(row, "goal"));
        let status = display::progress(row);
        let mut search = format!("{id}\n{goal}\n{status}\n{}", projects::summary(&status));
        if title != goal {
            search.push('\n');
            search.push_str(&phrase(title));
        }
        Self {
            id: id.into(),
            subject: display::study_title(row),
            goal: projects::abbreviated(&goal, 256),
            status,
            search: search.to_lowercase(),
        }
    }
}

fn phrase(text: &str) -> String {
    text.split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn filter_line(query: &str, width: u16) -> String {
    let label = if width >= 13 { "Filter: " } else { "/" };
    let mut remaining = usize::from(width.saturating_sub(1)).saturating_sub(label.len());
    let mut start = query.len();
    for (offset, ch) in query.char_indices().rev() {
        let cells = ch.width().unwrap_or(0);
        if cells + usize::from(offset > 0) > remaining {
            return format!("{label}…{}", &query[start..]);
        }
        remaining -= cells;
        if cells != 0 {
            start = offset;
        }
    }
    format!("{label}{query}")
}

fn page(
    api: &ResearchApi,
    scope: &[(&str, String)],
    cursor: Option<String>,
) -> Result<(Vec<Study>, Option<String>)> {
    let mut params = vec![
        ("life", "active".into()),
        ("archive", "active".into()),
        ("limit", "100".into()),
        ("page", "1".into()),
    ];
    params.extend_from_slice(scope);
    if let Some(cursor) = cursor {
        params.push(("cursor", cursor));
    }
    let data = api.request(&["sessions"], &params, None)?;
    let rows = data
        .as_array()
        .or_else(|| data["items"].as_array())
        .ok_or("Missing session list")?;
    let studies = rows.iter().map(Study::session).collect();
    Ok((studies, data["next_cursor"].as_str().map(str::to_owned)))
}

fn picker_hint(projects: bool, filtered: bool, matches: bool, more: bool, width: usize) -> String {
    let tiny = width < 32;
    let mut keys = Vec::new();
    if matches {
        keys.push(if tiny {
            "Enter"
        } else if projects {
            "Enter select"
        } else {
            "Enter open"
        });
    }
    keys.push(if tiny { "Esc" } else { "Esc back" });
    if projects && filtered {
        keys.push(if tiny { "Ctrl+N new" } else { "Ctrl+N create" });
    }
    if more {
        keys.push("Tab older");
    }
    if filtered {
        keys.push("Ctrl+U clear");
    }
    if matches {
        keys.push("↑↓ move");
    }
    projects::hints(width, &keys)
}

fn render(
    screen: &mut Screen,
    matches: &[&Study],
    total: usize,
    more: bool,
    selected: usize,
    projects: bool,
) -> io::Result<usize> {
    use Tone::*;
    let query = &screen.query;
    let (cols, height) = display::terminal_size();
    let height = usize::from(height);
    let pad = if cols >= 44 { "  " } else { "" };
    let width = usize::from(cols).saturating_sub(pad.len() + 1);
    let mut rows = Vec::new();
    if height >= 4 {
        let title = if projects {
            "Choose project"
        } else {
            "Resume session"
        };
        let mut heading = paint(Brand, clip(title, width));
        if total > 0 {
            let count = format!(
                "  {} / {total}{}",
                matches.len(),
                if more { "+" } else { "" }
            );
            if title.len() + count.len() <= width {
                heading.push_str(&paint(Muted, count));
            }
        }
        rows.push(heading);
    }
    if height >= 2 && total > 0 {
        rows.push(if query.is_empty() {
            let hint = match (projects, width) {
                (true, 39..) => "Type a name to find or create a project",
                (true, _) => "Type to find or create",
                (false, 36..) => "Search by title, goal, ID or status",
                _ => "Type to search",
            };
            paint(Muted, clip(hint, width))
        } else {
            filter_line(query, width as u16 + 1)
        });
    }
    let keys = usize::from(height >= 3);
    let gap = usize::from(height >= 9);
    let current = matches.get(selected).copied();
    let mut detail = Vec::new();
    if let Some(study) = current.filter(|_| height >= 5) {
        if projects {
            if study.id.is_empty() {
                detail.push(paint(
                    Muted,
                    clip("New studies will have no project.", width),
                ));
            } else {
                detail.push(paint(
                    Muted,
                    clip(&format!("Project ID  {}", study.id), width),
                ));
            }
        } else {
            let status = format!("{}  ·  {}", study.id, study.status);
            let detail_line = if status.width() <= width {
                &status
            } else {
                &study.id
            };
            detail.push(paint(Muted, clip(detail_line, width)));
            if height >= 8 && !study.goal.is_empty() {
                detail.push(projects::abbreviated(&study.goal, width));
            }
        }
    }
    let count = height
        .saturating_sub(rows.len() + keys + gap * 2 + detail.len())
        .max(1);
    let first = selected
        .saturating_sub(count / 2)
        .min(matches.len().saturating_sub(count));
    let visible = &matches[first..(first + count).min(matches.len())];
    if gap > 0 {
        rows.push(String::new());
    }
    for (i, study) in visible.iter().enumerate() {
        let active = i + first == selected;
        let marker = if active {
            paint(Brand, "› ")
        } else {
            "  ".to_owned()
        };
        let room = width.saturating_sub(2).min(100);
        let line = if projects {
            let current = if study.status.is_empty() {
                ""
            } else {
                "  Current"
            };
            let label = projects::abbreviated(&study.subject, room.saturating_sub(current.len()));
            format!(
                "{}{}",
                paint(if active { Title } else { Normal }, label),
                paint(Accent, clip(current, room))
            )
        } else {
            projects::study_row(&study.id, &study.subject, &study.status, room, active)
        };
        rows.push(marker + &line);
    }
    if visible.is_empty() {
        let message = if projects {
            "No matching projects"
        } else if total == 0 {
            "No sessions to resume"
        } else if more {
            "No match yet. Tab loads older studies."
        } else {
            "No matching sessions"
        };
        rows.push(clip(message, width));
    }
    if gap > 0 {
        rows.push(String::new());
    }
    rows.extend(detail);
    if keys > 0 {
        rows.resize(height - 1, String::new());
        let hint = picker_hint(
            projects,
            !query.trim().is_empty(),
            !matches.is_empty(),
            more,
            width,
        );
        rows.push(paint(Muted, hint));
    }
    screen.draw(pad, rows)?;
    Ok(count)
}

pub(super) fn select_project(
    api: &ResearchApi,
    scope: &ScopeArgs,
    creation: &mut projects::Creation,
) -> Result<Option<Item>> {
    let mut screen = Screen::open()?;
    let (client, owner) = (api.clone(), scope.clone());
    let Some(mut items) = screen.load("Loading projects", None, move || {
        projects::projects(&client, &owner)
    })?
    else {
        return Ok(None);
    };
    if api.shared.is_some() {
        return Ok(items.pop());
    }
    items.insert(
        0,
        Item {
            id: String::new(),
            label: "No project".into(),
            status: String::new(),
        },
    );
    let mut rows = items
        .iter()
        .map(|item| Study {
            id: item.id.clone(),
            subject: item.label.clone(),
            goal: String::new(),
            search: format!("{}\n{}", item.id, item.label).to_lowercase(),
            status: if item.id == scope.project.as_deref().unwrap_or_default() {
                "Selected".into()
            } else {
                String::new()
            },
        })
        .collect();
    match choose(&mut screen, api, &[], &mut rows, &mut None, true)? {
        Selection::Project(title) => Ok(Some(creation.prepare(&title).submit(api, scope)?)),
        Selection::Open(id) => Ok(items.into_iter().find(|item| item.id == id)),
        Selection::Back => Ok(None),
    }
}

pub(super) fn select_session(
    api: &ResearchApi,
    scope: Option<&ScopeArgs>,
    data_dir: Option<&std::path::Path>,
) -> Result<Option<Box<Opened>>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "The session picker needs a terminal. Use sessions --json and resume --session ID."
                .into(),
        );
    }
    let mut screen = Screen::open()?;
    let (client, scope) = (api.clone(), scope.cloned());
    let Some((query, mut rows, mut more)) = screen.load("Loading studies", None, move || {
        let query = scope
            .map(|scope| scope.query(&client))
            .transpose()?
            .unwrap_or_default();
        let (rows, more) = page(&client, &query, None)?;
        Ok((query, rows, more))
    })?
    else {
        return Ok(None);
    };
    loop {
        let Selection::Open(id) = choose(&mut screen, api, &query, &mut rows, &mut more, false)?
        else {
            return Ok(None);
        };
        let client = api.clone();
        let state = crate::service::client_state_dir(api.managed.as_deref().or(data_dir))?;
        let filter = screen.query.clone();
        let opened = screen.load(
            &format!("Opening {}", display::plain(&id)),
            Some(&filter),
            move || Opened::selected(&client, &id, &state),
        )?;
        // Editing the filter revokes the selection, but keeps the loaded pages.
        if screen.query == filter {
            return Ok(opened);
        }
    }
}

enum Selection {
    Open(String),
    Project(String),
    Back,
}

fn choose(
    screen: &mut Screen,
    api: &ResearchApi,
    scope: &[(&'static str, String)],
    studies: &mut Vec<Study>,
    more: &mut Option<String>,
    projects: bool,
) -> Result<Selection> {
    let mut selected = if projects && screen.query.is_empty() {
        studies
            .iter()
            .position(|row| row.status == "Selected")
            .unwrap_or(0)
    } else {
        0
    };
    loop {
        let needle = phrase(&screen.query).to_lowercase();
        let matches: Vec<_> = studies
            .iter()
            .filter(|study| study.search.contains(&needle))
            .collect();
        let last = matches.len().saturating_sub(1);
        let count = render(
            screen,
            &matches,
            studies.len(),
            more.is_some(),
            selected,
            projects,
        )?;
        let input = event::read()?;
        if back(&input) {
            return Ok(Selection::Back);
        }
        if screen.edit(&input) {
            selected = 0;
            continue;
        }
        match input {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Enter if studies.is_empty() => return Ok(Selection::Back),
                    KeyCode::Enter => {
                        if let Some(study) = matches.get(selected) {
                            return Ok(Selection::Open(study.id.clone()));
                        }
                    }
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(last),
                    KeyCode::PageUp => selected = selected.saturating_sub(count),
                    KeyCode::PageDown => selected = (selected + count).min(last),
                    KeyCode::Home => selected = 0,
                    KeyCode::End => selected = last,
                    KeyCode::Tab if more.is_some() => {
                        let (client, scope) = (api.clone(), scope.to_vec());
                        let cursor = more.take();
                        let Some((page, next)) =
                            screen.load("Loading older studies", None, move || {
                                page(&client, &scope, cursor)
                            })?
                        else {
                            return Ok(Selection::Back);
                        };
                        studies.extend(page);
                        *more = next;
                        if phrase(&screen.query).to_lowercase() != needle {
                            selected = 0;
                        }
                    }
                    KeyCode::Char('n') if ctrl && projects && !screen.query.trim().is_empty() => {
                        return Ok(Selection::Project(std::mem::take(&mut screen.query)))
                    }
                    _ => (),
                }
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => selected = selected.saturating_sub(3),
                MouseEventKind::ScrollDown => selected = (selected + 3).min(last),
                _ => (),
            },
            Event::Resize(_, _) => screen.previous.clear(),
            _ => (),
        }
    }
}

#[test]
fn pasted_filters_match_wrapped_goals_and_show_the_edited_end() {
    let query = phrase("观点\r\n  分析\tαβ");
    assert_eq!(query, "观点 分析 αβ");
    assert_eq!(filter_line(&query, 17), "Filter: …分析 αβ");
    assert_eq!(filter_line(&query, 21), "Filter: 观点 分析 αβ");
}

#[test]
fn matching_studies_keep_their_ids_status_and_distinct_goals_on_narrow_screens() {
    let goal = "Analyse the change in temperature across winter SH-1701";
    let study = Study::session(&serde_json::json!({
        "id": "S1201A01", "title": format!("{}-南极组", "冰盖温度测量数据复核".repeat(9)),
        "status": "running", "goal": goal,
    }));
    for query in ["running", "s1201a01", "冰盖温度", "change in temperature"] {
        assert!(study.search.contains(query));
    }
    let row = projects::study_row(&study.id, &study.subject, &study.status, 39, true);
    for part in ["S1201A01", "南极组", "Running"] {
        assert!(row.contains(part), "{row}");
    }
    let detail = projects::abbreviated(&study.goal, 39);
    assert!(detail.ends_with("SH-1701") && detail.width() <= 39);
}

#[test]
fn unfiltered_actions_do_not_hide_how_to_recover_an_empty_search() {
    let sessions = picker_hint(false, true, false, true, 39);
    assert!(sessions.contains("Tab older") && sessions.contains("Esc back"));
    assert!(!sessions.contains("Enter"));
    let projects = picker_hint(true, true, false, false, 23);
    assert!(projects.contains("Ctrl+N") && projects.contains("Esc"));
    assert!(!projects.contains("Enter") && projects.width() <= 23);
}
