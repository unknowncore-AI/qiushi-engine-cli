mod table;

use super::super::views::{FileRoot, SessionFiles};
use super::super::{display, ResearchApi, Result, Value};
use super::{clip, grapheme_width, paint, plot::Plot, Tone, View};
use aros_protocol::{DirectoryEntry, DirectoryListing, EntryKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{sync::mpsc, thread};
use table::Table;
use unicode_segmentation::UnicodeSegmentation;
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
    EnterFolder(&'static str),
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
    publication: Option<reqwest::blocking::RequestBuilder>,
    position: usize,
    mode: Mode,
    visible_entries: Option<(std::ops::Range<usize>, usize)>,
    plotting: bool,
    anchor: Option<Anchor>,
    notice_rows: usize,
    content: Content,
    offsets: Vec<u64>,
    table_pages: table::Continuation,
    read_error: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Auto,
    Raw,
    Table,
}

#[derive(Clone)]
enum Anchor {
    Line(usize),
    Table { row: usize, column: usize },
    Plot(super::plot::Selection),
}

enum Content {
    Folder {
        listing: DirectoryListing,
        file_width: usize,
    },
    Text {
        chars: Vec<char>,
        view: View,
        width: usize,
        next: Option<u64>,
        plot: Option<Plot>,
        table: Option<Table>,
    },
    Notice(String),
    ReadError(String),
}

fn name(entry: &DirectoryEntry) -> &str {
    entry.path.rsplit('/').next().unwrap_or_default()
}

fn label_width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

pub(super) fn fit_name(name: &str, width: usize) -> String {
    if label_width(name) <= width || width < 4 {
        return clip(name, width);
    }
    let mut start = name.len();
    let mut tail_width = 0;
    for (i, grapheme) in name.grapheme_indices(true).rev() {
        let cells = grapheme_width(grapheme);
        if tail_width + cells > width / 2 {
            break;
        }
        if cells > 0 {
            start = i;
            tail_width += cells;
        }
    }
    clip(name, width - tail_width) + &name[start..]
}

pub(super) fn shorten_path(path: &str, width: usize) -> String {
    let clean = display::plain(path).replace(['\t', '\n'], " ");
    if label_width(&clean) <= width {
        return clean;
    }
    // Walk from the filename, measuring each component once. Old traces
    // may contain both separators even when opened on a different OS.
    let path = clean.trim_end_matches(['/', '\\']);
    let mut start = path.len();
    let mut used = 1; // ellipsis
    for (idx, _) in path.rmatch_indices(['/', '\\']) {
        used += label_width(&path[idx..start]);
        if used > width {
            break;
        }
        start = idx;
    }
    if start < path.len() {
        return format!("…{}", &path[start..]);
    }
    fit_name(path.rsplit(['/', '\\']).next().unwrap_or(path), width)
}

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
            table: None,
        });
    }
    if source == Source::Folder {
        let mut listing = files.list(path, 10_000)?;
        order_entries(&mut listing.entries);
        let file_width = listing
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| name(entry).width() + FILE_ROW_OVERHEAD)
            .max()
            .unwrap_or(0);
        return Ok(Content::Folder {
            listing,
            file_width,
        });
    }
    let chunk = files.read_at(path, offset)?;
    check_page(path, chunk, offset)
}

fn check_page(path: &str, chunk: aros_protocol::FileChunk, offset: u64) -> Result<Content> {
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
    if text.is_empty() && chunk.truncated {
        return Err("No complete character in file page".into());
    }
    let bom = if chunk.offset == 0 && text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let text = &text[bom..];
    let table = Table::parse(path, text, chunk.truncated);
    let text = if let Some(table) = &table {
        &text[..table.consumed]
    } else if chunk.truncated {
        match text.rfind('\n') {
            Some(at) if at >= text.len() * 3 / 4 => &text[..=at],
            _ => text,
        }
    } else {
        text
    };
    let next = chunk
        .truncated
        .then(|| chunk.offset + (bom + text.len()) as u64);
    let plot = if chunk.truncated || chunk.offset != 0 {
        None
    } else {
        Plot::parse(path, text.trim_end_matches(['\r', '\n']))
    };
    Ok(Content::Text {
        chars: display::plain(text).replace('\t', "    ").chars().collect(),
        view: View::default(),
        width: 0,
        next,
        plot,
        table,
    })
}

fn char_offset_for_line(chars: &[char], line: usize) -> usize {
    (0..chars.len())
        .filter(|&i| i == 0 || chars[i - 1] == '\n')
        .nth(line)
        .unwrap_or(chars.len())
}

fn line_for_char_offset(chars: &[char], offset: usize) -> usize {
    chars[..offset.min(chars.len())]
        .iter()
        .filter(|&&c| c == '\n')
        .count()
}

