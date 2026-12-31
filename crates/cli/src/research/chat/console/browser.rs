use super::super::views::{FileRoot, SessionFiles};
use super::super::{display, ResearchApi, Result, Value};
use super::{clip, paint, plot::Plot, Tone, View};
use aros_protocol::{DirectoryEntry, DirectoryListing, EntryKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{sync::mpsc, thread};
use unicode_width::UnicodeWidthStr;

pub(super) struct Browser {
    files: Option<SessionFiles>,
    parents: Vec<Page>,
    page: Page,
    pending: Option<(Read, mpsc::Receiver<Content>)>,
    height: usize,
}

#[derive(Clone, Copy)]
enum Read {
    Refresh,
    Restart,
    Next(u64),
    Previous(u64),
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Folder,
    File,
    Input,
}

struct Page {
    path: String,
    source: Source,
    position: usize,
    visible_entries: Option<(std::ops::Range<usize>, usize)>,
    raw: bool,
    plotting: bool,
    content: Content,
    // Only byte offsets survive a page turn. Reopen previous pages on demand.
    offsets: Vec<u64>,
    read_error: Option<String>,
}

enum Content {
    Folder(DirectoryListing),
    Text {
        chars: Vec<char>,
        view: View,
        width: usize,
        next: Option<u64>,
        plot: Option<Plot>,
    },
    Notice(String),
    ReadError(String),
}

fn name(entry: &DirectoryEntry) -> &str {
    entry.path.rsplit('/').next().unwrap_or_default()
}

// Compare numeric suffixes without renaming anything on disk. Group old and
// new trace names together, including when a session spans an upgrade.
fn folder_order(entry: &DirectoryEntry) -> (bool, bool, &str, u64, &str) {
    let filename = name(entry);
    let stem = filename.split_once('.').map_or(filename, |(s, _)| s);
    let numbered = stem
        .rsplit_once(['_', '-'])
        .and_then(|(label, n)| n.parse::<u64>().ok().map(|n| (label, n)));
    let (label, index) = numbered.unwrap_or((filename, 0));
    let label = match label {
        "SessionSpirit" => "Spirit",
        "Memory-Progress" => "Progress",
        _ => label,
    };
    (
        entry.kind != EntryKind::Directory,
        !(numbered.is_some() && label == "Step"),
        label,
        index,
        filename,
    )
}

fn order_entries(entries: &mut [DirectoryEntry]) {
    entries.sort_by(|a, b| folder_order(a).cmp(&folder_order(b)));
}

fn size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

fn load(files: &SessionFiles, path: &str, source: Source, offset: u64) -> Result<Content> {
    if source == Source::Input {
        let (text, next) = files.input_at(path, offset)?;
        return Ok(Content::Text {
            chars: display::plain(&text).chars().collect(),
            view: View::default(),
            width: 0,
            next,
            plot: None,
        });
    }
    if source == Source::Folder {
        let mut listing = files.list(path, 10_000)?;
        order_entries(&mut listing.entries);
        return Ok(Content::Folder(listing));
    }
    let chunk = files.read_at(path, offset)?;
    if chunk.offset != offset {
        return Err("File service did not return the requested page".into());
    }
    text_page(path, &chunk)
}

fn text_page(path: &str, chunk: &aros_protocol::FileChunk) -> Result<Content> {
    if chunk.data.is_empty() {
        let notice = if chunk.total_bytes == 0 {
            "Empty file"
        } else {
            "File changed · r reload"
        };
        return Ok(Content::Notice(notice.into()));
    }
    let Some(text) = super::super::views::chunk_text(chunk) else {
        return Ok(Content::Notice(format!(
            "Binary file · {}",
            size(chunk.total_bytes)
        )));
    };
    // Keep the final line together when possible. A UTF-8 sequence at the
    // byte limit belongs entirely to the next request, even on a long line.
    let text = if chunk.truncated {
        if text.is_empty() {
            return Err("No complete character in file page".into());
        }
        match text.rfind('\n') {
            Some(at) if at >= text.len() * 3 / 4 => &text[..=at],
            _ => text,
        }
    } else {
        text
    };
    Ok(Content::Text {
        chars: display::plain(text).replace('\t', "    ").chars().collect(),
        view: View::default(),
        width: 0,
        next: chunk
            .truncated
            .then(|| chunk.offset.saturating_add(text.len() as u64)),
        plot: if chunk.truncated || chunk.offset != 0 {
            None
        } else {
            Plot::parse(path, text)
        },
    })
}

impl Page {
    fn new(path: String, source: Source) -> Self {
        Self {
            path,
            source,
            position: 0,
            visible_entries: None,
            raw: false,
            plotting: false,
            content: Content::Notice(String::new()),
            offsets: vec![0],
            read_error: None,
        }
    }

    fn entry(&self) -> Option<&DirectoryEntry> {
        match &self.content {
            Content::Folder(listing) => listing.entries.get(self.position),
            _ => None,
        }
    }

    fn limit(&self, height: usize) -> usize {
        match &self.content {
            Content::Folder(listing) => listing.entries.len().saturating_sub(1),
            Content::Text { view, .. } => view.rows.len().saturating_sub(height),
            Content::Notice(_) | Content::ReadError(_) => 0,
        }
    }
}

impl Browser {
    pub(super) fn new(
        api: ResearchApi,
        session: &Value,
        root: FileRoot,
        initial: Option<&str>,
    ) -> Self {
        let mut page = Page::new(String::new(), Source::Folder);
        let files = match SessionFiles::new(api, session, root) {
            Ok(files) => Some(files),
            Err(error) => {
                page.content = Content::Notice(error.to_string());
                None
            }
        };
        let mut browser = Self {
            files,
            parents: Vec::new(),
            page,
            pending: None,
            height: 1,
        };
        if let Some(path) = initial.filter(|_| browser.files.is_some()) {
            browser.parents.push(browser.page);
            for (i, _) in path.match_indices('/') {
                browser
                    .parents
                    .push(Page::new(path[..i].into(), Source::Folder));
            }
            browser.page = Page::new(path.into(), Source::File);
        }
        browser.refresh();
        browser
    }

    pub(super) fn refresh(&mut self) {
        self.request(Read::Refresh);
    }

    fn trace_file(&self) -> Option<(&str, &str)> {
        let path = &self.page.path;
        if self.page.source != Source::File
            || !path.starts_with("trace/")
            || path.chars().any(char::is_control)
        {
            return None;
        }
        // Session tool history only resolves Runs registered to this study.
        // Inherited Steps and observer conversations have distinct owners.
        let (folder, file) = path.rsplit_once('/')?;
        if folder.starts_with("trace/Inherited/")
            || folder.split('/').any(|part| {
                let actor = part
                    .rsplit_once(['_', '-'])
                    .filter(|(_, number)| number.parse::<u64>().is_ok())
                    .map_or(part, |(label, _)| label);
                matches!(actor, "Copilot" | "Progress" | "Memory-Progress")
            })
        {
            return None;
        }
        Some((folder, file))
    }

    pub(super) fn input_path(&self) -> Option<&str> {
        let (folder, file) = self.trace_file()?;
        let first = matches!(file, "Turn_1.md" | "Turn-000001.md");
        let input = folder.ends_with("/Inputs")
            || file.starts_with("Input-")
            || file.starts_with("Context-");
        (first || input && file.ends_with(".md")).then_some(self.page.path.as_str())
    }

    pub(super) fn reading_input(&self) -> bool {
        self.page.source == Source::Input
    }

    pub(super) fn open_input(&mut self) {
        let Some(path) = self.input_path() else {
            return;
        };
        let child = Page::new(path.into(), Source::Input);
        self.pending = None;
        self.parents.push(std::mem::replace(&mut self.page, child));
        self.refresh();
    }

    pub(super) fn turn_path(&self) -> Option<&str> {
        let (_, file) = self.trace_file()?;
        let ordinal = file
            .strip_prefix("Turn_")
            .or_else(|| file.strip_prefix("Turn-"))?
            .strip_suffix(".md")?;
        ordinal.parse::<u64>().ok().map(|_| self.page.path.as_str())
    }

    fn request(&mut self, read: Read) {
        if self.pending.is_some() {
            return;
        }
        let Some(files) = self.files.clone() else {
            return;
        };
        let (send, receive) = mpsc::channel();
        let path = self.page.path.clone();
        let source = self.page.source;
        let offset = match read {
            Read::Refresh => self.page.offsets.last().copied().unwrap_or(0),
            Read::Restart => 0,
            Read::Next(offset) | Read::Previous(offset) => offset,
        };
        self.page.read_error = None;
        self.pending = Some((read, receive));
        thread::spawn(move || {
            let content = load(&files, &path, source, offset)
                .unwrap_or_else(|e| Content::ReadError(e.to_string()));
            let _ = send.send(content);
        });
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some((read, receiver)) = &self.pending else {
            return false;
        };
        let read = *read;
        let content = match receiver.try_recv() {
            Ok(content) => content,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Content::ReadError("Read interrupted".into()),
        };
        self.pending = None;
        self.page.visible_entries = None;
        if let Content::ReadError(error) = &content {
            if matches!(self.page.content, Content::Text { .. }) {
                self.page.read_error = Some(error.clone());
                return true;
            }
        }
        if matches!(content, Content::Notice(_)) {
            self.page.offsets.truncate(1);
            self.page.position = 0;
            self.page.content = content;
            return true;
        }
        match read {
            Read::Next(offset) => {
                self.page.offsets.push(offset);
                self.page.position = 0;
            }
            Read::Previous(_) => {
                self.page.offsets.pop();
                self.page.position = usize::MAX; // Clamp after laying out the previous page.
            }
            Read::Restart => {
                self.page.offsets.truncate(1);
                self.page.position = 0;
            }
            Read::Refresh => {}
        }
        if let (Some(selected), Content::Folder(listing)) = (self.page.entry(), &content) {
            if let Some(index) = listing.entries.iter().position(|e| e.path == selected.path) {
                self.page.position = index;
            }
        }
        self.page.content = content;
        true
    }

    fn openable(&self) -> Option<&DirectoryEntry> {
        if self.pending.is_some() {
            return None;
        }
        self.page
            .entry()
            .filter(|entry| matches!(entry.kind, EntryKind::Directory | EntryKind::File))
    }

    pub(super) fn up(&mut self) -> bool {
        let Some(parent) = self.parents.pop() else {
            return false;
        };
        self.pending = None;
        self.page = parent;
        self.refresh();
        true
    }

    pub(super) fn click(&mut self, row: usize) {
        let Some((rows, first)) = &self.page.visible_entries else {
            return;
        };
        if self.pending.is_some() || !rows.contains(&row) {
            return;
        }
        self.page.position = first + (row - rows.start);
        self.key(KeyCode::Enter.into());
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        if let Content::Text {
            plot: Some(plot), ..
        } = &mut self.page.content
        {
            if key.code == KeyCode::Char('p') {
                if self.page.plotting || self.page.raw {
                    self.page.raw = !self.page.raw;
                }
                return true;
            }
            if self.page.plotting && plot.navigate(key.code) {
                return true;
            }
        }
        let limit = self.page.limit(self.height);
        let at = self.page.position;
        if let Content::Text { next, .. } = &self.page.content {
            match (key.code, next) {
                (KeyCode::PageDown | KeyCode::Down, Some(offset)) if at == limit => {
                    self.request(Read::Next(*offset));
                    return true;
                }
                (KeyCode::PageUp | KeyCode::Up, _) if at == 0 && self.page.offsets.len() > 1 => {
                    self.request(Read::Previous(
                        self.page.offsets[self.page.offsets.len() - 2],
                    ));
                    return true;
                }
                _ => {}
            }
        }
        self.page.position = match key.code {
            KeyCode::Home => 0,
            KeyCode::End => limit,
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => at.saturating_add(1).min(limit),
            KeyCode::PageUp => at.saturating_sub(self.height),
            KeyCode::PageDown => at.saturating_add(self.height).min(limit),
            KeyCode::Backspace => {
                self.up();
                return true;
            }
            KeyCode::Enter => {
                if let Some(entry) = self.openable() {
                    let path = if self.page.path.is_empty() {
                        name(entry).to_owned()
                    } else {
                        format!("{}/{}", self.page.path, name(entry))
                    };
                    let source = match entry.kind {
                        EntryKind::File => Source::File,
                        _ => Source::Folder,
                    };
                    let child = Page::new(path, source);
                    self.parents.push(std::mem::replace(&mut self.page, child));
                    self.refresh();
                }
                return true;
            }
            KeyCode::Char('r') => {
                if self.page.offsets.len() > 1 {
                    self.request(Read::Restart);
                } else {
                    self.refresh();
                }
                return true;
            }
            _ => return false,
        };
        true
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        self.page.visible_entries = None;
        let mut rows = Vec::new();
        if width == 0 || height == 0 {
            return rows;
        }
        let was_plotting = self.page.plotting;
        self.page.plotting = false;
        let path = self.files.as_ref().map_or_else(
            || self.page.path.clone(),
            |files| files.path(&self.page.path),
        );
        if height >= 3 && !path.is_empty() {
            let label = if path == "." { "Workspace" } else { &path };
            rows.push(paint(Tone::Title, breadcrumb(label, width)));
        }
        self.height = (height - rows.len()).saturating_sub(1).max(1);
        let mut toggle = "";
        if let Content::Text {
            plot: Some(plot), ..
        } = &self.page.content
        {
            if plot.fits(width, self.height) {
                self.page.plotting = !self.page.raw;
                if self.page.plotting {
                    rows.extend(plot.rows(width, self.height));
                    toggle = if plot.multiple() && width >= 44 {
                        "↑↓ point  [] column  b font  p data  "
                    } else {
                        "↑↓ point  b font  p data  "
                    };
                } else {
                    toggle = "p plot  ";
                }
            }
        }
        if let Content::Text {
            chars,
            view,
            width: old,
            plot,
            next,
        } = &mut self.page.content
        {
            if !self.page.plotting && *old != width {
                let anchor = view.rows.get(self.page.position).map_or(0, |r| r.start);
                view.layout(chars, anchor.min(chars.len()), width, self.height);
                if next.is_some() && chars.last() == Some(&'\n') {
                    // The next row belongs to the following byte page.
                    view.rows.pop();
                }
                if *old != 0 {
                    self.page.position = view.row;
                }
                *old = width;
            }
            if was_plotting && !self.page.plotting {
                // Show the row under the plot cursor even if earlier lines wrapped.
                if let Some(plot) = plot {
                    let start = (0..chars.len())
                        .filter(|&i| i == 0 || chars[i - 1] == '\n')
                        .nth(plot.source_line())
                        .unwrap_or(0);
                    self.page.position = view.rows.partition_point(|r| r.start < start);
                }
            }
        }
        if !self.page.plotting {
            self.page.position = self.page.position.min(self.page.limit(self.height));
        }
        let at = self.page.position;
        let paged = self.page.offsets.len() > 1
            || matches!(self.page.content, Content::Text { next: Some(_), .. });
        let counter = match &self.page.content {
            Content::Text { .. } if self.page.plotting => String::new(),
            Content::Notice(text) | Content::ReadError(text) => {
                rows.push(paint(Tone::Muted, clip(text, width)));
                String::new()
            }
            Content::Folder(listing) => {
                let count = listing.entries.len();
                let first = at
                    .saturating_sub(self.height / 2)
                    .min(count.saturating_sub(self.height));
                let start = rows.len();
                for (i, entry) in listing
                    .entries
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(self.height)
                {
                    rows.push(entry_row(entry, width, i == at));
                }
                self.page.visible_entries = Some((start..rows.len(), first));
                if count == 0 {
                    if let Some(files) = &self.files {
                        for line in files
                            .empty_folder(&self.page.path)
                            .lines()
                            .take(self.height)
                        {
                            rows.push(paint(Tone::Muted, clip(line, width)));
                        }
                    }
                    String::new()
                } else {
                    let more = if listing.truncated { "+" } else { "" };
                    format!("{}/{count}{more}", at + 1)
                }
            }
            Content::Text {
                chars, view, next, ..
            } => {
                for range in view.rows.iter().skip(at).take(self.height) {
                    let line: String = chars[range.clone()].iter().collect();
                    rows.push(clip(&line, width));
                }
                if paged {
                    let back = if self.page.offsets.len() > 1 {
                        "PgUp "
                    } else {
                        ""
                    };
                    let more = if next.is_some() { " PgDn" } else { "" };
                    format!("{back}Page {}{more}", self.page.offsets.len())
                } else {
                    format!(
                        "{}/{}",
                        (at + self.height).min(view.rows.len()),
                        view.rows.len()
                    )
                }
            }
        };
        if height > 1 {
            let action = if let Some(error) = &self.page.read_error {
                error.as_str()
            } else if self.pending.is_some() {
                "Loading…"
            } else if self.page.offsets.len() > 1 {
                "r from start"
            } else {
                "r refresh"
            };
            let back = if self.parents.is_empty() {
                ""
            } else {
                "⌫ back  "
            };
            let open = if self.openable().is_some() {
                if width >= 46 {
                    "Click or Enter  "
                } else {
                    "Enter open  "
                }
            } else {
                ""
            };
            let keys = if self.page.plotting && width < 36 {
                format!("p data  b font  {back}{action}")
            } else {
                format!("{toggle}{open}{back}{action}")
            };
            let cramped = counter.width() + keys.width() + 2 > width;
            let footer =
                if cramped && paged && self.page.read_error.is_none() && self.pending.is_none() {
                    counter
                } else if counter.is_empty() || cramped {
                    keys
                } else {
                    format!("{counter}  {keys}")
                };
            rows.resize(height - 1, String::new());
            rows.push(paint(Tone::Muted, clip(&footer, width)));
        }
        rows
    }
}

fn breadcrumb(path: &str, width: usize) -> String {
    if path.width() <= width {
        return clip(path, width);
    }
    let mut tail = path;
    while let Some((_, child)) = tail.split_once('/') {
        tail = child;
        if tail.width() + 2 <= width {
            break;
        }
    }
    clip(&format!("…/{tail}"), width)
}

fn entry_row(entry: &DirectoryEntry, width: usize, selected: bool) -> String {
    // Keep file names and sizes together even on a wide monitor.
    let width = width.min(86);
    let marker = if selected { "›" } else { " " };
    let mut label = format!("{marker} {}", name(entry));
    let detail = match entry.kind {
        EntryKind::Directory => {
            label.push('/');
            String::new()
        }
        EntryKind::File if width >= 24 => size(entry.size_bytes),
        EntryKind::File => String::new(),
        _ => entry.kind.as_str().to_owned(),
    };
    let room = width.saturating_sub(detail.len());
    let label = clip(&label, room.saturating_sub(usize::from(!detail.is_empty())));
    let gap = " ".repeat(room.saturating_sub(label.width()));
    if selected {
        paint(
            Tone::Selected,
            clip(&format!("{label}{gap}{detail}"), width),
        )
    } else if entry.kind == EntryKind::Directory {
        paint(Tone::Accent, label)
    } else {
        format!("{label}{gap}{}", paint(Tone::Muted, clip(&detail, width)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_shortcut_only_uses_numbered_turn_files_in_the_session_trace() {
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            pending: None,
            height: 1,
            page: Page::new("trace/Step_2/Knowledge_1/Turn_10.md".into(), Source::File),
        };
        assert_eq!(
            browser.turn_path(),
            Some("trace/Step_2/Knowledge_1/Turn_10.md")
        );
        assert_eq!(browser.input_path(), None);
        for path in [
            "trace/Step_2/Knowledge_1/Turn_1.md",
            "trace/Step_2/Knowledge_1/Inputs/00000043-user.md",
            "trace/Step-000002/SessionSpirit-01/Context-000000.md",
        ] {
            browser.page = Page::new(path.into(), Source::File);
            assert_eq!(browser.input_path(), Some(path));
        }
        browser.page.source = Source::Folder;
        assert_eq!(browser.input_path(), None);
        assert_eq!(browser.turn_path(), None);
        let legacy = "trace/Step-000002/SessionSpirit-01/Turn-000010.md";
        browser.page = Page::new(legacy.into(), Source::File);
        assert_eq!(browser.turn_path(), Some(legacy));
        browser.page.source = Source::Folder;
        assert_eq!(browser.turn_path(), None);
        for path in [
            "workspace/Turn_1.md",
            "trace/Inherited/S1/Step_1/Agent1_1/Turn_1.md",
            "trace/Activity/Copilot_3/Turn_1.md",
            "trace/Activity/Progress_2/Turn_1.md",
            "trace/Session/Memory-Progress-02/Turn-000001.md",
            "trace/Session/Copilot-03/Turn-000001.md",
            "trace/Session/Copilot/Run-000003/Turn-000001.md",
            "trace/Inherited/S1/Step-000001/Agent1-01/Turn-000001.md",
            "trace/Step_2/Summary.md",
            "trace/Turn_notes.md",
        ] {
            browser.page = Page::new(path.into(), Source::File);
            assert_eq!(browser.turn_path(), None);
            assert_eq!(browser.input_path(), None);
        }
    }

    fn folder(names: &[&str]) -> Content {
        Content::Folder(DirectoryListing {
            entries: names
                .iter()
                .map(|path| DirectoryEntry {
                    path: path.to_string(),
                    kind: EntryKind::File,
                    size_bytes: 1,
                })
                .collect(),
            ..Default::default()
        })
    }

    fn page_of(bytes: &[u8], start: usize, limit: usize) -> Content {
        let end = bytes.len().min(start + limit);
        text_page(
            "data.csv",
            &aros_protocol::FileChunk {
                data: bytes[start..end].to_vec(),
                offset: start as u64,
                next_offset: end as u64,
                total_bytes: bytes.len() as u64,
                truncated: end < bytes.len(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn paging_uses_source_bytes_before_expanding_tabs_or_dropping_a_partial_character() {
        let source = "测量\t🪐,17\r\n下一行a,123\n".repeat(11);
        for limit in 4..35 {
            let mut all = String::new();
            let mut start = 0;
            loop {
                let Content::Text {
                    chars, next, plot, ..
                } = page_of(source.as_bytes(), start, limit)
                else {
                    panic!("UTF-8 page misread as binary");
                };
                assert!(plot.is_none());
                all.extend(chars);
                let Some(next) = next else { break };
                assert!(next as usize > start);
                start = next as usize;
            }
            assert_eq!(all, display::plain(&source).replace('\t', "    "));
        }
    }

    #[test]
    fn closing_the_original_input_restores_the_turn_even_with_a_read_in_flight() {
        let path = "trace/Step_1/Agent1_1/Turn_1.md";
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            pending: None,
            height: 3,
            page: Page {
                position: 17,
                offsets: vec![0, 300],
                ..Page::new(path.into(), Source::File)
            },
        };
        browser.open_input();
        assert!(browser.reading_input());
        assert!(browser.input_path().is_none() && browser.turn_path().is_none());
        assert_eq!(browser.page.offsets, [0]);
        browser.open_input();
        assert_eq!(browser.parents.len(), 1);
        let (send, receive) = mpsc::channel();
        browser.pending = Some((Read::Next(8192), receive));
        assert!(browser.up());
        assert!(send.send(Content::Notice("late".into())).is_err());
        assert_eq!(browser.turn_path(), Some(path));
        assert_eq!(browser.page.position, 17);
        assert_eq!(browser.page.offsets, [0, 300]);
    }

    #[test]
    fn earlier_rows_stay_readable_after_a_failed_page_turn() {
        let content = b"one\ntwo\nthree\nfour\nfive\nsix";
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            pending: None,
            height: 1,
            page: Page {
                content: page_of(content, 0, 14),
                ..Page::new("data.csv".into(), Source::File)
            },
        };
        let receive = |read, content| {
            let (tx, rx) = mpsc::channel();
            tx.send(content).unwrap();
            Some((read, rx))
        };
        browser.rows(40, 5);
        browser.pending = receive(Read::Next(14), Content::ReadError("offline".into()));
        assert!(browser.poll());
        assert_eq!(browser.page.offsets, [0]);
        assert!(browser.rows(40, 5).join("").contains("one"));
        browser.pending = receive(Read::Next(14), page_of(content, 14, 14));
        assert!(browser.poll());
        assert_eq!(browser.rows(40, 5)[1], "four");
        browser.pending = receive(Read::Refresh, page_of(content, 14, 14));
        assert!(browser.poll());
        assert_eq!(browser.page.offsets, [0, 14]);
        browser.pending = receive(Read::Restart, Content::ReadError("offline".into()));
        assert!(browser.poll());
        assert_eq!(browser.page.offsets, [0, 14]);
        assert_eq!(browser.rows(40, 5)[1], "four");
        browser.pending = receive(Read::Previous(0), page_of(content, 0, 14));
        assert!(browser.poll());
        assert_eq!(browser.rows(40, 3)[1], "three");
        assert_eq!(browser.page.offsets, [0]);
        browser.pending = receive(Read::Refresh, page_of(b"", 0, 14));
        assert!(browser.poll());
        assert!(browser.rows(40, 5).join("").contains("Empty file"));
        assert!(!browser.rows(40, 5).join("").contains("three"));
    }

    #[test]
    fn pressing_p_shows_the_selected_sample_even_after_a_wrapped_header() {
        let text = format!(
            "{},power\n{}",
            "wavelength".repeat(8),
            (0..32)
                .map(|n| format!("{n},{}", 32 - n))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let mut page = Page::new("scan.csv".into(), Source::File);
        page.content = Content::Text {
            chars: text.chars().collect(),
            view: View::default(),
            width: 0,
            next: None,
            plot: Plot::parse(&page.path, &text),
        };
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page,
            pending: None,
            height: 1,
        };
        assert!(browser.rows(38, 16).last().unwrap().contains("p data"));
        assert!(browser.key(KeyCode::Down.into()));
        assert!(browser.key(KeyCode::Char('p').into()));
        assert_eq!(browser.rows(38, 16)[1], "1,31");
        assert!(browser.key(KeyCode::Char('p').into()));
        assert!(browser.rows(38, 16).join("").contains("2/32"));
        assert_eq!(browser.rows(24, 8)[1], "1,31");
        assert!(browser.rows(38, 16).join("").contains("2/32"));
    }

    #[test]
    fn empty_results_point_to_history_even_without_the_transcript() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let roots = serde_json::json!({
            "id": "S1", "session_directory": "Sessions/S1",
            "working_directory": "Sessions/S1/workspace"
        });
        let mut browser = Browser {
            files: Some(SessionFiles::new(api, &roots, FileRoot::Results).unwrap()),
            parents: vec![],
            page: Page {
                content: folder(&[]),
                ..Page::new(String::new(), Source::Folder)
            },
            pending: None,
            height: 1,
        };
        let rows = browser.rows(28, 6).join("\n");
        assert!(rows.contains("Empty folder") && rows.contains("/history for attachments"));
        assert!(browser.openable().is_none());
        browser.page.content = folder(&["notes.txt"]);
        assert!(!browser.rows(28, 6).join("").contains("/history"));
    }

    #[test]
    fn clicks_use_rendered_entries_after_scrolling_and_ignore_the_title_and_footer() {
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            page: Page {
                content: folder(&["a", "b", "c", "d", "测量结果.csv", "f"]),
                position: 3,
                ..Page::new("deliverables".into(), Source::Folder)
            },
            pending: None,
            height: 1,
        };
        let rows = browser.rows(52, 5);
        assert!(rows[3].contains("测量结果.csv"));
        browser.click(0);
        browser.click(4);
        assert!(browser.parents.is_empty());
        browser.click(3);
        assert_eq!(browser.page.path, "deliverables/测量结果.csv");
        assert!(browser.up());
        assert_eq!(browser.page.position, 4);
    }

    #[test]
    fn refreshing_a_directory_keeps_the_selection_but_cannot_open_a_stale_row() {
        let (send, receive) = mpsc::channel();
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            page: Page {
                content: folder(&["report.txt"]),
                ..Page::new(String::new(), Source::Folder)
            },
            pending: Some((Read::Refresh, receive)),
            height: 10,
        };
        assert!(browser.key(KeyCode::Enter.into()));
        assert!(browser.parents.is_empty());
        assert!(browser.openable().is_none());

        browser.rows(50, 6);
        browser.click(0);
        assert!(browser.parents.is_empty());
        send.send(folder(&["new.txt", "report.txt"])).unwrap();
        assert!(browser.poll());
        assert_eq!(browser.page.position, 1);
        assert_eq!(browser.openable().unwrap().path, "report.txt");
        browser.click(0);
        assert!(browser.parents.is_empty());
        browser.rows(50, 6);
        browser.click(0);
        assert_eq!(browser.page.path, "new.txt");
    }
}

#[test]
fn steps_follow_their_numbers_and_other_folders_keep_their_order() {
    let mut entries = [
        "Activity",
        "Step_100",
        "Step-000003",
        "Step_2",
        "Step_0",
        "goals",
    ]
    .map(|path| DirectoryEntry {
        path: format!("trace/{path}"),
        kind: EntryKind::Directory,
        size_bytes: 0,
    });
    order_entries(&mut entries);
    assert_eq!(
        entries.each_ref().map(name),
        [
            "Step_0",
            "Step_2",
            "Step-000003",
            "Step_100",
            "Activity",
            "goals"
        ]
    );
}

#[test]
fn activity_and_turns_sort_by_number_across_layouts() {
    let mut entries = [
        "Spirit_10",
        "SessionSpirit-03",
        "Turn_10.md",
        "Turn-000002.md",
        "Spirit_1",
        "Turn_9.md",
    ]
    .map(|path| DirectoryEntry {
        path: format!("trace/Activity/{path}"),
        kind: if path.ends_with(".md") {
            EntryKind::File
        } else {
            EntryKind::Directory
        },
        size_bytes: 0,
    });
    order_entries(&mut entries);
    assert_eq!(
        entries.each_ref().map(name),
        [
            "Spirit_1",
            "SessionSpirit-03",
            "Spirit_10",
            "Turn-000002.md",
            "Turn_9.md",
            "Turn_10.md"
        ]
    );
}
