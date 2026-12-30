use super::{clip, inline::Inline, paint, table, Row, Style, Tone};
use unicode_width::UnicodeWidthStr;

pub(super) struct Line {
    pub at: usize,
    pub text: String,
}

pub(super) struct Layout<'a> {
    pub width: usize,
    rows: &'a mut Vec<Row>,
}

impl Layout<'_> {
    pub fn push(&mut self, at: usize, text: String) {
        self.rows.push((at..at, Style::Rendered(text)));
    }

    pub fn block(&mut self, at: usize, prefix: &str, text: Inline) {
        let prefix = if prefix.width() + 2 <= self.width {
            prefix
        } else {
            ""
        };
        let pad = " ".repeat(prefix.width());
        for piece in text.wrap(self.width - prefix.width()) {
            let leading = if prefix.is_empty() {
                String::new()
            } else if piece.start == 0 || prefix == "│ " {
                paint(Tone::Muted, prefix)
            } else {
                pad.clone()
            };
            self.push(at + piece.start, leading + &piece.text);
        }
    }

    fn gap(&mut self, at: usize) {
        if let Some((_, Style::Rendered(text))) = self.rows.last() {
            if !text.is_empty() {
                self.push(at.saturating_sub(1), String::new());
            }
        }
    }
}

pub(super) fn file(line: &str) -> Option<(&str, &str)> {
    let (version, path) = line.strip_prefix("File (")?.split_once("): ")?;
    (version == "current" || version.starts_with("snapshot ")).then_some((version, path))
}

fn files(lines: &[Line], version: &str, out: &mut Layout<'_>) -> usize {
    let paths: Vec<_> = lines
        .iter()
        .map_while(|line| {
            let (v, path) = file(&line.text)?;
            (version == v).then_some((line.at, path))
        })
        .collect();
    out.gap(lines[0].at);
    let count = paths.len();
    let noun = if count == 1 { "file" } else { "files" };
    let mut heading = Inline::literal(&format!("{count} {noun}"), Tone::Title);
    heading.push(&format!("  ·  {version}"), Tone::Muted);
    out.block(lines[0].at, "", heading);
    for (i, (start, path)) in paths.into_iter().enumerate() {
        let branch = if i + 1 == count { "└─ " } else { "├─ " };
        out.block(
            start + version.chars().count() + 9,
            branch,
            Inline::literal(path, Tone::Accent),
        );
    }
    count
}

fn opening(s: &str) -> Option<(&str, &str)> {
    if !(s.starts_with("```") || s.starts_with("~~~")) {
        return None;
    }
    let info = s.trim_start_matches(s.as_bytes()[0] as char);
    Some((&s[..s.len() - info.len()], info))
}

fn closes(s: &str, mark: &str) -> bool {
    s.starts_with(mark) && s.trim_end().bytes().all(|b| b == mark.as_bytes()[0])
}

// Render a completed block once, without interpreting a partial table, link
// or code fence as prose. Unfinished text keeps the fast, literal tail wrap.
#[derive(Default)]
pub(super) struct Stream {
    pub id: String,
    scanned: usize,
    line: usize,
    fence: Option<String>,
    block: usize,
    fixed_rows: usize,
}

impl Stream {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            ..Self::default()
        }
    }

    pub fn layout(
        &mut self,
        text: &[char],
        start: Option<usize>,
        width: usize,
        rows: &mut Vec<Row>,
    ) -> usize {
        if let Some(start) = start {
            self.block = start;
            self.scanned = start;
            self.line = start;
            self.fixed_rows = rows.len();
            self.fence = None;
        }
        let mut end = self.block;
        for i in self.scanned..text.len() {
            if text[i] != '\n' {
                continue;
            }
            let line: String = text[self.line..i].iter().collect();
            self.line = i + 1;
            let s = line.trim_start();
            if let Some(mark) = &self.fence {
                if closes(s, mark) {
                    self.fence = None;
                    end = self.line;
                }
            } else if let Some((mark, _)) = opening(s) {
                self.fence = Some(mark.to_owned());
            } else if s.is_empty() {
                end = self.line;
            }
        }
        self.scanned = text.len();
        if end != self.block {
            rows.truncate(self.fixed_rows);
            answer(&text[self.block..end - 1], self.block, width, rows);
            self.block = end;
            self.fixed_rows = rows.len();
        }
        if rows.len() > self.fixed_rows {
            rows.pop().unwrap().0.start
        } else {
            self.block
        }
    }
}

pub(super) fn answer(source: &[char], mut at: usize, width: usize, rows: &mut Vec<Row>) {
    let lines: Vec<_> = source
        .split(|&ch| ch == '\n')
        .map(|chars| {
            let line = Line {
                at,
                text: chars.iter().collect(),
            };
            at += chars.len() + 1;
            line
        })
        .collect();
    let mut out = Layout { width, rows };
    let mut fence: Option<&str> = None;
    let mut i = 0;
    while let Some(Line { at, text }) = lines.get(i) {
        let at = *at;
        let s = text.trim_start();
        if let Some(mark) = fence {
            if closes(s, mark) {
                out.push(at, paint(Tone::Muted, clip("╰─", width)));
                fence = None;
            } else {
                out.block(at, "│ ", Inline::literal(text, Tone::Normal));
            }
        } else if let Some((mark, info)) = opening(s) {
            fence = Some(mark);
            if info.is_empty() {
                out.push(at, paint(Tone::Muted, clip("╭─", width)));
            } else {
                out.block(at, "╭─ ", Inline::literal(info.trim(), Tone::Accent));
            }
        } else if let Some((version, _)) = file(text) {
            i += files(&lines[i..], version, &mut out);
            continue;
        } else if let Some(count) = table::render(&lines[i..], &mut out) {
            i += count;
            continue;
        } else if s.is_empty() {
            out.gap(at);
        } else if let Some(title) = s.trim_start_matches('#').strip_prefix(' ') {
            out.gap(at);
            let tone = if s.starts_with("###") {
                Tone::Accent
            } else {
                Tone::Title
            };
            out.block(at, "", Inline::parse(title, tone));
        } else if s == "---" || s == "***" || s == "___" {
            out.push(at, paint(Tone::Muted, "─".repeat(width.min(32))));
        } else if s == ">" {
            out.push(at, paint(Tone::Muted, "│"));
        } else if let Some(quote) = s.strip_prefix("> ") {
            out.block(at, "│ ", Inline::parse(quote, Tone::Muted));
        } else if let Some((mark, item)) = list_item(s) {
            let pad = " ".repeat((text.len() - s.len()).min(width / 3));
            out.block(
                at,
                &format!("{pad}{mark} "),
                Inline::parse(item, Tone::Normal),
            );
        } else if text.starts_with("    ") {
            out.block(at, "", Inline::literal(text, Tone::Normal));
        } else {
            out.block(at, "", Inline::parse(text, Tone::Normal));
        }
        i += 1;
    }
}

fn list_item(s: &str) -> Option<(&str, &str)> {
    let (mark, body) = s.split_once(' ')?;
    if matches!(mark, "-" | "*" | "+") {
        return Some(if let Some(item) = body.strip_prefix("[ ] ") {
            ("□", item)
        } else if let Some(item) = body
            .strip_prefix("[x] ")
            .or_else(|| body.strip_prefix("[X] "))
        {
            ("✓", item)
        } else {
            ("•", body)
        });
    }
    let number = mark.strip_suffix(['.', ')'])?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some((mark, body))
}
