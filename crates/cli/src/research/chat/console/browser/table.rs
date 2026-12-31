use super::super::super::display;
use super::super::{clip, paint, Tone};
use crossterm::event::KeyCode;
use unicode_width::UnicodeWidthStr;

const MAX_COL_WIDTH: usize = 28;

type Records = Vec<(usize, Vec<String>)>;

#[derive(Default)]
pub(super) struct Continuation {
    through: u64,
    header: Vec<String>,
}

impl Continuation {
    pub(super) fn apply(&mut self, offset: u64, next: Option<u64>, table: &mut Option<Table>) {
        if offset > self.through {
            *table = None;
            return;
        }
        self.through = offset;
        let Some(table) = table else { return };
        if offset == 0 {
            self.header.clear();
            if table.has_header && next.is_some() {
                self.header.clone_from(&table.records[0].1);
            }
        } else {
            table.has_header = self.header.len() == table.cols();
            if table.has_header {
                for (width, label) in table.widths.iter_mut().zip(&self.header) {
                    *width = (*width).max(label.width());
                }
                table.records.insert(0, (0, self.header.clone()));
            }
        }
        self.through = next.unwrap_or(offset);
    }
}

pub(super) struct Table {
    records: Records,
    pub(super) consumed: usize,
    widths: Vec<usize>,
    numeric: Vec<bool>,
    has_header: bool,
    pub(super) col_offset: usize,
}

fn clean_cell(raw: &str, trim: bool) -> String {
    let slice = if trim { raw.trim() } else { raw };
    display::plain(slice).replace('\t', " ")
}

fn is_numeric_cell(cell: &str) -> bool {
    let s = cell.trim();
    if s.parse::<f64>().is_ok() {
        return true;
    }
    matches!(
        s.to_ascii_lowercase().as_str(),
        "nan" | "na" | "n/a" | "null" | "none" | "inf" | "+inf" | "-inf" | "-" | "—"
    )
}

