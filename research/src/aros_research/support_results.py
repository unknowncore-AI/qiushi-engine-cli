"""Research assignments and result delivery; execution state stays with each task owner."""
from __future__ import annotations

from copy import deepcopy
from hashlib import sha256
import json

from .core.store import encode, identity, now
from .database import transaction
from .source_tools import source_call
from .storage.sql import json_int, json_text
from .support_parent import MAIN_WORK, MEMORY_ACTORS
from .preparatory_work import includes, loop_filter

TERMINAL = {"completed", "failed", "cancelled"}
TTCS_REPORT = "ttcs-report:"
REPETITION = "repeated-tool:"
NO_RESULT = "context-without-result"
FINAL_RECEIPT = (f"r.source_version NOT LIKE '{TTCS_REPORT}%' AND r.source_version NOT LIKE '{REPETITION}%' "
                 f"AND r.source_version <> '{NO_RESULT}'")


def record_closing_wait(service, session_id, parent, revision, closing):
    """Remember only dependencies of an actual, still unanswered tool call."""
    # A reservation can block its holder. A hard shortfall blocks every actual waiter.
    children = {child: rev for (owner, child), rev in closing.items() if owner in (None, parent) and child != parent}
    if not children:
        return
    query = """SELECT control_data FROM research_runs WHERE session_id=:session AND id=:id
               AND revision=:revision AND status='waiting' AND consumed=0 AND kind!='auxiliary'"""
    params = {"session": session_id, "id": parent, "revision": revision}

    def updated():
        row = service.store.one(query, params)
        if row is None:
            return
        control = json.loads(row["control_data"])
        current = control["snapshot"]
        if current.get("waiting_reason") != "external_tools":
            return
        saved = current.setdefault("closing_dependencies", {})
        additions = {child: rev for child, rev in children.items() if rev > saved.get(child, -1)}
        if additions:
            saved.update(additions)
            return control

    if updated() is not None:
        with service.store.transaction(session_id):
            if control := updated():
                service.db.execute("UPDATE research_runs SET control_data=:data WHERE id=:id",
                                   {"data": encode(control), "id": parent})


def model_blocker(snapshot, *, closing=None):
    from .core.status import MODEL_WAIT_REASONS

    error = snapshot.get("error")
    if snapshot.get("status") != "waiting" or not isinstance(error, dict):
        return None
    reason = snapshot.get("waiting_reason")
    if closing is not None and snapshot.get("revision") is not None and reason in {"budget", "budget_group"}:
        child = snapshot.get("run_id") or snapshot["spec"]["run_id"]
        if error.get("code") == "budget_input_too_large":
            closing[None, child] = snapshot["revision"]
        elif reason == "budget_group" and error.get("code") == "budget_headroom_reserved":
            holder = (error.get("details") or {}).get("closing_reservation_run_id")
            if holder:
                closing[holder, child] = snapshot["revision"]
    if reason not in MODEL_WAIT_REASONS:
        return None
    return {"run_id": snapshot.get("run_id") or snapshot["spec"]["run_id"],
            "waiting_reason": snapshot["waiting_reason"], "error": deepcopy(error)}


def report_ttcs(service, task_id, branch_id, run_id, call_id, text):
    result = {"task_id": task_id, "branch_id": branch_id, "run_id": run_id, "terminal": False,
              "content": [{"type": "text", "text": text}]}
    row = publish(service, "ttcs", task_id, result, source_version=TTCS_REPORT + encode([run_id, call_id]))
    if row is None:
        raise ValueError("This Scaling task has no registered Main")
    return row


def _current_repeat(snapshot):
    if snapshot.get("status") not in {"ready", "running"}:
        return
    messages = snapshot.get("messages", ())
    last = None
    for end in range(len(messages) - 1, -1, -2):
        reply = messages[end]
        if reply["role"] != "tool":
            return
        extensions = reply.get("provider_extensions") or {}
        usage = extensions.get("_aros_runtime_usage") or {}
        facts = usage.get("facts", {})
        tool = facts.get("tool") if facts.get("unchanged_calls") == 4 else None
        if tool:
            if any(m["message_id"] == reply["message_id"] for m in snapshot["spec"].get("messages", ())):
                return
            if last is None:
                return tool
        if not end or messages[end - 1]["role"] != "assistant":
            return
        calls = messages[end - 1].get("tool_calls", ())
        if len(calls) != 1 or calls[0]["tool_call_id"] != reply.get("tool_call_id"):
            return
        call = calls[0]
        content = reply.get("content", [])
        if usage:
            index = usage.get("content_index")
            if type(index) is not int or not 0 <= index <= len(content):
                return
            content = content[:index]
        current = (call["name"], encode(call["arguments"]), content, extensions.get("is_error") is True)
        if last is not None and current != last:
            return
        if tool:
            return tool if tool == call["name"] else None
        last = current


