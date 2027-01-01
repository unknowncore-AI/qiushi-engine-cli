mod browser;
pub(super) mod demo;
mod desk;
mod menu;
mod plot;
pub(in crate::research) mod projects;
mod publications;
mod resources;
mod side;
mod status;
mod study;
pub(in crate::research) use study::Panel;
mod trace;
mod transcript;
mod workspace;
use super::{ResearchApi, ToolState, Value};
use workspace::Workspace;
mod welcome;
use super::super::{display, Result};
use crossterm::{
    cursor::{MoveTo, MoveToColumn, MoveUp},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event, KeyCode,
        KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute, queue,
    terminal::{self, Clear, ClearType, LeaveAlternateScreen},
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::mpsc,
    thread,
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;
pub(in crate::research) use welcome::Home;

use super::super::terminal::{clip, grapheme_width, paint, Tone};

// Button tracking includes the wheel without streaming every pointer movement
// over SSH. Windows consoles need the native event mode.
pub(in crate::research) fn mouse_capture() -> impl crossterm::Command {
    #[cfg(not(windows))]
    {
        crossterm::style::Print("\x1b[?1000h\x1b[?1006h")
    }
    #[cfg(windows)]
    {
        event::EnableMouseCapture
    }
}

pub(super) enum Input {
    Waiting,
    Exit,
    Line(String),
}

fn cells(ch: char) -> usize {
    match ch {
        '\t' | '\n' => 1,
        _ => ch.width().unwrap_or(0),
    }
}

// The buffers and saved drafts use char offsets. Measure whole graphemes,
// keeping their original ranges for wrapping and cursor placement.
fn for_each_cell(text: &[char], mut visit: impl FnMut(std::ops::Range<usize>, usize)) {
    if text.iter().all(char::is_ascii) {
        for (i, &ch) in text.iter().enumerate() {
            visit(i..i + 1, cells(ch));
        }
        return;
    }
    let line: String = text.iter().collect();
    let mut start = 0;
    for g in line.graphemes(true) {
        let end = start + g.chars().count();
        visit(start..end, grapheme_width(g));
        start = end;
    }
}

fn width_of(chars: &[char]) -> usize {
    let mut width = 0;
    for_each_cell(chars, |_, size| width += size);
    width
}

fn advance(column: &mut usize, size: usize, cols: usize) -> bool {
    let wraps = *column > 0 && *column + size > cols;
    *column = if wraps { size } else { *column + size };
    wraps
}

struct Frame {
    indent: usize,
    above: usize,
}

#[derive(Default)]
struct View {
    rows: Vec<std::ops::Range<usize>>,
    top: usize,
    row: usize,
    column: Option<usize>,
    drawn: Option<Frame>,
}

impl View {
    fn notice(text: &str, width: usize, tone: Tone) -> Vec<String> {
        let chars: Vec<char> = display::plain(text).replace('\t', "    ").chars().collect();
        if chars.is_empty() {
            return Vec::new();
        }
        let mut view = View::default();
        view.layout(&chars, 0, width.max(1), 1);
        view.rows
            .into_iter()
            .map(|r| paint(tone, clip(&chars[r].iter().collect::<String>(), width)))
            .collect()
    }

    fn layout(&mut self, text: &[char], cursor: usize, cols: usize, height: usize) {
        self.rows.clear();
        let (mut start, mut used) = (0, 0);
        let (mut boundary, mut word_width) = (0, 0);
        for_each_cell(text, |range, size| {
            let i = range.start;
            let ch = text[i];
            if ch == '\n' {
                self.rows.push(start..i);
                start = range.end;
                used = 0;
            } else {
                word_width += size;
                if advance(&mut used, size, cols) {
                    // Keep short words intact. Long paths and text without spaces still wrap by cell.
                    let split = if boundary > start
                        && !ch.is_whitespace()
                        && i - boundary < cols / 2
                        && word_width <= cols.div_ceil(2)
                    {
                        used = word_width;
                        boundary
                    } else {
                        i
                    };
                    self.rows.push(start..split);
                    start = split;
                }
            }
            if ch.is_whitespace() {
                boundary = range.end;
                word_width = 0;
            }
        });
        self.rows.push(start..text.len());
        self.row = self.rows.partition_point(|r| r.start <= cursor) - 1;
        self.top = self
            .top
            .min(self.row)
            .min(self.rows.len().saturating_sub(height))
            .max((self.row + 1).saturating_sub(height));
    }

    fn vertical(&mut self, text: &[char], cursor: usize, up: bool) -> Option<usize> {
        let target = if up {
            self.row.checked_sub(1)?
        } else {
            self.row + 1
        };
        self.rows.get(target)?;
        let start = self.rows[self.row].start;
        let goal = *self
            .column
            .get_or_insert_with(|| width_of(&text[start..cursor]));
        self.at_column(text, target, goal)
    }

    fn at_column(&self, text: &[char], target: usize, goal: usize) -> Option<usize> {
        let row = self.rows.get(target)?;
        let mut used = 0;
        let mut next = row.start;
        let mut last = next;
        for_each_cell(&text[row.clone()], |range, size| {
            used += size;
            if used <= goal {
                last = next;
                next = row.start + range.end;
            }
        });
        if self.rows.get(target + 1).is_some_and(|r| r.start == next) {
            next = last;
        }
        Some(next)
    }

    fn resize(&mut self, text: &[char], cursor: usize, cols: usize) {
        self.column = None;
        let Some(frame) = &mut self.drawn else {
            return;
        };
        frame.above = self.row - self.top;
        for row in &self.rows[self.top..=self.row] {
            let wraps = frame.indent.saturating_sub(1) / cols;
            let mut column = frame.indent - wraps * cols;
            frame.above += wraps;
            for_each_cell(&text[row.clone()], |range, size| {
                if row.start + range.start <= cursor {
                    frame.above += usize::from(advance(&mut column, size, cols));
                }
            });
        }
    }

    fn erase(&mut self, out: &mut impl Write) -> io::Result<()> {
        if let Some(frame) = self.drawn.take() {
            if frame.above > 0 {
                queue!(out, MoveUp(frame.above.min(u16::MAX as usize) as u16))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))
        } else {
            queue!(out, MoveToColumn(0))
        }
    }
}

fn grapheme_at(text: &[char], at: usize) -> std::ops::Range<usize> {
    if at == text.len() {
        return at..at;
    }
    if text[at].is_ascii()
        && (at == 0 || text[at - 1].is_ascii())
        && text.get(at + 1).is_none_or(char::is_ascii)
    {
        return at..at + 1;
    }
    let start = text[..at]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |i| i + 1);
    let line = text[start..]
        .split_inclusive(|&c| c == '\n')
        .next()
        .unwrap();
    let mut found = at..at + 1;
    for_each_cell(line, |range, _| {
        if range.contains(&(at - start)) {
            found = start + range.start..start + range.end;
        }
    });
    found
}

// Inserting a joiner or removing a separator can merge the two sides.
fn align_cursor(text: &[char], cursor: &mut usize) {
    let at = *cursor;
    if at > 0 && at < text.len() && !(text[at - 1].is_ascii() && text[at].is_ascii()) {
        *cursor = grapheme_at(text, at - 1).end;
    }
}

fn word(text: &[char], cursor: usize, backwards: bool) -> usize {
    let mut i = cursor;
    if backwards {
        while i > 0 && text[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !text[i - 1].is_whitespace() {
            i -= 1;
        }
    } else {
        while i < text.len() && !text[i].is_whitespace() {
            i += 1;
        }
        while i < text.len() && text[i].is_whitespace() {
            i += 1;
        }
    }
    i
}

fn paste_text(text: &mut Vec<char>, cursor: &mut usize, value: &str) {
    let chars: Vec<_> = value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|ch| !ch.is_control() || matches!(*ch, '\n' | '\t'))
        .collect();
    let count = chars.len();
    text.splice(*cursor..*cursor, chars);
    *cursor += count;
    align_cursor(text, cursor);
}

