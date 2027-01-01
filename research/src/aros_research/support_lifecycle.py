"""Read delegated owners and recover result delivery without advancing their work."""
from contextlib import ExitStack
import json

from .core.store import encode
from .storage.sql import json_text
from .support_results import TERMINAL, model_blocker, publish_ttcs, publish_knowledge


def _belongs(work, parent):
    if any(parent.get(key) != work[key] for key in ("session_id", "loop_id")):
        raise ValueError("Delegated task differs from its registered research owner")


def _ttcs(owner, research, work, blocked, publish_results, blockers):
    from .ttcs import NotReady

    try:
        task = owner.status(work["task_id"])
    except KeyError:
        return "missing", None
    _belongs(work, task["parent"])
    if not task["terminal"]:
        for run in task["runs"] if publish_results else ():
            if run["status"] == "waiting" and run.get("run_id"):
                blocked.extend(blockers(owner.runs.gateway.state(run["run_id"]),
                    {"run_id": run["run_id"], "scope": task["scope"], "domain": task["parent"]}, "ttcs"))
        return task["status"], None
    outcomes = [*task["branches"], *([task["integration"]] if task.get("integration") else []), *task["runs"]]
    if not all(item["events_complete"] for item in outcomes):
        return "awaiting_events", None
    from .ttcs._runs import transaction
    with transaction(owner.path) as db:
        queued = db.execute("""SELECT 1 FROM auxiliary_commands WHERE owner=:owner
            AND delivered=0 AND operation!='trace_export' LIMIT 1""",
                            {"owner": "ttcs:" + work["task_id"]}).fetchone()
    if queued:
        return "pending_commands", None
    # Complete collections are frozen per branch and Run set. A follow-up
    # changes this key. A repeated End check needs only the existing result ID.
    from .ttcs.results import collection_key
    _, source = collection_key(task, "research-support", complete=True)
    result = research.store.one("""SELECT id FROM research_support_results
        WHERE work_id=:work AND source_version=:source""", {"work": work["id"], "source": source})
    if result or not publish_results:
        return task["status"], result["id"] if result else None
    try:
        # A fully observed terminal graph has no work for collect's sync to run.
        collection = owner.collect(work["task_id"], "research-support")
    except NotReady:
        return "awaiting_collection", None
    row = publish_ttcs(research, collection)
    return collection["result"]["status"], row["id"]


def knowledge_collector(application, research):
    """A wait, End or cancellation may collect the final Run before the worker."""
    from .knowledge import KnowledgeService
    from .support_api import SupportAPI

    def observe(snapshot, actor):
        research.observe_related_run(snapshot, actor)

    return KnowledgeService(SupportAPI(application).universe(), state_path=application.db_target("knowledge"),
                            gateway=application.gateway, on_run_observed=observe)


def _published_knowledge(research, work, binding):
    """Reuse only the current native reply already consumed by this Session."""
    from .knowledge._storage import normalize_scope

    row = research.store.one("""SELECT r.status,r.control_data,p.id FROM research_runs r
        JOIN research_support_results p ON p.work_id=:work AND p.source_version=:source
        WHERE r.id=:run AND r.session_id=:session AND r.kind='auxiliary'
          AND r.actor='Knowledge' AND r.consumed=1""",
        {"run": binding["run_id"], "session": work["session_id"], "work": work["id"],
         "source": encode(json.loads(binding["result_ref_json"]))})
    if not row or row["status"] not in TERMINAL:
        return None
    spec = json.loads(row["control_data"])["spec"]
    _belongs(work, spec["domain"])
    if (work["session_id"] != binding["session_id"]
            or normalize_scope(spec["scope"]) != json.loads(binding["scope_json"])):
        raise KeyError(work["task_id"])
    return row["status"], row["id"]


