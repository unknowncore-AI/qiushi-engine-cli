mod table;

use super::super::views::{FileRoot, SessionFiles};
use super::super::{display, ResearchApi, Result, Value};
use super::{clip, paint, plot::Plot, Tone, View};
use aros_protocol::{DirectoryEntry, DirectoryListing, EntryKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{sync::mpsc, thread};
use table::Table;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) struct Browser {
    files: Option<SessionFiles>,
    parents: Vec<Page>,
    page: Page,
    pending: Option<mpsc::Receiver<Content>>,
    height: usize,
}

struct Page {
    path: String,
    file: bool,
    position: usize,
    mode: Mode,
    plotting: bool,
    anchor: Option<Anchor>,
    notice_rows: usize,
    content: Content,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Auto,
    Raw,
    Table,
}

#[derive(Clone, Copy)]
enum Anchor {
    Line(usize),
    Table { row: usize, column: usize },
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
        truncated: bool,
        plot: Option<Plot>,
        table: Option<Table>,
    },
    Notice(String),
}

fn name(entry: &DirectoryEntry) -> &str {
    entry.path.rsplit('/').next().unwrap_or_default()
}

pub(super) fn fit_name(name: &str, width: usize) -> String {
    if name.width() <= width || width < 4 {
        return clip(name, width);
    }
    let mut start = name.len();
    let mut tail_width = 0;
    for (i, ch) in name.char_indices().rev() {
        let cells = ch.width().unwrap_or(0);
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
    if clean.width() <= width {
        return clean;
    }
    for (idx, _) in clean.match_indices('/') {
        if idx + 1 < clean.len() && 1 + clean[idx..].width() <= width {
            return format!("…{}", &clean[idx..]);
        }
    }
    fit_name(clean.rsplit('/').next().unwrap_or(&clean), width)
}

fn folder_order(entry: &DirectoryEntry) -> (bool, u64) {
    if entry.kind != EntryKind::Directory {
        return (true, 0);
    }
    let step = name(entry)
        .strip_prefix("Step_")
        .or_else(|| name(entry).strip_prefix("Step-"))
        .and_then(|n| n.parse().ok());
    (false, step.unwrap_or(u64::MAX))
}

fn size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

fn load(files: &SessionFiles, path: &str, file: bool) -> Result<Content> {
    if !file {
        let mut listing = files.list(path, 10_000)?;
        listing.entries.sort_by_key(folder_order);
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
    preview(path, files.read(path)?)
}

fn preview(path: &str, chunk: aros_protocol::FileChunk) -> Result<Content> {
    if chunk.data.is_empty() {
        return Ok(Content::Notice("Empty file".into()));
    }
    let Some(raw_text) = super::super::views::chunk_text(&chunk) else {
        return Ok(Content::Notice(format!(
            "Binary file · {}",
            size(chunk.total_bytes)
        )));
    };
    let text = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
    let plot = if chunk.truncated {
        None
    } else {
        Plot::parse(path, text.trim_end_matches(['\r', '\n']))
    };
    let table = Table::parse(path, text, chunk.truncated);
    Ok(Content::Text {
        chars: display::plain(text).replace('\t', "    ").chars().collect(),
        view: View::default(),
        width: 0,
        truncated: chunk.truncated,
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

fn layout_notice(text: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = display::plain(text).replace('\t', "    ").chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut view = View::default();
    view.layout(&chars, 0, width.max(1), 1);
    view.rows
        .into_iter()
        .map(|r| {
            paint(
                Tone::Muted,
                clip(&chars[r].iter().collect::<String>(), width),
            )
        })
        .collect()
}

impl Page {
    fn new(path: String, file: bool) -> Self {
        Self {
            path,
            file,
            position: 0,
            mode: Mode::Auto,
            plotting: false,
            anchor: None,
            notice_rows: 0,
            content: Content::Notice(String::new()),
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
        if self.plotting || self.anchor.is_some() {
            return self.anchor;
        }
        match &self.content {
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
            Content::Notice(_) => self.notice_rows.saturating_sub(height),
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
        let mut page = Page::new(String::new(), false);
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
                browser.parents.push(Page::new(path[..i].into(), false));
            }
            browser.page = Page::new(path.into(), true);
        }
        browser.refresh();
        browser
    }

    pub(super) fn publication(
        files: SessionFiles,
        file: &display::PublishedFile<'_>,
        current: bool,
        previous: Option<&Self>,
    ) -> Result<Self> {
        let (path, request) = files.publication_request(file, current)?;
        let path = path.to_owned();
        let (send, receive) = mpsc::channel();
        let mut page = Page::new(path.clone(), true);
        page.anchor = previous.and_then(|previous| previous.page.reading_position());
        thread::spawn(move || {
            let content = super::super::views::read_chunk(request)
                .and_then(|chunk| preview(&path, chunk))
                .unwrap_or_else(|e| Content::Notice(display::plain(&e.to_string())));
            let _ = send.send(content);
        });
        Ok(Self {
            files: None,
            parents: Vec::new(),
            page,
            pending: Some(receive),
            height: 1,
        })
    }

    pub(super) fn refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some(files) = self.files.clone() else {
            return;
        };
        let (send, receive) = mpsc::channel();
        let path = self.page.path.clone();
        let file = self.page.file;
        self.pending = Some(receive);
        thread::spawn(move || {
            let content =
                load(&files, &path, file).unwrap_or_else(|e| Content::Notice(e.to_string()));
            let _ = send.send(content);
        });
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(receiver) = &self.pending else {
            return false;
        };
        let content = match receiver.try_recv() {
            Ok(content) => content,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Content::Notice("Read interrupted".into()),
        };
        self.pending = None;
        if let (Some(selected), Content::Folder { listing, .. }) = (self.page.entry(), &content) {
            if let Some(index) = listing.entries.iter().position(|e| e.path == selected.path) {
                self.page.position = index;
            }
        }
        if self.page.file {
            self.page.anchor = self.page.reading_position();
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
        self.page.position = match key.code {
            KeyCode::Home => 0,
            KeyCode::End => limit,
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(limit),
            KeyCode::PageUp => at.saturating_sub(page_size),
            KeyCode::PageDown => (at + page_size).min(limit),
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
                    let child = Page::new(path, entry.kind == EntryKind::File);
                    self.parents.push(std::mem::replace(&mut self.page, child));
                    self.refresh();
                }
                return true;
            }
            KeyCode::Char('r') => {
                self.refresh();
                return true;
            }
            _ => return false,
        };
        true
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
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
            let label = shorten_path(if path == "." { "Workspace" } else { &path }, width);
            rows.push(match label.rsplit_once('/') {
                Some((parent, name)) => {
                    paint(Tone::Muted, format!("{parent}/")) + &paint(Tone::Title, name)
                }
                None => paint(Tone::Title, label),
            });
        }
        self.height = (height - rows.len()).saturating_sub(1).max(1);
        if let Content::Text { table, .. } = &mut self.page.content {
            match self.page.anchor {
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
            ..
        } = &mut self.page.content
        {
            if !self.page.plotting && !tabling && *old != width {
                let anchor = view.rows.get(self.page.position).map_or(0, |r| r.start);
                view.layout(chars, anchor.min(chars.len()), width, self.height);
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
            Content::Notice(text) => layout_notice(text, width),
            _ => Vec::new(),
        };
        self.page.notice_rows = notice.len();
        if !self.page.plotting {
            self.page.position = self.page.position.min(self.page.limit(self.height));
        }
        let at = self.page.position;
        let counter = match &self.page.content {
            Content::Text { .. } if self.page.plotting => String::new(),
            Content::Notice(_) => {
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
                for (i, entry) in listing
                    .entries
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(self.height)
                {
                    rows.push(entry_row(entry, width, *file_width, i == at));
                }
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
                table: Some(table),
                truncated,
                ..
            } if tabling => {
                let (table_rows, count, panned) = table.rows(width, self.height, at, *truncated);
                rows.extend(table_rows);
                toggle = match (plot_fits, panned, width >= 44) {
                    (true, true, true) => "[] cols  t raw  p plot  ",
                    (true, false, _) => "t raw  p plot  ",
                    (true, true, false) | (false, true, _) => "[] cols  t raw  ",
                    (false, false, _) => "t raw  ",
                };
                count
            }
            Content::Text {
                chars,
                view,
                truncated,
                table,
                ..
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
                if *truncated {
                    "First 64 KiB".into()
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
            let mut footer = if self.pending.is_some() {
                String::from("Loading…")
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
                for hint in ["r refresh"].into_iter().chain(back) {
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
        let mut page = Page::new("scan.csv".into(), true);
        page.content = preview(
            &page.path,
            aros_protocol::FileChunk {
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
            let mut page = Page::new("series.csv".into(), true);
            page.content = preview(
                &page.path,
                aros_protocol::FileChunk {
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
    fn comparing_versions_keeps_the_selected_table_region_and_raw_line() {
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page: Page::new("scan.csv".into(), true),
            pending: None,
            height: 1,
        };
        let version = |scale: usize| {
            let data = (0..20)
                .map(|i| format!("{i},{},{}\n", i * scale, 100 - i))
                .collect::<String>();
            preview(
                "scan.csv",
                aros_protocol::FileChunk {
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
        let mut next = Page::new("Sessions/S1/scan.csv".into(), true);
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
        browser.pending = Some(rx);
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
        let mut root = Page::new(String::new(), false);
        root.content = folder(&["超导对照.csv"]);
        let mut page = Page::new("超导对照.csv".into(), true);
        page.content = preview(&page.path, chunk).unwrap();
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
        let mut page = Page::new("测量 B.csv".into(), true);
        page.content = preview(&page.path, chunk).unwrap();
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
        let mut page = Page::new("missing.csv".into(), true);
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
                ..Page::new(String::new(), false)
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
    fn refreshing_a_directory_keeps_the_selection_but_cannot_open_a_stale_row() {
        let (send, receive) = mpsc::channel();
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            page: Page {
                content: folder(&["report.txt"]),
                ..Page::new(String::new(), false)
            },
            pending: Some(receive),
            height: 10,
        };
        assert!(browser.key(KeyCode::Enter.into()));
        assert!(browser.parents.is_empty());
        assert!(browser.openable().is_none());

        send.send(folder(&["new.txt", "report.txt"])).unwrap();
        assert!(browser.poll());
        assert_eq!(browser.page.position, 1);
        assert_eq!(browser.openable().unwrap().path, "report.txt");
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
    entries.sort_by_key(folder_order);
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
