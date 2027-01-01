//! Original input at a particular Run boundary. A replacement context is read
//! from its committed command, never from the evolving Run or a later archive.
use crate::{Harness, HarnessError, Result};
use aros_storage::{params, OptionalExtension, Sql};
use serde_json::{json, Value};

const INITIAL: Sql<'static> = Sql::new(
    "initial Run messages",
    "SELECT rowid,octet_length(body) FROM run_contexts WHERE run_id=?1 AND kind='initial'",
    "SELECT substring(convert_to(body,'UTF8') FROM $2 FOR $3) FROM run_contexts WHERE run_id=$1 AND kind='initial'",
);

// Restrict later reads to actual inputs. Only a context change needs the
// command ID decoded from the event. Ordinary messages can be very large.
const LATER: Sql<'static> = Sql::new(
    "admitted Run input",
    r#"SELECT e.rowid,octet_length(e.event),NULL FROM events e
       WHERE run_id=?1 AND seq=?2
         AND json_extract(coalesce(index_data,event),'$.kind') IN ('message_added','input_received')
         AND json_extract(coalesce(index_data,event),'$.data.message.role') IN ('user','system','developer')
       UNION ALL
       SELECT c.rowid,octet_length(c.request),1 FROM events e
       JOIN command_receipts c ON c.command_id=json_extract(e.event,'$.data.command_id')
       WHERE e.run_id=?1 AND e.seq=?2 AND json_extract(coalesce(e.index_data,e.event),'$.kind')='context_changed'"#,
    r#"SELECT CASE
        WHEN index_data::jsonb->>'kind' IN ('message_added','input_received')
            AND index_data::jsonb#>>'{data,message,role}' IN ('user','system','developer')
            THEN substring(convert_to(event,'UTF8') FROM $2 FOR $3)
        WHEN index_data::jsonb->>'kind'='context_changed' THEN (
            SELECT substring(convert_to(request,'UTF8') FROM $2 FOR $3) FROM command_receipts
            WHERE command_id=e.event::jsonb#>>'{data,command_id}')
        END FROM events e WHERE run_id=$1 AND seq=$4"#,
);

impl Harness {
    /// Offsets count UTF-8 bytes in the saved JSON. A character limit lets
    /// clients request even a single Unicode scalar without splitting it.
    pub fn input_page(
        &self,
        id: &str,
        event: Option<u64>,
        offset: u32,
        limit: u32,
    ) -> Result<Value> {
        if !(1..=32768).contains(&limit)
            || offset >= i32::MAX as u32 - 4 * limit
            || event.is_some_and(|seq| seq == 0 || seq > i64::MAX as u64)
        {
            return Err(HarnessError::InvalidRequest(
                "Invalid input event, offset or page size".into(),
            ));
        }
        let missing = || HarnessError::NotFound("No saved input at this Run boundary".into());
        let invalid =
            || HarnessError::InvalidRequest("Use the offset from the previous input page".into());
        let start = offset as usize;
        let count = 4 * limit as usize + 1;
        let mut db = self.inner.store.reader()?;
        let bytes: Vec<u8> = if db.is_postgres() {
            match event {
                None => db
                    .query_row(INITIAL, params![id, start + 1, count], |r| r.get(0))
                    .optional()?,
                Some(seq) => db
                    .query_row(LATER, params![id, start + 1, count, seq], |r| r.get(0))
                    .optional()?
                    .flatten(),
            }
            .ok_or_else(missing)?
        } else {
            // SQLite substr(TEXT) materializes the entire cell and counts
            // characters from the beginning again on every page.
            let tx = db.snapshot_transaction()?;
            let (table, column, row, size): (_, _, i64, usize) = match event {
                None => tx
                    .query_row(INITIAL, [id], |r| {
                        Ok(("run_contexts", "body", r.get(0)?, r.get(1)?))
                    })
                    .optional()?,
                Some(seq) => tx
                    .query_row(LATER, params![id, seq], |r| {
                        let (table, column) = if r.get::<_, Option<i64>>(2)?.is_some() {
                            ("command_receipts", "request")
                        } else {
                            ("events", "event")
                        };
                        Ok((table, column, r.get(0)?, r.get(1)?))
                    })
                    .optional()?,
            }
            .ok_or_else(missing)?;
            if start >= size {
                return Err(invalid());
            }
            let slice = tx.sqlite_cell_bytes(table, column, row, start, count.min(size - start))?;
            tx.commit()?;
            slice
        };
        let text = match std::str::from_utf8(&bytes) {
            Ok("") => return Err(invalid()),
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && bytes.len() == count => {
                std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| invalid())?
            }
            Err(_) => return Err(invalid()),
        };
        let end = text
            .char_indices()
            .nth(limit as usize)
            .map_or(text.len(), |(end, _)| end);
        Ok(
            json!({"text": &text[..end], "offset": offset, "next_offset": (end < bytes.len()).then_some(start+end),
                  "offset_unit": "bytes", "media_type": "application/json"}),
        )
    }
}

