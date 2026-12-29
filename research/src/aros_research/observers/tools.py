"""Read-only research access for observers: exact records, never writes."""
from __future__ import annotations

import json

from aros_research.context.meta_trace import result_text
from aros_research.outputs import visible_files
from aros_research.storage.sql import json_text
from aros_research.tools import tool_result
from . import lineage as lineage_view

RESEARCH_READ = {
    "name": "research_read",
    "description": (
        "Read this Session's research records without changing them. "
        "session: goal, status, current Agent Loop and Step, saved Main/dialogue Run states; "
        "cumulative usage is accounting, not liveness. "
        "lineage: Agent Loops, Steps with research handoffs and outputs, delegated support work, interventions "
        "and forks; from_step/to_step select a Step range (default: the last 40 Steps). "
        "step: the complete record of one Step by ordinal — Deep-Reasoning, Research-Relay (or historical Cell-Relay), declared outputs, "
        "the Spirit guidance that followed it and its saved explanation. "
        "source: read an exact native observation reference or the organizer's source_index alias in character pages; "
        "content_index selects one block. Continue at next_offset. "
        "messages: the research conversation with human reply owners, waits and errors; "
        "before/after are message seq cursors. "
        "Use workspace tools for files."),
    "input_schema": {"type": "object", "properties": {
        "action": {"type": "string", "enum": ["session", "lineage", "step", "source", "messages"]},
        "step": {"type": "integer", "minimum": 0},
        "step_id": {"type": "string"},
        "ref": {"anyOf": [{"type": "object", "properties": {
            "kind": {"type": "string", "enum": ["native_observation"]},
            "run_id": {"type": "string"}, "revision": {"type": "integer", "minimum": 0},
            "message_id": {"type": "string"}, "snapshot_id": {"type": "string"},
            "continuation_job_id": {"type": "string"}, "content_index": {"type": "integer", "minimum": 0}},
            "required": ["kind", "run_id", "revision"],
            "anyOf": [{"required": ["message_id"]}, {"required": ["continuation_job_id"]}],
            "additionalProperties": False},
            {"type": "object", "properties": {
                "kind": {"type": "string", "enum": ["native_observation"]},
                "source_index": {"type": "integer", "minimum": 1},
                "content_index": {"type": "integer", "minimum": 0}},
             "required": ["kind", "source_index"], "additionalProperties": False}]},
        "query": {"type": "string", "minLength": 1, "description": "For source, find literal text at or after offset. Continue at match_offset + 1 for the next occurrence."},
        "offset": {"type": "integer", "minimum": 0},
        "from_step": {"type": "integer", "minimum": 0},
        "to_step": {"type": "integer", "minimum": 0},
        "before": {"type": "integer", "minimum": 0},
        "after": {"type": "integer", "minimum": 0},
        "limit": {"type": "integer", "minimum": 1, "maximum": 32768},
    }, "required": ["action"], "additionalProperties": False},
}

LINEAGE_WINDOW = 40
SOURCE_PAGE = 8192
MAX_SOURCE_PAGE = 32768


def _run_state(service, session_id, run_id):
    if run_id is None:
        return None
    run = service.store.one("""SELECT id,actor,kind,status,revision,consumed,control_data
        FROM research_runs WHERE id=:run AND session_id=:session""",
        {"run": run_id, "session": session_id})
    if run is None:
        raise KeyError(run_id)
    native = json.loads(run["control_data"]).get("snapshot") or {}
    state = {"run_id": run["id"], **{key: run[key] for key in ("actor", "kind", "status", "revision")},
             "consumed": bool(run["consumed"]), "updated_at": native.get("updated_at"),
             "last_event_seq": native.get("last_event_seq")}
    if run["status"] in {"waiting", "paused", "failed"}:
        if native.get("waiting_reason"):
            state["waiting_reason"] = native["waiting_reason"]
        error = json.loads(native["error"]) if native.get("error") is not None else None
        if isinstance(error, dict):
            error = error.get("message")
        if error:
            state["error"] = str(error)[:1000]
    return state


