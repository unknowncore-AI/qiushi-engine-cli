"""Continue a Core Step's native history with its undelivered inputs."""
from collections import deque
from copy import deepcopy
import json

from aros_research.context.compiler import conversation_message


def has_new_inputs(session, prior, checkpoint, messages):
    prior_ids = {message["message_id"] for message in (
        (prior["snapshot"] or {}).get("messages") or prior["spec"]["messages"])}
    return checkpoint["goal_revision"] != session["goal_revision"] or any(
        message["message_id"] not in prior_ids and message["role"] in {"user", "tool"}
        for message in messages)


def received_conversation_id(service, step, native, source_id):
    """Find the applied message, including a preserved ancestor's live delivery."""
    present = {message["message_id"] for message in native if message["role"] == "user"}
    if source_id in present:
        return source_id
    for run in service.store.all("""SELECT id FROM research_runs
        WHERE session_id=:session AND step_id=:step AND kind='core' ORDER BY created_at,id""",
        {"session": step["session_id"], "step": step["id"]}):
        candidate = f"{source_id}:{run['id']}"
        if candidate in present:
            return candidate
    return _observed_wait_goal(service, step, native, source_id)


def _observed_wait_goal(service, step, native, source_id):
    """A wait can deliver a correction before its separate live input arrives."""
    from aros_research.spirit.awaiting import wait_inputs
    from aros_research.spirit.communication import tool_result

    if (not native or native[-1]["role"] != "assistant" or native[-1].get("tool_calls")
            or not native[-1].get("content")):
        return None
    waits = set()
    for message in native:
        if message["role"] == "assistant":
            waits.update(call["tool_call_id"] for call in message.get("tool_calls", [])
                         if call.get("name") == "session" and isinstance(call.get("arguments"), dict)
                         and call["arguments"].get("action") == "wait_for")
        if message["role"] != "tool" or message.get("is_error") or message.get("tool_call_id") not in waits:
            continue
        # Skip unrelated waits without loading their potentially long receipts.
        if not any(source_id in block.get("text", "") for block in message.get("content", [])):
            continue
        call = message["tool_call_id"]
        saved = service.store.one("""SELECT w.result,s.goal_revision,g.goal,m.content FROM research_waits w
            JOIN research_runs r ON r.id=w.run_id AND r.session_id=w.session_id
            JOIN research_sessions s ON s.id=r.session_id
            JOIN research_goals g ON g.session_id=s.id AND g.revision=s.goal_revision
            JOIN research_messages m ON m.session_id=s.id AND m.id=:source
            WHERE w.run_id=:run AND w.tool_call_id=:call AND w.status='human_input'
              AND r.session_id=:session AND r.step_id=:step AND r.kind='core' AND r.status='completed'
              AND m.actor='human' AND m.kind='goal_revision'""",
            {"run": step["run_id"], "call": call, "session": step["session_id"], "step": step["id"],
             "source": source_id})
        if not saved:
            continue
        result = json.loads(saved["result"])
        for item in wait_inputs(result):
            if (item["id"] == source_id and item.get("kind") == "goal_revision"
                    and item.get("goal_revision") == saved["goal_revision"]
                    and item["content"] == json.loads(saved["content"]) == [{"type": "text", "text": saved["goal"]}]
                    and message["content"] == tool_result(call, result)["content"]):
                return message["message_id"]
    return None


def messages(service, session, step, prior, checkpoint):
    native = deepcopy((prior["snapshot"] or {}).get("messages") or prior["spec"]["messages"])
    seen = {message["message_id"] for message in native}
    from aros_research.spirit.continuity import organized_inputs
    seen.update(organized_inputs(service, prior["id"], native))
    from aros_research.context.conversation import authored_goal_revision, is_conversation_input
    from aros_research.human_identity import attributed
    conversation = {row["id"]: attributed(row) for row in session["conversation"]}
    covered = seen.intersection(conversation)
    authored_goal = authored_goal_revision(checkpoint, conversation.values())
    if authored_goal:
        frozen_goal = next((row for row in checkpoint.get("messages", [])
                            if row["message_id"] == "context-goal"), None)
        retained_goal = next((row for row in native if row["message_id"] == "context-goal"), None)
        if frozen_goal is not None and retained_goal == frozen_goal:
            covered.add(authored_goal["id"])
    inputs = service.store.all("""SELECT o.run_id,o.command_id,o.payload
        FROM research_outbox o JOIN research_runs r ON r.id=o.run_id
        WHERE r.session_id=:session AND r.step_id=:step AND r.kind='core'
        AND o.operation='input' AND o.state!='superseded' ORDER BY o.seq""",
        {"session": session["id"], "step": step["id"]})
    queued = []
    for item in inputs:
        message = json.loads(item["payload"])
        message.pop("pending_reply_id", None)
        # Live deliveries have Run-scoped IDs. The outbox command binds them to
        # the original conversation without matching or rewriting their text.
        source_id = item["command_id"].removeprefix(f"input:{item['run_id']}:")
        source = conversation.get(source_id) or conversation.get(message["message_id"])
        if source and not is_conversation_input(session, step["role"], source):
            continue
        if source:
            covered.add(source["id"])
        if message["message_id"] not in seen:
            queued.append((source["seq"] if source else None, message))
            seen.add(message["message_id"])

    # Only the memory frozen into this Step establishes coverage. A newer
    # publication that this Run has not read cannot suppress human inputs.
    memory = checkpoint.get("spirit_memory") or {}
    through = ((memory.get("source_cut") or {}).get("through_message", 0)
               if memory.get("through_event") is not None and memory.get("session_id") == session["id"] else 0)
    ancestors = {row["id"] for row in service.store.all("""SELECT id FROM research_runs
        WHERE session_id=:session AND step_id=:step AND kind='core'""",
        {"session": session["id"], "step": step["id"]})}
    undelivered = deque()
    for row in conversation.values():
        if row["seq"] <= through or row["id"] in covered or not is_conversation_input(session, step["role"], row):
            continue
        if row.get("source_run_id") in ancestors and row.get("source_message_id") in seen:
            continue
        undelivered.append((row["seq"], conversation_message(row, tools=prior["spec"].get("tools"))))
        seen.add(row["id"])

    # Outbox and conversation sequences are independent. Merge at shared
    # message IDs so clock changes cannot reverse a correction on restart.
    for sequence, message in queued:
        while sequence is not None and undelivered and undelivered[0][0] < sequence:
            native.append(undelivered.popleft()[1])
        native.append(message)
    native.extend(message for _, message in undelivered)
    from .decisions import withdrawn_inputs
    native.extend(message for message in withdrawn_inputs(service, ancestors) if message["message_id"] not in seen)
    return native
