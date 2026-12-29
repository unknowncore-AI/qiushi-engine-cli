use aros_control::*;
use aros_protocol::Scope;
use serde_json::json;

fn owner() -> Scope {
    Scope {
        user_id: "owner".into(),
        workspace_id: "workspace".into(),
        project_id: None,
    }
}

fn spec(id: &str, trigger: ScheduleTrigger) -> ScheduleSpec {
    ScheduleSpec {
        id: id.into(),
        scope: owner(),
        title: id.into(),
        trigger,
        enabled: true,
        target: ScheduleTarget::Research {
            operation: ResearchOperation::Task,
            payload: json!({"text":"Compare the two constructions", "template":{"model":{"model":"fixture"}}}),
        },
        ..Default::default()
    }
}

fn ms(value: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .timestamp_millis() as u64
}

fn calendar(start: &str, hour: u64, minute: u64, weekdays: Vec<u64>) -> ScheduleTrigger {
    ScheduleTrigger::Calendar {
        start_at_ms: ms(start),
        timezone: "America/New_York".into(),
        hour,
        minute,
        weekdays,
    }
}

#[test]
fn calendar_coalesces_long_recovery_without_replaying_old_occurrences() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("control.sqlite");
    let store = ScheduleStore::open(&path, owner()).unwrap();
    store
        .put(
            spec(
                "daily",
                calendar("2024-01-01T14:00:00Z", 9, 0, vec![1, 2, 3, 4, 5, 6, 7]),
            ),
            None,
            "create",
            0,
        )
        .unwrap();
    drop(store);
    let store = ScheduleStore::open(&path, owner()).unwrap();
    let now = ms("2026-01-01T14:00:00Z");
    let firing = store.claim_due(now, 10).unwrap().remove(0);
    assert_eq!(firing.scheduled_at_ms, ms("2024-01-01T14:00:00Z"));
    assert_eq!(firing.missed_intervals, 731);
    assert_eq!(
        store.get("daily").unwrap().next_due_ms,
        Some(ms("2026-01-02T14:00:00Z"))
    );
    store
        .delivered(
            &firing.id,
            firing.lease_token.as_deref().unwrap(),
            json!({"run_id":"accepted"}),
        )
        .unwrap();
    assert!(store.claim_due(now, 10).unwrap().is_empty());
    assert_eq!(store.history("daily", None, 10).unwrap().len(), 1);
}

#[test]
fn calendar_start_is_inclusive_and_fold_does_not_offer_a_second_occurrence() {
    let temp = tempfile::tempdir().unwrap();
    let store = ScheduleStore::open(temp.path().join("control.sqlite"), owner()).unwrap();
    let exact = store
        .put(
            spec("exact", calendar("2026-11-01T05:30:00Z", 1, 30, vec![7])),
            None,
            "exact",
            0,
        )
        .unwrap();
    assert_eq!(exact.next_due_ms, Some(ms("2026-11-01T05:30:00Z")));
    let after = store
        .put(
            spec(
                "after",
                calendar("2026-11-01T05:30:00.001Z", 1, 30, vec![7]),
            ),
            None,
            "after",
            0,
        )
        .unwrap();
    assert_eq!(after.next_due_ms, Some(ms("2026-11-08T06:30:00Z")));
}

