use super::super::{display, field, Value};
use super::{clip, paint, status::token_usage, Tone, View};
use std::cell::{Ref, RefCell};
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
struct Layout {
    width: usize,
    rows: Vec<String>,
    preparation: Option<usize>,
}

#[derive(Default)]
pub(super) struct Study {
    pub(super) answer_id: Option<String>,
    lines: Vec<(Tone, String, usize)>,
    usage: Vec<String>,
    preparation_line: Option<usize>,
    rendered: RefCell<Layout>,
}

impl Study {
    pub(super) fn new(snapshot: &Value) -> Self {
        let mut study = Self::default();
        study.update(snapshot);
        study
    }

    fn section(&mut self, title: impl Into<String>) {
        if !self.lines.is_empty() {
            self.lines.push((Tone::Normal, String::new(), 1));
        }
        self.lines.push((Tone::Title, title.into(), 1));
    }

    fn excerpt(&mut self, text: &str, lines: usize) {
        self.show_excerpt(excerpt(text), lines);
    }

    fn show_excerpt(&mut self, first: String, lines: usize) {
        if !first.is_empty() {
            self.lines.push((Tone::Normal, first, lines));
        }
    }

    pub(super) fn update(&mut self, snapshot: &Value) {
        self.lines.clear();
        self.preparation_line = None;
        self.rendered.get_mut().rows.clear();

        let pending: Vec<_> = display::pending_decisions(snapshot).collect();
        self.answer_id = match pending.as_slice() {
            [only] => Some(display::question_ref(only)).filter(|id| !id.is_empty()),
            _ => None,
        };
        let mut notice = display::decision_notice(snapshot);
        let title = if notice.is_some() {
            "Unanswered questions"
        } else {
            "Awaiting your answer"
        };
        for (status, title) in [("pending", title), ("open", "Optional feedback")] {
            let mut questions = pending
                .iter()
                .copied()
                .filter(|d| d["status"] == status)
                .peekable();
            if questions.peek().is_none() {
                continue;
            }
            self.section(title);
            if let Some(note) = notice.take() {
                self.lines.push((Tone::Muted, note.into(), usize::MAX));
            }
            for decision in questions {
                let mut question = display::decision_prompt(decision);
                if let Some(number) = decision["active_number"].as_u64() {
                    question = format!("#{number} · {question}");
                }
                self.lines.push((Tone::Normal, question, usize::MAX));
            }
            let hint = if self.answer_id.is_some() {
                "/answer + Tab"
            } else {
                "/decisions"
            };
            self.lines.push((Tone::Star, hint.into(), 1));
        }

        self.activity(snapshot);
        self.steps(snapshot);
        self.recent_files(snapshot);
        let goal = field(snapshot, "goal").trim();
        if !goal.is_empty() {
            let original = field(snapshot, "original_goal").trim();
            if !original.is_empty() && original != goal {
                let common: usize = goal
                    .chars()
                    .zip(original.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(ch, _)| ch.len_utf8())
                    .sum();
                for (title, text) in [
                    ("Current objective", goal),
                    ("Original objective", original),
                ] {
                    self.section(title);
                    self.lines
                        .push((Tone::Normal, revision_excerpt(text, common), 3));
                }
                self.lines
                    .push((Tone::Muted, "/goal · full text".into(), 1));
            } else if self.lines.is_empty() {
                self.section("Objective");
                self.excerpt(goal, 3);
            }
        }

        let model = field(&snapshot["model"], "model");
        let (tokens, details) = token_usage(snapshot, false);
        self.usage = [model.to_owned(), tokens]
            .into_iter()
            .chain(details)
            .filter(|text| !text.is_empty())
            .collect();
        if !self.usage.is_empty() && !self.lines.is_empty() {
            self.lines.push((Tone::Muted, String::new(), 1));
        }
    }

    fn activity(&mut self, snapshot: &Value) {
        let mut active = display::active_runs(snapshot).peekable();
        let main = &snapshot["main_run"];
        if let Some(run) = active.next_if(|r| main.is_object() && r["id"] == main["id"]) {
            self.section("Now");
            self.run(run);
        }
        let parallel: Vec<_> = active.collect();
        if !parallel.is_empty() {
            self.section(format!("Other active runs · {}", parallel.len()));
            for run in parallel {
                self.run(run);
            }
        }
    }