def session_state(service, session_id, *, working_directory=None):
    from aros_research.core.allowance import model_usage
    from aros_research.spirit.routing import reply_route
    from aros_research.views import read_snapshot
    from aros_research.workspace_layout import model_locations
    with read_snapshot(service.db):
        session = service.store.one("""SELECT id,original_goal,mode,current_loop,working_directory,session_directory
            FROM research_sessions WHERE id=:session""", {"session": session_id})
        if session is None:
            raise KeyError(session_id)
        goal = service.store.one("""SELECT goal FROM research_goals
            WHERE session_id=:session ORDER BY revision DESC LIMIT 1""", {"session": session_id})["goal"]
        title = service.metadata.get(session_id)["title"]
        status = service._status(session_id)
        current = service.store.one("""SELECT ordinal,role,phase,status FROM research_steps
            WHERE session_id=:session AND status NOT IN ('committed','cancelled')
            ORDER BY ordinal DESC LIMIT 1""", {"session": session_id})
        committed_steps = service.store.one("""SELECT COUNT(*) AS total FROM research_steps
            WHERE session_id=:session AND status='committed'""", {"session": session_id})["total"]
        owner, plan = reply_route(service, session_id)
        main = _run_state(service, session_id, owner["id"] if owner else None)
        dialogue = (_run_state(service, session_id, plan["run_id"])
                    if plan.get("run_id") and (owner is None or plan["run_id"] != owner["id"]) else None)
        control = service.control_status(session_id)
        last_event_seq = service.store.event_cursor(session_id)
        usage = model_usage(service._usage(session_id))
    locations = model_locations(session["working_directory"], session.get("session_directory"),
                                session_id=session_id, current_directory=working_directory)
    return {"id": session_id, "title": title, "status": status,
            "goal": goal, "original_goal": session["original_goal"],
            "mode": session["mode"], "session_directory": locations.get("session"),
            "working_directory": locations["working_directory"], "research_root": locations["research_root"], "file_locations": locations,
            "current_loop": session["current_loop"], "current_step": current,
            "committed_steps": committed_steps,
            "main": main, "control": control, "last_event_seq": last_event_seq,
            **({"dialogue": dialogue} if dialogue is not None else {}),
            "usage": usage,
            "usage_semantics": {"scope": "cumulative_session_research_runs_including_support",
                                "unknown": "unreported_usage_not_execution_state",
                                "in_flight": "usage_attempts_not_main_liveness"}}


def _file_locations(files, working_directory):
    if working_directory is None:
        return files
    from aros_research.workspace_layout import model_location
    return [{**item, "path": model_location(item["path"], working_directory), "relative_to": "working_directory"}
            for item in files]


def lineage_range(service, session_id, from_step=None, to_step=None, *, working_directory=None):
    value = lineage_view.lineage(service, session_id)
    if not value["steps"]:
        return value
    last = value["steps"][-1]["ordinal"]
    upper = last if to_step is None else to_step
    lower = max(0, upper - LINEAGE_WINDOW + 1) if from_step is None else from_step
    steps = [step for step in value["steps"] if lower <= step["ordinal"] <= upper]
    for step in steps:
        step["outputs"] = _file_locations(step["outputs"], working_directory)
    ids = {step["id"] for step in steps}
    value["steps"] = steps
    value["support"] = [item for item in value["support"] if item["origin_step_id"] in ids]
    value["range"] = {"from_step": lower, "to_step": upper, "last_step": last}
    return value


class MissingReference(ValueError):
    pass


def _step_explanation(service, session_id, step_id):
    owner = "j.step_id IS NULL" if step_id is None else "j.step_id=:step"
    return service.store.one(f"""SELECT j.language,j.text FROM research_step_explanation_jobs j
        JOIN research_step_explanation_sources s ON s.version=j.source_version
        WHERE j.session_id=:session AND {owner} AND j.state='available'
        ORDER BY s.source_event DESC,s.created_at DESC,j.created_at DESC,j.id DESC LIMIT 1""",
        {"session": session_id, "step": step_id})