#[test]
fn invalid_calendar_inputs_fail_before_persisting_a_schedule() {
    let temp = tempfile::tempdir().unwrap();
    let store = ScheduleStore::open(temp.path().join("control.sqlite"), owner()).unwrap();
    for (index, trigger) in [
        json!({"kind":"calendar","start_at_ms":0,"timezone":"Unknown/Zone","hour":9,"minute":0,"weekdays":[1]}),
        json!({"kind":"calendar","start_at_ms":0,"timezone":"UTC","hour":24,"minute":0,"weekdays":[1]}),
        json!({"kind":"calendar","start_at_ms":0,"timezone":"UTC","hour":9,"minute":60,"weekdays":[1]}),
        json!({"kind":"calendar","start_at_ms":0,"timezone":"UTC","hour":9,"minute":0,"weekdays":[]}),
        json!({"kind":"calendar","start_at_ms":0,"timezone":"UTC","hour":9,"minute":0,"weekdays":[1,1]}),
        json!({"kind":"calendar","start_at_ms":0,"timezone":"UTC","hour":9,"minute":0,"weekdays":[0]}),
        json!({"kind":"calendar","start_at_ms":0,"timezone":"UTC","hour":9,"minute":0,"weekdays":[8]}),
        json!({"kind":"calendar","start_at_ms":i64::MAX as u64,"timezone":"UTC","hour":9,"minute":0,"weekdays":[1]}),
    ].into_iter().enumerate() {
        let trigger = serde_json::from_value(trigger).unwrap();
        assert!(matches!(store.put(spec("invalid", trigger), None, &format!("invalid-{index}"), 0), Err(ControlError::Invalid(_))));
    }
    assert!(store.list(None, None, None, 10).unwrap().is_empty());
}

#[test]
fn deletion_cancels_pending_retries_survives_reopen_and_cannot_resurrect() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("control.sqlite");
    let store = ScheduleStore::open(&path, owner()).unwrap();
    let original = spec("a-deleted", ScheduleTrigger::Once { at_ms: 1 });
    store.put(original.clone(), None, "create", 0).unwrap();
    let firing = store.claim_due(1, 1).unwrap().remove(0);
    store
        .retry(
            &firing.id,
            firing.lease_token.as_deref().unwrap(),
            "response lost",
            1,
        )
        .unwrap();
    assert!(matches!(
        store.delete("a-deleted", 2, "wrong", 2),
        Err(ControlError::Conflict(_))
    ));
    let deleted = store.delete("a-deleted", 1, "delete", 2).unwrap();
    assert_eq!(deleted.deleted_at_ms, Some(2));
    assert!(!deleted.spec.enabled);
    assert_eq!(deleted.next_due_ms, None);
    assert_eq!(store.delete("a-deleted", 1, "delete", 3).unwrap(), deleted);
    assert!(store.put(original, Some(2), "resurrect-put", 3).is_err());
    assert!(store
        .set_enabled("a-deleted", true, 2, "resurrect-enabled", 3)
        .is_err());
    store
        .put(
            spec("b-visible", ScheduleTrigger::Once { at_ms: 1_000_000 }),
            None,
            "visible",
            0,
        )
        .unwrap();
    drop(store);
    let store = ScheduleStore::open(&path, owner()).unwrap();
    assert_eq!(store.get("a-deleted").unwrap(), deleted);
    assert_eq!(
        store.list(None, None, None, 1).unwrap()[0].spec.id,
        "b-visible"
    );
    assert!(store.claim_due(100_000, 10).unwrap().is_empty());
    let history = store.history("a-deleted", None, 10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, FiringState::Cancelled);
    assert_eq!(history[0].id, firing.id);
}

#[test]
fn deletion_preserves_accepted_history_and_cancels_unclaimed_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = ScheduleStore::open(temp.path().join("control.sqlite"), owner()).unwrap();
    store
        .put(
            spec(
                "accepted",
                ScheduleTrigger::Interval {
                    start_at_ms: 1,
                    every_ms: 1000,
                },
            ),
            None,
            "create",
            0,
        )
        .unwrap();
    let firing = store.claim_due(1, 1).unwrap().remove(0);
    let accepted = store
        .delivered(
            &firing.id,
            firing.lease_token.as_deref().unwrap(),
            json!({"session_id":"S1","message_id":"M1","run_id":"R1"}),
        )
        .unwrap();
    store.delete("accepted", 1, "delete", 2).unwrap();
    store
        .put(
            spec("unclaimed", ScheduleTrigger::Once { at_ms: 1000 }),
            None,
            "create-once",
            0,
        )
        .unwrap();
    store.delete("unclaimed", 1, "delete-once", 2).unwrap();
    assert!(store.claim_due(100_000, 10).unwrap().is_empty());
    assert_eq!(store.history("accepted", None, 10).unwrap(), vec![accepted]);
    assert!(store.history("unclaimed", None, 10).unwrap().is_empty());
}