def _repeat_reason(reply):
    if (reply.get("provider_extensions") or {}).get("is_error") is not True:
        return
    content = reply.get("content")
    if not content or content[0].get("type") != "text":
        return
    try:
        detail = json.loads(content[0]["text"])
    except (ValueError, RecursionError):
        return
    if not isinstance(detail, dict) or not isinstance(detail.get("error"), str):
        return
    message = detail.get("message", detail["error"])
    if isinstance(message, str) and message:
        line = message[:201].splitlines()[0].strip()
        return line if len(line) <= 200 else line[:199] + "…"


def _delegation(app, spec, actor):
    if actor.startswith("TTCS/"):
        from .ttcs.results import report_origin
        return "ttcs", *report_origin(app.db_target("ttcs"), spec)
    with transaction(app.db_target("knowledge")) as db:
        owner = db.execute("""SELECT t.task_id FROM knowledge_agent_tasks t
            JOIN knowledge_tasks n ON n.task_id=t.current_task_id
            WHERE n.run_id=:run AND t.session_id=:session""",
            {"run": spec["run_id"], "session": spec["domain"]["session_id"]}).fetchone()
    if owner:
        return "knowledge", owner["task_id"], None


def report_repetition(app, service, snapshot, actor):
    """Forward a Harness observation to the Main that owns this delegation."""
    tool = _current_repeat(snapshot)
    if not tool:
        return
    spec = snapshot["spec"]
    session, run = spec["domain"]["session_id"], spec["run_id"]
    reason = _repeat_reason(snapshot["messages"][-1])
    key = [run, tool]
    if reason:
        key.append(sha256(reason.encode()).hexdigest())
    version = REPETITION + encode(key)
    if service.store.one("""SELECT r.id FROM research_support_work w
            JOIN research_support_results r ON r.work_id=w.id
            WHERE w.session_id=:session AND r.source_version=:v LIMIT 1""", {"session": session, "v": version}):
        return
    result = {"run_id": run, "terminal": False, "tool": tool, "unchanged_calls": 4}
    if reason:
        result["reason"] = reason
    owner = _delegation(app, spec, actor)
    if not owner:
        return
    kind, task, branch = owner
    if branch:
        result["branch_id"] = branch
    if service.store.one(f"""SELECT w.id FROM research_support_work w WHERE w.session_id=:session
            AND w.kind=:kind AND w.task_id=:task AND {MAIN_WORK}""",
            {"session": session, "kind": kind, "task": task}):
        publish(service, kind, task, {"task_id": task, **result}, source_version=version)


def report_resumption(app, service, request, spec):
    if request["kind"] != "auxiliary" or spec["domain"].get("kind") != "research_task":
        return
    receipt = json.loads(request["job"]).get("receipt") if request["job"] else None
    if not receipt or not receipt.get("turn_count"):
        return
    owner = _delegation(app, spec, request["actor"])
    if not owner:
        return
    kind, task, branch = owner
    session = request["session_id"]
    if not service.store.one(f"""SELECT w.id FROM research_support_work w
            WHERE w.kind=:kind AND w.task_id=:task AND w.session_id=:session AND {MAIN_WORK}
              AND NOT EXISTS (SELECT 1 FROM research_support_results r WHERE r.work_id=w.id
                              AND r.source_version NOT LIKE '{REPETITION}%')""",
            {"kind": kind, "task": task, "session": session}):
        return
    with transaction(app.db_target(kind)) as db:
        if kind == "ttcs":
            runs = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner", {"owner": "ttcs:" + task})
        else:
            run_id = json_text(db.dialect, "payload_json", "run_id")
            runs = db.execute(f"""SELECT {run_id} FROM knowledge_task_events WHERE task_id=:task
                AND kind IN ('prepared','continuation_requested')""", {"task": task})
        ids = encode([row[0] for row in runs])
    dialect = service.db.dialect
    members = ("SELECT jsonb_array_elements_text(CAST(:ids AS jsonb))"
               if dialect == "postgresql" else "SELECT value FROM json_each(:ids)")
    turns = json_int(dialect, "job", "receipt", "turn_count")
    windows = service.store.all(f"""SELECT DISTINCT run_id,{turns} AS turns FROM research_context_requests
        WHERE session_id=:session AND state='resumed' AND run_id IN ({members}) AND {turns}>0 LIMIT 2""",
        {"session": session, "ids": ids})
    if len(windows) == 2:
        result = {"task_id": task, "run_id": request["run_id"], "terminal": False,
                  "notice": "Two context refreshes with new model turns completed without an interim result."}
        if branch:
            result["branch_id"] = branch
        publish(service, kind, task, result, source_version=NO_RESULT)


def _partial_wait_group(messages):
    returned = set()
    for message in reversed(messages):
        if message["role"] == "tool":
            returned.add(message.get("tool_call_id"))
        elif message["role"] == "assistant":
            if not returned:
                return False
            waits = set()
            for call in message.get("tool_calls", ()):
                args = call.get("arguments")
                if not isinstance(args, dict) or call["name"] not in ("ttcs", "knowledge"):
                    continue
                if args.get("action") == "wait" or (call["name"] == "knowledge"
                        and args.get("action", "investigate") == "investigate" and not args.get("background")):
                    waits.add(call["tool_call_id"])
            return bool(waits & returned and waits - returned)
    return False


