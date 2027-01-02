import json
from functools import lru_cache

from aros_research.run_statistics import model_queue_view
from aros_research.storage.sql import json_int, json_text

MODEL_WAIT_REASONS = ("configuration", "model_error", "model_recovery", "provider_unavailable", "context_limit",
                      "context_refresh", "output_limit", "model_limit", "model", "model_unavailable", "waiting_for_model")
STOPPED_MODEL = "reason IN ('configuration','model_error','model_limit') AND COALESCE(code,'')!=''"
RESERVED_HEADROOM = "budget_headroom_reserved"
INPUT_TOO_LARGE = "budget_input_too_large"
CLOSING_CONFLICT = ("The delegated request needs tokens reserved for this Run to finish. "
                    "Increase the session token limit to continue.")
BUDGET_WAIT = f"(reason='budget' OR (reason='budget_group' AND COALESCE(code,'')!='{RESERVED_HEADROOM}'))"


def waiting_review_sql(dialect):
    from aros_research.spirit.boundary import current_step_sql, latest_review_sql, outcome_id_sql

    # Resolve the last Step before checking its status. A later uncommitted
    # Step supersedes the old wait too. Only decode this review's own receipt.
    outcome = json_text(dialect, "completion.result", "status")
    return f"""SELECT review.id FROM research_runs review
        WHERE review.id=(SELECT ({latest_review_sql('t.id')}) FROM research_steps t
            WHERE {current_step_sql('s')} AND t.status='committed')
        AND review.consumed=1
        AND EXISTS(SELECT 1 FROM research_loops loop WHERE loop.id=s.current_loop AND loop.status='active')
        AND (SELECT {outcome} FROM research_commands completion
            WHERE completion.id={outcome_id_sql('review.id')}
            AND completion.operation='spirit_completion')='waiting_for_work'"""


def session_status_sql(service, *, batch=False):
    return _session_status(service.db.dialect, batch)


@lru_cache(maxsize=8)
def _session_status(dialect, batch, live=True):
    from aros_research.spirit.boundary import UNPREPARED, attention_sql
    from .decisions import pending_sql
    from .loops import alignment_pending_sql

    working = """EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id
        AND r.kind!='auxiliary' AND r.consumed=0 AND r.status IN ('ready','running','pending_create'))"""
    run_status = f"""
        WHEN {model_attention_sql(dialect, 's.id')} THEN 'needs_attention'
        WHEN {working} THEN 'running'
        WHEN EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id
            AND r.kind!='auxiliary' AND r.consumed=0 AND r.status='waiting') THEN ({waiting_status_sql(dialect)})""" if live else ""
    waiting = f"EXISTS({waiting_review_sql(dialect)})" if live else "review.id IS NOT NULL"
    return f"""CASE WHEN s.cancelled=1 THEN 'cancelled' WHEN s.paused=1 THEN 'paused'
        WHEN {pending_sql('s.id', batch=batch)} THEN 'waiting_for_human'
        WHEN EXISTS(SELECT 1 FROM research_steps t WHERE t.session_id=s.id AND t.status='needs_attention') THEN 'needs_attention'
        WHEN EXISTS(SELECT 1 FROM research_replies q WHERE q.session_id=s.id AND q.state='needs_attention') THEN 'needs_attention'
        WHEN {attention_sql(dialect)} THEN 'needs_attention'
        {run_status}
        WHEN {waiting} THEN 'waiting_for_condition'
        WHEN EXISTS(SELECT 1 FROM research_loops c WHERE c.session_id=s.id AND c.status='active')
            OR EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id AND r.consumed=0 AND r.kind!='auxiliary')
            OR {UNPREPARED} THEN 'running'
        WHEN (SELECT status FROM research_loops c WHERE c.id=s.current_loop)='budget_exhausted' THEN 'budget_exhausted'
        WHEN {alignment_pending_sql(dialect)} THEN 'idle'
        WHEN s.current_loop IS NOT NULL THEN 'completed'
        WHEN s.max_steps IS NOT NULL AND s.max_steps <= (SELECT COUNT(*) FROM research_steps st WHERE st.session_id=s.id)
            THEN 'budget_exhausted' ELSE 'idle' END"""


