//! Recent authored work, separate from full context and provider stream reads.
use super::{directory_queries, entry};
use crate::{Harness, HarnessError, Result};
use aros_protocol::{RunEvent, RunEventKind, RunHistoryPage};
use aros_storage::{params, Connection, OptionalExtension, Row, Sql};

// Each kind seeks through the existing events_by_kind index. Limiting each
// branch before merging avoids walking older work or a long model_delta tail.
const HISTORY_KINDS: &[RunEventKind] = &[
    RunEventKind::StatusChanged, RunEventKind::InputReceived,
    RunEventKind::TurnStarted, RunEventKind::MessageAdded,
    RunEventKind::ToolStarted, RunEventKind::ToolCompleted,
    RunEventKind::UsageRecorded, RunEventKind::Completed, RunEventKind::Failed,
    RunEventKind::ModelAttemptFailed, RunEventKind::ModelChanged,
    RunEventKind::ToolRequested, RunEventKind::BudgetChanged,
    RunEventKind::ContextPolicyChanged, RunEventKind::BudgetGroupChanged,
    RunEventKind::ExecutionAdmitted, RunEventKind::ModelUpdateRequested,
];

const WORK_KINDS: &[RunEventKind] = &[
    RunEventKind::Created, RunEventKind::StatusChanged, RunEventKind::TurnStarted,
    RunEventKind::MessageAdded, RunEventKind::UsageRecorded, RunEventKind::Completed, RunEventKind::Failed,
];

enum Page {
    History,
    Forward(&'static [RunEventKind]),
}

fn candidates(postgres: bool, page: Page) -> String {
    let (run, cursor, count, through, kind) = if postgres {
        ("$1", "$2", "$3", "$4", "index_data::jsonb->>'kind'")
    } else {
        ("?1", "?2", "?3", "?4", "json_extract(event,'$.kind')")
    };
    let (kinds, range, order) = match page {
        Page::History => (HISTORY_KINDS, format!("seq<{cursor}"), "DESC"),
        Page::Forward(kinds) => (kinds, format!("seq>{cursor} AND seq<{through}"), "ASC"),
    };
    let mut branches = kinds.iter().map(|value| format!(
        "SELECT seq FROM (SELECT seq FROM events WHERE run_id={run} AND {kind}='{}' AND {range} ORDER BY seq {order} LIMIT {count}) k",
        value.as_str(),
    )).collect::<Vec<_>>().join(" UNION ALL ");
    if matches!(page, Page::Forward(_)) {
        branches.push_str(&format!(" UNION ALL SELECT seq FROM events WHERE run_id={run} AND seq={through} AND seq>{cursor}"));
    }
    // Size candidates from the record header. Casting SQLite text to a blob
    // reads every candidate body, including those outside the byte budget.
    let join = if postgres { "JOIN" } else { "CROSS JOIN" };
    format!("SELECT page.seq,octet_length(e.event) FROM (SELECT seq FROM ({branches}) kinds ORDER BY seq {order} LIMIT {count}) page {join} events e ON e.run_id={run} AND e.seq=page.seq ORDER BY page.seq {order}")
}

fn read_page(db: &Connection, id: &str, sizes: &[Row], limit: usize, max_bytes: usize) -> Result<Vec<RunEvent>> {
    let mut sequences = Vec::new();
    let mut bytes = 0_u64;
    for row in sizes.iter().take(limit) {
        let size: u64 = row.get(1)?;
        if !sequences.is_empty() && bytes.saturating_add(size) > max_bytes as u64 { break; }
        sequences.push(row.get::<_, u64>(0)?);
        bytes = bytes.saturating_add(size);
    }
    if sequences.is_empty() { return Ok(Vec::new()); }
    let keys = sequences.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let sqlite = format!("SELECT event FROM events WHERE run_id=?1 AND seq IN ({keys}) ORDER BY seq");
    let postgres = format!("SELECT event FROM events WHERE run_id=$1 AND seq IN ({keys}) ORDER BY seq");
    let rows = db.query(Sql::new("history page payloads", &sqlite, &postgres), [id])?;
    rows.into_iter().map(|row| Ok(serde_json::from_str(&row.get::<_, String>(0)?)?)).collect()
}

impl Harness {
    pub fn read_work_events(&self, id: &str, after: u64, through: u64, limit: usize, max_bytes: usize) -> Result<Vec<RunEvent>> {
        self.read_selected_events(id, after, through, limit, max_bytes, WORK_KINDS)
    }

    pub fn read_receipt_events(&self, id: &str, after: u64, through: u64, limit: usize, max_bytes: usize) -> Result<Vec<RunEvent>> {
        self.read_selected_events(id, after, through, limit, max_bytes, &[RunEventKind::ToolCompleted, RunEventKind::UsageRecorded])
    }

