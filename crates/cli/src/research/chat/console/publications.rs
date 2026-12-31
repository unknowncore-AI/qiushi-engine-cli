use super::super::views::{FileRoot, SessionFiles};
use super::browser::{fit_name, shorten_path, Browser};
use super::{clip, display, paint, ResearchApi, Tone, Value};
use crossterm::event::{KeyCode, KeyEvent};
use std::sync::mpsc;
use std::thread;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Publications {
    step: usize,
    selected: usize,
    page_size: usize,
    pending: Option<mpsc::Receiver<Result<Value, String>>>,
    record: Value,
    notice: String,
    preview: Option<Browser>,
    alternate: Option<Browser>,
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
        if let Some(mut other) = self.alternate.take() {
            if current {
                other.reopen_current();
            }
            self.alternate = self.preview.replace(other);
            self.current = current;
            return;
        }
        let files = || SessionFiles::new(api.clone(), session, FileRoot::Session);
        let (result, current) =
            if let Some(file) = display::file_references(&self.record).nth(self.selected) {
                let preview = files().and_then(|files| {
                    Browser::publication(files, &file, current, self.preview.as_ref())
                });
                (preview, current || file.snapshot.is_none())
            } else if let Some(path) = self
                .missing_path(display::file_references(&self.record).count())
                .filter(|_| current)
            {
                (
                    files().and_then(|files| Browser::current_file(files, path)),
                    true,
                )
            } else {
                return;
            };
        match result {
            Ok(preview) => {
                self.notice.clear();
                self.current = current;
                self.alternate = self.preview.replace(preview).filter(Browser::paged);
            }
            Err(error) => self.notice = display::plain(&error.to_string()),
        }
    }

    fn snapshot(&self) -> bool {
        display::file_references(&self.record)
            .nth(self.selected)
            .is_some_and(|f| f.snapshot.is_some())
    }

    fn missing_path(&self, listed: usize) -> Option<&str> {
        let error = &self.record["outputs"]["file_errors"][self.selected.checked_sub(listed)?];
        if error["code"] != "missing" {
            return None;
        }
        error["path"].as_str().filter(|p| !p.is_empty())
    }

    pub(super) fn key(&mut self, key: KeyEvent, api: &ResearchApi, session: &Value) -> bool {
        use KeyCode::*;
        if matches!(key.code, Backspace | Esc) {
            if self.record.is_object() && !self.notice.is_empty() {
                self.notice.clear();
                return true;
            }
            self.alternate = None;
            return self.preview.take().is_some();
        }
        if !key.modifiers.is_empty() {
            return true;
        }
        if self.preview.is_some() {
            match key.code {
                Char('c') if self.snapshot() => self.open_file(api, session, !self.current),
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
            Home => self.selected = 0,
            End => self.selected = end,
            PageUp => self.selected = self.selected.saturating_sub(self.page_size.max(1)),
            PageDown => self.selected = (self.selected + self.page_size.max(1)).min(end),
            Char('c') if self.selected >= count => self.open_file(api, session, true),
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
        } else {
            let listed = display::file_references(&self.record).count();
            if self.selected < listed {
                "Enter open   [ ] step   Esc folder"
            } else if self.missing_path(listed).is_some() {
                "c current   [ ] step   Esc folder"
            } else {
                "[ ] step   r reload   Esc folder"
            }
        }
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        if !self.notice.is_empty() {
            return wrapped(&self.notice, width, height);
        }
        let number = &self.record["ordinal"];
        if let Some(preview) = &mut self.preview {
            let version = if !self.current {
                "Snapshot"
            } else if display::file_references(&self.record)
                .nth(self.selected)
                .is_none()
            {
                "Current file · no snapshot"
            } else {
                "Current file"
            };
            let mut rows = vec![paint(
                Tone::Title,
                clip(&format!("Step {number} · {version}"), width),
            )];
            rows.extend(preview.rows(width, height.saturating_sub(1)));
            return rows;
        }
        let files: Vec<_> = display::file_references(&self.record).collect();
        let mut errors: Vec<_> = display::chat_file_errors(&self.record).collect();
        let heading = if errors.is_empty() {
            format!("Step {number} · Published files")
        } else {
            format!(
                "Step {number} · {} listed · {} unavailable",
                files.len(),
                errors.len()
            )
        };
        let mut rows = vec![paint(Tone::Title, clip(&heading, width))];
        if display::incomplete_files(&self.record, files.len()) {
            errors.push("Some file references are incomplete.".into());
        } else if files.is_empty() {
            if let Some(previous) = display::previous_files_step(&self.record) {
                rows.push(paint(
                    Tone::Accent,
                    clip(&format!("Enter  Files from step {previous}"), width),
                ));
            } else if errors.is_empty() {
                rows.push(clip("No files listed.", width));
            }
        }
        let room = height.saturating_sub(rows.len());
        let count = files.len() + errors.len();
        if room == 0 || count == 0 {
            rows.truncate(height);
            return rows;
        }
        let digits = files.len().to_string().len();
        let inner = width.saturating_sub(2);
        let path_width = inner.saturating_sub(digits + 10);
        let needs_detail = files.iter().any(|file| file.path.width() > path_width)
            || errors.iter().any(|error| error.width() > inner);
        let detail = if needs_detail {
            (room / 3)
                .min(3)
                .max(room.saturating_sub(count))
                .min(room - 1)
        } else {
            0
        };
        self.page_size = room - detail;
        let first = self
            .selected
            .saturating_sub(self.page_size / 2)
            .min(count.saturating_sub(self.page_size));
        let mut focus = None;
        for i in first..(first + self.page_size).min(count) {
            let selected = i == self.selected;
            let marker = if selected { "› " } else { "  " };
            let (tone, text) = if let Some(file) = files.get(i) {
                let mode = if file.snapshot.is_some() {
                    "snapshot"
                } else {
                    "current"
                };
                if selected && file.path.width() > path_width {
                    let path = display::plain(file.path).replace(['\t', '\n'], " ");
                    focus = Some(match path.rsplit_once('/') {
                        Some((dir, name))
                            if detail > 1 && path.width() > inner && dir.width() < inner =>
                        {
                            format!("{dir}/\n{name}")
                        }
                        _ => path,
                    });
                }
                let path = shorten_path(file.path, path_width);
                (
                    if selected { Tone::Title } else { Tone::Normal },
                    format!("{:>digits$} {mode:<8} {path}", i + 1),
                )
            } else {
                let reason = errors[i - files.len()].replace(['\t', '\n'], " ");
                if selected && reason.width() > inner {
                    focus = Some(reason.clone());
                }
                (Tone::Star, fit_name(&reason, inner))
            };
            rows.push(paint(tone, clip(&format!("{marker}{text}"), width)));
        }
        if let Some(text) = focus.filter(|_| detail > 0) {
            let mut lines = wrapped(&text, inner, text.len());
            if lines.len() > detail {
                let tail = lines.split_off(detail - 1).concat();
                lines.push(fit_name(&tail, inner));
            }
            rows.extend(
                lines
                    .into_iter()
                    .map(|line| paint(Tone::Muted, clip(&format!("  {line}"), width))),
            );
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
fn a_mixed_list_pages_by_visible_files_and_shows_the_full_last_error() {
    let files: Vec<_> = (1..=23)
        .map(|i| {
            let prefix = if i % 2 == 0 {
                "光谱重复读数原始材料".repeat(6)
            } else {
                String::new()
            };
            serde_json::json!({"mode":"current","path":format!("Sessions/S1/{prefix}-{i:02}.csv")})
        })
        .collect();
    let mut list = Publications {
        record: serde_json::json!({
            "ordinal":1,
            "outputs":{"files":files, "file_errors":[{"code":"missing", "path":"Sessions/S1/缺失记录.csv"}]},
        }),
        ..Default::default()
    };
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let first = list.rows(37, 8);
    assert!(first.join("").contains("02.csv"));
    let jump = list.page_size;
    for page in 1..=3 {
        list.key(KeyCode::PageDown.into(), &api, &Value::Null);
        let visible = list.rows(37, 8);
        assert_eq!(list.selected, jump * page);
        assert_eq!(list.page_size, jump);
        assert!(visible.len() <= 8);
    }
    for _ in 0..3 {
        list.key(KeyCode::PageUp.into(), &api, &Value::Null);
        list.rows(37, 8);
    }
    assert_eq!(list.rows(37, 8), first);
    list.key(KeyCode::End.into(), &api, &Value::Null);
    let last = list.rows(37, 8);
    assert!(
        last.len() <= 8 && last.join("").contains("缺失记录.csv"),
        "{last:?}"
    );
}

#[test]
fn a_missing_snapshot_opens_only_its_declared_working_file_on_request() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://127.0.0.1:0/".parse().unwrap(),
    );
    let session = serde_json::json!({"id":"S1", "session_directory":r"Sessions\S1"});
    let mut list = Publications {
        record: serde_json::json!({
            "ordinal":1,
            "outputs":{"file_errors":[
                {"code":"missing", "path":"Sessions/S1/workspace/实测.csv"},
                {"code":"not_file", "path":"Sessions/S1/workspace"},
                {"code":"missing", "path":"Sessions/S10/workspace/实测.csv"}
            ]}
        }),
        ..Default::default()
    };
    assert!(list.hint().contains("c current"));
    list.key(KeyCode::Enter.into(), &api, &session);
    assert!(list.preview.is_none());
    list.key(KeyCode::Char('c').into(), &api, &session);
    assert!(list
        .rows(38, 7)
        .join("")
        .contains("Current file · no snapshot"));
    list.key(KeyCode::Esc.into(), &api, &session);
    assert!(list.rows(38, 7).join("").contains("Missing from snapshot"));
    list.key(KeyCode::Down.into(), &api, &session);
    assert!(!list.hint().contains("c current"));
    list.key(KeyCode::Char('c').into(), &api, &session);
    assert!(list.preview.is_none());
    list.key(KeyCode::Down.into(), &api, &session);
    list.key(KeyCode::Char('c').into(), &api, &session);
    assert!(list.preview.is_none() && list.notice.contains("outside this session"));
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