def control_view(command):
    if command["command_id"] is None:
        return None
    return {"command_id": command["command_id"], "action": command["action"],
            "status": "applied" if command["control_state"] == "done" else command["control_state"],
            "requested_at": command["requested_at"], "error": command["control_error"]}


def _context_request_join(dialect, run):
    def source(key):
        return json_text(dialect, "request.job", "source_cursor", key)

    def current(key):
        return json_text(dialect, f"{run}.control_data", "snapshot", key)

    return f"""LEFT JOIN research_context_requests request ON request.seq=CASE
        WHEN {run}.status='waiting' AND {current('waiting_reason')} IN ('context_limit','context_refresh')
        THEN (SELECT MAX(seq) FROM research_context_requests
            WHERE run_id={run}.id AND session_id={run}.session_id) END
        AND (request.state IN ('pending','organizing','resume_pending')
            OR (request.state='needs_capacity' AND (
                CAST({source('revision')} AS BIGINT)={run}.revision OR (
                    {source('context_version')}={current('context_version')}
                    AND {source('message_count')}={current('message_count')}
                    AND COALESCE({source('context_policy')},'')=COALESCE({current('context_policy')},'')))))"""


def _budget_wait_join(dialect, run):
    control = f"{run}.control_data"
    # A main Run can wait for a set of tool calls or for its current organizer.
    # Match only the live dependency even if an older wait is still recorded.
    reason = json_text(dialect, control, "snapshot", "waiting_reason")
    saved = json_text(dialect, control, "snapshot", "closing_dependencies")
    legacy = json_text(dialect, control, "snapshot", "budget_waits")
    # Older snapshots have only Run ids. Preserve their unversioned wait until re-observed.
    if dialect == "postgresql":
        old = f"(SELECT jsonb_object_agg(value,CAST(NULL AS bigint)) FROM jsonb_array_elements_text(CAST({legacy} AS jsonb)))"
        entries = "jsonb_each_text"
        targets = f"COALESCE(CAST({saved} AS jsonb),{old})"
    else:
        entries = "json_each"
        targets = f"COALESCE({saved},(SELECT json_group_object(value,NULL) FROM json_each({legacy})))"
    group = json_text(dialect, control, "spec", "budget_group_id")
    organizer = json_text(dialect, "request.job", "organizer", "run_id")
    child_reason = json_text(dialect, "child.control_data", "snapshot", "waiting_reason")
    child_code = json_text(dialect, "child.control_data", "snapshot", "error_code")
    dependencies = f"{entries}(CASE WHEN {run}.status='waiting' AND {reason}='external_tools' THEN {targets} END)"
    return f"""LEFT JOIN {dependencies} dependency ON TRUE
        LEFT JOIN research_runs child ON child.id=COALESCE(dependency.key,
            CASE WHEN request.state!='needs_capacity' THEN {organizer} END)
            AND child.session_id={run}.session_id AND child.kind='auxiliary'
            AND child.consumed=0 AND child.status='waiting'
            AND {child_reason} IN ('budget','budget_group')
            AND ((dependency.key IS NULL AND child.actor='ContextOrganizer')
                OR (dependency.key IS NOT NULL
                    AND (dependency.value IS NULL OR child.revision=CAST(dependency.value AS bigint))
                    AND {json_text(dialect, "child.control_data", "spec", "budget_group_id")}={group}
                    AND ({child_reason}='budget_group' OR {child_code}='{INPUT_TOO_LARGE}')))"""


def _delegated_budget_error(dialect, run):
    error = json_text(dialect, "child.control_data", "snapshot", "error")
    code = json_text(dialect, "child.control_data", "snapshot", "error_code")
    holder = json_text(dialect, error, "details", "closing_reservation_run_id")
    return f"""CASE WHEN {code}='{INPUT_TOO_LARGE}' OR (dependency.key IS NOT NULL
        AND {code}='{RESERVED_HEADROOM}' AND {holder}={run}.id) THEN {error} END"""


