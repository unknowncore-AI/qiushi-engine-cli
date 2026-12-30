use super::{
    inline::Inline,
    markdown::{Layout, Line},
    paint, Tone,
};

#[derive(Clone, Copy)]
enum Align {
    Left,
    Center,
    Right,
}

fn alignment(s: &str) -> Option<Align> {
    let rule = s.trim_matches(':');
    if rule.is_empty() || !rule.bytes().all(|b| b == b'-') {
        return None;
    }
    Some(match (s.starts_with(':'), s.ends_with(':')) {
        (true, true) => Align::Center,
        (_, true) => Align::Right,
        _ => Align::Left,
    })
}

// An escaped pipe or a pipe inside a code span belongs to its cell.
fn cells(line: &str) -> Vec<&str> {
    let line = line.trim();
    let mut result = Vec::new();
    let mut code = 0;
    let mut escaped = false;
    let mut ticks = 0;
    let mut start = 0;
    for (i, b) in line.bytes().enumerate() {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'`' {
            ticks += 1;
            if line.as_bytes().get(i + 1) != Some(&b'`') {
                if code == 0 {
                    code = ticks;
                } else if code == ticks {
                    code = 0;
                }
                ticks = 0;
            }
        } else if b == b'|' && code == 0 {
            if i > 0 {
                result.push(line[start..i].trim());
            }
            start = i + 1;
        }
    }
    if start < line.len() {
        result.push(line[start..].trim());
    }
    result
}

pub(super) fn render(lines: &[Line], out: &mut Layout<'_>) -> Option<usize> {
    let head = &lines.first()?.text;
    let rule = &lines.get(1)?.text;
    if !head.contains('|') || !rule.contains('|') || !rule.contains('-') {
        return None;
    }
    let align: Vec<Align> = cells(rule)
        .into_iter()
        .map(alignment)
        .collect::<Option<_>>()?;
    let titles = cells(head);
    let cols = titles.len();
    if cols == 0 || align.len() != cols {
        return None;
    }
    let mut data = vec![(lines[0].at, titles)];
    for line in &lines[2..] {
        if !line.text.contains('|') {
            break;
        }
        let values = cells(&line.text);
        if values.is_empty() || values.len() > cols {
            break;
        }
        data.push((line.at, values));
    }
    let count = data.len() + 1;
    let room = out.width.saturating_sub(2 * (cols - 1));
    if room < cols * 6 {
        // Avoid copying a long heading into every record. In that case show
        // it once, and number the fields in the same order as the headings.
        let numbered = data.len() == 1
            || data.iter().any(|(_, row)| row.len() != cols)
            || data[0]
                .1
                .iter()
                .any(|s| Inline::parse(s, Tone::Heading).width() > out.width);
        let skip = usize::from(!numbered);
        for (i, (at, values)) in data.iter().enumerate().skip(skip) {
            if i > skip {
                out.push(at - 1, String::new());
            }
            let mut start = *at;
            for (n, value) in values.iter().enumerate() {
                let len = value.chars().count();
                let cell = if numbered {
                    Inline::field(&format!("{}.", n + 1), value)
                } else {
                    Inline::field(data[0].1[n], value)
                };
                for piece in cell.wrap(out.width) {
                    out.push(start + piece.start.min(len), piece.text);
                }
                start += len + 1;
            }
        }
        return Some(count);
    }
    let mut sizes = vec![1; cols];
    let mut parsed = Vec::new();
    for (i, (at, mut row)) in data.into_iter().enumerate() {
        row.resize(cols, "");
        let mut cells = Vec::new();
        for (value, size) in row.into_iter().zip(&mut sizes) {
            let tone = if i == 0 { Tone::Heading } else { Tone::Normal };
            let text = Inline::parse(value, tone);
            *size = (*size).max(text.width());
            cells.push(text);
        }
        parsed.push((at, cells));
    }
    // Satisfy short columns first, dividing what remains among long columns.
    let mut order: Vec<_> = (0..cols).collect();
    order.sort_unstable_by_key(|&i| sizes[i]);
    // If only the gutters would make a value wrap, keep each record on one line.
    let natural = sizes.iter().sum::<usize>();
    let compact = natural > room && natural + cols - 1 <= out.width;
    let divider = if compact { " " } else { "  " };
    let mut remaining = out.width - divider.len() * (cols - 1);
    for (n, i) in order.into_iter().enumerate() {
        sizes[i] = sizes[i].min(remaining / (cols - n));
        remaining -= sizes[i];
    }
    for (i, (at, row)) in parsed.into_iter().enumerate() {
        let wrapped: Vec<_> = row
            .iter()
            .zip(&sizes)
            .map(|(value, &size)| value.wrap(size))
            .collect();
        let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        for y in 0..height {
            let mut line = String::new();
            for (x, col) in wrapped.iter().enumerate() {
                if x > 0 {
                    line.push_str(divider);
                }
                let part = col.get(y);
                let space = sizes[x] - part.map_or(0, |p| p.width);
                let left = match align[x] {
                    Align::Left => 0,
                    Align::Center => space / 2,
                    Align::Right => space,
                };
                line.push_str(&" ".repeat(left));
                if let Some(part) = part {
                    line.push_str(&part.text);
                }
                line.push_str(&" ".repeat(space - left));
            }
            out.push(at + y, line);
        }
        if i == 0 {
            let rule = sizes
                .iter()
                .map(|&n| "─".repeat(n))
                .collect::<Vec<_>>()
                .join(divider);
            out.push(lines[1].at, paint(Tone::Muted, rule));
        }
    }
    Some(count)
}
