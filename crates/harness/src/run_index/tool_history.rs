//! Read saved tool calls without hydrating Run context or tool I/O.
use super::*;
use aros_storage::{params, Connection, OptionalExtension, Row};

fn text_field(postgres: bool, field: &str) -> String {
    let (kind, value) = if postgres {
        let path = field.replace('.', ",").replace("[0]", ",0");
        (format!("jsonb_typeof(t.index_data::jsonb#>'{{{path}}}')='string'"),
         format!("t.index_data::jsonb#>>'{{{path}}}'"))
    } else {
        (format!("json_type(t.call,'$.{field}')='text'"), format!("json_extract(t.call,'$.{field}')"))
    };
    format!("CASE WHEN {kind} THEN SUBSTR({value},1,240) END")
}

const SQLITE_TOOL_ERROR: &str =
    "COALESCE(json_extract(t.index_data,'$.is_error'),json_extract(t.result,'$.is_error'))";

fn projection(postgres: bool, sequence: &str) -> String {
    // SQLite keeps old rows without an index. Only those rows need the
    // original call and result. A missing title is normal on indexed calls.
    let name = if postgres { "t.index_data::jsonb->>'name_json'" } else {
        "COALESCE(json_extract(t.index_data,'$.name'),json_extract(t.call,'$.name'))"
    };
    let title = if postgres { "t.index_data::jsonb->>'title_json'".into() } else {
        let fields = ["query", "queries[0]", "question", "request", "title", "path", "url", "sources[0]", "sources[0].url", "sources[0].path"]
            .iter().map(|key| text_field(false, &format!("arguments.{key}"))).collect::<Vec<_>>().join(",");
        format!("CASE WHEN json_type(t.index_data,'$.title_json') IS NULL THEN COALESCE({fields}) \
            ELSE json_extract(json_extract(t.index_data,'$.title_json'),'$') END")
    };
    let error = if postgres { "(t.index_data::jsonb->>'is_error')::boolean" }
        else { SQLITE_TOOL_ERROR };
    let action = if postgres { text_field(true, "arguments.action") } else {
        format!("CASE WHEN json_type(t.index_data,'$.arguments.action') IS NULL THEN {} \
            ELSE SUBSTR(json_extract(t.index_data,'$.arguments.action'),1,240) END", text_field(false, "arguments.action"))
    };
    format!("{sequence},t.run_id,t.turn_id,t.tool_call_id,{name},{action},{title},t.status,{error}")
}

fn entries(rows: Vec<Row>, postgres: bool) -> Result<Vec<RunToolHistoryEntry>> {
    let decode = |value: String| -> Result<String> {
        if postgres { Ok(serde_json::from_str(&value)?) } else { Ok(value) }
    };
    rows.into_iter().map(|row| Ok(RunToolHistoryEntry {
        sequence: row.get(0)?, run_id: row.get(1)?, turn_id: row.get(2)?, tool_call_id: row.get(3)?,
        name: decode(row.get(4)?)?, action: row.get(5)?,
        title: row.get::<_, Option<String>>(6)?.map(&decode).transpose()?,
        status: row.get(7)?, is_error: row.get(8)?,
    })).collect()
}

pub(super) fn page_tools(db: &Connection, run_id: &str, events: &[RunEvent]) -> Result<Vec<RunToolHistoryEntry>> {
    let ids = events.iter().filter_map(|event| match event.kind {
        RunEventKind::ToolCompleted => event.data.get("result")?.get("tool_call_id"),
        RunEventKind::MessageAdded => event.data.get("message")?.get("tool_call_id"),
        _ => None,
    }).filter_map(serde_json::Value::as_str).collect::<std::collections::BTreeSet<_>>();
    if ids.is_empty() { return Ok(Vec::new()); }
    let count = ids.len();
    let query = |postgres| {
        let parameter = |index| if postgres { format!("${index}") } else { format!("?{index}") };
        let keys = (2..=count+1).map(parameter).collect::<Vec<_>>().join(",");
        let sequence = if postgres { "t.row_order" } else { "t.rowid" };
        format!("SELECT {} FROM tool_calls t WHERE t.run_id={} AND t.tool_call_id IN ({keys}) ORDER BY {sequence}",
            projection(postgres, sequence), parameter(1))
    };
    let mut parameters = vec![Cell::Text(run_id.into())];
    parameters.extend(ids.into_iter().map(|id| Cell::Text(id.into())));
    entries(db.query(Sql::new("history tool identities", &query(false), &query(true)), parameters)?, db.is_postgres())
}

