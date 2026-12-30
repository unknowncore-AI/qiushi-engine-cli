//! Saved progress and delegated results for the current terminal session.
use super::{display, field, ResearchApi, Result, Value};
use crate::research::terminal::Tone;
use std::num::NonZeroUsize;

#[derive(Default)]
pub(super) struct Branches {
    // A newer delivery must not renumber a page that is already on screen.
    ids: Vec<String>,
}

impl Branches {
    pub fn list(&mut self, api: &ResearchApi, id: &str, after: Option<String>) -> Result<String> {
        self.ids.clear();
        let mut query = vec![
            ("view", "summary".to_owned()),
            ("order", "desc".to_owned()),
            ("limit", "20".to_owned()),
        ];
        if let Some(cursor) = after {
            query.push(("after", cursor));
        }
        let results = api.request(&["sessions", id, "support-results"], &query, None)?;
        let origin = api.request(
            &["sessions", id, "origin"],
            &[("view", "summary".into())],
            None,
        )?;
        let page = branches_view(&origin, &api.workspace(id)?, &results)?;
        self.ids = results["items"]
            .as_array()
            .ok_or("Missing branch results.")?
            .iter()
            .map(|item| {
                item["id"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("Missing result ID.")
            })
            .collect::<std::result::Result<_, _>>()?;
        Ok(page)
    }

    pub fn open(&self, api: &ResearchApi, id: &str, index: NonZeroUsize) -> Result<String> {
        let key = self
            .ids
            .get(index.get() - 1)
            .ok_or("Pick a result number on the last /branches page.")?;
        let page = api.request(
            &["sessions", id, "support-results"],
            &[
                ("result_id", key.clone()),
                ("catalog_limit", "20".to_owned()),
            ],
            None,
        )?;
        let item = &page["items"][0];
        if item["id"].as_str() != Some(key) {
            return Err("This saved result is no longer available.".into());
        }
        branch_detail(item)
    }
}

pub(super) fn progress_view(data: &Value) -> String {
    progress_lines(data)
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn progress_lines(data: &Value) -> Vec<(Tone, String)> {
    let mut lines = Vec::new();
    if let Some(landscape) = data["record"]["landscape"].as_object() {
        let rev = data["record"]["revision"]
            .as_u64()
            .map_or_else(String::new, |r| format!(" · rev {r}"));
        lines.push((Tone::Title, format!("Tracer overview{rev}")));
        if let Some(summary) = landscape
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            lines.push((Tone::Reply, summary.trim().to_owned()));
        }
        if let Some(focus) = landscape
            .get("focus")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            lines.push((Tone::Accent, format!("Focus · {}", focus.trim())));
        }
        if let Some(phases) = landscape.get("phases").and_then(Value::as_array) {
            for phase in phases {
                let status = field(phase, "status");
                let (tone, mark) = match status {
                    "completed" => (Tone::Success, "✓"),
                    "active" => (Tone::Brand, "›"),
                    "revisited" => (Tone::Star, "↺"),
                    _ => (Tone::Title, "·"),
                };
                let title = field(phase, "title");
                lines.push((Tone::Normal, String::new()));
                let mut heading = format!("{mark} {title}");
                if !status.is_empty() {
                    heading.push_str(&format!(" · {status}"));
                }
                lines.push((tone, heading));
                let psum = field(phase, "summary").trim();
                if !psum.is_empty() {
                    lines.push((Tone::Normal, format!("  {psum}")));
                }
                if let Some(items) = phase["items"].as_array() {
                    for item in items {
                        let (tone, imark) = match field(item, "status") {
                            "done" => (Tone::Muted, "✓"),
                            "active" => (Tone::Accent, "›"),
                            "blocked" => (Tone::Star, "!"),
                            _ => (Tone::Normal, "·"),
                        };
                        let text = field(item, "text").trim();
                        if !text.is_empty() {
                            lines.push((tone, format!("  {imark} {text}")));
                        }
                    }
                }
            }
        }
        if let Some(next) = landscape.get("next").and_then(Value::as_array).filter(|n| {
            n.iter()
                .any(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        }) {
            lines.push((Tone::Normal, String::new()));
            lines.push((Tone::Title, "Next steps".into()));
            for entry in next {
                if let Some(step) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    lines.push((Tone::Normal, format!("  · {step}")));
                }
            }
        }
    }
    let state = field(&data["update"], "state");
    if lines.len() <= 1 {
        lines.clear();
        if !matches!(state, "running" | "waiting" | "pending_create" | "failed") {
            lines.push((
                Tone::Muted,
                "No progress report yet. Updates appear as research proceeds.".into(),
            ));
        }
    }
    if matches!(state, "running" | "waiting" | "pending_create" | "failed") {
        // A saved report can outlive a failed refresh. Make the distinction
        // visible before the reader interprets any of its findings.
        let saved = std::mem::take(&mut lines);
        let tone = if state == "failed" {
            Tone::Star
        } else {
            Tone::Muted
        };
        let state = if state == "pending_create" {
            "queued"
        } else {
            state
        };
        lines.push((tone, format!("Progress observer · {state}")));
        for detail in [
            field(&data["update"], "waiting_reason"),
            field(&data["update"]["error"], "message"),
        ] {
            if !detail.is_empty() {
                lines.push((Tone::Normal, detail.to_owned()));
            }
        }
        if !saved.is_empty() {
            lines.push((Tone::Normal, String::new()));
            lines.extend(saved);
        }
    }
    for (_, line) in &mut lines {
        *line = display::plain(line);
    }
    lines
}

