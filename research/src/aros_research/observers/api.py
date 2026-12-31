"""Native Trajectory, sourced Progress and each human's side conversation."""
from __future__ import annotations

import json

from sqlalchemy.exc import DataError

from aros_research.human_identity import current_user_id
from aros_research.storage.sql import json_array_length, json_text
from . import copilot
from .lineage import lineage


def _observer_rows(service, session_id):
    dialect = service.db.dialect
    parameters = {"session": session_id, "human": current_user_id() or ""}
    query = """SELECT r.run_id,r.role,r.status,r.created_at,
        m.question_id,m.source,q.content AS question,COALESCE(m.input_message_count,{message_count}) AS input_message_count,
        {targets} AS explanation_targets
        FROM research_observer_runs r
        LEFT JOIN research_observer_copilot_messages m ON m.run_id=r.run_id
        LEFT JOIN research_observer_copilot_messages q ON q.id=m.question_id
        LEFT JOIN research_progress_jobs p ON p.run_id=r.run_id
        WHERE r.session_id=:session AND (r.role='progress' OR
            (r.role='copilot' AND COALESCE(m.human_user_id,'')=:human))
        ORDER BY r.created_at,r.run_id"""

    def read(spec, request):
        return service.store.all(query.format(message_count=json_array_length(dialect, spec, "messages"),
            targets=json_text(dialect, request, "step_explanations")), parameters)

    if dialect != "postgresql" or not service.db.in_transaction:
        try:
            return read("r.spec", "p.request")
        except DataError as error:
            if getattr(error.orig, "sqlstate", None) != "22P05":
                raise
    # PostgreSQL cannot decode NUL anywhere in the JSON. Only the array length
    # and ordinal numbers are used here. Never substitute in source text.
    return read(r"replace(r.spec,'\u0000','\ufffd')", r"replace(p.request,'\u0000','\ufffd')")


def trajectory(service, session_id, query):
    service.store.require("research_sessions", session_id)
    cursor = str(service.store.event_cursor(session_id))
    if query.get("since", [None])[0] == cursor:
        return {"session_id": session_id, "unchanged": True, "cursor": cursor}
    observers = []
    for row in _observer_rows(service, session_id):
        targets = sorted({item["ordinal"] for item in json.loads(row["explanation_targets"] or "[]")})
        title = " ".join((row["question"] or "").split())
        if len(title) > 120:
            title = title[:119].rstrip() + "…"
        observers.append({"id": row["run_id"], "kind": row["role"],
            "actor": "Copilot" if row["role"] == "copilot" else "Memory/Progress",
            "status": row["status"], "created_at": row["created_at"],
            "source": json.loads(row["source"]) if row["source"] else None,
            "input_message_count": row["input_message_count"], "question_id": row["question_id"],
            **({"title": title} if title else {}),
            **({"step_ordinals": targets} if targets else {})})
    return {"session_id": session_id, "cursor": cursor, "lineage": lineage(service, session_id), "observers": observers}


def source(service, session_id, payload):
    from aros_research.context.native_source import read_source
    session = service.store.require("research_sessions", session_id)
    return read_source(service, payload["ref"], caller={"scope": json.loads(session["scope"]),
        "domain": {"kind": "observer", "session_id": session_id}},
        offset=payload.get("offset", 0), limit=payload.get("limit", 65536))


def dispatch(application, service, method, session_id, rest, query, payload, command_id, *, viewer=False):
    if rest == ["trajectory"] and method == "GET":
        return trajectory(service, session_id, query)
    if rest == ["progress"] and method == "GET":
        from aros_research.progress import view
        return view(service, session_id)
    if rest == ["progress"] and method == "POST":
        from aros_research.progress import refresh, view
        refresh(service, session_id, command_id=command_id)
        application.wake(None)
        return view(service, session_id)
    if rest == ["progress", "source"] and method == "POST":
        return source(service, session_id, payload)
    if rest == ["copilot"] and method == "GET":
        cursors = {key: int(query[key][0]) for key in ("after", "before", "limit") if key in query}
        return copilot.conversation(service, session_id, confirm=query.get("confirm", [None])[0], **cursors)
    if rest == ["copilot"] and method == "POST":
        result = copilot.ask(service, session_id, payload.get("text"), refs=payload.get("refs", []),
                             command_id=command_id, viewer=viewer)
        application.wake(None)
        return result
    if len(rest) == 3 and rest[0] == "copilot" and rest[2] == "stop" and method == "POST":
        return copilot.stop(service, session_id, rest[1], command_id=command_id)
    return None