fn listing(postgres: bool, named: bool, exclude_observers: bool, count: u32) -> String {
    // The store upgrades old snapshots and keeps messages/results in separate
    // tables. This join reads only Run metadata; named pages seek tools_by_name.
    let parameter = |index| if postgres { format!("${index}") } else { format!("?{index}") };
    let field = |path: &str| if postgres {
        format!("r.snapshot::jsonb#>>'{{spec,{}}}'", path.replace('.', ","))
    } else { format!("json_extract(r.snapshot,'$.spec.{path}')") };
    let name = if postgres { "t.index_data::jsonb->>'name_json'" } else { "json_extract(t.call,'$.name')" };
    let sequence = if postgres { "t.row_order" } else { "t.rowid" };
    let filter = if named { format!(" AND {name}={}", parameter(5)) } else { String::new() };
    let observers = if exclude_observers {
        format!(" AND COALESCE({},'standalone')<>'observer'", field("domain.kind"))
    } else { String::new() };
    let scope = format!("{}={} AND {}={} AND {}={}",
        field("scope.user_id"), parameter(1), field("scope.workspace_id"), parameter(2),
        field("domain.session_id"), parameter(3));
    if !postgres {
        // Read the newest calls in sequence order, but bound the work spent on
        // other sessions. Below the cutoff, start from this session's Runs.
        // Both halves share one SQLite snapshot and disjoint cursor ranges.
        let scope = format!("{scope}{observers}");
        let recent = if named { "INDEXED BY tools_by_name" } else { "" };
        let older = if named { "tools_statistics" } else { "tools_by_run" };
        return format!("WITH edge AS MATERIALIZED (
            SELECT t.rowid AS low FROM tool_calls t {recent} WHERE t.rowid<?4{filter}
            ORDER BY t.rowid DESC LIMIT 1 OFFSET {probe}),
          hits AS MATERIALIZED (
            SELECT t.rowid AS sequence FROM tool_calls t {recent} CROSS JOIN runs r ON r.run_id=t.run_id
            WHERE t.rowid<?4 AND t.rowid>COALESCE((SELECT low FROM edge),0){filter} AND {scope}
            ORDER BY t.rowid DESC LIMIT {count}),
          page AS (
            SELECT sequence FROM hits UNION ALL
            SELECT t.rowid AS sequence FROM runs r CROSS JOIN tool_calls t INDEXED BY {older} ON t.run_id=r.run_id
            WHERE (SELECT count(*) FROM hits)<{count} AND t.rowid<=(SELECT low FROM edge) AND {scope}{filter}
            ORDER BY sequence DESC LIMIT {count})
          SELECT {fields} FROM page JOIN tool_calls t ON t.rowid=page.sequence ORDER BY page.sequence DESC",
            probe=count * 8, fields=projection(false, "page.sequence"));
    }
    let candidates = format!("SELECT {sequence} AS sequence,t.tool_call_id FROM tool_calls t JOIN runs r ON r.run_id=t.run_id \
        WHERE {scope} AND {sequence}<{}{filter}{observers} ORDER BY {sequence} DESC LIMIT {count}", parameter(4));
    format!("SELECT {} \
        FROM ({candidates}) page JOIN tool_calls t ON t.tool_call_id=page.tool_call_id ORDER BY page.sequence DESC",
        projection(postgres, "page.sequence"))
}