def wait_notice(service, spec, kind, task, *, snapshot=None, scaling=None):
    """A synchronous call can yield to Main without cancelling the active work."""
    session = spec["domain"].get("session_id")
    if not session:
        return None
    row = service.store.one(f"""SELECT r.result FROM research_support_work w
        JOIN research_support_results r ON r.work_id=w.id
        WHERE w.session_id=:session AND w.kind=:kind AND w.task_id=:task
        AND NOT ({FINAL_RECEIPT}) AND r.observed_at IS NULL
        AND r.delivered_at IS NULL AND r.target_run_id IS NULL ORDER BY r.created_at,r.id LIMIT 1""",
        {"session": session, "kind": kind, "task": task})
    if row:
        return json.loads(row["result"])
    if snapshot is not None:
        from .spirit.continuity import organized_inputs
        messages = snapshot.get("messages", ())
        run_id = spec["run_id"]
        queued = set()
        if spec["domain"].get("kind") in {"research_step", "spirit", "standalone"}:
            field = json_text(service.db.dialect, "payload", "message_id")
            queued = {item["input_id"] for item in service.store.all(f"""SELECT {field} AS input_id
                FROM research_outbox WHERE session_id=:session AND run_id=:run
                AND operation='input' AND state='done'""", {"session": session, "run": run_id})}
            queued.difference_update(item["message_id"] for item in messages if item["role"] == "user")
        if queued or scaling is not None:
            reported = set()
            visible = organized_inputs(service, run_id, messages, ttcs_runs=reported)
            if scaling is not None:
                from .ttcs.results import branch_update
                if update := branch_update(scaling, messages, organized=reported):
                    return update
            # Harness applies queued input after the tool group closes. Yield
            # the wait, not the child task. Harness delivers the original input.
            if queued - visible:
                return {"task_id": task, "terminal": False, "status": "input_pending"}
        if _partial_wait_group(messages):
            return {"task_id": task, "terminal": False, "status": "support_update",
                    "reason": "another_wait_returned"}


def publish_ttcs(service, collection):
    from .ttcs.results import task_view
    task = collection["result"]
    if not task["terminal"]:
        return
    for run in task["runs"]:
        if run.get("native_created") is False:
            _retire_uncreated(service, task["parent"]["session_id"], run["planned_run_id"], collection["receipt_id"],
                              status=run["status"])
    return publish(service, "ttcs", task["task_id"], task_view(task),
                   source_version=collection["receipt_id"], frozen_result=task)


def publish_knowledge(service, receipt):
    from .spirit.observations import project
    from .knowledge.task_results import response
    snapshot = receipt["snapshot"]
    result = {key: value for key, value in receipt.items() if key != "snapshot"}
    if "materials" in receipt and receipt.get("result_ref"):
        saved = service.store.one("""SELECT r.result FROM research_support_results r
            JOIN research_support_work w ON w.id=r.work_id
            WHERE w.kind='knowledge' AND w.task_id=:task AND r.source_version=:version""",
            {"task": receipt["task_id"], "version": encode(receipt["result_ref"])})
        if saved:
            return json.loads(saved["result"])
    if snapshot is None:
        if receipt["status"] not in {"cancelled", "failed"} or receipt.get("native_created") is not False:
            raise ValueError("A native support result needs its actual Run snapshot")
        work = service.store.one("SELECT session_id FROM research_support_work WHERE kind='knowledge' AND task_id=:task",
                                 {"task": receipt["task_id"]})
        if work:
            _retire_uncreated(service, work["session_id"], receipt["planned_run_id"], receipt["receipt_id"],
                              status=receipt["status"])
        publish(service, "knowledge", receipt["task_id"], result,
                source_version=encode(receipt["result_ref"]))
        return result
    result["result"] = project({"run_id": receipt["run_id"], "revision": snapshot["revision"],
                                "result": snapshot.get("result")}).get("result")
    result["error"] = snapshot.get("error")
    contribution = (receipt if "materials" in receipt else
                    response(receipt["task_id"], snapshot, receipt["result_ref"], receipt.get("coverage")))
    result["materials"] = contribution["materials"]
    if contribution.get("syntheses"):
        result["syntheses"] = contribution["syntheses"]
    if contribution.get("documents"):
        result["documents"] = contribution["documents"]
    if contribution.get("references"):
        result["references"] = contribution["references"]
    if contribution.get("organization"):
        result["organization"] = contribution["organization"]
    if receipt["status"] in TERMINAL:
        publish(service, "knowledge", receipt["task_id"], result,
                source_version=encode(receipt["result_ref"]))
    return result


def _retire_uncreated(service, session_id, run_id, receipt_id, *, status="cancelled"):
    """An owner's confirmed non-execution retires its preparation, not a native Run."""
    with service.store.transaction(session_id):
        changed = service.db.execute("""UPDATE research_runs SET status=:status,consumed=1
            WHERE id=:run AND session_id=:session AND status='pending_create' AND snapshot IS NULL""",
            {"run": run_id, "session": session_id, "status": status}).rowcount
        if changed:
            service.store.event(session_id, "run_creation_" + status,
                                {"run_id": run_id, "support_receipt_id": receipt_id})


