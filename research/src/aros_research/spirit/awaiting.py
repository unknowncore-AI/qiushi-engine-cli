"""Resume the same Main tool call when an observed condition changes."""
import json
import math
import time

from aros_research.client import HarnessError
from aros_research.core.store import encode, now
from aros_research.core.run_identity import registered, same_scope

TOOL_DESCRIPTION = (
    " wait_for checkpoints this conversation until all supplied conditions hold: a finished Step "
    "(step_id or ordinal), terminal run_ids/task_ids, loop_status, or not_before (Unix seconds). "
    "A model blocker, branch finding, repeated-call notice or sibling wait result can return control before completion. "
    "Independent Core work continues during ordinary Spirit observation. A Step handoff waits "
    "for its decision before the next Core starts; no model calls are made to poll. "
    "New human input returns control to this Main. Do independent work first, then wait_for alone."
)
TOOL_PROPERTIES = {"condition": {"type": "object", "minProperties": 1, "additionalProperties": False,
    "properties": {
        "step_id": {"oneOf": [{"type": "string", "minLength": 1}, {"type": "integer", "minimum": 1}]},
        "run_ids": {"type": "array", "minItems": 1, "items": {"type": "string", "minLength": 1}},
        "task_ids": {"type": "array", "minItems": 1,
                     "description": "Knowledge or parallel task identifiers, or execution IDs returned by shell/job.",
                     "items": {"type": "string", "minLength": 1}},
        "not_before": {"type": "number", "minimum": 0},
        "loop_status": {"type": "string", "enum": ["idle", "active", "completed", "budget_exhausted", "cancelled", "paused"]},
    }}}
RUN_TERMINAL = {"completed", "cancelled", "failed"}
TASK_TERMINAL = RUN_TERMINAL | {"timed_out"}


def _condition(value):
    properties = TOOL_PROPERTIES["condition"]["properties"]
    if not isinstance(value, dict) or not value or set(value) - properties.keys():
        raise ValueError("Supply Step, Run, task, loop or time conditions")
    step = value.get("step_id")
    if "step_id" in value and not ((type(step) is int and step > 0) or (isinstance(step, str) and step.strip())):
        raise ValueError("step_id is a saved Step id or positive ordinal")
    for key in ("run_ids", "task_ids"):
        if key in value and (not isinstance(value[key], list) or not value[key]
                or any(not isinstance(item, str) or not item.strip() for item in value[key])):
            raise ValueError(f"{key} needs existing identifiers")
    due = value.get("not_before", 0)
    if type(due) not in (int, float) or not math.isfinite(due) or due < 0:
        raise ValueError("not_before is a nonnegative Unix timestamp")
    if "loop_status" in value and value["loop_status"] not in properties["loop_status"]["enum"]:
        raise ValueError("Use a current loop_status")
    return value


def _loop(service, session_id):
    session = service.store.require("research_sessions", session_id)
    if session["cancelled"]:
        return "cancelled"
    if session["paused"]:
        return "paused"
    row = service.store.one("SELECT status FROM research_loops WHERE id=:id", {"id": session["current_loop"]})
    return row["status"] if row else "idle"


def _step(service, session_id, step):
    column = "ordinal" if type(step) is int else "id"
    row = service.store.one(f"SELECT id,ordinal,status FROM research_steps WHERE session_id=:session AND {column}=:step",
                            {"session": session_id, "step": step})
    if row is None and isinstance(step, str):
        raise ValueError("Unknown Step id; a future Step is selected by its ordinal")
    return row


def _unfinished(step):
    return step is None or step["status"] not in {"committed", "cancelled", "needs_attention"}


def _handoff_dependencies(service, session_id):
    from ..loop_work import running_agents
    from .boundary import _latest_run, _outcome, pending_initiators

    step = service.store.one("""SELECT t.id,t.loop_id,t.status,t.run_id
        FROM research_sessions s JOIN research_loops l ON l.id=s.current_loop AND l.status='active'
        LEFT JOIN research_steps t ON t.session_id=s.id AND t.loop_id=l.id
        WHERE s.id=:session ORDER BY t.ordinal DESC LIMIT 1""", {"session": session_id})
    if not step:
        return ()
    if step["id"] is None:
        return pending_initiators(service, session_id)
    if _unfinished(step):
        return (step["run_id"],)
    review = _latest_run(service, step) if step["status"] == "committed" else None
    if not review:
        return ()
    if not review["consumed"]:
        return (review["id"],)
    # End can be reconsidered only after the Loop's own outstanding work returns.
    if (_outcome(service, review["id"]) or {}).get("status") == "waiting_for_work":
        return [item["id"] for item in running_agents(service, session_id, step["loop_id"])]
    return ()


