"""Instruction versions consumed by Main contexts, products and Spirit."""
from copy import deepcopy

from .core import instructions
from .spirit.communication import SESSION_TOOL, tool_result


HUMAN_FIELDS = {"source_message_id", "decision_id"}
LOOP_FIELDS = {"mode", "stage", "agent", "phase", "delivery", "loop_max_steps", *HUMAN_FIELDS}
SESSION_OPERATIONS = {
    "read": {"fields": {"view", "before", "limit"},
        "description": "Goal, usage, limits and human messages. Page with before/limit. view=models adds model choices and accounts."},
    "start_loop": {"fields": LOOP_FIELDS,
        "description": "Schedule the agreed research or delivery from an independent dialogue. Use the applied human instruction, or cite source_message_id or decision_id. Set agent and phase together. Use delivery=true only when a separate delivery was requested. Clear requests need no repeated confirmation.",
        "properties": {"loop_max_steps": {"description": "New Loop only. Set on request. Null uses remaining Session Steps."}}},
    "continue_research": {"fields": LOOP_FIELDS,
        "description": "Use the human instruction or answer. Keep the active route and stage. For a new Loop use start_loop arguments.",
        "properties": {"loop_max_steps": {"description": "New Loop only. Set on request. Null uses remaining Session Steps."}}},
    "revise_goal": {"fields": {"goal", "reason", "expected_revision", *HUMAN_FIELDS},
        "required": {"goal", "reason", "expected_revision"},
        "description": "Apply the human correction to the full goal. Keep unchanged requirements. Use read.goal_revision."},
    "revise_mode": {"fields": {"mode", "reason", "expected_revision", *HUMAN_FIELDS},
        "required": {"mode", "reason", "expected_revision"},
        "description": "Set the human-selected mode for future Steps. Use read.mode_selection.revision."},
    "configure_models": {"fields": {"target", "model", "fallback_models", "mode", "expected_revision", "apply_to_waiting", *HUMAN_FIELDS},
        "required": {"target", "model", "expected_revision"},
        "description": "Use read(view=models).model_selection.roles[target].revision. For a Core mode override use modes[mode][target].revision or 0. model=null restores inheritance except on default. Keep credential references and provider options. Switch at the next request unless apply_to_waiting=false (future Runs only).",
        "properties": {"target": {"enum": SESSION_TOOL["input_schema"]["properties"]["target"]["enum"],
                                  "description": "Model role to configure."}}},
    "update_budget": {"fields": {"max_steps", "max_total_tokens", "loop_max_steps", "run_max_turns", *HUMAN_FIELDS},
        "description": "Apply requested absolute limits. Omit to keep, null to remove. Leaves starts and pauses unchanged.",
        "properties": {"loop_max_steps": {"description": "Current Loop Step cap for update_budget."}}},
    "wait_for": {"fields": {"condition"}, "required": {"condition"},
        "description": "Wait for all selected conditions without polling the model. Human input also wakes the Run."},
    "align_goal": {"fields": {"goal", "reason", "expected_revision"},
        "required": {"goal", "reason", "expected_revision"},
        "description": "Clarify the full goal without changing scope. Use read.goal_revision. For human scope changes use revise_goal."},
    "methods": {"fields": set(),
        "description": "Read trace/AGENTS.md (core) and the separate human note (spirit)."},
    "set_methods": {"fields": {"content", "expected_revision", "reason"},
        "required": {"content", "expected_revision", "reason"},
        "description": "Replace trace/AGENTS.md for future contexts. Use methods.core.revision and explain why the change transfers."},
    # Retained Runs still use the two original signatures. Do not advertise them.
    "read_instructions": {"fields": {"target"}, "description": "Select core, spirit or both."},
    "revise_instructions": {"fields": {"target", "content", "expected_revision", "reason"},
        "required": {"target", "content", "expected_revision", "reason"},
        "description": "Use target=core for shared methods."},
}


def session_action(arguments):
    """Check the selected operation before looking up sources or requesting a decision."""
    if not isinstance(arguments, dict):
        raise ValueError("session requires an object with an action")
    action = arguments.get("action")
    if not isinstance(action, str) or not action.strip():
        raise ValueError("session.action must be one action name as a string")
    operation = SESSION_OPERATIONS.get(action)
    if operation is None:
        raise ValueError("Unsupported Session action")
    required = operation.get("required", set())
    missing = required - arguments.keys()
    if missing:
        raise ValueError(f"session {action} requires {', '.join(sorted(required))}; "
                         f"missing: {', '.join(sorted(missing))}. " + operation["description"])

    properties = SESSION_TOOL["input_schema"]["properties"]
    for key, value in arguments.items():
        if value is None or isinstance(value, str) or (key == "decision_id" and type(value) is int):
            continue
        if properties.get(key, {}).get("type") == "string":
            raise ValueError(f"session {action} expects {key} to be a string")
    return action