def register(service, kind, task_id, *, session_id, loop_id=None, origin_run_id=None,
             tool_call_id=None, delivery_mode="background"):
    if delivery_mode not in {"tool", "background"}:
        raise ValueError("Support delivery must use its tool call or background result")
    with service.store.transaction(session_id):
        service.store.require("research_sessions", session_id)
        if loop_id:
            loop = service.store.require("research_loops", loop_id)
            if loop["session_id"] != session_id:
                raise ValueError("The delegated work belongs to another Loop")
        if origin_run_id:
            run = service.store.require("research_runs", origin_run_id)
            if run["session_id"] != session_id:
                raise ValueError("The delegating Run belongs to another Session")
        values = dict(session_id=session_id, loop_id=loop_id, kind=kind, task_id=task_id,
                      origin_run_id=origin_run_id, tool_call_id=tool_call_id, delivery_mode=delivery_mode)
        old = service.store.one("SELECT * FROM research_support_work WHERE kind=:kind AND task_id=:task_id", values)
        if old:
            if any(old[key] != value for key, value in values.items()):
                raise ValueError("Delegated work already has a different research owner")
            return old
        row = {"id": identity("support"), **values, "created_at": now()}
        service.db.execute("""INSERT INTO research_support_work
            (id,session_id,loop_id,kind,task_id,origin_run_id,tool_call_id,delivery_mode,created_at)
            VALUES(:id,:session_id,:loop_id,:kind,:task_id,:origin_run_id,:tool_call_id,:delivery_mode,:created_at)""", row)
        service.store.event(session_id, "support_assigned", {key: row[key] for key in ("id", "loop_id", "kind", "task_id")})
        return row


def _legacy_ttcs_result(frozen):
    """Reconstruct the old full receipt for exact comparison, never storage."""
    from .ttcs.results import RUN_READ_INSTRUCTION, trace_ref
    result = deepcopy(frozen)
    result["trace_read"] = RUN_READ_INSTRUCTION
    for item in [*result["branches"], *([result["integration"]] if result.get("integration") else [])]:
        item.pop("tool_results", None)
        item["trace_ref"] = trace_ref(result["task_id"], item)
    for item in result.get("runs", []):
        item["trace_ref"] = trace_ref(result["task_id"], item)
    return result


def publish(service, kind, task_id, result, *, source_version, frozen_result=None):
    work = service.store.one("SELECT * FROM research_support_work WHERE kind=:kind AND task_id=:task",
                             {"kind": kind, "task": task_id})
    if not work:
        return None
    with service.store.transaction(work["session_id"]):
        old = service.store.one("SELECT * FROM research_support_results WHERE work_id=:work AND source_version=:version",
                                {"work": work["id"], "version": source_version})
        payload = encode(result)
        if old:
            if old["result"] != payload:
                previous = json.loads(old["result"])
                if kind == "ttcs" and frozen_result is not None:
                    from .ttcs.results import same_collection, task_view
                    if (result == task_view(frozen_result)
                            and (same_collection(previous, result) or previous == frozen_result
                                 or previous == _legacy_ttcs_result(frozen_result)
                                 or any(same_collection(previous, task_view(frozen_result, **options)) for options in (
                                     {"preserve_empty_text": True}, {"compact_assets": False},
                                     {"preserve_empty_text": True, "compact_assets": False})))):
                        return old
                added = {key for key in ("syntheses", "documents") if key not in previous and result.get(key)}
                if (kind != "knowledge" or not added
                        or {key: value for key, value in result.items() if key not in added} != previous):
                    raise ValueError("A published support result version cannot change")
                # Older Knowledge receipts omitted this projection of the same
                # native result. Retain the original identity and delivery state.
                service.db.execute("UPDATE research_support_results SET result=:result WHERE id=:id",
                                   {"result": payload, "id": old["id"]})
                old = {**old, "result": payload}
            return old
        row = {"id": identity("support_result"), "work_id": work["id"], "source_version": source_version,
               "result": payload, "created_at": now()}
        service.db.execute("""INSERT INTO research_support_results(id,work_id,source_version,result,created_at)
            VALUES(:id,:work_id,:source_version,:result,:created_at)""", row)
        service.store.event(work["session_id"], "support_result_available",
                            {"id": row["id"], "kind": kind, "task_id": task_id, "loop_id": work["loop_id"]})
        return row


