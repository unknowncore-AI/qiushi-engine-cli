"""Small projections of the native events already consumed by Research."""
import json
from dataclasses import dataclass, field
from datetime import datetime, timedelta

from .core.store import encode
from .run_projection import snapshot_projection, spec_projection, step_projection, step_relay_sql
from .storage.sql import json_int, json_text


def backfill(service, run_id):
    owner = service.store.one("""SELECT r.session_id FROM research_runs r
        LEFT JOIN research_run_contexts c ON c.run_id=r.id
        LEFT JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id AND s.status='committed'
        WHERE r.id=:id
        AND (r.trace_spec IS NULL OR r.trace_snapshot IS NULL
             OR (c.run_id IS NOT NULL AND c.trace_checkpoint IS NULL)
             OR (s.id IS NOT NULL AND s.trace_record IS NULL))""", {"id": run_id})
    if owner is None:
        return
    with service.store.transaction(owner["session_id"]):
        missing = service.store.one("""SELECT r.trace_spec IS NULL AS spec,r.trace_snapshot IS NULL AS snapshot,
            c.run_id IS NOT NULL AND c.trace_checkpoint IS NULL AS checkpoint,
            s.id IS NOT NULL AND s.trace_record IS NULL AS step
            FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id
            LEFT JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id AND s.status='committed'
            WHERE r.id=:run""",
            {"run": run_id})
        if not missing or not any(missing.values()):
            return
        dialect = service.db.dialect
        checkpoint = "COALESCE(c.trace_checkpoint,c.checkpoint)"
        row = service.store.one(f"""SELECT r.actor,r.control_data,
            {json_text(dialect, checkpoint, 'purpose')} AS purpose,
            {json_text(dialect, checkpoint, 'after_step_id')} AS after_step_id,
            CASE WHEN {json_text(dialect, checkpoint, 'terminal_review')} IS NULL THEN 0 ELSE 1 END AS terminal_review
            FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id WHERE r.id=:run""",
            {"run": run_id})
        if missing["spec"] or missing["snapshot"]:
            control = json.loads(row["control_data"])
            spec = {"domain": control["spec"]["domain"], "title": None}
            if missing["spec"] and (row["actor"] in {"Knowledge", "Knowledge/Vision"}
                    or row["actor"].startswith("TTCS/")):
                original = service.store.one("SELECT spec FROM research_runs WHERE id=:run", {"run": run_id})
                spec["title"] = spec_projection(json.loads(original["spec"]), row["actor"])["title"]
            service.db.execute("""UPDATE research_runs SET trace_spec=COALESCE(trace_spec,:spec),
                trace_snapshot=COALESCE(trace_snapshot,:snapshot) WHERE id=:run""",
                {"run": run_id, "spec": encode(spec),
                 "snapshot": encode(snapshot_projection(control["snapshot"]))})
        if missing["checkpoint"]:
            service.db.execute("""UPDATE research_run_contexts SET trace_checkpoint=:trace
                WHERE run_id=:run AND trace_checkpoint IS NULL""",
                {"run": run_id, "trace": encode({"purpose": row["purpose"], "after_step_id": row["after_step_id"],
                    "terminal_review": True if row["terminal_review"] else None})})
        if missing["step"]:
            step = service.store.one(f"""SELECT s.id,{step_relay_sql(dialect, 's.meta_trace')} AS relay,
                {json_text(dialect, 's.checkpoint', 'outputs')} AS outputs
                FROM research_steps s JOIN research_runs r ON r.step_id=s.id AND s.run_id=r.id
                WHERE r.id=:run AND s.status='committed' AND s.trace_record IS NULL""", {"run": run_id})
            if step:
                service.db.execute("""UPDATE research_steps SET trace_record=:trace
                    WHERE id=:id AND trace_record IS NULL""", {"id": step["id"],
                    "trace": encode(step_projection({"Research-Relay": json.loads(step["relay"] or "null")},
                                                    json.loads(step["outputs"] or "null")))})


