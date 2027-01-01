//! Inspect one saved call without scrolling the conversation or losing the draft.
use super::super::{
    views::{self, Calls},
    ResearchApi,
};
use super::{browser::shorten_path, clip, display, paint, Tone, Value, View};
use crossterm::event::KeyCode;
use std::{sync::mpsc, thread};
use unicode_width::UnicodeWidthStr;

enum Read {
    Page(Calls),
    Detail(String, Option<u64>, usize),
}

#[derive(Default)]
pub(super) struct Trace {
    page: Calls,
    // The first page has no cursor. Save only the cursors of older pages.
    cursors: Vec<u64>,
    selected: usize,
    // Body row zero is the header. Only rows in the last drawn page are clickable.
    visible: std::ops::Range<usize>,
    height: usize,
    detail: Option<Detail>,
    // Empty means the summary. Only keep offsets for the open call.
    offsets: Vec<u64>,
    pending: Option<mpsc::Receiver<Result<Read, String>>>,
    error: Option<String>,
}

#[derive(Default)]
struct Detail {
    text: Vec<char>,
    view: View,
    width: usize,
    top: usize,
    anchor: usize,
    next: Option<u64>,
}

impl Detail {
    fn position(&self) -> usize {
        self.view
            .rows
            .get(self.top)
            .map_or(self.anchor, |r| r.start)
    }
}

fn tool_row(item: &Value, selected: bool, width: usize) -> String {
    let (actor, status, name, title) = views::call_parts(item);
    let (mark, tone) = match status {
        "completed" => ("✓", Tone::Normal),
        "failed" => ("! failed", Tone::Star),
        "" => ("?", Tone::Muted),
        state => (state, Tone::Accent),
    };
    let cursor = if selected { "›" } else { " " };
    let mut row = format!("{cursor} #{}  {mark} {name}", item["sequence"]);
    let room = width.saturating_sub(row.width());
    let show_actor =
        !actor.is_empty() && room >= actor.width() + 3 + if title.is_some() { 15 } else { 0 };
    if let Some(title) = title {
        let available = room.saturating_sub(2 + if show_actor { actor.width() + 2 } else { 0 });
        if available > 0 {
            let title = if title.contains(['/', '\\']) && !title.contains("://") {
                shorten_path(title, available)
            } else {
                clip(&title.replace(['\n', '\t'], " "), available)
            };
            row.push_str("  ");
            row.push_str(&title);
        }
    }
    if show_actor {
        row.push_str(&" ".repeat(width.saturating_sub(row.width() + actor.width())));
        row.push_str(actor);
    }
    paint(
        if selected { Tone::Selected } else { tone },
        clip(&row, width),
    )
}

impl Trace {
    pub(super) fn open(api: &ResearchApi, id: &str) -> Self {
        let mut trace = Self::default();
        trace.load(api, id, 0);
        trace
    }