def _circular_wait(service, run, condition):
    """Run IDs can cross Sessions. Step ordinals and handoffs are local to each waiter."""
    selected = ("SELECT jsonb_array_elements_text(CAST(:runs AS jsonb))" if service.db.dialect == "postgresql"
                else "SELECT value FROM json_each(:runs)")
    pending = [(run["session_id"], condition)]
    visited, handoffs = set(), set()
    while pending:
        dependencies = set()
        for session_id, current in pending:
            dependencies.update(current.get("run_ids", ()))
            if session_id not in handoffs and (current.get("loop_status") == "completed" or
                    ("step_id" in current and _unfinished(_step(service, session_id, current["step_id"])))):
                dependencies.update(_handoff_dependencies(service, session_id))
                handoffs.add(session_id)
        if run["id"] in dependencies:
            return True
        dependencies -= visited
        if not dependencies:
            break
        visited.update(dependencies)
        # An explicit branch can hold a Main even when the Main has no wait_for call.
        rows = service.store.all(f"""SELECT r.session_id,w.condition,b.run_id AS branch FROM research_runs r
            LEFT JOIN research_waits w ON w.run_id=r.id AND w.status='waiting'
            LEFT JOIN research_branches b ON b.source_run_id=r.id AND b.owns_pause=1 AND b.status!='merged'
            WHERE r.id IN ({selected})
                AND r.consumed=0 AND r.status NOT IN ('completed','cancelled','failed')""",
            {"runs": encode(list(dependencies))})
        pending = []
        for row in rows:
            if row["condition"]:
                pending.append((row["session_id"], json.loads(row["condition"])))
            if row["branch"]:
                pending.append((row["session_id"], {"run_ids": [row["branch"]]}))
    return False


def _support_tasks(service, session_id, identifiers, budget_waits):
    from aros_research.loop_work import coordinate
    from aros_research.storage.sql import json_text

    with coordinate(service, session_id):
        works = {}
        for identifier in dict.fromkeys(identifiers):
            rows = service.store.all("""SELECT id,kind,task_id FROM research_support_work
                WHERE session_id=:session AND task_id=:task""", {"session": session_id, "task": identifier})
            if len(rows) > 1:
                raise ValueError("Task identifier is ambiguous; use its native Run identifier")
            if rows:
                works[identifier] = rows[0]
        if not works:
            return {}
        if service.support_work is None:
            raise ValueError("Registered task observations are unavailable")
        state = service.support_work(service, session_id, None, task_ids=list(works), budget_waits=budget_waits)
        pending = {item["id"]: item for item in state["pending"]}
        completed = {}
        status = json_text(service.db.dialect, "result", "status")
        for identifier in state["current_results"]:
            row = service.store.one(f"SELECT work_id,{status} AS status FROM research_support_results WHERE id=:id",
                                    {"id": identifier})
            if row is None:
                raise RuntimeError("Task owner returned an unavailable result")
            completed[row["work_id"]] = row["status"]
        observed = {}
        for identifier, work in works.items():
            ready = work["id"] in completed
            current = pending.get(work["id"], {})
            status = completed[work["id"]] if ready else current.get("status")
            if status is None:
                raise RuntimeError("Task owner returned no observation")
            if status == "missing":
                raise ValueError("The registered task is no longer available; select existing work")
            observed[identifier] = ({"id": identifier, "kind": work["kind"], "status": status,
                                    **({"blocked": current["blocked"]} if current.get("blocked") else {})}, ready)
        return observed