fn branch_detail(item: &Value) -> Result<String> {
    let result = &item["result"];
    let mut lines = Vec::new();
    let mut reports = Vec::new();
    if let Some(branches) = result["branches"].as_array() {
        if let Some(goal) = result["goal"].as_str() {
            lines.push(goal.to_owned());
        }
        for branch in branches
            .iter()
            .chain(result.get("integration").filter(|v| v.is_object()))
        {
            lines.push(format!(
                "\n{} · {} · {}",
                field(branch, "role"),
                field(branch, "branch_id"),
                field(branch, "status")
            ));
            if let Some(path) = branch["working_directory"].as_str() {
                lines.push(path.to_owned());
            }
            if !branch["error"].is_null() {
                lines.push(branch["error"].to_string());
            }
            for block in branch["content"].as_array().into_iter().flatten() {
                if let Some(text) = block["text"].as_str() {
                    reports.push(format!(
                        "\n{} · {}\n{text}",
                        field(branch, "role"),
                        field(branch, "branch_id")
                    ));
                }
            }
            if !branch["preview"].is_null() {
                reports.push(format!(
                    "{} · Preview\n{}",
                    field(branch, "branch_id"),
                    branch["preview"]
                ));
            }
            for asset in branch["assets"].as_array().into_iter().flatten() {
                if let Some(uri) = asset["uri"].as_str() {
                    lines.push(uri.to_owned());
                }
            }
        }
    } else {
        lines.push(serde_json::to_string_pretty(result)?);
    }
    lines.extend(reports);
    lines.push(format!("\nTask · {}", field(item, "task_id")));
    Ok(display::plain(&lines.join("\n")))
}

