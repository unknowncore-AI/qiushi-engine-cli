//! Operating facts travel with an existing input or tool result. Admission
//! retains the sent block so later requests preserve their original prefix.
mod legacy;
use crate::{budgets, Harness, Result};
use aros_protocol::{ContentBlock, DomainKind, Message, MessageRole, RunSnapshot, UsageSummary};
use serde_json::{json, Value};

pub(crate) const USAGE_EXTENSION: &str = "_aros_runtime_usage";
fn usage(value: &UsageSummary, limit: Option<u64>) -> Value {
    let mut result = json!({});
    if let Some(limit) = limit {
        result["max_total_tokens"] = json!(limit);
        if let Some(total) = value.total_tokens {
            result["remaining_tokens"] = json!(limit.saturating_sub(total));
        } else {
            result["remaining_tokens_upper_bound"] =
                json!(limit.saturating_sub(value.known_total_tokens));
        }
    }
    result
}

// Announce actual limit changes and successively tighter remaining headroom.
// Finalization supplies the closing instruction at its own boundary.
fn notice_due(previous: Option<&Value>, current: &Value) -> bool {
    for scope in ["run", "shared"] {
        for (limit, remaining, upper_bound) in [
            ("max_total_tokens", "remaining_tokens", "remaining_tokens_upper_bound"),
            ("max_turns", "turns_remaining", "turns_remaining"),
        ] {
            let before = previous.map(|facts| &facts[scope]).unwrap_or(&Value::Null);
            let after = &current[scope];
            let old_limit = before[limit].as_u64();
            let new_limit = after[limit].as_u64();
            if old_limit != new_limit { return true; }
            if new_limit.is_none() { continue; }
            let old_exact = before[remaining].as_u64();
            let new_exact = after[remaining].as_u64();
            if old_exact.is_some() != new_exact.is_some() { return true; }
            let old = old_exact.or_else(|| before[upper_bound].as_u64());
            let new = new_exact.or_else(|| after[upper_bound].as_u64());
            if let Some(new) = new {
                if old.is_none_or(|old| new > old || (new < old && new <= old / 2)) {
                    return true;
                }
            }
        }
    }
    false
}

fn append_facts(message: &mut Message, facts: Value) {
    // Structured adapters keep facts separate from the tool's original result.
    message.provider_extensions.insert(
        USAGE_EXTENSION.into(),
        json!({"content_index": message.content.len(), "facts": facts}),
    );
    message.content.push(ContentBlock::Text {
        text: format!("\nRuntime usage observation\n{facts}"),
    });
}

/// Attach one advisory to a fresh input. Never change an admitted prefix,
/// interrupt an output continuation, or request a handoff from a dialogue branch.
pub(crate) fn advise_long_context(snapshot: &mut RunSnapshot, input: u64, added_usage: bool) -> bool {
    if input < 250_000 || snapshot.finalization.is_some() || snapshot.spec.finalization.is_none()
    {
        return false;
    }
    let advice = match snapshot.spec.domain.kind {
        DomainKind::ResearchStep => "Refocus on the current goal and latest corrections. Follow a productive line through. If a fresh perspective would help more, pass the key findings and opening forward in the Meta-Trace.",
        DomainKind::Spirit if !snapshot.spec.messages.last().is_some_and(|message| {
            message.provider_extensions.get("aros").is_some_and(|v| v["observation"] == "dialogue_branch")
        }) => "Revisit the goal and latest corrections. When refreshing your own Session memory, retain the goal, key judgments and changes that still need follow-up. Let Core take the lead when it can proceed.",
        _ => return false,
    };
    if snapshot.messages.iter().rev().any(|m| m.provider_extensions.get(USAGE_EXTENSION)
        .is_some_and(|v| v["facts"].get("long_context").is_some()))
    {
        return false;
    }
    let Some(message) = snapshot.messages.last_mut() else { return false };
    if !matches!(message.role, MessageRole::User | MessageRole::Tool)
        || (!added_usage && message.provider_extensions.contains_key(USAGE_EXTENSION))
        || crate::output_continuation::runtime_instruction(message)
    {
        return false;
    }
    // Merge any budget notice prepared for the same turn into the same block.
    let mut facts = if let Some(usage) = message.provider_extensions.remove(USAGE_EXTENSION) {
        message.content.pop();
        usage["facts"].clone()
    } else {
        json!({})
    };
    facts["estimated_input_tokens"] = json!(input);
    facts["long_context"] = json!(advice);
    append_facts(message, facts);
    true
}

