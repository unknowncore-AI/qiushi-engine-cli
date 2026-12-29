"""Route finished background work to a continuing Main through Harness receipts."""
import json

from .client import HarnessError
from .core.run_identity import same_owner, same_scope
from .core.store import encode
from .storage.sql import json_text
from .support_parent import memory_run
from .support_results import dialogue_result_scope, is_step_main, main_recipient
from .preparatory_work import first_loop, includes, loop_filter

# CreateRunRequest.initial_job_deliveries and the Host's per-boundary delivery contract.
INITIAL_DELIVERY_LIMIT = 16
CONTINUING_DELIVERY_LIMIT = 4


def job_observation_ready(job):
    """A lost local supervisor can publish one observation without an exit status."""
    receipt = job.get("receipt") or {}
    if receipt.get("status") in {"completed", "failed", "cancelled", "timed_out"}:
        return True
    delivery = job.get("delivery") or {}
    return bool(receipt.get("status") == "unknown" and receipt.get("backend_id") == "local"
                and delivery.get("delivery_id")
                and (delivery.get("receipt") or {}).get("execution_id") == job["execution_id"])


def _origin_spec(service, session_id, run_id):
    origin = service.store.one("SELECT status,control_data,actor,kind FROM research_runs WHERE id=:run AND session_id=:session",
                               {"run": run_id, "session": session_id})
    if not origin or memory_run(origin) or origin["status"] not in {"completed", "failed", "cancelled"}:
        return None
    return json.loads(origin["control_data"])["spec"]


def _main_origin(service, session_id, loop_id, run_id, recipient):
    spec = _origin_spec(service, session_id, run_id)
    if not spec:
        return False
    source_loop = spec["domain"].get("loop_id")
    if recipient is not None:
        scope, target_loop = recipient
        if not same_scope(scope, spec["scope"]) or source_loop not in (None, target_loop):
            return False
    return includes(service, session_id, loop_id, source_loop)


def _outstanding(service, session_id, loop_id):
    reader = getattr(service.gateway, "jobs", None)
    if reader is None:
        return
    scope = json_text(service.db.dialect, "control_data", "spec", "scope")
    loop = json_text(service.db.dialect, "control_data", "spec", "domain", "loop_id")
    selected = loop_filter(service, session_id, loop_id, loop)
    scopes = service.store.all(f"""SELECT DISTINCT {scope} AS scope FROM research_runs
        WHERE session_id=:session AND {selected}""",
        {"session": session_id, "loop": loop_id})
    for source in scopes:
        after = None
        while True:
            page = reader(json.loads(source["scope"]), session_id,
                          loop_id=None if first_loop(service, session_id, loop_id) else loop_id,
                          outstanding_only=True, after=after)
            yield from page["items"]
            if not page["has_more"]:
                break
            after = page["next_after"]


def _unapplied(service, session_id, loop_id, jobs, recipient):
    """The inbox omits claimed results. A new Step already has the outstanding jobs."""
    for item in jobs:
        delivery = item.get("delivery") or {}
        target = delivery.get("delivered_to_run_id")
        if not target or not item.get("delivery_pending"):
            continue
        previous = service.store.one("SELECT status FROM research_runs WHERE id=:run AND session_id=:session",
                                     {"run": target, "session": session_id})
        if (previous and previous["status"] in {"completed", "failed", "cancelled"}
                and _main_origin(service, session_id, loop_id, item["origin_run_id"], recipient)):
            yield delivery["delivery_id"]


def _inbox(reader, session_id, limit):
    after = 0
    while True:
        page = reader(session_id, after=after, limit=limit)
        yield from page["items"]
        if not page["has_more"]:
            return
        after = page["next_after"]


def pending(service, session_id, *, limit=INITIAL_DELIVERY_LIMIT, work=None, recipient=None):
    reader = getattr(service.gateway, "job_inbox", None)
    if reader is None or limit <= 0:
        return []
    selected = []
    session = service.store.one("SELECT current_loop FROM research_sessions WHERE id=:id", {"id": session_id})
    if session is None:
        return []
    loop_id = session["current_loop"]

    for item in _inbox(reader, session_id, limit):
        if _main_origin(service, session_id, loop_id, item["origin_run_id"], recipient):
            selected.append(item["delivery_id"])
            if len(selected) == limit:
                return selected
    jobs = work["jobs"] if work and work["loop_id"] == loop_id else _outstanding(service, session_id, loop_id)
    for delivery_id in _unapplied(service, session_id, loop_id, jobs, recipient):
        if delivery_id not in selected:
            selected.append(delivery_id)
            if len(selected) == limit:
                break
    return selected


