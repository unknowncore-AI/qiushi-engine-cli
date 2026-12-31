"""Keep the current research goal readable without copying the change log.

The instruction owner already synchronizes AGENTS.md and Spirit.md. Legacy
exports admitted before the switch still finish at their original paths.
"""
from __future__ import annotations

import json

from .core import instructions
from .trace_files import _queue, trace_directory


def enqueue_goal(service, session_id, revision):
    """Queue inside the goal owner's transaction, including Session creation."""
    return _queue(service, session_id, f"trace-goal:{session_id}:{revision}",
                  {"guidance": "goal", "target_session_id": session_id, "revision": revision}, compact=True)


def enqueue_current(service, session_id):
    """Reconcile the current goal when opening an existing session."""
    with service.store.transaction(None if service.db.in_transaction else session_id):
        session = service.store.one("SELECT goal_revision FROM research_sessions WHERE id=:id",
                                    {"id": session_id})
        if session is None:
            raise KeyError(session_id)
        command = enqueue_goal(service, session_id, session["goal_revision"])
    return [command] if command is not None else []


def files(service, *, guidance, target_session_id, revision, target=None, compact=True):
    root = trace_directory(service, target_session_id)
    if compact and guidance == "goal":
        # Only the current head may write. Earlier jobs drained after a newer
        # edit can finish without copying its body or overwriting its files.
        current = service.store.one("""SELECT s.original_goal, g.goal, g.revision
            FROM research_sessions s JOIN research_goals g
            ON g.session_id=s.id AND g.revision=s.goal_revision WHERE s.id=:id""",
            {"id": target_session_id})
        if not current or revision > current["revision"]:
            raise KeyError((target_session_id, revision))
        if revision == current["revision"]:
            if revision > 1 or current["original_goal"] != current["goal"]:
                yield root + "/goals/original.md", current["original_goal"]
            yield root + "/goals/current.md", current["goal"]
        return
    if guidance == "goal":
        record = service.store.one("""SELECT * FROM research_goals
            WHERE session_id=:session AND revision=:revision""",
            {"session": target_session_id, "revision": revision})
        if record is None:
            raise KeyError((target_session_id, revision))
        source = {"kind": "research_goal", "session_id": target_session_id,
                  "revision": revision, "message_id": record["source_message_id"]}
        if revision == 1:
            original = service.store.one("SELECT original_goal FROM research_sessions WHERE id=:id",
                                         {"id": target_session_id})
            yield root + "/goals/original.md", original["original_goal"]
        # All exporters share the trace lock. Read the live head just before its
        # PUT so an older/retried revision cannot roll back a newer projection.
        current = service.store.one("""SELECT g.goal FROM research_sessions s
            JOIN research_goals g ON g.session_id=s.id AND g.revision=s.goal_revision
            WHERE s.id=:id""", {"id": target_session_id})
        yield root + "/goals/current.md", current["goal"]
        yield f"{root}/goals/revision-{revision:06d}.json", _json({
            "schema": "research-goal-trace.v1", **record, "source": source})
    elif guidance == "instructions":
        record = instructions.read(service, target_session_id, target=target, revision=revision)
        if revision == 0 and not record["content"]:
            return
        yield f"{root}/instructions/{target}/revision-{revision:06d}.json", _json({
            "schema": "research-instruction-trace.v1", **record})
    else:
        raise ValueError("Unknown guidance trace owner")


def _json(record):
    return json.dumps(record, ensure_ascii=False, indent=2) + "\n"
