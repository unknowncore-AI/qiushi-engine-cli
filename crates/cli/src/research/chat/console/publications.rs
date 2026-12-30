//! Browse the files declared by committed steps without leaving Results.
use super::super::views::{FileRoot, SessionFiles};
use super::{browser::Browser, clip, display, paint, ResearchApi, Tone, Value};
use crossterm::event::{KeyCode, KeyEvent};
use std::sync::mpsc;
use std::thread;

#[derive(Default)]
pub(super) struct Publications {
    step: usize,
    selected: usize,
    pending: Option<mpsc::Receiver<Result<Value, String>>>,
    record: Value,
    notice: String,
    preview: Option<Browser>,
    current: bool,
}

impl Publications {
    pub(super) fn open(api: &ResearchApi, session: &Value) -> Self {
        let mut list = Self::default();
        list.load(
            api,
            session,
            session["steps"]
                .as_array()
                .map_or(0, |s| s.len().saturating_sub(1)),
        );
        list
    }

    fn load(&mut self, api: &ResearchApi, session: &Value, step: usize) {
        let entry = &session["steps"][step];
        let (Some(id), Some(run)) = (entry["id"].as_str(), entry["run_id"].as_str()) else {
            self.notice = "No committed steps yet.".into();
            return;
        };
        self.step = step;
        self.selected = 0;
        self.record = Value::Null;
        self.notice = format!("Reading step {}…", entry["ordinal"]);
        let api = api.clone();
        let session = session["id"].as_str().unwrap_or_default().to_owned();
        let (id, run) = (id.to_owned(), run.to_owned());
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(
                api.step_record(&session, &id, &run)
                    .map_err(|e| display::plain(&e.to_string())),
            );
        });
    }

    pub(super) fn poll(&mut self) -> bool {
        if let Some(view) = &mut self.preview {
            return view.poll();
        }
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(record)) => {
                self.record = record;
                self.notice.clear();
            }
            Ok(Err(err)) => self.notice = err,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => self.notice = "Read interrupted".into(),
        }
        self.pending = None;
        true
    }

    fn open_file(&mut self, api: &ResearchApi, session: &Value, current: bool) {
        let Some(file) = display::file_references(&self.record).nth(self.selected) else {
            return;
        };
        match SessionFiles::new(api.clone(), session, FileRoot::Session)
            .and_then(|files| Browser::publication(files, &file, current))
        {
            Ok(preview) => {
                self.current = current;
                self.preview = Some(preview);
            }
            Err(error) => self.notice = display::plain(&error.to_string()),
        }
    }

    fn snapshot(&self) -> bool {
        display::file_references(&self.record)
            .nth(self.selected)
            .is_some_and(|f| f.snapshot.is_some())
    }

    pub(super) fn key(&mut self, key: KeyEvent, api: &ResearchApi, session: &Value) -> bool {
        use KeyCode::*;
        if matches!(key.code, Backspace | Esc) {
            if self.record.is_object() && !self.notice.is_empty() {
                self.notice.clear();
                return true;
            }
            return self.preview.take().is_some();
        }
        if !key.modifiers.is_empty() {
            return true;
        }
        if self.preview.is_some() {
            match key.code {
                Char('c') if self.snapshot() => self.open_file(api, session, !self.current),
                Char('r') => self.open_file(api, session, self.current),
                _ => {
                    self.preview.as_mut().unwrap().key(key);
                }
            }
            return true;
        }
        let count = display::file_references(&self.record).count();
        let errors = self.record["outputs"]["file_errors"]
            .as_array()
            .map_or(0, Vec::len);
        let incomplete = display::incomplete_files(&self.record, count);
        let end = (count + errors + usize::from(incomplete)).saturating_sub(1);
        match key.code {
            Char('[') if self.step > 0 => self.load(api, session, self.step - 1),
            Char(']') if session["steps"][self.step + 1].is_object() => {
                self.load(api, session, self.step + 1)
            }
            Char('r') if self.pending.is_none() => self.load(api, session, self.step),
            Up => self.selected = self.selected.saturating_sub(1),
            Down => self.selected = (self.selected + 1).min(end),
            Home | PageUp => self.selected = 0,
            End | PageDown => self.selected = end,
            Enter if self.selected < count => self.open_file(api, session, false),
            Enter if count == 0 && !incomplete => {
                if let Some(previous) = display::previous_files_step(&self.record) {
                    if let Some(index) = session["steps"]
                        .as_array()
                        .and_then(|steps| steps.iter().position(|step| step["ordinal"] == previous))
                    {
                        self.load(api, session, index);
                    }
                }
            }
            _ => {}
        }
        true
    }

    pub(super) fn hint(&self) -> &'static str {
        if !self.notice.is_empty() {
            "r reload   Esc back"
        } else if self.preview.is_some() {
            if self.snapshot() {
                if self.current {
                    "c snapshot   Esc list"
                } else {
                    "c current   Esc list"
                }
            } else {
                "↑↓ scroll   Esc list"
            }
        } else if display::file_references(&self.record)
            .nth(self.selected)
            .is_some()
        {
            "Enter open   [ ] step   Esc folder"
        } else {
            "[ ] step   r reload   Esc folder"
        }
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        if !self.notice.is_empty() {
            return wrapped(&self.notice, width, height);
        }
        let number = &self.record["ordinal"];
        let version = if self.preview.is_none() {
            "Published files"
        } else if !self.current && self.snapshot() {
            "Snapshot"
        } else {
            "Current file"
        };
        let mut rows = vec![paint(
            Tone::Title,
            clip(&format!("Step {number} · {version}"), width),
        )];
        if let Some(preview) = &mut self.preview {
            rows.extend(preview.rows(width, height.saturating_sub(1)));
            return rows;
        }
        let mut items: Vec<_> = display::file_references(&self.record)
            .enumerate()
            .map(|(i, f)| {
                let mode = if f.snapshot.is_some() {
                    "snapshot"
                } else {
                    "current"
                };
                (Tone::Normal, format!("{} {mode}  {}", i + 1, f.path))
            })
            .collect();
        if display::incomplete_files(&self.record, items.len()) {
            items.push((
                Tone::Star,
                "Some file references are incomplete and could not be listed.".into(),
            ));
        } else if items.is_empty() {
            if let Some(previous) = display::previous_files_step(&self.record) {
                rows.push(paint(
                    Tone::Accent,
                    clip(&format!("Enter  Files from step {previous}"), width),
                ));
            } else if display::chat_file_errors(&self.record).next().is_none() {
                rows.push("No files listed.".into());
            }
        }
        items.extend(display::chat_file_errors(&self.record).map(|err| (Tone::Star, err)));
        let room = height.saturating_sub(rows.len());
        let first = self
            .selected
            .saturating_sub(room / 2)
            .min(items.len().saturating_sub(room));
        for (i, (tone, text)) in items.into_iter().enumerate().skip(first).take(room) {
            let selected = i == self.selected;
            let marker = if selected { "› " } else { "  " };
            let plain = display::plain(&text);
            if selected {
                rows.extend(
                    wrapped(
                        &plain,
                        width.saturating_sub(2),
                        height.saturating_sub(rows.len()),
                    )
                    .into_iter()
                    .enumerate()
                    .map(|(j, line)| {
                        let prefix = if j == 0 { marker } else { "  " };
                        paint(Tone::Selected, format!("{prefix}{line}"))
                    }),
                );
            } else {
                rows.push(paint(tone, clip(&format!("{marker}{plain}"), width)));
            }
        }
        rows
    }
}

fn wrapped(text: &str, width: usize, height: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut view = super::View::default();
    view.layout(&chars, 0, width.max(1), height.max(1));
    view.rows
        .into_iter()
        .take(height)
        .map(|r| chars[r].iter().collect())
        .collect()
}

#[test]
fn a_broken_reference_does_not_look_like_an_empty_step() {
    let mut list = Publications {
        record: serde_json::json!({
            "ordinal":3,
            "trace":{"previous_files_step":1},
            "outputs":{"files":[{"mode":"snapshot","path":"current.csv"}]},
        }),
        ..Default::default()
    };
    let view = list.rows(38, 7).join(" ");
    assert!(view.contains("incomplete"));
    assert!(!view.contains("current.csv") && !view.contains("Files from step"));
    list.record["outputs"] = Value::Null;
    assert!(list.rows(38, 7).join(" ").contains("Files from step 1"));
}
