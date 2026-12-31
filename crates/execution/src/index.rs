//! Rebuildable ordering index; request/receipt files remain execution authority.
use crate::{storage, ExecutionError, LocalExecutor, Result};
use aros_protocol::{
    ExecutionPage, ExecutionReceipt, ExecutionRequest, ExecutionStatus, JobExecutionInfo, JobPage,
    JobReservation,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io, path::Path, time::Duration};

const INDEX_TIMEOUT: Duration = Duration::from_secs(5);

fn sql(error: rusqlite::Error) -> ExecutionError {
    io::Error::other(error.to_string()).into()
}
fn request_info(request: &ExecutionRequest) -> Result<String> {
    let program = request
        .command
        .first()
        .and_then(|path| path.rsplit(['/', '\\']).next())
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 255
                && !name.contains(char::is_control)
                && !name.contains(char::is_whitespace)
        });
    Ok(serde_json::to_string(&JobExecutionInfo {
        program: program.map(str::to_owned),
        requested: request.resources.clone(),
        ..Default::default()
    })?)
}

fn invalid() -> ExecutionError {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid execution page size or cursor",
    )
    .into()
}
pub(crate) fn open(state: &Path) -> Result<Connection> {
    let mut db = Connection::open(state.join("execution-index.sqlite3")).map_err(sql)?;
    db.busy_timeout(INDEX_TIMEOUT).map_err(sql)?;
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS execution_order (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, run_id TEXT); CREATE INDEX IF NOT EXISTS execution_run_order ON execution_order(run_id,seq); CREATE TABLE IF NOT EXISTS index_meta (version INTEGER PRIMARY KEY);").map_err(sql)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql)?;
    let columns = tx
        .prepare("PRAGMA table_info(execution_order)")
        .map_err(sql)?
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sql)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sql)?;
    if !columns.iter().any(|column| column == "terminal") {
        tx.execute_batch(
            "ALTER TABLE execution_order ADD COLUMN terminal INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(sql)?;
    }
    if !columns.iter().any(|column| column == "request_info") {
        tx.execute_batch("ALTER TABLE execution_order ADD COLUMN request_info TEXT;")
            .map_err(sql)?;
    }
    if !columns.iter().any(|column| column == "container_id") {
        tx.execute_batch("ALTER TABLE execution_order ADD COLUMN container_id TEXT;")
            .map_err(sql)?;
    }
    tx.execute_batch("CREATE INDEX IF NOT EXISTS execution_active_run ON execution_order(run_id,seq) WHERE terminal=0;").map_err(sql)?;
    let migrated = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM index_meta WHERE version=1)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql)?;
    if !migrated {
        // This one-time import also permits deleting/rebuilding a damaged index.
        // Future pages never scan the directory or decode unrelated receipts.
        for entry in fs::read_dir(state.join("executions"))? {
            let path = entry?.path().join("request.json");
            if path.is_file() {
                let request: ExecutionRequest = storage::read_json(&path)?;
                tx.execute(
                    "INSERT OR IGNORE INTO execution_order(id,run_id,request_info) VALUES(?1,?2,?3)",
                    params![request.execution_id, request.run_id, request_info(&request)?],
                )
                .map_err(sql)?;
            }
        }
        tx.execute("INSERT INTO index_meta(version) VALUES(1)", [])
            .map_err(sql)?;
    }
    tx.commit().map_err(sql)?;
    Ok(db)
}
#[derive(Serialize, Deserialize)]
struct Cursor {
    seq: u64,
    run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_backend: Option<String>,
}
impl LocalExecutor {
    pub fn execution_ids_with_prefix(
        &self,
        prefix: &str,
        limit: Option<usize>,
    ) -> Result<Vec<String>> {
        let db = self.index.lock().unwrap();
        let mut statement = db
            .prepare(
                "SELECT id FROM execution_order WHERE id>=?1 AND id<?2 ORDER BY seq DESC LIMIT ?3",
            )
            .map_err(sql)?;
        let rows = statement
            .query_map(
                params![
                    prefix,
                    format!("{prefix}\u{7f}"),
                    limit.map(|value| value as i64).unwrap_or(-1)
                ],
                |row| row.get(0),
            )
            .map_err(sql)?;
        rows.collect::<std::result::Result<_, _>>().map_err(sql)
    }

    /// Current admitted operations only. A product-wide drain reuses this
    /// existing active index and original receipts, including human terminals.
    pub fn active_execution_ids(&self) -> Result<Vec<String>> {
        let ids = {
            let db = self.index.lock().unwrap();
            let mut query = db.prepare("SELECT id FROM execution_order WHERE terminal=0 ORDER BY seq").map_err(sql)?;
            let rows = query.query_map([], |row| row.get::<_, String>(0)).map_err(sql)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(sql)?
        };
        let mut active = Vec::new();
        let mut finished = Vec::new();
        for id in ids {
            if let Some(receipt) = self.receipt_observed(&id)? {
                if receipt.status.is_terminal() {
                    finished.push(id);
                } else if receipt.status != aros_protocol::ExecutionStatus::Unknown { active.push(id); }
            }
        }
        self.record_terminal_ids(&finished)?;
        Ok(active)
    }

