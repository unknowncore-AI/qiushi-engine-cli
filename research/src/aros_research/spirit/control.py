"""Single-call Session actions with explicit human provenance; no language heuristics."""
from __future__ import annotations

from copy import deepcopy
import json

from aros_research.human_identity import message_author
from aros_research.loop_compat import LOOP_STARTED_KINDS, metadata, start_fields
from .communication import MAIN_ACTORS, tool_result


def require_loop_instruction(service, session, *, message=None, decision=None):
    """A previous Loop or superseded goal cannot authorize starting or stopping work."""
    from aros_research.core.decisions import reply_decision
    from aros_research.goal_access import require_resolved_decision
    from aros_research.storage.sql import json_text

    if message and message["kind"] == "goal_revision":
        raise ValueError("Cite the original human instruction rather than a derived goal record")
    goal = service.store.one("""SELECT g.source_message_id AS id,m.kind FROM research_goals g
        LEFT JOIN research_messages m ON m.id=g.source_message_id
        WHERE g.session_id=:session AND (m.actor IS NULL OR m.actor!='SessionSpirit')
        ORDER BY g.revision DESC LIMIT 1""", {"session": session["id"]})
    # One explicit instruction may revise the goal and request work. Its exact
    # recorded goal source remains valid without another round of confirmation.
    if message:
        same_goal_source = bool(goal and goal["id"] == message["id"])
    else:
        source = reply_decision(service, session["id"], goal) if goal else None
        same_goal_source = bool(source and source["id"] == decision["id"])
    if message and message["kind"] != "decision_reply":
        key, identifier, kind = "message_id", message["id"], "message"
    else:
        if message and decision is None:
            decision = reply_decision(service, session["id"], message)
        require_resolved_decision(service, session["id"], decision,
                                  None if same_goal_source else session["goal_revision"])
        key, identifier, kind = "decision_id", decision["id"], "decision_requested"
    position = service.store.one(f"""SELECT seq FROM research_events WHERE session_id=:session
        AND kind=:kind AND {json_text(service.db.dialect, 'data', key)}=:id ORDER BY seq LIMIT 1""",
        {"session": session["id"], "kind": kind, "id": identifier})
    boundary = service.store.one(f"""SELECT COALESCE(MAX(seq),0) AS seq FROM research_events
        WHERE session_id=:session AND (
            (kind='goal_revised' AND :same_goal_source=0
                AND COALESCE({json_text(service.db.dialect, 'data', 'source_actor')},
                             {json_text(service.db.dialect, 'data', 'actor')},'human')!='SessionSpirit') OR kind='cancel'
            OR (kind IN {LOOP_STARTED_KINDS} AND {json_text(service.db.dialect, 'data', 'loop_id')}=:loop)
            OR (kind='spirit_completion_reviewed'
                AND {json_text(service.db.dialect, 'data', 'loop_id')}=:loop
                AND {json_text(service.db.dialect, 'data', 'status')}='stop'
                AND (CAST(:message AS TEXT) IS NULL OR COALESCE({json_text(service.db.dialect, 'data', 'source_message_id')},'')!=:message)))""",
        {"session": session["id"], "loop": session["current_loop"], "same_goal_source": int(same_goal_source),
         "message": message["id"] if message else None})
    if position is None or position["seq"] <= boundary["seq"]:
        raise ValueError("This instruction precedes the current goal or Agent Loop boundary; discuss the next goal and plan and use a fresh human reply or decision")


def _model_selection(choices):
    from aros_research.core.models import ACTORS, _role_source
    roles = {}
    for target in sorted(ACTORS):
        source = _role_source(choices, target)
        selected = choices["roles"].get(source, choices["default"])
        own = choices["default"] if target == "default" else choices["roles"].get(target, {})
        roles[target] = {"revision": own.get("revision", 0),
                         "source": source, "source_revision": selected["revision"],
                         "model": deepcopy(selected["model"]),
                         "fallback_models": deepcopy(selected.get("fallback_models", []))}
    return {"session_id": choices["session_id"], "roles": roles,
            **({"modes": deepcopy(choices["modes"])} if choices.get("modes") else {})}