fn parse_tsv(text: &str, truncated: bool) -> Option<(Records, usize)> {
    let complete = if truncated {
        &text[..=text.rfind('\n')?]
    } else {
        text
    };
    let mut rows = Vec::new();
    for (line_no, raw) in complete.split('\n').enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.trim().is_empty() {
            continue;
        }
        let cells = line.split('\t').map(|c| clean_cell(c, true)).collect();
        rows.push((line_no, cells));
    }
    Some((rows, complete.len()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldState {
    Start,
    Quoted,
    AfterQuote,
    Unquoted,
}

fn parse_csv(text: &str, truncated: bool) -> Option<(Records, usize)> {
    let text = if truncated {
        text.strip_suffix('\r').unwrap_or(text)
    } else {
        text
    };
    let mut rows = Vec::new();
    let mut chars = text.char_indices().peekable();
    let mut consumed = 0;
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut state = FieldState::Start;
    let mut quoted = false;
    let mut line_no = 0usize;
    let mut row_line = 0usize;

    while let Some((offset, ch)) = chars.next() {
        match state {
            FieldState::Quoted => match ch {
                '"' if matches!(chars.peek(), Some((_, '"'))) => {
                    chars.next();
                    cell.push('"');
                }
                '"' => state = FieldState::AfterQuote,
                '\r' => {
                    if matches!(chars.peek(), Some((_, '\n'))) {
                        chars.next();
                        line_no += 1;
                        cell.push(' ');
                    } else {
                        return None;
                    }
                }
                '\n' => {
                    line_no += 1;
                    cell.push(' ');
                }
                _ => cell.push(ch),
            },
            FieldState::AfterQuote => match ch {
                ' ' => {}
                ',' => {
                    row.push(clean_cell(&cell, false));
                    cell.clear();
                    quoted = false;
                    state = FieldState::Start;
                }
                '\r' if matches!(chars.peek(), Some((_, '\n'))) => {}
                '\n' => {
                    consumed = offset + 1;
                    row.push(clean_cell(&cell, false));
                    rows.push((row_line, std::mem::take(&mut row)));
                    cell.clear();
                    quoted = false;
                    state = FieldState::Start;
                    line_no += 1;
                }
                _ => return None,
            },
            FieldState::Start | FieldState::Unquoted => match ch {
                '"' if state == FieldState::Start => {
                    if row.is_empty() {
                        row_line = line_no;
                    }
                    quoted = true;
                    state = FieldState::Quoted;
                }
                '"' => return None,
                ',' => {
                    if row.is_empty() && state == FieldState::Start {
                        row_line = line_no;
                    }
                    row.push(clean_cell(&cell, true));
                    cell.clear();
                    quoted = false;
                    state = FieldState::Start;
                }
                '\r' => {
                    if matches!(chars.peek(), Some((_, '\n'))) {
                        continue;
                    }
                    return None;
                }
                '\n' => {
                    consumed = offset + 1;
                    if !row.is_empty() || !cell.trim().is_empty() || quoted {
                        if row.is_empty() && state == FieldState::Start {
                            row_line = line_no;
                        }
                        row.push(clean_cell(&cell, !quoted));
                        rows.push((row_line, std::mem::take(&mut row)));
                    }
                    cell.clear();
                    quoted = false;
                    state = FieldState::Start;
                    line_no += 1;
                }
                _ => {
                    if row.is_empty() && state == FieldState::Start {
                        row_line = line_no;
                    }
                    state = FieldState::Unquoted;
                    cell.push(ch);
                }
            },
        }
    }

    if truncated {
        return Some((rows, consumed));
    }
    if state == FieldState::Quoted {
        return None;
    }
    if !row.is_empty() || !cell.trim().is_empty() || quoted {
        if row.is_empty() && state == FieldState::Start {
            row_line = line_no;
        }
        row.push(clean_cell(&cell, !quoted));
        rows.push((row_line, row));
    }
    Some((rows, text.len()))
}

impl Table {
    pub(super) fn parse(path: &str, text: &str, truncated: bool) -> Option<Self> {
        let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
        let (records, consumed) = match ext.as_str() {
            "csv" => parse_csv(text, truncated)?,
            "tsv" => parse_tsv(text, truncated)?,
            _ => return None,
        };
        let cols = records.first()?.1.len();
        if !(2..=128).contains(&cols) || records.iter().any(|(_, r)| r.len() != cols) {
            return None;
        }
        let first = &records[0].1;
        let has_header = records.len() >= 2
            && (first[0].trim() == "y/x"
                || (first.iter().any(|c| !c.trim().is_empty())
                    && first.iter().all(|c| c.trim().parse::<f64>().is_err())));
        let data_start = usize::from(has_header);
        let widths = (0..cols)
            .map(|j| {
                records
                    .iter()
                    .map(|(_, r)| r[j].width())
                    .max()
                    .unwrap_or(1)
                    .max(1)
            })
            .collect();
        let numeric = (0..cols)
            .map(|j| {
                let mut seen = false;
                for (_, row) in &records[data_start..] {
                    if row[j].trim().is_empty() {
                        continue;
                    }
                    if !is_numeric_cell(&row[j]) {
                        return false;
                    }
                    seen = true;
                }
                seen
            })
            .collect();
        Some(Self {
            records,
            consumed,
            widths,
            numeric,
            has_header,
            col_offset: 0,
        })
    }

    pub(super) fn cols(&self) -> usize {
        self.widths.len()
    }

    fn data_start(&self, height: usize) -> usize {
        usize::from(self.has_header && height >= 2)
    }

    pub(super) fn page_size(&self, height: usize) -> usize {
        height.saturating_sub(self.data_start(height)).max(1)
    }

    pub(super) fn limit(&self, height: usize) -> usize {
        let start = self.data_start(height);
        let data_h = self.page_size(height);
        self.records
            .len()
            .saturating_sub(start)
            .saturating_sub(data_h)
    }

    pub(super) fn source_line(&self, position: usize, height: usize) -> usize {
        let start = self.data_start(height);
        self.records
            .get(start + position)
            .or_else(|| self.records.last())
            .map_or(0, |(line, _)| *line)
    }

    pub(super) fn position_for_line(&self, source_line: usize, height: usize) -> usize {
        let start = self.data_start(height);
        let data = &self.records[start..];
        data.partition_point(|(line, _)| *line <= source_line)
            .saturating_sub(1)
    }

    pub(super) fn navigate_columns(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char('[') => {
                self.col_offset = self.col_offset.saturating_sub(1);
                true
            }
            KeyCode::Char(']') => {
                if self.col_offset + 1 < self.cols() {
                    self.col_offset += 1;
                }
                true
            }
            _ => false,
        }
    }

    fn visible_columns(&self, width: usize) -> Vec<(usize, usize)> {
        let cols = self.cols();
        let start = self.col_offset.min(cols.saturating_sub(1));
        let cap = MAX_COL_WIDTH.min((width * 3 / 5).max(10)).min(width.max(1));
        let mut chosen = vec![(start, self.widths[start].min(cap).min(width))];
        let mut used = chosen[0].1;
        for idx in (start + 1)..cols {
            let w = self.widths[idx].min(cap);
            if used + 2 + w <= width {
                chosen.push((idx, w));
                used += 2 + w;
            } else if chosen.len() == 1 && width.saturating_sub(used + 2) >= 6 {
                let rem = width - used - 2;
                chosen.push((idx, rem));
                break;
            } else {
                break;
            }
        }
        if chosen.len() == 1 {
            chosen[0].1 = self.widths[start].min(MAX_COL_WIDTH).min(width);
        }
        chosen
    }

    fn format_row(&self, cells: &[String], visible: &[(usize, usize)], header: bool) -> String {
        let mut line = String::new();
        for (pos, &(col, col_w)) in visible.iter().enumerate() {
            if pos > 0 {
                line.push_str("  ");
            }
            let cell = clip(&cells[col], col_w);
            let pad = col_w.saturating_sub(cell.width());
            if !header && self.numeric[col] {
                line.push_str(&" ".repeat(pad));
                line.push_str(&cell);
            } else {
                line.push_str(&cell);
                if pos + 1 < visible.len() {
                    line.push_str(&" ".repeat(pad));
                }
            }
        }
        line
    }

    pub(super) fn rows(
        &self,
        width: usize,
        height: usize,
        position: usize,
    ) -> (Vec<String>, String, bool) {
        let visible = self.visible_columns(width);
        let panned = visible.len() < self.cols();
        let start = self.data_start(height);
        let mut out = Vec::with_capacity(height);
        if start == 1 {
            let heading = self.format_row(&self.records[0].1, &visible, true);
            out.push(paint(Tone::Title, clip(&heading, width)));
        }
        let data_h = self.page_size(height);
        let data = &self.records[start..];
        let top = position.min(data.len().saturating_sub(data_h));
        for (_, cells) in data.iter().skip(top).take(data_h) {
            out.push(clip(&self.format_row(cells, &visible, false), width));
        }
        let row_part = format!("{}/{}", (top + data_h).min(data.len()), data.len());
        let counter = if panned {
            let first_col = visible.first().map_or(1, |(c, _)| c + 1);
            let last_col = visible.last().map_or(1, |(c, _)| c + 1);
            if width >= 44 {
                format!("{row_part} · col {first_col}–{last_col}/{}", self.cols())
            } else {
                format!("{row_part} c{first_col}-{last_col}/{}", self.cols())
            }
        } else {
            row_part
        };
        (out, counter, panned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_table_aligns_cjk_columns_quotes_and_pans_narrow_viewports() {
        let csv = "\u{feff}\"样品,编号\",超导相,Tc_K,备注\r\n\"LaH10, A\",Fm-3m,250.0,\"高压\n稳定\"\r\nMgB2,P6/mmm,39.0,常压对照\r\n\r\n";
        let mut table =
            Table::parse("材料对比.csv", csv.trim_start_matches('\u{feff}'), false).unwrap();
        assert_eq!(table.cols(), 4);
        assert!(table.has_header);
        assert_eq!(table.numeric, vec![false, false, true, false]);

        let (wide_rows, wide_counter, wide_panned) = table.rows(80, 6, 0);
        assert!(!wide_panned);
        assert_eq!(wide_counter, "2/2");
        assert!(wide_rows[0].contains("样品,编号") && wide_rows[0].contains("超导相"));
        assert!(wide_rows[1].contains("LaH10, A") && wide_rows[1].contains("高压 稳定"));
        assert!(wide_rows[2].contains("   39.0"));

        let (narrow_rows, narrow_counter, narrow_panned) = table.rows(24, 5, 0);
        assert!(narrow_panned);
        assert_eq!(narrow_counter, "2/2 c1-3/4");
        for row in &narrow_rows {
            assert!(!row.is_empty());
        }
        assert!(table.navigate_columns(KeyCode::Char(']')));
        assert!(table.navigate_columns(KeyCode::Char(']')));
        let (panned_rows, panned_counter, _) = table.rows(24, 5, 0);
        assert!(panned_counter.contains("/4"), "{panned_counter}");
        assert!(panned_rows.join("\n").contains("250.0"));
    }

    #[test]
    fn truncated_csv_and_tsv_omit_unfinished_last_record_even_at_matching_column_count() {
        for (path, text) in [
            ("scan.csv", "nm,A,B\n1500,0.12,0.15\n1501,0.18,0.2"),
            ("scan.csv", "nm,A,B\n1500,0.12,0.15\n1501,\"0.2"),
            ("scan.tsv", "nm\tA\tB\n1500\t0.12\t0.15\n1501\t0.18\t0.2"),
        ] {
            let table = Table::parse(path, text, true).unwrap();
            let (rows, counter, _) = table.rows(40, 6, 0);
            assert_eq!(counter, "1/1");
            assert_eq!(rows.len(), 2, "{path}: {rows:?}");
            assert!(rows[1].contains("1500") && !rows.join("\n").contains("1501"));
        }
    }

    #[test]
    fn returning_from_a_quoted_newline_keeps_its_record() {
        let csv = "id,notes\n1,first\n2,\"two\nlines\"\n3,last";
        let table = Table::parse("notes.csv", csv, false).unwrap();
        assert_eq!(table.position_for_line(3, 2), 1);
        assert_eq!(table.position_for_line(4, 2), 2);
    }

    #[test]
    fn a_text_sample_id_does_not_turn_the_first_measurement_into_a_heading() {
        for text in ["1,SN001\n2,SN002", "SN001,1\nSN002,2", "1,2\n3,4"] {
            let table = Table::parse("measurement.csv", text, false).unwrap();
            assert!(!table.has_header);
            assert_eq!(table.page_size(6), 6);
        }
        let map = Table::parse("field.csv", "y/x,1,2\n3,4,5", false).unwrap();
        assert!(map.has_header);
        assert_eq!(map.page_size(6), 5);
        assert_eq!(map.page_size(1), 1);
    }

    #[test]
    fn malformed_quotes_and_ragged_rows_stay_in_raw_view() {
        for malformed in [
            "a,b\n\"unclosed,1\n",
            "a,b\nfoo\"bar,1\n",
            "a,b\n\"foo\"bar,1\n",
            "a,b,c\n1,2\n",
            "a,b\n1,2,3\n",
        ] {
            assert!(
                Table::parse("bad.csv", malformed, false).is_none(),
                "expected raw fallback for {malformed:?}"
            );
        }
    }
}
