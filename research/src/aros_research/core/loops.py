"""Loop creation and stage context within the Session's existing authority."""
import json

from aros_research.context.meta_trace import MODES, PHASES, ROLES
from .store import identity, now
from aros_research.loop_compat import LOOP_STARTED_KINDS, metadata, start_fields


def _agreed_delivery_sql(dialect, *, legacy=False):
    from aros_research.storage.sql import json_bool, json_text
    event_loop = json_text(dialect, "e.data", "loop_id")
    delivery = json_bool(dialect, "e.data", "delivery")
    delivery_task = json_text(dialect, "e.data", "delivery_task")
    recorded = f"""EXISTS(SELECT 1 FROM research_events e
        WHERE e.session_id=owner.id AND e.kind IN {LOOP_STARTED_KINDS} AND {event_loop}=c.id
        AND c.stage='research' AND ({delivery} OR {delivery_task} IS NOT NULL))"""
    if not legacy:
        return recorded
    return f"""({recorded} AND NOT EXISTS(SELECT 1 FROM research_goals g
        LEFT JOIN research_messages author ON author.id=g.source_message_id
        WHERE g.session_id=owner.id AND g.revision>c.goal_revision AND g.revision<=owner.goal_revision
            AND (author.actor IS NULL OR author.actor!='SessionSpirit')))"""


def _pending_delivery_sql(dialect):
    from aros_research.storage.sql import json_text
    decision = json_text(dialect, "review.result", "delivery")
    return f"COALESCE({decision}='pending', {_agreed_delivery_sql(dialect, legacy=True)})"


def _completed_loop(dialect, *, columns=None):
    from aros_research.storage.sql import json_int, json_text
    from aros_research.spirit.boundary import current_step_sql, latest_review_sql, outcome_id_sql
    columns = columns or f"""c.id AS loop_id,t.id AS step_id,r.id AS run_id,review.result,
        {_pending_delivery_sql(dialect)} AS delivery"""
    return f"""SELECT {columns}
        FROM research_sessions owner JOIN research_loops c ON c.id=owner.current_loop
        JOIN research_steps t ON {current_step_sql('owner')} AND t.status='committed'
        JOIN research_runs r ON r.step_id=t.id AND r.kind='spirit' AND r.id=({latest_review_sql('t.id')})
        JOIN research_commands review ON review.id={outcome_id_sql('r.id')}
        WHERE c.status='completed'
        AND {json_text(dialect, 'review.result', 'status')}='complete'
        AND {json_int(dialect, 'review.result', 'goal_revision')}=owner.goal_revision"""


def agreed_delivery_of_active_research(service, session_id, *, legacy=False):
    row = service.store.one(
        f"SELECT {_agreed_delivery_sql(service.db.dialect, legacy=legacy)} AS delivery FROM research_sessions owner "
        "JOIN research_loops c ON c.id=owner.current_loop WHERE owner.id=:session AND c.status='active'",
        {"session": session_id})
    return bool(row and row["delivery"])


def _completed_research(dialect, *, columns=None):
    return _completed_loop(dialect, columns=columns) + " AND c.stage='research'"


def alignment_pending_sql(dialect):
    from aros_research.storage.sql import json_int, json_text
    from aros_research.spirit.boundary import outcome_id_sql
    # The closing review covers the goal actually considered, which can be newer
    # than the goal at Loop admission. Retained Loops may have no review receipt.
    # Ask for one owner's unique review. An EXISTS here can make PostgreSQL
    # join all Sessions to every review with the same goal revision.
    # A Loop starts at the then-current revision. Reviews can only advance
    # it, so a goal unchanged since admission needs no history scan.
    # Decode status inside the aggregate. A WHERE predicate can be pushed
    # down into a scan of other Sessions' command bodies before the join.
    return f"""(({_completed_research(dialect, columns='r.id')} AND owner.id=s.id) IS NOT NULL
        OR EXISTS(SELECT 1 FROM research_loops c WHERE c.id=s.current_loop AND c.status='completed'
            AND s.goal_revision>c.goal_revision
            AND s.goal_revision>COALESCE((SELECT MAX(CASE
                    WHEN {json_text(dialect, 'review.result', 'status')} IN ('complete','stop')
                    THEN {json_int(dialect, 'review.result', 'goal_revision')} END)
                FROM research_steps t JOIN research_runs r ON r.step_id=t.id AND r.kind='spirit'
                JOIN research_commands review ON review.id={outcome_id_sql('r.id')}
                WHERE t.session_id=s.id AND t.loop_id=c.id),
                c.goal_revision)))"""