def _knowledge(owner, research, work, blocked, publish_results, blockers):
    # Agent tasks retain their logical identity when a new native task succeeds
    # the old one. Legacy submissions have only their original task identity.
    binding = owner.db.execute("""SELECT a.current_task_id,a.session_id,a.scope_json,n.run_id,
        CASE WHEN a.result_json IS NOT NULL THEN n.result_ref_json END AS result_ref_json
        FROM knowledge_agent_tasks a LEFT JOIN knowledge_tasks n ON n.task_id=a.current_task_id
        WHERE a.task_id=:task""", {"task": work["task_id"]}).fetchone()
    if binding and binding["result_ref_json"]:
        published = _published_knowledge(research, work, binding)
        if published:
            return published
    task_id = binding["current_task_id"] if binding else work["task_id"]
    try:
        task = owner.get_task(task_id)
    except KeyError:
        return "missing", None
    _belongs(work, task["spec"]["domain"])
    from .knowledge.task_cancellation import saved as cancelled_before_create
    if not publish_results:
        cancelled = cancelled_before_create(owner, task_id)
        outcome = json_text(owner.db.dialect, "n.outcome_json", "status")
        snapshot = json_text(owner.db.dialect, "r.control_data", "snapshot", "status")
        saved = owner.db.execute(f"""SELECT COALESCE({outcome},{snapshot},'pending') AS status
            FROM knowledge_tasks n LEFT JOIN auxiliary_runs r ON r.run_id=n.run_id
            WHERE n.task_id=:task""", {"task": task_id}).fetchone()
        state = cancelled["status"] if cancelled else saved["status"]
        source = cancelled.get("result_ref") if cancelled else task["result_ref"]
        result = research.store.one("""SELECT id FROM research_support_results
            WHERE work_id=:work AND source_version=:source""",
            {"work": work["id"], "source": encode(source)}) if state in TERMINAL and source else None
        return state, result["id"] if result else None
    saved_terminal = False
    if not binding or cancelled_before_create(owner, task_id) is None:
        status = json_text(owner.db.dialect, "outcome_json", "status")
        saved = owner.db.execute(f"SELECT {status} AS status FROM knowledge_tasks WHERE task_id=:task",
                                 {"task": task_id}).fetchone()
        saved_terminal = saved["status"] in TERMINAL
        if not saved_terminal:
            if not task["acknowledged"]:
                return "pending", None
            state = owner.gateway.state(task["run_id"])
            if state["status"] not in TERMINAL:
                blocked.extend(blockers(state, task["spec"], "knowledge"))
                return state["status"], None
    # Only terminal results reach this collector. It observes the Run without
    # dispatching tools or resuming paused work.
    receipt = (owner.tasks().current_receipt(work["task_id"], scope=task["spec"]["scope"],
                                            session_id=work["session_id"])
               if binding else owner.collect(task_id))
    if receipt["status"] not in TERMINAL or not receipt["result_ref"]:
        return receipt["status"], None
    # Older collectors could persist a terminal outcome while Research still
    # held the running snapshot. A saved receipt bypasses the live callback.
    if saved_terminal and receipt["snapshot"] is not None:
        pending = research.store.one("""SELECT 1 FROM research_runs
            WHERE id=:run AND session_id=:session AND kind='auxiliary' AND consumed=0""",
            {"run": receipt["run_id"], "session": work["session_id"]})
        if pending:
            research.observe_related_run(receipt["snapshot"], task["actor"])
    publish_knowledge(research, receipt)
    row = research.store.one("""SELECT id FROM research_support_results
        WHERE work_id=:work AND source_version=:version""",
        {"work": work["id"], "version": encode(receipt["result_ref"])})
    return receipt["status"], row["id"]


