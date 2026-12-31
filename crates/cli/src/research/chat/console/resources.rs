//! Read-only resource views. Only project-aware requests may follow a shared route.
use crate::research::{
    display, field, routing::shell_arg, scope, terminal::clip, ResearchApi, Result,
};
use crate::{checked, endpoint};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Area {
    Knowledge,
    Extensions,
    Environments,
    Schedules,
}

#[derive(Default)]
pub(super) struct Catalog {
    pub(super) intro: String,
    pub(super) entries: Vec<Entry>,
    pub(super) foot: String,
    pub(super) next: Option<String>,
}

#[derive(Default)]
pub(super) struct Entry {
    pub(super) label: String,
    pub(super) meta: String,
    pub(super) preview: String,
    pub(super) lines: Vec<String>,
}

fn host(api: &ResearchApi, path: &[&str], params: &[(&str, &str)]) -> Result<Value> {
    let response = api
        .client
        .get(endpoint(&api.base, path)?)
        .query(params)
        .timeout(Duration::from_secs(30))
        .send()?;
    Ok(checked(response)?.json()?)
}

fn knowledge(api: &ResearchApi, id: &str, query: &str, cursor: Option<&str>) -> Result<Value> {
    let mut body = json!({"query": query, "limit": 50});
    if let Some(cursor) = cursor {
        body["cursor"] = cursor.into();
    }
    if api.shared.is_none() {
        // A study can move to another project without reopening the terminal.
        body["scope"] = json!(scope::from_record(&api.progress(id)?["scope"])?);
    }
    if let Some(text) = query.strip_prefix('?') {
        // Never run an embedding request as a side effect of browsing.
        body["query"] = text.trim().into();
        body["mode"] = "keyword".into();
        body["syntax"] = "literal".into();
        api.request(&["knowledge", "query"], &[], Some(&body))
    } else {
        api.request(&["knowledge", "library", "list"], &[], Some(&body))
    }
}

pub(super) fn load(
    api: &ResearchApi,
    id: &str,
    area: Area,
    query: &str,
    cursor: Option<&str>,
) -> Result<Catalog> {
    let query = query.trim();
    if api.shared.is_some() && matches!(area, Area::Environments | Area::Schedules) {
        return Ok(Catalog {
            intro: "This view belongs to the host account. Open a personal study to see it.".into(),
            ..Default::default()
        });
    }
    let page = match area {
        Area::Knowledge => knowledge(api, id, query, cursor)?,
        Area::Extensions => api.request(
            &["sessions", id, "extensions"],
            &[
                ("action", "catalog".into()),
                ("query", query.into()),
                ("offset", cursor.unwrap_or("0").into()),
                ("limit", "50".into()),
            ],
            None,
        )?,
        Area::Environments => host(
            api,
            &["v1", "execution-environments"],
            &[("refresh", "false")],
        )?,
        Area::Schedules => {
            let mut params = vec![("limit", "200")];
            if let Some(after) = cursor {
                params.push(("after", after));
            }
            host(api, &["v1", "schedules"], &params)?
        }
    };
    render(&page, area, query)
}