def completed_handoff(service, session_id, *, research_only=False):
    """Derive the next responsibility from the saved review, without scheduling it."""
    query = _completed_research if research_only else _completed_loop
    row = service.store.one(query(service.db.dialect) +
        " AND owner.id=:session", {"session": session_id})
    if row is None:
        return None
    return {"source_loop_id": row["loop_id"], "step_id": row["step_id"], "run_id": row["run_id"],
            "completion_reason": json.loads(row["result"])["completion_reason"]}


def handoff_spirit_sql(dialect):
    from aros_research.spirit.boundary import current_step_sql, latest_review_sql
    # SQLite can otherwise scan every historical Step and repeat the same
    # latest-ordinal lookup for each. Start from each active Session instead.
    join = "CROSS JOIN" if dialect == "sqlite" else "JOIN"
    return f"""handoff_spirit AS MATERIALIZED (
        SELECT owner.id,owner.current_loop,owner.paused,owner.cancelled,owner.goal_revision,
            owner.max_steps,owner.max_total_tokens,({latest_review_sql('t.id')}) AS run_id
        FROM research_sessions owner {join} research_steps t ON {current_step_sql('owner')}
        WHERE owner.paused=0 AND owner.cancelled=0 AND t.status='committed')"""


def _has_budget_sql(dialect):
    from .allowance import known_tokens_sql
    used = known_tokens_sql(dialect, "owner.id")
    return f"""(owner.max_steps IS NULL OR (SELECT COUNT(*) FROM research_steps used WHERE used.session_id=owner.id)<owner.max_steps)
        AND (owner.max_total_tokens IS NULL OR ({used})<owner.max_total_tokens)"""


def _handoff_ready_sql(dialect, *, batch):
    from .decisions import pending_sql
    from aros_research.storage.sql import json_int, json_text
    next_stage = json_text(dialect, "review.result", "next_loop", "stage")
    human_seq = json_int(dialect, "review.result", "human_seq")
    return f"""owner.paused=0 AND owner.cancelled=0
        AND ({next_stage} IS NOT NULL OR {_pending_delivery_sql(dialect)})
        AND NOT EXISTS(SELECT 1 FROM research_commands done WHERE done.id='delivery-handoff:' || c.id)
        AND NOT EXISTS(SELECT 1 FROM research_commands done WHERE done.id='loop-handoff:' || c.id)
        AND NOT {pending_sql('owner.id', batch=batch)}
        AND NOT EXISTS(SELECT 1 FROM research_replies q WHERE q.session_id=owner.id
            AND q.state IN ('pending','awaiting','needs_attention'))
        AND NOT EXISTS(SELECT 1 FROM research_messages m LEFT JOIN research_replies q ON q.message_id=m.id
            WHERE m.session_id=owner.id AND m.actor='human' AND m.kind='communication'
                AND m.seq>COALESCE({human_seq},0) AND q.message_id IS NULL)"""


def pending_handoff_sessions_sql(dialect):
    from aros_research.storage.sql import json_int, json_text
    # On SQLite, start with the materialized owners and look up both IDs.
    # Reversing either join can walk every historical Loop or review.
    join = "CROSS JOIN" if dialect == "sqlite" else "JOIN"
    return f"""SELECT owner.id FROM handoff_spirit owner
        {join} research_loops c ON c.id=owner.current_loop AND c.status='completed'
        LEFT JOIN research_commands replay ON replay.id='spirit-completion-replay:' || owner.run_id
            AND replay.operation='spirit_completion'
        {join} research_commands review ON review.id=COALESCE(replay.id,'spirit-completion:' || owner.run_id)
        WHERE {json_text(dialect, 'review.result', 'status')}='complete'
            AND {json_int(dialect, 'review.result', 'goal_revision')}=owner.goal_revision
            AND {_handoff_ready_sql(dialect, batch=True)} AND {_has_budget_sql(dialect)}"""