def _available_models(service):
    from aros_research.client import HarnessError
    read = getattr(service.gateway, "model_connections", None)
    result = {"source": "host_saved_connections", "availability_checked": False, "connections": []}
    if read is None:
        return {**result, "status": "unavailable"}
    try:
        connections = read()
    except (HarnessError, OSError):
        return {**result, "status": "unavailable"}
    result["connections"] = [{"connection_id": item["connection_id"], "label": item["label"],
                              "configured": item["configured"], "model": deepcopy(item["model"]),
                              "model_selected": bool(item["model"].get("model", "").strip())}
                             for item in connections]
    return {**result, "status": "available"}


def _configure(service, session_id, arguments, *, actor, run_id, tool_call_id):
    from aros_research.core.budget import update_budget
    from aros_research.core.models import ACTORS, configure
    from aros_research.goal_access import human_source
    from aros_research.instruction_access import check_action_fields

    if actor not in MAIN_ACTORS:
        raise ValueError("Only a Session Main can apply a human configuration request")
    action = arguments["action"]
    if action == "configure_models":
        target = arguments["target"]
        if target not in ACTORS:
            raise ValueError("Unknown research model role")
        revision = arguments["expected_revision"]
        if type(revision) is not int or revision < 0:
            raise ValueError("Read the target model revision before configuring it")
        if type(arguments.get("apply_to_waiting", True)) is not bool:
            raise ValueError("apply_to_waiting must be a boolean")
    else:
        changes = {key: arguments[key] for key in
                   ("max_steps", "max_total_tokens", "loop_max_steps", "run_max_turns") if key in arguments}
        if not changes:
            raise ValueError("Supply an explicit human budget change; omitted limits stay unchanged")

    command = f"session-configuration:{run_id}:{tool_call_id}"
    request = {"session_id": session_id, "actor": actor, "arguments": arguments}
    # Persist the human basis before the owner runs; budget observation performs I/O.
    with service.store.transaction(session_id, command_id=command):
        source = service.store.replay(command, "session_configuration_source", request)
        if source is None:
            check_action_fields(service, arguments)
            current = service.store.require("research_sessions", session_id)
            message_id = human_source(service, session_id, arguments, goal_revision=current["goal_revision"])
            source = {"source_message_id": message_id, "decision_id": arguments.get("decision_id")}
            service.store.remember(command, "session_configuration_source", request, source)

    if action == "configure_models":
        from aros_research.core.model_view import applications
        result = configure(service, session_id, model=arguments["model"], actor=target,
                           mode=arguments.get("mode"),
                           fallback_models=arguments.get("fallback_models", []),
                           apply_to_waiting=arguments.get("apply_to_waiting", True),
                           expected_revision=revision, command_id=command + ":apply")
        result = {"model_selection": _model_selection(result), "updated_runs": result["updated_runs"],
                  "applications": applications(service, session_id)}
    else:
        update_budget(service, session_id, **changes, command_id=command + ":apply")
        result = service.store.replay(command + ":apply", "update_budget", {"session_id": session_id, **changes})
    return {"status": "completed", "result": tool_result(tool_call_id, {"action": action, **source, **result})}


def _active_loop_arguments(arguments, active):
    if arguments.get("stage") is not None and arguments["stage"] != active["stage"]:
        raise ValueError("Continuing the current Agent Loop keeps its stage; align a new stage after this Loop finishes")
    if any(arguments.get(key) is not None for key in ("agent", "phase")) or arguments.get("delivery"):
        raise ValueError("Initial routing and delivery apply only to a new Agent Loop")
    if "loop_max_steps" in arguments:
        raise ValueError("Use update_budget to change an existing Agent Loop limit")


def _check_start(service, session_id, arguments, *, decision_command=None):
    from aros_research.instruction_access import check_action_fields
    check_action_fields(service, arguments)
    # Only a new action needs validation. Preserve previously recorded starts
    # and questions if the caller lost the original receipt.
    for field in ("source_message_id", "decision_id", "agent", "phase", "mode", "stage"):
        if field in arguments and arguments[field] in (None, ""):
            if decision_command and service.store.one(
                    "SELECT id FROM research_commands WHERE id=:id", {"id": decision_command}):
                break
            raise ValueError(f"Supply a nonempty {field} or omit the field")
    if arguments.get("action") != "start_loop" or arguments.get("stage") != "delivery":
        return
    if service.store.one("""SELECT id FROM research_loops
            WHERE session_id=:session AND status='active' AND stage='delivery' LIMIT 1""",
            {"session": session_id}):
        raise ValueError("A delivery Loop is already running. Continue it with the current goal.")
    from aros_research.core.loops import agreed_delivery_of_active_research
    if agreed_delivery_of_active_research(service, session_id):
        raise ValueError(
            "A delivery is already recorded with the active research Loop. "
            "Use its completion handoff to determine whether a separate delivery remains due.")