    fn run(&mut self, run: &Value) {
        let actor = display::actor(field(run, "actor"));
        let tone = match field(run, "status") {
            "paused" | "cancelling" => Tone::Muted,
            "waiting" if field(run, "waiting_reason") == "human" => Tone::Star,
            _ => Tone::Accent,
        };
        self.lines
            .push((tone, format!("{actor} · {}", display::run_activity(run)), 3));
        self.excerpt(field(run, "title"), 2);
    }

    fn recent_files(&mut self, snapshot: &Value) {
        let files = items(&snapshot["conversation"])
            .iter()
            .rev()
            .filter(|m| m["actor"] != "human")
            .flat_map(|m| display::file_references(m).map(move |file| (m, file)));
        for (index, (message, file)) in files.take(3).enumerate() {
            if index == 0 {
                self.section("Recent files");
            }
            let name = file.path.rsplit(['/', '\\']).next().unwrap_or(file.path);
            let mode = if file.snapshot.is_some() {
                "snapshot"
            } else {
                "current"
            };
            let actor = display::actor(field(message, "actor"));
            self.lines
                .push((Tone::Normal, format!("{name} · {mode} · {actor}"), 1));
        }
    }

    fn steps(&mut self, snapshot: &Value) {
        let budget = &snapshot["budget"];
        let steps = items(&snapshot["steps"]);
        let limit = budget["max_steps"]
            .as_u64()
            .or_else(|| snapshot["max_steps"].as_u64());
        let preparation = display::has_preparation(snapshot);
        if steps.is_empty() && !preparation && !budget["steps_used"].is_number() {
            if let Some(now) = snapshot["main_run"]["step_number"].as_u64() {
                self.section(match limit {
                    Some(max) => format!("Step {now} / {max}"),
                    None => format!("Step {now}"),
                });
            }
            return;
        }
        let used = budget["steps_used"].as_u64().unwrap_or(steps.len() as u64);
        self.section(match limit {
            Some(max) => format!("Research steps   {used} / {max}"),
            None => "Research steps".to_owned(),
        });
        let messages = items(&snapshot["conversation"]);
        // The workspace carries a page of messages and potentially thousands of
        // steps. Resolve publications once per snapshot, including on reconnect.
        let mut by_run = HashMap::new();
        let mut by_step = HashMap::new();
        let mut preparation_text = None;
        for (index, message) in messages.iter().enumerate() {
            if message["kind"] == "decision_request" {
                continue;
            }
            if message_text(message).is_none() {
                continue;
            }
            let author = field(message, "actor");
            if let Some(run) = message["source_run_id"]
                .as_str()
                .filter(|id| !id.is_empty())
            {
                by_run.insert((run, author), index);
            }
            if let Some(step) = message["step_id"]
                .as_str()
                .filter(|id| !id.is_empty() && !author.is_empty())
            {
                by_step.insert((step, author), index);
            }
            if author == "SessionSpirit" && message["step_ordinal"] == 0 {
                preparation_text = message_excerpt(message);
            }
        }
        for step in steps.iter().rev() {
            let (tone, mark) = match field(step, "status") {
                "committed" => (Tone::Success, "✓"),
                "needs_attention" | "failed" | "waiting_for_human" => (Tone::Star, "!"),
                "cancelled" => (Tone::Muted, "×"),
                "running" | "prepared" => (Tone::Accent, "●"),
                _ => (Tone::Muted, "·"),
            };
            let actor = display::actor(field(step, "role"));
            let mut label = format!("{mark} Step {}  {actor}", step["ordinal"]);
            if let Some(phase) = step["phase"].as_str().filter(|s| !s.is_empty()) {
                label.push_str(&format!(" · {phase}"));
            }
            self.lines.push((tone, label, 1));
            let mut activity = Vec::new();
            for (key, label) in [("turn_count", "turn"), ("tool_count", "tool call")] {
                if let Some(n) = step[key].as_u64().filter(|&n| n > 0) {
                    activity.push(format!("{n} {label}{}", if n == 1 { "" } else { "s" }));
                }
            }
            if let Some(ms) = step["model_queue_ms"].as_u64().filter(|&ms| ms > 0) {
                activity.push(format!("model queue {ms} ms"));
            }
            if !activity.is_empty() {
                self.lines.push((Tone::Muted, activity.join(" · "), 2));
            }
            // A Spirit review may reference the same Step as its Core author.
            let title = step["title"].as_str().filter(|s| !s.is_empty());
            let author = field(step, "role");
            let run = field(step, "run_id");
            let publication = [
                by_run.get(&(run, author)),
                by_run.get(&(run, "")),
                by_step.get(&(field(step, "id"), author)),
            ]
            .into_iter()
            .flatten()
            .max();
            if let Some(text) = title {
                self.excerpt(text, 2);
            } else if let Some(text) = publication.and_then(|&i| message_excerpt(&messages[i])) {
                self.show_excerpt(text, 2);
            }
        }
        if preparation {
            self.preparation_line = Some(self.lines.len());
            let initial = &snapshot["run_history"]["sections"]["initial"];
            let (tone, mark) = if initial["total"].as_u64().is_some_and(|n| n > 0)
                && initial["statuses"]["completed"] == initial["total"]
            {
                (Tone::Success, "✓")
            } else {
                (Tone::Normal, "○")
            };
            self.lines
                .push((tone, format!("{mark} Step 0  Spirit · Preparation"), 1));
            if let Some(text) = preparation_text {
                self.show_excerpt(text, 2);
            }
        }
    }