def list_results(service, session_id, *, loop_id=None, after=None, limit=100, result_id=None, origin_run_id=None,
                 catalog_limit=None, kind=None, view="full"):
    if not 1 <= limit <= 1000:
        raise ValueError("limit must be between 1 and 1000")
    if view not in {"full", "summary"}:
        raise ValueError("Unknown support result view")
    if view == "summary" and catalog_limit is not None:
        raise ValueError("A result summary does not include its catalog")
    values = {"session": session_id, "limit": limit + 1}
    source_columns = "r.*,w.session_id,w.loop_id,w.kind,w.task_id,w.origin_run_id"
    result_fields = ("id", "work_id", "source_version", "created_at", "target_run_id", "message_id", "delivered_at", "observed_at")
    if view == "summary":
        source_columns = ",".join(f"r.{field}" for field in result_fields)
        source_columns += ",w.session_id,w.loop_id,w.kind,w.task_id,w.origin_run_id"
    if catalog_limit is not None:
        if result_id is None or type(catalog_limit) is not int or not 1 <= catalog_limit <= 100:
            raise ValueError("Saved result catalog reading requires result_id and a limit between 1 and 100")
        from .knowledge.task_catalog import page_columns, page_value
        from .storage.sql import json_text
        payload = "r.result"
        if service.db.dialect == "postgresql":
            source_columns += ",CAST(CASE WHEN w.kind='knowledge' THEN r.result ELSE NULL END AS jsonb) AS catalog_payload"
            payload = "r.catalog_payload"
        read = json_text(service.db.dialect, payload, "catalog", "read", "source_run_id")
        paged = f"(r.kind='knowledge' AND {read} IS NOT NULL)"
        payload = f"CASE WHEN {paged} THEN {payload} ELSE NULL END"
        columns = ",".join([*(f"r.{field}" for field in result_fields),
            f"CASE WHEN {paged} THEN NULL ELSE r.result END AS unpaged_result",
            *page_columns(service.db.dialect, payload, limit_parameter=":catalog_limit")])
        values["catalog_limit"] = catalog_limit
    conditions = ["w.session_id=:session"]
    if kind is not None:
        values["kind"] = kind
        conditions.append("w.kind=:kind")
    if loop_id is not None:
        values["loop"] = loop_id
        conditions.append("w.loop_id=:loop")
    if result_id is not None:
        values["result"] = result_id
        conditions.append("r.id=:result")
    if origin_run_id is not None:
        values["origin"] = origin_run_id
        conditions.append("w.origin_run_id=:origin")
    if after:
        marker = service.store.one("""SELECT r.created_at,r.id FROM research_support_results r
            JOIN research_support_work w ON w.id=r.work_id WHERE r.id=:id AND w.session_id=:session""",
            {"id": after, "session": session_id})
        if marker is None:
            raise ValueError("Unknown support result cursor")
        values.update(after_time=marker["created_at"], after_id=marker["id"])
        conditions.append("(r.created_at>:after_time OR (r.created_at=:after_time AND r.id>:after_id))")
    query = f"""SELECT {source_columns}
        FROM research_support_results r JOIN research_support_work w ON w.id=r.work_id WHERE """
    query += " AND ".join(conditions) + " ORDER BY r.created_at,r.id LIMIT :limit"
    if catalog_limit is not None:
        materialized = "MATERIALIZED " if service.db.dialect == "postgresql" else ""
        query = f"""WITH r AS {materialized}({query})
            SELECT {columns},r.session_id,r.loop_id,r.kind,r.task_id,r.origin_run_id FROM r
            ORDER BY r.created_at,r.id"""
    rows = service.store.all(query, values)
    if view == "summary":
        items = rows[:limit]
    elif catalog_limit is None:
        items = [{**row, "result": json.loads(row["result"])} for row in rows[:limit]]
    else:
        fields = (*result_fields, "session_id", "loop_id", "kind", "task_id", "origin_run_id")
        items = [{**{key: row[key] for key in fields}, "result": page_value(row, catalog_limit)
                  if row["body"] is not None else json.loads(row["unpaged_result"])} for row in rows[:limit]]
    return {"items": items, "has_more": len(rows) > limit, "next_after": items[-1]["id"] if items else after}


def outstanding(service, session_id, loop_id):
    selected = loop_filter(service, session_id, loop_id)
    return service.store.all(f"""SELECT w.id,w.kind,w.task_id,
        CASE WHEN r.id IS NULL THEN 'working' ELSE 'awaiting_main' END AS state
        FROM research_support_work w LEFT JOIN research_support_results r ON r.work_id=w.id
            AND {FINAL_RECEIPT}
        WHERE w.session_id=:session AND {selected} AND {MAIN_WORK}
        AND (r.id IS NULL OR r.observed_at IS NULL) ORDER BY w.created_at,w.id""",
        {"session": session_id, "loop": loop_id})


def ready(service, session_id, loop_id):
    selected = loop_filter(service, session_id, loop_id)
    return not service.store.one(f"""SELECT w.id FROM research_support_work w
        WHERE w.session_id=:session AND {selected} AND {MAIN_WORK}
        AND NOT EXISTS(SELECT 1 FROM research_support_results r WHERE r.work_id=w.id
            AND {FINAL_RECEIPT}) LIMIT 1""",
        {"session": session_id, "loop": loop_id})


def _waiting_for_result(snapshot, work):
    from .external_tools import pending_tools
    for call in pending_tools(snapshot):
        args = call.get("arguments", {})
        if (call["name"] == work["kind"] and args.get("action") == "wait"
                and args.get("task_id") == work["task_id"]):
            return True
        if (work["delivery_mode"] == "tool" and snapshot["spec"]["run_id"] == work["origin_run_id"]
                and call["tool_call_id"] == work["tool_call_id"]):
            return True
    return False


