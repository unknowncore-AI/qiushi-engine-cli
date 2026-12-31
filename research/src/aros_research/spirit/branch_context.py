"""Deliver a branch's completed observations across same-Run context organization."""
import json

from aros_research.context.compiler import native_observations
from aros_research.context.native_source import bind_content_refs, iter_snapshots, reference
from aros_research.core.store import encode
from aros_research.source_tools import available, name as reader_name
from .observations import project


def inherited_prefix(service, branch):
    saved = service.store.require("research_native_snapshots", branch["snapshot_id"])
    snapshot = json.loads(saved["snapshot"])
    return (snapshot.get("messages") or snapshot["spec"]["messages"])[:branch["prefix_length"]]


def observations(service, run, branch, prefix):
    snapshot = run["snapshot"] or {}
    saved = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
    corrections = json.loads(saved["checkpoint"]).get("response_recovery", []) if saved else []
    organized = snapshot.get("context_version") or corrections
    result = project({"branch_id": branch["id"], "source_snapshot": branch["snapshot_id"],
        "run_id": run["id"], "revision": snapshot.get("revision"), "status": run["status"],
        "messages": [] if organized else native_observations(snapshot, prefix=prefix),
        "result": snapshot.get("result"), "error": snapshot.get("error")})
    if not organized:
        return _delivery(service, result, run, branch, {}), {}

    # Reuse saved native cuts, not the organizer's interpretation of tool results.
    def owners():
        for attempt in corrections:
            yield service.store.require("research_runs", attempt["run_id"])
        yield run

    messages, refs = result["messages"], {}
    inherited = {item["message_id"] for item in prefix}
    sources = ((owner, origin, source) for owner in owners()
               for origin, source in iter_snapshots(service, owner, run["session_id"]))
    for owner, origin, source in sources:
        # Captures are cumulative. Only project additions, keeping the first
        # actual observation (including its media references) for each ID.
        additions = [item for item in source.get("messages", [])
                     if item["message_id"] not in inherited and item["message_id"] not in refs]
        if not additions:
            continue
        projected = project({"run_id": owner["id"], "revision": source["revision"], "messages": additions})
        for message in projected["messages"]:
            mid = message["message_id"]
            if mid in refs:
                continue
            refs[mid] = reference({**origin, "run_id": owner["id"], "revision": source["revision"], "message_id": mid})
            messages.append(message)
    return _delivery(service, result, run, branch, refs), refs


def source_view(service, branch, observations, refs):
    from aros_research.support_results import delivered_waits

    if branch["owns_pause"]:
        return observations
    received = delivered_waits(service, branch["session_id"], observations).get(branch["source_run_id"])
    if not received:
        return observations
    messages = []
    for message in observations["messages"]:
        mid = message["message_id"]
        if mid in received:
            ref = refs.get(mid) or reference({**observations["native_ref"], "message_id": mid})
            message = {**message, **received[mid], "selection": "reference_only", "read_ref": ref, "content": []}
        messages.append(message)
    return {**observations, "messages": messages}


def _json_room(value, remaining):
    """Subtract a lower bound before encoding a large observation under the merge lock."""
    if isinstance(value, str):
        return remaining - len(value)
    if isinstance(value, dict):
        for key, item in value.items():
            remaining -= len(key) + 3  # Quoted key and colon.
            if remaining < 0:
                break
            remaining = _json_room(item, remaining)
    elif isinstance(value, list):
        remaining -= len(value)
        for item in value:
            if remaining < 0:
                break
            remaining = _json_room(item, remaining)
    return remaining


def _delivery(service, result, run, branch, refs):
    """Project only the return path. Native snapshots and the public answer stay complete."""
    for message in result["messages"]:
        bind_content_refs(message, refs.get(message["message_id"], {}))
    if branch["owns_pause"]:
        return result

    # A reused branch can receive several questions. Only omit human inputs
    # already queued for the Main. Keep their association with this answer.
    delivered = service.store.all("""SELECT q.input_id,q.message_id FROM research_replies q
        JOIN research_outbox o ON o.command_id='input:' || :source || ':' || q.message_id
        WHERE q.run_id=:run AND q.session_id=:session ORDER BY o.seq""",
        {"source": branch["source_run_id"], "run": run["id"], "session": run["session_id"]})
    shared = {row["input_id"] for row in delivered}
    if delivered:
        result["reply_to"] = [row["message_id"] for row in delivered]
    messages = [m for m in result["messages"] if not (m["role"] == "user" and
        (m["message_id"] in shared or m["message_id"].startswith(("response-correction:", "branch-goal_"))))]
    result["messages"] = messages
    final = result.get("result")
    if final and any(m["role"] == "assistant" and m["content"] == final.get("content") for m in messages):
        del final["content"]
    if not available(run["spec"].get("tools")):
        return result

    # Keep the answer and most recent observations in line. Oversized tool
    # bodies and arguments remain readable at the exact cut that produced them.
    reader = reader_name(run["spec"])
    remaining = 16_384
    for index in reversed(range(len(messages))):
        message = messages[index]
        if _json_room(message, remaining) >= 0:
            size = len(encode(message))
            if size <= remaining:
                remaining -= size
                continue
        mid = message["message_id"]
        ref = refs.get(mid) or reference({**result["native_ref"], "message_id": mid})
        messages[index] = compact_observation(message, reader, ref)
    return result


def compact_observation(message, reader, ref):
    result = dict(message, content=[{"type": "text", "text": f"Full observation via {reader}: " + encode({"ref": ref})}])
    if message.get("tool_calls"):
        result["tool_calls"] = [{k: v for k, v in call.items() if k != "arguments"} for call in message["tool_calls"]]
    return result