    pub(super) fn has_preparation(&self) -> bool {
        self.preparation_line.is_some()
    }

    pub(super) fn preparation_row(&self, width: usize) -> Option<usize> {
        self.layout(width).preparation
    }

    fn layout(&self, width: usize) -> Ref<'_, Layout> {
        let mut cache = self.rendered.borrow_mut();
        if cache.width != width || cache.rows.is_empty() {
            let Layout {
                rows, preparation, ..
            } = &mut *cache;
            rows.clear();
            *preparation = None;
            // Break between counters first. Only wrap a field if it cannot fit by itself.
            let mut usage: Vec<(Tone, String, usize)> = Vec::new();
            for field in &self.usage {
                if let Some((_, line, _)) = usage.last_mut() {
                    if line.width() + 3 + field.width() <= width {
                        line.push_str("   ");
                        line.push_str(field);
                        continue;
                    }
                }
                usage.push((Tone::Muted, field.clone(), usize::MAX));
            }
            for (index, (tone, text, count)) in self.lines.iter().chain(&usage).enumerate() {
                if self.preparation_line == Some(index) {
                    *preparation = Some(rows.len());
                }
                if *count == 1 || width < 2 {
                    rows.push(paint(*tone, clip(text, width)));
                    continue;
                }
                let indent = if *count == 2 && width > 12 { "  " } else { "" };
                let cols = width - indent.len();
                let chars: Vec<_> = text.chars().collect();
                let mut view = View::default();
                view.layout(&chars, 0, cols, *count);
                for (i, range) in view.rows.iter().take(*count).enumerate() {
                    let end = if i + 1 == *count {
                        chars.len()
                    } else {
                        range.end
                    };
                    let line: String = chars[range.start..end].iter().collect();
                    rows.push(paint(*tone, format!("{indent}{}", clip(line.trim(), cols))));
                }
            }
            cache.width = width;
        }
        drop(cache);
        self.rendered.borrow()
    }

    pub(super) fn height(&self, width: usize) -> usize {
        self.layout(width).rows.len()
    }

    pub(super) fn rows(&self, width: usize, height: usize, offset: usize) -> Vec<String> {
        self.layout(width)
            .rows
            .iter()
            .skip(offset)
            .take(height)
            .cloned()
            .collect()
    }
}