    fn read_selected_events(&self, id: &str, after: u64, through: u64, limit: usize, max_bytes: usize, kinds: &'static [RunEventKind]) -> Result<Vec<RunEvent>> {
        let db = self.inner.store.reader()?;
        let sizes = db.query(Sql::new("selected event candidates", &candidates(false, Page::Forward(kinds)), &candidates(true, Page::Forward(kinds))),
            params![id, after, limit.min(10_000) as i64, through])?;
        read_page(&db, id, &sizes, limit, max_bytes)
    }

    /// Newest page first; complete events within a page remain chronological.
    /// One snapshot binds directory metadata, event sizes and payloads together.
    pub fn read_history(&self, id: &str, before_seq: Option<u64>, limit: u32) -> Result<RunHistoryPage> {
        if !(1..=200).contains(&limit) || before_seq == Some(0) {
            return Err(HarnessError::InvalidRequest("history limit must be 1..200 and before_seq positive".into()));
        }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let (mut sqlite, mut postgres) = directory_queries();
        sqlite.push_str(" AND r.run_id=?1");
        postgres.push_str(" AND r.run_id=$1");
        let mut rows = db.query(Sql::new("history Run metadata", &sqlite, &postgres), [id])?;
        let run = entry(rows.pop().ok_or_else(|| HarnessError::NotFound(id.into()))?)?;
        let working_directory = db.query_row(Sql::new("history working directory",
            "SELECT json_extract(snapshot,'$.spec.working_directory') FROM runs WHERE run_id=?1",
            "SELECT snapshot::jsonb#>>'{spec,working_directory}' FROM runs WHERE run_id=$1"), [id], |row| row.get(0))?;
        let result = if before_seq.is_none() {
            let body: Option<String> = db.query_row(Sql::new("history legacy saved result",
                "SELECT body FROM run_contexts WHERE run_id=?1 AND kind='result' AND NOT EXISTS(SELECT 1 FROM events WHERE run_id=?1 AND json_extract(event,'$.kind') IN ('message_added','completed'))",
                "SELECT body FROM run_contexts WHERE run_id=$1 AND kind='result' AND NOT EXISTS(SELECT 1 FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind' IN ('message_added','completed'))"),
                [id], |row| row.get(0)).optional()?;
            body.map(|value| serde_json::from_str(&value)).transpose()?.flatten()
        } else { None };
        let before = before_seq.unwrap_or(u64::MAX).min(run.last_event_seq.saturating_add(1));
        let sizes = db.query(Sql::new("recent history candidates", &candidates(false, Page::History), &candidates(true, Page::History)),
            params![id, before, i64::from(limit) + 1])?;
        let events = read_page(&db, id, &sizes, limit as usize, 1024 * 1024)?;
        let next_before_seq = (events.len() < sizes.len()).then(|| events[0].seq);
        let leading_turn = if let Some(first) = events.first().filter(|e| e.kind != RunEventKind::TurnStarted) {
            db.query_row(Sql::new("history leading turn",
                "SELECT event FROM events WHERE run_id=?1 AND json_extract(event,'$.kind')='turn_started' AND seq<?2 ORDER BY seq DESC LIMIT 1",
                "SELECT event FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind'='turn_started' AND seq<$2 ORDER BY seq DESC LIMIT 1"),
                params![id, first.seq], |row| row.get::<_, String>(0))
                .optional()?.map(|value| serde_json::from_str(&value)).transpose()?
        } else { None };
        let tools = super::tool_history::page_tools(&db, id, &events)?;
        db.commit()?;
        Ok(RunHistoryPage { run, events, next_before_seq, leading_turn, working_directory, result,
            tools: (!tools.is_empty()).then_some(tools) })
    }
}

#[test]
fn both_page_directions_budget_utf8_bytes_and_keep_the_first_event_whole() {
    use crate::store::queries;

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(queries::BASE_SCHEMA).unwrap();
    db.execute(Sql::new("test run", "INSERT INTO runs VALUES('r','{}')", ""), []).unwrap();
    let mut total = 0;
    for seq in 1..=2 {
        let event = RunEvent {
            seq, run_id: "r".into(), kind: RunEventKind::MessageAdded,
            data: serde_json::json!({"text": "光谱🔭"}), ..Default::default()
        };
        let body = serde_json::to_string(&event).unwrap();
        total += body.len();
        db.execute(queries::INSERT_EVENT, params!["r", seq, body, "{}"]).unwrap();
    }
    let recent = candidates(false, Page::History);
    let work = candidates(false, Page::Forward(WORK_KINDS));
    let backwards = db.query(Sql::new("recent", &recent, ""), params!["r", 3, 2]).unwrap();
    let forwards = db.query(Sql::new("work", &work, ""), params!["r", 0, 2, 2]).unwrap();
    for (sizes, first) in [(backwards, 2), (forwards, 1)] {
        let page = |bytes| read_page(&db, "r", &sizes, 2, bytes).unwrap()
            .into_iter().map(|e| e.seq).collect::<Vec<_>>();
        assert_eq!(page(0), [first]);
        assert_eq!(page(total - 1), [first]);
        assert_eq!(page(total), [1, 2]);
    }
}