def _ttcs_directories(service, result):
    from .storage.sql import json_text

    task = result.get("result", result)
    items = [*task["branches"], *task.get("runs", []), *([task["integration"]] if task.get("integration") else [])]
    run_ids = dict.fromkeys(item.get("run_id") or (item.get("trace_ref") or {}).get("run_id") for item in items)
    values = {"run" + str(index): run_id for index, run_id in enumerate(run_ids) if run_id}
    if not values:
        return {}
    selected = ",".join(":" + key for key in values)
    field = json_text(service.db.dialect, "control_data", "spec", "working_directory")
    return {row["id"]: row["directory"] for row in service.store.all(
        f"SELECT id,{field} AS directory FROM research_runs WHERE id IN ({selected})", values)
        if row["directory"] is not None}


def model_result(kind, result, *, working_directory=None, catalog=True, spec=None, service=None):
    task = result.get("result", result) if isinstance(result, dict) else None
    if kind == "ttcs" and isinstance(task, dict) and "task_id" in task and "branches" in task:
        from .ttcs.results import first_delivery, has_run_reader, task_view
        view = task_view(result, directories=_ttcs_directories(service, result) if service else None)
        return first_delivery(view) if spec and has_run_reader(spec) else view
    if kind == "knowledge" and isinstance(result, dict) and "task_id" in result:
        from .knowledge.model_view import result_view
        from .knowledge.task_catalog import for_model
        if spec is not None:
            result = for_model(result, spec)
        if not catalog:
            result = {key: value for key, value in result.items() if key != "catalog"}
        return result_view("investigate", result, working_directory=working_directory)
    return result


def _knowledge_contribution(value):
    """status and wait expose the same contribution in different envelopes."""
    body = value.get("result", value)
    if body is None and value.get("status") in {"failed", "cancelled"}:
        body = {"content": [], "assets": []}
    if (not value.get("result_ref") or not isinstance(body, dict)
            or not isinstance(body.get("content"), list)):
        return None
    return {**{key: value.get(key) for key in ("task_id", "run_id", "status", "result_ref", "coverage", "error", "catalog")},
            **{key: value.get(key, []) for key in ("materials", "syntheses", "documents", "references", "organization")},
            "pending_input_count": value.get("pending_input_count", 0),
            "content": body["content"], "assets": body.get("assets", [])}


def _tool_result_matches(kind, value, expected, directory, *, original=None, spec=None, service=None):
    if not isinstance(value, dict):
        return False
    if expected.get("terminal") is False and (expected.get("unchanged_calls") or expected.get("notice")):
        return value.get("reason") == expected.get("reason") and all(
            value.get(key) == item for key, item in expected.items())
    if kind == "knowledge":
        if any(value.get(key) != expected.get(key) for key in ("task_id", "run_id", "result_ref")):
            return False
        if spec is not None:
            from .knowledge.task_catalog import for_model
            value = for_model(value, spec)
            if original is not None:
                original = for_model(original, spec)
        if not value.get("catalog") and expected.get("catalog"):
            if original is None or any(len(value.get(key, [])) != len(original.get(key, []))
                                       for key in ("materials", "syntheses", "documents", "references", "organization")):
                return False
            expected = model_result(kind, {key: item for key, item in original.items() if key != "catalog"},
                                    working_directory=directory, spec=spec)
    value = model_result(kind, value, working_directory=directory, spec=spec, service=service)
    if kind == "ttcs" and "branches" in value and "task_id" in value:
        from .ttcs.results import same_collection
        return same_collection(value, expected)
    if value == expected:
        return True
    if kind == "knowledge":
        contribution = _knowledge_contribution(value)
        return contribution is not None and contribution == _knowledge_contribution(expected)
    return False


def _message(service, row, run_id, working_directory=None, *, catalog=True, spec=None):
    result = json.loads(row["result"])
    intro = ("A Scaling branch reported this finding while the assignment was still in progress.\n"
             if row.get("kind") == "ttcs" and result.get("terminal") is False else
             "Completed delegated work for this research task. Read the result and its source references; "
             "these operations already occurred and are not commands to repeat.\n")
    if row["source_version"].startswith(REPETITION):
        intro = "The same tool call returned the same result four times in a row during this delegation.\n"
    elif row["source_version"] == NO_RESULT:
        intro = "Delegated work is still in progress.\n"
    elif row.get("kind") == "ttcs" and result.get("terminal") and spec:
        from .ttcs.results import changes_since, has_run_reader
        if has_run_reader(spec):
            # A later observation must not change the payload on retry. Never
            # assume another Main has seen the previous contributions.
            prior = service.store.one(f"""SELECT result FROM research_support_results r
                WHERE work_id=:work AND target_run_id=:run AND observed_at<=:at
                AND {FINAL_RECEIPT} AND id<>:current
                ORDER BY created_at DESC,id DESC LIMIT 1""",
                {"work": row["work_id"], "run": run_id, "at": row["created_at"],
                 "current": row["id"]})
            if prior:
                result = changes_since(result, json.loads(prior["result"]))
                intro = ("New or revised Scaling contributions since your last result. "
                         "Earlier contributions retain their original references.\n")
    return {"message_id": "support-result:" + row["id"] + ":" + run_id,
            "role": "user", "content": [{"type": "text", "text":
                intro + encode(model_result(row.get("kind"), result,
                                      working_directory=working_directory, catalog=catalog, spec=spec, service=service)) }]}