// Keep the first difference in view even if a shared preamble fills the panel.
fn revision_excerpt(text: &str, common: usize) -> String {
    let pivot = text.len() - text[common..].trim_start().len();
    let mut start = pivot;
    for (index, ch) in text[..pivot].char_indices().rev().take(12) {
        if ch == '\n' {
            break;
        }
        start = index;
    }
    let rest = text[start..].trim_start();
    let mut lines = rest.lines();
    let first = lines.next().unwrap_or_default();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if lines.next().is_some() { "…" } else { "" };
    format!("{prefix}{}{suffix}", clip(first, 512))
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn excerpt(text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty() && !s.starts_with('#'))
        .unwrap_or_else(|| text.trim().trim_start_matches('#').trim());
    let first = first.trim_start_matches("- ").trim_matches('*');
    clip(first, 512)
}

// Keep only the visible lines from the last page. File bindings, Step
// ownership and activity always come from the new workspace snapshot.
#[derive(Default)]
pub(in crate::research) struct Panel {
    excerpts: HashMap<String, Option<String>>,
}

impl Panel {
    pub(in crate::research) fn new(snapshot: &Value) -> Self {
        Self {
            excerpts: items(&snapshot["conversation"])
                .iter()
                .filter_map(|message| {
                    Some((message["id"].as_str()?.to_owned(), message_excerpt(message)))
                })
                .collect(),
        }
    }

    pub(in crate::research) fn fill(&self, snapshot: &mut Value, arrivals: &[Value]) -> bool {
        let Some(messages) = snapshot["conversation"].as_array_mut() else {
            return false;
        };
        let fresh: HashMap<_, _> = arrivals
            .iter()
            .filter_map(|m| Some((m["id"].as_str()?, m)))
            .collect();
        for message in messages {
            let Some(id) = message["id"].as_str() else {
                return false;
            };
            let text = if let Some(new) = fresh.get(id) {
                message_excerpt(new)
            } else if let Some(saved) = self.excerpts.get(id) {
                saved.clone()
            } else {
                // The workspace can advance beyond the preceding message GET.
                return false;
            };
            message["panel_excerpt"] = Value::from(text);
        }
        true
    }
}

fn message_excerpt(message: &Value) -> Option<String> {
    match message.get("panel_excerpt") {
        Some(saved) => saved.as_str().map(str::to_owned),
        None => message_text(message).map(excerpt),
    }
}

fn message_text(message: &Value) -> Option<&str> {
    if let Some(saved) = message.get("panel_excerpt") {
        return saved.as_str();
    }
    items(&message["content"]).iter().find_map(|block| {
        block["text"]
            .as_str()
            .filter(|s| block["type"] == "text" && !s.trim().is_empty())
    })
}

#[test]
fn study_keeps_the_current_run_distinct_from_parallel_work_and_shows_file_only_outputs() {
    let snapshot = serde_json::json!({
        "main_run":{"id":"main","actor":"Agent1","status":"running"},
        "runs":[
            {"id":"other","kind":"branch","actor":"Agent1","status":"running",
             "waiting_reason":"model_queue"},
            {"id":"main","actor":"Agent1","status":"running","waiting_reason":"external_tools",
             "turn_count":12,"tool_count":1},
            {"id":"v","actor":"TTCS/Verifier","title":"Independent calculation","status":"running"},
            {"id":"p","actor":"SessionSpirit","status":"completed","location":{"initial":true}}
        ],
        "steps":[{"ordinal":1,"role":"Agent1","status":"committed"}],
        "conversation":[
            {"actor":"SessionSpirit","step_ordinal":0,"content":[{"type":"text","text":"Measure the gap."}]},
            {"actor":"Agent1","outputs":{"files":[
                {"mode":"snapshot","snapshot_id":"a","snapshot_path":"plots/fit.svg"},
                {"mode":"current","path":"work/data.csv"}
            ]}}
        ]
    });
    let study = Study::new(&snapshot);
    let rows = study.rows(64, study.height(64), 0).join("\n");
    for part in [
        "Orchestrator · waiting for tools · 12 turns · 1 tool call",
        "Other active runs · 2",
        "Orchestrator · Model request queued",
        "Independent calculation",
        "Step 0  Spirit",
        "Measure the gap.",
        "fit.svg · snapshot",
        "data.csv · current",
    ] {
        assert!(rows.contains(part), "{rows}");
    }
    assert_eq!(rows.matches("waiting for tools").count(), 1);
}