def _run_error(row):
    if row["capacity_request"]:
        return {"code": "needs_capacity", "message": row["context_error"] or "Context needs more capacity.",
                "retryable": False, "details": {"job_id": row["capacity_request"]}}
    if row["delegated_error"]:
        error = json.loads(row["delegated_error"])
        if error["code"] == RESERVED_HEADROOM:
            error.update(code="budget_closing_conflict", message=CLOSING_CONFLICT, retryable=True)
        error["details"] = {**(error.get("details") or {}), "run_id": row["child_id"]}
        if row["child_reason"] == "budget":
            error["details"]["budget_scope"] = "run"
        return error
    if row["run_error"] is not None:
        return json.loads(row["run_error"])


def update_activity(service, sessions, *, include_session=False, runs=None):
    from aros_research.spirit.boundary import current_step_sql, latest_review_sql, retry_condition_sql

    # A workspace or snapshot already has the complete Run directory from
    # this transaction. Once consumed, no Run can be a live Main or own a wait.
    live = runs is None or any(not run["consumed"] and run["kind"] != "auxiliary" for run in runs)
    current = activity(service, [item["id"] for item in sessions], include_session=include_session, live=live)
    blocked = {}
    for item in sessions:
        item.update(current[item["id"]])
        if item["status"] == "needs_attention" and item["loop_status"] == "active":
            blocked[item["id"]] = item
    if not blocked:
        return
    # A consumed Spirit is no longer the live Main. Its handoff owns the error.
    values = {f"session_{i}": sid for i, sid in enumerate(blocked)}
    placeholders = ",".join(f":{name}" for name in values)
    message = json_text(service.db.dialect, "review.result", "error")
    for row in service.store.all(f"""SELECT s.id AS session_id,t.id AS step_id,r.id AS run_id,{message} AS message
            FROM research_sessions s JOIN research_steps t ON {current_step_sql("s")}
            JOIN research_runs r ON r.id=({latest_review_sql("t.id")})
            JOIN research_commands review ON {retry_condition_sql(service.db.dialect, "r.id")}
            WHERE s.id IN ({placeholders}) AND t.status='committed' AND r.session_id=s.id
            AND r.consumed=1 AND review.operation='spirit_completion'""", values):
        if row["message"]:
            blocked[row.pop("session_id")]["handoff_error"] = row


