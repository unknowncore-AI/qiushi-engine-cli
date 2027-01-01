//! Selection stays on the current Host, account and workspace.
use super::{clip, display, paint, ResearchApi, Result, Tone};
use crate::research::scope::ScopeArgs;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Debug)]
pub(in crate::research) struct Item {
    pub(in crate::research) id: String,
    pub(in crate::research) label: String,
    pub(in crate::research) status: String,
}

impl Item {
    pub(super) fn matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || self.label.to_lowercase().contains(needle)
            || self.id.to_lowercase().contains(needle)
            || self.status.to_lowercase().contains(needle)
            || summary(&self.status).to_lowercase().contains(needle)
    }

    fn from_row(row: &Value, study: bool) -> Result<Self> {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Missing record ID")?;
        let (mut label, status) = if study {
            (display::study_title(row), display::progress(row))
        } else {
            (display::subject(row), String::new())
        };
        if !study && label.is_empty() {
            label = display::plain(id);
        }
        Ok(Self {
            id: id.to_owned(),
            label,
            status,
        })
    }
}

pub(in crate::research) fn summary(status: &str) -> &str {
    match status.split(" · ").next().unwrap_or_default() {
        "Research loop ended" => "Loop ended",
        "Research in progress" => "Running",
        "Research is paused" => "Paused",
        "Research stopped" => "Stopped",
        "Waiting for your answer" => "Your turn",
        "Ready for your next message" => "Ready",
        status => status,
    }
}

pub(in crate::research) fn hints(width: usize, actions: &[&str]) -> String {
    let mut line = String::new();
    for action in actions {
        let gap = if line.is_empty() { "" } else { "  " };
        if line.width() + gap.len() + action.width() <= width {
            line.push_str(gap);
            line.push_str(action);
        }
    }
    line
}

// Dates, sample names and revision numbers often distinguish otherwise identical titles.
pub(in crate::research) fn abbreviated(text: &str, width: usize) -> String {
    if width < 8 || text.width() <= width {
        return clip(text, width);
    }
    let mut tail = 0;
    let mut start = text.len();
    for (offset, ch) in text.char_indices().rev() {
        let next = tail + ch.width().unwrap_or(0);
        if next > width / 3 {
            break;
        }
        start = offset;
        tail = next;
    }
    clip(text, width - tail) + &clip(&text[start..], tail)
}

// Keep IDs and outcomes in the same columns across session lists.
pub(in crate::research) fn study_row(
    id: &str,
    title: &str,
    status: &str,
    width: usize,
    focused: bool,
) -> String {
    let (label, tone) = match summary(status) {
        "Research needs attention" | "Research delivery needs attention" => (
            if width >= 52 {
                "Needs attention"
            } else {
                "Attention"
            },
            Tone::Star,
        ),
        "Research budget reached" => (
            if width >= 52 {
                "Budget reached"
            } else {
                "Budget"
            },
            Tone::Star,
        ),
        "Unknown status" => ("Unknown", Tone::Muted),
        "Your turn" => ("Your turn", Tone::Star),
        "Running" => ("Running", Tone::Accent),
        "Waiting for tool result" => ("Tool wait", Tone::Muted),
        "Waiting for the model" => ("Model", Tone::Muted),
        "Waiting for handoff" => ("Handoff", Tone::Muted),
        "Preparing research" => ("Preparing", Tone::Muted),
        label => (label, Tone::Muted),
    };
    let column = if width >= 52 { 15 } else { 9 };
    let column = column.min(width / 2);
    let mut left = width.saturating_sub(column + 2);
    let mut row = String::new();
    if width >= 34 && !title.is_empty() {
        let name = abbreviated(id, 8);
        row.push_str(&paint(Tone::Muted, &name));
        row.push_str(&" ".repeat(10 - name.width()));
        left -= 10;
    }
    let name = abbreviated(if title.is_empty() { id } else { title }, left);
    row.push_str(&paint(
        if focused { Tone::Title } else { Tone::Normal },
        &name,
    ));
    if width >= 4 {
        row.push_str(&" ".repeat(left + 2 - name.width()));
        row.push_str(&paint(tone, clip(label, column)));
    }
    row
}