    /// Indexed original Run ownership, including work whose Run has ended.
    /// The terminal bit is only a monotone, rebuildable hint learned from a
    /// real terminal receipt. Rebuilding this index restores every row as a
    /// candidate; the request/receipt files remain the sole execution authority.
    pub fn owned_execution_ids(&self, runs: &[String]) -> Result<Vec<(String, String)>> {
        if runs.is_empty() { return Ok(Vec::new()); }
        let db = self.index.lock().unwrap();
        let mut result = Vec::new();
        for chunk in runs.chunks(400) {
            let sql_text = format!("SELECT id,run_id FROM execution_order WHERE terminal=0 AND run_id IN ({}) ORDER BY seq", vec!["?"; chunk.len()].join(","));
            let mut query = db.prepare(&sql_text).map_err(sql)?;
            result.extend(
                query
                    .query_map(rusqlite::params_from_iter(chunk), |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .map_err(sql)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(sql)?,
            );
        }
        Ok(result)
    }

    /// Complete active set for already-authorized Run identities, with no
    /// output bytes or remote transport waits and no dependence on UI pages.
    pub fn active_owned_receipts(
        &self,
        runs: &[String],
    ) -> Result<Vec<(String, String, Option<ExecutionReceipt>)>> {
        let mut result = Vec::new();
        let mut finished = Vec::new();
        for (id, run) in self.owned_execution_ids(runs)? {
            let receipt = self.receipt_observed(&id)?;
            if receipt
                .as_ref()
                .is_some_and(|receipt| receipt.status.is_terminal())
            {
                finished.push(id);
            } else if receipt.is_some() || self.execution_dir(&id)?.join("request.json").exists() {
                // A row written before request registration was interrupted
                // before native launch. Admitted Harness tool calls are still
                // represented separately even before this durable registration.
                result.push((id, run, receipt));
            }
        }
        self.record_terminal_ids(&finished)?;
        Ok(result)
    }

    // Read authoritative receipts outside the index lock. A drain can find
    // thousands of completed jobs, so commit their hints in bounded batches.
    fn record_terminal_ids(&self, ids: &[String]) -> Result<()> {
        for batch in ids.chunks(512) {
            let names = serde_json::to_string(batch)?;
            self.index.lock().unwrap().execute(
                "UPDATE execution_order SET terminal=1 WHERE terminal=0 AND id IN (SELECT value FROM json_each(?1))",
                [names],
            ).map_err(sql)?;
        }
        Ok(())
    }

    pub(crate) fn index_request(&self, request: &ExecutionRequest) -> Result<()> {
        self.index
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO execution_order(id,run_id,request_info) VALUES(?1,?2,?3)
                 ON CONFLICT(id) DO UPDATE SET run_id=excluded.run_id,request_info=excluded.request_info,container_id=NULL",
                params![request.execution_id, request.run_id, request_info(request)?],
            )
            .map_err(sql)?;
        Ok(())
    }

    // This optional lookup key never participates in launch or control. A busy
    // or rebuilt index leaves usage unavailable rather than delaying the job.
    #[cfg(target_os = "linux")]
    pub(crate) fn index_container(&self, request: &ExecutionRequest, container: &str) {
        let Some(run) = &request.run_id else { return };
        let Ok(db) = self.index.try_lock() else { return };
        if db.busy_timeout(Duration::ZERO).is_err() {
            return;
        }
        let _ = db.execute(
            "UPDATE execution_order SET container_id=?3
             WHERE id=?1 AND run_id=?2 AND terminal=0 AND container_id IS NULL",
            params![request.execution_id, run, container],
        );
        let _ = db.busy_timeout(INDEX_TIMEOUT);
    }

