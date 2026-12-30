"""Propagate Session cancellation to its registered logical support owners."""
from contextlib import ExitStack

from .core.execution_control import interrupted
from .loop_work import coordinate
from .ttcs import TTCSService
from .ttcs._runs import digest


_CURRENT_LOOP = object()


def control(application, research, session_id, action, command_id, *, loop_id=_CURRENT_LOOP):
    """Run before acknowledging the Research domain-control outbox command.

    Omitted loop_id supports old commands; explicit None selects Session-only
    work. Pause/resume belongs to the native domain and never overwrites a task's
    independent manual pause. Owner commands provide cross-database replay.
    """
    if action not in {"pause", "resume", "cancel"}:
        raise ValueError("Use pause, resume or cancel")
    if research.db.in_transaction:
        raise RuntimeError("Support control must run outside a Research SQL transaction")
    if action != "cancel":
        return []
    with coordinate(research, session_id) as check, ExitStack() as stack:
        from .support_parent import MAIN_WORK
        from .preparatory_work import loop_filter
        session = research.store.require("research_sessions", session_id)
        if loop_id is _CURRENT_LOOP:
            loop_id = session["current_loop"]
        clause = "w.loop_id IS NULL" if loop_id is None else f"""({loop_filter(research, session_id, loop_id)} OR
            (w.loop_id IS NULL AND NOT ({MAIN_WORK})))"""
        values = {"session": session_id, "loop": loop_id, "after": ""}
        owners, cancelled = {}, []
        while True:
            works = research.store.all(f"""SELECT w.id,w.kind,w.task_id,w.loop_id FROM research_support_work w
                WHERE w.session_id=:session AND {clause} AND w.id>:after
                ORDER BY w.id LIMIT 200""", values)
            if not works:
                return cancelled
            check()
            for work in works:
                kind = work["kind"]
                if kind not in owners:
                    if kind == "ttcs":
                        owners[kind] = TTCSService(application.db_target(kind), application.gateway)
                    elif kind == "knowledge":
                        from .knowledge import KnowledgeService
                        from .support_api import SupportAPI
                        owners[kind] = KnowledgeService(SupportAPI(application).universe(),
                            state_path=application.db_target(kind), gateway=application.gateway)
                        stack.callback(owners[kind].close)
                    else:
                        raise ValueError("Unknown delegated task owner: " + kind)
                owner = owners[kind]
                if kind == "knowledge":
                    binding = owner.db.execute("SELECT current_task_id FROM knowledge_agent_tasks WHERE task_id=:task",
                                               {"task": work["task_id"]}).fetchone()
                    task = owner.get_task(binding["current_task_id"] if binding else work["task_id"])
                    domain = task["spec"]["domain"]
                    if (domain.get("session_id"), domain.get("loop_id")) != (session_id, work["loop_id"]):
                        raise ValueError("Knowledge task differs from its registered Session/Loop")
                    check()
                    owner.cancel(work["task_id"], scope=task["spec"]["scope"], session_id=session_id,
                                 command_id="support-cancel:" + digest([command_id, work["id"]]))
                    cancelled.append(work["task_id"])
                    continue
                task = owner.status(work["task_id"])
                if (task["parent"].get("session_id"), task["parent"].get("loop_id")) != (session_id, work["loop_id"]):
                    raise ValueError("TTCS task differs from its registered Session/Loop")
                check()
                if task["terminal"]:
                    # A projection may be terminal before a lost control response
                    # is acknowledged. Settle that owner's queue before domain ack.
                    owner.runs.flush("ttcs:" + work["task_id"])
                else:
                    owner.control(work["task_id"], "cancel", "support-cancel:" + digest([command_id, work["id"]]))
                    cancelled.append(work["task_id"])
            values["after"] = works[-1]["id"]


def sync_ttcs(research, owner, task_id):
    """Worker entry: a Session pause holds preparation without changing task control."""
    parent = owner.identity(task_id)["parent"]
    session_id = parent.get("session_id")
    if not session_id:
        return owner.sync(task_id, prepare=True, status_only=True)
    if research.db.in_transaction:
        raise RuntimeError("Support synchronization must run outside a Research SQL transaction")
    loop_id = parent.get("loop_id")
    # An unchanged child must not keep winning the Loop lock while its parent
    # tries to consume a reply. All mutations still recheck control under lock.
    if (loop_id and research.store.one("""SELECT 1 FROM research_sessions s
            JOIN research_loops l ON l.session_id=s.id AND l.id=s.current_loop
            WHERE s.id=:session AND s.cancelled=0 AND s.paused=0 AND l.id=:loop AND l.status='active'
            AND NOT EXISTS (SELECT 1 FROM research_outbox WHERE session_id=:session
                AND operation IN ('domain_control','domain_interruption') AND state IN ('pending','rejected'))""",
            {"session": session_id, "loop": loop_id}) and owner.poll_is_current(task_id)):
        return None
    with coordinate(research, session_id) as check:
        session = research.store.one("SELECT paused,cancelled,current_loop FROM research_sessions WHERE id=:id",
                                     {"id": session_id})
        if session is None:
            raise KeyError(session_id)
        if loop_id is None:
            from .preparatory_work import first_loop
            if first_loop(research, session_id, session["current_loop"]):
                loop_id = session["current_loop"]
        loop = research.store.require("research_loops", loop_id) if loop_id else None
        if loop and loop["session_id"] != session_id:
            raise ValueError("TTCS task Loop belongs to another Session")
        cancelled = (loop and loop["status"] == "cancelled") or (
            session["cancelled"] and loop_id == session["current_loop"])
        if session["cancelled"] and loop_id is None:
            from .support_parent import MAIN_WORK
            cancelled = bool(research.store.one(f"""SELECT w.id FROM research_support_work w
                WHERE w.kind='ttcs' AND w.task_id=:task AND NOT ({MAIN_WORK})""", {"task": task_id})) or cancelled
        if cancelled and not owner.status(task_id)["terminal"]:
            work = research.store.one("SELECT * FROM research_support_work WHERE kind='ttcs' AND task_id=:task",
                                      {"task": task_id})
            if not work or (work["session_id"], work["loop_id"]) != (session_id, parent.get("loop_id")):
                return None
            check()
            owner.control(task_id, "cancel", "support-owner-cancel:" + work["id"])
        elif session["paused"] or interrupted(research, session_id):
            # Keep completed results collectable, without admitting pending
            # tool calls while the native pause is still in the outbox.
            task = owner.status(task_id)
            return task if task["terminal"] else None
        check()
        return owner.sync(task_id, prepare=True, status_only=True)
