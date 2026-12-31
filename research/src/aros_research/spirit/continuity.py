"""Original human inputs at a native Main continuation boundary."""
import json

from aros_research.context.compiler import conversation_message, text_message
from aros_research.continuation import same_message
from aros_research.ttcs._runs import digest


def _memory_jobs(service, source_run_id):
    """Read recent cuts first. Each saved memory can include all earlier sources."""
    args = {"source": source_run_id, "limit": 1}
    before = ""
    while True:
        rows = service.store.all(f"""WITH RECURSIVE ancestors(id,parent_run_id,session_id) AS (
            SELECT id,parent_run_id,session_id FROM research_runs WHERE id=:source
            UNION
            SELECT r.id,r.parent_run_id,r.session_id FROM research_runs r JOIN ancestors a ON r.id=a.parent_run_id
            WHERE r.session_id=a.session_id
        ) SELECT q.id,q.job,q.seq FROM research_context_requests q JOIN ancestors a ON q.run_id=a.id
          WHERE q.session_id=a.session_id AND q.job IS NOT NULL {before}
          ORDER BY q.seq DESC LIMIT :limit""", args)
        yield from rows
        if len(rows) < args["limit"]:
            return
        args["before"] = rows[-1]["seq"]
        before = "AND q.seq < :before"
        args["limit"] = min(16, args["limit"] * 2)


def organized_inputs(service, source_run_id, messages, *, observations=None, ttcs_runs=None):
    """Source identities represented by adopted memory in this native prefix."""
    present = {item["message_id"]: item for item in messages
               if item["role"] == "user" and item["message_id"].startswith("continuation-memory-")}
    if not present:
        return set()
    if observations is None:
        rows = _memory_jobs(service, source_run_id)
    else:
        rows = service.store.all("""SELECT id,job FROM research_context_requests
            WHERE run_id=:source AND job IS NOT NULL ORDER BY seq""", {"source": source_run_id})
    covered, observed = {}, {}
    for row in rows:
        job = json.loads(row["job"])
        if job.get("status") != "applied":
            continue
        saved = job["memory"]
        identifier = "continuation-memory-" + digest([row["id"], saved])
        adopted = identifier in present
        receipt = observations.get(row["id"]) if observations else None
        if not adopted and not receipt:
            continue
        versions = {item["message_id"]: item.get("sha256")
                    for source in saved["covered_sources"] for item in source["messages"]}
        if adopted and ((observations is None and "content" not in present[identifier])
                        or same_message(present[identifier], text_message(identifier, "user", saved["text"]))):
            covered.update(versions)
            if ttcs_runs is not None:
                for source in saved["covered_sources"]:
                    ttcs_runs.update(source.get("ttcs_runs", ()))
        if receipt and job.get("source_cursor", {}).get("revision") == receipt["revision"]:
            observed.update((mid, versions[mid]) for mid in receipt["observed_inputs"] if mid in versions)
        if observations is None:
            present.pop(identifier)
            if not present:
                break
    if observations is None:
        return set(covered)
    return {mid for mid, version in covered.items() if version and observed.get(mid) == version}


def append_human_inputs(service, session, source_run_id, messages, *, actor, organized=None):
    """Keep the closed prefix; recover missing originals without tool replay."""
    source = service.store.one("SELECT spec FROM research_runs WHERE id=:id", {"id": source_run_id})
    source_tools = json.loads(source["spec"]).get("tools") or []
    present = {message["message_id"] for message in messages if message["role"] == "user"}
    present |= organized_inputs(service, source_run_id, messages) if organized is None else organized
    # Only IDs from the actual ancestor chain establish live-delivery coverage.
    # No native bodies or unrelated Session histories are loaded here.
    bindings = service.store.all("""WITH RECURSIVE ancestors(id,parent_run_id) AS (
        SELECT id,parent_run_id FROM research_runs WHERE id=:source AND session_id=:session
        UNION
        SELECT r.id,r.parent_run_id FROM research_runs r JOIN ancestors a ON r.id=a.parent_run_id
        WHERE r.session_id=:session
    ) SELECT a.id,q.message_id,q.input_id FROM ancestors a
      LEFT JOIN research_replies q ON q.run_id=a.id AND q.session_id=:session""",
        {"source": source_run_id, "session": session["id"]})
    ancestors = {row["id"] for row in bindings}
    covered = present | {row["message_id"] for row in bindings if row["input_id"] in present}
    for identifier in present:
        source_id, _, run_id = identifier.rpartition(":")
        if run_id in ancestors:
            covered.add(source_id)
    from aros_research.context.conversation import select_conversation
    from .memory import published_context
    memory = session.get("spirit_memory")
    for row in select_conversation(session, actor, published_context(memory)):
        if row["actor"] != "human" or row.get("recipient") not in (None, actor) or row["id"] in covered:
            continue
        messages.append(conversation_message(row, tools=source_tools))
        covered.add(row["id"])