def _start_question(session):
    goal = session["original_goal"] or ""
    if any("\u4e00" <= char <= "\u9fff" for char in goal):
        return "按现在的目标继续做吗？", ["继续", "先讨论"]
    return "Go on with the research as the goal now stands?", ["Go on", "Keep discussing"]


def _input_start_source(service, run, tool_call_id):
    snapshot = json.loads(run["snapshot"] or "{}")
    messages = snapshot.get("messages", [])
    boundary = next((index for index, message in enumerate(messages)
                     if message.get("role") == "assistant" and any(
                         call.get("tool_call_id") == tool_call_id
                         for call in message.get("tool_calls", []))), None)
    if boundary is None:
        return None
    inputs = messages[:boundary]
    bindings = service.store.all("""SELECT q.message_id,q.input_id,m.seq FROM research_replies q
        JOIN research_messages m ON m.id=q.message_id AND m.session_id=q.session_id
        WHERE q.session_id=:session AND q.run_id=:run AND m.actor='human'""",
        {"session": run["session_id"], "run": run["id"]})
    bindings.extend(service.store.input_rows("""SELECT m.id AS message_id,m.seq,{input_id} AS input_id
        FROM research_outbox o JOIN research_messages m ON m.session_id=o.session_id
          AND o.command_id='input:' || :run || ':' || m.id
        WHERE o.run_id=:run AND o.session_id=:session AND o.operation='input'
          AND m.actor='human' AND m.kind NOT IN ('goal_revision','mode_revision')""",
        {"session": run["session_id"], "run": run["id"]}))
    context = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run",
                                {"run": run["id"]})
    source = json.loads(context["checkpoint"]).get("source_message_id") if context else None
    if source:
        original = service.store.one("""SELECT id AS message_id,seq FROM research_messages
            WHERE id=:id AND session_id=:session AND actor='human'""",
            {"id": source, "session": run["session_id"]})
        if original:
            bindings.append(original)
    mapped = {identifier: row for row in bindings
              for identifier in (row["message_id"], row.get("input_id")) if identifier}
    for index in range(len(inputs) - 1, -1, -1):
        message = inputs[index]
        if message.get("role") != "user":
            continue
        identifier = message["message_id"]
        if identifier in mapped:
            return mapped[identifier]["message_id"]
        if identifier.startswith("continuation-memory-"):
            from .continuity import organized_inputs
            covered = organized_inputs(service, run["id"], inputs[:index + 1])
            sources = [mapped[item] for item in covered if item in mapped]
            if sources:
                return max(sources, key=lambda row: row["seq"])["message_id"]
    return None


