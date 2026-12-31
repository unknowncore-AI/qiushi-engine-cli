//! Inspect one saved call without scrolling the conversation or losing the draft.
use super::super::{
    field,
    views::{self, Calls},
    ResearchApi,
};
use super::{clip, display, paint, Tone, View};
use crossterm::event::KeyCode;
use std::{sync::mpsc, thread};

enum Read {
    Page(Calls),
    Detail(views::CallDetail),
}

#[derive(Default)]
pub(super) struct Trace {
    page: Calls,
    // The first page has no cursor. Save only the cursors of older pages.
    cursors: Vec<u64>,
    selected: usize,
    height: usize,
    detail: Option<Detail>,
    pending: Option<mpsc::Receiver<Result<Read, String>>>,
    error: Option<String>,
}

#[derive(Default)]
struct Detail {
    text: Vec<char>,
    view: View,
    width: usize,
    top: usize,
    offset: u64,
    next: Option<u64>,
    previous: Vec<u64>,
}

impl Trace {
    pub(super) fn open(api: &ResearchApi, id: &str) -> Self {
        let mut trace = Self::default();
        trace.load(api, id);
        trace
    }

    fn load(&mut self, api: &ResearchApi, id: &str) {
        let api = api.clone();
        let session = id.to_owned();
        let before = self.cursors.last().copied();
        let item = self
            .detail
            .as_ref()
            .and_then(|_| self.page.items.get(self.selected).cloned());
        let offset = self.detail.as_ref().map_or(0, |detail| detail.offset);
        if self.detail.is_some() && item.is_none() {
            self.detail = None;
        }
        let (send, receive) = mpsc::channel();
        self.error = None;
        self.pending = Some(receive);
        thread::spawn(move || {
            let result = match item {
                Some(call) => {
                    views::call_detail_page(&api, &session, &call, offset).map(Read::Detail)
                }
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
            Ok(Ok(Read::Detail(page))) => {
                let detail = self.detail.get_or_insert_with(Detail::default);
                detail.text = display::plain(&page.text)
                        .replace('\t', "    ")
                        .chars()
                        .collect();
                detail.offset = page.offset;
                detail.next = page.next;
                detail.view = View::default();
                detail.width = 0;
                detail.top = 0;
            }
        }
        self.pending = None;
        true
    }

    pub(super) fn key(&mut self, key: KeyCode, api: &ResearchApi, id: &str) -> bool {
        use KeyCode::*;
        if matches!(key, Esc | Backspace) {
            // Dropping the receiver also discards any late response.
            self.pending = None;
            self.error = None;
            return self.detail.take().is_some();
        }
        if key == Char('r') {
            self.load(api, id);
            return true;
        }
        let can_go_back = key == Left && self.detail.is_none() && !self.cursors.is_empty();
        if !can_go_back && (self.pending.is_some() || self.error.is_some()) {
            return true;
        }
        let stride = self.height.saturating_sub(1).max(1);
        let page_turn = if let Some(detail) = &mut self.detail {
            let last = detail.view.rows.len().saturating_sub(self.height);
            if matches!(key, PageDown | Down)
                && detail.top >= last
                && detail.next.is_some()
            {
                let offset = detail.next.expect("checked above");
                detail.previous.push(detail.offset);
                detail.offset = offset;
                Some(())
            } else if matches!(key, PageUp | Up)
                && detail.top == 0
                && detail.previous.last().is_some()
            {
                let offset = detail.previous.pop().expect("checked above");
                detail.offset = offset;
                Some(())
            } else {
                None
            }
        } else {
            None
        };
        if page_turn.is_some() {
            self.load(api, id);
            return true;
        }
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
            Enter if self.detail.is_none() && !self.page.items.is_empty() => {
                self.detail = Some(Detail::default());
                self.load(api, id);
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
                self.load(api, id);
            }
            _ => {}
        }
        true
    }

    pub(super) fn hint(&self, width: usize) -> &'static str {
        match (self.detail.is_some(), width >= 66) {
            (true, true) => "↑↓ scroll   PgUp PgDn jump   r refresh   Esc calls   F6 close",
            (true, false) => "Esc calls   ↑↓ scroll   r refresh",
            (false, true) => {
                "↑↓ select   Enter inspect   ← newer   → older   r refresh   Esc close"
            }
            (false, false) => "Enter read   Esc back   ← → pages   r refresh",
        }
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        self.height = height.saturating_sub(1).max(1);
        if self.pending.is_some() {
            return vec![paint(Tone::Muted, clip("Loading saved calls…", width))];
        }
        if let Some(e) = &self.error {
            return vec![paint(Tone::Star, clip(&format!("r retry · {e}"), width))];
        }
        if let Some(d) = &mut self.detail {
            if d.width != width {
                let anchor = d.view.rows.get(d.top).map_or(0, |r| r.start);
                d.view.layout(&d.text, anchor, width, self.height);
                d.top = d.view.row;
                d.width = width;
            }
            d.top = d.top.min(d.view.rows.len().saturating_sub(self.height));
            let mut rows = vec![paint(
                Tone::Muted,
                clip(
                    &format!(
                        "Call details   {}–{} / {}",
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
        let page = self.cursors.len() + 1;
        let more = if self.page.next.is_some() {
            "   → older"
        } else {
            ""
        };
        let mut rows = vec![paint(
            Tone::Title,
            clip(
                &format!(
                    "Saved calls   Page {page}   {} / {len}{more}",
                    (self.selected + 1).min(len)
                ),
                width,
            ),
        )];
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
            let failed = item["is_error"] == true || field(item, "status") == "failed";
            let (prefix, tone) = match (i == self.selected, failed) {
                (true, true) => ("› ! ", Tone::Selected),
                (true, false) => ("›   ", Tone::Selected),
                (false, true) => ("  ! ", Tone::Star),
                (false, false) => ("    ", Tone::Normal),
            };
            rows.push(paint(
                tone,
                clip(&format!("{prefix}{}", views::call_row(item)), width),
            ));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
