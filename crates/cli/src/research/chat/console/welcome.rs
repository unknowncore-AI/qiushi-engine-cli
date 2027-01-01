use super::super::{display, field, ResearchApi, Result};
use super::{clip, paint, projects, Console, Input, Tone};
use crate::research::{scope::ScopeArgs, Entry};
use crossterm::{execute, terminal::EnterAlternateScreen};
use std::{env, io, sync::mpsc, thread};
use unicode_width::UnicodeWidthStr;

pub(in crate::research) struct Home(Console);

type RecentStudies = std::result::Result<Vec<Recent>, String>;

type RecentResponse = mpsc::Receiver<(Option<String>, RecentStudies)>;

struct Recent {
    id: String,
    title: String,
    state: String,
}

pub(super) use projects::summary;

pub(super) struct Attachment {
    number: Option<usize>,
    kind: &'static str,
    path: String,
}

pub(super) struct Welcome {
    host: String,
    shared: bool,
    directory: String,
    workspace: Option<String>,
    entry: Entry,
    project: Option<String>,
    pub materials: Vec<Attachment>,
    pub note: String,
    recent: RecentResponse,
    studies: Option<RecentStudies>,
}

impl Home {
    pub fn open(
        api: &ResearchApi,
        scope: &ScopeArgs,
        project: Option<&str>,
        entry: Entry,
    ) -> Result<Self> {
        let mut console = Console::open()?;
        let directory = env::current_dir()?;
        let directory = env::var_os("HOME")
            .and_then(|home| {
                directory
                    .strip_prefix(home)
                    .ok()
                    .map(|tail| std::path::Path::new("~").join(tail))
            })
            .unwrap_or(directory);
        let mut host = api.base.origin().ascii_serialization();
        if let Some(project) = &api.shared {
            host.push_str(&format!("  ·  {}/{}", project.owner, project.project));
        }
        console.home = Some(Welcome {
            host,
            shared: api.shared.is_some(),
            directory: display::plain(&directory.display().to_string()),
            entry,
            workspace: None,
            materials: Vec::new(),
            note: String::new(),
            project: project.map(display::plain),
            recent: Self::recent(api, scope),
            studies: None,
        });
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self(console))
    }

    pub fn project(&mut self, api: &ResearchApi, scope: &ScopeArgs, project: Option<&str>) {
        let welcome = self.0.home.as_mut().unwrap();
        welcome.project = project.map(display::plain);
        welcome.workspace = None;
        welcome.studies = None;
        welcome.recent = Self::recent(api, scope);
        self.0.dirty = true;
    }

    fn recent(api: &ResearchApi, scope: &ScopeArgs) -> RecentResponse {
        let (send, recent) = mpsc::channel();
        let client = api.clone();
        let scope = scope.clone();
        thread::spawn(move || {
            let query = [
                ("life", "active".into()),
                ("archive", "active".into()),
                ("page", "1".into()),
                ("limit", "3".into()),
            ];
            let mut workspace = None;
            let rows = scope
                .query_with_workspace(&client)
                .and_then(|(mut params, root)| {
                    workspace = root.as_deref().map(display::plain);
                    params.extend(query);
                    client.request(&["sessions"], &params, None)
                })
                .map_err(|error| error.to_string())
                .and_then(|page| {
                    let items = page
                        .as_array()
                        .or_else(|| page["items"].as_array())
                        .ok_or("Invalid session list")?;
                    Ok(items
                        .iter()
                        .take(3)
                        .map(|s| Recent {
                            id: field(s, "id").into(),
                            title: display::study_title(s),
                            state: display::progress(s),
                        })
                        .collect())
                });
            let _ = send.send((workspace, rows));
        });
        recent
    }

    pub fn note(&mut self, text: &str) {
        self.0.home.as_mut().unwrap().note = display::plain(text);
        self.0.dirty = true;
    }

    pub fn materials(
        &mut self,
        rows: impl Iterator<Item = (Option<usize>, (&'static str, String))>,
    ) {
        self.0.home.as_mut().unwrap().materials = rows
            .map(|(number, (kind, path))| Attachment { number, kind, path })
            .collect();
        self.0.dirty = true;
    }

    pub fn draft(&mut self, text: Vec<char>, cursor: usize) {
        self.0.text = text;
        self.0.cursor = cursor;
        self.0.menu.hidden = true;
        self.0.dirty = true;
    }

    pub fn take_draft(&mut self) -> (Vec<char>, usize) {
        (std::mem::take(&mut self.0.text), self.0.cursor)
    }

    pub fn read(&mut self) -> Result<Option<String>> {
        loop {
            let home = self.0.home.as_mut().unwrap();
            if let Ok((workspace, rows)) = home.recent.try_recv() {
                home.workspace = workspace;
                home.studies = Some(rows);
                self.0.dirty = true;
            }
            match self.0.read(" › ")? {
                Input::Waiting => (),
                Input::Exit => return Ok(None),
                Input::Line(line) => return Ok(Some(line)),
            }
        }
    }
}

fn location(text: &str, width: usize) -> String {
    if text.width() > width && width > 2 {
        let path = text.trim_end_matches(['/', '\\']);
        if let Some(separator) = path.rfind(['/', '\\']) {
            let (prefix, tail) = path.split_at(separator);
            let tail = clip(tail, width - 1);
            return format!("{}{tail}", clip(prefix, width - tail.width()));
        }
    }
    clip(text, width)
}

impl Welcome {
    pub fn hint(&self, width: usize, input: &[char], saved: bool) -> String {
        if saved {
            return "Esc back to draft".into();
        }
        let mut keys = Vec::new();
        let count;
        if !self.materials.is_empty() {
            count = format!("{} attached", self.materials.len());
            keys.push(count.as_str());
        }
        if input.is_empty() {
            match &self.studies {
                Some(Err(_)) => keys.push("Ctrl+R retry"),
                Some(Ok(rows)) if rows.is_empty() => (),
                _ => keys.push("Ctrl+R resume"),
            }
            if !self.shared {
                keys.push("Ctrl+G projects");
            }
            keys.push(if width < 42 { "/ menu" } else { "/ commands" });
            keys.push("Ctrl+C exit");
        } else if input.first() != Some(&'/') {
            keys.extend([
                "Enter new study",
                "Alt+Enter newline",
                "Ctrl+O commands",
                "Ctrl+R resume",
            ]);
            if !self.shared {
                keys.push("Ctrl+G projects");
            }
        } else {
            keys.push("Enter submit");
        }
        projects::hints(width, &keys)
    }

    pub fn header(&self, width: usize, height: usize, input: &[char], menu: bool) -> Vec<String> {
        if height == 0 || width < 12 {
            return Vec::new();
        }
        let w = width - 2;
        let muted = |s: &str| paint(Tone::Muted, s);
        let start = if self.entry == Entry::Prepare {
            "Step 0 · Spirit"
        } else {
            "Step 1 · Direct"
        };
        let name = if width >= crate::PRODUCT.width() + crate::PRODUCT_MARK.width() {
            crate::PRODUCT
        } else {
            crate::PRODUCT
                .split_whitespace()
                .next()
                .unwrap_or(crate::PRODUCT)
        };
        let product = format!("{}{name}", crate::PRODUCT_MARK);
        let mut remaining = width - product.width();
        let mut title = paint(Tone::Brand, product);
        if remaining > start.width() {
            let gap = (remaining - start.width()).min(3);
            title.push_str(&" ".repeat(gap));
            title.push_str(&paint(Tone::Accent, start));
            remaining -= start.width() + gap;
        }
        let indent = remaining.min(2);
        let mut rows = vec![" ".repeat(indent) + &title];
        remaining -= indent;
        if let Some(label) = &self.project {
            if label.width() + 5 <= remaining {
                rows[0].push_str(&format!(
                    "  {}  {}",
                    muted("·"),
                    paint(Tone::Title, clip(label, remaining - 5))
                ));
            } else if height > 1 {
                rows.push(format!("  {}  {}", muted("Project"), clip(label, w - 9)));
            }
        }
        if width >= 24 {
            let column = if self.workspace.is_some() { 9 } else { 6 };
            let room = width - column - 4;
            for (label, path) in [
                ("Workspace", self.workspace.as_deref()),
                ("Launch", Some(self.directory.as_str())),
            ] {
                if let Some(path) = path {
                    if rows.len() < height {
                        rows.push(format!(
                            "  {}  {}",
                            muted(&format!("{label:<column$}")),
                            location(path, room)
                        ));
                    }
                }
            }
            if rows.len() < height {
                rows.push(format!(
                    "  {}  {}",
                    muted(&format!("{:<column$}", "Host")),
                    muted(&clip(&self.host, room))
                ));
            }
        }
        let room = height - rows.len();
        if room == 0 || width < 20 {
            return rows;
        }
        if !self.materials.is_empty() {
            rows.extend(self.attachments(input, width, room, menu));
        } else if input.is_empty() && !menu && self.note.is_empty() {
            if room >= 5 {
                rows.push(String::new());
            }
            match &self.studies {
                None => rows.push(format!("  {}", muted("Loading studies…"))),
                Some(Err(reason)) => {
                    rows.push(format!("  {}", paint(Tone::Star, "List unavailable")));
                    if rows.len() < height {
                        rows.push(format!("  {}", clip(reason, w)));
                    }
                }
                Some(Ok(studies)) if studies.is_empty() => {
                    rows.push(format!("  {}", paint(Tone::Title, "No studies yet")));
                    for (key, hint) in [
                        ("/goal-file", "Load a brief"),
                        ("/reference", "Link existing data"),
                        ("/briefing", "Copy files into the study"),
                    ]
                    .into_iter()
                    .take(height - rows.len())
                    {
                        if 12 + hint.len() <= w {
                            rows.push(format!(
                                "  {}  {hint}",
                                paint(Tone::Accent, format!("{key:<10}"))
                            ));
                        }
                    }
                }
                Some(Ok(studies)) => {
                    if room > studies.len() {
                        rows.push(format!("  {}", paint(Tone::Title, "Recent studies")));
                    }
                    for study in studies.iter().take(height - rows.len()) {
                        rows.push(format!(
                            "  {}",
                            projects::study_row(
                                &study.id,
                                &study.title,
                                &study.state,
                                w.min(100),
                                false,
                            )
                        ));
                    }
                }
            }
        }
        rows
    }

    fn attachments(&self, input: &[char], width: usize, room: usize, menu: bool) -> Vec<String> {
        let mut rows = vec![String::new()];
        let total = self.materials.len();
        if room >= 4 {
            let count = (room - 2).min(total);
            let hint = if count < total {
                format!("  {count} of {total}")
            } else if !menu && self.materials.last().is_some_and(|m| m.number.is_some()) {
                "  /remove N".into()
            } else {
                String::new()
            };
            rows.push(format!(
                "  {}{}",
                paint(Tone::Title, "Materials"),
                paint(Tone::Muted, clip(&hint, width - 11))
            ));
        }
        let count = room - rows.len();
        let mut start = total.saturating_sub(count);
        if let ['/', 'r', 'e', 'm', 'o', 'v', 'e', ' ', number @ ..] = input {
            if let Ok(n) = number.iter().collect::<String>().trim().parse::<usize>() {
                if let Some(i) = self.materials.iter().position(|m| m.number == Some(n)) {
                    start = start.min(i);
                }
            }
        }
        let visible = &self.materials[start..(start + count).min(total)];
        for item in visible {
            let tag = item.number.map_or_else(|| "·".into(), |n| n.to_string());
            let label = format!("{tag:>2}  {:<7}", item.kind);
            let col = label.len().min(width / 2);
            rows.push(format!(
                " {}  {}",
                paint(Tone::Accent, clip(&label, col)),
                location(&item.path, width - col - 3)
            ));
        }
        rows
    }

    pub fn notes(&self, width: usize, height: usize) -> Vec<String> {
        self.note
            .lines()
            .take(height)
            .map(|s| format!("  {}", clip(s, width.saturating_sub(2))))
            .collect()
    }
}

#[test]
fn recent_studies_require_a_reply_before_showing_an_empty_state() {
    let mut welcome = Welcome {
        host: "localhost".into(),
        shared: false,
        directory: "~".into(),
        workspace: Some("/work".into()),
        entry: Entry::Prepare,
        project: None,
        materials: vec![],
        note: String::new(),
        recent: mpsc::channel().1,
        studies: None,
    };
    let page = |home: &Welcome| home.header(41, 7, &[], false).join("\n");
    let loading = page(&welcome);
    let title = |width| welcome.header(width, 7, &[], false).remove(0);
    assert!(title(12).contains(&format!(
        "{}{}",
        crate::PRODUCT_MARK,
        crate::PRODUCT.split_whitespace().next().unwrap()
    )));
    assert!(title(20).contains(&format!("{}{}", crate::PRODUCT_MARK, crate::PRODUCT)));
    assert!(title(37).contains("Step 0 · Spirit"));
    for label in [
        "Step 0 · Spirit",
        "Workspace",
        "/work",
        "Launch",
        "Host",
        "Loading",
    ] {
        assert!(loading.contains(label), "{loading}");
    }
    welcome.entry = Entry::Direct;
    assert!(page(&welcome).contains("Step 1 · Direct"));
    welcome.studies = Some(Err("HTTP 503".into()));
    assert!(page(&welcome).contains("HTTP 503"));
    assert!(welcome.hint(39, &[], false).contains("Ctrl+R retry"));
    welcome.studies = Some(Ok(vec![]));
    assert!(page(&welcome).contains("No studies yet"));
    assert!(!welcome.hint(39, &[], false).contains("resume"));
}

#[test]
fn narrow_paths_keep_the_source_file_name_with_its_native_separator() {
    for path in [
        r"D:\measurements\2026\光谱.csv",
        "/srv/measurements/2026/光谱.csv",
    ] {
        let tail = location(path, 16);
        assert!(tail.width() <= 16);
        assert!(tail.ends_with(&path[path.len() - "光谱.csv".len() - 1..]));
    }
}
