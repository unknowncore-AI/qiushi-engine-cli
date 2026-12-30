use super::{clip, paint, width_of, Range, Tone, View};

// Keep styles separate from the text until after line breaks are known.
// Escape sequences must not affect wrap points or column alignment.
#[derive(Default)]
pub(super) struct Inline {
    text: Vec<char>,
    spans: Vec<(Range<usize>, Tone)>,
}

pub(super) struct Piece {
    pub start: usize,
    pub width: usize,
    pub text: String,
}

impl Inline {
    pub fn literal(s: &str, tone: Tone) -> Self {
        let mut line = Self::default();
        line.push(s, tone);
        line
    }

    pub fn push(&mut self, s: &str, tone: Tone) {
        if !s.is_empty() {
            let start = self.text.len();
            self.text.extend(s.chars());
            self.spans.push((start..self.text.len(), tone));
        }
    }

    pub fn parse(s: &str, tone: Tone) -> Self {
        let mut line = Self::default();
        line.scan(s, tone, true);
        line
    }

    fn scan(&mut self, s: &str, tone: Tone, emphasis: bool) {
        let mut rest = s;
        while let Some(i) = rest.find(['`', '*', '_', '[', '\\']) {
            self.push(&rest[..i], tone);
            rest = &rest[i..];
            let ch = rest.as_bytes()[0] as char;
            let len = rest.len() - rest.trim_start_matches(ch).len();
            let (mark, tail) = rest.split_at(len);
            let before = &s[..s.len() - rest.len()];
            if ch == '\\' && len == 1 && tail.starts_with(['*', '_', '[', ']', '`', '|', '\\']) {
                self.push(&tail[..1], tone);
                rest = &tail[1..];
                continue;
            }
            if ch == '[' && len == 1 {
                if let Some((label, url, after)) = link(tail) {
                    let name = label.trim_matches('`');
                    let path = if let Some(path) = url.strip_prefix("workspace:///") {
                        workspace_path(path)
                    } else {
                        Some(url.into())
                    };
                    if let Some(path) = path {
                        if name != url && !name.is_empty() && path.rsplit('/').next() != Some(name)
                        {
                            self.push(name, tone);
                            self.push(" ", tone);
                        }
                        self.push(&format!("‹{path}›"), Tone::Accent);
                        rest = after;
                        continue;
                    }
                }
            }
            if ch == '`' {
                if let Some((code, after)) = tail.split_once(mark) {
                    self.push(code, Tone::Accent);
                    rest = after;
                    continue;
                }
            }
            // Keep x**2, function_names and spaced multiplication literal.
            if emphasis
                && matches!(ch, '*' | '_')
                && len <= 2
                && !before.ends_with(|c: char| c.is_ascii_alphanumeric())
                && !tail.starts_with(char::is_whitespace)
            {
                if let Some((body, after)) = tail.split_once(mark) {
                    if !body.is_empty()
                        && !body.ends_with(char::is_whitespace)
                        && !after.starts_with(|c: char| c.is_ascii_alphanumeric())
                    {
                        self.scan(
                            body,
                            if len == 2 { Tone::Title } else { Tone::Accent },
                            false,
                        );
                        rest = after;
                        continue;
                    }
                }
            }
            self.push(mark, tone);
            rest = tail;
        }
        self.push(rest, tone);
    }

    pub fn field(label: &str, value: &str) -> Self {
        let mut cell = Self::parse(label, Tone::Title);
        cell.push("  ", Tone::Normal);
        cell.scan(value, Tone::Normal, true);
        cell
    }

    pub fn width(&self) -> usize {
        width_of(&self.text)
    }

    pub fn wrap(&self, width: usize) -> Vec<Piece> {
        let mut view = View::default();
        view.layout(&self.text, 0, width, 1);
        // Rebalance existing rows, starting at the tail. Never add a line,
        // drop part of a path or change the original offsets used for scrolling.
        for i in (1..view.rows.len()).rev() {
            let (a, b) = view.rows.split_at_mut(i);
            let prev = &mut a[i - 1];
            let next = &mut b[0];
            if prev.end != next.start
                || !self
                    .text
                    .get(next.start)
                    .is_some_and(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            let line = &self.text[prev.clone()];
            if !line
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                continue;
            }
            if let Some(split) = line.iter().rposition(|&c| c == '/' || c == ' ' || c == '‹') {
                let at = prev.start + split + usize::from(line[split] != '‹');
                if at > prev.start && width_of(&self.text[at..next.end]) <= width {
                    prev.end = at;
                    next.start = at;
                }
            }
        }
        let mut spans = self.spans.iter().peekable();
        view.rows
            .into_iter()
            .map(|row| {
                let mut text = String::new();
                while let Some((span, tone)) = spans.peek() {
                    if span.start >= row.end {
                        break;
                    }
                    let part: String = self.text[span.start.max(row.start)..span.end.min(row.end)]
                        .iter()
                        .collect();
                    let part = if width == 1 { clip(&part, width) } else { part };
                    if matches!(tone, Tone::Normal) {
                        text.push_str(&part);
                    } else {
                        text.push_str(&paint(*tone, part));
                    }
                    if span.end > row.end {
                        break;
                    }
                    spans.next();
                }
                let size = width_of(&self.text[row.clone()]).min(width);
                Piece {
                    start: row.start,
                    width: size,
                    text,
                }
            })
            .collect()
    }
}

fn link(s: &str) -> Option<(&str, &str, &str)> {
    let (label, end) = s.split_at(s.find(['[', ']'])?);
    let target = end.strip_prefix("](")?;
    let mut depth = 0;
    for (i, ch) in target.char_indices() {
        match ch {
            ')' if depth == 0 => return (i > 0).then_some((label, &target[..i], &target[i + 1..])),
            ']' if target[i..].starts_with("](") => return None,
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c.is_whitespace() => break,
            _ => {}
        }
    }
    None
}

// Keep session-relative directories. A percent-encoded separator must not
// turn into a different workspace path.
fn workspace_path(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    let decoded = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    if path.is_empty()
        || path.contains(['(', ' '])
        || decoded.chars().any(char::is_control)
        || path.as_bytes().windows(3).any(|w| {
            w[0] == b'%' && w[1] <= b'7' && !matches!(w, b"%20" | b"%23" | b"%25" | b"%2B" | b"%2b")
        })
    {
        return None;
    }
    Some(decoded)
}