fn line_break(key: KeyEvent) -> bool {
    key.code == KeyCode::Enter
        && key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT)
        || key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL
}

// Both composers store character indices. Selection, submission and history
// belong to their respective views and never pass through this function.
fn edit_text(text: &mut Vec<char>, cursor: &mut usize, key: KeyEvent) -> bool {
    use KeyCode::*;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let by_word = key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    let at = *cursor;
    let line_start = || {
        text[..at]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1)
    };
    let line_end = || {
        text[at..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(text.len(), |i| at + i)
    };
    match key.code {
        Left if by_word => *cursor = word(text, at, true),
        Right if by_word => *cursor = word(text, at, false),
        Left => *cursor = grapheme_at(text, at.saturating_sub(1)).start,
        Right => *cursor = grapheme_at(text, at).end,
        Home if ctrl => *cursor = 0,
        End if ctrl => *cursor = text.len(),
        Home => *cursor = line_start(),
        End => *cursor = line_end(),
        Char('a') if ctrl => *cursor = line_start(),
        Char('e') if ctrl => *cursor = line_end(),
        Char('u' | 'w') if ctrl => {
            let start = if key.code == Char('u') {
                line_start()
            } else {
                word(text, at, true)
            };
            text.drain(start..at);
            *cursor = start;
        }
        Char('k') if ctrl => {
            let end = line_end();
            text.drain(at..end + usize::from(end == at && end < text.len()));
        }
        Backspace if at > 0 => {
            let start = if by_word {
                word(text, at, true)
            } else {
                grapheme_at(text, at - 1).start
            };
            text.drain(start..at);
            *cursor = start;
        }
        Delete if at < text.len() => {
            let end = if by_word {
                word(text, at, false)
            } else {
                grapheme_at(text, at).end
            };
            text.drain(at..end);
        }
        Char(ch) if !ctrl && !ch.is_control() => {
            text.insert(at, ch);
            *cursor += 1;
        }
        _ => return false,
    }
    align_cursor(text, cursor);
    true
}

fn write_chunk(
    out: &mut impl Write,
    actor: &str,
    text: &str,
    previous: Option<usize>,
    cols: usize,
) -> io::Result<usize> {
    let (mut column, text) = match previous {
        None => {
            write!(out, "{}\r\n", paint(Tone::Accent, display::plain(actor)))?;
            (0, text)
        }
        Some(column) if column < cols => {
            queue!(out, MoveUp(1), MoveToColumn(column as u16))?;
            (column, text)
        }
        Some(_) => (0, text.strip_prefix('\n').unwrap_or(text)),
    };
    write!(out, "{}\r\n", text.replace('\n', "\r\n"))?;
    for ch in text.chars() {
        match ch {
            '\n' => column = 0,
            '\t' => column = (column + 8 - column % 8).min(cols - 1),
            _ => {
                advance(&mut column, cells(ch), cols);
            }
        }
    }
    Ok(column)
}

#[derive(Default)]
struct Recall {
    // None is the unsent draft. Only keep modified history entries while
    // browsing, leaving the actual sent messages unchanged.
    index: Option<usize>,
    edits: std::collections::BTreeMap<Option<usize>, (Vec<char>, usize)>,
}

impl Recall {
    fn navigate(
        history: &[String],
        position: &mut Option<Recall>,
        text: &mut Vec<char>,
        cursor: &mut usize,
        older: bool,
        messages_only: bool,
    ) {
        let current = position.as_ref().and_then(|recall| recall.index);
        let include = |&i: &usize| {
            let text = &history[i];
            !messages_only || !text.starts_with('/') || text.starts_with("//")
        };
        let next = if older {
            let Some(i) = (0..current.unwrap_or(history.len())).rev().find(include) else {
                return;
            };
            Some(i)
        } else if let Some(i) = current {
            (i + 1..history.len()).find(include)
        } else {
            return;
        };

        let recall = position.get_or_insert_with(Self::default);
        if current.is_none_or(|i| !history[i].chars().eq(text.iter().copied())) {
            recall
                .edits
                .insert(current, (std::mem::take(text), *cursor));
        }
        recall.index = next;
        if let Some(edit) = recall.edits.remove(&next) {
            (*text, *cursor) = edit;
        } else if let Some(i) = next {
            text.clear();
            text.extend(history[i].chars());
            *cursor = text.len();
        }
        if next.is_none() && recall.edits.is_empty() {
            *position = None;
        }
    }

    // Only the input in the composer was submitted. Other edited history
    // entries still belong to the original, unsent draft.
    fn submitted(position: &mut Option<Self>) -> (Vec<char>, usize) {
        let Some(recall) = position else {
            return Default::default();
        };
        recall.index = None;
        let draft = recall.edits.remove(&None).unwrap_or_default();
        if recall.edits.is_empty() {
            *position = None;
        }
        draft
    }

    fn limit(history: &mut Vec<String>, position: &mut Option<Self>) {
        if history.len() > 100 {
            history.remove(0);
            if let Some(recall) = position {
                recall.evict_oldest();
                if recall.index.is_none() && recall.edits.is_empty() {
                    *position = None;
                }
            }
        }
    }

    fn evict_oldest(&mut self) {
        self.index = self.index.map(|i| i.saturating_sub(1));
        self.edits = std::mem::take(&mut self.edits)
            .into_iter()
            .filter(|(i, _)| *i != Some(0))
            .map(|(i, edit)| (i.map(|n| n - 1), edit))
            .collect();
    }
}

#[derive(Default)]
struct SavedDraft {
    text: Vec<char>,
    cursor: usize,
    recall: Option<Recall>,
    menu: menu::Menu,
}

pub(super) struct SessionDraft {
    unread_errors: String,
    observer: Option<desk::ObserverDraft>,
    project: Option<desk::ProjectDraft>,
    draft: SavedDraft,
    history: Vec<String>,
    to: Option<String>,
}
#[derive(Default)]
pub(super) struct Console {
    interactive: bool,
    pipe: Option<mpsc::Receiver<io::Result<String>>>,
    text: Vec<char>,
    cursor: usize,
    prompt: String,
    status: String,
    dirty: bool,
    history: Vec<String>,
    recall: Option<Recall>,
    view: View,
    live: Option<(String, usize)>,
    home: Option<welcome::Welcome>,
    workspace: Option<Workspace>,
    last_header: Vec<u8>,
    anchor: usize,
    menu: menu::Menu,
    saved: Option<SavedDraft>,
    editing: Option<(u64, String)>,
    pub(super) form: Option<super::form::Form>,
    unread_errors: String,
}