def _observe(service, session_id, condition, run, budget_waits, scope):
    observed = {"time": time.time(), "loop_status": _loop(service, session_id)}
    satisfied = observed["time"] >= condition.get("not_before", 0)
    if "loop_status" in condition:
        satisfied &= observed["loop_status"] == condition["loop_status"]
    dependency = run
    if run["kind"] == "branch":
        # A corrected branch keeps its source Main. Parallel replies hold no pause.
        dependency = service.store.one("""SELECT r.id,r.kind FROM research_branches b
            JOIN research_runs r ON r.id=b.source_run_id
            WHERE b.run_id=:run AND b.owns_pause=1 AND b.status!='merged'""", {"run": run["id"]}) or run
    owns_route = dependency["kind"] == "core"
    if dependency["kind"] == "spirit" and ("step_id" in condition or "loop_status" in condition):
        from .boundary import _review
        handoff = _review(service, dependency["id"])
        owns_route = bool(handoff and handoff.get("routing"))
    if (owns_route and "loop_status" in condition
            and observed["loop_status"] != condition["loop_status"]):
        raise ValueError("Finish this research handoff before waiting for the Loop to advance")
    if "step_id" in condition:
        step = _step(service, session_id, condition["step_id"])
        observed["step"] = step
        finished = not _unfinished(step)
        if not finished and owns_route:
            raise ValueError("Finish this research handoff before waiting for this or a later Step")
        satisfied &= finished
    # The current Loop is retained after completion. A future Step also needs a Loop.
    if condition.get("loop_status") == "idle" and (
            run["current_loop"] is not None or ("step" in observed and _unfinished(observed["step"]))):
        observed["blocked"] = [{"run_id": run["id"], "waiting_reason": "external_tools",
            "error": {"code": "unreachable_condition", "message":
                "Loop status idle means no Loop has started. Use completed for the end of a Loop "
                "or wait for the specific Step or Run."}}]
    support = _support_tasks(service, session_id, condition["task_ids"], budget_waits) if "task_ids" in condition else {}
    for key in ("run_ids", "task_ids"):
        if key not in condition:
            continue
        observed[key] = []
        for identifier in condition[key]:
            if key == "task_ids" and identifier in support:
                item, ready = support[identifier]
                observed[key].append(item)
                if item.get("blocked"):
                    observed.setdefault("blocked", []).extend(item["blocked"])
                satisfied &= ready
                continue
            try:
                item = service.gateway.get(identifier) if key == "run_ids" else service.gateway.execution(identifier)
                origin = item if key == "run_ids" else service.gateway.get(item["run_id"]) if item.get("run_id") else None
            except HarnessError as error:
                if ((error.status == 400 and error.error.get("code") == "invalid_request")
                        or (error.status == 404 and error.error.get("code") == "not_found")):
                    raise ValueError(f"Use an existing {key} identifier: {identifier}. {error}") from error
                raise
            if origin is None or (not same_scope(origin["spec"]["scope"], scope)
                    and not registered(service, session_id, origin["spec"])):
                raise ValueError("Wait for work in this research scope")
            if key == "run_ids" and identifier in {run["id"], dependency["id"]}:
                raise ValueError("A Run cannot wait for its own completion")
            if item["status"] == "unknown":
                raise ValueError(f"The execution state of {identifier} is unknown; inspect its saved receipt")
            observed[key].append({"id": identifier, "status": item["status"]})
            if key == "run_ids":
                from ..support_results import model_blocker
                blocker = model_blocker(item, budget_waits=budget_waits)
                if blocker is not None:
                    observed.setdefault("blocked", []).append(blocker)
                elif (item["status"] == "waiting" and item.get("waiting_reason") == "external_tools"
                      and service.support_work is not None):
                    nested = service.support_work(service, session_id, None, run_snapshots=[item], budget_waits=budget_waits)
                    if nested.get("blocked"):
                        observed.setdefault("blocked", []).extend(nested["blocked"])
            satisfied &= item["status"] in (RUN_TERMINAL if key == "run_ids" else TASK_TERMINAL)
    return bool(satisfied), observed


def _human_input_ids(service, run, tool_call_id, after, native):
    call_index = next((i for i, message in enumerate(native)
        if any(call["tool_call_id"] == tool_call_id for call in message.get("tool_calls", []))), len(native))
    # Inputs can arrive after the model issued wait_for but before its durable
    # wait row exists. Their applied native position preserves that ordering.
    identifiers = set()
    suffix = ":" + run["id"]
    for message in native[call_index + 1:]:
        if message.get("role") == "user":
            identifier = message["message_id"]
            identifiers.add(identifier.removesuffix(suffix))
    params = {"session": run["session_id"], "actor": run["actor"],
              "run": run["id"], "prefix": "input:" + run["id"] + ":"}
    params.update({f"input{index}": identifier for index, identifier in enumerate(sorted(identifiers))})
    unread = " OR m.id IN (" + ",".join(":" + key for key in params if key.startswith("input")) + ")" if identifiers else ""
    humans = service.store.all(f"""SELECT m.id,m.seq FROM research_messages m
        LEFT JOIN research_outbox o ON o.run_id=:run AND o.operation='input' AND o.command_id=:prefix || m.id
        WHERE m.session_id=:session AND m.actor='human' AND m.kind!='mode_revision'
        AND (m.recipient IS NULL OR m.recipient=:actor)
        AND (o.command_id IS NOT NULL{unread}) ORDER BY m.seq""", params)
    if not humans:
        return []
    from .continuity import organized_inputs
    visible = {message["message_id"] for message in native[:call_index] if message.get("role") == "user"}
    visible |= organized_inputs(service, run["id"], native[:call_index])
    # Harness queues live input until the pending tool group has its results.
    # An accepted input receipt alone cannot establish that this model read it.
    # Only input routed to this Main interrupts its wait; Session history is
    # inherited separately at the next research/context boundary.
    selected, unresolved = [], {}
    for human in humans:
        mid = human["id"]
        if human["seq"] > after or mid in identifiers:
            selected.append(mid)
        elif mid not in visible and mid + suffix not in visible:
            unresolved[params["prefix"] + mid] = mid
    if unresolved:
        # A reassigned reply can retain its original input ID. Decode only
        # unmatched deliveries. PostgreSQL jsonb rejects NUL in unrelated text.
        keys = ("SELECT jsonb_array_elements_text(CAST(:commands AS jsonb))" if service.db.dialect == "postgresql"
                else "SELECT value FROM json_each(:commands)")
        for row in service.db.execute(f"""SELECT command_id,payload FROM research_outbox
                WHERE run_id=:run AND operation='input' AND command_id IN ({keys})""",
                {"run": run["id"], "commands": encode(list(unresolved))}):
            alias = json.loads(row["payload"]).get("message_id")
            if alias and alias not in visible:
                selected.append(unresolved[row["command_id"]])
    return selected