fn collect(
    api: &ResearchApi,
    path: &str,
    mut query: Vec<(&'static str, String)>,
    cursor: &'static str,
    next: &str,
) -> Result<Vec<Item>> {
    query.extend([("life", "active".into()), ("limit", "100".into())]);
    let mut items = Vec::new();
    let studies = path == "sessions";
    let mut counts = HashMap::new();
    let mut seen = HashSet::new();
    loop {
        let page = api.request(&[path], &query, None)?;
        let rows = page
            .as_array()
            .or_else(|| page["items"].as_array())
            .ok_or("Missing list")?;
        for row in rows {
            let item = Item::from_row(row, studies)?;
            if !studies {
                *counts.entry(item.label.clone()).or_insert(0) += 1;
            }
            items.push(item);
        }
        let Some(token) = page[next].as_str().filter(|s| !s.is_empty()) else {
            break;
        };
        if !seen.insert(token.to_owned()) {
            return Err(format!("Repeated page while reading {path}").into());
        }
        query.retain(|(key, _)| *key != cursor);
        query.push((cursor, token.to_owned()));
    }
    // Session rows have an ID column. Only duplicate project names need a prefix.
    if !studies {
        for item in &mut items {
            if counts[&item.label] > 1 {
                item.label = format!("{}  {}", display::plain(&item.id), item.label);
            }
        }
    }
    Ok(items)
}

pub(in crate::research) fn projects(api: &ResearchApi, scope: &ScopeArgs) -> Result<Vec<Item>> {
    if let Some(route) = &api.shared {
        let row = api.request(&["projects", &route.project], &[], None)?;
        return Ok(vec![Item::from_row(&row, false)?]);
    }
    let mut query = scope.query(api)?;
    query.retain(|(key, _)| *key != "project_id");
    collect(api, "projects", query, "after", "next_after")
}

// Reuse the original command after a lost response, until the user submits
// a different title, discards the editor or receives a project.
#[derive(Clone, Default)]
pub(in crate::research) struct Creation {
    title: String,
    command_id: String,
}

impl Creation {
    pub(in crate::research) fn prepare(&mut self, title: &str) -> Self {
        let title = title.trim();
        if self.title != title {
            self.title = title.into();
            self.command_id = crate::id(None);
        }
        self.clone()
    }

    pub(in crate::research) fn submit(self, api: &ResearchApi, scope: &ScopeArgs) -> Result<Item> {
        if api.shared.is_some() {
            return Err("Create a project in your personal workspace.".into());
        }
        if self.title.is_empty() {
            return Err("Enter a project title.".into());
        }
        let mut owner = scope.resolve(api)?;
        owner.project_id = None;
        let body =
            json!({"scope": owner, "title": self.title, "purpose": "", "expected_revision": 0});
        Item::from_row(
            &api.command(&["projects"], body, Some(self.command_id))?,
            false,
        )
    }
}

pub(in crate::research) fn sessions(
    api: &ResearchApi,
    project: Option<&str>,
    scope: &ScopeArgs,
) -> Result<Vec<Item>> {
    if let Some(route) = &api.shared {
        route.check_project(project)?;
        if let Some(session) = &route.session {
            let row = api.workspace(session)?;
            return Ok(vec![Item::from_row(&row, true)?]);
        }
    }
    let mut query = scope.query(api)?;
    query.retain(|(key, _)| *key != "project_id");
    match project {
        Some("") => query.push(("project_filter", "unassigned".into())),
        Some(id) => query.push(("project_id", id.to_owned())),
        None => (),
    }
    query.extend([("archive", "active".into()), ("page", "1".into())]);
    collect(api, "sessions", query, "cursor", "next_cursor")
}

#[test]
fn retry_only_reuses_an_unconfirmed_creation_of_the_same_title() {
    let mut editor = Creation::default();
    let id = editor.prepare("  New project ").command_id;
    assert!(!id.is_empty());
    assert_eq!(id, editor.prepare("New project").command_id);
    assert_ne!(id, editor.prepare("Different").command_id);
    assert_ne!(id, Creation::default().prepare("New project").command_id);
}