def _recipient(service, session_id):
    """Initial and late delivery follow the same research Main, including during creation."""
    return service.store.one("""SELECT id,status FROM research_runs WHERE session_id=:session AND consumed=0
        AND kind IN ('core','spirit','dialogue') AND status IN ('pending_create','ready','running','waiting','paused')
        ORDER BY CASE WHEN kind='core' THEN 0 WHEN kind='spirit' AND step_id IS NOT NULL THEN 1
                      WHEN kind='spirit' THEN 2 ELSE 3 END,created_at DESC LIMIT 1""", {"session": session_id})


def _delivery_scope(service, session_id, loop_id):
    """A discussion outside a Loop can receive work from the last finished Loop."""
    if loop_id is None:
        previous = service.store.one("""SELECT c.id,c.status FROM research_loops c JOIN research_sessions s
            ON s.current_loop=c.id WHERE s.id=:session""", {"session": session_id})
        if previous:
            if previous["status"] in {"active", "cancelled"}:
                return None
            loop_id = previous["id"]
    return {"session": session_id, "loop": loop_id}


def initial_inputs(service, session_id, loop_id, run_id):
    values = _delivery_scope(service, session_id, loop_id)
    if values is None:
        return []
    selected = loop_filter(service, session_id, values["loop"])
    rows = service.store.all(f"""SELECT r.*,w.kind FROM research_support_results r
        JOIN research_support_work w ON w.id=r.work_id
        WHERE w.session_id=:session AND ({selected}) AND {MAIN_WORK} AND r.observed_at IS NULL
        ORDER BY r.created_at,r.id""", values)
    if not rows:
        return []
    target = _recipient(service, session_id)
    if target is None or target["id"] != run_id:
        return []
    spec = json.loads(service.store.require("research_runs", run_id)["spec"])
    from .knowledge.task_catalog import supported
    messages = []
    for row in rows:
        message = _message(service, row, run_id, spec.get("working_directory", "."), catalog=supported(spec), spec=spec)
        messages.append(message)
        service.db.execute("""UPDATE research_support_results SET target_run_id=:run,message_id=:message
            WHERE id=:id""", {"id": row["id"], "run": run_id, "message": message["message_id"]})
    return messages


def _received(service, row, run_id, message_id):
    if row.get("delivered_at") is not None and row.get("target_run_id") == run_id:
        return
    with service.store.transaction(row["session_id"]):
        updated = service.db.execute("""UPDATE research_support_results SET target_run_id=:run,message_id=:message,
            delivered_at=:at WHERE id=:id AND (delivered_at IS NULL OR target_run_id!=:run)""",
            {"run": run_id, "message": message_id, "at": now(), "id": row["id"]}).rowcount
        if updated:
            service.store.event(row["session_id"], "support_result_delivered", {"id": row["id"], "run_id": run_id})


def observe_run(service, run_id):
    """Read native history only when a retained contribution needs observation."""
    run = service.store.one("""SELECT snapshot FROM research_runs run WHERE id=:id
        AND EXISTS(SELECT 1 FROM research_support_results r
            JOIN research_support_work w ON w.id=r.work_id
            WHERE w.session_id=run.session_id AND r.observed_at IS NULL)""", {"id": run_id})
    if run and run["snapshot"]:
        observe(service, json.loads(run["snapshot"]))