#[test]
fn study_shows_queue_source_for_the_waiting_branch_and_time_for_the_completed_step() {
    let snapshot = serde_json::json!({"runs":[
        {"id":"branch","actor":"Verifier","status":"waiting","waiting_reason":"model_queue",
         "model_queue":{"source":"session_ttcs","completed_ms":0}}],
        "steps":[{"ordinal":1,"status":"committed","role":"Agent1","model_queue_ms":214}]});
    let study = Study::new(&snapshot);
    let text = study.rows(80, study.height(80), 0).join("\n");
    assert!(text.contains("session TTCS limit at entry"), "{text}");
    assert!(text.contains("model queue 214 ms"), "{text}");
    assert!(!text.contains("earlier waits"));
}

#[test]
fn study_wraps_pending_decision_choices_without_losing_the_last_choice() {
    let snapshot = serde_json::json!({"decisions":[
        {"status":"pending","question":"Scope","questions":[
            {"question":"Language?", "options":["English","French"]},
            {"question":"Plots?", "options":["Temperature","Pressure","Volume","Time","Other"]}
        ]}
    ]});
    let study = Study::new(&snapshot);
    for width in [14, 36] {
        let rows = study.rows(width, study.height(width), 0).join("\n");
        for part in ["Language?", "French", "Plots?", "Other", "/decisions"] {
            assert!(rows.contains(part), "{rows}");
        }
    }
}

#[test]
fn answer_completion_tracks_only_a_single_pending_decision() {
    use serde_json::json;
    let mut snapshot = json!({"decisions":[
        {"id":"first", "status":"pending"},
        {"id":"second", "status":"pending"}
    ]});
    let mut study = Study::new(&snapshot);
    assert!(study.answer_id.is_none());
    snapshot["decisions"][0]["status"] = json!("resolved");
    study.update(&snapshot);
    assert_eq!(study.answer_id.as_deref(), Some("second"));
    snapshot["decisions"][1]["status"] = json!("resolved");
    study.update(&snapshot);
    assert!(study.answer_id.is_none());
}

#[test]
fn answer_completion_keeps_the_optional_number_when_promoted() {
    use serde_json::json;
    let mut snapshot = json!({"decisions":[
        {"id":"opaque", "active_number":7, "status":"open", "question":"Why?"}
    ]});
    let mut study = Study::new(&snapshot);
    assert_eq!(study.answer_id.as_deref(), Some("7"));
    assert!(study
        .rows(45, 8, 0)
        .join("\n")
        .contains("Optional feedback"));
    snapshot["decisions"][0]["status"] = json!("pending");
    study.update(&snapshot);
    assert_eq!(study.answer_id.as_deref(), Some("7"));
    assert!(study
        .rows(45, 8, 0)
        .join("\n")
        .contains("Awaiting your answer"));
}

#[test]
fn revised_objectives_show_the_first_change_beyond_a_shared_opening() {
    let lead = format!(
        "# Measurement\n\nUse the same setup.\n{}",
        "保持原方案。".repeat(120)
    );
    for (original, current) in [
        (format!("{lead}干燥时 12°C"), format!("{lead}潮湿时 35°C")),
        (
            "# Alpha\nShared line".to_owned(),
            "# Beta\nShared line".to_owned(),
        ),
        (
            "Shared line".to_owned(),
            "Shared line\n\nSecond test".to_owned(),
        ),
        (
            "Shared line\n\nSecond test".to_owned(),
            "Shared line".to_owned(),
        ),
    ] {
        let study = Study::new(&serde_json::json!({"original_goal":original,"goal":current}));
        let text = study.rows(22, 24, 0).join("\n");
        assert!(text.contains("/goal"), "{text}");
        for key in [
            "12°C",
            "35°C",
            "Alpha",
            "Beta",
            "Shared line",
            "Second test",
        ] {
            if original.contains(key) != current.contains(key) {
                assert!(text.contains(key), "{key} missing in {text}");
            }
        }
    }
}