// Compare the original tool content, without budget observations added at admission.
fn repeated_observation(messages: &[Message]) -> Option<(&str, usize, bool)> {
    fn exchange(pair: &[Message]) -> Option<(&str, &Value, &[ContentBlock], bool)> {
        let [request, response] = pair else { return None };
        let [call] = request.tool_calls.as_slice() else { return None };
        if request.role != MessageRole::Assistant || response.role != MessageRole::Tool
            || response.tool_call_id.as_ref() != Some(&call.tool_call_id)
        {
            return None;
        }
        let mut content = response.content.as_slice();
        if let Some(observation) = response.provider_extensions.get(USAGE_EXTENSION) {
            content = content.get(..observation["content_index"].as_u64()? as usize)?;
        }
        let failed = response.provider_extensions.get("is_error") == Some(&Value::Bool(true));
        Some((&call.name, &call.arguments, content, failed))
    }

    let mut pairs = messages.rchunks_exact(2);
    let last = exchange(pairs.next()?)?;
    // A deliberate wait may legitimately return the same pending status.
    if matches!(last.0, "wait" | "job.wait") || last.1.get("action").and_then(Value::as_str) == Some("wait") {
        return None;
    }
    // Look back only far enough to distinguish the fourth repeat from later ones.
    let count = 1 + pairs.take(4).take_while(|pair| exchange(pair) == Some(last)).count();
    matches!(count, 2 | 4).then_some((last.0, count, last.3))
}