@lru_cache(maxsize=8)
def _activity_sql(dialect, placeholders, include_session, batch, live=True):
    from .loops import handoff_status_sql
    extra = (f"s.scope,s.goal_revision,s.max_steps,{_session_status(dialect, batch, live)} AS session_status,"
             if include_session else "")
    run_fields = f"""
        step.ordinal AS step_number,step.phase AS step_phase,
        r.id AS run_id,r.actor,r.kind,r.status,r.revision,
        r.reason AS waiting_reason,
        {json_text(dialect, 'r.control_data', 'model_queue')} AS model_queue,
        {json_text(dialect, 'r.control_data', 'snapshot', 'error')} AS run_error,
        r.capacity_request,r.context_error,r.delegated_error,r.child_id,r.child_reason,
        (SELECT o.error FROM research_outbox o
            WHERE o.session_id=r.session_id AND o.run_id=r.id AND o.state='pending'
                AND o.error IS NOT NULL ORDER BY o.seq LIMIT 1) AS delivery_error""" if live else "NULL AS run_id"
    run_joins = f"""
        LEFT JOIN (SELECT live.*,ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY CASE
                WHEN status='waiting' AND {STOPPED_MODEL} THEN 0
                WHEN status IN ('ready','running','pending_create') THEN 1
                WHEN status='waiting' AND ({BUDGET_WAIT} OR child_code!='{RESERVED_HEADROOM}') THEN 2
                WHEN capacity_request IS NOT NULL OR delegated_error IS NOT NULL THEN 3
                WHEN status IN ('completed','failed','cancelled') THEN 5 ELSE 4 END,
                CASE WHEN child_code='{INPUT_TOO_LARGE}' THEN 1 ELSE 0 END,
                created_at DESC,id DESC,child_id) AS position
            FROM (SELECT r.id,r.session_id,r.step_id,r.actor,r.kind,r.status,r.revision,r.control_data,r.created_at,
                    {json_text(dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS reason,
                    {json_text(dialect, 'r.control_data', 'snapshot', 'error_code')} AS code,
                    {json_text(dialect, 'child.control_data', 'snapshot', 'waiting_reason')} AS child_reason,
                    child.id AS child_id,{json_text(dialect, 'child.control_data', 'snapshot', 'error_code')} AS child_code,
                    {_delegated_budget_error(dialect, 'r')} AS delegated_error,
                    CASE WHEN request.state='needs_capacity' THEN request.id END AS capacity_request,
                    request.error AS context_error
                FROM research_runs r {_context_request_join(dialect, 'r')}
                    {_budget_wait_join(dialect, 'r')}
                WHERE r.session_id IN ({placeholders}) AND r.consumed=0
                    AND r.kind IN ('core','spirit','dialogue','branch')) live
            ) r ON r.session_id=s.id AND r.position=1
        LEFT JOIN research_steps step ON step.id=r.step_id AND step.loop_id=s.current_loop""" if live else ""
    review_condition = "r.id IS NULL AND " if live else ""
    return f"""SELECT s.id,s.current_loop,{extra}
        active_loop.status AS loop_status,active_loop.stage AS loop_stage,
        COALESCE({json_int(dialect, 'ending.data', 'goal_revision')},active_loop.goal_revision) AS loop_goal_revision,
        CASE WHEN {json_text(dialect, 'ending.data', 'status')}='stop'
                 AND {json_int(dialect, 'ending.data', 'goal_revision')}=s.goal_revision
            THEN {json_text(dialect, 'ending.data', 'source_message_id')} END AS stopped_by_message_id,
        CASE WHEN active_loop.status='completed' THEN {handoff_status_sql(dialect, batch=batch)} END AS handoff_status,
        c.command_id,{json_text(dialect, 'c.payload', 'action')} AS action,
        c.state AS control_state,c.created_at AS requested_at,c.error AS control_error,
        review.id AS waiting_review_id,review.step_id AS waiting_step_id,
        {run_fields}
        FROM research_sessions s
        LEFT JOIN research_loops active_loop ON active_loop.id=s.current_loop
        LEFT JOIN research_events ending ON ending.seq=CASE WHEN active_loop.status='completed' THEN (
            SELECT e.seq FROM research_events e WHERE e.session_id=s.id AND e.kind='spirit_completion_reviewed'
                AND {json_text(dialect, 'e.data', 'loop_id')}=active_loop.id
                AND {json_text(dialect, 'e.data', 'status')} IN ('complete','stop')
            ORDER BY e.seq DESC LIMIT 1) END
        LEFT JOIN research_outbox c ON c.command_id=(SELECT command_id FROM research_outbox
            WHERE session_id=s.id AND operation='domain_control' ORDER BY seq DESC LIMIT 1)
        {run_joins}
        LEFT JOIN research_runs review ON {review_condition}review.id=({waiting_review_sql(dialect)})
        WHERE s.id IN ({placeholders})"""


def activity(service, session_ids, *, include_session=False, live=True):
    if not session_ids:
        return {}
    values = {f"session_{index}": ident for index, ident in enumerate(session_ids)}
    placeholders = ",".join(f":{name}" for name in values)
    dialect = service.db.dialect
    rows = service.store.all(_activity_sql(dialect, placeholders, include_session, len(values) > 1, live), values)
    result = {row["id"]: {
        **({"stopped_by_message_id": row["stopped_by_message_id"]} if row["stopped_by_message_id"] else {}),
        "loop_status": row["loop_status"], "loop_stage": row["loop_stage"],
        "loop_goal_revision": row["loop_goal_revision"], "handoff_status": row["handoff_status"],
        "control": control_view(row), "main_run": None if row["run_id"] is None else {
        "step_number": row["step_number"], "phase": row["step_phase"],
        "id": row["run_id"], "actor": row["actor"], "kind": row["kind"], "status": row["status"],
        "revision": row["revision"], "waiting_reason": row["waiting_reason"],
        **model_queue_view(row),
        "error": _run_error(row),
        "delivery_error": row["delivery_error"]}, "pending_work": None} for row in rows}
    if include_session:
        for row in rows:
            result[row["id"]].update(
                scope=json.loads(row["scope"]), current_loop=row["current_loop"], status=row["session_status"],
                goal_revision=row["goal_revision"], max_steps=row["max_steps"])
    waiting = {row["id"]: row for row in rows if row["waiting_review_id"] is not None}
    if waiting:
        for ident, row in waiting.items():
            result[ident]["pending_work"] = {"loop_id": row["current_loop"],
                "review_run_id": row["waiting_review_id"], "step_id": row["waiting_step_id"], "runs": []}
        values = {f"waiting_{index}": ident for index, ident in enumerate(waiting)}
        placeholders = ",".join(f":{name}" for name in values)
        pending = service.store.all(f"""SELECT r.id,r.session_id,r.actor,r.kind,r.status,r.revision,
            {json_text(dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS waiting_reason,
            {json_text(dialect, 'r.control_data', 'model_queue')} AS model_queue,
            {json_text(dialect, 'r.control_data', 'snapshot', 'error_code')} AS error_code
            FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
            WHERE s.id IN ({placeholders}) AND {json_text(dialect, 'r.control_data', 'spec', 'domain', 'loop_id')}=s.current_loop
                AND r.status NOT IN ('completed','failed','cancelled')
            ORDER BY r.created_at,r.id""", values)
        for run in pending:
            run.update(model_queue_view(run))
            result[run.pop("session_id")]["pending_work"]["runs"].append(run)
    return result