fn render(page: &Value, area: Area, query: &str) -> Result<Catalog> {
    let items = page
        .as_array()
        .or_else(|| page["items"].as_array())
        .ok_or("Expected a list of resources from the host.")?;
    let source = match area {
        Area::Knowledge => "Library · Use ?text to search passages",
        Area::Extensions => "Installed in this workspace",
        Area::Environments => "Installed on this host",
        Area::Schedules => "Scheduled on this host",
    };
    let mut entries = Vec::new();
    // Knowledge and extension search happen on the server, including fields
    // absent from the condensed rows. Only host lists need local filtering.
    let filter = query.to_lowercase();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
    for item in items {
        let (title, kind, status) = summary(area, item, now);
        if matches!(area, Area::Schedules | Area::Environments) {
            let searchable =
                format!("{title} {kind} {}", field(&item["spec"], "id")).to_lowercase();
            if !filter.split_whitespace().all(|s| {
                searchable.contains(s)
                    || status
                        .split_whitespace()
                        .any(|word| word.eq_ignore_ascii_case(s))
            }) {
                continue;
            }
        }
        let label = compact(&title);
        let meta = compact(&join(&[&kind, &status]));
        let mut lines = vec![join(&[&label, &meta])];
        details(area, item, &mut lines);
        let preview = match area {
            Area::Knowledge => [field(item, "excerpt"), field(item, "summary")]
                .into_iter()
                .find(|s| !s.trim().is_empty())
                .unwrap_or(""),
            Area::Extensions => field(item, "description"),
            _ => "",
        };
        entries.push(Entry {
            label,
            meta,
            preview: compact(preview.trim()),
            lines,
        });
    }
    // Use the last unfiltered task. A page without matches can still have a successor.
    let next = match area {
        Area::Knowledge => page["next_cursor"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        Area::Extensions => page["next_offset"].as_u64().map(|n| n.to_string()),
        Area::Schedules if items.len() == 200 => items
            .last()
            .and_then(|v| v["spec"]["id"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        _ => None,
    };
    let foot = if entries.is_empty() {
        if query.is_empty() {
            match area {
                Area::Knowledge => "No saved sources.",
                Area::Extensions => "No extensions installed.",
                Area::Environments => "No environments configured.",
                Area::Schedules => "No scheduled tasks.",
            }
            .into()
        } else {
            "No matches.".into()
        }
    } else {
        String::new()
    };
    Ok(Catalog {
        intro: source.into(),
        entries,
        foot,
        next,
    })
}

// Preserve row and cell boundaries before single-line clipping removes control characters.
fn field_text(text: &str) -> String {
    display::plain(&text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn compact(text: &str) -> String {
    clip(
        &field_text(text).replace('\n', " · ").replace('\t', " │ "),
        320,
    )
}

// Set tab stops in display cells. An excerpt may start or end mid-table:
// never parse values, strip quotes or drop a column that does not fit.
pub(super) fn expand_tabs(text: &str, room: usize) -> String {
    let mut widths = Vec::new();
    for line in text.lines().filter(|s| s.contains('\t')) {
        for (i, cell) in line.split('\t').enumerate() {
            if i == widths.len() {
                widths.push(0);
            }
            widths[i] = widths[i].max(cell.width());
        }
    }
    if widths.iter().sum::<usize>() + 3 * widths.len().saturating_sub(1) > room {
        return text.replace('\t', " │ ");
    }
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        for (i, cell) in line.split_inclusive('\t').enumerate() {
            if let Some(value) = cell.strip_suffix('\t') {
                out.push_str(value);
                out.push_str(&" ".repeat(widths[i] - value.width()));
                out.push_str(" │ ");
            } else {
                out.push_str(cell);
            }
        }
    }
    out
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn summary(area: Area, item: &Value, now: u64) -> (String, String, String) {
    match area {
        Area::Knowledge => {
            let title = item["title"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| field(&item["ref"], "object_id"));
            (
                title.to_owned(),
                field(item, "kind").to_owned(),
                String::new(),
            )
        }
        Area::Extensions => {
            let title = item["display_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| field(item, "capability_name"));
            (
                title.to_owned(),
                field(item, "capability_kind").to_owned(),
                field(item, "content_status").to_owned(),
            )
        }
        Area::Environments => {
            let state = if item["enabled"] == false {
                "disabled"
            } else if item["available"] == true {
                "available"
            } else {
                "unavailable"
            };
            (
                join(&[
                    field(&item["reference"], "id"),
                    field(&item["reference"], "version"),
                ]),
                join(&[field(item, "kind"), field(item, "backend_id")]),
                state.into(),
            )
        }
        Area::Schedules => {
            let spec = &item["spec"];
            let state: String = if spec["enabled"] == false {
                "disabled".into()
            } else if let Some(due) = item["next_due_ms"].as_u64() {
                if due <= now {
                    "due".into()
                } else {
                    format!("in {}", interval(due - now))
                }
            } else {
                "no next run".into()
            };
            (
                field(spec, "title").to_owned(),
                join(&[field(spec, "session_id"), field(&spec["trigger"], "kind")]),
                state,
            )
        }
    }
}

fn interval(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms}ms"),
        1000..=59999 => format!("{}s", ms / 1000),
        60000..=3599999 => format!("{}m", ms / 60000),
        _ => format!("{}h {:02}m", ms / 3600000, ms / 60000 % 60),
    }
}

// Deliberately project display fields. Never dump a package token, execution
// settings, scheduler payload or signed source URL into the transcript.
fn details(area: Area, item: &Value, lines: &mut Vec<String>) {
    let mut add = |label: &str, text: &str| {
        if !text.is_empty() {
            lines.push(format!("{label}  {}", field_text(text)));
        }
    };
    match area {
        Area::Knowledge => {
            let excerpt = field(item, "excerpt").trim();
            let summary = field(item, "summary").trim();
            add("Excerpt", excerpt);
            if summary != excerpt {
                add("Summary", summary);
            }
            if let Some(tags) = item["library"]["labels"].as_array() {
                add(
                    "Labels",
                    &tags
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            add("Object", field(&item["ref"], "object_id"));
        }
        Area::Extensions => {
            add("Package", field(&item["ref"], "name"));
            if field(item, "capability_name") != field(&item["ref"], "name") {
                add("Capability", field(item, "capability_name"));
            }
            add("Description", field(item, "description"));
            add("Entry", field(item, "entrypoint"));
        }
        Area::Environments => {
            let binding = &item["binding"];
            add("Program", field(binding, "resolved_program"));
            add("Python", field(binding, "python"));
            add("Working directory", field(binding, "writable_root"));
        }
        Area::Schedules => {
            let spec = &item["spec"];
            let trigger = &spec["trigger"];
            let target = &spec["target"];
            add("Task", field(spec, "id"));
            add("Project", field(&spec["scope"], "project_id"));
            add(
                "Action",
                &join(&[field(target, "kind"), field(target, "operation")]),
            );
            if let Some(ms) = trigger["every_ms"].as_u64() {
                add("Every", &interval(ms));
            }
            if let (Some(hour), Some(minute)) =
                (trigger["hour"].as_u64(), trigger["minute"].as_u64())
            {
                add(
                    "Time",
                    &format!("{hour:02}:{minute:02} {}", field(trigger, "timezone")),
                );
                let days = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
                if let Some(weekdays) = trigger["weekdays"].as_array() {
                    let names = weekdays
                        .iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|v| days.get(v.checked_sub(1)? as usize).copied())
                        .collect::<Vec<_>>();
                    add("Days", &names.join(", "));
                }
            }
            add(
                "Shell",
                &format!(
                    "{} schedules history {}",
                    crate::command_name(),
                    shell_arg(field(spec, "id"))
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_multiline_excerpt_keeps_each_measurement_separate() {
        let result = json!({"items":[{"title":"Run 1", "excerpt":"Time\tFlux\r\n12\t9\n24\t-3"}]});
        let catalog = render(&result, Area::Knowledge, "? flux").unwrap();
        let entry = &catalog.entries[0];
        assert_eq!(entry.preview, "Time │ Flux · 12 │ 9 · 24 │ -3");
        let text = entry.lines[1].strip_prefix("Excerpt  ").unwrap();
        assert_eq!(expand_tabs(text, 8), "Time │ Flux\n12 │ 9\n24 │ -3");
        assert_eq!(expand_tabs(text, 16), "Time │ Flux\n12   │ 9\n24   │ -3");
        let mixed = "Raw observations\n温度\t\" x \"\n 3\t0\t\n";
        assert_eq!(
            expand_tabs(mixed, 24),
            "Raw observations\n温度 │ \" x \"\n 3   │ 0     │ \n"
        );
    }

    #[test]
    fn continuations_follow_the_source_not_the_visible_subset() {
        let page = json!({"next_cursor":"kd:a+b/=", "items":[{"title":"Reference",
            "excerpt":"data", "summary":"data ", "ref":{"version_id":"opaque"}}]});
        let library = render(&page, Area::Knowledge, "").unwrap();
        assert_eq!(library.next.as_deref(), Some("kd:a+b/="));
        let detail = library.entries[0].lines.join("\n");
        assert_eq!(detail.matches("data").count(), 1);
        assert!(!detail.contains("opaque"));
        let extensions =
            render(&json!({"items":[], "next_offset":37}), Area::Extensions, "").unwrap();
        assert_eq!(extensions.next.as_deref(), Some("37"));
        let tasks: Vec<_> = (1..=200)
            .map(|i| json!({"spec":{"id":i.to_string()}}))
            .collect();
        let filtered = render(&json!(tasks), Area::Schedules, "absent").unwrap();
        assert!(filtered.entries.is_empty());
        assert_eq!(filtered.next.as_deref(), Some("200"));
        assert!(render(&json!(&tasks[..199]), Area::Schedules, "")
            .unwrap()
            .next
            .is_none());
    }

    #[test]
    fn lookup_keeps_details_with_the_original_result() {
        let result = json!({"items":[{"title":"A"},{"title":"光谱","excerpt":"data","ref":{"object_id":"O2"}}]});
        let catalog = render(&result, Area::Knowledge, "? 激光").unwrap();
        assert_eq!(catalog.entries.len(), 2);
        assert_eq!(catalog.entries[1].label, "光谱");
        let lines = catalog.entries[1].lines.join("\n");
        assert!(lines.contains("光谱") && lines.contains("data") && lines.contains("O2"));
    }

    #[test]
    fn environment_details_follow_the_visible_results() {
        let result = json!([{"reference":{"id":"other"}},{"reference":{"id":"Lab","version":"3"},
            "enabled":false,"available":true,"binding":{"python":"/opt/py","secret":"hidden"}}]);
        let catalog = render(&result, Area::Environments, "lab").unwrap();
        assert_eq!(catalog.entries.len(), 1);
        let lines = catalog.entries[0].lines.join("\n");
        assert!(lines.contains("Lab") && lines.contains("disabled") && lines.contains("/opt/py"));
        assert!(!lines.contains("hidden"));
        assert!(render(&result, Area::Environments, "available")
            .unwrap()
            .entries
            .is_empty());
        assert_eq!(
            render(&result, Area::Environments, "unavailable")
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn summaries_do_not_echo_configuration() {
        let schedule = json!([{"spec":{"id":"S","title":"每日","enabled":true,
            "trigger":{"kind":"calendar","hour":8,"minute":5,"weekdays":[1,7],"timezone":"Asia/Shanghai"},
            "target":{"operation":"message","payload":"hidden"}}}]);
        let lines = render(&schedule, Area::Schedules, "每日").unwrap().entries[0]
            .lines
            .join("\n");
        assert!(lines.contains("08:05 Asia/Shanghai") && lines.contains("Mon, Sun"));
        assert!(!lines.contains("hidden"));
        let extensions =
            json!({"items":[{"display_name":"Compute","token":"hidden","entrypoint":"start"}]});
        let lines = render(&extensions, Area::Extensions, "").unwrap().entries[0]
            .lines
            .join("\n");
        assert!(lines.contains("Compute") && lines.contains("start") && !lines.contains("hidden"));
    }
}
