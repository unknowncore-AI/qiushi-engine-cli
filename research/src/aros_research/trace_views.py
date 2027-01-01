"""Research-owned Run relationships, without fetching native histories or task state."""
import json
from contextlib import nullcontext
from urllib.parse import quote

from .core.allowance import usage_at
from .core.store import now
from .storage.sql import json_int, json_text
from .run_projection import spec_projection
from .run_statistics import model_queue_view
from .support_parent import SPIRIT_MEMORY_ACTORS


def _owner_ref(row):
    domain = row["domain"]
    if domain.get("kind") != "research_task":
        return None
    job_id = domain["id"]
    if row["actor"] == "Memory/Navigator" and job_id.startswith("long-memory:"):
        job_id = job_id[len("long-memory:"):]
        kind, area = "long_memory_job", "memory"
    elif row["kind"] == "auxiliary" and row["actor"] in SPIRIT_MEMORY_ACTORS:
        kind, area = "spirit_memory_job", "spirit-memory"
    else:
        return None
    if not job_id:
        return None
    return {"kind": kind, "session_id": row["session_id"], "job_id": job_id,
            "path": "/v1/research/sessions/" + quote(row["session_id"], safe="")
                + "/" + area + "/jobs/" + quote(job_id, safe="")}


def runs(service, session_id, *, step_id=None, run_id=None, run_ids=None,
         include_usage=True, include_delegations=True):
    with service.db.transaction() if not service.db.in_transaction else nullcontext():
        return _runs(service, session_id, step_id=step_id, run_id=run_id, run_ids=run_ids,
                     include_usage=include_usage, include_delegations=include_delegations)


def _initial_dialogues(service, session_id, rows):
    """Project old startup dialogues from recorded lifecycle order, never timestamps."""
    candidates = {row["id"]: row for row in rows
        if row["kind"] == "spirit" and row["actor"] == "SessionSpirit"
        and row["purpose"] in {None, "dialogue"} and not row["step_id"]
        and not row["after_step_id"] and not row["terminal_review"]
        and not row["domain"].get("loop_id") and not row["domain"].get("step_id")}
    if not candidates:
        return
    values = {"session": session_id}
    bounds = service.store.one("""SELECT
        (SELECT seq FROM research_events WHERE session_id=:session AND kind='session_created'
         ORDER BY seq LIMIT 1) AS created,
        (SELECT seq FROM research_events WHERE session_id=:session AND kind='step_prepared'
         ORDER BY seq LIMIT 1) AS started""", values)
    if bounds["created"] is None:
        return
    if bounds["started"] is None and service.store.one("""SELECT id FROM research_steps
        WHERE session_id=:session LIMIT 1""", values):
        return
    before_start = " AND seq<:started" if bounds["started"] is not None else ""
    prepared = service.store.all(f"""SELECT {json_text(service.db.dialect, 'data', 'run_id')} AS run_id
        FROM research_events WHERE session_id=:session AND kind='run_prepared'
        AND seq>:created{before_start}""", {**values, **bounds})
    for event in prepared:
        if event["run_id"] in candidates:
            candidates[event["run_id"]]["purpose"] = "initial_dialogue"


def _related(dialect, values, lineage, step_id):
    # UNION stops at a cycle in imported history. Never follow a link out
    # of this Session. A direct selection needs only its ancestor chain.
    family = ""
    if lineage is not None:
        keys = {f"leaf_{i}": run for i, run in enumerate(lineage)}
        values.update(keys)
        seeds = ",".join(":" + key for key in keys)
    else:
        # Reviews can anchor work after a Step. Include descendants without
        # a direct Step, then let locations resolve the nearest owner.
        values["step"] = step_id
        after = json_text(dialect, "COALESCE(c.trace_checkpoint,c.checkpoint)", "after_step_id")
        family = f"""family(id) AS (
            SELECT id FROM research_runs WHERE session_id=:session AND step_id=:step
            UNION
            SELECT r.id FROM research_runs r JOIN research_run_contexts c ON c.run_id=r.id
            WHERE r.session_id=:session AND r.step_id IS NULL AND {after}=:step
            UNION
            SELECT r.id FROM research_runs r JOIN family f ON r.parent_run_id=f.id
            WHERE r.session_id=:session AND r.step_id IS NULL),"""
        seeds = "SELECT id FROM family"
    return f""" WHERE r.id IN (
        WITH RECURSIVE {family} owners(id,parent_run_id) AS (
            SELECT id,parent_run_id FROM research_runs
            WHERE id IN ({seeds}) AND session_id=:session
            UNION
            SELECT p.id,p.parent_run_id FROM research_runs p JOIN owners o ON p.id=o.parent_run_id
            WHERE p.session_id=:session)
        SELECT id FROM owners)"""