def handle_session(service, session_id, arguments, *, actor, run_id, tool_call_id, snapshot=None, link_wait_input=False):
    from aros_research.instruction_access import session_action

    arguments = metadata(arguments)
    action = session_action(arguments)
    if action == "wait_for":
        from .awaiting import handle_wait
        return handle_wait(service, session_id, arguments, actor=actor, run_id=run_id,
                           tool_call_id=tool_call_id, snapshot=snapshot, link_wait_input=link_wait_input)
    if action in {"start_loop", "continue_research"}:
        from aros_research.loop_work import coordinate, refresh
        with coordinate(service, session_id):
            run = service.store.require("research_runs", run_id, columns="session_id,actor,status")
            if run["session_id"] != session_id or run["actor"] != actor:
                raise ValueError("Use the actual Run actor and Session")
            if run["status"] != "pending_create":
                from aros_research.support_results import observe
                observe(service, service.gateway.get(run_id))
            refresh(service, session_id)
            return _handle_session(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    return _handle_session(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)


def _handle_session(service, session_id, arguments, *, actor, run_id, tool_call_id):
    from aros_research.instruction_access import check_action_fields

    action = arguments.get("action")
    loop_action = action in {"start_loop", "continue_research"}
    columns = "session_id,actor"
    if loop_action:
        columns += ",id,kind,parent_run_id,snapshot"
    elif action in {"read", "set_methods", "revise_instructions"}:
        columns += ",spec"
    run = service.store.require("research_runs", run_id, columns=columns)
    if run["session_id"] != session_id or run["actor"] != actor:
        raise ValueError("Use the actual Run actor and Session")
    if "decision_id" in arguments:
        from aros_research.core.decisions import resolve_reference
        arguments = {**arguments, "decision_id": resolve_reference(service, session_id, arguments["decision_id"])}
    if action in {"read", "methods", "read_instructions"}:
        check_action_fields(service, arguments)
    if action in {"configure_models", "update_budget"}:
        return _configure(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "revise_mode":
        from aros_research.core.modes import tool
        return tool(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "revise_goal":
        from aros_research.goal_access import revise
        return revise(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "align_goal":
        from aros_research.goal_access import align
        return align(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action in {"methods", "set_methods", "read_instructions", "revise_instructions"}:
        from aros_research.instruction_access import tool
        # A retained Run keeps the actions its own schema offered.
        if action in {"set_methods", "revise_instructions"} and not any(
                action in entry["input_schema"]["properties"]["action"]["enum"]
                for entry in json.loads(run["spec"])["tools"] if entry["name"] == "session"):
            raise ValueError("Session instructions are read-only for this Run")
        return tool(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "read":
        from .session_read import read
        content = read(service, session_id, arguments, run, for_model=True)
        return {"status": "completed", "result": tool_result(tool_call_id, content)}
    if not loop_action:
        raise ValueError("Unsupported Session action")
    independent = run["kind"] in {"spirit", "dialogue"}
    if run["kind"] == "branch":
        source = service.store.one("SELECT kind FROM research_runs WHERE id=:id", {"id": run["parent_run_id"]})
        independent = source is not None and source["kind"] in {"spirit", "dialogue"}
    if actor not in MAIN_ACTORS or not independent:
        raise ValueError("Only an independent Main dialogue may start or continue a Loop; a Core Step cannot start another Loop")
    from aros_research.core.loops import start_options
    from aros_research.core.store import CommandConflict
    arguments = start_fields(arguments)
    options = start_options(arguments.get("agent"), arguments.get("phase"), arguments.get("delivery", False),
                            stage=arguments.get("stage"), mode=arguments.get("mode"),
                            max_steps=arguments.get("loop_max_steps"))
    source_message = arguments.get("source_message_id")
    decision_id = arguments.get("decision_id")
    for field in ("source_message_id", "decision_id"):
        ref = arguments.get(field)
        if ref and not ref.strip():
            raise ValueError(f"Supply a nonempty {field} or omit the field")
    if not source_message and not decision_id:
        source_message = _input_start_source(service, run, tool_call_id)
    message = decision = None
    if source_message:
        from aros_research.core.decisions import reply_decision
        message = service.store.require("research_messages", source_message)
        if message["session_id"] != session_id or message_author(message) != "human":
            raise ValueError("The cited instruction must be a human message in this Session")
        decision = reply_decision(service, session_id, message)
        if decision_id and (not decision or decision["id"] != decision_id):
            raise ValueError("source_message_id and decision_id must identify the same human reply")
        authorization = f"human-message:{source_message}"
    elif decision_id:
        authorization = f"human-decision:{decision_id}"
    else:
        command = f"session-decision:{run_id}:{tool_call_id}"
        _check_start(service, session_id, arguments, decision_command=command)
        active = service.store.one("SELECT id,stage FROM research_loops WHERE session_id=:session AND status='active'",
                                   {"session": session_id})
        if active:
            if action == "continue_research":
                _active_loop_arguments(arguments, active)
            elif not service.store.one("SELECT id FROM research_commands WHERE id=:id", {"id": command}):
                raise ValueError("This Session already has an active Loop. During Step review, "
                                 "use the Spirit-Response handoff to continue or end that Loop.")
        question, choices = _start_question(service.store.require("research_sessions", session_id))
        decision = service.request_decision(session_id, question, choices,
            actor=actor, run_id=run_id, tool_call_id=tool_call_id, command_id=command)
        return {"status": "waiting_for_human", "decision": decision}
    command = f"research-control:{session_id}:{authorization}"
    request = {"action": action, "mode": arguments.get("mode"), "authorization": authorization}
    request.update(options)
    if "loop_max_steps" in arguments:
        request["loop_max_steps"] = arguments["loop_max_steps"]
    with service.store.transaction(session_id, command_id=command,
            owners=[("command", f"{command}:resume"), ("command", f"{command}:start"),
                    ("command", f"{command}:retry")]):
        try:
            saved = service.store.replay(command, "session_action", request)
            if not saved and (decision or decision_id):
                if decision:
                    other = f"human-decision:{decision['id']}"
                else:
                    from aros_research.goal_access import human_source
                    source_message = human_source(service, session_id, {"decision_id": decision_id})
                    other = f"human-message:{source_message}"
                saved = service.store.replay(f"research-control:{session_id}:{other}", "session_action",
                                             {**request, "authorization": other})
        except CommandConflict as exc:
            _check_start(service, session_id, arguments)
            raise ValueError(
                "This human instruction was already used for a different operation or different Loop settings. "
                "The accepted action stands and no additional action was taken. "
                "Use the original arguments to retrieve its receipt.") from exc
        if saved:
            return _loop_result(service, tool_call_id, saved)
        _check_start(service, session_id, arguments)
        service.lifecycle.ensure_active("session", session_id)
        current = service.store.require("research_sessions", session_id)
        if current["cancelled"]:
            raise ValueError("Cancelled research requires an explicit new Agent Loop through the human control interface")
        if not message:
            decision = service.store.require("research_decisions", decision_id)
        require_loop_instruction(service, current, message=message, decision=decision)
        active = service.store.one("SELECT id,stage FROM research_loops WHERE session_id=:session AND status='active'", {"session": session_id})
        if action == "continue_research" and active:
            _active_loop_arguments(arguments, active)
        if current["paused"]:
            from aros_research.storage.sql import json_text
            # A question can predate a pause. Order the human reply itself against the pause.
            after_pause = service.store.one(f"""SELECT seq FROM research_events
                WHERE session_id=:session AND kind='message'
                  AND seq>COALESCE((SELECT MAX(seq) FROM research_events
                      WHERE session_id=:session AND kind='pause'),0)
                  AND {json_text(service.db.dialect, 'data', 'message_id')}=:source LIMIT 1""",
                {"session": session_id, "source": source_message})
            if not after_pause:
                raise ValueError("A newer human pause supersedes this earlier instruction")
            if action == "continue_research" and active:
                service.resume(session_id, command_id=f"{command}:resume", include_snapshot=False)
        if action == "start_loop" or not active:
            limits = {"max_steps": arguments["loop_max_steps"]} if "loop_max_steps" in arguments else {}
            state = service.start_loop(session_id, mode=arguments.get("mode"), command_id=f"{command}:start",
                                        caller_run_id=run_id, **options,
                                        include_snapshot=False, **limits)
            loop_id = state["current_loop"]
        else:
            loop_id = active["id"]
            unfinished = service.store.one("""SELECT id FROM research_steps
                WHERE loop_id=:loop AND status='needs_attention' LIMIT 1""", {"loop": loop_id})
            from .boundary import needs_attention
            if unfinished or needs_attention(service, session_id):
                service.retry_step(session_id, command_id=f"{command}:retry", include_snapshot=False)
        result = {"status": "recorded", "loop_id": loop_id, "authorization": authorization,
                  "stage": service.store.require("research_loops", loop_id)["stage"],
                  "message": "Agent Loop scheduled."}
        if actor == "SessionSpirit" and (action == "start_loop" or not active):
            result["instruction"] = "Return your final response now so Core can begin. Leave research execution to Core."
        service.store.remember(command, "session_action", request, result)
        from aros_research.loop_work import check
        check(service, session_id)
    return _loop_result(service, tool_call_id, result)


def _loop_result(service, tool_call_id, saved):
    loop = service.store.require("research_loops", saved["loop_id"])
    visible = {key: saved[key] for key in ("status", "stage", "message", "instruction") if key in saved}
    visible["loop"] = loop["ordinal"]
    return {"status": "completed", "result": tool_result(tool_call_id, visible)}
