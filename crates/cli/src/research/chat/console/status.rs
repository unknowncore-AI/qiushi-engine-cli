use super::super::{display, field, Value};
use super::{clip, paint, welcome::summary, Tone};
use unicode_width::UnicodeWidthStr;

pub(super) struct Status {
    id: String,
    goal: String,
    issue: String,
    active: usize,
    steps: Option<u64>,
    tokens: String,
    details: Vec<String>,
}

impl Status {
    pub(super) fn new(session: &Value) -> Self {
        let goal = field(session, "goal").trim();
        let first = goal
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.chars().all(|c| c == '#'))
            .unwrap_or_else(|| field(session, "title"))
            .trim_start_matches('#')
            .trim()
            .trim_start_matches("- ")
            .trim_matches('*');
        let (tokens, details) = token_usage(session, true);
        Self {
            id: clip(field(session, "id"), 20),
            goal: clip(first, 512),
            issue: issue_hint(session),
            active: display::active_runs(session).count(),
            steps: session["budget"]["steps_used"].as_u64().filter(|&n| n > 0),
            tokens,
            details,
        }
    }

    pub(super) fn header(&self, width: usize) -> String {
        let brand = crate::PRODUCT;
        let short = brand.split_whitespace().next().unwrap_or(brand);
        let mut room = width;
        let mut line = String::new();
        if let Some(name) = [brand, short].into_iter().find(|name| {
            name.width() + 2 + self.id.width() + self.goal.width().min(17) + 3 <= width
        }) {
            line.push_str(&paint(Tone::Brand, name));
            line.push_str("  ");
            room -= name.width() + 2;
        }
        line.push_str(&paint(Tone::Muted, clip(&self.id, room)));
        if !self.goal.is_empty() && room > self.id.width() + 3 {
            line.push_str("   ");
            line.push_str(&paint(
                Tone::Title,
                clip(&self.goal, room - self.id.width() - 3),
            ));
        }
        line
    }

    pub(super) fn footer(&self, width: usize, status: &str) -> String {
        let status = status
            .strip_suffix(" · Ready for your next message")
            .unwrap_or(status);
        let retry = status.ends_with(" · /retry-step");
        let needs = status.contains("needs attention");
        let tone = if needs
            || retry
            || status.starts_with("Waiting for your")
            || status.starts_with("Reconnecting")
        {
            Tone::Star
        } else if status.starts_with("Research complete") {
            Tone::Success
        } else {
            Tone::Accent
        };
        let label = summary(status);
        let compact = status.split(" · ").next() != Some(label);
        let mut left = if retry {
            super::compact_inline_status(status, width)
        } else if needs {
            attention_status(status, &self.issue, width)
        } else if compact {
            label.to_owned()
        } else {
            status.to_owned()
        };

        // Keep the current step and actor together before adding accounting details.
        let mut expanded = String::new();
        if compact && !needs && !retry {
            let tail = status.split_once(" · ").map(|(_, tail)| tail);
            let step = status.split(" · ").find(|p| p.starts_with("Step "));
            let agent = tail
                .and_then(|s| s.rsplit(" · ").next())
                .filter(|s| Some(*s) != step);
            let used = self
                .steps
                .filter(|_| step.is_none())
                .map(|n| format!("Steps {n}"));
            for part in [step.or(used.as_deref()), agent].into_iter().flatten() {
                let next = format!("{left} · {part}");
                if next.width() <= width {
                    left = next;
                }
            }
            if let (Some(tail), Some(_)) = (tail, step) {
                expanded = format!("{label} · {tail}");
            } else {
                expanded.clone_from(&left);
            }
            if self.active > 1 {
                expanded.push_str(&format!(" · {} open runs", self.active));
            }
        }
        let fits =
            |a: &str, b: &str| a.width() + b.width() + usize::from(!b.is_empty()) * 2 <= width;
        let mut right = String::new();
        if fits(&left, &self.tokens) {
            right.push_str(&self.tokens);
        } else if let Some(amount) = self.tokens.strip_prefix("Tokens ") {
            let brief = format!("{amount} tok");
            if fits(&left, &brief) {
                right = brief;
            } else if compact && !needs && !retry {
                let dense = left.replace(" · ", "  ");
                if fits(&dense, &brief) {
                    left = dense;
                    right = brief;
                }
            }
        }
        if !expanded.is_empty() && fits(&expanded, &right) {
            left = expanded;
        }
        if !right.is_empty() {
            // In/out and cache read/write each form one comparison.
            let split = self.details.partition_point(|s| !s.starts_with("Cache "));
            for group in [&self.details[..split], &self.details[split..]] {
                if group.is_empty() {
                    continue;
                }
                let next = format!("{right}  {}", group.join("  "));
                if !fits(&left, &next) {
                    break;
                }
                right = next;
            }
        }
        let mut line = paint(tone, clip(&left, width));
        if !right.is_empty() {
            line.push_str(&" ".repeat(width - left.width() - right.width()));
            line.push_str(&paint(Tone::Muted, right));
        }
        line
    }
}