impl Page {
    fn new(path: String, source: Source) -> Self {
        Self {
            path,
            source,
            publication: None,
            position: 0,
            mode: Mode::Auto,
            visible_entries: None,
            plotting: false,
            anchor: None,
            notice_rows: 0,
            content: Content::Notice(String::new()),
            offsets: vec![0],
            table_pages: table::Continuation::default(),
            read_error: None,
        }
    }

    fn entry(&self) -> Option<&DirectoryEntry> {
        match &self.content {
            Content::Folder { listing, .. } => listing.entries.get(self.position),
            _ => None,
        }
    }

    fn tabling(&self) -> bool {
        match &self.content {
            Content::Text { plot, table, .. } => {
                table.is_some()
                    && (self.mode == Mode::Table || (self.mode == Mode::Auto && plot.is_none()))
            }
            _ => false,
        }
    }

    fn reading_position(&self) -> Option<Anchor> {
        if self.anchor.is_some() {
            return self.anchor.clone();
        }
        match &self.content {
            Content::Text {
                plot: Some(plot), ..
            } if self.plotting => plot.selection().map(Anchor::Plot),
            Content::Text {
                table: Some(table), ..
            } if self.tabling() => Some(Anchor::Table {
                row: self.position,
                column: table.col_offset,
            }),
            Content::Text { chars, view, .. } => view
                .rows
                .get(self.position)
                .map(|r| Anchor::Line(line_for_char_offset(chars, r.start))),
            _ => None,
        }
    }

    fn limit(&self, height: usize) -> usize {
        match &self.content {
            Content::Folder { listing, .. } => listing.entries.len().saturating_sub(1),
            Content::Text { table: Some(t), .. } if self.tabling() => t.limit(height),
            Content::Text { view, .. } => view.rows.len().saturating_sub(height),
            Content::Notice(_) | Content::ReadError(_) => self.notice_rows.saturating_sub(height),
        }
    }
}

impl Browser {
    fn root(api: ResearchApi, session: &Value, root: FileRoot) -> Self {
        let mut page = Page::new(String::new(), Source::Folder);
        let files = match SessionFiles::new(api, session, root) {
            Ok(files) => Some(files),
            Err(error) => {
                page.content = Content::Notice(error.to_string());
                None
            }
        };
        Self {
            files,
            parents: Vec::new(),
            page,
            pending: None,
            height: 1,
        }
    }

