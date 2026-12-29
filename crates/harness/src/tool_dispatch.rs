//! Same-Turn admission over the existing tool ledger. Only in-flight futures
//! and conflict claims live here; receipts and recovery keep their old owners.
use super::{tool_error, ToolProgress};
use crate::{store::emit, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    task::JoinSet,
};

#[cfg(test)]
#[path = "tool_dispatch/failure_tests.rs"]
mod failure_tests;

const BASE_IN_FLIGHT: usize = 8;
const MAX_LONG_WAITERS: usize = 4;

// Spare capacity for bounded workspace reads is shared across all Runs in the
// process. A busy reader cannot consume another Run's ordinary dispatch slots.
fn read_capacity() -> &'static Semaphore {
    static READS: std::sync::OnceLock<Semaphore> = std::sync::OnceLock::new();
    READS.get_or_init(|| Semaphore::new(std::thread::available_parallelism().map_or(1, usize::from)))
}

fn light_read(context: &super::ToolContext, call: &ToolCall) -> bool {
    if crate::file_tools::reading::external(call, &context.tools, &context.external_tools)
        || !context.tools.iter().any(|tool| tool.name == call.name)
        || context.allowed_tools.as_ref().is_some_and(|names| !names.contains(&call.name))
    {
        return false;
    }
    match super::builtin_name(&call.name) {
        "list_files" | "glob" | "grep" | "search" => call.arguments.get("ref").is_none(),
        "read_file" => {
            call.arguments.get("ref").is_none()
                && call.arguments.get("pages").is_none()
                && call.arguments["path"].as_str().is_some_and(|path| {
                    call.arguments["format"].as_str()
                        .unwrap_or_else(|| crate::file_tools::reading::path_format(path)) == "text"
                })
        }
        "files" => call.arguments["action"].as_str() == Some("find"),
        "job" => {
            matches!(
                call.arguments["action"].as_str(),
                Some("help" | "software" | "backends" | "resources" | "status" | "output" | "collect")
            ) || (call.arguments["action"].as_str() == Some("environments")
                && call.arguments["refresh"].as_bool() != Some(true))
        }
        _ => false,
    }
}