#[cfg(all(test, unix))]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(test)]
mod tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use aros_protocol::*;
    use aros_storage::StoreConfig;
    use std::sync::Arc;

    fn verify(storage: StoreConfig) {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("work"), root.path().join("exec")).unwrap(),
        );
        let open = || {
            Harness::open_with_storage(
                root.path().join("runs.sqlite"),
                executor.clone(),
                Default::default(),
                storage.clone(),
            )
            .unwrap()
        };
        let h = open();
        let id = "spectra";
        let goal = Message::text("goal", MessageRole::User, "λ🔬\n\"\\\0".repeat(2200));
        h.submit_run(RunSpec {
            run_id: id.into(),
            model: ModelConfig {
                base_url: "http://127.0.0.1:9".into(),
                model: "unused".into(),
                ..Default::default()
            },
            scope: Scope {
                user_id: "user".into(),
                workspace_id: "workspace".into(),
                ..Default::default()
            },
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            messages: vec![goal.clone()],
            ..Default::default()
        })
        .unwrap();
        h.pause(id).unwrap();
        let user = Message::text("extra", MessageRole::User, "复核 λ🔬\n");
        let received = h
            .input_command(
                id,
                InputRequest {
                    message: user.clone(),
                    command_id: "append".into(),
                    expected_revision: None,
                },
            )
            .unwrap()
            .last_event_seq;
        h.apply_inputs(id).unwrap();
        let applied = h.get_run(id).unwrap().last_event_seq;
        let mut updates = vec![];
        for name in ["refocus", "finish"] {
            let message = Message::text(name, MessageRole::User, name);
            let response = h
                .update_context_command(
                    id,
                    ContextUpdateRequest {
                        messages: vec![message.clone()],
                        command_id: name.into(),
                        source_ref: format!("checkpoint/{name}"),
                        initial_context_refresh: None,
                        expected_revision: None,
                    },
                )
                .unwrap();
            updates.push((response.last_event_seq, message));
        }
        let correction = Message::text("correct", MessageRole::User, "Use 612 nm");
        h.send_input(id, correction.clone()).unwrap();
        let queued = h
            .send_input(id, Message::text("later", MessageRole::User, "Repeat fit"))
            .unwrap();
        let selection = ContextUpdateRequest {
            messages: vec![correction],
            command_id: "select-correction".into(),
            source_ref: "checkpoint/correction".into(),
            ..Default::default()
        };
        h.update_context_command(id, selection.clone()).unwrap();
        h.update_context_command(id, selection).unwrap();
        drop(h);
        let h = open();
        let events = h.read_events(id, queued.last_event_seq, 10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data["applied_input_ids"], json!(["correct"]));
        h.apply_inputs(id).unwrap();
        let resumed = h.get_run(id).unwrap().messages;
        assert_eq!(
            resumed
                .iter()
                .map(|m| m.message_id.as_str())
                .collect::<Vec<_>>(),
            ["correct", "later"]
        );
        let read = |event, limit| {
            let mut raw = String::new();
            loop {
                let page = h.input_page(id, event, raw.len() as u32, limit).unwrap();
                let part = page["text"].as_str().unwrap();
                assert!(part.chars().count() <= limit as usize && !part.is_empty());
                raw.push_str(part);
                if page["next_offset"].is_null() {
                    break;
                }
                assert_eq!(page["next_offset"], raw.len());
            }
            serde_json::from_str::<Value>(&raw).unwrap()
        };
        assert_eq!(read(None, 513), json!([goal]));
        for seq in [received, applied] {
            assert_eq!(read(Some(seq), 3)["data"]["message"], json!(user));
        }
        for (seq, message) in updates {
            assert_eq!(read(Some(seq), 7)["request"]["messages"], json!([message]));
        }
        let mid = serde_json::to_string(&[goal]).unwrap().find('🔬').unwrap() + 1;
        assert!(h.input_page(id, None, mid as u32, 1).is_err());
        assert!(h.input_page(id, Some(1), 0, 1).is_err());
        assert!(h.input_page("missing", Some(received), 0, 1).is_err());
    }

    #[test]
    fn sqlite_retains_inputs_after_replacement_and_reopen() {
        verify(StoreConfig::default());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
    fn postgres_retains_inputs_after_replacement_and_reopen() {
        use aros_storage::{BackendConfig, PostgresConfig, TlsMode};
        let pg = postgres::Pg::launch();
        let reference = "AROS_INPUT_PAGE_FIXTURE";
        std::env::set_var(
            reference,
            format!(
                "host=localhost port={} user=aros_fixture dbname=postgres",
                pg.port
            ),
        );
        verify(StoreConfig {
            namespace: "input_pages".into(),
            backend: BackendConfig::Postgres(PostgresConfig {
                connection_ref: reference.into(),
                tls_mode: TlsMode::VerifyFull,
                tls_ca_file: Some(pg.directory.path().join("server.crt")),
                connect_timeout_ms: 3000,
                operation_timeout_ms: 10000,
            }),
        });
    }
}
