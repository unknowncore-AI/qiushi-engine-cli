"""Instruction versions consumed by Main contexts, products and Spirit."""
from copy import deepcopy

from .core import instructions
from .spirit.communication import SESSION_TOOL, tool_result


HUMAN_FIELDS = {"source_message_id", "decision_id"}
LOOP_FIELDS = {"mode", "stage", "agent", "phase", "delivery", "loop_max_steps", *HUMAN_FIELDS}
SESSION_OPERATIONS = {
    "read": {"fields": {"view", "before", "limit"},
        "description": "Read the goal, budget and latest human messages; before/limit page earlier messages. view=models includes saved model choices and accounts."},
    "start_loop": {"fields": LOOP_FIELDS,
        "description": "Schedule the agreed research or delivery from an independent dialogue. Use the applied human instruction, or cite source_message_id or decision_id. Choose agent and phase together for the first Step. Use delivery=true only when a separate delivery was requested. Clear requests need no repeated confirmation.",
        "properties": {"loop_max_steps": {"description": "For a new Loop: an explicitly requested Step limit; null uses the remaining Session allowance."}}},
    "continue_research": {"fields": LOOP_FIELDS,
        "description": "Continue existing work using the human instruction or answered decision. With no active Loop, use the same new-work arguments as start_loop; otherwise retain its route and stage.",
        "properties": {"loop_max_steps": {"description": "For a new Loop: an explicitly requested Step limit; null uses the remaining Session allowance."}}},
    "revise_goal": {"fields": {"goal", "reason", "expected_revision", *HUMAN_FIELDS},
        "required": {"goal", "reason", "expected_revision"},
        "description": "Apply a human correction using the complete goal, reason, expected_revision from read.goal_revision and the original source_message_id or answered decision_id. Preserve requirements the human has not changed."},
    "revise_mode": {"fields": {"mode", "reason", "expected_revision", *HUMAN_FIELDS},
        "required": {"mode", "reason", "expected_revision"},
        "description": "Apply a human-selected discovery/coding/writing mode to future Steps. Use expected_revision from read.mode_selection and the original source_message_id or answered decision_id."},
    "configure_models": {"fields": {"target", "model", "fallback_models", "mode", "expected_revision", "apply_to_waiting", *HUMAN_FIELDS},
        "required": {"target", "model", "expected_revision"},
        "description": "Apply the human's model choice to target using its revision from read(view=models). Optional mode selects an Agent1–Agent4 mode override; model=null restores inheritance. Use credential references and preserve provider options. apply_to_waiting=false selects future Runs only; otherwise current work switches at the next model request. Cite source_message_id or answered decision_id.",
        "properties": {"target": {"enum": SESSION_TOOL["input_schema"]["properties"]["target"]["enum"],
                                  "description": "Model role to configure."}}},
    "update_budget": {"fields": {"max_steps", "max_total_tokens", "loop_max_steps", "run_max_turns", *HUMAN_FIELDS},
        "description": "Apply explicitly requested absolute limits using source_message_id or answered decision_id. Omitted limits stay unchanged; null removes the selected cap. This does not start work or resume a pause.",
        "properties": {"loop_max_steps": {"description": "Absolute current Loop Step limit; null removes this limit."}}},
    "wait_for": {"fields": {"condition"}, "required": {"condition"},
        "description": "Wait until all selected Step, Run, task, Loop status or time conditions hold. New human input returns control; no model calls are made to poll."},
    "align_goal": {"fields": {"goal", "reason", "expected_revision"},
        "required": {"goal", "reason", "expected_revision"},
        "description": "Keep the current goal unless a small clarification, correction or removal of noise improves it. Supply the whole resulting goal, reason and expected_revision from read.goal_revision. Use revise_goal for a human change of scope."},
    "methods": {"fields": set(),
        "description": "Read shared methods from trace/AGENTS.md and any separate human note for Spirit."},
    "set_methods": {"fields": {"content", "expected_revision", "reason"},
        "required": {"content", "expected_revision", "reason"},
        "description": "Replace the shared methods for new contexts using methods.core.revision. Empty text clears them."},
    "read_instructions": {"fields": {"target"}},
    "revise_instructions": {"fields": {"target", "content", "expected_revision", "reason"},
        "required": {"target", "content", "expected_revision", "reason"},
        "description": "Supply the shared guidance for target=core."},
}