#[derive(Clone)]
enum Resource {
    File(PathBuf),
    ReadOutsideScope(PathBuf),
    Shell,
    RemoteFile(crate::remote_tool::FileLocation),
    Job(String),
    Mcp(String),
}
#[derive(Clone)]
struct Claim {
    resource: Resource,
    write: bool,
}
impl Claim {
    fn conflicts(&self, other: &Self) -> bool {
        if !self.write && !other.write {
            return false;
        }
        match (&self.resource, &other.resource) {
            (Resource::Shell, Resource::Shell | Resource::File(_))
            | (Resource::File(_), Resource::Shell) => true,
            (Resource::File(a) | Resource::ReadOutsideScope(a),
             Resource::File(b) | Resource::ReadOutsideScope(b)) => overlaps(a, b),
            (Resource::RemoteFile(a), Resource::RemoteFile(b)) => a.overlaps(b),
            (Resource::Job(a), Resource::Job(b)) | (Resource::Mcp(a), Resource::Mcp(b)) => a == b,
            _ => false,
        }
    }
}
enum State {
    Queued,
    Active(Option<SemaphorePermit<'static>>),
    Done,
    Suspended(ToolProgress),
}
struct Entry {
    call: ToolCall,
    turn: String,
    position: i64,
    state: State,
    claims: Vec<Claim>,
    long_wait: bool,
}

/// Resolve aliases without creating paths. Pending claims are recomputed after
/// earlier mutations, so a shell that changes a symlink cannot leave stale locks.
/// Also follow dangling symlinks (bounded to 40 hops) so a read through an
/// existing symlink cannot overtake an earlier write creating its target.
fn canonical_prefix(path: &Path) -> (PathBuf, bool) {
    canonical_prefix_bounded(path, 0)
}

fn canonical_prefix_bounded(path: &Path, depth: usize) -> (PathBuf, bool) {
    if let Ok(resolved) = path.canonicalize() {
        let direct = depth == 0 && resolved == path;
        return (resolved, direct);
    }
    let Some(parent) = path.parent() else {
        return (path.to_owned(), false);
    };
    if depth < 40 {
        if let Ok(target) = std::fs::read_link(path) {
            // Resolve links before parent traversals in their targets.
            return canonical_prefix_bounded(&parent.join(target), depth + 1);
        }
    }
    let mut prefix = canonical_prefix_bounded(parent, depth).0;
    match path.components().next_back() {
        Some(std::path::Component::Normal(name)) => prefix.push(name),
        Some(std::path::Component::ParentDir) => { prefix.pop(); }
        _ => {}
    }
    (prefix, false)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn claim_path(path: &Path) -> PathBuf {
    path_key(canonical_prefix(path).0)
}

fn path_key(path: PathBuf) -> PathBuf {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use unicode_normalization::UnicodeNormalization;
        // Include not-yet-created names in alias matching. Case-sensitive
        // volumes may serialize distinct case variants, never unrelated files.
        path.to_string_lossy().nfd().flat_map(char::to_uppercase).collect::<String>().into()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    path
}

fn file_claim(resolved: PathBuf, direct: bool, write: bool, shell_roots: Option<&[PathBuf]>) -> Claim {
    // A scoped process can still read the whole workspace.
    let key = path_key(resolved);
    let resource = if !write && direct && shell_roots.is_some_and(|roots| !roots.iter().any(|root| overlaps(root, &key))) {
        Resource::ReadOutsideScope(key)
    } else {
        Resource::File(key)
    };
    Claim { resource, write }
}

fn claims(
    harness: &Harness,
    id: &str,
    directory: &str,
    call: &ToolCall,
    shell_roots: Option<&[PathBuf]>,
) -> Result<Vec<Claim>> {
    let workspace = harness.inner.executor.workspace();
    let root = workspace.root();
    let broad = || {
        vec![Claim {
            resource: Resource::File(claim_path(root)),
            write: true,
        }]
    };
    let action = call.arguments["action"].as_str();
    if (call.name == "files" && matches!(action, Some("upload" | "download")))
        || (call.name == "remote_compute" && matches!(action, Some("stat" | "list" | "read" | "write" | "upload" | "download")))
    {
        let mut claims = Vec::new();
        if matches!(action, Some("upload" | "download")) {
            if let Some(path) = call.arguments["local_path"].as_str() {
                if let Ok(path) = crate::scope_paths::resolve_execution_path(
                    &harness.inner.executor, &ExecutionRequest::default(), directory, path,
                ) {
                    claims.push(Claim { resource: Resource::File(claim_path(&root.join(path))), write: action == Some("download") });
                }
            }
        }
        match crate::remote_tool::file_location(harness, id, call) {
            Ok(location) => claims.push(Claim { resource: Resource::RemoteFile(location),
                write: matches!(action, Some("write" | "upload")) }),
            Err(HarnessError::InvalidRequest(_) | HarnessError::NotFound(_) | HarnessError::Execution(_)) => (),
            Err(error) => return Err(error),
        }
        return Ok(claims);
    }
    let Ok(call) = crate::scope_paths::call(&harness.inner.executor, directory, call) else {
        return Ok(broad());
    };
    let args = &call.arguments;
    let name = super::builtin_name(&call.name);
    let reads_rules = (matches!(name, "glob" | "grep" | "search") || (name == "files" && action == Some("find")))
        && args["respect_ignore"] != false;
    let file = |key: &str, write: bool| {
        let path = args.get(key).and_then(Value::as_str).unwrap_or(".");
        let Ok(path) = workspace.research_relative_path(path) else {
            return broad();
        };
        let (selected, direct) = canonical_prefix(&root.join(path));
        let mut claims = Vec::new();
        if reads_rules {
            // The selected tree covers its own rules. The walk also reads
            // these exact names above it, including rules yet to be created.
            for parent in selected.ancestors().skip(1).take_while(|dir| dir.starts_with(root)) {
                for name in aros_execution::Workspace::SEARCH_IGNORE_FILES {
                    let rule = parent.join(name);
                    let resolved = canonical_prefix(&rule).0;
                    let unaliased = resolved == rule;
                    claims.push(file_claim(resolved, unaliased, false, shell_roots));
                }
            }
        }
        claims.push(file_claim(selected, direct, write, shell_roots));
        claims
    };
    Ok(match name {
        "read_file" | "read_image" | "list_files" | "glob" | "grep" | "search" => file("path", false),
        "write_file" | "edit_file" => file("path", true),
        "git" => vec![Claim {
            resource: Resource::File(claim_path(root)),
            write: false,
        }],
        "files" => match args["action"].as_str() {
            Some("find" | "asset" | "read_pdf" | "read_document") => file("path", false),
            Some("mkdir" | "delete") => file("path", true),
            Some("move") => [file("source", true), file("destination", true)].concat(),
            _ => broad(),
        },
        "shell" => vec![Claim { resource: Resource::Shell, write: true }],
        "job" if matches!(args["action"].as_str(), Some("start" | "environment_prepare")) => broad(),
        "job" if action == Some("environments") && args["refresh"] == true && shell_roots.is_none() => {
            aros_execution::LocalExecutor::software_refresh_paths().map(|path| Claim {
                resource: Resource::File(claim_path(&root.join(path))),
                write: true,
            }).collect()
        }
        "job" if action == Some("software") && args["query"].as_str().is_some_and(|q| !q.trim().is_empty()) => {
            let catalog = root.join(aros_execution::LocalExecutor::SOFTWARE_CATALOG);
            let (resolved, direct) = canonical_prefix(&catalog);
            vec![file_claim(resolved, direct, false, shell_roots)]
        }
        "job" => args["execution_id"]
            .as_str()
            .map(|id| {
                vec![Claim {
                    resource: Resource::Job(id.into()),
                    write: matches!(args["action"].as_str(), Some("cancel" | "extend")),
                }]
            })
            .unwrap_or_default(),
        _ if crate::mcp_tools::is_mcp(&call) => args["invocation_id"]
            .as_str()
            .map(|id| {
                vec![Claim {
                    resource: Resource::Mcp(id.into()),
                    write: args["action"] == "cancel",
                }]
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    })
}
fn long_wait(call: &ToolCall) -> bool {
    call.name == "shell"
        || crate::mcp_tools::is_mcp(call)
        || (call.name == "job" && call.arguments["action"] == "wait")
}
fn unresolved(state: &State) -> bool {
    !matches!(state, State::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn file_admission_coordinates_only_the_affected_paths() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(aros_execution::LocalExecutor::open(
            temp.path().join("research"), temp.path().join("state"),
        ).unwrap());
        let harness = Harness::open(temp.path().join("harness.sqlite"), executor).unwrap();
        let claim = |name: &str, arguments: Value| claims(&harness, "unused", ".", &ToolCall {
            name: name.into(), arguments, ..Default::default()
        }, None).unwrap();
        let conflicts = |a: &[Claim], b: &[Claim]| a.iter().any(|a| b.iter().any(|b| a.conflicts(b)));
        let a = claim("write_file", json!({"path":"simulation/a.txt"}));
        let b = claim("write_file", json!({"path":"simulation/b.txt"}));
        assert!(!conflicts(&a, &b));
        assert!(conflicts(&a, &claim("read_file", json!({"path":"simulation/a.txt"}))));
        let moved = claim("files", json!({"action":"move","source":"simulation/a.txt","destination":"results/a.txt"}));
        assert!(conflicts(&a, &moved));
        assert!(conflicts(&moved, &claim("read_file", json!({"path":"results/a.txt"}))));
        assert!(!conflicts(&b, &moved));
        assert!(conflicts(&a, &claim("files", json!({"action":"delete","path":"simulation"}))));
        assert!(!conflicts(
            &claim("files", json!({"action":"read_pdf","path":"paper.pdf"})),
            &claim("read_file", json!({"path":"paper.pdf"})),
        ));
        assert!(conflicts(&a, &claim("shell", json!({"command":["python","analysis.py"],"cwd":"other"}))));
    }

    #[test]
    fn refreshing_software_orders_the_catalog_and_generated_views() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(aros_execution::LocalExecutor::open(
            temp.path().join("research"), temp.path().join("state"),
        ).unwrap());
        let harness = Harness::open(temp.path().join("harness.sqlite"), executor).unwrap();
        let claim = |name: &str, arguments: Value| claims(&harness, "unused", "study", &ToolCall {
            name: name.into(), arguments, ..Default::default()
        }, None).unwrap();
        let refresh = claim("job", json!({"action":"environments","refresh":true}));
        let conflicts = |other: &[Claim]| refresh.iter().any(|a| other.iter().any(|b| a.conflicts(b)));
        assert!(conflicts(&claim("job", json!({"action":"software","query":"compiler"}))));
        assert!(conflicts(&claim("grep", json!({"path":"../System/software","pattern":"compiler"}))));
        for path in ["../System/env/discovered.json", "../System/software/catalog.json",
                     "../System/state/execution-resources.json", "../usr/tool/catalog.json"] {
            assert!(conflicts(&claim("read", json!({"path":path}))), "{path}");
        }
        assert!(!conflicts(&claim("job", json!({"action":"environments"}))));
        assert!(!conflicts(&claim("job", json!({"action":"software"}))));
        assert!(!conflicts(&claim("read", json!({"path":"../System/skills/README.md"}))));
        assert!(!conflicts(&claim("write", json!({"path":"result.md"}))));
    }

    #[test]
    fn searches_order_ancestor_rules_without_blocking_unrelated_writes() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(aros_execution::LocalExecutor::open(
            temp.path().join("research"), temp.path().join("state"),
        ).unwrap());
        let root = executor.workspace().root().to_owned();
        std::fs::create_dir_all(root.join("study/data")).unwrap();
        let harness = Harness::open(temp.path().join("harness.sqlite"), executor).unwrap();
        let roots = [path_key(root.join("out"))];
        let claim = |name: &str, arguments: Value| claims(&harness, "unused", "study/data", &ToolCall {
            name: name.into(), arguments, ..Default::default()
        }, Some(&roots)).unwrap();
        let conflicts = |a: &[Claim], b: &[Claim]| a.iter().any(|a| b.iter().any(|b| a.conflicts(b)));
        let shell = claim("shell", json!({"command":["run"]}));
        let unrelated = claim("write", json!({"path":"../other/.ignore"}));
        for (name, mut args) in [
            ("grep", json!({"pattern":"line"})), ("glob", json!({"pattern":"*.txt"})),
            ("search", json!({"pattern":"line"})), ("files", json!({"action":"find","query":"txt"})),
        ] {
            let search = claim(name, args.clone());
            args["respect_ignore"] = json!(false);
            let raw = claim(name, args);
            for path in ["../../.ignore", "../.gitignore", "../.git/info/exclude"] {
                let rule = claim("write", json!({"path":path}));
                assert!(conflicts(&rule, &search), "{name} missed {path}");
                assert!(!conflicts(&rule, &raw), "{name} ignored respect_ignore=false");
            }
            assert!(!conflicts(&unrelated, &search));
            assert!(!conflicts(&shell, &search));
        }
    }

    #[cfg(unix)]
    #[test]
    fn scoped_shell_orders_aliases_writes_and_other_processes() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let input = root.join("input");
        let out = root.join("out");
        let other = root.join("other");
        std::fs::create_dir(&out).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(&input, b"source").unwrap();
        symlink(&input, out.join("link")).unwrap();
        symlink(out.join("link"), root.join("via-out")).unwrap();
        symlink(other.join("new"), root.join("pending")).unwrap();

        let roots = [path_key(out.clone()), path_key(other)];
        let shell = Claim { resource: Resource::Shell, write: true };
        let claim = |path: &Path, write| {
            let (resolved, direct) = canonical_prefix(path);
            file_claim(resolved, direct, write, Some(&roots))
        };
        let read = claim(&input, false);
        assert!(!shell.conflicts(&read));
        assert!(!read.conflicts(&shell));
        assert!(read.conflicts(&claim(&input, true)));
        assert!(shell.conflicts(&claim(&input, true)));
        assert!(shell.conflicts(&shell));
        for path in [root.clone(), out.join("link"), root.join("via-out"), root.join("pending")] {
            assert!(shell.conflicts(&claim(&path, false)), "{}", path.display());
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn absent_case_and_unicode_aliases_keep_the_same_claim() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(claim_path(&temp.path().join("Result.txt")), claim_path(&temp.path().join("result.txt")));
        assert_eq!(claim_path(&temp.path().join("caf\u{e9}.txt")), claim_path(&temp.path().join("cafe\u{301}.txt")));
    }
}

fn load(harness: &Harness, id: &str) -> Result<Vec<Entry>> {
    let connection = harness
        .inner
        .store
        .connection
        .lock()
        .map_err(|_| HarnessError::LockPoisoned)?;
    let mut query=connection.prepare(crate::store::queries::DISPATCH_TOOLS)?;
    let rows = query
        .query_map([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(call, status, turn, position)| {
            let call: ToolCall = serde_json::from_str(&call)?;
            let state = if status == "uncertain" {
                State::Suspended(ToolProgress::Suspended {
                    reason: "uncertain_tool",
                    error: Some(
                        HarnessError::Execution(
                            "tool outcome requires reconciliation; it will not be replayed".into(),
                        )
                        .info(),
                    ),
                    evidence: json!({}),
                })
            } else {
                State::Queued
            };
            Ok(Entry {
                long_wait: long_wait(&call),
                call,
                turn,
                position,
                state,
                claims: Vec::new(),
            })
        })
        .collect()
}

fn unfinished_shell_dependency(
    harness: &Harness,
    id: &str,
    current_claims: &[Claim],
    turn: &str,
    position: i64,
) -> Result<Option<String>> {
    let shell = Claim { resource: Resource::Shell, write: true };
    if position == 0 || !current_claims.iter().any(|claim| shell.conflicts(claim)) {
        return Ok(None);
    }
    let rows = {
        let connection = harness.inner.store.reader()?;
        let mut statement = connection.prepare(aros_storage::Sql::new(
            "earlier unresolved shell owners",
            "SELECT c.call,c.execution_id,w.execution_id IS NOT NULL FROM tool_calls c LEFT JOIN job_watches w ON w.execution_id=c.execution_id AND w.run_id=c.run_id AND w.tool_call_id=c.tool_call_id WHERE c.run_id=?1 AND c.turn_id=?2 AND c.position<?3 AND c.status='completed' AND c.execution_id IS NOT NULL AND (w.execution_id IS NOT NULL OR json_extract(c.result,'$.is_error')=1) ORDER BY c.position",
            "SELECT c.call,c.execution_id,w.execution_id IS NOT NULL FROM tool_calls c LEFT JOIN job_watches w ON w.execution_id=c.execution_id AND w.run_id=c.run_id AND w.tool_call_id=c.tool_call_id WHERE c.run_id=$1 AND c.turn_id=$2 AND c.position<$3 AND c.status='completed' AND c.execution_id IS NOT NULL AND (w.execution_id IS NOT NULL OR (c.index_data::jsonb->>'is_error')='true') ORDER BY c.position",
        ))?;
        let rows = statement.query_map(params![id, turn, position], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, bool>(2)?))
        })?.collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for (raw, execution_id, watched) in rows {
        let call: ToolCall = serde_json::from_str(&raw)?;
        if call.name != "shell" {
            continue;
        }
        let receipt = harness.inner.executor.receipt_snapshot(&execution_id)?;
        let unresolved = if watched {
            !receipt.is_some_and(|r| r.status.is_terminal())
        } else {
            receipt.is_some_and(|r| Harness::lost_local_shell(id, &call, &r))
        };
        if unresolved {
            return Ok(Some(execution_id));
        }
    }
    Ok(None)
}

fn admit(harness: &Harness, id: &str, call: &ToolCall, turn: &str, position: i64, dependency: Option<&str>) -> Result<bool> {
    enum Admission { Admitted, Skipped, NeedsContext }
    let update = |transaction: &aros_storage::Transaction<'_>, snapshot: &mut RunSnapshot, with_context: bool| {
        crate::domain_control::enforce(transaction, snapshot)?;
        if snapshot.status != RunStatus::Running || harness.inner.shutting_down.load(Ordering::Acquire) {
            return Ok(Admission::Skipped);
        }
        let state: Option<(String, bool)> = transaction.query_row(
            crate::store::queries::DISPATCH_TOOL_STATE, params![id, call.tool_call_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let Some((status, possible_correction)) = state else { return Ok(Admission::Skipped); };
        match status.as_str() {
            "running" => return Ok(Admission::Admitted),
            "pending" => {},
            _ => return Ok(Admission::Skipped),
        }
        if snapshot.finalization.as_ref().is_some_and(|state| state.stage == RunFinalizationStage::Finalizing) {
            if !with_context { return Ok(Admission::NeedsContext); }
            super::commit_result(transaction, snapshot, call, &crate::finalization::closed_tool(call))?;
            return Ok(Admission::Skipped);
        }
        if possible_correction && super::pending_correction(transaction, id)?
            && !transaction.query_row(crate::store::queries::TOOL_ALREADY_STARTED,
                params![id, turn, call.tool_call_id], |row| row.get::<_, bool>(0))?
        {
            if !with_context { return Ok(Admission::NeedsContext); }
            let mut result = super::tool_value(call, json!({
                "executed":false,"error":{"code":"input_correction",
                    "message":"Review the new human input before deciding whether to run this action."}
            }));
            result.is_error = true;
            super::commit_result(transaction, snapshot, call, &result)?;
            return Ok(Admission::Skipped);
        }
        if let Some(execution_id) = dependency {
            if !with_context { return Ok(Admission::NeedsContext); }
            let mut result = super::tool_value(call, json!({
                "error":{"code":"dependency_not_ready",
                    "message":"Not executed: an earlier shell in this batch has no confirmed outcome. Check its status and outputs before continuing dependent work."},
                "execution_id":execution_id,"executed":false
            }));
            result.is_error = true;
            super::commit_result(transaction, snapshot, call, &result)?;
            return Ok(Admission::Skipped);
        }
        let execution_id = if call.name == "shell" { Some(format!("exec-{}", call.tool_call_id)) }
            else if call.name == "job" && matches!(call.arguments["action"].as_str(), Some("start" | "environment_prepare")) {
                Some(format!("job-{}", call.tool_call_id))
            } else { None };
        transaction.execute(crate::store::queries::START_TOOL, params![call.tool_call_id, execution_id])?;
        emit(transaction, snapshot, RunEventKind::ToolStarted,
            json!({"tool_call":call,"execution_id":execution_id,"turn_id":turn,"position":position}))?;
        Ok(Admission::Admitted)
    };
    let decision = harness.inner.store.mutate_state(id, |tx, state| update(tx, state, false))?;
    // Ordinary admission only updates the ledger and event cursor. Closing a
    // tool also appends its result to model history, so retry that decision with
    // full context and recheck both Run state and tool status in the transaction.
    let decision = if matches!(decision, Admission::NeedsContext) {
        harness.inner.store.mutate(id, |tx, snapshot| update(tx, snapshot, true))?
    } else { decision };
    Ok(matches!(decision, Admission::Admitted))
}

/// An MCP input may arrive while another admitted call still runs. Re-read its
/// authoritative receipt before projecting a wait, rather than persisting a
/// stale input_required state after the input has already been consumed.
fn refresh_suspended(harness: &Harness, id: &str, calls: &[(usize, ToolCall)]) -> Result<Vec<(usize, State)>> {
    let mut refreshed = Vec::new();
    for (index, call) in calls {
        let status: String = {
            let connection = harness
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            connection.query_row(
                crate::reconciliation::TOOL_STATUS,
                params![id, call.tool_call_id],
                |row| row.get(0),
            )?
        };
        if status == "completed" {
            refreshed.push((*index, State::Done));
            continue;
        }
        if status == "pending" {
            refreshed.push((*index, State::Queued));
            continue;
        }
        if crate::mcp_tools::is_mcp(call) {
            if harness.mcp_call_can_continue(call)? {
                refreshed.push((*index, State::Queued));
            }
        }
    }
    Ok(refreshed)
}

fn settle(harness: &Harness, id: &str, entries: &[Entry]) -> Result<Option<bool>> {
    if let Some(entry) = entries
        .iter()
        .find(|entry| matches!(entry.state, State::Suspended(_)))
    {
        let State::Suspended(ToolProgress::Suspended {
            reason,
            error,
            evidence,
        }) = &entry.state
        else {
            return Ok(Some(false));
        };
        let waiting = harness.inner.store.mutate(id, |transaction, snapshot| {
            let status: String = transaction.query_row(crate::reconciliation::TOOL_STATUS,
                params![id, entry.call.tool_call_id], |row| row.get(0))?;
            if matches!(status.as_str(), "completed" | "pending") { return Ok(false); }
            // Serialize the final projection with reconcile_mcp. If an input
            // was accepted between refresh and this transaction, reattach now;
            // if it arrives later, reconcile observes Waiting and wakes the Run.
            if crate::mcp_tools::is_mcp(&entry.call) {
                if harness.mcp_call_can_continue(&entry.call)? {
                    return Ok(false);
                }
            }
            if snapshot.status == RunStatus::Running {
                snapshot.status = RunStatus::Waiting;
                snapshot.waiting_reason = Some((*reason).into());
                snapshot.error = error.clone();
                let mut event = evidence.clone();
                event["status"] = json!("waiting");
                event["waiting_reason"] = json!(reason);
                event["tool_call_id"] = json!(entry.call.tool_call_id);
                emit(transaction, snapshot, RunEventKind::StatusChanged, event)?;
            }
            Ok(true)
        })?;
        return Ok(if waiting { Some(false) } else { None });
    }
    harness.settle_tool_wait(id).map(Some)
}

pub(super) async fn process(harness: &Harness, id: &str) -> Result<bool> {
    let mut entries = harness.blocking_run(id, load).await?;
    if entries.is_empty() {
        return harness.blocking_run(id, Harness::settle_tool_wait).await;
    }
    let context = harness.blocking_run(id, Harness::tool_context).await?;
    let directory = crate::scope_paths::directory(&context.working_directory)?;
    let shell_roots = context.write_scope.as_ref().map(|scope| {
        let root = harness.inner.executor.workspace().root();
        scope.roots.iter().map(|path| path_key(root.join(path))).collect::<std::sync::Arc<[_]>>()
    });
    let mut workers = JoinSet::new();
    let mut fatal = None;
    loop {
        let stopped = if fatal.is_some() {
            true
        } else {
            match harness.blocking_run(id, Harness::should_stop).await {
                Ok(stopped) => stopped || harness.inner.shutting_down.load(Ordering::Acquire),
                Err(error) => {
                    fatal = Some(error);
                    true
                }
            }
        };
        if !stopped && fatal.is_none() {
            let suspended = entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| matches!(entry.state, State::Suspended(_)))
                .map(|(index, entry)| (index, entry.call.clone()))
                .collect::<Vec<_>>();
            if !suspended.is_empty() {
                match harness.blocking_run(id, move |harness, id| refresh_suspended(harness, id, &suspended)).await {
                    Ok(refreshed) => {
                        for (index, state) in refreshed { entries[index].state = state; }
                    }
                    Err(error) => { fatal = Some(error); }
                }
            }
        }
        if !stopped && fatal.is_none() {
            let pending = entries.iter().enumerate()
                .filter(|(_, entry)| matches!(entry.state, State::Queued | State::Suspended(_)))
                .map(|(index, entry)| (index, entry.call.clone())).collect::<Vec<_>>();
            let directory = directory.clone();
            let shell_roots = shell_roots.clone();
            match harness.blocking_run(id, move |harness, id| {
                pending.into_iter().map(|(index, call)| {
                    Ok((index, claims(harness, id, &directory, &call, shell_roots.as_deref())?))
                }).collect::<Result<Vec<_>>>()
            }).await {
                Ok(claims) => {
                    for (index, claims) in claims { entries[index].claims = claims; }
                }
                Err(error) => { fatal = Some(error); }
            }
        }
        if !stopped && fatal.is_none() {
            let mut ordinary = entries
                .iter()
                .filter(|e| matches!(e.state, State::Active(None)))
                .count();
            let mut waiting = entries
                .iter()
                .filter(|e| matches!(e.state, State::Active(_)) && e.long_wait)
                .count();
            for index in 0..entries.len() {
                if !matches!(entries[index].state, State::Queued) {
                    continue;
                }
                let is_light_read = light_read(&context, &entries[index].call);
                if !is_light_read && ordinary >= BASE_IN_FLIGHT {
                    continue;
                }
                if entries[index].long_wait && waiting >= MAX_LONG_WAITERS {
                    continue;
                }
                if entries[..index].iter().any(|earlier| {
                    unresolved(&earlier.state)
                        && earlier
                            .claims
                            .iter()
                            .any(|a| entries[index].claims.iter().any(|b| a.conflicts(b)))
                }) {
                    continue;
                }
                let extra = if is_light_read {
                    match read_capacity().try_acquire() {
                        Ok(permit) => Some(permit),
                        Err(_) if ordinary < BASE_IN_FLIGHT => None,
                        Err(_) => break,
                    }
                } else {
                    None
                };
                let call = entries[index].call.clone();
                let turn = entries[index].turn.clone();
                let position = entries[index].position;
                let current_claims = entries[index].claims.clone();
                let admission = harness
                    .blocking_run(id, move |harness, id| {
                        let dependency = unfinished_shell_dependency(harness, id, &current_claims, &turn, position)?;
                        let admitted = admit(harness, id, &call, &turn, position, dependency.as_deref())?;
                        Ok((admitted, call))
                    })
                    .await;
                let (admitted, call) = match admission {
                    Ok(admission) => admission,
                    Err(error) => {
                        fatal = Some(error);
                        break;
                    }
                };
                if !admitted {
                    let stop = match harness.blocking_run(id, Harness::should_stop).await {
                        Ok(stop) => stop,
                        Err(error) => {
                            fatal = Some(error);
                            break;
                        }
                    };
                    if stop || harness.inner.shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    entries[index].state = State::Done;
                    continue;
                }
                let offered = context.tools.iter().any(|tool| tool.name == call.name);
                // Execution permissions use exact advertised names without
                // changing schemas, native history or builtin alias handling.
                // This precedes every builtin/MCP call and external handoff.
                let allowed = context.allowed_tools.as_ref()
                    .is_none_or(|names| names.contains(&call.name));
                let owner = harness.clone();
                let run_id = id.to_owned();
                ordinary += usize::from(extra.is_none());
                waiting += usize::from(entries[index].long_wait);
                entries[index].state = State::Active(extra);
                workers.spawn(async move {
                    let progress = if !offered {
                        Ok(ToolProgress::Finished(tool_error(
                            &call,
                            "tool was not offered for this Run",
                        )))
                    } else if !allowed {
                        Ok(ToolProgress::Finished(tool_error(
                            &call,
                            &format!("tool {} is not allowed for this Run (allowed_tools)", call.name),
                        )))
                    } else {
                        owner
                            .invoke_tool(&run_id, &call)
                            .await
                            .or_else(|error| match error {
                                HarnessError::Database(_) | HarnessError::Json(_) | HarnessError::LockPoisoned => Err(error),
                                error => Ok(ToolProgress::Finished(tool_error(&call, &error.to_string()))),
                            })
                    };
                    (index, progress)
                });
            }
        }
        let Some(completed) = workers.join_next().await else {
            if let Some(error) = fatal {
                return Err(error);
            }
            if stopped
                || harness.blocking_run(id, Harness::should_stop).await?
                || harness.inner.shutting_down.load(Ordering::Acquire)
            {
                return Ok(false);
            }
            let (ready, remaining) = harness
                .blocking_run(id, move |harness, id| {
                    let ready = settle(harness, id, &entries)?;
                    Ok((ready, entries))
                })
                .await?;
            entries = remaining;
            if let Some(ready) = ready {
                return Ok(ready);
            }
            continue;
        };
        match completed {
            Ok((index, Ok(ToolProgress::Finished(result)))) => {
                let call = entries[index].call.clone();
                if let Err(error) = harness
                    .persist_received(id, (call, result), |harness, id, (call, result)| {
                        harness.commit_tool_result(id, call, result)
                    })
                    .await
                {
                    fatal.get_or_insert(error);
                }
                entries[index].state = State::Done;
            }
            Ok((index, Ok(progress @ ToolProgress::Suspended { .. }))) => {
                entries[index].state = State::Suspended(progress)
            }
            Ok((index, Ok(ToolProgress::Deferred))) => entries[index].state = State::Done,
            Ok((index, Ok(ToolProgress::Waiting))) => entries[index].state = State::Queued,
            Ok((_, Err(error))) => {
                fatal.get_or_insert(error);
            }
            Err(error) => {
                fatal.get_or_insert(HarnessError::Execution(format!(
                    "tool worker did not return a receipt: {error}"
                )));
            }
        }
        // Do not drop other admitted writes on pause/cancel or one failed
        // worker. Collect them; process/MCP owners handle their own cancellation.
    }
}