    /// Only consult the work already selected for this page. Full requests can contain large inputs.
    pub fn job_details(&self, page: &JobPage) -> Result<BTreeMap<String, JobExecutionInfo>> {
        let jobs = page
            .items
            .iter()
            .map(|job| (&job.execution_id, &job.origin_run_id, job.receipt.as_ref()))
            .chain(
                page.active_executions
                    .iter()
                    .map(|job| (&job.execution_id, &job.origin_run_id, job.receipt.as_ref())),
            );
        let mut details = BTreeMap::new();
        for (id, run, receipt) in jobs {
            if details.contains_key(id) {
                continue;
            }
            let Some((value, container)) = self
                .index
                .lock()
                .unwrap()
                .prepare_cached(
                    "SELECT request_info,container_id FROM execution_order WHERE id=?1 AND run_id=?2",
                )
                .map_err(sql)?
                .query_row(params![id, run], |row| {
                    Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .optional()
                .map_err(sql)?
            else {
                continue;
            };
            let mut info: JobExecutionInfo = value
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            info.reservation =
                self.job_reservation(id, receipt.and_then(|r| r.resources.as_ref()))?;
            if info.reservation == Some(JobReservation::Reserved)
                && receipt.is_some_and(|r| {
                    r.execution_id == *id
                        && r.run_id.as_ref() == Some(run)
                        && matches!(r.status, ExecutionStatus::Running | ExecutionStatus::Paused)
                })
            {
                info.container_memory_bytes =
                    container.as_deref().and_then(|id| self.container_memory(id));
            }
            if info != JobExecutionInfo::default() {
                details.insert(id.clone(), info);
            }
        }
        Ok(details)
    }

    /// Stable ascending registration order. `after` is a durable, filter-bound
    /// opaque cursor; it survives host restart and never replays an execution.
    /// Returns latest persisted receipts. Remote observation runs independently
    /// so one slow backend cannot delay the page or unrelated local work.
    pub fn list(
        &self,
        run_id: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<ExecutionPage> {
        self.list_receipts(run_id, None, limit, after)
    }

    pub fn list_terminals(
        &self,
        backend_id: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<ExecutionPage> {
        self.list_receipts(
            None,
            Some(backend_id.unwrap_or(&self.options.policy.default_backend)),
            limit,
            after,
        )
    }

    fn list_receipts(
        &self,
        run_id: Option<&str>,
        terminal_backend: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<ExecutionPage> {
        if limit == 0 || limit > 1000 {
            return Err(invalid());
        }
        let mut seq = match after {
            None => 0,
            Some(value) => {
                let cursor: Cursor =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?)
                        .map_err(|_| invalid())?;
                if cursor.run_id.as_deref() != run_id || cursor.terminal_backend.as_deref() != terminal_backend {
                    return Err(invalid());
                }
                cursor.seq
            }
        };
        let mut receipts = Vec::new();
        // Index rows written before request persistence may be uncommitted
        // reservations after a crash. Skip these without losing pagination.
        loop {
            let rows: Vec<(u64, String)> = {
                let db = self.index.lock().unwrap();
                let (query, filter) = match (run_id, terminal_backend) {
                    (_, Some(_)) => ("SELECT seq,id FROM execution_order WHERE seq>?1 AND run_id IS NULL AND terminal=0 AND ?2 IS NULL ORDER BY seq LIMIT ?3", None),
                    (Some(id), None) => ("SELECT seq,id FROM execution_order WHERE seq>?1 AND run_id=?2 ORDER BY seq LIMIT ?3",Some(id)),
                    (None, None) => ("SELECT seq,id FROM execution_order WHERE seq>?1 AND ?2 IS NULL ORDER BY seq LIMIT ?3",None),
                };
                let mut statement = db.prepare(query).map_err(sql)?;
                let rows = statement
                    .query_map(params![seq, filter, (limit + 1) as u64], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .map_err(sql)?;
                rows.collect::<std::result::Result<_, _>>().map_err(sql)?
            };
            if rows.is_empty() {
                return Ok(ExecutionPage {
                    receipts,
                    next_after: None,
                });
            }
            for (current, id) in rows {
                if terminal_backend.is_some() {
                    let directory = self.execution_dir(&id)?;
                    if !directory.join("request.json").is_file()
                        || !matches!(self.execution_io(&directory)?, crate::process::ExecutionIo::Terminal { .. })
                    {
                        seq = current;
                        continue;
                    }
                }
                if let Some(receipt) = self.receipt_observed(&id)? {
                    if let Some(backend) = terminal_backend {
                        if receipt.status.is_terminal() || receipt.run_id.is_some() || receipt.tool_call_id.is_some()
                            || receipt.backend_id.as_deref().unwrap_or("local") != backend
                        {
                            seq = current;
                            continue;
                        }
                    }
                    if receipts.len() == limit {
                        return Ok(ExecutionPage {
                            receipts,
                            next_after: Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(
                                &Cursor {
                                    seq,
                                    run_id: run_id.map(str::to_owned),
                                    terminal_backend: terminal_backend.map(str::to_owned),
                                },
                            )?)),
                        });
                    }
                    receipts.push(receipt);
                }
                seq = current;
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn a_busy_index_skips_optional_container_ids_and_keeps_existing_bindings() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let executor = LocalExecutor::open(root.path().join("workspace"), &state).unwrap();
    let request = ExecutionRequest {
        execution_id: "calc".into(),
        run_id: Some("run".into()),
        ..Default::default()
    };
    executor.index_request(&request).unwrap();
    let writer = Connection::open(state.join("execution-index.sqlite3")).unwrap();
    let recorded = || {
        writer.query_row("SELECT container_id FROM execution_order WHERE id='calc'", [], |row| {
            row.get::<_, Option<String>>(0)
        }).unwrap()
    };
    let id = "c".repeat(64);
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    executor.index_container(&request, &id);
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(recorded(), None);
    let timeout: u64 = executor.index.lock().unwrap()
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0)).unwrap();
    assert_eq!(timeout, INDEX_TIMEOUT.as_millis() as u64);
    executor.index_container(&request, &id);
    executor.index_container(&request, &"b".repeat(64));
    assert_eq!(recorded(), Some(id));
}