def observe(service, snapshot, *, origin_run_ids=(), received=None):
    """Record accepted inputs separately from inputs preceding a model response."""
    run_id = snapshot["spec"]["run_id"]
    run = service.store.one("SELECT kind FROM research_runs WHERE id=:run", {"run": run_id})
    auxiliary = bool(run and run["kind"] == "auxiliary")
    predecessors = {run_id, *origin_run_ids} if auxiliary else set()
    domain = snapshot["spec"].get("domain", {})
    session_id = domain.get("session_id")
    if not session_id:
        return set()
    observed = set()
    messages = snapshot.get("messages", [])
    calls = {call["tool_call_id"]: call for message in messages
             for call in message.get("tool_calls", [])}
    end = next((i for i in range(len(messages) - 1, -1, -1) if messages[i]["role"] == "assistant"), -1)
    seen = {message["message_id"] for message in messages[:max(0, end)]}
    tool_values = []
    for index, message in enumerate(messages):
        if message["role"] != "tool":
            continue
        for content in message.get("content", []):
            if content.get("type") == "text":
                try:
                    value = json.loads(content["text"])
                except (ValueError, TypeError):
                    continue
                if isinstance(value, dict):
                    call = calls.get(message.get("tool_call_id"))
                    tool_values.append((index, message["message_id"], value, call))
    visible = {message["message_id"] for message in messages}
    rows = service.store.all("""SELECT r.*,w.kind,w.task_id,w.loop_id,w.session_id,w.origin_run_id,
        origin.kind AS origin_kind,origin.actor AS origin_actor FROM research_support_results r
        JOIN research_support_work w ON w.id=r.work_id
        LEFT JOIN research_runs origin ON origin.id=w.origin_run_id
        WHERE w.session_id=:session AND r.observed_at IS NULL""",
        {"session": session_id})
    for row in rows:
        if auxiliary:
            if row["origin_run_id"] not in predecessors:
                continue
        elif row["origin_kind"] == "auxiliary" and row["origin_actor"] in MEMORY_ACTORS:
            continue
        message_id = "support-result:" + row["id"] + ":" + run_id
        assigned = row["target_run_id"] == run_id and row["message_id"] == message_id
        if not includes(service, session_id, domain.get("loop_id"), row["loop_id"]) and not assigned:
            continue
        native_message_id = message_id if message_id in visible else (
            row["message_id"] if auxiliary and row["message_id"] in visible else None)
        by_message = native_message_id in seen
        directory = snapshot["spec"].get("working_directory", ".")
        original = json.loads(row["result"])
        expected = model_result(row["kind"], original, working_directory=directory, spec=snapshot["spec"], service=service)
        candidates = ((index, ident, value) for index, ident, value, call in tool_values
                      if call is None or call["name"] == row["kind"]
                      or row["kind"] == "knowledge" and source_call(call))
        tool = next(((index, ident) for index, ident, value in candidates
                     if _tool_result_matches(row["kind"], value, expected, directory, original=original, spec=snapshot["spec"], service=service)
                     or isinstance(value.get("result"), dict)
                     and _tool_result_matches(row["kind"], value["result"], expected, directory, original=original, spec=snapshot["spec"], service=service)), None)
        if native_message_id is not None or tool is not None:
            _received(service, row, run_id, native_message_id or tool[1])
            if received is not None:
                received.add(row["id"])
        by_tool = tool is not None and tool[0] < end
        if by_message or by_tool:
            observed.add(row["id"])
            with service.store.transaction(session_id):
                updated = service.db.execute("""UPDATE research_support_results SET observed_at=:at,
                    target_run_id=:run WHERE id=:id AND observed_at IS NULL""",
                    {"at": now(), "run": run_id, "id": row["id"]}).rowcount
                if updated:
                    service.store.event(session_id, "support_result_observed", {"id": row["id"], "run_id": run_id})
    return observed


def deliver(service, session_id):
    session = service.store.require("research_sessions", session_id)
    if session["paused"] or session["cancelled"]:
        return
    rows = service.store.all(f"""SELECT r.*,w.kind,w.task_id,w.loop_id,w.session_id,w.delivery_mode,w.origin_run_id,w.tool_call_id
        FROM research_support_results r JOIN research_support_work w ON w.id=r.work_id
        WHERE w.session_id=:session AND {MAIN_WORK} AND r.observed_at IS NULL ORDER BY r.created_at,r.id""", {"session": session_id})
    if not rows:
        return
    target = _recipient(service, session_id)
    if target is None or target["status"] in {"pending_create", "paused"}:
        return
    snapshot = service.gateway.get(target["id"])
    from .core.dispatch import dispatch, observe as observe_run
    observe_run(service, snapshot)
    received_ids = set()
    observe(service, snapshot, received=received_ids)
    if snapshot["status"] in TERMINAL:
        return
    scope = _delivery_scope(service, session_id, snapshot["spec"]["domain"].get("loop_id"))
    if scope is None:
        return
    deliveries = []
    for row in rows:
        if row["id"] in received_ids or not includes(service, session_id, session["current_loop"], row["loop_id"]):
            continue
        if not includes(service, session_id, scope["loop"], row["loop_id"]):
            continue
        if row["delivered_at"] is not None and row["target_run_id"] == target["id"]:
            continue
        if _waiting_for_result(snapshot, row):
            continue
        message_id = "support-result:" + row["id"] + ":" + target["id"]
        if any(message["message_id"] == message_id for message in snapshot["messages"]):
            continue
        command_id = message_id + ":" + target["id"]
        command = service.store.one("SELECT state FROM research_outbox WHERE command_id=:id", {"id": command_id})
        if command is None:
            from .knowledge.task_catalog import supported
            payload = _message(service, row, target["id"], snapshot["spec"].get("working_directory", "."),
                               catalog=supported(snapshot["spec"]), spec=snapshot["spec"])
            with service.store.transaction(session_id):
                if service.store.one("SELECT command_id FROM research_outbox WHERE command_id=:id", {"id": command_id}) is None:
                    service.store.enqueue(session_id, target["id"], "input", payload, command_id)
        deliveries.append((row, message_id, command_id))
    if deliveries:
        dispatch(service, session_id)
        for row, message_id, command_id in deliveries:
            command = service.store.one("SELECT state FROM research_outbox WHERE command_id=:id", {"id": command_id})
            if command["state"] == "done":
                _received(service, row, target["id"], message_id)