def defer_rejected_deliveries(service, command, payload, error):
    if not isinstance(error, HarnessError) or error.status != 400 or error.error.get("code") != "invalid_request":
        return False
    spec, deliveries = payload["spec"], payload["initial_job_deliveries"]
    session_id = command["session_id"]
    domain = spec["domain"]
    if (domain["kind"] not in {"standalone", "spirit"} or domain.get("loop_id") is not None
            or domain.get("session_id") != session_id or spec["run_id"] != command["run_id"]):
        return False
    try:
        service.gateway.state(spec["run_id"])
    except HarnessError as missing:
        if missing.status != 404 or missing.error.get("code") != "not_found":
            raise
    else:
        return False
    remaining, deferred = set(deliveries), {}
    for item in _inbox(service.gateway.job_inbox, session_id, INITIAL_DELIVERY_LIMIT):
        ident = item["delivery_id"]
        if ident not in remaining:
            continue
        origin = _origin_spec(service, session_id, item["origin_run_id"])
        if (not origin or not same_owner(origin, item) or not same_scope(spec["scope"], item["scope"])
                or item.get("delivered_to_run_id")):
            return False
        if item["domain"].get("loop_id") is not None:
            deferred[ident] = item["domain"]["loop_id"]
        remaining.remove(ident)
        if not remaining:
            break
    if remaining or not deferred:
        return False
    corrected = {**payload, "initial_job_deliveries": [item for item in deliveries if item not in deferred]}
    with service.store.transaction(session_id):
        session = service.store.one("SELECT current_loop,paused,cancelled FROM research_sessions WHERE id=:id", {"id": session_id})
        if session["paused"] or session["cancelled"] or set(deferred.values()) != {session["current_loop"]}:
            return False
        changed = service.db.execute("""UPDATE research_outbox SET payload=:changed,error=NULL
            WHERE command_id=:id AND operation='create' AND state='pending' AND payload=:original""",
            {"id": command["command_id"], "changed": encode(corrected), "original": command["payload"]}).rowcount
        if changed:
            service.store.event(session_id, "job_deliveries_deferred",
                                {"run_id": spec["run_id"], "loop_id": session["current_loop"], "delivery_ids": list(deferred)})
    return bool(changed)


def dialogue_can_receive(service, session_id):
    return not is_step_main(main_recipient(service, session_id)) and dialogue_result_scope(service, session_id)[1]


def deliver(service, session_id):
    target = main_recipient(service, session_id)
    if target is None or target["status"] == "pending_create":
        return
    recipient = None
    if not is_step_main(target):
        data = service.store.one("SELECT control_data FROM research_runs WHERE id=:id", {"id": target["id"]})
        spec = json.loads(data["control_data"])["spec"]
        loop_id = spec["domain"].get("loop_id")
        if not dialogue_result_scope(service, session_id, loop_id)[1]:
            return
        recipient = spec["scope"], loop_id
    for delivery_id in pending(service, session_id, limit=CONTINUING_DELIVERY_LIMIT, recipient=recipient):
        try:
            service.gateway.deliver_job_result(delivery_id, target["id"], f"job-result:{delivery_id}:{target['id']}")
        except HarnessError as error:
            if error.status != 409:
                raise
            snapshot = service.gateway.get(target["id"])
            if snapshot["status"] not in {"completed", "failed", "cancelled"}:
                raise
            # The selected Main finished after selection. The unclaimed result
            # remains in Harness for the next Main; no completed Run is revived.
            from .core.dispatch import observe
            observe(service, snapshot)
            return


def memory_children(service, binding, snapshot, *, held=False):
    """Keep native work with the original Memory batch through its successors."""
    reader = getattr(service.gateway, "jobs", None)
    if reader is None:
        return {"pending": [], "initial_job_deliveries": []}
    run_ids, run_id = set(binding["run_ids"]), snapshot["spec"]["run_id"]
    terminal = {"completed", "failed", "cancelled"}
    pending, deliveries, after = {}, [], None
    while True:
        page = reader(snapshot["spec"]["scope"], binding["session_id"],
                      loop_id=snapshot["spec"]["domain"].get("loop_id"), outstanding_only=True, after=after)
        for item in page.get("active_executions", []):
            if item["origin_run_id"] in run_ids:
                pending[item["execution_id"]] = {"execution_id": item["execution_id"], "state": "executing"}
        for item in page["items"]:
            if item["origin_run_id"] not in run_ids:
                continue
            execution_id = item["execution_id"]
            receipt, delivery = item.get("receipt") or {}, item.get("delivery")
            if not job_observation_ready(item) or not delivery:
                pending[execution_id] = {"execution_id": execution_id,
                    "state": receipt.get("status", "awaiting_receipt")}
                continue
            pending.pop(execution_id, None)
            if delivery.get("delivered_to_run_id") and not item.get("delivery_pending"):
                continue
            if held:
                pending[execution_id] = {"execution_id": execution_id, "state": "awaiting_memory"}
                continue
            ident = delivery["delivery_id"]
            if snapshot["status"] in terminal:
                if len(deliveries) < INITIAL_DELIVERY_LIMIT:
                    deliveries.append(ident)
            else:
                try:
                    service.gateway.deliver_job_result(ident, run_id, f"memory-job-result:{ident}:{run_id}")
                except HarnessError as error:
                    if error.status != 409 or service.gateway.get(run_id)["status"] not in terminal:
                        raise
        if not page["has_more"]:
            break
        after = page["next_after"]
    return {"pending": list(pending.values()), "initial_job_deliveries": deliveries}
