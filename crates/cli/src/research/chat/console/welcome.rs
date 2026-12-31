use super::super::{display, field, ResearchApi, Result};
use super::{clip, paint, Console, Input, Tone};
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

pub(super) fn summary(status: &str) -> &str {
    match status.split(" · ").next().unwrap_or_default() {
        "Research complete" => "Complete",
        "Research in progress" => "Running",
        "Research is paused" => "Paused",
        "Research stopped" => "Stopped",
        "Waiting for your answer" => "Your turn",
        "Ready for your next message" => "Ready",
        status => status,
    }
}

pub(super) struct Attachment {
    number: Option<usize>,
    kind: &'static str,
    path: String,
}

pub(super) struct Welcome {
    host: String,
    directory: String,
    workspace: Option<String>,
    entry: Entry,
    project: Option<String>,
    pub materials: Vec<Attachment>,
    pub note: String,
    recent: RecentResponse,
    studies: RecentStudies,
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
            entry,
            directory: display::plain(&directory.display().to_string()),
            workspace: None,
            materials: Vec::new(),
            note: String::new(),
            project: project.map(display::plain),
            recent: Self::recent(api, scope),
            studies: Ok(Vec::new()),
        });
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self(console))
    }

    pub fn project(&mut self, api: &ResearchApi, scope: &ScopeArgs, project: Option<&str>) {
        let welcome = self.0.home.as_mut().unwrap();
        welcome.project = project.map(display::plain);
        welcome.workspace = None;
        welcome.studies = Ok(Vec::new());
        welcome.recent = Self::recent(api, scope);
        self.0.dirty = true;
    }

    fn recent(api: &ResearchApi, scope: &ScopeArgs) -> RecentResponse {
        let (send, recent) = mpsc::channel();
        let client = api.clone();
        let scope = ScopeArgs {
            user: scope.user.clone(),
            workspace: scope.workspace.clone(),
            project: scope.project.clone(),
        };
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
                            title: display::subject(s),
                            state: summary(&display::progress(s)).to_owned(),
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
                home.studies = rows;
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
    pub fn header(&self, width: usize, height: usize, input: &[char], menu: bool) -> Vec<String> {
        let mut rows = Vec::new();
        if height == 0 || width < 12 {
            return rows;
        }
        let mark = |s: &str| paint(Tone::Accent, s);
        let faint = |s: &str| paint(Tone::Muted, s);
        let name = paint(Tone::Title, clip(crate::PRODUCT, width - 2));
        let start = if self.entry == Entry::Prepare {
            "Step 0 · Spirit"
        } else {
            "Step 1 · Direct"
        };
        let title_width = 2 + crate::PRODUCT.width();
        rows.push(
            if width >= title_width + "   New study   ".width() + start.width() {
                format!("  {name}   {}   {}", faint("New study"), mark(start))
            } else if width >= title_width + 3 + start.width() {
                format!("  {name}   {}", mark(start))
            } else {
                format!("  {name}")
            },
        );
        if let Some(label) = &self.project {
            if rows.len() < height {
                rows.push(format!(
                    "  {}",
                    mark(&clip(&format!("Project  {label}"), width - 2))
                ));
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
                            faint(&format!("{label:<column$}")),
                            location(path, room)
                        ));
                    }
                }
            }
            if rows.len() < height {
                rows.push(format!(
                    "  {}  {}",
                    faint(&format!("{:<column$}", "Host")),
                    faint(&clip(&self.host, room))
                ));
            }
        }
        let room = height - rows.len();
        if room < 2 || width < 24 {
            return rows;
        }
        if !self.materials.is_empty() {
            rows.extend(self.attachments(input, width, room, menu));
        } else if input.is_empty() && !menu && self.note.is_empty() {
            rows.push(String::new());
            let studies = match &self.studies {
                Ok(studies) => studies,
                Err(reason) => {
                    let message = format!("Recent studies: {reason}");
                    rows.push(format!("  {}", clip(&message, width - 2)));
                    if room >= 3 {
                        rows.push(format!("  {}", faint("Ctrl+R to retry")));
                    }
                    return rows;
                }
            };
            if studies.is_empty() {
                for (key, hint) in [
                    ("/projects", "Choose a project"),
                    ("/project-new", "Create a project"),
                    ("/goal-file", "Edit a research brief"),
                    ("/reference", "Link shared data in place"),
                    ("/briefing", "Copy local files into the study"),
                ]
                .into_iter()
                .take(room - 1)
                {
                    rows.push(if width < 35 {
                        format!("  {}", mark(key))
                    } else {
                        format!(
                            "  {}{}",
                            mark(&format!("{key:<15}")),
                            clip(hint, width - 17)
                        )
                    });
                }
            } else if room >= 3 {
                rows.push(format!("  {}", paint(Tone::Title, "Recent studies")));
                let id_col = studies
                    .iter()
                    .map(|s| s.id.width())
                    .max()
                    .unwrap_or(0)
                    .min(14);
                let col = studies
                    .iter()
                    .map(|s| s.state.width())
                    .max()
                    .unwrap_or(0)
                    .min(width / 3);
                for study in studies.iter().take(room - 2) {
                    let mut left = width - col - 4;
                    let mut title = study.title.as_str();
                    let mut id = String::new();
                    if title.is_empty() {
                        title = &study.id;
                    } else if width >= 74 {
                        let name = clip(&study.id, id_col);
                        id = format!(
                            "{}{}  ",
                            faint(&name),
                            " ".repeat(id_col.saturating_sub(name.width()))
                        );
                        left -= id_col + 2;
                    }
                    let status = clip(&study.state, col);
                    let pad = col.saturating_sub(status.width());
                    rows.push(format!(
                        "  {id}{}{}  {}",
                        mark(&status),
                        " ".repeat(pad),
                        clip(title, left)
                    ));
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