def model_attention_sql(dialect, session):
    return f"EXISTS({stopped_model_runs_sql(dialect, session)})"


def stopped_model_runs_sql(dialect, session):
    reason = json_text(dialect, "r.control_data", "snapshot", "waiting_reason")
    code = json_text(dialect, "r.control_data", "snapshot", "error_code")
    return f"""SELECT id,revision FROM (SELECT r.id,r.revision,{reason} AS reason,{code} AS code
        FROM research_runs r WHERE r.session_id={session} AND r.kind!='auxiliary'
        AND r.consumed=0 AND r.status='waiting') waiting WHERE {STOPPED_MODEL}"""


def _waiting_runs_sql(dialect, session):
    owner = "COALESCE(child.control_data,parent.control_data)"
    reason = json_text(dialect, owner, "snapshot", "waiting_reason")
    code = json_text(dialect, owner, "snapshot", "error_code")
    return f"""SELECT COALESCE(child.id,parent.id) AS id,
            COALESCE(child.revision,parent.revision) AS revision,
            {reason} AS reason, {code} AS code,
            {_delegated_budget_error(dialect, 'parent')} AS delegated_error,
            CASE WHEN request.state='needs_capacity' THEN request.id END AS capacity_request
        FROM research_runs parent
        {_context_request_join(dialect, 'parent')}
        {_budget_wait_join(dialect, 'parent')}
        WHERE parent.session_id={session} AND parent.kind!='auxiliary' AND parent.consumed=0 AND parent.status='waiting'
            AND NOT EXISTS(
                SELECT 1 FROM research_budget_groups g WHERE g.session_id=parent.session_id AND {reason}='budget_group'
                    AND g.synced_revision>0 AND g.synced_revision<g.revision)"""


def blocked_runs_sql(dialect, session, state):
    condition = (BUDGET_WAIT if state == "budget_exhausted" else
                 f"{STOPPED_MODEL} OR (code='{RESERVED_HEADROOM}' AND delegated_error IS NOT NULL)")
    return f"""SELECT id,revision,reason,CASE WHEN delegated_error IS NOT NULL THEN code END AS delegated_code
        FROM ({_waiting_runs_sql(dialect, session)}) waiting WHERE {condition}"""


def capacity_blocked_requests_sql(dialect, session):
    return f"SELECT capacity_request FROM ({_waiting_runs_sql(dialect, session)}) waiting WHERE capacity_request IS NOT NULL"


def waiting_status_sql(dialect):
    waits = ",".join(f"'{value}'" for value in MODEL_WAIT_REASONS)
    return f"""SELECT CASE
        WHEN COUNT(CASE WHEN {BUDGET_WAIT} THEN 1 END)>0 THEN 'budget_exhausted'
        WHEN COUNT(capacity_request)>0 OR COUNT(delegated_error)>0 THEN 'needs_attention'
        WHEN COUNT(CASE WHEN reason IN ({waits}) THEN 1 END)>0 THEN 'waiting_for_model'
        ELSE 'waiting_for_condition' END FROM ({_waiting_runs_sql(dialect, 's.id')}) waiting"""
