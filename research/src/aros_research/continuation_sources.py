"""Select closed groups from the stopped Run without executing a model."""
import json

from .context.capacity import input_limit
from .source_tools import name, read_call
from .ttcs._runs import encode


def _answered_question(group):
    """Identify human answers delivered through a blocking tool call."""
    questions = set()
    for call in group[0].get("tool_calls", ()):
        args = call.get("arguments")
        if not isinstance(args, dict):
            continue
        if ((call.get("name") == "active" and args.get("mode") in ("decision", "decision_request"))
                or (call.get("name") == "session" and args.get("action") in ("start_loop", "continue_research"))):
            questions.add(call["tool_call_id"])
    if not questions:
        return False
    for result in group[1:]:
        if result["tool_call_id"] not in questions or result.get("is_error") or not result.get("content"):
            continue
        try:
            reply = json.loads(result["content"][0].get("text", ""))
        except (TypeError, ValueError, RecursionError):
            continue
        if isinstance(reply, dict) and reply.get("status") == "resolved" and reply.get("human_response"):
            return True
    return False


def select_groups(snapshot, model, candidates, retained, measure):
    """Make space for further work, keeping recent native results together.

    Prefer old actions over user input and existing memory. Size in serialized
    bytes ranks groups only. It is never used as a provider token count.
    """
    spec = snapshot["spec"]
    limit, _ = input_limit(model, spec.get("context_policy"))
    sizes = [len(encode(group).encode()) for group in candidates]
    total = sum(sizes)
    # A context error may carry no usable token count. Reclaim half of the
    # movable history in that case, so one short turn cannot trigger a loop.
    reclaim = total // 2
    measured = measure(model, snapshot["messages"], spec.get("tools", [])) if limit else None
    if measured and measured["measure"] in {"estimated", "exact"} and measured["tokens"] > limit:
        observed = measured["tokens"]
        size = len(encode(snapshot["messages"]).encode())
        reclaim = max(reclaim, size * (observed - limit) // observed)

    # Never displace other evidence for a group that will have to move anyway.
    remaining = total - reclaim

    def priority(pos):
        first = candidates[pos][0]
        if first["role"] == "user":
            return first["message_id"] not in retained
        return sizes[pos] <= remaining and _answered_question(candidates[pos])

    selected = set()
    for pos in sorted(range(len(candidates)), key=priority):
        selected.add(pos)
        reclaim -= sizes[pos]
        if reclaim <= 0:
            break
    return [group for pos, group in enumerate(candidates) if pos in selected]


def archive_text(snapshot, job_id):
    spec = snapshot["spec"]
    tools = spec.get("tools", [])
    if spec.get("allowed_tools") is not None:
        tools = [tool for tool in tools if tool["name"] in spec["allowed_tools"]]
    ref = {"kind": "native_observation", "run_id": spec["run_id"],
           "revision": snapshot["revision"], "continuation_job_id": job_id}
    if spec.get("domain", {}).get("session_id") and any(t["name"] == name(tools) for t in tools):
        return ("Earlier context — " + read_call(tools) + " lists messages. "
                "Add message_id to read an original. " + encode(ref))
    return "Earlier context — " + encode(ref)