fn branches_view(origin: &Value, session: &Value, results: &Value) -> Result<String> {
    let mut sections = Vec::new();
    let parent = field(&origin["origin"], "session_id");
    if !parent.is_empty() {
        let mut head = format!("Forked from {parent}");
        // Older services return the full inherited history.
        let ordinal = origin["ordinal"]
            .as_u64()
            .or_else(|| origin["steps"].as_array()?.last()?["ordinal"].as_u64());
        if let Some(ordinal) = ordinal {
            head.push_str(&format!(" · Step {ordinal}"));
        } else {
            let step_id = field(&origin["origin"], "step_id");
            if !step_id.is_empty() {
                head.push_str(&format!(" · {step_id}"));
            }
        }
        let dir = field(&origin["origin"], "working_directory");
        if !dir.is_empty() {
            head.push_str(&format!("\n  Workspace · {dir}"));
        }
        sections.push(head);
    }
    let main_id = &session["main_run"]["id"];
    let parallel: Vec<_> = display::active_runs(session)
        .filter(|run| main_id.is_null() || &run["id"] != main_id)
        .collect();
    if !parallel.is_empty() {
        let mut rows = vec![format!("Active parallel runs · {}", parallel.len())];
        for run in parallel {
            let mut row = format!(
                "  {} · {}",
                display::actor(field(run, "actor")),
                display::run_activity(run)
            );
            let title = field(run, "title").trim();
            if !title.is_empty() {
                row.push_str(&format!(" · {title}"));
            }
            rows.push(row);
        }
        sections.push(rows.join("\n"));
    }
    let items = results["items"]
        .as_array()
        .ok_or("Missing branch results.")?;
    if !items.is_empty() {
        let mut rows = vec![format!(
            "Delegated results · {}    /branch <number>",
            items.len()
        )];
        for (index, item) in items.iter().enumerate() {
            let kind = match field(item, "kind") {
                "ttcs" => "TTCS",
                "knowledge" => "Knowledge",
                other if !other.is_empty() => other,
                _ => "Support",
            };
            let task = field(item, "task_id");
            let state = if !item["observed_at"].is_null() {
                "observed by Main"
            } else if !item["delivered_at"].is_null() {
                "delivered"
            } else {
                "awaiting Main"
            };
            let step = session["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|step| step["run_id"].is_string() && step["run_id"] == item["origin_run_id"]);
            let label = step
                .and_then(|s| s["ordinal"].as_u64())
                .map(|n| format!("Step {n}"));
            rows.push(format!(
                "  {}  {kind} · {} · {state}",
                index + 1,
                label.as_deref().unwrap_or(task)
            ));
        }
        sections.push(rows.join("\n"));
    }
    if results["has_more"] == true {
        let cursor = results["next_after"]
            .as_str()
            .ok_or("Missing result cursor.")?;
        sections.push(format!("Next page · /branches {cursor}"));
    }
    if sections.is_empty() {
        sections.push("No fork origin, active branches or delegated results.".to_owned());
    }
    Ok(display::plain(&sections.join("\n\n")))
}

#[cfg(test)]
mod tests {
    use super::super::views::View;
    use super::*;

    #[test]
    fn progress_and_branches_views_format_landscape_fork_and_delegations() {
        let progress = serde_json::json!({
            "record": {
                "revision": 3,
                "landscape": {
                    "summary": "Established zero-reflection condition at 1550 nm.",
                    "focus": "Check sensitivity to fabrication tolerance.",
                    "phases": [{
                        "title": "Exploration & Problem Solving",
                        "status": "active",
                        "summary": "Comparing coupled-mode and FDTD solvers.",
                        "items": [
                            {"text": "Derived analytical dispersion relation", "status": "done"},
                            {"text": "Sweep +/-5 nm grating depth", "status": "active"}
                        ]
                    }],
                    "next": ["Verify loss bound under roughness"]
                }
            },
            "update": {"state": "running"}
        });
        let formatted = progress_view(&progress);
        assert!(formatted.contains("Tracer overview · rev 3"));
        assert!(formatted.contains("Focus · Check sensitivity"));
        assert!(formatted.contains("✓ Derived analytical dispersion relation"));
        assert!(formatted.contains("› Sweep +/-5 nm grating depth"));
        assert!(formatted.contains("Progress observer · running"));
        assert!(formatted.find("Progress observer · running") < formatted.find("Tracer overview"));

        let origin = serde_json::json!({
            "origin": {"session_id": "S100", "step_id": "step_4", "working_directory": "Research/fork-a"},
            "steps": [{"ordinal": 1}, {"ordinal": 4}]
        });
        let session = serde_json::json!({"main_run": null, "runs": []});
        let results = serde_json::json!({
            "items": [
                {"kind": "ttcs", "task_id": "scale-1", "delivered_at": "2026-12-30T00:00:00Z", "observed_at": "2026-12-30T00:01:00Z"},
                {"kind": "knowledge", "task_id": "lit-2", "delivered_at": null, "observed_at": null}
            ]
        });
        let btext = branches_view(&origin, &session, &results).unwrap();
        assert!(btext.contains("Forked from S100 · Step 4"));
        assert!(btext.contains("TTCS · scale-1 · observed by Main"));
        assert!(btext.contains("Knowledge · lit-2 · awaiting Main"));

        let detail = branch_detail(&serde_json::json!({"task_id":"scale-1","result":{"branches":[
            {"branch_id":"a","role":"Generator","working_directory":"one","content":[{"text":"first report"}]},
            {"branch_id":"b","role":"Generator","working_directory":"two","content":[{"text":"second report"}]}
        ]}})).unwrap();
        assert!(detail.find("two").unwrap() < detail.find("first report").unwrap());
        assert!(detail.contains("second report"));

        let mut entries = serde_json::json!({
            "items": (0..20).map(|i| serde_json::json!({"task_id":format!("work-{i}")})).collect::<Vec<_>>(),
            "next_after": "r-20", "has_more": true
        });
        let compact = serde_json::json!({"origin": origin["origin"], "ordinal": 4});
        let page = branches_view(&compact, &session, &entries).unwrap();
        assert!(page.contains("Forked from S100 · Step 4"));
        assert!(page.contains("work-19 ·"));
        assert_eq!(page.matches("Support ·").count(), 20);
        assert!(page.contains("/branches r-20"));
        assert!(matches!(
            View::parse("/branches r-20").unwrap(),
            Some(View::Branches(Some(cursor))) if cursor == "r-20"
        ));
        entries["items"] = Value::Null;
        assert!(branches_view(&compact, &session, &entries).is_err());
    }
}