#[test]
fn study_distinguishes_revised_goals_and_keeps_the_core_authors_own_summary() {
    let snapshot = serde_json::json!({
        "original_goal":"Find a mechanism.", "goal":"Find a broadband mechanism.",
        "steps":[{"id":"s","ordinal":4,"role":"Agent4","run_id":"four"}],
        "conversation":[
            {"step_id":"s","actor":"Agent4","content":[{"type":"text","text":"A narrow peak."}]},
            {"step_id":"s","actor":"SessionSpirit","source_run_id":"four",
             "content":[{"type":"text","text":"Test a second band."}]}
        ]
    });
    let study = Study::new(&snapshot);
    let lines = study.rows(44, 30, 0).join("\n");
    for part in [
        "Current objective",
        "Original objective",
        "Find a mechanism.",
        "Find a broadband mechanism.",
        "Preceptor",
        "A narrow peak.",
    ] {
        assert!(lines.contains(part), "{lines}");
    }
    assert!(!lines.contains("Test a second band."));
    assert!(!lines.contains("Step 0"));
}

#[test]
fn usage_keeps_labels_with_counts_when_resizing() {
    let study = Study::new(&serde_json::json!({"usage":{
        "known_total_tokens":18320, "known_input_tokens":16400, "known_output_tokens":1920,
        "known_cache_read_tokens":12288, "known_cache_write_tokens":0
    }}));
    for width in [120, 40, 78, 24, 120] {
        let rows = study.rows(width, 20, 0);
        for field in [
            "Tokens 18,320",
            "Input 16,400",
            "Output 1,920",
            "Cache read 12,288",
            "Cache write 0",
        ] {
            assert!(
                rows.iter().any(|row| row.contains(field)),
                "{width}: {rows:?}"
            );
        }
    }
}

#[test]
fn panel_joins_excerpts_by_publication_and_refreshes_file_ownership() {
    use serde_json::json;
    let first = json!({"id":"one","actor":"SessionSpirit","step_ordinal":0,
        "content":[{"type":"text","text":"# Preparation\n- **测量光谱**"}]});
    let arrived = json!({"id":"two","actor":"Agent1","step_id":"s",
        "content":[{"type":"text","text":"Second pass"}]});
    let prior = Panel::new(&json!({"conversation":[first]}));
    let mut snapshot = json!({"steps":[{"id":"s","ordinal":1,"role":"Agent1"}],
        "run_history":{"sections":{"initial":{"total":1}}},
        "conversation":[{"id":"one","actor":"SessionSpirit","step_ordinal":0,
            "outputs":{"files":[{"mode":"current","path":"latest.csv"}]}},
            {"id":"two","actor":"Agent1","step_id":"s"}]});
    assert!(!prior.fill(&mut snapshot.clone(), &[]));
    assert!(prior.fill(&mut snapshot, &[arrived]));
    let study = Study::new(&snapshot);
    for text in ["测量光谱", "Second pass", "latest.csv · current"] {
        assert!(study.lines.iter().any(|line| line.1.contains(text)));
    }
    assert!(!Panel::new(&snapshot).fill(&mut json!({"conversation":[{"id":"other"}]}), &[]));
}

#[test]
fn stopping_preserves_questions_and_explains_what_an_answer_does() {
    use serde_json::json;
    let mut session = json!({"status":"cancelled","decisions":[
        {"id":"a","active_number":1,"status":"pending","question":"Which band?"},
        {"id":"b","active_number":2,"status":"open","question":"Any notes?"}
    ]});
    let mut study = Study::new(&session);
    for (state, action) in [
        ("cancelled", "Start a new loop"),
        ("paused", "Resume research"),
    ] {
        session["execution_control"] = json!({"state":state});
        study.update(&session);
        for text in [
            study.rows(80, 20, 0).join("\n"),
            display::decisions(&session, "cli"),
        ] {
            assert_eq!(text.matches(action).count(), 1, "{text}");
            assert!(!text.contains("Awaiting your answer"));
            assert!(text.contains("Which band?") && text.contains("Any notes?"));
            assert!(text.contains("/answer") || text.contains("/decisions"));
        }
    }
    session["decisions"] = json!([]);
    assert!(display::decisions(&session, "cli").is_empty());
}