def _human_inputs(service, run, tool_call_id, after, native):
    selected = _human_input_ids(service, run, tool_call_id, after, native)
    if not selected:
        return []
    params = {f"message{index}": identifier for index, identifier in enumerate(selected)}
    keys = ",".join(":" + key for key in params)
    return service.store.all(f"""SELECT id,seq,created_at,kind,human_user_id,recipient,source_message_id,content,sources
        FROM research_messages WHERE id IN ({keys}) ORDER BY seq""", params)


def _pending_notice(service, run_id, condition):
    """Let Main read an already queued notice about the work it is waiting on."""
    from aros_research.support_results import FINAL_RECEIPT
    tasks, runs = condition.get("task_ids", ()), condition.get("run_ids", ())
    if not tasks and not runs:
        return False
    rows = service.store.all(f"""SELECT w.task_id,r.result FROM research_support_results r
        JOIN research_support_work w ON w.id=r.work_id
        WHERE r.target_run_id=:run AND r.observed_at IS NULL AND r.delivered_at IS NOT NULL
        AND NOT ({FINAL_RECEIPT})""", {"run": run_id})
    return any(row["task_id"] in tasks or json.loads(row["result"])["run_id"] in runs for row in rows)


def _latest_input(message):
    return {"id": message["id"], "content_reference": "human_message"}


def wait_inputs(result):
    """Read the exact batch from either a linked or a full wait receipt."""
    messages = result.get("human_messages", [])
    latest = result.get("human_message")
    if messages and latest and messages[-1] == _latest_input(latest):
        return [*messages[:-1], latest]
    return messages