def directory(service, session_id, *, workspace=False, lineage=None, step_id=None):
    """Resolve membership before reading any titles, tool state or delegations.

    Only startup dialogues and memory owners require domain metadata to
    locate a Run. Workspace totals also need usage and Core counters.
    """
    dialect = service.db.dialect
    checkpoint = "COALESCE(c.trace_checkpoint,c.checkpoint)"
    spec = f"COALESCE(r.trace_spec,{json_text(dialect, 'r.control_data', 'spec')})"
    fields = {key: f"r.{key}" for key in ("id", "step_id", "actor", "kind", "parent_run_id", "status")}
    fields.update(
        after_step_id=json_text(dialect, checkpoint, 'after_step_id'),
        purpose=json_text(dialect, checkpoint, 'purpose'),
        terminal_review=f"CASE WHEN {json_text(dialect, checkpoint, 'terminal_review')} IS NULL THEN 0 ELSE 1 END",
        domain=f"""CASE WHEN r.actor='Memory/Navigator' OR
            (r.kind='spirit' AND r.actor='SessionSpirit' AND r.step_id IS NULL)
            THEN {json_text(dialect, spec, 'domain')} END""")
    source = """research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id AND r.step_id IS NULL"""
    if workspace:
        snapshot = f"COALESCE(r.trace_snapshot,{json_text(dialect, 'r.control_data', 'snapshot')})"
        fields.update(consumed="r.consumed", usage="r.usage", tool_count="stats.tool_count",
            turn_count=f"CASE WHEN r.kind='core' THEN {json_int(dialect, snapshot, 'turn_count')} END",
            model_queue=f"CASE WHEN r.kind='core' THEN {json_text(dialect, 'r.control_data', 'model_queue')} END")
        source += " LEFT JOIN research_run_cursors stats ON stats.run_id=r.id AND r.kind='core'"
    values = {"session": session_id}
    if lineage is None and step_id is None:
        source += " WHERE r.session_id=:session"
    elif lineage == []:
        return []
    else:
        source += _related(dialect, values, lineage, step_id)
    rows = service.store.history_rows(fields, source, "r.created_at,r.id", values)
    for row in rows:
        if row["domain"]:
            row["domain"] = json.loads(row["domain"])
            if row["actor"] == "Memory/Navigator":
                row["owner_ref"] = _owner_ref({**row, "session_id": session_id})
        if workspace:
            if row["usage"]:
                row["usage"] = json.loads(row["usage"])
            if row["model_queue"]:
                row["model_queue"] = json.loads(row["model_queue"])
    _initial_dialogues(service, session_id, rows)
    return rows