def refresh(application, research, session_id, loop_id, *, task_ids=None, publish_results=True,
            run_snapshots=None, budget_waits=None):
    """Caller coordinates task mutations and End using the Session operation lock.

    No Research SQL transaction may surround owner/Harness/Universe reads. This
    projection has no stored execution state and never prepares or resumes work.
    """
    if research.db.in_transaction:
        raise RuntimeError("Read support owners outside a Research SQL transaction")
    if run_snapshots is not None:
        from .knowledge import KnowledgeService
        from .knowledge.dependencies import model_blockers, pending_dependencies
        from .support_api import SupportAPI
        from .core.run_identity import registered, same_scope
        with ExitStack() as stack:
            owner, blocked = None, {}
            scope = json.loads(research.store.require("research_sessions", session_id)["scope"])
            for snapshot in run_snapshots:
                if not same_scope(snapshot["spec"]["scope"], scope) and not registered(research, session_id, snapshot["spec"]):
                    raise ValueError("Select a Run in this research scope")
                from .support_tool_errors import tool_failures
                run_id = snapshot["spec"]["run_id"]
                row = research.store.one("SELECT actor FROM research_runs WHERE id=:run", {"run": run_id})
                failures = tool_failures(application.data_dir, application.storage, snapshot, row["actor"]) if row else None
                tool_errors = (failures.blockers(snapshot, application.gateway.pending_tools(run_id))
                    if failures and snapshot.get("waiting_reason") == "external_tools" and failures.held_calls() else [])
                if tool_errors:
                    blocked.update(((item["run_id"], item["error"]["details"]["tool_call_id"]), item) for item in tool_errors)
                    continue
                calls = pending_dependencies(application.gateway, snapshot)
                if not calls:
                    continue
                if owner is None:
                    owner = KnowledgeService(SupportAPI(application).universe(),
                        state_path=application.db_target("knowledge"), gateway=application.gateway)
                    stack.callback(owner.close)
                for blocker in model_blockers(owner, snapshot, research=research, calls=calls, budget_waits=budget_waits):
                    blocked[blocker["run_id"]] = blocker
        return {"pending": [], "current_results": [], "blocked": list(blocked.values())}
    if task_ids is not None:
        works = []
        identifiers = list(dict.fromkeys(task_ids))
        for offset in range(0, len(identifiers), 400):
            values = {f"task{index}": value for index, value in enumerate(identifiers[offset:offset + 400])}
            names = ",".join(":" + key for key in values)
            works.extend(research.store.all(f"""SELECT * FROM research_support_work
                WHERE session_id=:session AND task_id IN ({names}) ORDER BY created_at,id""",
                {"session": session_id, **values}))
        if len(works) != len(identifiers) or {work["task_id"] for work in works} != set(identifiers):
            raise ValueError("Select existing, unambiguous task identifiers in this Session")
        return refresh_works(application, research, works, publish_results=publish_results, budget_waits=budget_waits)
    from .support_parent import MAIN_WORK
    from .preparatory_work import loop_filter
    selected = loop_filter(research, session_id, loop_id)
    works = research.store.all(f"""SELECT w.* FROM research_support_work w
        WHERE w.session_id=:session AND {selected} AND {MAIN_WORK} ORDER BY w.created_at,w.id""",
        {"session": session_id, **({"loop": loop_id} if loop_id is not None else {})})
    return refresh_works(application, research, works, publish_results=publish_results)


def refresh_works(application, research, works, *, publish_results=True, budget_waits=None):
    """Read a caller-selected graph using the existing authoritative task owners."""
    if research.db.in_transaction:
        raise RuntimeError("Read support owners outside a Research SQL transaction")
    pending, results = [], []
    with ExitStack() as stack:
        owners = {}
        def owner(kind):
            if kind not in {"ttcs", "knowledge"}:
                raise ValueError("Unknown delegated task owner: " + kind)
            if kind not in owners:
                if kind == "ttcs":
                    from .ttcs import TTCSService
                    owners[kind] = TTCSService(application.db_target(kind), application.gateway)
                else:
                    owners[kind] = knowledge_collector(application, research)
                    stack.callback(owners[kind].close)
            return owners[kind]

        def blockers(state, spec, kind):
            blocker = model_blocker(state, budget_waits=budget_waits)
            if blocker is not None:
                return [blocker]
            from .support_tool_errors import ToolFailures
            run_id = state.get("run_id") or spec["run_id"]
            path = owner(kind).path if kind == "ttcs" else owner(kind).state_path
            failures = ToolFailures(path, run_id)
            tool_errors = (failures.blockers(state, application.gateway.pending_tools(run_id))
                if state.get("waiting_reason") == "external_tools" and failures.held_calls() else [])
            if tool_errors:
                return tool_errors
            from .knowledge.dependencies import model_blockers, pending_dependencies
            calls = pending_dependencies(application.gateway, state)
            if not calls:
                return []
            return model_blockers(owner("knowledge"), state, spec=spec, research=research, calls=calls,
                                  budget_waits=budget_waits)

        for work in works:
            kind = work["kind"]
            blocked = []
            status, result_id = (_ttcs if kind == "ttcs" else _knowledge)(
                owner(kind), research, work, blocked, publish_results, blockers)
            if result_id is None:
                pending.append({key: work[key] for key in ("id", "kind", "task_id")} | {"status": status}
                               | ({"blocked": blocked} if blocked else {}))
            else:
                results.append(result_id)
    return {"pending": pending, "current_results": results}


def unobserved(research, result_ids):
    """Return current receipt IDs not known to precede a Main model response."""
    identifiers = list(dict.fromkeys(result_ids))
    observed = set()
    for offset in range(0, len(identifiers), 400):
        values = {f"id{index}": value for index, value in enumerate(identifiers[offset:offset + 400])}
        placeholders = ",".join(":" + key for key in values)
        observed.update(row["id"] for row in research.store.all(f"""SELECT id FROM research_support_results
            WHERE observed_at IS NOT NULL AND id IN ({placeholders})""", values))
    return [value for value in identifiers if value not in observed]