def _initial_record(service, session_id):
    from aros_research import trace_history, trace_views
    params = {"session": session_id}
    candidates = service.store.all("""SELECT id FROM research_runs WHERE session_id=:session
        AND kind='spirit' AND actor='SessionSpirit' AND step_id IS NULL""", params)
    runs = trace_views.runs(service, session_id, run_ids=[row["id"] for row in candidates],
                            include_usage=False, include_delegations=False)
    places = trace_history.locations(runs)
    initial = [run for run in runs if places[run["id"]].get("initial")]
    explanation = _step_explanation(service, session_id, None)
    if not initial and not explanation:
        raise MissingReference("This Session has no Step 0 dialogue. Select an existing Step.")
    selected = {f"run_{i}": run["id"] for i, run in enumerate(initial)}
    snapshots = service.store.all(f"""SELECT snapshot FROM research_runs
        WHERE session_id=:session AND id IN ({','.join(':' + key for key in selected)})
        AND snapshot IS NOT NULL ORDER BY created_at,id""", {**params, **selected}) if selected else []
    guidance = [result_text(json.loads(row["snapshot"])) for row in snapshots]
    return {"ordinal": 0, "role": "SessionSpirit", "status": initial[-1]["status"] if initial else None,
            "spirit_guidance": [text for text in guidance if text.strip()], "explanation": explanation}


def step_record(service, session_id, ordinal, *, working_directory=None):
    if ordinal == 0:
        return _initial_record(service, session_id)
    step = service.store.one("""SELECT id,loop_id,ordinal,role,phase,status,run_id,meta_trace,checkpoint,committed_at
        FROM research_steps WHERE session_id=:session AND ordinal=:ordinal""", {"session": session_id, "ordinal": ordinal})
    if step is None:
        raise MissingReference(f"Step {ordinal} was not found in this Session. Select an existing Step.")
    checkpoint = json.loads(step["checkpoint"]) if step["checkpoint"] else {}
    command = (checkpoint.get("workspace_capture") or {}).get("command_id")
    outputs = visible_files(checkpoint.get("outputs"), command, step["run_id"])
    after_step = json_text(service.db.dialect, "c.checkpoint", "after_step_id")
    guidance = [result_text(json.loads(row["snapshot"])) for row in service.store.all(
        f"""SELECT r.snapshot FROM research_runs r JOIN research_run_contexts c ON c.run_id=r.id
        WHERE r.session_id=:session AND r.kind='spirit' AND r.snapshot IS NOT NULL AND {after_step}=:step
        ORDER BY r.created_at,r.id""", {"session": session_id, "step": step["id"]})]
    explanation = _step_explanation(service, session_id, step["id"])
    return {"ordinal": step["ordinal"], "role": step["role"], "phase": step["phase"], "status": step["status"],
            "committed_at": step["committed_at"], "mode": checkpoint.get("mode"),
            "meta_trace": json.loads(step["meta_trace"]) if step["meta_trace"] else None,
            "outputs": _file_locations((outputs or {}).get("files", []), working_directory),
            "spirit_guidance": [text for text in guidance if text.strip()], "explanation": explanation}


def messages(service, session_id, *, before=None, after=None, limit=30, selected=None):
    from aros_research.core.decisions import annotate
    from aros_research.human_identity import attributed
    from aros_research.spirit.reply_view import query as reply_query, message as reply_message
    from aros_research.views import read_snapshot
    from .lineage import _message_text
    clauses, values = ["m.session_id=:session"], {"session": session_id, "limit": limit}
    if selected is not None:
        refs = {f"seq{i}": seq for i, seq in enumerate(selected)}
        clauses.append("m.seq IN (" + ",".join(":" + key for key in refs) + ")")
        values.update(refs, limit=len(refs))
    if before is not None:
        clauses.append("m.seq<:before")
        values["before"] = before
    if after is not None:
        clauses.append("m.seq>:after")
        values["after"] = after
    order = "ASC" if after is not None else "DESC"
    columns, joins = reply_query(service.db.dialect)
    with read_snapshot(service.db):
        session = service.store.require("research_sessions", session_id)
        rows = service.store.all(f"""SELECT m.id,m.seq,m.actor,m.recipient,m.kind,m.content,m.created_at,{columns}
            FROM research_messages m {joins}
            WHERE {' AND '.join(clauses)} ORDER BY m.seq {order} LIMIT :limit""", values)
        rows = [reply_message(session, attributed(row)) for row in rows]
        annotate(service, session_id, rows, for_observer=True)
    rows.sort(key=lambda row: row["seq"])
    if selected is not None:
        return [{"seq": row["seq"], "actor": row["actor"], "content": json.loads(row["content"]),
                 **{key: row[key] for key in ("active_number", "in_reply_to") if key in row}} for row in rows]
    return [{"id": row["id"], "seq": row["seq"], "actor": row["actor"], "recipient": row["recipient"], "kind": row["kind"],
             "text": _message_text(row["content"]), "at": row["created_at"],
             **{key: row[key] for key in ("reply", "active_number", "in_reply_to") if key in row}} for row in rows]