fn statistics(postgres: bool, named: bool, exclude_observers: bool) -> String {
    let parameter = |index| if postgres { format!("${index}") } else { format!("?{index}") };
    let field = |path: &str| if postgres {
        format!("r.snapshot::jsonb#>>'{{spec,{}}}'", path.replace('.', ","))
    } else { format!("json_extract(r.snapshot,'$.spec.{path}')") };
    let name = if postgres { "t.index_data::jsonb->>'name_json'" } else { "json_extract(t.call,'$.name')" };
    let filter = if named { format!(" AND {name}={}", parameter(4)) } else { String::new() };
    let observers = if exclude_observers {
        format!(" AND COALESCE({},'standalone')<>'observer'", field("domain.kind"))
    } else { String::new() };
    let scoped = format!("SELECT r.run_id FROM runs r WHERE {}={} AND {}={} AND {}={}{observers}",
        field("scope.user_id"), parameter(1), field("scope.workspace_id"), parameter(2),
        field("domain.session_id"), parameter(3));
    let tools = if !postgres && named { "tool_calls t INDEXED BY tools_statistics" } else { "tool_calls t" };
    // A GROUP BY aggregate can spool the whole result before testing the
    // error flag. Filter first using the same compact field as the list.
    let error = if postgres { "(t.index_data::jsonb->>'is_error')::boolean=true".into() }
        else { format!("{SQLITE_TOOL_ERROR}=1") };
    let counts = |extra: &str| format!("SELECT t.run_id,t.status,COUNT(*) AS count \
        FROM scoped s JOIN {tools} ON t.run_id=s.run_id WHERE 1=1{filter}{extra} GROUP BY t.run_id,t.status");
    format!("WITH scoped AS ({scoped}), totals AS ({}), errors AS ({}) \
        SELECT totals.run_id,totals.status,totals.count,COALESCE(errors.count,0) \
        FROM totals LEFT JOIN errors ON errors.run_id=totals.run_id AND errors.status=totals.status",
        counts(""), counts(&format!(" AND {error}")))
}

impl Harness {
    pub fn tool_statistics(&self, query: &RunToolStatisticsQuery) -> Result<RunToolStatistics> {
        if [&query.user_id, &query.workspace_id, &query.session_id].iter().any(|s| s.trim().is_empty())
            || query.name.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(HarnessError::InvalidRequest("Tool statistics require a research scope and a nonempty tool name".into()));
        }
        let mut parameters = vec![Cell::Text(query.user_id.clone()), Cell::Text(query.workspace_id.clone()),
            Cell::Text(query.session_id.clone())];
        let sqlite = statistics(false, query.name.is_some(), query.exclude_observers);
        let postgres = statistics(true, query.name.is_some(), query.exclude_observers);
        let connection = self.inner.store.reader()?;
        if let Some(name) = &query.name {
            parameters.push(Cell::Text(if connection.is_postgres() { serde_json::to_string(name)? } else { name.clone() }));
        }
        let rows = connection.query(Sql::new("saved tool statistics", &sqlite, &postgres), parameters)?;
        let mut runs = std::collections::BTreeMap::<String, ToolCallStatistics>::new();
        for row in rows {
            let value = runs.entry(row.get(0)?).or_default();
            let count: u64 = row.get(2)?;
            value.total += count;
            // An error result is still a returned/completed call, not a new status.
            value.errors += row.get::<_, u64>(3)?;
            value.statuses.insert(row.get(1)?, count);
        }
        Ok(RunToolStatistics { runs })
    }

    pub fn tool_history(&self, query: &RunToolHistoryQuery) -> Result<RunToolHistoryPage> {
        let limit = query.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) || query.before == Some(0)
            || [&query.user_id, &query.workspace_id, &query.session_id].iter().any(|s| s.trim().is_empty())
            || query.name.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(HarnessError::InvalidRequest("Tool history requires a research scope, limit 1..100 and a positive cursor".into()));
        }
        let mut parameters = vec![Cell::Text(query.user_id.clone()), Cell::Text(query.workspace_id.clone()),
            Cell::Text(query.session_id.clone()), Cell::Integer(query.before.unwrap_or(i64::MAX as u64).min(i64::MAX as u64) as i64)];
        let sqlite = listing(false, query.name.is_some(), query.exclude_observers, limit + 1);
        let postgres = listing(true, query.name.is_some(), query.exclude_observers, limit + 1);
        let connection = self.inner.store.reader()?;
        if let Some(name) = &query.name {
            parameters.push(Cell::Text(if connection.is_postgres() { serde_json::to_string(name)? } else { name.clone() }));
        }
        let mut rows = connection.query(Sql::new("saved tool history page", &sqlite, &postgres), parameters)?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let items = entries(rows, connection.is_postgres())?;
        let next_before = if more { items.last().map(|item| item.sequence) } else { None };
        Ok(RunToolHistoryPage { items, next_before })
    }

    pub fn read_tool_call(&self, run_id: &str, tool_call_id: &str) -> Result<RunToolRecord> {
        let connection = self.inner.store.reader()?;
        let row = connection.query_row(Sql::new("saved tool call and result",
            "SELECT t.turn_id,t.status,t.call,t.result,json_extract(r.snapshot,'$.spec.working_directory') \
                FROM tool_calls t JOIN runs r ON r.run_id=t.run_id WHERE t.run_id=?1 AND t.tool_call_id=?2",
            "SELECT t.turn_id,t.status,t.call,t.result,r.snapshot::jsonb#>>'{spec,working_directory}' \
                FROM tool_calls t JOIN runs r ON r.run_id=t.run_id WHERE t.run_id=$1 AND t.tool_call_id=$2"),
            params![run_id, tool_call_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?, row.get::<_, Option<String>>(4)?)))
            .optional()?.ok_or_else(|| HarnessError::NotFound(tool_call_id.into()))?;
        Ok(RunToolRecord { run_id: run_id.into(), turn_id: row.0, status: row.1,
            call: serde_json::from_str(&row.2)?, result: row.3.map(|s| serde_json::from_str(&s)).transpose()?,
            working_directory: row.4.unwrap_or_else(|| ".".into()) })
    }
}