def main_tools(tools, actor, *, kind=None):
    from .core.tool_catalog import main_tools as research_tools
    from .tool_projection import project
    catalog = research_tools(tools)
    session = deepcopy(SESSION_TOOL)
    properties = session["input_schema"]["properties"]
    if actor == "SessionSpirit":
        properties["action"]["enum"] += ["align_goal", "methods", "set_methods"]
        properties["content"] = {"type": "string"}
    allowed = properties["action"]["enum"]
    if actor != "SessionSpirit" and kind in (None, "core"):
        allowed = [action for action in allowed if action not in {"start_loop", "continue_research"}]
    session = project(session, SESSION_OPERATIONS, allowed, description="Read or update the current research Session.")
    action_schema = session["input_schema"]["properties"]["action"]
    action_schema["description"] = "Required fields by action: " + "; ".join(
        action + ": " + ", ".join(sorted(SESSION_OPERATIONS[action]["required"]))
        for action in action_schema["enum"] if SESSION_OPERATIONS[action].get("required")
    ) + "."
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
        if source_run_id and any(file["status"] == "conflict" for file in files):
            raise ValueError("Resolve the conflicting file and saved guidance before editing.")

    from .instruction_files import enqueue
    return instructions.revise(service, session_id, target=target, content=content,
        expected_revision=expected_revision, reason=reason, source=source,
        command_id=command_id, on_update=lambda record: enqueue(service, record))


def tool(service, session_id, arguments, *, actor, run_id, tool_call_id):
    if actor != "SessionSpirit":
        raise ValueError("SessionSpirit maintains Session research instructions")
    action = arguments["action"]
    extra = arguments.keys() - SESSION_OPERATIONS[action]["fields"] - {"action"}
    if extra and action in {"methods", "set_methods"}:
        raise ValueError(f"session {action} does not accept {', '.join(sorted(extra))}")
    if action in ("methods", "read_instructions"):
        from .instruction_files import refresh
        files = refresh(service, session_id, target=arguments.get("target"))
        result = read(service, session_id, target=arguments.get("target"))
        for entry in ([result] if arguments.get("target") else [result["core"], result["spirit"]]):
            entry["source"] = instructions.provenance(entry["source"])
            if entry["target"] == "spirit" and entry["revision"] == 0:
                entry.update(content="", reason="No separate note for Spirit.")
        result = {**result, "files": files}
    else:
        command = f"instruction-tool:{run_id}:{tool_call_id}"
        change = {key: arguments[key] for key in ("expected_revision", "content", "reason")}
        change["target"] = arguments.get("target", "core")
        change["source"] = {"kind": "spirit", "run_id": run_id, "tool_call_id": tool_call_id}
        if change["target"] != "core":
            # A previous version could commit a separate note and lose its receipt.
            result = service.store.replay(command, "revise_instructions", {"session_id": session_id, **change})
            if result is None:
                raise ValueError("The separate Spirit note is human-edited. Use target=core for trace/AGENTS.md.")
        else:
            result = revise(service, session_id, **change, command_id=command, source_run_id=run_id)
            if action == "set_methods":
                result = {"target": "core", "revision": result["revision"], "effective": "next fresh context"}
    return {"status": "completed", "result": tool_result(tool_call_id, result)}


def import_guidance(service, session_id, documents, command_id):
    for target, document in documents.items():
        if instructions.read(service, session_id, target=target)["revision"]:
            continue
        revise(service, session_id, target=target, content=document["content"], expected_revision=0,
            reason="Import the saved v08 Session-specific guidance",
            source={"kind": "qiushi-v08", "path": document["path"]},
            command_id=f"{command_id}:instructions:{target}")