def handoff_status_sql(dialect, *, batch=False):
    """A saved next stage may still need more steps or tokens."""
    state = f"CASE WHEN {_has_budget_sql(dialect)} THEN 'pending' ELSE 'budget_exhausted' END"
    return f"""({_completed_loop(dialect, columns=state)}
        AND owner.id=s.id AND {_handoff_ready_sql(dialect, batch=batch)} LIMIT 1)"""


def valid_route(agent, phase):
    return (agent is None and phase is None) or (agent in ROLES and phase in PHASES)


def check_start_stage(stage, delivery):
    if stage not in ("research", "delivery"):
        raise ValueError("Agent Loop stage must be research or delivery")
    if delivery and stage != "research":
        raise ValueError("Only a research Loop can schedule a delivery")


def start_options(agent, phase, delivery, *, stage=None, mode=None, max_steps=None):
    if mode is not None and mode not in MODES:
        raise ValueError("Unknown research mode")
    if max_steps is not None and (type(max_steps) is not int or max_steps < 1):
        raise ValueError("The Loop Step limit must be a positive integer")
    if not valid_route(agent, phase):
        raise ValueError("Select a Core agent and phase together")
    if type(delivery) is not bool:
        raise ValueError("delivery must be a boolean")
    options = {"agent": agent, "phase": phase} if agent is not None else {}
    if stage is not None:
        check_start_stage(stage, delivery)
        options["stage"] = stage
    if delivery:
        options["delivery"] = True
    return options


def create(service, session, *, mode, max_steps, stage, agent=None, phase=None, delivery=False,
           handoff=None, initiator_run_id=None, expected_domain_revision=None):
    """Called under the owner's Session transaction and Loop coordination."""
    # The first worker can synchronize immediately, without queuing another
    # write to allocate the Session allowance after publishing loop_started.
    from .allowance import register
    register(service, session["id"])
    ident = identity("loop")
    ordinal = service.db.execute("""INSERT INTO research_loops
        (id,session_id,ordinal,goal_revision,mode,max_steps,status,next_role,next_phase,stage,created_at)
        SELECT :id,:session,COUNT(*)+1,:goal,:mode,:steps,'active',:agent,:phase,:stage,:created
        FROM research_loops WHERE session_id=:session RETURNING ordinal""",
        {"id": ident, "session": session["id"], "goal": session["goal_revision"],
         "mode": mode, "steps": max_steps, "stage": stage, "created": now(),
         "agent": agent or ROLES[0], "phase": phase or PHASES[0]}).fetchone()[0]
    service.db.execute("UPDATE research_sessions SET current_loop=:loop,mode=:mode,cancelled=0 WHERE id=:session",
                       {"loop": ident, "mode": mode, "session": session["id"]})
    if session["cancelled"]:
        service._queue_domain_control(session, "resume", f"loop-domain-resume:{ident}",
                                      expected_revision=expected_domain_revision)
    event = {"loop_id": ident, "ordinal": ordinal, "stage": stage, "state": "Begin"}
    if delivery:
        event["delivery"] = True
    if handoff is not None:
        event["handoff"] = handoff
    if initiator_run_id is not None:
        event["initiator_run_id"] = initiator_run_id
    service.store.event(session["id"], "loop_started", event)
    return ident


def _start_record(service, session_id, loop_id):
    from aros_research.storage.sql import json_text
    event_loop = json_text(service.db.dialect, "data", "loop_id")
    started = service.store.one(f"""SELECT data FROM research_events
        WHERE session_id=:session AND kind IN {LOOP_STARTED_KINDS} AND {event_loop}=:loop ORDER BY seq LIMIT 1""",
        {"session": session_id, "loop": loop_id})
    return start_fields(metadata(json.loads(started["data"]))) if started else {}


def context(service, session):
    loop = next((item for item in session["loops"] if item["id"] == session["current_loop"]), None)
    if not loop:
        return None
    result = {key: loop[key] for key in ("id", "ordinal", "stage", "status", "goal_revision") if key in loop}
    result["started_at"] = loop["created_at"]
    used = sum(step["loop_id"] == loop["id"] for step in session["steps"])
    result["budget"] = {"max_steps": loop["max_steps"], "steps_used": used,
        "steps_remaining": None if loop["max_steps"] is None else max(0, loop["max_steps"] - used)}
    event = _start_record(service, session["id"], loop["id"])
    if event.get("delivery") and loop.get("stage") == "research" and loop["status"] == "active":
        result["delivery"] = True
    if event.get("handoff"):
        result["handoff"] = event["handoff"]
    return result