def _runs(service, session_id, *, step_id=None, run_id=None, run_ids=None,
          include_usage=True, include_delegations=True):
    dialect = service.db.dialect
    checkpoint = "COALESCE(c.trace_checkpoint,c.checkpoint)"
    snapshot = f"COALESCE(r.trace_snapshot,{json_text(dialect, 'r.control_data', 'snapshot')})"
    values = {"session": session_id}
    where = "r.session_id=:session"
    if run_ids is not None and dialect == "sqlite":
        # The page already names globally unique Runs. SQLite can otherwise
        # scan the Session for each batch instead of looking up the IDs.
        where = f"likely({where})"
    if step_id is not None:
        where += " AND r.step_id=:step"
        values["step"] = step_id
    if run_id is not None:
        where += " AND r.id=:run"
        values["run"] = run_id
    if run_ids is not None:
        selected = list(dict.fromkeys(run_ids))
        if not selected:
            return []
        values.update({f"run_{index}": value for index, value in enumerate(selected)})
        where += " AND r.id IN (" + ",".join(f":run_{index}" for index in range(len(selected))) + ")"
    usage = "r.usage" if include_usage else "NULL AS usage"
    rows = service.store.all(f"""SELECT r.id,r.session_id,r.step_id,r.actor,r.kind,r.parent_run_id,
        r.revision,r.status,r.consumed,{usage},r.created_at,r.trace_spec,
        {json_text(dialect, snapshot, 'created_at')} AS native_created_at,
        {json_text(dialect, snapshot, 'updated_at')} AS native_updated_at,
        {json_text(dialect, snapshot, 'waiting_reason')} AS waiting_reason,
        {json_text(dialect, 'r.control_data', 'model_queue')} AS model_queue,
        CASE WHEN r.status='waiting' THEN {json_text(dialect, 'r.control_data', 'snapshot', 'error_code')} END AS error_code,
        {json_int(dialect, snapshot, 'stream_after_seq')} AS stream_after_seq,
        {json_int(dialect, snapshot, 'turn_count')} AS turn_count,
        stats.tool_count,
        CASE WHEN r.trace_spec IS NULL THEN {json_text(dialect, 'r.control_data', 'spec', 'domain')} END AS domain,
        {json_text(dialect, checkpoint, 'purpose')} AS purpose,
        {json_text(dialect, checkpoint, 'after_step_id')} AS after_step_id,
        CASE WHEN {json_text(dialect, checkpoint, 'terminal_review')} IS NULL THEN 0 ELSE 1 END AS terminal_review
        FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id
        LEFT JOIN research_run_cursors stats ON stats.run_id=r.id
        WHERE {where} ORDER BY r.created_at,r.id""", values)
    if not rows:
        return []
    as_of = now() if include_usage else None
    by_run = {}
    for row in rows:
        row.update(model_queue_view(row))
        if row["error_code"] is None:
            row.pop("error_code")
        trace_spec = row.pop("trace_spec")
        if trace_spec is not None:
            saved = json.loads(trace_spec)
            row["domain"], row["title"] = saved["domain"], saved.get("title")
        else:
            row["domain"], row["title"] = json.loads(row["domain"]), None
            if row["actor"] in {"Knowledge", "Knowledge/Vision"} or row["actor"].startswith("TTCS/"):
                original = service.store.one("SELECT spec FROM research_runs WHERE id=:run", {"run": row["id"]})
                row["title"] = spec_projection(json.loads(original["spec"]), row["actor"])["title"]
        if include_usage:
            row["usage"] = usage_at(json.loads(row["usage"]), as_of) if row["usage"] is not None else None
        else:
            row.pop("usage")
        row.update(terminal_review=bool(row["terminal_review"]), delegations=[])
        row["owner_ref"] = _owner_ref(row)
        by_run[row["id"]] = row
    _initial_dialogues(service, session_id, rows)
    if not include_delegations:
        for row in rows:
            row.pop("delegations")
        return rows
    work = service.store.all(f"""SELECT w.id,w.kind,w.task_id,w.loop_id,w.origin_run_id,
        w.tool_call_id,w.delivery_mode,w.created_at FROM research_support_work w
        JOIN research_runs r ON r.id=w.origin_run_id WHERE {where} AND w.session_id=:session
        ORDER BY w.created_at,w.id""", values)
    if work:
        by_work = {row["id"]: {**row, "results": []} for row in work}
        receipts = service.store.all(f"""SELECT result.id,result.work_id,result.source_version,result.created_at,
            result.target_run_id,result.message_id,result.delivered_at,result.observed_at
            FROM research_support_results result JOIN research_support_work w ON w.id=result.work_id
            JOIN research_runs r ON r.id=w.origin_run_id WHERE {where} AND w.session_id=:session
            ORDER BY result.created_at,result.id""", values)
        for receipt in receipts:
            by_work[receipt.pop("work_id")]["results"].append(receipt)
        for item in by_work.values():
            by_run[item["origin_run_id"]]["delegations"].append(item)
    return rows