impl Harness {
    pub(crate) fn add_usage_observation(
        &self,
        snapshot: &mut RunSnapshot,
    ) -> Result<bool> {
        let messages = &mut snapshot.messages;
        let Some(message) = messages
            .last()
            .filter(|message| matches!(message.role, MessageRole::User | MessageRole::Tool))
        else {
            return Ok(false);
        };
        // A retry/reconfigured route may reuse the same trailing input. The
        // observation already sent with it is immutable historical context.
        if message.provider_extensions.contains_key(USAGE_EXTENSION) {
            return Ok(false);
        }
        let domain = &snapshot.spec.domain;
        let repeated = if snapshot.finalization.is_none() && domain.kind == DomainKind::ResearchTask
            && (domain.id.starts_with("ttcs:") || domain.id.starts_with("knowledge:"))
        {
            repeated_observation(messages)
        } else { None };
        let previous = messages.iter().rev().find_map(|message| {
            message.provider_extensions.get(USAGE_EXTENSION).and_then(|value| value.get("facts"))
                .filter(|facts| facts.get("run").is_some() || facts.get("shared").is_some())
        });
        if snapshot.spec.budget.max_total_tokens.is_none()
            && snapshot.spec.budget.max_turns.is_none()
            && snapshot.spec.budget_group_id.is_none()
            && previous.is_none()
            && repeated.is_none()
        {
            return Ok(false);
        }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let mut run = if snapshot.spec.budget.max_total_tokens.is_some() {
            usage(&budgets::run_usage(&db, &snapshot.spec.run_id)?, snapshot.spec.budget.max_total_tokens)
        } else {
            json!({})
        };
        if let Some(limit) = snapshot.spec.budget.max_turns {
            run["max_turns"] = json!(limit);
            run["turns_remaining"] = json!(limit.saturating_sub(snapshot.turn_count));
        }
        let mut facts = json!({"run":run});
        if let Some(id) = &snapshot.spec.budget_group_id {
            let group = budgets::group_snapshot(&db, id)?;
            facts["shared"] = usage(&group.usage, group.max_total_tokens);
        }
        db.commit()?;
        if let Some((tool, 4, _)) = repeated {
            facts["unchanged_calls"] = json!(4);
            facts["tool"] = json!(tool);
        } else if let Some((_, _, failed)) = repeated {
            let advice = if failed {
                "This call failed twice for the same reason. Check what took effect before retrying. Correct the cause or try another approach. If blocked, return what you have and what needs to change."
            } else {
                "The same call returned the same content twice. Continue if the next step can change the finding. If an experiment is pending, wait for it. Otherwise return what is established and what remains open."
            };
            facts["repeated_observation"] = json!(advice);
        } else if !notice_due(previous, &facts) {
            return Ok(false);
        }
        if let Some(previous) = previous {
            // A lifted limit must be explicit: historical notices stay intact.
            for scope in ["run", "shared"] {
                for limit in ["max_total_tokens", "max_turns"] {
                    if previous[scope][limit].as_u64().is_some() && facts[scope][limit].is_null() {
                        if facts[scope].is_null() { facts[scope] = json!({}); }
                        facts[scope][limit] = json!("unlimited");
                    }
                }
            }
        }
        let message = messages.last_mut().expect("trailing input exists");
        append_facts(message, facts);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_tool_returns_give_one_reminder_without_confusing_admission_facts_with_data() {
        let pair = |id: &str, path: &str, value: &str| {
            let mut call = Message::text(format!("request-{id}"), MessageRole::Assistant, "");
            call.tool_calls.push(aros_protocol::ToolCall {
                tool_call_id: id.into(), name: "read".into(), arguments: json!({"path":path}),
                ..Default::default()
            });
            let mut result = Message::text(format!("result-{id}"), MessageRole::Tool, value);
            result.tool_call_id = Some(id.into());
            [call, result]
        };
        let mut messages = pair("first", "raw", "42").to_vec();
        append_facts(&mut messages[1], json!({"run":{"turns_remaining":10}}));
        assert_eq!(repeated_observation(&messages), None);
        messages.extend(pair("second", "raw", "42"));
        assert_eq!(repeated_observation(&messages), Some(("read", 2, false)));
        messages.extend(pair("third", "raw", "42"));
        assert_eq!(repeated_observation(&messages), None);
        messages.extend(pair("fourth", "raw", "42"));
        assert_eq!(repeated_observation(&messages), Some(("read", 4, false)));
        messages.extend(pair("fifth", "raw", "42"));
        assert_eq!(repeated_observation(&messages), None);
        messages.extend(pair("control", "other", "42"));
        assert_eq!(repeated_observation(&messages), None);
        messages.extend(pair("changed", "other", "43"));
        assert_eq!(repeated_observation(&messages), None);
        let mut failed = pair("failed", "other", "43");
        failed[1].provider_extensions.insert("is_error".into(), json!(true));
        messages.extend(failed);
        assert_eq!(repeated_observation(&messages), None);
        let mut retry = pair("retry", "other", "43");
        retry[1].provider_extensions.insert("is_error".into(), json!(true));
        messages.extend(retry);
        assert_eq!(repeated_observation(&messages), Some(("read", 2, true)));
        messages.extend(pair("succeeded", "other", "43"));
        assert_eq!(repeated_observation(&messages), None);
        let mut waiting = pair("poll", "raw", "pending");
        waiting[0].tool_calls[0].arguments = json!({"action":"wait"});
        assert_eq!(repeated_observation(&[waiting.clone(), waiting].concat()), None);
    }

    #[test]
    fn spirit_can_refresh_its_own_memory_without_forcing_a_handoff() {
        let mut snapshot = RunSnapshot::default();
        snapshot.spec.domain.kind = DomainKind::Spirit;
        snapshot.spec.finalization = Some(Default::default());
        snapshot.messages.push(Message::text("new", MessageRole::User, "Use the new data."));
        assert!(!advise_long_context(&mut snapshot, 249_999, false));
        assert!(advise_long_context(&mut snapshot, 250_000, false));
        let facts = &snapshot.messages[0].provider_extensions[USAGE_EXTENSION]["facts"];
        assert!(facts["long_context"].as_str().unwrap().contains("Session memory"));
        let messages = snapshot.messages.clone();
        assert!(!advise_long_context(&mut snapshot, 260_000, false));
        assert_eq!(messages, snapshot.messages);
    }

    #[test]
    fn long_context_advice_only_merges_into_new_usage() {
        let mut snapshot = RunSnapshot::default();
        snapshot.spec.domain.kind = DomainKind::ResearchStep;
        snapshot.spec.finalization = Some(Default::default());
        let mut message = Message::text("new", MessageRole::User, "Use the new data.");
        append_facts(&mut message, json!({"run":{"turns_remaining":3}}));
        snapshot.messages.push(message.clone());
        assert!(!advise_long_context(&mut snapshot, 250_000, false));
        assert_eq!(snapshot.messages[0], message);
        assert!(advise_long_context(&mut snapshot, 250_000, true));
        let facts = &snapshot.messages[0].provider_extensions[USAGE_EXTENSION]["facts"];
        assert_eq!(facts["run"]["turns_remaining"], 3);
        assert!(facts.get("long_context").is_some());
        assert_eq!(snapshot.messages[0].content.len(), message.content.len());
    }

    #[test]
    fn incomplete_usage_reports_only_a_remaining_upper_bound() {
        let mut summary = UsageSummary {
            known_total_tokens: 80,
            total_tokens: Some(80),
            ..Default::default()
        };
        assert_eq!(usage(&summary, Some(100))["remaining_tokens"], 20);
        summary.total_tokens = None;
        summary.unknown_attempt_ids.push("unreported".into());
        let observed = usage(&summary, Some(100));
        assert!(observed.get("remaining_tokens").is_none());
        assert_eq!(observed["remaining_tokens_upper_bound"], 20);
        assert!(observed.get("unknown_attempts").is_none());
        assert!(observed.get("known_total_tokens").is_none());
        assert!(usage(&summary, None)
            .get("remaining_tokens_upper_bound")
            .is_none());
    }

    #[test]
    fn allowances_update_at_meaningful_headroom_changes() {
        let facts = |turns| json!({"run":{"max_turns":16,"turns_remaining":turns}});
        assert!(!notice_due(None, &json!({"run":{}})));
        assert!(notice_due(None, &facts(16)));
        assert!(!notice_due(Some(&facts(16)), &facts(15)));
        assert!(!notice_due(Some(&facts(16)), &facts(9)));
        assert!(notice_due(Some(&facts(16)), &facts(8)));
        assert!(!notice_due(Some(&facts(8)), &facts(7)));
        assert!(notice_due(Some(&facts(8)), &facts(4)));
        assert!(notice_due(Some(&facts(1)), &facts(0)));
        assert!(notice_due(Some(&facts(8)), &json!({"run":{}})));
        assert!(notice_due(Some(&facts(8)), &json!({"run":{"max_turns":24,"turns_remaining":16}})));
    }

    #[test]
    fn shared_and_incomplete_allowances_remain_visible() {
        let exact = json!({"run":{},"shared":{"max_total_tokens":1000,"remaining_tokens":800}});
        let uncertain = json!({"run":{},"shared":{"max_total_tokens":1000,"remaining_tokens_upper_bound":800}});
        assert!(notice_due(None, &exact));
        assert!(notice_due(Some(&exact), &uncertain));
        assert!(notice_due(Some(&uncertain), &exact));
        let exhausted = json!({"run":{},"shared":{"max_total_tokens":1000,"remaining_tokens":0}});
        assert!(notice_due(Some(&exact), &exhausted));
        assert!(notice_due(Some(&exact), &json!({"run":{}})));
    }
}
