use aros_control::*;
use aros_protocol::Scope;
use serde_json::json;
use std::sync::{Arc, Barrier};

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
        session_id: None,
        title: "Scheduled research".into(),
        trigger,
        target: ScheduleTarget::Research {
            operation: ResearchOperation::CreateSession,
            payload: json!({"goal":"Check a bounded claim"}),
        },
        enabled: true,
    }
}

#[test]
fn reboot_coalesces_missed_intervals_and_retries_the_same_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("control.sqlite");
    let store = ScheduleStore::open(&path, owner()).unwrap();
    store
        .put(
            spec("once", ScheduleTrigger::Once { at_ms: 1000 }),
            None,
            "create-once",
            0,
        )
        .unwrap();
    store
        .put(
            spec(
                "interval",
                ScheduleTrigger::Interval {
                    start_at_ms: 1000,
                    every_ms: 1000,
                },
            ),
            None,
            "create-interval",
            0,
        )
        .unwrap();
    assert_eq!(store.next_wake_at_ms().unwrap(), Some(1000));
    let first = store.claim_due(5500, 10).unwrap();
    assert_eq!(first.len(), 2);
    let recurring = first
        .iter()
        .find(|f| f.schedule_id == "interval")
        .unwrap()
        .clone();
    assert_eq!(recurring.missed_intervals, 4);
    assert_eq!(store.get("interval").unwrap().next_due_ms, Some(6000));
    let once = first.iter().find(|f| f.schedule_id == "once").unwrap();
    store
        .delivered(
            &once.id,
            once.lease_token.as_ref().unwrap(),
            json!({"session_id":"created"}),
        )
        .unwrap();
    drop(store);
    let store = ScheduleStore::open(&path, owner()).unwrap();
    assert_eq!(store.next_wake_at_ms().unwrap(), Some(65_500));
    assert!(store.claim_due(65_499, 10).unwrap().is_empty());
    let retry = store.claim_due(65_500, 10).unwrap();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].id, recurring.id);
    assert_eq!(retry[0].attempts, 2);
    assert_eq!(store.next_wake_at_ms().unwrap(), Some(125_500));
    assert_eq!(retry[0].command_id(), recurring.command_id());
    assert!(store
        .delivered(
            &recurring.id,
            recurring.lease_token.as_ref().unwrap(),
            json!({})
        )
        .is_err());
    store
        .delivered(
            &retry[0].id,
            retry[0].lease_token.as_ref().unwrap(),
            json!({"run_id":"durable"}),
        )
        .unwrap();
    assert_eq!(store.next_wake_at_ms().unwrap(), Some(6000));
    let next = store.claim_due(65_501, 10).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].scheduled_at_ms, 6000);
    assert_eq!(next[0].missed_intervals, 59);
    assert_ne!(next[0].id, recurring.id);
    assert_eq!(store.history("once", None, 10).unwrap().len(), 1);
}

#[test]
fn dropping_control_owners_releases_the_database_observation_connection() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("control.sqlite");
    let first = ScheduleStore::open(&path, owner()).unwrap();
    let second = ScheduleStore::open(&path, owner()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    drop(first);
    drop(second);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.busy_timeout(std::time::Duration::ZERO).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if connection.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get::<_, String>(0)).is_ok_and(|mode| mode == "delete") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "a dropped Control owner retained a SQLite reader");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn pause_edit_scope_and_concurrent_claims_preserve_admitted_identities() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("control.sqlite");
    let store = ScheduleStore::open(&path, owner()).unwrap();
    let value = spec("one", ScheduleTrigger::Once { at_ms: 1000 });
    let original = store.put(value.clone(), None, "create", 0).unwrap();
    assert_eq!(
        store.put(value.clone(), None, "create", 900).unwrap(),
        original
    );
    let pause = store.set_enabled("one", false, 1, "pause", 500).unwrap();
    assert!(store.claim_due(2000, 1).unwrap().is_empty());
    store
        .set_enabled("one", true, pause.revision, "resume", 2000)
        .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let store = store.clone();
        let barrier = barrier.clone();
        tasks.push(std::thread::spawn(move || {
            barrier.wait();
            store.claim_due(2000, 1).unwrap()
        }));
    }
    let claims: Vec<_> = tasks.into_iter().flat_map(|t| t.join().unwrap()).collect();
    assert_eq!(claims.len(), 1);
    store
        .delivered(
            &claims[0].id,
            claims[0].lease_token.as_ref().unwrap(),
            json!({}),
        )
        .unwrap();
    let mut revised = value;
    revised.title = "Changed title".into();
    store.put(revised, Some(3), "edit", 2100).unwrap();
    assert!(store.claim_due(2200, 1).unwrap().is_empty());
    let mut forged = spec("forged", ScheduleTrigger::Once { at_ms: 0 });
    forged.scope.user_id = "other".into();
    assert!(matches!(
        store.put(forged, None, "other", 0),
        Err(ControlError::Scope)
    ));
    let mut other = owner();
    other.user_id = "another".into();
    assert!(matches!(
        ScheduleStore::open(&path, other),
        Err(ControlError::Scope)
    ));
}

#[test]
fn pending_response_retry_survives_pause_without_rearming_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = ScheduleStore::open(temp.path().join("c.sqlite"), owner()).unwrap();
    store
        .put(
            spec("one", ScheduleTrigger::Once { at_ms: 1000 }),
            None,
            "create",
            0,
        )
        .unwrap();
    let claim = store.claim_due(1000, 1).unwrap().remove(0);
    store
        .retry(
            &claim.id,
            claim.lease_token.as_ref().unwrap(),
            "response lost",
            1000,
        )
        .unwrap();
    assert_eq!(store.next_wake_at_ms().unwrap(), Some(3000));
    store.set_enabled("one", false, 1, "pause", 1100).unwrap();
    assert_eq!(store.next_wake_at_ms().unwrap(), None);
    assert!(store.claim_due(10_000, 1).unwrap().is_empty());
    store.set_enabled("one", true, 2, "resume", 10_000).unwrap();
    assert_eq!(store.next_wake_at_ms().unwrap(), Some(3000));
    assert_eq!(store.claim_due(10_000, 1).unwrap()[0].id, claim.id);
}