def source_reply(run, call, page):
    """Fit one page alongside the other outstanding calls from this turn."""
    from aros_research.auxiliary_recovery import route
    from aros_research.context.capacity import input_limit
    from aros_research.context.measurement import measure, text_size
    from aros_research.core.store import encode

    spec = run["spec"]
    messages = run.get("messages") or spec.get("messages", [])
    result = tool_result(call, page)
    if not page["text"] or not messages or "model" not in spec:
        return result
    limit, _ = input_limit(route(run)[0], spec.get("context_policy"))
    if limit is None:
        return result
    available = limit - measure({"messages": messages, "tools": spec.get("tools", [])})["tokens"]
    pending = 1
    answered = set()
    for message in reversed(messages):
        if message["role"] == "tool":
            answered.add(message.get("tool_call_id"))
        if message["role"] == "assistant":
            pending = max(1, sum(c["tool_call_id"] not in answered for c in message.get("tool_calls", [])))
            break
    share = available // pending
    text, offset = page["text"], page["offset"]
    width = len(text)
    while text_size(encode({"role": "tool", **result})) + 1 > share:
        if width <= 1:
            raise ValueError("No room for a source page in this turn")
        width //= 2
        match = page.get("match_offset")
        start = 0 if match is None else min(len(text) - width, max(0, match - offset - width // 4))
        result = tool_result(call, {**page, "text": text[start:start + width], "offset": offset + start,
                                   "next_offset": offset + start + width if start + width < len(text)
                                   else page["next_offset"]})
    return result


def research_read(service):
    def handle(run, call):
        session_id = run["spec"]["domain"]["session_id"]
        directory = run["spec"].get("working_directory", ".")
        arguments = call["arguments"]
        fields = RESEARCH_READ["input_schema"]["properties"]
        if not isinstance(arguments, dict):
            raise ValueError("research_read requires an object with an action")
        action = arguments.get("action")
        if "query" in arguments and action != "source":
            raise ValueError("Use query with action=source and an exact reference")
        for key, value in arguments.items():
            field = fields.get(key, {})
            if field.get("type") == "integer" and (type(value) is not int or value < field["minimum"]):
                raise ValueError(f"{key} must be an integer of at least {field['minimum']}")
        if action == "session":
            value = session_state(service, session_id, working_directory=directory)
        elif action == "lineage":
            value = lineage_range(service, session_id, arguments.get("from_step"), arguments.get("to_step"), working_directory=directory)
        elif action == "step":
            ordinal = arguments.get("step")
            if ordinal is None and arguments.get("step_id"):
                if not isinstance(arguments["step_id"], str):
                    raise ValueError("step_id must be a Step identity")
                if arguments["step_id"] == "initial":
                    ordinal = 0
                else:
                    step = service.store.one("SELECT ordinal FROM research_steps WHERE id=:id AND session_id=:session",
                                             {"id": arguments["step_id"], "session": session_id})
                    ordinal = step["ordinal"] if step else None
            if ordinal is None:
                raise ValueError("step needs a Step ordinal or identity")
            value = step_record(service, session_id, ordinal, working_directory=directory)
        elif action == "source":
            from aros_research.context.native_source import read_source
            value = read_source(service, arguments.get("ref"), caller=run["spec"], query=arguments.get("query"),
                                offset=arguments.get("offset", 0),
                                limit=min(arguments.get("limit", SOURCE_PAGE), MAX_SOURCE_PAGE))
            return source_reply(run, call, value)
        elif action == "messages":
            value = messages(service, session_id, before=arguments.get("before"),
                             after=arguments.get("after"), limit=min(100, arguments.get("limit", 30)))
        else:
            raise ValueError("research_read needs an action from " + ", ".join(fields["action"]["enum"]))
        return tool_result(call, value)
    return handle