def advance(service, run_id):
    from .core.dispatch import TERMINAL, collect_usage, consume, refresh
    backfill(service, run_id)
    run = service.store.one("SELECT kind,status,consumed FROM research_runs WHERE id=:run", {"run": run_id})
    if run and run["kind"] == "auxiliary" and not run["consumed"] and run["status"] != "pending_create":
        from .support_results import observe_run
        if run["status"] not in TERMINAL:
            refresh(service, run_id)
        observe_run(service, run_id)
        if collect_usage(service, run_id):
            consume(service, run_id)
        return
    if run and run["kind"] != "auxiliary" and not run["consumed"] and run["status"] not in TERMINAL | {"pending_create"}:
        collect_usage(service, run_id)
        return
    if service.store.one("""SELECT r.id FROM research_runs r
        LEFT JOIN research_run_cursors c ON c.run_id=r.id
        WHERE r.id=:run AND r.kind='core' AND r.consumed=1 AND r.snapshot IS NOT NULL
            AND c.tool_event_seq IS NULL""", {"run": run_id}):
        collect_usage(service, run_id)


def _model_queue(queue, events):
    for event in events:
        data = event.get("data", {})
        if event["kind"] == "status_changed" and not data.get("status"):
            continue
        completed = queue["completed_ms"] if queue else 0
        if data.get("waiting_reason") == "model_queue":
            since = data.get("model_queue_since") or event.get("occurred_at")
            if since and not (queue and "since" in queue):
                queue = {"completed_ms": completed, "since": since}
                if source := data.get("model_queue_source"):
                    queue["source"] = source
        elif "model_queue_ms" in data:
            queue = {"completed_ms": completed + data["model_queue_ms"]}
        elif queue and "since" in queue:
            if event.get("occurred_at"):
                duration = datetime.fromisoformat(event["occurred_at"]) - datetime.fromisoformat(queue["since"])
                if duration >= timedelta(0):
                    queue = {"completed_ms": completed + duration // timedelta(milliseconds=1)}
                    continue
            queue = {"completed_ms": completed} if completed else None
    return queue


def model_queue_view(row):
    raw = row.pop("model_queue", None)
    if not raw:
        return {}
    queue = json.loads(raw)
    if row["waiting_reason"] != "model_queue":
        queue = {"completed_ms": queue["completed_ms"]}
    return {"model_queue": queue}


@dataclass
class WorkEvents:
    through: int | None = None
    native: bool | None = None
    usage: list[tuple[int, dict | None]] = field(default_factory=list)
    tool_counts: list[tuple[int, int]] = field(default_factory=list)
    transitions: list[dict] = field(default_factory=list)


def read_events(gateway, run_id, after):
    batch = WorkEvents()
    history = getattr(gateway, "iter_work_events", None) or getattr(gateway, "iter_events", None) or gateway.events
    for event in history(run_id, after):
        if event["run_id"] != run_id:
            raise ValueError("Run event belongs to a different Run")
        seq = event["seq"]
        if batch.through is None or seq > batch.through:
            batch.through = seq
        kind = event["kind"]
        if kind == "usage_recorded":
            batch.usage.append((seq, event["data"].get("usage")))
        elif kind == "message_added":
            message = event.get("data", {}).get("message", {})
            if message.get("role") == "assistant" and message.get("tool_calls"):
                batch.tool_counts.append((seq, len(message["tool_calls"])))
        elif kind == "created" and batch.native is None:
            batch.native = not event.get("data", {}).get("import_source")
        elif kind in {"status_changed", "turn_started", "completed", "failed"}:
            batch.transitions.append(event)
    return batch


def observe(service, run_id, batch):
    cursor = service.store.one("""SELECT c.tool_count,c.tool_event_seq,r.session_id,
        CASE WHEN :transitions>0 THEN r.control_data END AS control_data
        FROM research_run_cursors c JOIN research_runs r ON r.id=c.run_id WHERE c.run_id=:run""",
        {"run": run_id, "transitions": len(batch.transitions)})
    after = cursor["tool_event_seq"]
    if batch.through <= (after or 0):
        return
    count = cursor["tool_count"]
    if after in (None, 0):
        count = 0 if batch.native else None
    if count is not None:
        count += sum(size for seq, size in batch.tool_counts if seq > (after or 0))
    service.db.execute("""UPDATE research_run_cursors SET tool_count=:count,tool_event_seq=:through
        WHERE run_id=:run""", {"run": run_id, "count": count, "through": batch.through})
    update = {}
    if count is not None and cursor["tool_count"] != count:
        update["tool_count"] = count
    if batch.transitions:
        control = json.loads(cursor["control_data"])
        queue = _model_queue(control.get("model_queue") if after else None,
                             (event for event in batch.transitions if event["seq"] > (after or 0)))
        if queue != control.get("model_queue"):
            if queue is None:
                control.pop("model_queue")
            else:
                control["model_queue"] = queue
            service.db.execute("UPDATE research_runs SET control_data=:control WHERE id=:run",
                               {"run": run_id, "control": encode(control)})
            update["model_queue"] = queue
    if update:
        service.store.event(cursor["session_id"], "run_statistics_updated", {"run_id": run_id, **update})


def pending(service, limit=16, *, positions=None):
    target = service.db.target
    position = positions.get(target) if positions is not None else None
    after, through = position if position else (None, None)
    with service.db.transaction():
        rows = _pending_page(service, limit, after, through)
        if positions is not None and through is None and rows and len(rows) == limit:
            latest = service.store.one("SELECT created_at,id FROM research_runs ORDER BY created_at DESC,id DESC LIMIT 1")
            through = latest["created_at"], latest["id"]
    if positions is not None:
        if rows and len(rows) == limit:
            positions[target] = (rows[-1]["created_at"], rows[-1]["id"]), through
        else:
            positions.pop(target, None)
    return [row["id"] for row in rows]


def _pending_page(service, limit, after, through):
    parameters = {"limit": limit}
    selected = ""
    if after:
        parameters.update(created=after[0], run=after[1])
        selected = " AND (r.created_at>:created OR (r.created_at=:created AND r.id>:run))"
    if through:
        parameters.update(through_created=through[0], through_run=through[1])
        selected += " AND (r.created_at<:through_created OR (r.created_at=:through_created AND r.id<=:through_run))"
    # Keep the idle scan on the Run family and pending trace indexes. SQLite
    # only needs the large row for a live Run or a missing Core cursor.
    snapshot = "r.snapshot IS NOT NULL"
    control = "r.control_data"
    if service.db.dialect == "sqlite":
        snapshot = "EXISTS(SELECT 1 FROM research_runs d WHERE d.rowid=r.rowid AND d.snapshot IS NOT NULL)"
        control = "(SELECT d.control_data FROM research_runs d WHERE d.rowid=r.rowid)"
    observed = json_int(service.db.dialect, control, "snapshot", "last_event_seq")
    return service.store.all(f"""SELECT r.id,r.created_at FROM research_runs r
        LEFT JOIN research_run_cursors events ON events.run_id=r.id
        WHERE (r.id IN (SELECT id FROM research_runs WHERE trace_spec IS NULL OR trace_snapshot IS NULL)
            OR r.id IN (SELECT run_id FROM research_run_contexts WHERE trace_checkpoint IS NULL)
            OR (r.id,r.step_id) IN (SELECT run_id,id FROM research_steps
                WHERE status='committed' AND trace_record IS NULL)
            OR (r.kind='core' AND r.consumed=1 AND events.tool_event_seq IS NULL AND {snapshot})
            OR (r.kind!='auxiliary' AND r.consumed=0 AND r.status NOT IN ('pending_create','completed','failed','cancelled')
                AND (events.tool_event_seq IS NULL OR COALESCE({observed},0)>events.tool_event_seq))
            OR (r.kind='auxiliary' AND r.consumed=0 AND r.status!='pending_create'))
        AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d
            WHERE d.kind='session' AND d.id=r.session_id AND d.deleted_at IS NOT NULL)
        {selected} ORDER BY r.created_at,r.id LIMIT :limit""", parameters)


def step_counts(steps, runs):
    """Sum only Core work belonging to each Step, never its Spirit/support runs."""
    by_step = {}
    for run in runs:
        if run["kind"] == "core" and run.get("step_id"):
            by_step.setdefault(run["step_id"], []).append(run)
    for step in steps:
        owned = by_step.get(step["id"], [])
        queued = [run["model_queue"]["completed_ms"] for run in owned if run.get("model_queue")]
        if queued:
            step["model_queue_ms"] = sum(queued)
        for field in ("turn_count", "tool_count"):
            if owned and all(type(run.get(field)) is int for run in owned):
                step[field] = sum(run[field] for run in owned)