def handle_wait(service, session_id, arguments, *, actor, run_id, tool_call_id, snapshot=None, link_wait_input=False):
    from ..support_results import partial_wait_group
    from .communication import MAIN_ACTORS, tool_result
    condition = _condition(arguments.get("condition"))
    # A worker may have read this revision before it acquired the tool call.
    known = snapshot["revision"] if snapshot and snapshot["spec"]["run_id"] == run_id else None
    run = service.store.one("""SELECT r.id,r.session_id,r.actor,r.kind,r.revision,s.scope,s.current_loop,
        CASE WHEN r.revision=:known THEN NULL ELSE r.snapshot END AS snapshot
        FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
        WHERE r.id=:run""", {"run": run_id, "known": known})
    if run is None:
        raise KeyError(run_id)
    if actor not in MAIN_ACTORS or run["session_id"] != session_id or run["actor"] != actor:
        raise ValueError("Use the current Main and Session")
    identifier = f"wait:{run_id}:{tool_call_id}"
    saved = service.store.one("SELECT * FROM research_waits WHERE id=:id", {"id": identifier})
    if not saved and "action" in arguments:
        from aros_research.instruction_access import check_action_fields
        check_action_fields(service, arguments)
    if saved and saved["condition"] != encode(condition):
        raise ValueError("The tool call already names different wait conditions")
    if saved and saved["result"]:
        return {"status": "completed", "result": tool_result(tool_call_id, json.loads(saved["result"]))}
    initial_human_seq = service.db.execute(
        """SELECT COALESCE(MAX(seq),0) FROM research_messages WHERE session_id=:session AND actor='human'
        AND kind!='mode_revision' AND (recipient IS NULL OR recipient=:actor)""", {"session": session_id, "actor": actor}).fetchone()[0]
    after = saved["human_seq"] if saved else initial_human_seq
    if known is None or run["revision"] != known:
        snapshot = json.loads(run["snapshot"] or "{}")
    native = snapshot.get("messages", [])
    budget_waits = set()
    owner = None
    if _human_input_ids(service, run, tool_call_id, after, native):
        satisfied = False
        observed = {"time": time.time(), "loop_status": _loop(service, session_id)}
    else:
        scope = json.loads(run["scope"])
        satisfied, observed = _observe(service, session_id, condition, run, budget_waits, scope)
        # Concurrent registrations in different Sessions must see one another.
        # Polling existing waits and observing the gateway need no shared lock.
        if not saved and not satisfied and ("run_ids" in condition or "step_id" in condition
                                           or condition.get("loop_status") == "completed"):
            owner = ("research_waits", encode([scope["user_id"], scope["workspace_id"]]))
    with service.store.transaction(session_id, owner=owner):
        saved = service.store.one("SELECT * FROM research_waits WHERE id=:id", {"id": identifier})
        if saved and saved["condition"] != encode(condition):
            raise ValueError("The tool call already names different wait conditions")
        if saved is None:
            service.db.execute("""INSERT INTO research_waits
                (id,session_id,run_id,tool_call_id,condition,human_seq,initial_loop_status,status,created_at)
                VALUES(:id,:session,:run,:call,:condition,:human,:loop,'waiting',:created)""",
                {"id": identifier, "session": session_id, "run": run_id, "call": tool_call_id,
                 "condition": encode(condition), "human": initial_human_seq, "loop": observed["loop_status"], "created": now()})
            saved = service.store.require("research_waits", identifier)
            service.store.event(session_id, "wait_started", {"run_id": run_id, "tool_call_id": tool_call_id, "condition": condition})
        if saved["result"]:
            return {"status": "completed", "result": tool_result(tool_call_id, json.loads(saved["result"]))}
        humans = _human_inputs(service, run, tool_call_id, saved["human_seq"], native)
        status = ("human_input" if humans else "ready" if satisfied else
                  "dependency_blocked" if observed.get("blocked") else None)
        sibling = status is None and partial_wait_group(native, tool_call_id=tool_call_id)
        if sibling:
            status = "support_update"
        if status is None and _pending_notice(service, run_id, condition):
            status = "support_update"
        if (status is None and observed["loop_status"] in {"completed", "cancelled", "budget_exhausted"}
                and observed["loop_status"] != saved["initial_loop_status"]):
            status = "research_stopped"
        if status is None and _circular_wait(service, run, condition):
            status = "dependency_blocked"
            observed["blocked"] = [{"run_id": run_id, "waiting_reason": "external_tools",
                "error": {"code": "circular_wait", "message":
                    "This wait depends on work that needs this Run to proceed. "
                    "Continue your part or finish the handoff before waiting for that work."}}]
        if status is None:
            if budget_waits:
                from ..support_results import record_budget_wait
                record_budget_wait(service, session_id, run_id, run["revision"], budget_waits)
            return {"status": "waiting_for_condition", "wait_id": identifier}
        result = {"status": status, "condition": condition, "observed": observed}
        if sibling:
            result["reason"] = "another_wait_returned"
        if status == "human_input":
            from .session_read import prepare_human_messages
            prepare_human_messages(service, session_id, humans)
            if any(item["kind"] == "goal_revision" for item in humans):
                current = service.store.one("""SELECT m.id,s.goal_revision FROM research_sessions s
                    JOIN research_messages m ON m.session_id=s.id
                    WHERE s.id=:session AND m.kind='goal_revision' ORDER BY m.seq DESC LIMIT 1""",
                    {"session": session_id})
                for item in humans:
                    if current and item["id"] == current["id"]:
                        item["goal_revision"] = current["goal_revision"]
            # Keep the complete latest input at its original address. Freeze this
            # choice with the receipt, so retries see the same bytes across upgrades.
            result["human_message"] = humans[-1]
            if link_wait_input:
                humans[-1] = _latest_input(humans[-1])
            result["human_messages"] = humans
        service.db.execute("UPDATE research_waits SET status=:status,result=:result,resolved_at=:time WHERE id=:id",
                           {"status": status, "result": encode(result), "time": now(), "id": identifier})
        service.store.event(session_id, "wait_resolved", {"run_id": run_id, "tool_call_id": tool_call_id, "status": status})
    return {"status": "completed", "result": tool_result(tool_call_id, result)}