    fn load(&mut self, api: &ResearchApi, id: &str, anchor: usize) {
        let api = api.clone();
        let session = id.to_owned();
        let before = self.cursors.last().copied();
        let offset = self.offsets.last().copied();
        let item = self
            .detail
            .as_ref()
            .and_then(|_| self.page.items.get(self.selected).cloned());
        if self.detail.is_some() && item.is_none() {
            self.detail = None;
            self.offsets.clear();
        }
        let (send, receive) = mpsc::channel();
        self.visible = 0..0;
        self.error = None;
        self.pending = Some(receive);
        thread::spawn(move || {
            let result = match item {
                Some(call) => views::call_detail(&api, &session, &call, offset)
                    .map(|(text, next)| Read::Detail(text, next, anchor)),
                None => views::calls(&api, &session, before, 32).map(Read::Page),
            };
            let _ = send.send(result.map_err(|e| e.to_string()));
        });
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(receive) = &self.pending else {
            return false;
        };
        match receive.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => self.error = Some("Read interrupted".into()),
            Ok(Err(error)) => self.error = Some(error),
            Ok(Ok(Read::Page(page))) => {
                self.selected = self
                    .page
                    .items
                    .get(self.selected)
                    .and_then(|old| {
                        page.items
                            .iter()
                            .position(|i| i["sequence"] == old["sequence"])
                    })
                    .unwrap_or(0);
                self.page = page;
            }
            Ok(Ok(Read::Detail(text, next, anchor))) => {
                self.detail = Some(Detail {
                    anchor,
                    next,
                    text: display::plain(&text)
                        .replace('\t', "    ")
                        .chars()
                        .collect(),
                    ..Default::default()
                });
            }
        }
        self.pending = None;
        true
    }

    fn entry_at(&self, row: usize) -> Option<usize> {
        if self.pending.is_some() || self.detail.is_some() || self.error.is_some() {
            return None;
        }
        self.visible.clone().nth(row.checked_sub(1)?)
    }

    pub(super) fn click(&mut self, row: usize, api: &ResearchApi, id: &str) {
        if let Some(index) = self.entry_at(row) {
            self.selected = index;
            self.key(KeyCode::Enter, api, id);
        }
    }

    // Cross a receipt boundary only after reaching the edge of the current page.
    // On upward scroll, land on the preceding lines instead of the page header.
    fn scroll_page(&mut self, key: KeyCode) -> Option<usize> {
        use KeyCode::*;
        let detail = self.detail.as_ref()?;
        let offset = *self.offsets.last()?;
        if detail.view.rows.is_empty() {
            return None;
        }
        match key {
            Down | PageDown if detail.top + self.height >= detail.view.rows.len() => {
                self.offsets.push(detail.next.filter(|n| *n > offset)?);
                Some(0)
            }
            Up | PageUp if detail.top == 0 && self.offsets.len() > 1 => {
                self.offsets.pop();
                Some(usize::MAX)
            }
            _ => None,
        }
    }

    pub(super) fn key(&mut self, key: KeyCode, api: &ResearchApi, id: &str) -> bool {
        use KeyCode::*;
        if matches!(key, Esc | Backspace) {
            // Dropping the receiver also discards any late response.
            self.pending = None;
            self.error = None;
            self.offsets.clear();
            return self.detail.take().is_some();
        }
        if key == Char('r') {
            // Key repeat must not spawn a reader and discard the current response.
            if self.pending.is_none() {
                let anchor = self.detail.as_ref().map_or(0, Detail::position);
                self.load(api, id, anchor);
            }
            return true;
        }
        if key == Left && self.offsets.pop().is_some() {
            self.load(api, id, 0);
            return true;
        }
        let can_go_back = key == Left && self.detail.is_none() && !self.cursors.is_empty();
        if !can_go_back && (self.pending.is_some() || self.error.is_some()) {
            return true;
        }
        if let Some(anchor) = self.scroll_page(key) {
            self.load(api, id, anchor);
            return true;
        }
        let stride = self.height.saturating_sub(1).max(1);
        let (pos, last) = match &mut self.detail {
            Some(d) => (&mut d.top, d.view.rows.len().saturating_sub(self.height)),
            None => (&mut self.selected, self.page.items.len().saturating_sub(1)),
        };
        match key {
            Up => *pos = pos.saturating_sub(1),
            Down => *pos = (*pos + 1).min(last),
            PageUp => *pos = pos.saturating_sub(stride),
            PageDown => *pos = (*pos + stride).min(last),
            Home => *pos = 0,
            End => *pos = last,
            Char('i' | 'I') if !self.page.items.is_empty() => {
                self.offsets = vec![0];
                self.detail = Some(Detail::default());
                self.load(api, id, 0);
            }
            Right if self.detail.is_some() => {
                let next = if self.offsets.is_empty() {
                    Some(0)
                } else {
                    self.detail.as_ref().and_then(|d| d.next)
                };
                if let Some(offset) = next {
                    self.offsets.push(offset);
                    self.load(api, id, 0);
                }
            }
            Enter if self.detail.is_none() && !self.page.items.is_empty() => {
                self.detail = Some(Detail::default());
                self.load(api, id, 0);
            }
            Left | Right if self.detail.is_none() => {
                if key == Left {
                    if self.cursors.pop().is_none() {
                        return true;
                    }
                } else if let Some(next) = self.page.next {
                    self.cursors.push(next);
                } else {
                    return true;
                }
                self.page = Calls::default();
                self.selected = 0;
                self.load(api, id, 0);
            }
            _ => {}
        }
        true
    }

    pub(super) fn hint(&self, width: usize) -> &'static str {
        if self.error.is_some() {
            return "r retry   Esc back";
        }
        if self.pending.is_some() {
            return "Esc back";
        }
        if width < 50 {
            return if self.detail.is_none() {
                "Enter read  I original  ← →  Esc"
            } else if !self.offsets.is_empty() {
                if self.detail.as_ref().is_some_and(|d| d.next.is_some()) {
                    "← back   → next   Esc calls"
                } else {
                    "← back   ↑↓ read   Esc calls"
                }
            } else {
                "→ I/O   Esc calls   ↑↓ read"
            };
        }
        if !self.offsets.is_empty() {
            return if self.detail.as_ref().is_some_and(|d| d.next.is_some()) {
                "← back   → next   Esc calls   ↑↓ scroll   r refresh"
            } else {
                "← back   Esc calls   ↑↓ scroll   r refresh"
            };
        }
        match (self.detail.is_some(), width >= 75) {
            (true, true) => {
                "→ arguments and result   ↑↓ scroll   PgUp PgDn   r refresh   Esc calls"
            }
            (true, false) => "→ I/O   Esc calls   ↑↓ scroll",
            (false, true) => {
                "↑↓ select   Enter summary   I original   ← → pages   r refresh   Esc back"
            }
            (false, false) => "Enter summary   I original   Esc back   ← → pages",
        }
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        self.visible = 0..0;
        self.height = height.saturating_sub(1).max(1);
        if self.pending.is_some() {
            return vec![paint(Tone::Muted, clip("Loading saved calls…", width))];
        }
        if let Some(e) = &self.error {
            return View::notice(e, width, Tone::Star);
        }
        if let Some(d) = &mut self.detail {
            if d.width != width {
                let anchor = d.position();
                d.view.layout(&d.text, anchor, width, self.height);
                d.top = d.view.row;
                d.width = width;
            }
            d.top = d.top.min(d.view.rows.len().saturating_sub(self.height));
            let mut rows = vec![paint(
                Tone::Muted,
                clip(
                    &format!(
                        "{}   {}–{} / {}",
                        if self.offsets.is_empty() {
                            "Call summary".to_owned()
                        } else {
                            format!("I/O   Page {}", self.offsets.len())
                        },
                        d.top + 1,
                        (d.top + self.height).min(d.view.rows.len()),
                        d.view.rows.len()
                    ),
                    width,
                ),
            )];
            rows.extend(d.view.rows.iter().skip(d.top).take(self.height).map(|r| {
                let text = clip(&d.text[r.clone()].iter().collect::<String>(), width);
                match text.as_str() {
                    "Arguments" | "Result" | "Error" => paint(Tone::Title, text),
                    _ if r.start == 0 => paint(Tone::Accent, text),
                    _ => text,
                }
            }));
            return rows;
        }
        let len = self.page.items.len();
        let top = self
            .selected
            .saturating_sub(self.height / 2)
            .min(len.saturating_sub(self.height));
        self.visible = top..len.min(top + height.saturating_sub(1));
        let page = self.cursors.len() + 1;
        let position = if self.cursors.is_empty() && self.page.next.is_none() {
            format!("{len} saved {}", if len == 1 { "call" } else { "calls" })
        } else {
            format!(
                "Saved calls   Page {page}   {} / {len}",
                (self.selected + 1).min(len)
            )
        };
        let mut rows = vec![paint(Tone::Title, clip(&position, width))];
        if len == 0 {
            rows.push(paint(Tone::Muted, clip("No calls on this page.", width)));
        }
        for (i, item) in self
            .page
            .items
            .iter()
            .enumerate()
            .skip(top)
            .take(self.height)
        {
            rows.push(tool_row(item, i == self.selected, width));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_narrow_list_identifies_the_file_and_preserves_errors_and_redactions() {
        let mut entry = json!({"actor":"Agent1", "sequence":12, "name":"read",
            "status":"completed", "title":"Sessions/S1001A01/deliverables/测量 B.csv"});
        assert!(tool_row(&entry, true, 37).contains("测量 B.csv"));
        entry["is_error"] = json!(true);
        let row = tool_row(&entry, false, 37);
        assert!(row.contains("! failed") && row.contains("测量 B.csv"));
        assert!(tool_row(&entry, false, 100).contains("Orchestrator"));
        entry["title"] = json!(r"D:\实验\Sessions\S1001A01\deliverables\测量 B.csv");
        assert!(tool_row(&entry, false, 37).contains("测量 B.csv"));
        entry["title"] = json!("private?item=7");
        assert!(!tool_row(&entry, true, 100).contains("private"));
    }

    #[test]
    fn scroll_raw_receipts_across_bytes_and_return_to_the_last_lines() {
        use KeyCode::*;
        let original = "first\nαβ\n中文\nlast line";
        let mut trace = Trace {
            detail: Some(Detail {
                text: original.chars().collect(),
                next: Some(32766),
                ..Detail::default()
            }),
            offsets: vec![0],
            ..Trace::default()
        };
        trace.rows(32, 3);
        assert_eq!(trace.scroll_page(PageUp), None);
        assert_eq!(trace.scroll_page(PageDown), None);
        trace.detail.as_mut().unwrap().top = 2;
        assert_eq!(trace.scroll_page(Down), Some(0));
        assert_eq!(trace.offsets, [0, 32766]);
        trace.detail = Some(Detail {
            text: "tail".chars().collect(),
            ..Detail::default()
        });
        trace.rows(32, 3);
        assert_eq!(trace.scroll_page(Down), None);
        assert!(!trace.hint(32).contains("next"));
        let anchor = trace.scroll_page(PageUp).unwrap();
        assert_eq!(trace.offsets, [0]);
        let (send, recv) = mpsc::channel();
        trace.pending = Some(recv);
        assert!(send
            .send(Ok(Read::Detail(original.into(), Some(32766), anchor)))
            .is_ok());
        assert!(trace.poll());
        let rows = trace.rows(32, 3);
        assert!(rows[1].contains("中文") && rows[2].contains("last line"));
        trace.offsets.clear();
        assert_eq!(trace.scroll_page(PageDown), None);
    }

    #[test]
    fn mouse_follows_the_last_visible_page_until_the_next_draw() {
        let mut trace = Trace {
            selected: 8,
            ..Default::default()
        };
        trace.page.items = (0..12).map(|i| json!({"sequence": i})).collect();
        trace.rows(32, 5);
        assert_eq!(trace.entry_at(0), None);
        assert_eq!(trace.entry_at(1), Some(6));
        assert_eq!(trace.entry_at(4), Some(9));
        assert_eq!(trace.entry_at(5), None);
        trace.selected = 11;
        assert_eq!(trace.entry_at(1), Some(6));
        trace.rows(20, 3);
        assert_eq!(trace.entry_at(1), Some(10));
        assert_eq!(trace.entry_at(2), Some(11));
        trace.rows(20, 1);
        assert_eq!(trace.entry_at(1), None);
        trace.rows(20, 3);
        trace.pending = Some(mpsc::channel().1);
        assert_eq!(trace.entry_at(1), None);
        trace.pending = None;
        trace.detail = Some(Detail::default());
        assert_eq!(trace.entry_at(1), None);
    }

    #[test]
    fn refresh_keeps_the_selected_call_when_new_work_arrives() {
        let (send, receive) = mpsc::channel();
        let mut trace = Trace {
            page: Calls {
                items: vec![json!({"sequence": 17})],
                next: None,
            },
            pending: Some(receive),
            ..Trace::default()
        };
        let updated = Calls {
            items: vec![json!({"sequence": 90}), json!({"sequence": 17})],
            next: Some(17),
        };
        assert!(send.send(Ok(Read::Page(updated))).is_ok());
        assert!(trace.poll());
        assert_eq!(trace.page.items[trace.selected]["sequence"], 17);
        assert!(!trace.poll());
    }

    #[test]
    fn superseded_page_read_never_overwrites_newer_navigation() {
        let (stale_send, stale_receive) = mpsc::channel();
        let (fresh_send, fresh_receive) = mpsc::channel();
        let mut trace = Trace {
            cursors: vec![17],
            pending: Some(stale_receive),
            ..Trace::default()
        };
        // Navigating back drops the stale receiver and installs the fresh one.
        trace.cursors.pop();
        trace.pending = Some(fresh_receive);
        assert!(stale_send
            .send(Ok(Read::Page(Calls {
                items: vec![json!({"sequence": 2})],
                next: None,
            })))
            .is_err());
        assert!(fresh_send
            .send(Ok(Read::Page(Calls {
                items: vec![json!({"sequence": 42})],
                next: Some(17),
            })))
            .is_ok());
        assert!(trace.poll());
        assert_eq!(trace.page.items[0]["sequence"], 42);
    }
}