    pub(super) fn new(
        api: ResearchApi,
        session: &Value,
        root: FileRoot,
        initial: Option<&str>,
    ) -> Self {
        let mut browser = Self::root(api, session, root);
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

    pub(super) fn in_workspace(&self) -> bool {
        self.page.path.split('/').next() == Some("workspace")
    }

    pub(super) fn can_check_working_files(&self) -> bool {
        self.files.as_ref().is_some_and(|f| f.standard_results)
            && self.page.path.is_empty()
            && self.pending.is_none()
            && matches!(&self.page.content, Content::Folder { listing, .. }
                if listing.entries.is_empty() && !listing.truncated)
    }

    pub(super) fn working_files(api: ResearchApi, session: &Value) -> Self {
        let mut browser = Self::root(api, session, FileRoot::Session);
        if browser.files.is_some() {
            browser.parents.push(browser.page);
            browser.page = Page::new("workspace".into(), Source::Folder);
            browser.request(Read::EnterFolder("deliverables"));
        }
        browser
    }

    pub(super) fn publication(
        files: SessionFiles,
        file: &display::PublishedFile<'_>,
        current: bool,
        previous: Option<&Self>,
    ) -> Result<Self> {
        let (path, request) = files.publication_request(file, current)?;
        let mut page = Page::new(path.into(), Source::File);
        page.anchor = previous
            .filter(|v| !v.paged())
            .and_then(|v| v.page.reading_position());
        page.publication = Some(request);
        Ok(Self::preview(page, None))
    }

    pub(super) fn current_file(files: SessionFiles, path: &str) -> Result<Self> {
        let relative = files
            .normalized_session_relative(path)
            .ok_or("The current file path is outside this session.")?;
        let page = Page::new(relative.into(), Source::File);
        Ok(Self::preview(page, Some(files)))
    }

    fn preview(page: Page, files: Option<SessionFiles>) -> Self {
        let mut browser = Self {
            files,
            parents: Vec::new(),
            page,
            pending: None,
            height: 1,
        };
        browser.refresh();
        browser
    }

    pub(super) fn refresh(&mut self) {
        self.request(Read::Refresh);
    }

    pub(super) fn reopen_current(&mut self) {
        self.pending = None;
        self.refresh();
    }

    pub(super) fn paged(&self) -> bool {
        self.page.offsets.len() > 1
            || matches!(self.page.content, Content::Text { next: Some(_), .. })
    }

    fn trace_file(&self) -> Option<(&str, &str)> {
        let path = &self.page.path;
        if self.page.source != Source::File
            || !path.starts_with("trace/")
            || path.chars().any(char::is_control)
        {
            return None;
        }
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
        let files = self.files.clone();
        let publication = self
            .page
            .publication
            .as_ref()
            .and_then(|request| request.try_clone());
        if files.is_none() && publication.is_none() {
            return;
        }
        let (send, receive) = mpsc::channel();
        let path = self.page.path.clone();
        let source = self.page.source;
        let offset = match read {
            Read::Refresh => self.page.offsets.last().copied().unwrap_or(0),
            Read::Restart | Read::EnterFolder(_) => 0,
            Read::Next(offset) | Read::Previous(offset) => offset,
        };
        self.page.read_error = None;
        self.pending = Some((read, receive));
        thread::spawn(move || {
            let content = if let Some(request) = publication {
                let request = if offset == 0 {
                    request
                } else {
                    request.query(&[("offset", offset)])
                };
                super::super::views::read_chunk(request)
                    .and_then(|chunk| check_page(&path, chunk, offset))
            } else {
                load(files.as_ref().unwrap(), &path, source, offset)
            }
            .unwrap_or_else(|e| Content::ReadError(display::plain(&e.to_string())));
            let _ = send.send(content);
        });
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some((read, receiver)) = &self.pending else {
            return false;
        };
        let read = *read;
        let mut content = match receiver.try_recv() {
            Ok(content) => content,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Content::ReadError("Read interrupted".into()),
        };
        self.pending = None;
        self.page.visible_entries = None;
        if let Content::ReadError(error) = &content {
            if !matches!(read, Read::Refresh) && matches!(self.page.content, Content::Text { .. }) {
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
            Read::EnterFolder(target) => {
                self.page.content = content;
                if let Content::Folder { listing, .. } = &self.page.content {
                    if let Some(at) = listing
                        .entries
                        .iter()
                        .position(|item| item.kind == EntryKind::Directory && name(item) == target)
                    {
                        self.page.position = at;
                        self.key(KeyCode::Enter.into());
                    }
                }
                return true;
            }
            Read::Next(offset) => {
                self.page.offsets.push(offset);
                self.page.position = 0;
            }
            Read::Previous(_) => {
                self.page.offsets.pop();
                self.page.position = usize::MAX;
            }
            Read::Restart => {
                self.page.offsets.truncate(1);
                self.page.position = 0;
                self.page.anchor = None;
            }
            Read::Refresh => {}
        }
        if let (Some(selected), Content::Folder { listing, .. }) = (self.page.entry(), &content) {
            if let Some(index) = listing.entries.iter().position(|e| e.path == selected.path) {
                self.page.position = index;
            }
        }
        if matches!(read, Read::Refresh) && self.page.source != Source::Folder {
            self.page.anchor = self.page.reading_position();
        }
        if let Content::Text { table, next, .. } = &mut content {
            let offset = *self.page.offsets.last().unwrap();
            self.page.table_pages.apply(offset, *next, table);
            if let (
                Some(table),
                Content::Text {
                    table: Some(previous),
                    ..
                },
            ) = (table, &self.page.content)
            {
                table.col_offset = previous.col_offset.min(table.cols() - 1);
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

    pub(super) fn hint(&self, results: bool, width: usize) -> &'static str {
        match (results, self.parents.is_empty(), width >= 55) {
            (true, true, true) => "Current folder   s step files   ← → views   Esc chat",
            (true, false, true) => "Current files   s step files   ← → views   Esc back",
            (true, true, false) => "Current   s step files   Esc chat",
            (true, false, false) => "Current   s step files   Esc back",
            (false, true, _) => "Current files   ← → views   Esc chat",
            (false, false, _) => "Current files   ← → views   Esc back",
        }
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
        let tabling = self.page.tabling();
        if let Content::Text {
            chars,
            view,
            plot,
            table,
            ..
        } = &mut self.page.content
        {
            if key.code == KeyCode::Char('p') && plot.is_some() {
                self.page.mode = if self.page.plotting {
                    Mode::Raw
                } else {
                    Mode::Auto
                };
                return true;
            }
            if key.code == KeyCode::Char('t') && table.is_some() {
                let t = table.as_ref().unwrap();
                if tabling {
                    let line = t.source_line(self.page.position, self.height);
                    self.page.mode = Mode::Raw;
                    self.page.anchor = Some(Anchor::Line(line));
                } else {
                    let line = if self.page.plotting {
                        plot.as_ref().map_or(0, Plot::source_line)
                    } else {
                        let offset = view.rows.get(self.page.position).map_or(0, |r| r.start);
                        line_for_char_offset(chars, offset)
                    };
                    self.page.mode = Mode::Table;
                    self.page.plotting = false;
                    self.page.position = t.position_for_line(line, self.height);
                }
                return true;
            }
            if self.page.plotting {
                if let Some(plot) = plot {
                    if plot.navigate(key.code) {
                        return true;
                    }
                }
            } else if tabling {
                if let Some(table) = table {
                    if table.navigate_columns(key.code) {
                        return true;
                    }
                }
            }
        }
        let page_size = match &self.page.content {
            Content::Text {
                table: Some(table), ..
            } if tabling => table.page_size(self.height),
            _ => self.height,
        };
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
            KeyCode::PageUp => at.saturating_sub(page_size),
            KeyCode::PageDown => at.saturating_add(page_size).min(limit),
            KeyCode::Backspace | KeyCode::Esc => {
                return self.up() || key.code == KeyCode::Backspace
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
        let path = self.files.as_ref().map_or_else(
            || self.page.path.clone(),
            |files| files.path(&self.page.path),
        );
        if height >= 3 && !path.is_empty() {
            let label = shorten_path(if path == "." { "Workspace" } else { &path }, width);
            rows.push(match label.rsplit_once('/') {
                Some((parent, name)) => {
                    paint(Tone::Muted, format!("{parent}/")) + &paint(Tone::Title, name)
                }
                None => paint(Tone::Title, label),
            });
        }
        self.height = (height - rows.len()).saturating_sub(1).max(1);
        if matches!(self.pending, Some((Read::Refresh, _))) && self.page.publication.is_some() {
            rows.push(paint(Tone::Muted, clip("Loading…", width)));
            return rows;
        }
        let was_plotting = std::mem::take(&mut self.page.plotting);
        if let Content::Text { table, plot, .. } = &mut self.page.content {
            match self.page.anchor {
                Some(Anchor::Plot(ref selected)) => {
                    if let Some(plot) = plot {
                        plot.restore(selected);
                    }
                    self.page.anchor = None;
                }
                Some(Anchor::Table { row, column }) => {
                    if let Some(table) = table {
                        self.page.mode = Mode::Table;
                        self.page.position = row;
                        table.col_offset = column.min(table.cols() - 1);
                    }
                    self.page.anchor = None;
                }
                Some(Anchor::Line(_)) => self.page.mode = Mode::Raw,
                None => {}
            }
        }
        let tabling = self.page.tabling();
        let mut toggle = "";
        let mut plot_fits = false;
        if let Content::Text {
            plot: Some(plot),
            table,
            ..
        } = &self.page.content
        {
            if plot.fits(width, self.height) {
                plot_fits = true;
                self.page.plotting = self.page.mode == Mode::Auto && !tabling;
                if self.page.plotting {
                    rows.extend(plot.rows(width, self.height));
                    toggle = match (plot.multiple(), table.is_some(), width >= 60) {
                        (true, true, true) => "↑↓ point  [] column  b font  p data  t table  ",
                        (false, true, true) => "↑↓ point  b font  p data  t table  ",
                        (true, true, _) => "↑↓ point  [] col  p data  t table  ",
                        (false, true, _) => "↑↓ point  p data  t table  ",
                        (true, false, _) => "↑↓ point  [] col  p data  ",
                        (false, false, _) => "↑↓ point  p data  ",
                    };
                }
            }
        }
        if let Content::Text {
            chars,
            view,
            width: old,
            plot,
            next,
            ..
        } = &mut self.page.content
        {
            if !self.page.plotting && !tabling && *old != width {
                let anchor = view.rows.get(self.page.position).map_or(0, |r| r.start);
                view.layout(chars, anchor.min(chars.len()), width, self.height);
                if next.is_some() && chars.last() == Some(&'\n') {
                    view.rows.pop();
                }
                if *old != 0 {
                    self.page.position = view.row;
                }
                *old = width;
            }
            if !self.page.plotting && !tabling {
                let line = if was_plotting {
                    plot.as_ref().map(Plot::source_line)
                } else if let Some(Anchor::Line(line)) = self.page.anchor.take() {
                    Some(line)
                } else {
                    None
                };
                if let Some(line) = line {
                    let start = char_offset_for_line(chars, line);
                    self.page.position = view.rows.partition_point(|r| r.start < start);
                }
            }
        }
        let notice = match &self.page.content {
            Content::Notice(text) | Content::ReadError(text) => {
                View::notice(text, width, Tone::Muted)
            }
            _ => Vec::new(),
        };
        self.page.notice_rows = notice.len();
        if !self.page.plotting {
            self.page.position = self.page.position.min(self.page.limit(self.height));
        }
        let at = self.page.position;
        let page = self.paged().then(|| {
            let back = if self.page.offsets.len() > 1 {
                "PgUp "
            } else {
                ""
            };
            let more = if matches!(self.page.content, Content::Text { next: Some(_), .. }) {
                " PgDn"
            } else {
                ""
            };
            format!("{back}Page {}{more}", self.page.offsets.len())
        });
        let counter = match &self.page.content {
            Content::Text { .. } if self.page.plotting => String::new(),
            Content::Notice(_) | Content::ReadError(_) => {
                rows.extend(notice.into_iter().skip(at).take(self.height));
                if self.page.notice_rows > self.height {
                    format!(
                        "{}/{}",
                        (at + self.height).min(self.page.notice_rows),
                        self.page.notice_rows
                    )
                } else {
                    String::new()
                }
            }
            Content::Folder {
                listing,
                file_width,
            } => {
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
                    rows.push(entry_row(entry, width, *file_width, i == at));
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
                table: Some(table), ..
            } if tabling => {
                let (table_rows, count, panned) = table.rows(width, self.height, at);
                rows.extend(table_rows);
                toggle = match (plot_fits, panned, width >= 44) {
                    (true, true, true) => "[] cols  t raw  p plot  ",
                    (true, false, _) => "t raw  p plot  ",
                    (true, true, false) | (false, true, _) => "[] cols  t raw  ",
                    (false, false, _) => "t raw  ",
                };
                match page {
                    Some(label) if label.width() + count.width() + toggle.len() + 2 <= width => {
                        format!("{label}  {count}")
                    }
                    Some(label) => label,
                    None => count,
                }
            }
            Content::Text {
                chars, view, table, ..
            } => {
                for range in view.rows.iter().skip(at).take(self.height) {
                    let line: String = chars[range.clone()].iter().collect();
                    rows.push(clip(&line, width));
                }
                toggle = match (plot_fits, table.is_some(), width >= 36) {
                    (true, true, true) => "p plot  t table  ",
                    (true, _, _) => "p plot  ",
                    (false, true, _) => "t table  ",
                    (false, false, _) => "",
                };
                page.unwrap_or_else(|| {
                    format!(
                        "{}/{}",
                        (at + self.height).min(view.rows.len()),
                        view.rows.len()
                    )
                })
            }
        };
        if height > 1 {
            let mut footer = if let Some(error) = &self.page.read_error {
                error.clone()
            } else if self.pending.is_some() {
                String::from("Loading…")
            } else if self.can_check_working_files() {
                if width < 36 {
                    "Enter  Working files"
                } else {
                    "Enter  Check workspace/deliverables/"
                }
                .into()
            } else if self.openable().is_some() {
                String::from("Enter open")
            } else {
                toggle.trim_end().to_owned()
            };
            if footer.is_empty() {
                footer = counter;
            } else if !counter.is_empty() && counter.width() + footer.width() + 2 <= width {
                footer = format!("{counter}  {footer}");
            }
            if self.pending.is_none() {
                let back = (!self.parents.is_empty()).then_some("⌫ back");
                let reload = if self.page.offsets.len() > 1 {
                    "r from start"
                } else {
                    "r refresh"
                };
                for hint in [reload].into_iter().chain(back) {
                    if footer.is_empty() {
                        footer.push_str(hint);
                    } else if footer.width() + hint.width() + 2 <= width {
                        footer.push_str("  ");
                        footer.push_str(hint);
                    }
                }
            }
            rows.resize(height - 1, String::new());
            rows.push(paint(Tone::Muted, clip(&footer, width)));
        }
        rows
    }
}

const FILE_ROW_OVERHEAD: usize = 2 + 2 + 8;

fn entry_row(entry: &DirectoryEntry, width: usize, file_width: usize, selected: bool) -> String {
    let marker = if selected { "› " } else { "  " };
    let (suffix, detail, width) = match entry.kind {
        EntryKind::Directory => ("/", String::new(), width),
        EntryKind::File if width >= 24 => ("", size(entry.size_bytes), file_width.min(width)),
        EntryKind::File => ("", String::new(), width),
        _ => ("", display::plain(entry.kind.as_str()), width),
    };
    let room = width.saturating_sub(detail.width() + 2 * usize::from(!detail.is_empty()));
    let clean = display::plain(name(entry)).replace(['\t', '\n'], " ");
    let name = fit_name(&clean, room.saturating_sub(marker.width() + suffix.width()));
    let label = clip(&format!("{marker}{name}{suffix}"), room);
    let tone = if selected {
        Tone::Selected
    } else if entry.kind == EntryKind::Directory {
        Tone::Accent
    } else {
        Tone::Normal
    };
    if detail.is_empty() {
        return paint(tone, label);
    }
    let gap = width.saturating_sub(label.width() + detail.width());
    format!(
        "{}{}{}",
        paint(tone, label),
        " ".repeat(gap),
        paint(Tone::Muted, clip(&detail, width))
    )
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
        Content::Folder {
            file_width: 40,
            listing: DirectoryListing {
                entries: names
                    .iter()
                    .map(|path| DirectoryEntry {
                        path: path.to_string(),
                        kind: EntryKind::File,
                        size_bytes: 1,
                    })
                    .collect(),
                ..Default::default()
            },
        }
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
    fn csv_pages_keep_record_boundaries_when_quotes_and_utf8_cross_the_cut() {
        let head = "\u{feff}id,note\r\n1,ok\r\n";
        let item = "2,\"甲,\"\"乙\"\"\r\n丙\"\r\n";
        let source = format!("{head}{item}3,last");
        for cut in head.len()..head.len() + item.len() {
            let Content::Text {
                next,
                table: mut first,
                ..
            } = page_of(source.as_bytes(), 0, cut)
            else {
                panic!("lost first page at byte {cut}");
            };
            assert_eq!(next, Some(head.len() as u64), "byte {cut}");
            let Content::Text {
                table: mut rest, ..
            } = page_of(source.as_bytes(), head.len(), source.len())
            else {
                panic!("lost continuation");
            };
            let mut pages = table::Continuation::default();
            pages.apply(0, next, &mut first);
            pages.apply(next.unwrap(), None, &mut rest);
            let (rows, _, _) = rest.unwrap().rows(40, 3, 0);
            assert!(rows[0].contains("note"));
            assert!(rows[1].contains("甲,\"乙\" 丙"));
            assert!(rows[2].contains("last"));
        }
    }

    #[test]
    fn csv_lines_inside_an_oversized_quoted_field_are_not_measurements() {
        let mut pages = table::Continuation::default();
        let mut first = Table::parse("a.csv", "x,y\n1,ok\n", true);
        pages.apply(0, Some(9), &mut first);
        let mut field = Table::parse("a.csv", "2,\"text\n", true);
        pages.apply(9, Some(17), &mut field);
        assert!(field.is_none());
        let mut fragment = Table::parse("a.csv", "3,40\n4,50\n", true);
        assert!(fragment.is_some());
        pages.apply(17, Some(27), &mut fragment);
        assert!(fragment.is_none());
        let mut back = Table::parse("a.csv", "x,y\n1,ok\n", true);
        pages.apply(0, Some(9), &mut back);
        assert!(back.is_some());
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
        browser.pending = receive(Read::Refresh, Content::ReadError("File missing".into()));
        assert!(browser.poll());
        let missing = browser.rows(40, 5).join("");
        assert!(missing.contains("File missing"));
        assert!(!missing.contains("one") && !missing.contains("three"));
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
        page.content = text_page(
            &page.path,
            &aros_protocol::FileChunk {
                path: page.path.clone(),
                data: text.as_bytes().to_vec(),
                offset: 0,
                next_offset: text.len() as u64,
                total_bytes: text.len() as u64,
                truncated: false,
            },
        )
        .unwrap();
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page,
            pending: None,
            height: 1,
        };
        let screen = browser.rows(38, 16);
        assert!(screen.last().unwrap().contains("p data"));
        assert!(screen.last().unwrap().contains("t table"));
        assert!(browser.key(KeyCode::Down.into()));
        assert!(browser.key(KeyCode::Char('t').into()));
        assert!(browser.rows(38, 16)[2].contains("31"));
        assert!(browser.key(KeyCode::Char('t').into()));
        assert_eq!(browser.rows(31, 8)[1], "1,31");
        assert!(browser.key(KeyCode::Char('p').into()));
        assert!(browser.rows(38, 16).join("").contains("2/32"));
        assert!(browser.key(KeyCode::Char('p').into()));
        assert_eq!(browser.rows(38, 16)[1], "1,31");
        assert!(browser.key(KeyCode::Char('p').into()));
        assert!(browser.rows(38, 16).join("").contains("2/32"));
        assert_eq!(browser.rows(24, 8)[1], "1,31");
        assert!(browser.rows(38, 16).join("").contains("2/32"));
    }

    #[test]
    fn mixed_paths_keep_the_last_folder_and_complete_filename_characters() {
        assert_eq!(
            shorten_path(r"D:\实验\Sessions\S1001A01/deliverables\测量 B.csv", 27),
            r"…/deliverables\测量 B.csv"
        );
        assert_eq!(shorten_path(r"D:\实验\Sessions\测量 B\", 8), r"…\测量 B");
        let label = fit_name("calibration-👩‍🔬.csv", 12);
        assert!(label.ends_with(".csv"));
        assert!(!label.contains('🔬') || label.ends_with("👩‍🔬.csv"));
        let label = shorten_path("data/👩‍🔬.csv", 11);
        assert!(label_width(&label) <= 11 && label.ends_with(".csv"));
    }

    #[test]
    fn narrow_paths_distinguish_versions_and_preserve_the_file_type() {
        for suffix in ["标准-01.csv", "标准-02.csv", "对照-02.tsv"] {
            let name = format!("核对样本-第二轮校准后光谱仪读数比较-{suffix}");
            for path in [name.clone(), format!("Sessions/S1/deliverables/{name}")] {
                let label = shorten_path(&path, 25);
                assert!(
                    label.starts_with("核对") && label.ends_with(suffix),
                    "{label}"
                );
                for width in 0..70 {
                    assert!(shorten_path(&path, width).width() <= width);
                }
            }
        }
    }

    #[test]
    fn paging_moves_by_visible_records_with_and_without_a_pinned_header() {
        for heading in ["sample,value\n", ""] {
            let mut csv = heading.to_owned();
            for i in 1..=18 {
                csv.push_str(&format!("{i},SN{i:03}\n"));
            }
            let mut page = Page::new("series.csv".into(), Source::File);
            page.content = text_page(
                &page.path,
                &aros_protocol::FileChunk {
                    path: page.path.clone(),
                    offset: 0,
                    next_offset: csv.len() as u64,
                    total_bytes: csv.len() as u64,
                    truncated: false,
                    data: csv.into_bytes(),
                },
            )
            .unwrap();
            let mut browser = Browser {
                files: None,
                parents: vec![],
                page,
                pending: None,
                height: 1,
            };
            let first = browser.rows(38, 8);
            assert!(first[6].contains(if heading.is_empty() { "SN006" } else { "SN005" }));
            assert!(browser.key(KeyCode::PageDown.into()));
            let next = browser.rows(38, 8);
            if heading.is_empty() {
                assert!(next[1].contains("SN007"));
            } else {
                assert!(next[1].contains("sample") && next[2].contains("SN006"));
            }
            assert!(browser.key(KeyCode::PageUp.into()));
            assert_eq!(browser.rows(38, 8), first);
        }
    }

    #[test]
    fn switching_versions_tracks_manual_plot_selection_instead_of_the_new_peak() {
        let csv = |text: &str| {
            text_page(
                "scan.csv",
                &aros_protocol::FileChunk {
                    data: text.as_bytes().to_vec(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let original = "x,A,B\n10,1,9\n20,2,4\n30,0,3";
        let current = "x,B,A\n5,2,10\n10,1,0\n20,5,2\n30,4,3";
        let mut view = Browser {
            files: None,
            parents: vec![],
            page: Page::new("scan.csv".into(), Source::File),
            pending: None,
            height: 1,
        };
        let render = |view: &mut Browser, text: &str| {
            let mut page = Page::new("scan.csv".into(), Source::File);
            page.anchor = view.page.reading_position();
            page.content = csv(text);
            view.page = page;
            view.rows(64, 14);
            let Content::Text {
                plot: Some(plot), ..
            } = &view.page.content
            else {
                panic!()
            };
            let (label, x, value) = plot.point();
            (label.to_owned(), x, value.unwrap())
        };
        assert_eq!(render(&mut view, original), ("B".into(), 10., 9.));
        assert_eq!(render(&mut view, current), ("A".into(), 5., 10.));
        render(&mut view, original);
        assert!(view.key(KeyCode::Down.into()));
        assert_eq!(render(&mut view, current), ("B".into(), 20., 5.));
        assert_eq!(render(&mut view, original), ("B".into(), 20., 4.));
        assert_eq!(
            render(&mut view, "x,A,B\n5,1,1\n10,8,5"),
            ("A".into(), 10., 8.)
        );
    }

    #[test]
    fn comparing_versions_keeps_the_selected_table_region_and_raw_line() {
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page: Page::new("scan.csv".into(), Source::File),
            pending: None,
            height: 1,
        };
        let version = |scale: usize| {
            let data = (0..20)
                .map(|i| format!("{i},{},{}\n", i * scale, 100 - i))
                .collect::<String>();
            text_page(
                "scan.csv",
                &aros_protocol::FileChunk {
                    data: data.into_bytes(),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        browser.page.content = version(2);
        browser.rows(40, 8);
        browser.key(KeyCode::Char('t').into());
        browser.rows(40, 8);
        browser.key(KeyCode::PageDown.into());
        browser.key(KeyCode::Char(']').into());
        let mut next = Page::new("Sessions/S1/scan.csv".into(), Source::File);
        next.anchor = browser.page.reading_position();
        browser.page = next;
        browser.rows(40, 8);
        browser.page.content = version(3);
        let table = browser.rows(40, 8);
        assert!(
            table[1].contains("18") && table[1].contains("94"),
            "{table:?}"
        );
        assert!(table.last().unwrap().contains("c2-3/3"));
        browser.key(KeyCode::Char('t').into());
        assert_eq!(browser.rows(40, 8)[1], "6,18,94");
        let (tx, rx) = mpsc::channel();
        browser.pending = Some((Read::Refresh, rx));
        tx.send(version(2)).unwrap();
        assert!(browser.poll());
        assert_eq!(browser.rows(40, 8)[1], "6,12,94");
    }

    #[test]
    fn non_plottable_unicode_csv_opens_aligned_table_and_toggles_raw_and_esc() {
        let csv = "\u{feff}材料,空间群,Tc_K,状态\r\nLaH10,Fm-3m,250,高压相\r\nMgB2,P6/mmm,39,常压相\r\n\r\n";
        let chunk = aros_protocol::FileChunk {
            path: "Sessions/S1/deliverables/超导对照.csv".into(),
            data: csv.as_bytes().to_vec(),
            offset: 0,
            next_offset: csv.len() as u64,
            total_bytes: csv.len() as u64,
            truncated: false,
        };
        let mut root = Page::new(String::new(), Source::Folder);
        root.content = folder(&["超导对照.csv"]);
        let mut page = Page::new("超导对照.csv".into(), Source::File);
        page.content = text_page(&page.path, &chunk).unwrap();
        let mut browser = Browser {
            files: None,
            parents: vec![root],
            page,
            pending: None,
            height: 6,
        };
        let table_screen = browser.rows(52, 8).join("\n");
        assert!(table_screen.contains("材料") && table_screen.contains("空间群"));
        assert!(table_screen.contains("  250") && table_screen.contains("   39"));
        assert!(table_screen.contains("t raw"));
        assert!(!table_screen.contains('\u{feff}'));

        assert!(browser.key(KeyCode::Char('t').into()));
        let raw_screen = browser.rows(52, 8).join("\n");
        assert!(raw_screen.contains("LaH10,Fm-3m,250,高压相"));
        assert!(raw_screen.contains("t table"));

        assert!(browser.key(KeyCode::Esc.into()));
        assert!(browser.parents.is_empty());
        assert!(!browser.key(KeyCode::Esc.into()));
    }

    #[test]
    fn trailing_blank_lines_and_bom_preserve_plot_and_table_line_sync() {
        let csv = "\u{feff}波长_nm,样品A,样品B\n1520,0.20,0.10\n1525,0.95,0.45\n1530,0.18,0.88\n\n";
        let chunk = aros_protocol::FileChunk {
            path: "测量 B.csv".into(),
            data: csv.as_bytes().to_vec(),
            offset: 0,
            next_offset: csv.len() as u64,
            total_bytes: csv.len() as u64,
            truncated: false,
        };
        let mut page = Page::new("测量 B.csv".into(), Source::File);
        page.content = text_page(&page.path, &chunk).unwrap();
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page,
            pending: None,
            height: 12,
        };
        let plotted = browser.rows(60, 14).join("\n");
        assert!(plotted.contains("t table") && plotted.contains("p data"));
        assert!(browser.key(KeyCode::Char('t').into()));
        let table_view = browser.rows(60, 14).join("\n");
        assert!(table_view.contains("波长_nm") && table_view.contains("1525"));
        assert!(table_view.contains("p plot") && table_view.contains("t raw"));
        assert!(browser.key(KeyCode::Char('p').into()));
        assert!(browser.rows(60, 14).join("\n").contains("2/3"));
    }

    #[test]
    fn shorten_path_retains_parent_context_and_wraps_multiline_notices() {
        assert_eq!(
            shorten_path("Sessions/S1029A01/deliverables/超导临界温度_Tc.csv", 37),
            "…/deliverables/超导临界温度_Tc.csv"
        );
        let mut page = Page::new("missing.csv".into(), Source::File);
        page.content = Content::Notice("Read failed\nCheck /outputs 2 or press r to retry.".into());
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page,
            pending: None,
            height: 1,
        };
        let rendered = browser.rows(28, 7).join("\n");
        assert!(rendered.contains("Read failed") && rendered.contains("/outputs 2"));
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
        assert!(rows.contains("Empty folder"));
        for entry in [
            "/outputs   Step files",
            "/files     Session files",
            "/history   Attachments",
        ] {
            assert!(rows.contains(entry));
        }
        assert!(browser.openable().is_none());
        assert!(browser
            .rows(38, 7)
            .join("\n")
            .contains("Enter  Check workspace/deliverables/"));
        assert!(rows.contains("Enter  Working files"));
        browser.pending = Some((Read::Refresh, mpsc::channel().1));
        assert!(!browser.can_check_working_files());
        browser.pending = None;
        browser.page.path = "units".to_owned();
        assert!(!browser.can_check_working_files());
        browser.page.path.clear();
        browser.page.content = Content::ReadError("missing".to_owned());
        assert!(!browser.can_check_working_files());
        browser.page.content = folder(&["notes.txt"]);
        assert!(!browser.can_check_working_files());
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
