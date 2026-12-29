"""Memory reads saved records and keeps draft notes in its own workspace."""
from copy import deepcopy
import json

from aros_research.source_tools import can_read_ref
from aros_research.context.compiler import native_observations, text_message
from aros_research.context.meta_trace import result_text
from aros_research.ttcs import NotReady


def declared_source(message, run_id):
    if message.get("message_id") != run_id + ":sources" or message.get("role") != "user":
        return False
    try:
        body = json.loads(message["content"][0]["text"])
    except (KeyError, IndexError, TypeError, ValueError):
        return False
    # Legacy mixed task/source messages remain protected, not retroactively declared.
    return isinstance(body, dict) and "raw_sources" in body and not ({"goal", "question"} & body.keys())


def source_message_ids(snapshot, declared=(), *, matches=None):
    """The owner supplies ancestry declarations; a suffix alone is never trusted."""
    own = [message for message in snapshot["spec"]["messages"]
           if declared_source(message, snapshot["spec"]["run_id"])]
    trusted = {message["message_id"]: message for message in [*declared, *own]}
    return [message["message_id"] for message in snapshot.get("messages", [])
            if message["message_id"] in trusted and (
                matches(message, trusted[message["message_id"]]) if matches is not None
                else message == trusted[message["message_id"]])]


TASK_GUIDANCE = """Use the supplied records directly. If a gap changes their meaning, read
the relevant originals together. Use working_directory for drafts only.
Paths are relative to it. The runtime publishes your final account.
"""


def finalization(model, capacity):
    from aros_research.context.contribution import closing_policy

    policy = closing_policy(model)
    if capacity:
        policy["context_reserve_tokens"] = min(policy["context_reserve_tokens"], max(1, capacity // 8))
    return {**policy, "close_at_working_target": True,
            "last_work_instructions": (
                "Finish the account. Check only decisive gaps in one last batch of reads."),
            "final_response_instructions": "Return the complete account now without tools."}


def public_tools(catalog):
    """Select source reads and private drafts from the Session's tools."""
    from aros_research.source_tools import READ_SOURCE_TOOL, available

    if isinstance(catalog, str):
        catalog = json.loads(catalog)
    selected = []
    for tool in catalog:
        name = tool["name"]
        if name in {"read_source", "read", "list", "image", "search", "glob", "grep", "write", "edit",
                    "read_file", "list_files", "read_image", "write_file", "edit_file"}:
            selected.append(deepcopy(tool))
        elif name in {"files", "knowledge"}:
            actions = tool.get("input_schema", {}).get("properties", {}).get("action", {}).get("enum", [])
            if name == "knowledge":
                # Older catalogs exposed exact source reads only through knowledge(read).
                if "read" in actions and not available(catalog):
                    selected.append(deepcopy(READ_SOURCE_TOOL))
                continue
            reads = [action for action in actions if action in {"find", "asset", "read_pdf", "read_document"}]
            if reads:
                files = deepcopy(tool)
                fields = files["input_schema"]["properties"]
                fields["action"]["enum"] = reads
                for field in ("source", "destination", "recursive", "backend_id", "execution_id", "local_path"):
                    fields.pop(field, None)
                if "path" in fields:
                    fields["path"]["description"] = "Relative to the working directory or absolute within the research root."
                instructions = {
                    "find": "Find names by query under path (default current directory).",
                    "asset": "Return the original file reference for path.",
                    "read_pdf": "Read selected PDF pages by path or source_id.",
                    "read_document": "Extract text by path or source_id. Continue with next_cursor as cursor.",
                }
                files["description"] = " ".join(f"{action}: {instructions[action]}" for action in reads)
                selected.append(files)
    return selected


def memory_tools(catalog):
    tools = public_tools(catalog)
    return {"tools": tools, "external_tools": [tool["name"] for tool in tools if can_read_ref(tool)]}


def work_directory(config, module):
    if config.get("tools") and config.get("memory_directory"):
        return config["memory_directory"].rstrip("/") + "/Navigator/workspace/" + module
    return config["working_directory"]


def execution(service, session, *, spirit=False):
    """Keep Spirit's own drafts separate from Navigator's module workspaces."""
    from aros_research.workspace_layout import support_directory
    from aros_research.core.context_policy import configuration

    root = support_directory(session["id"], "memory", session_root=session.get("session_directory"))
    working = root + ("/Spirit/workspace" if spirit else "/Navigator/workspace")
    return {**memory_tools(session["tools"]),
            "working_directory": working, "memory_directory": root,
            "source_working_directory": session["working_directory"],
            "write_scope": {"roots": [working]},
            "context_policy": configuration(service, session["id"])["context_policy"]}


def has_work(snapshot):
    # A successor's inherited actions/results also forbid raw-only repartition.
    return any(message["role"] in {"assistant", "tool"}
               for messages in (snapshot["spec"]["messages"], snapshot.get("messages", [])) for message in messages)


def completed_text(snapshot):
    """A repair's inherited candidate is not output from the new Run."""
    return result_text({**snapshot, "messages": native_observations(snapshot)})


def source_read(snapshot):
    """Reference the retained batch input, including an explicit repair's prefix."""
    from aros_research.context.native_source import reference
    from aros_research.source_tools import arguments
    if snapshot is None:
        return None
    initial = {message["message_id"] for message in snapshot["spec"]["messages"]
               if message["message_id"].endswith(":sources")}
    for message in reversed(snapshot.get("messages", [])):
        if message["message_id"] in initial:
            return arguments({"action": "read", "ref": reference({
                "run_id": snapshot["spec"]["run_id"], "revision": snapshot["revision"],
                "message_id": message["message_id"]})}, snapshot["spec"])
    return None


def successor(snapshot, run_id, feedback: str | None, *, usage=None):
    """Continue saved work without renewing limits; add feedback for a repair."""
    spec = deepcopy(snapshot["spec"])
    budget = spec.get("budget", {})
    if budget.get("max_turns") is not None:
        remaining = budget["max_turns"] - snapshot.get("turn_count", 0)
        if remaining <= 0:
            raise NotReady("The original memory Run turn allowance is exhausted")
        budget["max_turns"] = remaining
    if budget.get("max_total_tokens") is not None:
        spent = (usage or {}).get("total_tokens")
        if type(spent) is not int:
            raise NotReady("Final usage is unknown; retain the candidate without renewing its allowance")
        remaining = budget["max_total_tokens"] - spent
        if remaining <= 0:
            raise NotReady("The original memory Run token allowance is exhausted")
        budget["max_total_tokens"] = remaining
    messages = deepcopy(snapshot.get("messages") or spec["messages"])
    completed = {m.get("tool_call_id") for m in messages if m["role"] == "tool"}
    pending = [call for message in messages for call in message.get("tool_calls", [])
               if call["tool_call_id"] not in completed]
    if pending:
        raise NotReady("Recover the original pending tool outcomes before repairing memory")
    if feedback is not None:
        messages.append(text_message(run_id + ":repair", "user",
            "Continue the same memory task from these saved observations and candidate. "
            "Completed tools must not be repeated. Repair the reported issue and return the complete narrative.\n"
            + feedback))
    spec.update(run_id=run_id, messages=messages, **memory_tools(spec.get("tools", [])))
    return spec