fn count(n: u64, short: bool) -> String {
    if short {
        for (scale, unit) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "k")] {
            if n >= scale {
                let value = format!("{:.1}", n as f64 / scale as f64);
                return format!("{}{unit}", value.trim_end_matches(".0"));
            }
        }
    }
    let mut text = n.to_string();
    for i in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(i, ',');
    }
    text
}

pub(super) fn token_usage(session: &Value, short: bool) -> (String, Vec<String>) {
    let usage = &session["usage"];
    let budget = &session["budget"];
    let total = budget["known_tokens_used"]
        .as_u64()
        .or_else(|| usage["known_total_tokens"].as_u64())
        .or_else(|| usage["total_tokens"].as_u64());
    let limit = budget["max_total_tokens"].as_u64();
    let has = |key: &str| usage[key].as_array().is_some_and(|ids| !ids.is_empty());
    let pending = has("in_flight_attempt_ids");
    let unknown = has("unknown_attempt_ids")
        || (!pending && has("unknown_runs"))
        || usage["unknown_attempt_count"]
            .as_u64()
            .is_some_and(|n| n > 0);
    let settled = total.filter(|&n| n > 0 || !(unknown || pending));
    let mut text = match settled {
        Some(n) => format!("Tokens {}", count(n, short)),
        None if unknown => "Tokens unknown".into(),
        None if pending => "Tokens pending".into(),
        None => String::new(),
    };
    if let Some(cap) = limit {
        if let Some(n) = settled {
            text.push_str(&format!(" / {}", count(cap, short)));
            if n > cap {
                text.push_str(&format!(" · over by {}", count(n - cap, false)));
            }
        } else {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            text.push_str(&format!("Token limit {}", count(cap, short)));
        }
    }
    if unknown && settled.is_some() {
        text.push_str(" · partial");
    }
    if pending && (settled.is_some() || unknown) {
        text.push_str(" · pending");
    }
    // A budget refusal can report a newer group total than the last run snapshot.
    let measured = usage["known_total_tokens"]
        .as_u64()
        .or_else(|| usage["total_tokens"].as_u64());
    if measured.is_some() && measured != total {
        return (text, Vec::new());
    }
    let mut parts = Vec::new();
    for (key, label, compact) in [
        ("input", "Input", "In"),
        ("output", "Output", "Out"),
        ("cache_read", "Cache read", "Cache read"),
        ("cache_write", "Cache write", "Cache write"),
    ] {
        let value = usage[format!("known_{key}_tokens")]
            .as_u64()
            .or_else(|| usage[format!("{key}_tokens")].as_u64());
        // Older runs may only have a total. The service sums their missing
        // input/output as zero in known_* but leaves the final field null.
        let missing = matches!(key, "input" | "output")
            && usage
                .get(format!("{key}_tokens"))
                .is_some_and(Value::is_null);
        let partial = missing
            || usage[format!("{key}_unknown_attempt_count")]
                .as_u64()
                .is_some_and(|n| n > 0);
        let name = if short { compact } else { label };
        if let Some(n) =
            value.filter(|&n| n > 0 || !missing && (settled.is_some() || !(unknown || pending)))
        {
            let suffix = if partial { "+" } else { "" };
            parts.push(format!("{name} {}{suffix}", count(n, short)));
        } else if !short && (total.is_some() || usage.is_object()) {
            parts.push(format!("{name} —"));
        }
    }
    (text, parts)
}