def _human_input_after_handoff(service, session_id, run_id):
    """A dialogue reply does not revise the plan frozen by the Step handoff."""
    from aros_research.storage.sql import json_text
    message = json_text(service.db.dialect, "e.data", "message_id")
    run = json_text(service.db.dialect, "data", "run_id")
    return service.store.one(f"""SELECT m.id FROM research_events e
        JOIN research_messages m ON m.id={message} AND m.session_id=e.session_id
        WHERE e.session_id=:session AND e.kind IN ('message','decision_resolved')
            AND m.kind IN ('communication','decision_reply') AND (m.recipient IS NULL OR m.recipient='SessionSpirit')
            AND m.actor='human' AND e.seq>(SELECT seq FROM research_events WHERE session_id=:session
                AND kind='spirit_completion_reviewed' AND {run}=:run ORDER BY seq DESC LIMIT 1)
        LIMIT 1""", {"session": session_id, "run": run_id}) is not None


def continue_handoff(service, session_id):
    """Schedule the saved plan after result and human-reply consumption, once."""
    from aros_research.loop_work import coordinate, can_start, refresh
    query = f"""SELECT s.current_loop FROM research_sessions s
        WHERE s.id=:session AND {handoff_status_sql(service.db.dialect)}='pending'"""
    if not service.store.one(query, {"session": session_id}):
        return
    with coordinate(service, session_id):
        refresh(service, session_id)
        current = service.store.require("research_sessions", session_id)
        completed = service.store.one(_completed_loop(service.db.dialect) + " AND owner.id=:session",
                                      {"session": session_id})
        if completed is None:
            return
        review = json.loads(completed["result"])
        plan = review.get("next_loop")
        command = ("loop-handoff:" if plan else "delivery-handoff:") + current["current_loop"]
        with service.store.transaction(session_id, command_id=command):
            selected = service.store.one(query, {"session": session_id})
            if not selected or selected["current_loop"] != current["current_loop"]:
                return
            if not can_start(service, session_id):
                return
            if review.get("routing") and _human_input_after_handoff(service, session_id, completed["run_id"]):
                service.db.execute("UPDATE research_loops SET status='active' WHERE id=:loop",
                                   {"loop": completed["loop_id"]})
                return
            if plan:
                service._start_loop(session_id, stage=plan["stage"], mode=plan["mode"],
                                    agent=plan.get("agent"), phase=plan.get("phase"),
                                    delivery=plan["stage"] == "research" and bool(completed["delivery"]),
                                    command_id=command)
            else:
                service._start_loop(session_id, mode="writing", stage="delivery", command_id=command)


def model_view(loop, actor):
    """Research content without the persistence and scheduling envelope."""
    result = {}
    reason = (loop.get("handoff") or {}).get("completion_reason")
    if reason:
        result["prior_results"] = reason
    if actor == "SessionSpirit":
        if loop.get("stage"):
            result["stage"] = loop["stage"]
        if loop.get("delivery"):
            result["agreed_delivery"] = True
    return result


def instructions(loop, actor="SessionSpirit", *, mode=None):
    if actor != "SessionSpirit":
        if mode == "discovery" and loop.get("stage") == "research" and loop.get("delivery"):
            return ("Delivery is scheduled separately. Follow any later human changes to that plan. "
                    "Resolve the research question and preserve what the deliverable needs.")
        return ("Advance the current research goal using the latest human corrections. "
                "Choose the approach that best addresses the open question. "
                "Prior suggestions can change with new findings.")
    if loop.get("stage") == "delivery":
        return ("This Agent Loop serves Synthesis & Delivery. Develop the requested result from the research. "
                "Judge completion by what the person can actually use.")
    if loop.get("delivery"):
        return ("The original plan included a separate deliverable. "
                "Reassess what remains due against the current goal, human corrections and work already supplied.")
    return "Guide this Agent Loop by the current goal and latest human input."
