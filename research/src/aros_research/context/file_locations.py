"""Adopt current file locations without rewriting a saved Main prefix."""
from __future__ import annotations

import json

from .compiler import digest, text_message
from aros_research.workspace_layout import model_locations


MARKER = "# Current file locations\n"


def _owner(service, run_id):
    # Input delivery already reads the live snapshot. The local copy and
    # original Run spec can each contain the whole conversation.
    row = service.store.one("SELECT id,actor,session_id FROM research_runs WHERE id=:run", {"run": run_id})
    if row is None:
        raise KeyError(run_id)
    return row


def _location_notice(service, run, snapshot):
    session = service.store.one("SELECT id,session_directory FROM research_sessions WHERE id=:session",
                                {"session": run["session_id"]})
    if session is None:
        raise KeyError(run["session_id"])
    return notice(snapshot["messages"], snapshot["spec"], session)


def notice(messages, spec, session):
    directory = spec.get("working_directory", ".")
    locations = model_locations(directory, session.get("session_directory"), session_id=session["id"])
    current = {
        "research_root": locations["research_root"],
        "working_directory": locations["working_directory"],
        "file_locations": locations,
    }
    for message in reversed(messages):
        for block in reversed(message.get("content", [])):
            text = block.get("text", "")
            if message["role"] == "user" and text.startswith(MARKER):
                source = text[len(MARKER):]
            elif message["message_id"] == "context-system" and "# Current identity\n" in text:
                source = text.rsplit("# Current identity\n", 1)[1]
            else:
                continue
            try:
                previous, _ = json.JSONDecoder().raw_decode(source)
            except ValueError:
                continue
            if isinstance(previous, dict):
                if all(previous.get(key) == value for key, value in current.items()):
                    return None
                break
        else:
            continue
        break
    return text_message(f"file-locations:{spec['run_id']}:{digest(current)}", "user",
        MARKER + json.dumps(current, ensure_ascii=False) + "\n"
        "Use these ordinary cwd-relative paths with file tools, Shell and Python. "
        "The research space has Sessions/, Knowledge/, Universe/ and System/; "
        "extensions and environments use the System paths above. "
        "This updates earlier location guidance only. Keep original resource references "
        "and continue the current research task.")


def prepare_input(service, command, payload):
    """Freeze the added block before delivery so lost receipts replay exactly."""
    pending = payload.get("pending_reply_id")
    if not pending and (command["error"] or any(block.get("text", "").startswith(MARKER)
                                                for block in payload.get("content", []))):
        return payload
    run = _owner(service, command["run_id"])
    from . import ROLES
    if run["actor"] not in (*ROLES, "SessionSpirit"):
        return payload
    snapshot = service.gateway.get(run["id"])
    update = _location_notice(service, run, snapshot)
    from aros_research.core.store import encode
    with service.store.transaction(run["session_id"]):
        saved = service.store.one("SELECT payload,error FROM research_outbox WHERE command_id=:command",
                                  {"command": command["command_id"]})
        # Another dispatcher may already have frozen or delivered this input.
        if saved["payload"] != command["payload"] or (not pending and (saved["error"] or update is None)):
            return json.loads(saved["payload"])
        result = dict(payload)
        if pending:
            from aros_research.spirit.replies import BRANCH_NOTICE, branch_handles_input
            result.pop("pending_reply_id")
            if branch_handles_input(service, pending, snapshot, payload["message_id"]):
                first, *rest = payload["content"]
                result["content"] = [{**first, "text": first["text"] + BRANCH_NOTICE}, *rest]
        if update:
            result["content"] = [*result["content"], *update["content"]]
        service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:command",
                           {"payload": encode(result), "command": command["command_id"]})
    return result


def refresh(service, snapshot):
    """A stopped Main adopts locations after organization, before resume CAS."""
    from . import ROLES
    run = _owner(service, snapshot["spec"]["run_id"])
    if (run["actor"] not in (*ROLES, "SessionSpirit")
            or snapshot["status"] in {"completed", "failed", "cancelled", "cancelling"}):
        return snapshot
    update = _location_notice(service, run, snapshot)
    if update is None:
        return snapshot
    return service.gateway.input(run["id"], update, f"input:{run['id']}:{update['message_id']}")