def check_action_fields(service, arguments, *, command_id=None):
    """The model sees one union of fields. Each Session operation owns a subset."""
    action = arguments["action"]
    extra = arguments.keys() - SESSION_OPERATIONS[action]["fields"] - {"action"}
    if not extra:
        return
    # An older tool may have committed the edit before the reply was lost.
    # Its owner still checks the saved operation and request before replay.
    if command_id and service.store.one("SELECT id FROM research_commands WHERE id=:id", {"id": command_id}):
        return
    hints = []
    if "goal" in extra or (action == "align_goal" and extra & HUMAN_FIELDS):
        hints.append("Use revise_goal for a human correction.")
    if extra & (SESSION_OPERATIONS["update_budget"]["fields"] - HUMAN_FIELDS):
        hints.append("Use update_budget for Session limits or loop_max_steps when starting a new Loop.")
    if extra & {"model", "fallback_models", "apply_to_waiting"}:
        hints.append("Use configure_models to change model settings.")
    raise ValueError(f"session {action} does not accept {', '.join(sorted(extra))}. "
                     + (" ".join(hints) or SESSION_OPERATIONS[action]["description"]))


def _signature(action):
    operation = SESSION_OPERATIONS[action]
    required = operation.get("required", set())
    optional = operation["fields"] - required
    fields = sorted(required)
    if optional:
        fields.append("[" + ", ".join(sorted(optional)) + "]")
    return action + "(" + ", ".join(fields) + ")"


def main_tools(tools, actor, *, kind=None):
    from .core.tool_catalog import main_tools as research_tools
    from .tool_projection import project
    catalog = research_tools(tools)
    session = deepcopy(SESSION_TOOL)
    properties = session["input_schema"]["properties"]
    if actor == "SessionSpirit":
        properties["action"]["enum"] += ["align_goal", "methods", "set_methods"]
        properties["content"] = {"type": "string", "description": "Complete methods text. An empty string clears it."}
    allowed = properties["action"]["enum"]
    if actor != "SessionSpirit" and kind in (None, "core"):
        allowed = [action for action in allowed if action not in {"start_loop", "continue_research"}]
    session = project(session, SESSION_OPERATIONS, allowed, description=(
        "For revise_goal, revise_mode, configure_models and update_budget, cite one human "
        "source_message_id or answered decision_id authorizing the change."
    ))
    action_schema = session["input_schema"]["properties"]["action"]
    action_schema["description"] = (
        "Send only the named fields for the selected action. Brackets mark optional fields. "
        + " ".join(_signature(action) for action in action_schema["enum"])
    )
    return [session if tool["name"] == "session" else tool for tool in catalog]


def read(service, session_id, *, target=None, revision=None):
    if target is not None:
        return instructions.read(service, session_id, target=target, revision=revision)
    if revision is not None:
        raise ValueError("Select core or spirit to read an exact instruction revision")
    return {"session_id": session_id, **{target: instructions.read(service, session_id, target=target)
                                      for target in instructions.TARGETS}}


def revise(service, session_id, *, target, content, expected_revision, reason, source,
           command_id, source_run_id=None, synchronize=True):
    saved = service.store.replay(command_id, "revise_instructions", {
        "session_id": session_id, "target": target, "content": content,
        "expected_revision": expected_revision, "reason": reason, "source": source})
    if saved is not None:
        return saved
    if synchronize:
        from .instruction_files import refresh
        files = refresh(service, session_id, target=target)
        if source_run_id and any(item["status"] == "conflict" for item in files):
            raise ValueError("Resolve the conflicting file and saved guidance before editing.")

    from .instruction_files import enqueue
    return instructions.revise(service, session_id, target=target, content=content,
        expected_revision=expected_revision, reason=reason, source=source,
        command_id=command_id, on_update=lambda record: enqueue(service, record))


def tool(service, session_id, arguments, *, actor, run_id, tool_call_id):
    if actor != "SessionSpirit":
        raise ValueError("SessionSpirit maintains Session research instructions")
    if arguments["action"] in {"methods", "read_instructions"}:
        from .instruction_files import refresh
        files = refresh(service, session_id, target=arguments.get("target"))
        result = read(service, session_id, target=arguments.get("target"))
        # Older forks embedded each parent document in the saved source.
        records = [result] if arguments.get("target") else [result[key] for key in instructions.TARGETS]
        for record in records:
            record["source"] = instructions.source_reference(record["source"])
            if record["target"] == "spirit" and record["revision"] == 0:
                # The saved compatibility baseline is not a separate human note.
                record.update(content="", reason="No separate Spirit note.")
        result = {**result, "files": files}
    else:
        command = f"instruction-tool:{run_id}:{tool_call_id}"
        check_action_fields(service, arguments, command_id=command)
        change = {key: arguments[key] for key in ("content", "expected_revision", "reason")}
        change["target"] = "core" if arguments["action"] == "set_methods" else arguments["target"]
        change["source"] = {"kind": "spirit", "run_id": run_id, "tool_call_id": tool_call_id}
        if change["target"] == "core":
            record = revise(service, session_id, **change, command_id=command, source_run_id=run_id)
            result = {"target": "core", "revision": record["revision"], "effective": "next fresh context"}
        else:
            # An older Spirit may have committed a separate note before losing the reply.
            result = service.store.replay(command, "revise_instructions", {"session_id": session_id, **change})
            if result is None:
                raise ValueError("Spirit maintains trace/AGENTS.md with target=core. The separate Spirit note is human-edited.")
    return {"status": "completed", "result": tool_result(tool_call_id, result)}


def import_guidance(service, session_id, documents, command_id):
    for target, document in documents.items():
        if instructions.read(service, session_id, target=target)["revision"]:
            continue
        revise(service, session_id, target=target, content=document["content"], expected_revision=0,
            reason="Import the saved v08 Session-specific guidance",
            source={"kind": "qiushi-v08", "path": document["path"]},
            command_id=f"{command_id}:instructions:{target}")