fn issue_hint(session: &Value) -> String {
    let main = &session["main_run"];
    let code = main["delivery_error"]["code"]
        .as_str()
        .or_else(|| main["error"]["code"].as_str())
        .or_else(|| main["error_code"].as_str())
        .unwrap_or_default();
    clip(&code.replace('_', " "), 36)
}

fn attention_status(status: &str, issue: &str, room: usize) -> String {
    let cause = if issue.is_empty() {
        status.strip_prefix("Research ").unwrap_or(status)
    } else {
        issue
    };
    let detail = if issue.is_empty() {
        format!("{status} · /status")
    } else {
        format!("{status} · {issue} · /status")
    };
    if detail.width() <= room {
        detail
    } else if room >= 14 {
        format!("{} · /status", clip(cause, room - " · /status".width()))
    } else {
        "/status".to_owned()
    }
}

#[test]
fn small_headers_keep_the_action_and_never_invent_a_cause() {
    let state = "Research needs attention";
    assert_eq!(
        attention_status(state, "rate limited", 30),
        "rate limited · /status"
    );
    assert_eq!(attention_status(state, "", 30), "needs attention · /status");
    assert_eq!(attention_status(state, "", 10), "/status");
    let issue = issue_hint(&serde_json::json!({"main_run":{"error":{"code":"invalid_request"}}}));
    assert_eq!(
        attention_status(state, &issue, 90),
        "Research needs attention · invalid request · /status"
    );
}

#[test]
fn session_counts_distinguish_missing_splits_from_an_empty_cache() {
    let mut session = serde_json::json!({"usage": {
        "known_total_tokens": 21575965, "known_input_tokens": 0, "input_tokens": null,
        "known_output_tokens": 0, "output_tokens": null, "known_cache_read_tokens": 0
    }});
    let (total, fields) = token_usage(&session, true);
    assert_eq!(total, "Tokens 21.6M");
    assert_eq!(fields, ["Cache read 0"]);
    let (total, fields) = token_usage(&session, false);
    assert_eq!(total, "Tokens 21,575,965");
    assert_eq!(fields[0], "Input —");
    session["budget"] = serde_json::json!({"known_tokens_used": 22000000});
    assert_eq!(token_usage(&session, true), ("Tokens 22M".into(), vec![]));
}

#[test]
fn a_narrow_footer_preserves_the_actor_and_recovery_before_usage() {
    let session = serde_json::json!({"usage":{
        "known_total_tokens":18300, "known_input_tokens":16400, "known_output_tokens":1900
    }});
    let status = Status::new(&session);
    let active = "Research in progress · Step 2 · Explore · Constructor";
    let narrow = status.footer(41, active);
    assert!(
        narrow.contains("Step 2") && narrow.contains("Constructor") && narrow.contains("18.3k")
    );
    for width in 1..120 {
        let line = status.footer(width, active);
        assert_eq!(line.contains("In 16.4k"), line.contains("Out 1.9k"));
    }
    assert!(status
        .footer(37, "Research needs attention · /retry-step")
        .contains("/retry-step"));
    let exceeded =
        serde_json::json!({"budget":{"known_tokens_used":10001,"max_total_tokens":10000}});
    assert!(Status::new(&exceeded)
        .footer(96, "Budget exhausted")
        .contains("over by 1"));
}