impl Console {
    pub(super) fn open() -> Result<Self> {
        let mut console = Self::default();
        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            terminal::enable_raw_mode()?;
            if let Err(error) = execute!(io::stdout(), EnableBracketedPaste) {
                let _ = terminal::disable_raw_mode();
                return Err(error.into());
            }
            console.interactive = true;
        } else {
            let (send, receive) = mpsc::channel();
            thread::spawn(move || {
                for line in io::stdin().lock().lines() {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            console.pipe = Some(receive);
        }
        console.dirty = true;
        console.anchor = usize::MAX;
        Ok(console)
    }

    pub(super) fn workspace(
        &mut self,
        api: &ResearchApi,
        session: &Value,
        resume: &str,
        result: Option<&str>,
        state: std::path::PathBuf,
    ) -> Result<bool> {
        if !self.interactive || std::env::var("TERM").as_deref() == Ok("dumb") {
            return Ok(false);
        }
        let mut workspace = Workspace::new(api, session, resume.to_owned(), state);
        if let Some(path) = result {
            workspace.open_result(path);
        }
        self.workspace = Some(workspace);
        execute!(
            io::stdout(),
            terminal::EnterAlternateScreen,
            mouse_capture()
        )?;
        Ok(true)
    }

    pub(super) fn suspend_workspace(&mut self) -> Result<()> {
        execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            crossterm::cursor::Show,
            LeaveAlternateScreen
        )?;
        terminal::disable_raw_mode()?;
        self.interactive = false;
        Ok(())
    }
    pub(super) fn resume_workspace(&mut self, error: Option<&str>) -> Result<()> {
        terminal::enable_raw_mode()?;
        self.interactive = true;
        execute!(
            io::stdout(),
            EnableBracketedPaste,
            terminal::EnterAlternateScreen,
            mouse_capture()
        )?;
        if let Some(workspace) = &mut self.workspace {
            workspace.resize();
            if let Some(error) = error {
                workspace.select(desk::Place::Chat);
                workspace.transcript.inspect(&display::plain(error));
            }
        }
        self.dirty = true;
        Ok(())
    }
    pub(super) fn detach(&mut self, draft: &SessionDraft) -> Result<()> {
        if self.workspace.is_some() {
            execute!(
                io::stdout(),
                DisableMouseCapture,
                crossterm::cursor::Show,
                LeaveAlternateScreen
            )?;
        }
        if let Some(workspace) = self.workspace.take() {
            self.write(&format!("Detached. Return with {}", workspace.resume))?;
            if !draft.unread_errors.is_empty() {
                self.write(&draft.unread_errors)?;
            }
        }
        Ok(())
    }
    pub(super) fn update(&mut self, session: &Value) {
        if let Some(workspace) = &mut self.workspace {
            workspace.update(session);
            self.dirty = true;
        }
    }
    pub(super) fn navigation(&mut self, can_leave: bool) -> Option<super::Navigation> {
        let work = self.workspace.as_mut()?;
        let next = work.take_navigation(can_leave, &mut self.dirty)?;
        if self.editing.is_some() || self.form.is_some() {
            work.select(desk::Place::Chat);
            work.transcript
                .push("Finish editing or press Esc before changing studies.");
            self.dirty = true;
            return None;
        }
        Some(next)
    }
    pub(super) fn restore_session(&mut self, draft: SessionDraft, to: &mut Option<String>) {
        self.history = draft.history;
        self.unread_errors = draft.unread_errors;
        self.saved = Some(draft.draft);
        self.restore_draft();
        *to = draft.to;
        if let (Some(work), Some(observer)) = (&mut self.workspace, draft.observer) {
            work.desk.restore_observer(observer);
        }
        if let (Some(work), Some(project)) = (&mut self.workspace, draft.project) {
            work.desk.restore_project(project);
        }
    }
    // Use the already loaded conversation on first open. A shared project can
    // contain other researchers' prompts, so only recall local input there.
    pub(super) fn seed_history(&mut self, session: &Value) {
        let owner = &session["scope"]["user_id"];
        let prompts = session["conversation"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter(|m| {
                m["actor"] == "human"
                    && matches!(
                        m["kind"].as_str(),
                        Some("communication" | "response" | "original_goal")
                    )
                    && (m["human_user_id"].is_null()
                        || m["human_user_id"] == "local"
                        || &m["human_user_id"] == owner)
            })
            .filter_map(|m| {
                let [block] = m["content"].as_array()?.as_slice() else {
                    return None;
                };
                if block["type"] != "text" {
                    return None;
                }
                let mut text = display::plain(block["text"].as_str()?);
                if text.trim().is_empty() {
                    return None;
                }
                // A literal path must not turn into a command on Enter.
                if text.starts_with('/') {
                    text.insert(0, '/');
                }
                Some(text)
            });
        self.history = prompts.take(100).collect();
        self.history.reverse();
    }

    pub(super) fn session_draft(&mut self, to: Option<String>) -> SessionDraft {
        if self.saved.is_some() {
            self.restore_draft();
        }
        SessionDraft {
            unread_errors: std::mem::take(&mut self.unread_errors),
            observer: self.workspace.as_mut().and_then(|w| w.desk.take_observer()),
            project: self.workspace.as_mut().and_then(|w| w.desk.take_project()),
            draft: SavedDraft {
                text: std::mem::take(&mut self.text),
                cursor: self.cursor,
                recall: self.recall.take(),
                menu: std::mem::take(&mut self.menu),
            },
            history: std::mem::take(&mut self.history),
            to,
        }
    }
    pub(super) fn panel(&mut self, line: &str) -> bool {
        let handled = self.workspace.as_mut().is_some_and(|w| w.command(line));
        self.dirty |= handled;
        handled
    }
    // A rejected edit is not retryable. Keep its text with the original session
    // until Chat can actually show it, even if another view currently has focus.
    pub(super) fn send_error(&mut self, text: &str) -> Result<()> {
        let Some(work) = &mut self.workspace else {
            return self.write(text);
        };
        let text = display::plain(text);
        work.send_error(&text);
        if !self.unread_errors.is_empty() {
            self.unread_errors.push_str("\n\n");
        }
        self.unread_errors.push_str(&text);
        self.dirty = true;
        Ok(())
    }

    pub(super) fn inspect_progress(&mut self, text: &str) -> Result<()> {
        // Full-screen inspection opens at the top. Inline terminals leave the tail in view.
        let width = usize::from(display::terminal_size().0.saturating_sub(1));
        let block = progress_block(self.workspace.is_some(), width, &self.status, text);
        self.inspect(&block)
    }

    pub(super) fn inspect(&mut self, text: &str) -> Result<()> {
        if let Some(workspace) = &mut self.workspace {
            workspace.transcript.inspect(&display::plain(text));
            self.dirty = true;
            Ok(())
        } else {
            self.write(text)
        }
    }

    pub(super) fn status(&mut self, text: String) {
        self.status = text;
        self.dirty = true;
    }

    pub(super) fn opening(&mut self, text: &str) -> Result<()> {
        if !self.interactive {
            return self.write(text);
        }
        let text = display::plain(text);
        let (metadata, history) = text.split_once("\n\n").unwrap_or((&text, ""));
        let mut out = io::stdout().lock();
        let mut lines = metadata.lines();
        let heading = lines.next().unwrap_or_default();
        let (id, state) = heading.split_once(" · ").unwrap_or((heading, ""));
        write!(
            out,
            "\r\n  {}  {}   {}\r\n",
            paint(Tone::Title, crate::PRODUCT),
            paint(Tone::Title, id),
            paint(Tone::Accent, state)
        )?;
        if let Some(title) = lines.next() {
            write!(out, "  {}\r\n", paint(Tone::Title, title))?;
        }
        for line in lines {
            write!(out, "  {}\r\n", paint(Tone::Muted, line))?;
        }
        write!(out, "\r\n")?;
        out.flush()?;
        drop(out);
        if !history.is_empty() {
            self.write(history)?;
        }
        Ok(())
    }

    pub(super) fn tool(
        &mut self,
        run: &str,
        call: &str,
        text: &str,
        state: ToolState,
    ) -> Result<()> {
        if let Some(workspace) = &mut self.workspace {
            workspace
                .transcript
                .tool(run, call, &display::plain(text), state);
            self.dirty = true;
        } else if state == ToolState::Attention {
            self.write(&format!("! {text}"))?;
        } else if state != ToolState::Succeeded {
            self.write(text)?;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, text: &str) -> Result<()> {
        let text = display::plain(text);
        let mut output = io::stdout().lock();
        if let Some(workspace) = &mut self.workspace {
            workspace.transcript.push(&text);
            self.dirty = true;
            return Ok(());
        }
        let live = self.live.take().is_some();
        if self.interactive {
            self.view.erase(&mut output)?;
            for line in text.split('\n') {
                if matches!(
                    line,
                    "You" | "Spirit" | "Orchestrator" | "Preceptor" | "Constructor" | "Actuator"
                ) {
                    write!(output, "{}\r\n", paint(Tone::Accent, line))?;
                } else if line.starts_with("Use /history ")
                    || line.starts_with("Return with ")
                    || line.starts_with("Type / for ")
                {
                    write!(output, "{}\r\n", paint(Tone::Muted, line))?;
                } else {
                    write!(output, "{line}\r\n")?;
                }
            }
            write!(output, "\r\n")?;
        } else {
            if live {
                writeln!(output)?;
            }
            writeln!(output, "{text}")?;
        }
        output.flush()?;
        self.dirty = true;
        Ok(())
    }

    pub(super) fn stream(&mut self, id: &str, actor: &str, text: &str) -> Result<()> {
        let text = display::plain(text);
        if text.is_empty() {
            return Ok(());
        }
        if let Some(workspace) = &mut self.workspace {
            workspace
                .transcript
                .stream(id, &display::plain(actor), &text);
            self.dirty = true;
            return Ok(());
        }
        let previous = self
            .live
            .as_ref()
            .filter(|(run, _)| run == id)
            .map(|(_, column)| *column);
        let mut output = io::stdout().lock();
        let column = if self.interactive {
            self.view.erase(&mut output)?;
            write_chunk(
                &mut output,
                actor,
                &text,
                previous,
                usize::from(display::terminal_size().0),
            )?
        } else {
            if previous.is_none() {
                if self.live.is_some() {
                    writeln!(output)?;
                }
                writeln!(output, "{}", display::plain(actor))?;
            }
            write!(output, "{text}")?;
            0
        };
        output.flush()?;
        self.live = Some((id.into(), column));
        self.dirty = true;
        Ok(())
    }

    pub(super) fn finish_stream(&mut self, id: &str) -> Result<()> {
        if let Some(workspace) = &mut self.workspace {
            workspace.transcript.finish(id);
            self.dirty = true;
            return Ok(());
        }
        if self.live.as_ref().is_some_and(|(run, _)| run == id) {
            self.live = None;
            if self.interactive {
                let mut output = io::stdout().lock();
                self.view.erase(&mut output)?;
                write!(output, "\r\n")?;
            } else {
                writeln!(io::stdout())?;
            }
            io::stdout().flush()?;
            self.dirty = true;
        }
        Ok(())
    }

    fn menu_options(&self) -> Vec<menu::Entry> {
        if self.editing.is_some()
            || self.form.is_some()
            || self.workspace.as_ref().is_some_and(|w| w.focused())
        {
            return Vec::new();
        }
        self.menu.options(self.home.is_some(), &self.text)
    }

    fn redraw(&mut self) -> Result<()> {
        let placeholder = if self.editing.is_some() {
            "Enter the research objective"
        } else {
            self.form.as_ref().map_or(
                "Message the research team   / commands",
                super::form::Form::hint,
            )
        };
        if let Some(w) = &mut self.workspace {
            self.dirty |= w.poll();
            if !w.focused() && !self.unread_errors.is_empty() {
                w.transcript.inspect(&self.unread_errors);
                self.unread_errors = String::new();
                self.dirty = true;
            }
        }
        if !self.interactive || !self.dirty {
            return Ok(());
        }
        let (cols, lines) = display::terminal_size();
        let (width, lines) = (usize::from(cols.saturating_sub(1)), usize::from(lines));
        let home = self.home.is_some();
        let options = self.menu_options();
        if !options.is_empty() && self.menu.index >= options.len() {
            self.menu.index = 0;
        }
        let footer = usize::from(lines >= 3 && width >= 10);
        let compact = self.workspace.is_some() && lines < 15;
        let rules = usize::from(lines >= 6 && width >= 18 && !compact);
        let available = lines - footer - (if home { 2 } else { 1 }) * rules;
        let body = if self.workspace.is_some() {
            (lines / 2).min(6).min(available.saturating_sub(1))
        } else {
            0
        };
        let available = available - body;
        let menu = self
            .menu
            .rows(&options, width, available.saturating_sub(1).min(7));
        let reserved = self
            .home
            .as_ref()
            .map_or(0, |home| home.note.lines().count());
        let height = (available - menu.len()).saturating_sub(reserved).clamp(
            1,
            if home {
                12
            } else if compact {
                3
            } else {
                8
            },
        );
        let prompt = if self.editing.is_some() && width >= 16 {
            " Objective › "
        } else if self.prompt.chars().map(cells).sum::<usize>() + 2 < width {
            &self.prompt
        } else if width >= 4 {
            "› "
        } else {
            ""
        };
        let prefix = prompt.chars().map(cells).sum::<usize>();
        let mut frame = Vec::new();
        let view = &mut self.view;
        view.layout(
            &self.text,
            self.cursor,
            width.saturating_sub(prefix).max(1),
            height,
        );
        let end = (view.top + height).min(view.rows.len());
        let visible = end - view.top;
        if let Some(workspace) = &mut self.workspace {
            let scrolled = workspace.transcript.scrolled();
            let reading = workspace.reading();
            let mut bottom = menu;
            let regular = bottom.is_empty()
                && self.editing.is_none()
                && self.form.is_none()
                && self.saved.is_none()
                && view.rows.len() == visible;
            let hint = if !bottom.is_empty() {
                let keys = if width >= 58 {
                    "↑↓ select   Enter choose   Tab complete   Esc close"
                } else {
                    "↑↓  Enter  Tab  Esc"
                };
                format!("{}/{}  {keys}", self.menu.index + 1, options.len())
            } else if self.editing.is_some() && !workspace.focused() {
                "Enter save goal   Esc discard   Alt+Enter new line".to_owned()
            } else if self.form.is_some() && !workspace.focused() {
                "/back  Esc discard".to_owned()
            } else if self.saved.is_some() && !workspace.focused() {
                "Esc back to draft".to_owned()
            } else if regular && reading {
                "↑↓ scroll   Esc edit   End latest".into()
            } else if regular {
                String::new()
            } else {
                "Enter send   Alt+Enter new line".to_owned()
            };
            if lines >= 14 && bottom.is_empty() {
                // Keep the editor under the pointer when switching focus.
                bottom.push(if reading && regular && !self.text.is_empty() {
                    paint(Tone::Muted, clip(&format!("  {hint}"), width))
                } else {
                    String::new()
                });
            }
            let input_top = bottom.len();
            let caret = input_top + view.row - view.top;
            let column = prefix + width_of(&self.text[view.rows[view.row].start..self.cursor]);
            for (i, row) in view.rows[view.top..end].iter().enumerate() {
                let indent = " ".repeat(prefix);
                let label = if i == 0 { prompt } else { &indent };
                let empty = self.text.is_empty();
                let input = if empty && regular {
                    workspace.prompt(width.saturating_sub(prefix))
                } else if empty {
                    placeholder.to_owned()
                } else {
                    self.text[row.clone()]
                        .iter()
                        .collect::<String>()
                        .replace('\t', "⇥")
                };
                bottom.push(crate::research::terminal::composer(
                    label, &input, width, empty,
                ));
            }
            if footer != 0 && !regular {
                let count = if view.rows.len() > visible {
                    format!("{}/{}  ", view.row + 1, view.rows.len())
                } else {
                    String::new()
                };
                bottom.push(paint(Tone::Muted, clip(&format!("  {count}{hint}"), width)));
            }
            workspace.draw(
                usize::from(cols),
                lines,
                &self.status,
                bottom,
                (column.min(width), caret),
                (input_top..input_top + visible, prefix),
            )?;
            self.dirty = scrolled != workspace.transcript.scrolled();
            return Ok(());
        }
        let rule = paint(Tone::Muted, "─".repeat(width));
        if let Some(welcome) = &self.home {
            let start = available - menu.len() - visible;
            let notes = if menu.is_empty() {
                welcome.notes(width, start.saturating_sub(1))
            } else {
                Vec::new()
            };
            let heading = welcome.header(
                width,
                start.saturating_sub(notes.len() + 1),
                &self.text,
                !menu.is_empty(),
            );
            let offset = usize::from(start > heading.len() + notes.len() + 1);
            let mut top = Vec::new();
            for (i, row) in heading.iter().enumerate() {
                queue!(top, MoveTo(0, (offset + i) as u16))?;
                write!(top, "{row}")?;
            }
            if top != self.last_header || self.anchor == usize::MAX {
                queue!(frame, MoveTo(0, 0), Clear(ClearType::All))?;
                frame.extend_from_slice(&top);
                self.last_header = top;
            }
            queue!(
                frame,
                MoveTo(0, self.anchor.min(start - notes.len()) as u16),
                Clear(ClearType::FromCursorDown)
            )?;
            self.anchor = start - notes.len();
            queue!(frame, MoveTo(0, self.anchor as u16))?;
            for row in notes {
                write!(frame, "{row}\r\n")?;
            }
            for row in &menu {
                write!(frame, "{row}\r\n")?;
            }
            if rules != 0 {
                write!(frame, "{rule}\r\n")?;
            }
        } else {
            view.erase(&mut frame)?;
        }
        let indent = " ".repeat(prefix);
        for (i, row) in view.rows[view.top..end].iter().enumerate() {
            if i == 0 {
                write!(frame, "{}", paint(Tone::Accent, prompt))?;
            } else {
                write!(frame, "\r\n{indent}")?;
            }
            let line = &self.text[row.clone()];
            if line.starts_with(&['#']) && home {
                write!(
                    frame,
                    "{}",
                    paint(
                        Tone::Title,
                        line.iter().collect::<String>().replace('\t', "⇥")
                    )
                )?;
            } else {
                for &ch in line {
                    write!(frame, "{}", if ch == '\t' { '⇥' } else { ch })?;
                }
            }
        }
        if self.text.is_empty() {
            let hint = if home {
                if width < 33 {
                    "New study goal"
                } else {
                    "Type or paste a research goal"
                }
            } else {
                placeholder
            };
            write!(
                frame,
                "{}",
                paint(Tone::Muted, clip(hint, width.saturating_sub(prefix)))
            )?;
        }
        let mut below = end - 1 - view.row;
        if rules != 0 {
            write!(frame, "\r\n{rule}")?;
            below += 1;
        }
        if !home {
            for row in &menu {
                write!(frame, "\r\n{row}")?;
            }
            below += menu.len();
        }
        if footer != 0 {
            let mut hint = if !menu.is_empty() {
                let keys = if width >= 58 {
                    "↑↓ select   Enter choose   Tab complete   Esc close"
                } else {
                    "↑↓  Enter  Tab  Esc"
                };
                format!("{}/{}  {keys}", self.menu.index + 1, options.len())
            } else if let Some(welcome) = &self.home {
                welcome.hint(width.saturating_sub(2), &self.text, self.saved.is_some())
            } else {
                compact_inline_status(&self.status, width.saturating_sub(2))
            };
            if view.rows.len() > visible {
                hint = format!("Line {}/{}   {hint}", view.row + 1, view.rows.len());
            }
            write!(
                frame,
                "\r\n  {}",
                paint(Tone::Muted, clip(&hint, width.saturating_sub(2)))
            )?;
            below += 1;
        }
        if below > 0 {
            queue!(frame, MoveUp(below as u16))?;
        }
        let column = prefix + width_of(&self.text[view.rows[view.row].start..self.cursor]);
        queue!(frame, MoveToColumn(column.min(width) as u16))?;
        let mut output = io::stdout().lock();
        output.write_all(&frame)?;
        output.flush()?;
        if !home {
            view.drawn = Some(Frame {
                indent: prefix,
                above: view.row - view.top,
            });
        }
        self.dirty = false;
        Ok(())
    }

    fn history(&mut self, older: bool) {
        self.recall_input(older, false);
    }

    fn recall_input(&mut self, older: bool, messages_only: bool) {
        if self.editing.is_some() || self.form.is_some() {
            return;
        }
        Recall::navigate(
            &self.history,
            &mut self.recall,
            &mut self.text,
            &mut self.cursor,
            older,
            messages_only,
        );
        self.view.column = None;
    }

    pub(super) fn open_form(&mut self, form: super::form::Form) -> Result<()> {
        self.save_draft(Vec::new());
        self.inspect(&form.prompt())?;
        self.form = Some(form);
        Ok(())
    }

    pub(super) fn form_input(
        &mut self,
        decisions: &Value,
        line: &str,
    ) -> Result<Option<super::Pending>> {
        let Some(active) = &mut self.form else {
            return Ok(None);
        };
        if line == "/cancel" {
            self.close_form();
            self.write("Answer discarded.")?;
        } else {
            match active.input(decisions, line) {
                Ok(Some(request)) => {
                    self.close_form();
                    return Ok(Some(request));
                }
                Ok(None) => {
                    let text = active.prompt();
                    self.inspect(&text)?;
                }
                Err(error) => {
                    if !active.current(decisions) {
                        self.close_form();
                    }
                    self.write(&error.to_string())?;
                }
            }
        }
        Ok(None)
    }

    fn close_form(&mut self) {
        self.form = None;
        self.restore_draft();
    }

    pub(super) fn edit_goal(&mut self, revision: u64, goal: &str) {
        // Pin the revision the user actually saw, even if another client edits
        // the objective while this composer is open.
        self.save_draft(goal.chars().collect());
        self.editing = Some((revision, goal.to_owned()));
        self.dirty = true;
    }

    pub(super) fn finish_goal(&mut self, session: &str, line: &str) -> Option<super::Pending> {
        let (revision, original) = self.editing.take()?;
        self.restore_draft();
        if line.trim().is_empty() || line == original {
            return None;
        }
        Some(super::Pending::new(
            &["sessions", session, "goals"],
            serde_json::json!({
                "goal": line, "expected_revision": revision, "reason": "User edited the research objective"
            }),
        ))
    }

    pub(super) fn editing_goal(&self) -> bool {
        self.editing.is_some()
    }

    fn open_commands(&mut self) {
        self.save_draft(vec!['/']);
    }

    fn save_draft(&mut self, input: Vec<char>) {
        let cursor = input.len();
        self.saved = Some(SavedDraft {
            text: std::mem::replace(&mut self.text, input),
            cursor: std::mem::replace(&mut self.cursor, cursor),
            recall: self.recall.take(),
            menu: std::mem::take(&mut self.menu),
        });
    }

    fn restore_draft(&mut self) {
        self.editing = None;
        let draft = self.saved.take().unwrap_or_else(|| {
            let (text, cursor) = Recall::submitted(&mut self.recall);
            SavedDraft {
                text,
                cursor,
                recall: self.recall.take(),
                ..SavedDraft::default()
            }
        });
        self.text = draft.text;
        self.cursor = draft.cursor;
        self.recall = draft.recall;
        self.menu = draft.menu;
        self.dirty = true;
    }

    fn take_line(&mut self) -> Option<String> {
        if self.editing.is_some() || self.form.is_some() {
            self.cursor = 0;
            return Some(std::mem::take(&mut self.text).into_iter().collect());
        }
        let line: String = self.text.iter().collect();
        if self.saved.is_some()
            && self.workspace.is_none()
            && (!line.starts_with('/') || line.starts_with("//"))
        {
            self.restore_draft();
            return None;
        }
        if !line.trim().is_empty() {
            if !line.starts_with('/') || line.starts_with("//") {
                if let Some(w) = &mut self.workspace {
                    w.transcript.latest();
                }
            }
            self.history.push(line.clone());
        }
        self.restore_draft();
        Recall::limit(&mut self.history, &mut self.recall);
        Some(line)
    }

    pub(super) fn read(&mut self, prompt: &str) -> Result<Input> {
        if let Some(pipe) = &self.pipe {
            return match pipe.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => Ok(Input::Line(line?)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(Input::Waiting),
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Input::Exit),
            };
        }
        if self.prompt != prompt {
            self.prompt = prompt.into();
            self.dirty = true;
        }
        self.redraw()?;
        if !event::poll(Duration::from_millis(if self.workspace.is_some() {
            24
        } else {
            50
        }))? {
            return Ok(Input::Waiting);
        }
        self.handle(event::read()?)
    }

    fn handle(&mut self, event: Event) -> Result<Input> {
        match event {
            Event::Resize(_, _) => {
                if let Some(w) = &mut self.workspace {
                    w.resize();
                }
                self.anchor = usize::MAX;
                self.view.resize(
                    &self.text,
                    self.cursor,
                    usize::from(display::terminal_size().0),
                );
                self.live = None;
                self.dirty = true;
            }
            Event::Mouse(mouse) => {
                if let Some(w) = &mut self.workspace {
                    let col = usize::from(mouse.column);
                    match mouse.kind {
                        MouseEventKind::ScrollUp => w.wheel(col, true),
                        MouseEventKind::ScrollDown => w.wheel(col, false),
                        MouseEventKind::Down(MouseButton::Left) => {
                            if let Some((row, column)) = w.click(usize::from(mouse.row), col) {
                                if let Some(cursor) =
                                    self.view.at_column(&self.text, self.view.top + row, column)
                                {
                                    self.cursor = cursor;
                                }
                            }
                            self.view.column = None;
                        }
                        _ => return Ok(Input::Waiting),
                    }
                    self.dirty = true;
                }
            }
            Event::Paste(text) => {
                if let Some(w) = &mut self.workspace {
                    if w.paste(&text) {
                        self.dirty = true;
                        return Ok(Input::Waiting);
                    }
                }
                self.view.column = None;
                self.menu = menu::Menu::default();
                paste_text(&mut self.text, &mut self.cursor, &text);
                self.dirty = true;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    self.view.column = None;
                }
                self.dirty = true;
                let options = self.menu_options();
                if let Some(w) = &mut self.workspace {
                    if matches!(key.code, KeyCode::Char('t' | 'T'))
                        && !control
                        && !alt
                        && self.saved.is_none()
                    {
                        if let Some(path) = w.turn_path() {
                            let command = format!("/tool {path} ").chars().collect();
                            w.select(desk::Place::Chat);
                            self.save_draft(command);
                            return Ok(Input::Waiting);
                        }
                    }
                    if w.key(
                        key,
                        !options.is_empty() || !self.text.is_empty() && key.code != KeyCode::Tab,
                    ) {
                        return Ok(Input::Waiting);
                    }
                }
                match key.code {
                    KeyCode::Char('g')
                        if control && self.home.is_some() && self.saved.is_none() =>
                    {
                        return Ok(Input::Line("/projects".into()));
                    }
                    KeyCode::Char('o' | 'r')
                        if control
                            && (self.home.is_some()
                                || self.workspace.is_some() && key.code == KeyCode::Char('o'))
                            && self.saved.is_none() =>
                    {
                        if key.code == KeyCode::Char('r') {
                            return Ok(Input::Line("/resume".into()));
                        }
                        self.open_commands();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Esc if self.form.is_some() => {
                        return Ok(Input::Line("/cancel".into()));
                    }
                    KeyCode::Esc if self.saved.is_some() => {
                        self.restore_draft();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Esc if !options.is_empty() => {
                        if self.text == ['/'] {
                            self.text.clear();
                            self.cursor = 0;
                        }
                        self.menu.hidden = true;
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Esc
                        if self
                            .workspace
                            .as_ref()
                            .is_some_and(|w| w.transcript.scrolled()) =>
                    {
                        self.workspace.as_mut().unwrap().transcript.latest();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Up | KeyCode::Down if !options.is_empty() => {
                        let delta = if key.code == KeyCode::Up {
                            options.len() - 1
                        } else {
                            1
                        };
                        self.menu.index = (self.menu.index + delta) % options.len();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Tab | KeyCode::Enter
                        if !options.is_empty()
                            && !alt
                            && !key.modifiers.contains(KeyModifiers::SHIFT)
                            && self.cursor == self.text.len() =>
                    {
                        let choice = options[self.menu.index].0;
                        let complete = choice.trim_end().chars().eq(self.text.iter().copied());
                        self.text = choice.chars().collect();
                        if choice == "/answer " {
                            if let Some(id) = self.workspace.as_ref().and_then(Workspace::answer_id)
                            {
                                self.text.extend(id.chars());
                                self.text.push(' ');
                            }
                        }
                        self.cursor = self.text.len();
                        self.menu = menu::Menu::default();
                        self.menu.hidden = choice != "/to ";
                        if key.code == KeyCode::Tab
                            || choice.ends_with(' ')
                            || (!complete && self.home.is_none() && menu::changes_study(choice))
                        {
                            return Ok(Input::Waiting);
                        }
                    }
                    _ => self.menu = menu::Menu::default(),
                }
                match key.code {
                    KeyCode::Char('c') if control => return Ok(Input::Exit),
                    KeyCode::Char('d') if control && self.text.is_empty() => {
                        return Ok(Input::Exit)
                    }
                    _ if line_break(key) => {
                        self.text.insert(self.cursor, '\n');
                        self.cursor += 1;
                    }
                    KeyCode::Enter => {
                        let Some(line) = self.take_line() else {
                            return Ok(Input::Waiting);
                        };
                        if self.home.is_some() || self.workspace.is_some() {
                            return Ok(Input::Line(line));
                        }
                        let mut output = io::stdout().lock();
                        self.view.erase(&mut output)?;
                        output.flush()?;
                        return Ok(Input::Line(line));
                    }
                    KeyCode::Char('p' | 'n') if control => {
                        self.history(key.code == KeyCode::Char('p'))
                    }
                    KeyCode::Up | KeyCode::Down => {
                        let up = key.code == KeyCode::Up;
                        if let Some(cursor) = self.view.vertical(&self.text, self.cursor, up) {
                            self.cursor = cursor;
                        } else {
                            self.recall_input(up, self.workspace.is_some() && self.saved.is_none());
                        }
                    }
                    _ => {
                        edit_text(&mut self.text, &mut self.cursor, key);
                    }
                }
                self.dirty = true;
            }
            _ => {}
        }
        Ok(Input::Waiting)
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if self.interactive {
            let mut output = io::stdout().lock();
            if self.workspace.is_some() {
                let _ = execute!(output, DisableMouseCapture);
            }
            if self.home.is_some() || self.workspace.is_some() {
                let _ = execute!(output, crossterm::cursor::Show, LeaveAlternateScreen);
            } else {
                let _ = self.view.erase(&mut output);
            }
            let _ = execute!(output, DisableBracketedPaste);
            let _ = terminal::disable_raw_mode();
        }
    }
}

fn progress_block(fullscreen: bool, width: usize, status: &str, text: &str) -> String {
    if fullscreen {
        return format!("Session · {status}\n{text}");
    }
    let session_line = format!("Session · {status}");
    if let Some(state) = status.strip_suffix(" · /retry-step") {
        if width > 0 && unicode_width::UnicodeWidthStr::width(session_line.as_str()) > width {
            return format!("{text}\nSession · {state}\nRetry · /retry-step");
        }
    }
    format!("{text}\n{session_line}")
}

fn compact_inline_status(status: &str, max_width: usize) -> String {
    let fits = |s: &str| unicode_width::UnicodeWidthStr::width(s) <= max_width;
    if fits(status) {
        return status.to_owned();
    }
    let state = status.split(" · ").next().unwrap_or_default();
    let step = status.split(" · ").find(|s| s.starts_with("Step "));
    if status.ends_with(" · /retry-step") {
        let short_state = state.strip_prefix("Research ").unwrap_or(state);
        if let Some(step) = step {
            let candidate = format!("{step} · {short_state} · /retry-step");
            if fits(&candidate) {
                return candidate;
            }
            let step_retry = format!("{step} · /retry-step");
            if fits(&step_retry) {
                return step_retry;
            }
        }
        let state_retry = format!("{short_state} · /retry-step");
        if fits(&state_retry) {
            return state_retry;
        }
        if fits("/retry-step") {
            return "/retry-step".to_owned();
        }
    }
    if let Some(step) = step {
        format!("{step} · {state}")
    } else {
        state.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat() -> Console {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut console = Console::default();
        console.workspace = Some(Workspace::new(
            &api,
            &Value::Null,
            String::new(),
            Default::default(),
        ));
        console
    }

    fn key(console: &mut Console, code: KeyCode) -> Input {
        console.view.layout(&console.text, console.cursor, 24, 4);
        console.handle(Event::Key(code.into())).unwrap()
    }

    #[test]
    fn recalling_a_prompt_skips_commands_and_send_follows_the_latest() {
        let mut c = chat();
        c.seed_history(&serde_json::json!({"scope":{"user_id":"M"}, "conversation":[
            {"actor":"human","kind":"communication","human_user_id":"M","content":[{"type":"text","text":"/trial"}]},
            {"actor":"human","kind":"communication","human_user_id":"Q","content":[{"type":"text","text":"other"}]},
            {"actor":"human","kind":"decision_reply","content":[{"type":"text","text":"yes"}]},
            {"actor":"Agent1","kind":"response","content":[{"type":"text","text":"answer"}]}
        ]}));
        c.history.push("/help".into());
        let log = &mut c.workspace.as_mut().unwrap().transcript;
        log.push(&"long reply\n".repeat(40));
        log.rows(40, 5);
        key(&mut c, KeyCode::PageUp);
        key(&mut c, KeyCode::Up);
        assert_eq!(c.text.iter().collect::<String>(), "//trial");
        assert!(c.workspace.as_ref().unwrap().transcript.scrolled());
        key(&mut c, KeyCode::Char('2'));
        assert!(matches!(key(&mut c, KeyCode::Enter), Input::Line(s) if s == "//trial2"));
        assert!(!c.workspace.as_ref().unwrap().transcript.scrolled());
        key(&mut c, KeyCode::Up);
        assert_eq!(c.text.iter().collect::<String>(), "//trial2");
    }

    #[test]
    fn a_rejected_edit_follows_its_draft_until_chat_can_show_it() {
        let mut first = chat();
        first.handle(Event::Paste("unsent".into())).unwrap();
        key(&mut first, KeyCode::F(1));
        first
            .send_error("Goal changed\nUnapplied edit\n甲\n乙")
            .unwrap();
        first.redraw().unwrap();
        let draft = first.session_draft(Some("Agent2".to_owned()));
        let mut restored = chat();
        let mut to = None;
        restored.restore_session(draft, &mut to);
        restored.redraw().unwrap();
        assert_eq!(to.as_deref(), Some("Agent2"));
        assert_eq!(restored.text.iter().collect::<String>(), "unsent");
        let log = &mut restored.workspace.as_mut().unwrap().transcript;
        assert_eq!(log.rows(40, 2), ["Goal changed", "Unapplied edit"]);
        log.scroll(false, 2);
        assert_eq!(log.rows(40, 2), ["甲", "乙"]);
        assert!(restored.session_draft(to).unread_errors.is_empty());
    }

    #[test]
    fn pasted_graphemes_stay_whole_when_editing_a_restored_draft() {
        let mut first = chat();
        first
            .handle(Event::Paste("稿\r\n\t👩🏽‍🔬🇨🇳e\u{301}".into()))
            .unwrap();
        key(&mut first, KeyCode::Left);
        key(&mut first, KeyCode::Left);
        let mut restored = chat();
        restored.restore_session(first.session_draft(None), &mut None);
        key(&mut restored, KeyCode::Backspace);
        assert_eq!(restored.text.iter().collect::<String>(), "稿\n\t🇨🇳e\u{301}");
        key(&mut restored, KeyCode::Delete);
        key(&mut restored, KeyCode::Right);
        key(&mut restored, KeyCode::Char('!'));
        assert!(
            matches!(key(&mut restored, KeyCode::Enter), Input::Line(s) if s == "稿\n\te\u{301}!")
        );
    }

    #[test]
    fn composer_wrap_and_caret_use_the_same_grapheme_widths() {
        let col = 2 + grapheme_width("👩‍🔬");
        let text: Vec<_> = format!("甲👩‍🔬x\n{}", "1".repeat(col)).chars().collect();
        let mut view = View::default();
        view.layout(&text, text.len(), col + 1, 3);
        assert_eq!(view.rows, [0..5, 6..6 + col]);
        assert_eq!(view.vertical(&text, text.len(), true), Some(4));
        assert_eq!(view.at_column(&text, 0, 3), Some(1));
        assert_eq!(width_of(&text[..4]), col);
        assert_eq!(width_of(&['标', '\t', '数']), 5);
    }

    #[test]
    fn composer_clips_emoji_presentation_at_the_right_margin() {
        let row = crate::research::terminal::composer("› ", "❤️", 3, false);
        assert!(row.contains(if grapheme_width("❤️") == 1 {
            "❤️"
        } else {
            "…"
        }));
    }

    #[test]
    fn recall_and_multiline_caret_survive_switching_sessions() {
        let mut first = chat();
        first.history.push("之前".into());
        first.handle(Event::Paste("稿件\n图表".into())).unwrap();
        key(&mut first, KeyCode::Up);
        assert_eq!(first.cursor, 2);
        key(&mut first, KeyCode::Up);
        assert_eq!(first.text.iter().collect::<String>(), "之前");
        let draft = first.session_draft(None);
        let mut second = chat();
        key(&mut second, KeyCode::Up);
        assert!(second.text.is_empty());
        first.restore_session(draft, &mut None);
        key(&mut first, KeyCode::Down);
        assert_eq!(first.text.iter().collect::<String>(), "稿件\n图表");
        assert_eq!(first.cursor, 2);
    }

    #[test]
    fn editing_an_earlier_prompt_keeps_the_edit_and_the_unsent_draft() {
        let mut c = chat();
        c.history.push("原问题".into());
        c.handle(Event::Paste("草稿".into())).unwrap();
        key(&mut c, KeyCode::Up);
        c.handle(Event::Paste("\n补充".into())).unwrap();
        key(&mut c, KeyCode::Left);
        key(&mut c, KeyCode::Down);
        assert_eq!(c.text.iter().collect::<String>(), "草稿");
        key(&mut c, KeyCode::Up);
        assert_eq!(c.text.iter().collect::<String>(), "原问题\n补充");
        assert_eq!(c.cursor, 5);
        assert_eq!(c.history[0], "原问题");
    }

    #[test]
    fn sending_one_edit_preserves_the_other_history_edit_and_its_caret() {
        let mut c = chat();
        c.history = vec!["第一组".into(), "第二组".into()];
        c.handle(Event::Paste("中文\n草稿".into())).unwrap();
        c.history(true);
        c.handle(Event::Paste("温度".into())).unwrap();
        key(&mut c, KeyCode::Left);
        c.history(true);
        c.handle(Event::Paste("湿度".into())).unwrap();
        assert_eq!(c.take_line().unwrap(), "第一组湿度");
        assert_eq!(c.text.iter().collect::<String>(), "中文\n草稿");
        c.history(true);
        c.history(true);
        assert_eq!(c.text.iter().collect::<String>(), "第二组温度");
        assert_eq!(c.cursor, 4);
        assert_eq!(c.history, ["第一组", "第二组", "第一组湿度"]);
        assert_eq!(c.take_line().unwrap(), "第二组温度");
        assert!(c.recall.is_none());
        assert_eq!(c.text.iter().collect::<String>(), "中文\n草稿");
    }

    #[test]
    fn submitting_recalled_input_keeps_the_unsent_edit() {
        let mut c = chat();
        c.history.push("/activity".into());
        c.handle(Event::Paste("测量\n草稿".into())).unwrap();
        key(&mut c, KeyCode::Left);
        for clear in [false, true] {
            c.history(true);
            assert_eq!(c.text.iter().collect::<String>(), "/activity");
            if clear {
                c.handle(Event::Key(KeyEvent::new(
                    KeyCode::Char('u'),
                    KeyModifiers::CONTROL,
                )))
                .unwrap();
            }
            let Input::Line(line) = key(&mut c, KeyCode::Enter) else {
                panic!("expected input");
            };
            assert_eq!(line, if clear { "" } else { "/activity" });
            assert_eq!(c.text.iter().collect::<String>(), "测量\n草稿");
            assert_eq!(c.cursor, 4);
        }
        c.history.push("//literal".into());
        c.history(true);
        assert!(matches!(key(&mut c, KeyCode::Enter), Input::Line(s) if s == "//literal"));
        assert_eq!(c.cursor, 4);
        assert!(matches!(key(&mut c, KeyCode::Enter), Input::Line(s) if s == "测量\n草稿"));
        assert!(c.text.is_empty());
    }

    #[test]
    fn sending_text_from_the_command_picker_restores_the_underlying_draft() {
        let mut c = chat();
        c.handle(Event::Paste("草稿".into())).unwrap();
        c.open_commands();
        key(&mut c, KeyCode::Backspace);
        c.handle(Event::Paste("请发送\n代入明确条件".into()))
            .unwrap();
        assert!(
            matches!(key(&mut c, KeyCode::Enter), Input::Line(s) if s == "请发送\n代入明确条件")
        );
        assert_eq!(c.text.iter().collect::<String>(), "草稿");
        assert_eq!(c.cursor, 2);
        key(&mut c, KeyCode::Up);
        assert_eq!(c.text.iter().collect::<String>(), "请发送\n代入明确条件");
    }

    #[test]
    fn objective_edits_preserve_a_draft_and_never_become_chat_or_resume() {
        let mut console = Console::default();
        console.text = "补充材料".chars().collect();
        console.cursor = 2;
        console.edit_goal(4, "原目标");
        console.history(true);
        assert_eq!(console.take_line().unwrap(), "原目标");
        assert!(console.finish_goal("s", "原目标").is_none());
        console.edit_goal(4, "原目标");
        console.restore_draft();
        assert!(!console.editing_goal());
        console.edit_goal(4, "原目标");
        let mut command = console
            .finish_goal("s", "/data/新样品\n保留对照组")
            .unwrap();
        command.bind_continuation(Some(5), Some(7));
        assert_eq!(command.path, ["sessions", "s", "goals"]);
        assert_eq!(command.body["goal"], "/data/新样品\n保留对照组");
        assert_eq!(command.body["expected_revision"], 4);
        assert!(command.resume_revision.is_none());
        assert_eq!(console.text.iter().collect::<String>(), "补充材料");
        assert_eq!(console.cursor, 2);
        assert!(console.history.is_empty());
    }

    #[test]
    fn command_recall_does_not_replace_the_draft_or_its_history_position() {
        let mut console = Console::default();
        console.history.push("/status".into());
        console.text = "原稿 draft".chars().collect();
        console.cursor = 2;
        for in_history in [false, true] {
            if in_history {
                console.history(true);
            }
            console.open_commands();
            console.history(true);
            assert_eq!(console.text.iter().collect::<String>(), "/status");
            console.restore_draft();
            assert_eq!(console.recall.is_some(), in_history);
            console.history(false);
            assert_eq!(console.text.iter().collect::<String>(), "原稿 draft");
            assert_eq!(console.cursor, 2);
        }
    }

    #[test]
    fn a_replaced_question_does_not_consume_the_message_draft_or_enter_history() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut console = Console::default();
        console.workspace = Some(Workspace::new(
            &api,
            &Value::Null,
            String::new(),
            Default::default(),
        ));
        console.text = "研究 draft".chars().collect();
        console.cursor = 2;
        console.open_commands();
        console.text.extend("choose 3".chars());
        assert_eq!(console.take_line().as_deref(), Some("/choose 3"));
        let mut decisions = serde_json::json!([{
            "id":"original", "status":"pending", "active_number":3,
            "questions":[{"id":"title", "question":"Title?"}]
        }]);
        console
            .open_form(super::super::form::Form::open(&decisions, "3").unwrap())
            .unwrap();
        console.history(true);
        assert!(console.text.is_empty());
        console.text.extend("My answer".chars());
        let answer = console.take_line().unwrap();
        assert!(console.form_input(&decisions, &answer).unwrap().is_none());
        decisions[0]["id"] = "replacement".into();
        assert!(console.form_input(&decisions, "/send").unwrap().is_none());
        assert!(console.form.is_none());
        assert_eq!(console.text.iter().collect::<String>(), "研究 draft");
        assert_eq!(console.cursor, 2);
        assert_eq!(console.history.len(), 1);
    }

    #[test]
    fn panel_focus_suspends_the_menu_without_resetting_its_selection() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut console = Console::default();
        console.workspace = Some(Workspace::new(
            &api,
            &Value::Null,
            String::new(),
            Default::default(),
        ));
        console.open_commands();
        console.menu.index = 2;
        let choice = console.menu_options()[console.menu.index];
        assert!(console.panel("/study"));
        assert!(console.menu_options().is_empty());
        let escape = event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(console.workspace.as_mut().unwrap().key(escape, false));
        assert_eq!(console.menu_options()[console.menu.index], choice);
    }

    #[test]
    fn a_newline_after_a_full_row_renders_the_same_across_chunks() {
        for tail in ["\n下一行", "\n\nnext"] {
            let mut whole = Vec::new();
            let end = write_chunk(&mut whole, "Spirit", &format!("回答ab{tail}"), None, 6).unwrap();
            let mut split = Vec::new();
            let col = write_chunk(&mut split, "Spirit", "回答ab", None, 6).unwrap();
            assert_eq!(
                write_chunk(&mut split, "Spirit", tail, Some(col), 6).unwrap(),
                end
            );
            assert_eq!(split, whole);
        }
    }

    #[test]
    fn shrinking_counts_only_reflow_above_the_caret() {
        let text: Vec<_> = "abc中文\n甲乙丙 more text\nlast".chars().collect();
        let cursor = text.iter().position(|&ch| ch == '丙').unwrap();
        let mut view = View::default();
        view.layout(&text, cursor, 30, 8);
        view.drawn = Some(Frame {
            indent: 2,
            above: 1,
        });
        view.resize(&text, cursor, 6);
        assert_eq!(view.drawn.as_ref().unwrap().above, 3);
        view.resize(&text, cursor, 40);
        assert_eq!(view.drawn.as_ref().unwrap().above, 1);
    }

    #[test]
    fn narrow_inline_progress_and_footer_keep_retry_step_command_whole() {
        let status = "Research needs attention · /retry-step";
        // 40-column inline terminal: width = cols - 1 = 39, footer max_width = 37.
        let block = progress_block(false, 39, status, "Tracer overview · rev 2");
        assert_eq!(
            block,
            "Tracer overview · rev 2\nSession · Research needs attention\nRetry · /retry-step"
        );
        for line in block.lines() {
            assert!(
                unicode_width::UnicodeWidthStr::width(line) <= 39,
                "line exceeded 39 cols: {line:?}"
            );
        }
        assert_eq!(
            progress_block(false, 79, status, "Tracer overview · rev 2"),
            "Tracer overview · rev 2\nSession · Research needs attention · /retry-step"
        );
        assert_eq!(
            progress_block(true, 39, status, "Tracer overview · rev 2"),
            "Session · Research needs attention · /retry-step\nTracer overview · rev 2"
        );

        let footer = compact_inline_status(status, 37);
        assert_eq!(footer, "needs attention · /retry-step");
        assert!(unicode_width::UnicodeWidthStr::width(footer.as_str()) <= 37);
        let step_footer =
            compact_inline_status("Research needs attention · Step 2 · /retry-step", 37);
        assert_eq!(step_footer, "Step 2 · /retry-step");
        assert!(unicode_width::UnicodeWidthStr::width(step_footer.as_str()) <= 37);
    }
}
