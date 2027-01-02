"""Resolve this Progress request's citations through existing source owners."""
from copy import deepcopy
from functools import cache
import json

from aros_research.context.meta_trace import result_text
from aros_research.observers.tools import (
    MAX_SOURCE_PAGE, RESEARCH_READ as BASE_READ, SOURCE_PAGE, research_read as base_read, source_result,
)
from aros_research.tools import tool_result
from aros_research.loop_compat import EVENTS, metadata
from . import memory
from .references import previous_view

RESEARCH_READ = deepcopy(BASE_READ)
RESEARCH_READ["description"] += " For this Progress update's sources, use action=source with source_id."
RESEARCH_READ["input_schema"]["properties"]["source_id"] = {"type": "string"}
RESEARCH_READ["input_schema"]["properties"]["action"]["enum"].append("memory")
RESEARCH_READ["input_schema"]["properties"]["node_id"] = {"type": "string"}
RESEARCH_READ["description"] += (
    " memory reads your saved research map: query searches thread titles and text; "
    "node_id reads a thread as paginated JSON text including relations and source IDs. "
    "offset/limit count threads for search, characters for node_id.")


def _event_record(service, session_id, source):
    event = service.store.one("SELECT kind,data FROM research_events WHERE session_id=:session AND seq=:seq",
                              {"session": session_id, "seq": source["event_seq"]})
    if event is None:
        raise KeyError(f"Research source event {source['event_seq']} is unavailable")
    data, kind = metadata(json.loads(event["data"])), EVENTS.get(event["kind"], event["kind"])
    values = {"session": session_id}

    def required(sql, parameters):
        row = service.store.one(sql, parameters)
        if row is None:
            raise KeyError(f"The original record for source event {source['event_seq']} is unavailable")
        return row

    if kind in {"spirit_completion_reviewed", "loop_started"}:
        return data
    if kind == "message":
        from .sources import message_record
        row = required("SELECT id,kind,actor,content,sources FROM research_messages WHERE session_id=:session AND id=:id",
                       {**values, "id": data["message_id"]})
        return message_record(service, session_id, row, source["event_seq"])
    if kind == "goal_revised":
        from .sources import goal_record
        goal = required("SELECT goal,reason FROM research_goals WHERE session_id=:session AND revision=:revision",
                        {**values, "revision": data["revision"]})
        return goal_record(goal, data)
    if kind == "step_committed":
        row = required("SELECT meta_trace FROM research_steps WHERE session_id=:session AND id=:id",
                       {**values, "id": data["step_id"]})
        return json.loads(row["meta_trace"])
    if kind == "support_result_available":
        from .sources import _result_content
        row = required("""SELECT r.result FROM research_support_results r
            JOIN research_support_work w ON w.id=r.work_id WHERE w.session_id=:session AND r.id=:id""",
            {**values, "id": data["id"]})
        return _result_content(json.loads(row["result"]))
    if kind == "run_consumed":
        row = required("SELECT snapshot FROM research_runs WHERE session_id=:session AND id=:id AND status='completed'",
                       {**values, "id": data["run_id"]})
        return result_text(json.loads(row["snapshot"]))
    raise ValueError("This source has no retained exact research record")


def _goal_page(service, session, goal, short, offset, limit, query):
    from aros_research.context.native_source import text_page

    params = {"session": session}
    if short == "original_goal":
        column, source = "original_goal", "research_sessions WHERE id=:session"
        excerpt = goal.get("original", {})
    else:
        column, source = "goal", "research_goals WHERE session_id=:session AND revision=:revision"
        params["revision"] = goal["revision"]
        excerpt = goal.get("current", {})
        if excerpt.get("same_as") == "original_goal":
            excerpt = goal.get("original", {})

    def read(selection, **bounds):
        row = service.store.one(f"SELECT {selection} AS goal FROM {source}", {**params, **bounds})
        if row is None:
            raise KeyError("The requested goal is unavailable")
        return row["goal"]

    # Frozen excerpts already carry the character count. Send only the requested
    # characters across the database connection, including for multibyte text.
    total = excerpt.get("source_characters")
    if query is None and total is not None:
        end = min(total, offset + limit)
        text = read(f"substr({column},:start,:size)", start=min(offset, total) + 1, size=limit)
        if len(text) == max(0, end - offset):
            return {"total_characters": total, "text": text, "offset": offset,
                    "next_offset": end if end < total else None}
        # SQLite substr stops at embedded NUL. Keep such records lossless.
    return text_page(read(column), offset, limit, query)


def research_read(service, job):
    if isinstance(job, str):
        job = service.store.require("research_progress_jobs", job, columns="session_id,request")
    original = base_read(service)

    @cache
    def frozen_request():
        return json.loads(job["request"])

    @cache
    def source_names():
        return {ref["id"]: short for short, ref in frozen_request().get("source_refs", {}).items()}

    def handle(run, call):
        arguments = call["arguments"]
        if arguments.get("action") == "memory":
            remembered = (frozen_request()["previous"] or {}).get("memory")
            node = arguments.get("node_id")
            offset = arguments.get("offset", 0)
            limit = arguments.get("limit", 6000 if node else 20)
            if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
                raise ValueError("Use a nonnegative memory offset and positive limit")
            result = memory.read(remembered, names=source_names() if node else None,
                                 node_id=node, query=arguments.get("query", ""),
                                 offset=offset, limit=min(limit, 24000 if node else 100))
            return source_result(run, call, result) if node else tool_result(call, result)
        if arguments.get("action") == "previous":
            arguments = {**arguments, "action": "source", "source_id": "previous"}
        if arguments.get("action") != "source" or "source_id" not in arguments:
            return original(run, call)
        request = frozen_request()
        short = arguments["source_id"]
        source = request.get("source_refs", {}).get(short)
        previous = short == "previous" and request.get("previous") is not None
        goal = short in ("original_goal", "current_goal") and request.get("goal")
        if source is None and not previous and not goal:
            raise ValueError(f"Unknown Progress source ID: {short}")
        if source and source.get("native_source"):
            return original(run, {**call, "arguments": {
                key: value for key, value in {**arguments, "ref": source["native_source"]}.items()
                if key != "source_id"}})
        offset, limit = arguments.get("offset", 0), arguments.get("limit", SOURCE_PAGE)
        if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
            raise ValueError("Use a nonnegative character offset and positive read size")
        limit = min(limit, MAX_SOURCE_PAGE)
        if goal:
            session = job["session_id"]
            if session != request["session_id"] or session != run["spec"]["domain"]["session_id"]:
                raise ValueError("Goal belongs to another research session")
            page = _goal_page(service, session, goal, short, offset, limit, arguments.get("query"))
            return source_result(run, call, {"source_id": short, **page})
        if previous:
            content = previous_view(request["previous"], source_names())
        elif source.get("explanation_source"):
            from aros_research import step_explanations
            ref = source["explanation_source"]
            payload = step_explanations.read_source(service, job["session_id"], ref["step_id"] or "initial",
                                                    ref["source_version"])
            content = {"source": payload, "native_records": list(step_explanations.native_evidence(service, payload))}
        else:
            content = _event_record(service, job["session_id"], source)
        from aros_research.context.native_source import json_page, text_page
        reader = text_page if isinstance(content, str) else json_page
        page = reader(content, offset, limit, arguments.get("query"))
        return source_result(run, call, {"source_id": short, **page})

    return handle
