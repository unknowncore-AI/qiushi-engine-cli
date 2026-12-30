//! Selection stays on the current Host, account and workspace.
use super::{display, ResearchApi, Result};
use crate::research::scope::ScopeArgs;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub(in crate::research) struct Item {
    pub(in crate::research) id: String,
    pub(in crate::research) label: String,
}

impl Item {
    pub(super) fn matches(&self, needle: &str) -> bool {
        needle.is_empty()
            || self.label.to_lowercase().contains(needle)
            || self.id.to_lowercase().contains(needle)
    }

    fn from_row(row: &Value) -> Result<Self> {
        let id = row["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Missing record ID")?;
        let mut label = display::subject(row);
        if label.is_empty() {
            label = display::plain(id);
        }
        Ok(Self {
            id: id.to_owned(),
            label,
        })
    }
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
    let mut counts = HashMap::new();
    let mut seen = HashSet::new();
    loop {
        let page = api.request(&[path], &query, None)?;
        let rows = page
            .as_array()
            .or_else(|| page["items"].as_array())
            .ok_or("Missing list")?;
        for row in rows {
            let item = Item::from_row(row)?;
            *counts.entry(item.label.clone()).or_insert(0) += 1;
            let status = (path == "sessions").then(|| display::progress(row));
            items.push((item, status));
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
    // Duplicates can straddle pages. Put IDs first so clipping retains them.
    Ok(items
        .into_iter()
        .map(|(mut item, status)| {
            if counts[&item.label] > 1 {
                item.label = format!("{}  {}", display::plain(&item.id), item.label);
            }
            if let Some(status) = status {
                item.label.push_str("  ·  ");
                item.label.push_str(&status);
            }
            item
        })
        .collect())
}

pub(in crate::research) fn projects(api: &ResearchApi, scope: &ScopeArgs) -> Result<Vec<Item>> {
    if let Some(route) = &api.shared {
        let row = api.request(&["projects", &route.project], &[], None)?;
        return Ok(vec![Item::from_row(&row)?]);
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
        Item::from_row(&api.command(&["projects"], body, Some(self.command_id))?)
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
            return Ok(vec![Item::from_row(&row)?]);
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