impl Harness {
    /// Project a canonical one-block result without loading its text. The
    /// callback sees an empty string in its place and can read any interval
    /// of the original JSON string (escaped bytes, excluding its quotes).
    /// None asks the caller to use the existing complete-record reader.
    pub fn project_tool_text<T>(
        &self,
        run_id: &str,
        call_id: &str,
        project: impl FnOnce(RunToolRecord, usize, usize, Option<&[(usize, usize)]>, &dyn Fn(usize, usize) -> Result<Vec<u8>>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut db = self.inner.store.reader()?;
        let tx = db.snapshot_transaction()?;
        let meta = tx.query_row(Sql::new("indexed text tool",
            "SELECT t.rowid,t.turn_id,t.status,t.call,t.index_data,octet_length(t.result),
                    json_extract(r.snapshot,'$.spec.working_directory')
             FROM tool_calls t JOIN runs r ON r.run_id=t.run_id
             WHERE t.run_id=?1 AND t.tool_call_id=?2 AND json_extract(t.index_data,'$.text_bytes') IS NOT NULL",
            "SELECT t.row_order,t.turn_id,t.status,t.call,t.index_data,octet_length(t.result),
                    r.snapshot::jsonb#>>'{spec,working_directory}'
             FROM tool_calls t JOIN runs r ON r.run_id=t.run_id
             WHERE t.run_id=$1 AND t.tool_call_id=$2 AND t.index_data::jsonb ? 'text_bytes'"),
            params![run_id, call_id], |r| Ok((r.get::<_, i64>(0)?, r.get(1)?, r.get(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, usize>(5)?,
                r.get::<_, Option<String>>(6)?))).optional()?;
        let Some((row, turn_id, status, call, index, size, directory)) = meta else {
            tx.commit()?;
            return Ok(None);
        };
        #[derive(Deserialize)]
        struct TextIndex {
            text_bytes: usize,
            text_positions: Option<Vec<(usize, usize)>>,
            is_error: bool,
            execution_json: Option<String>,
        }
        let index: TextIndex = serde_json::from_str(&index)?;
        let result = ToolResult {
            tool_call_id: call_id.into(),
            content: vec![ContentBlock::Text { text: String::new() }],
            is_error: index.is_error,
            execution_id: index.execution_json.as_deref().map(serde_json::from_str).transpose()?,
            assets: vec![],
        };
        let template = serde_json::to_string(&result)?;
        let Some((prefix, _)) = template.split_once(r#""text":"""#) else { return Ok(None) };
        let start = prefix.len() + r#""text":""#.len();
        let Some(encoded) = size.checked_sub(template.len()).filter(|n| *n >= index.text_bytes)
            else { return Ok(None) };
        let record = RunToolRecord {
            run_id: run_id.into(), turn_id, status, call: serde_json::from_str(&call)?,
            result: Some(result), working_directory: directory.unwrap_or_else(|| ".".into()),
        };
        let out = project(record, index.text_bytes, encoded, index.text_positions.as_deref(), &|offset, count| {
            if offset > encoded || count > encoded - offset {
                return Err(HarnessError::InvalidRequest("Outside the saved result".into()));
            }
            if tx.is_postgres() {
                Ok(tx.query_row(Sql::new("saved result bytes", "",
                    "SELECT substring(convert_to(result,'UTF8') FROM $3 FOR $4)
                     FROM tool_calls WHERE run_id=$1 AND tool_call_id=$2"),
                    params![run_id, call_id, start + offset + 1, count], |r| r.get(0))?)
            } else {
                Ok(tx.sqlite_cell_bytes("tool_calls", "result", row, start + offset, count)?)
            }
        })?;
        tx.commit()?;
        Ok(out)
    }
}

#[test]
fn sqlite_tool_pages_cross_busy_sessions_without_skipping_the_cutoff() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::store::queries::BASE_SCHEMA).unwrap();
    db.execute_batch(Sql::new("interleaved histories", r#"
        INSERT INTO runs(run_id,snapshot) VALUES
          ('main','{"spec":{"scope":{"user_id":"u","workspace_id":"w"},"domain":{"session_id":"s"}}}'),
          ('busy','{"spec":{"scope":{"user_id":"u","workspace_id":"w"},"domain":{"session_id":"other"}}}'),
          ('peer','{"spec":{"scope":{"user_id":"u","workspace_id":"w"},"domain":{"session_id":"s","kind":"observer"}}}');
        INSERT INTO turns(turn_id,run_id,ordinal,status,request)
            SELECT run_id,run_id,1,'tools','{}' FROM runs;
        WITH RECURSIVE numbers(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM numbers WHERE i<18),
          calls AS (SELECT i,CASE WHEN i IN (1,2,18) THEN 'main' WHEN i=17 THEN 'peer' ELSE 'busy' END AS owner
                    FROM numbers)
        INSERT INTO tool_calls(rowid,tool_call_id,run_id,turn_id,position,call,status)
            SELECT i,'call-'||i,owner,owner,i,'{"name":"knowledge"}','completed' FROM calls;
        INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,status)
            VALUES ('latest','main','main',19,'{"name":"read"}','pending');
    "#, "")).unwrap();
    let page = |before, named, exclude| {
        let sql = listing(false, named, exclude, 2);
        let mut args = vec![Cell::Text("u".into()), Cell::Text("w".into()), Cell::Text("s".into()),
                            Cell::Integer(before)];
        if named { args.push(Cell::Text("knowledge".into())); }
        db.query(Sql::new("history", &sql, ""), args).unwrap().into_iter()
            .map(|row| row.get::<_, u64>(0).unwrap()).collect::<Vec<_>>()
    };
    assert_eq!(page(20, true, true), [18, 2]);
    assert_eq!(page(18, true, true), [2, 1]);
    assert_eq!(page(2, true, true), [1]);
    assert_eq!(page(20, false, true), [19, 18]);
    assert_eq!(page(19, false, true), [18, 2]);
    assert_eq!(page(20, true, false), [18, 17]);
}

#[test]
fn sqlite_counts_indexed_and_legacy_errors_in_their_original_status() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::store::queries::BASE_SCHEMA).unwrap();
    db.execute_batch(Sql::new("fixture tools", r#"
        INSERT INTO runs(run_id,snapshot) VALUES('r',
            '{"spec":{"scope":{"user_id":"u","workspace_id":"w"},"domain":{"session_id":"s"}}}');
        INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES('t','r',1,'tools','{}');
        INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,status,result,index_data) VALUES
            ('a','r','t',0,'{"name":"read"}','completed','{"is_error":true}',NULL),
            ('b','r','t',1,'{"name":"read"}','completed','{"is_error":false}','{"is_error":false}'),
            ('c','r','t',2,'{"name":"write"}','completed','{"is_error":true}','{"is_error":true}'),
            ('d','r','t',3,'{"name":"read"}','external',NULL,'{"is_error":null}');
    "#, "")).unwrap();
    let counts = |args: &[&str]| {
        let sql = statistics(false, args.len() == 4, true);
        db.query(Sql::new("tool counts", &sql, ""), args.iter().map(|v| Cell::Text((*v).into())).collect::<Vec<_>>()).unwrap()
            .into_iter().map(|r| (
                r.get::<_, String>(1).unwrap(), r.get::<_, u64>(2).unwrap(), r.get::<_, u64>(3).unwrap(),
            )).collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(counts(&["u", "w", "s"]),
        [("completed".into(), 3, 2), ("external".into(), 1, 0)].into());
    assert_eq!(counts(&["u", "w", "s", "read"]),
        [("completed".into(), 2, 1), ("external".into(), 1, 0)].into());
}
