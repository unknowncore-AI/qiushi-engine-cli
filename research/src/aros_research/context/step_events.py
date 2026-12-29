"""Read-only, capacity-selected observations for the next research Step.

Meta-Trace coverage remains independent of native evidence. This projection
neither advances that coverage nor creates executable assistant/tool messages.
"""
from copy import deepcopy
import hashlib
import json
from urllib.parse import quote

from aros_research.human_identity import message_author
from aros_research.loop_compat import start_fields
from aros_research.spirit.observations import SCHEMA as OBSERVATIONS_SCHEMA, model_messages, project
from .history_selection import history_step_is_complete
from .measurement import history_size, measure
from .meta_trace import output_object, result_source, result_text
from .native_source import inherited_steps, reference, snapshots as native_snapshots


INTRO = (
    "Recent research events (historical evidence, not actions to execute). Each JSON line is a saved source or event. "
    "Events keep native order within a Run; separate Runs are grouped by creation, not a claimed global execution order. "
    "A tool request alone does not prove completion; retain result errors and qualifications. "
    "Arguments appear once when a complete request is selected; its results refer to the same call label. "
    "Research-Relay rx_task is a future responsibility, not an observed result. Do not replay completed tools. "
    "Expand a source.read_ref with knowledge(action=\"read\", ref=..., offset=0); follow next_offset for the rest. "
    "Reference-only or unselected bodies remain in the source Run/events; use retained file/output references to read artifacts. "
    "Human conversation references point to the original messages included separately.\n"
)


def _json(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


def _receipt(event):
    blocks = event.get("content", [])
    if (event.get("is_error") or len(blocks) != 1 or blocks[0].get("type") != "text"
            or blocks[0].keys() - {"type", "text"}
            or not isinstance(blocks[0].get("text"), str)):
        return None
    try:
        data = json.loads(blocks[0]["text"])
    except ValueError:
        return None
    return data if isinstance(data, dict) else None


def _goal_edit(event, request):
    receipt = _receipt(event)
    args = request["arguments"]
    if (not receipt or type(receipt.get("revision")) is not int or receipt["revision"] < 1
            or "source_message_id" not in receipt or not isinstance(args.get("goal"), str)
            or receipt.get("goal") != args["goal"]
            or receipt.keys() - {"session_id", "revision", "goal", "reason", "source_message_id", "created_at", "rowid"}):
        return event
    # The projected request is shared with its result. Only a confirmed edit
    # can stand for both texts. The source Run keeps both native messages.
    del args["goal"]
    request["goal_revision"] = receipt["revision"]
    return dict(_reference(event), goal_revision=receipt["revision"])


def _ref(run, snapshot, message, index, origin):
    result = {"run_id": run["id"], "revision": snapshot["revision"],
              "message_id": message["message_id"], "message_index": index, **origin}
    result["read_ref"] = reference(result)
    return result


def _spirit_result(run, snapshot):
    if run["kind"] != "spirit" or snapshot.get("status") != "completed":
        return None, None
    source = result_source(run["id"], snapshot)
    if not source["source_message_id"]:
        return None, None
    try:
        record = output_object(result_text(snapshot))
    except ValueError:
        return None, None
    if run.get("step_id"):
        from aros_research.spirit.boundary import handoff_response
        record = handoff_response(record)
    if record.get("Method") != "Spirit-Response":
        return None, None
    # Routing is already applied. Keep guidance here and the full record at its source.
    content = {key: value for key, value in record.items()
               if key not in {"Method", "message", "published_message_id", "handoff", "task"}
               and value not in (None, "", [], {})}
    return source["source_message_id"], content


def _run_events(run, snapshots, conversation, visible, *, seen=None, coverage=None):
    prefix = {message["message_id"] for message in run["spec"]["messages"]}
    human = {key: row for row in conversation if message_author(row) == "human"
             for key in (row["id"], f"{row['id']}:{run['id']}")}
    seen = set() if seen is None else seen
    events, calls = [], {}
    for origin, snapshot in snapshots:
        spirit_message, spirit_result = _spirit_result(run, snapshot)
        originals = [(index, message) for index, message in enumerate(snapshot.get("messages", []))
                     if message.get("tool_calls") or (message["message_id"] not in seen
                         and (message["message_id"] not in prefix or message["role"] == "tool"))]
        projected = project({"run_id": run["id"], "revision": snapshot["revision"],
                             "messages": [message for _, message in originals]})["messages"]
        projected = {message["message_id"]: message for message in projected}
        for index, original in originals:
            message = projected.get(original["message_id"])
            if message is None:
                continue
            source = _ref(run, snapshot, message, index, origin)
            for call in message.get("tool_calls", []):
                calls.setdefault(call["tool_call_id"], {"request": call, "source": source})
            mid = message["message_id"]
            if mid in seen or (mid in prefix and message["role"] != "tool" and not message.get("tool_calls")):
                continue
            event = {"source": source, "selection": "complete"}
            if mid in prefix:
                event["inherited_from_prefix"] = True
            if message["role"] == "tool":
                event.update(kind="tool_result", tool_call_id=message["tool_call_id"],
                             content=message.get("content", []))
                if "is_error" in message:
                    event["is_error"] = message["is_error"]
                call = calls.get(message["tool_call_id"])
                if call:
                    event["call"] = call
                    request = call["request"]
                    args = request.get("arguments")
                    if request.get("name") == "session" and not event.get("is_error") and isinstance(args, dict):
                        action = args.get("action")
                        if action in {"methods", "set_methods", "read_instructions", "revise_instructions"}:
                            # The next actor receives its own selected methods. Keep
                            # old versions and Spirit-only notes in the original.
                            args.pop("content", None)
                            event = _reference(event)
                        elif action in {"revise_goal", "align_goal"}:
                            event = _goal_edit(event, request)
                else:
                    event["call_unavailable"] = True
            elif message["role"] == "assistant" and message.get("tool_calls"):
                event.update(kind="tool_request", tool_calls=message["tool_calls"],
                             content=message.get("content", []))
            elif message["role"] == "user":
                original = human.get(mid)
                if original:
                    if original["id"] not in visible:
                        continue
                    event.update(kind="human_input", conversation_message_id=original["id"])
                else:
                    event.update(kind="input_observation", content=message.get("content", []))
            elif mid == spirit_message and spirit_result:
                event.update(kind="spirit_response", content=[{"type": "text", "text": _json(spirit_result)}])
            else:
                # Final Meta-Trace and human-facing replies have their own
                # context projections. Assistant prose is not execution proof.
                continue
            seen.add(mid)
            covered = coverage.match(run, message) if coverage is not None and event["kind"] != "human_input" else None
            if covered:
                event = _reference(event, arguments=False)
                event["represented_by"] = covered
            events.append(event)
    return events


def dialogue_runs(service, session_id, excluded_run_ids=()):
    """Select independent Spirit sources; these are not synthetic Core Steps."""
    from aros_research.storage.sql import json_text
    run_id = json_text(service.db.dialect, "e.data", "run_id")
    return [row for row in service.store.all(f"""SELECT r.id,MAX(e.seq) AS source_seq
        FROM research_runs r LEFT JOIN research_events e ON e.session_id=r.session_id
            AND e.kind='run_consumed' AND {run_id}=r.id
        WHERE r.session_id=:session AND r.kind='spirit' AND r.step_id IS NULL
            AND r.status='completed' AND r.consumed=1
        GROUP BY r.id ORDER BY MAX(e.seq) DESC,r.id""", {"session": session_id})
        if row["id"] not in excluded_run_ids]


def _run_source(run):
    ref = "/v1/runs/" + quote(run["id"], safe="")
    return {"run_id": run["id"], "actor": run["actor"], "kind": run["kind"],
            "status": run["status"], "revision": run["revision"],
            "run_ref": ref, "events_ref": ref + "/events",
            "working_directory": run["spec"].get("working_directory", ".")}


def _retained_branches(service, session_id):
    """Index only merged receipts which could have missed their terminal parent."""
    result = {}
    for row in service.store.all("""SELECT b.source_run_id,b.run_id,b.receipt_message_id
            FROM research_runs r JOIN research_branches b ON b.run_id=r.id AND b.session_id=r.session_id
            JOIN research_outbox o ON o.command_id='branch-result:' || b.id
                AND o.session_id=b.session_id AND o.run_id=b.source_run_id
            WHERE r.session_id=:session AND r.kind='branch' AND b.status='merged'
                AND b.receipt_message_id IS NOT NULL AND o.operation='input' AND o.state IN ('retained','pending')
            ORDER BY o.seq""", {"session": session_id}):
        result.setdefault(row["source_run_id"], []).append(row)
    return result


def read_steps(service, session, *, visible_conversation_ids, excluded_run_ids=(), recent_limit=None):
    """Yield newest first; load native payloads only as selection consumes Steps.

    Main snapshots include delivered branch/background observations. Private or
    unmerged auxiliary Runs are not promoted into research evidence here.
    Native captures and continuation source cuts supply observations absent from
    an organized tail, without copying them to another archive.
    """
    inherited = session.get("inherited_context") or {}
    steps = inherited_steps(service, inherited) + [
        (session["id"], step, None) for step in sorted(session["steps"], key=lambda row: row["ordinal"])
        if step["status"] == "committed"]
    from aros_research.core.service import TERMINAL
    from aros_research.storage.sql import json_text
    run_id = json_text(service.db.dialect, "e.data", "run_id")
    step_order = {row["step_id"]: row["source_seq"] for row in service.store.all(f"""SELECT r.step_id,MAX(e.seq) AS source_seq
        FROM research_events e JOIN research_runs r ON r.session_id=e.session_id AND r.id={run_id}
        WHERE e.session_id=:session AND e.kind='run_consumed' AND r.step_id IS NOT NULL
            AND r.kind IN ('core','spirit') GROUP BY r.step_id""", {"session": session["id"]})}
    sources = [(step_order.get(step["id"], 0) if owner == session["id"] else -1,
                position, owner, step, through, None) for position, (owner, step, through) in enumerate(steps)]
    sources.extend((item["source_seq"] or 0, 0, session["id"], None, None, item)
                   for item in session.get("context_dialogues", []))
    sources.sort(key=lambda item: item[:2], reverse=True)
    conversation = inherited.get("conversation", []) + session["conversation"]
    from aros_research.spirit.native_coverage import NativeCoverage
    coverage = NativeCoverage(service, session["id"], session.get("spirit_memory"))
    branches = _retained_branches(service, session["id"]) if sources else {}
    selected = {"step": 0, "dialogue": 0}
    for _, _, session_id, step, through, dialogue in sources:
        kind = "step" if step else "dialogue"
        if recent_limit is not None and selected[kind] >= recent_limit:
            continue
        selected[kind] += 1
        if dialogue:
            # Independent work retains its Run source, not a synthetic Step.
            source = {"kind": "dialogue_source", "session_id": session_id, "run_id": dialogue["id"], "runs": []}
            rows = [service.store.require("research_runs", dialogue["id"])]
        else:
            source = {"kind": "step_source", "session_id": session_id, "step_id": step["id"],
                      "ordinal": step["ordinal"], "role": step["role"], "phase": step["phase"],
                      "step_ref": f"/v1/research/sessions/{quote(session_id, safe='')}/steps/{quote(step['id'], safe='')}",
                      "runs": []}
            snapshot_column = "snapshot" if through is None else "NULL AS snapshot"
            rows = service.store.all(f"""SELECT id,actor,kind,step_id,spec,{snapshot_column},revision,status FROM research_runs
                WHERE session_id=:session AND step_id=:step AND kind IN ('core','spirit')
                ORDER BY created_at,id""", {"session": session_id, "step": step["id"]})
        events, seen = [], set()
        for row in rows:
            if row["id"] in excluded_run_ids:
                continue
            run = {**row, "spec": json.loads(row["spec"])}
            snapshots = native_snapshots(service, run, session_id, through=through)
            if through is not None:
                if not snapshots:
                    continue
                frozen = snapshots[-1][1]
                run.update(spec=frozen["spec"], revision=frozen["revision"], status=frozen["status"])
            source["runs"].append(_run_source(run))
            events.extend(_run_events(run, snapshots, conversation, visible_conversation_ids, seen=seen,
                                      coverage=coverage if session_id == session["id"] else None))
            if through is not None or run["status"] not in TERMINAL or run["id"] not in branches:
                continue
            # A lost delivery acknowledgement can leave a retained command
            # whose observation already occurs in the parent's original input.
            inputs = {m["message_id"] for _, snapshot in snapshots for m in snapshot.get("messages", [])
                      if m["role"] == "user"}
            for receipt in branches[run["id"]]:
                if receipt["receipt_message_id"] in inputs or receipt["run_id"] in excluded_run_ids:
                    continue
                child = service.store.require("research_runs", receipt["run_id"])
                child["spec"] = json.loads(child["spec"])
                prefix = {m["message_id"] for m in child["spec"]["messages"]}
                source["runs"].append(_run_source(child))
                events.extend(_run_events(child, native_snapshots(service, child, session_id),
                                          conversation, visible_conversation_ids, seen=prefix, coverage=coverage))
        source["events_available"] = len(events)
        yield source, events


def _reference(event, *, arguments=True):
    result = {key: deepcopy(value) for key, value in event.items()
              if key not in {"content", "call", "tool_calls", "selection"}}
    result["selection"] = "reference_only"
    if "body_bytes" not in result:
        result["body_bytes"] = len(_json(event).encode("utf-8"))
    if event.get("call"):
        call = event["call"]
        result["call"] = {"source": deepcopy(call["source"]),
                          "request": {key: value for key, value in call["request"].items()
                                      if arguments or key != "arguments"}}
    if event.get("tool_calls"):
        result["tool_calls"] = [{key: value for key, value in call.items() if arguments or key != "arguments"}
                                for call in event["tool_calls"]]
    return result


def _candidates(event):
    yield event
    if event["selection"] == "complete":
        event = _reference(event)
        yield event
    if "arguments" in event.get("call", {}).get("request", {}) or any(
            "arguments" in item for item in event.get("tool_calls", [])):
        yield _reference(event, arguments=False)


def _model_header(header):
    view = {key: deepcopy(header[key]) for key in ("kind", "ordinal", "role", "phase", "events_available") if key in header}
    view["runs"] = [{key: run[key] for key in ("actor", "kind", "working_directory") if key in run}
                    for run in header.get("runs", [])]
    return view


def _model_event(event, call_ids):
    view = dict(event)

    def source(value):
        return {key: value[key] for key in ("read_ref", "message_index") if key in value}

    def call(value, origin):
        result = dict(value)
        arguments = result.get("arguments")
        if (result.get("name") == "session" and isinstance(arguments, dict)
                and arguments.get("action") in ("start_loop", "start_cycle", "continue_research")):
            result["arguments"] = start_fields(arguments)
        if "tool_call_id" in result:
            key = (origin.get("run_id"), result["tool_call_id"])
            result["tool_call_id"] = call_ids[key]
        return result

    origin = event["source"]
    view["source"] = source(origin)
    view.pop("body_bytes", None)
    if "content" in view:
        message = {"message_id": "event", "role": "user", "content": view["content"]}
        observations = {"messages": [message]}
        if all(block.get("type") in ("text", "source_reference") for block in view["content"]):
            observations["schema"] = OBSERVATIONS_SCHEMA
        view["content"] = model_messages(observations, read_refs=[origin.get("read_ref", {})])[0]["content"]
    if "tool_call_id" in view:
        view["tool_call_id"] = call_ids[(origin.get("run_id"), event["tool_call_id"])]
    if "tool_calls" in view:
        view["tool_calls"] = [call(item, origin) for item in event["tool_calls"]]
    if "call" in view:
        saved = event["call"]
        view["call"] = {"source": source(saved["source"]), "request": call(saved["request"], saved["source"])}
    return view


def _repeated_arguments(event, requests):
    if event["selection"] == "complete":
        for item in event.get("tool_calls", []):
            if "arguments" in item:
                requests[(event["source"].get("run_id"), item["tool_call_id"])] = (event["source"], item)
    saved = event.get("call")
    if not saved or "arguments" not in saved["request"]:
        return False
    key = (saved["source"].get("run_id"), saved["request"]["tool_call_id"])
    return requests.get(key) == (saved["source"], saved["request"])


def _session_read(event, session, humans):
    request = event.get("call", {}).get("request", {})
    args = request.get("arguments")
    if request.get("name") != "session" or not isinstance(args, dict) or args.get("action") != "read":
        return event
    data = _receipt(event)
    if (not data or type(data.get("goal_revision")) is not int
            or data.get("session_id", session["id"]) != session["id"]
            or not isinstance(data.get("human_messages", []), list)):
        return event
    revision = data["goal_revision"]
    current = revision == session["goal_revision"] and data.get("goal") == session["goal"]
    if not current and not (0 < revision < session["goal_revision"]):
        return event
    original = None
    changed = False
    for entry in data.get("human_messages", []):
        if not isinstance(entry, dict) or not isinstance(entry.get("id"), str):
            continue
        row = humans.get(entry["id"])
        if (not row or not entry.get("content") or row["content"] != entry["content"]
                or any(entry[k] != row.get(k) for k in ("kind", "seq", "recipient", "human_user_id") if k in entry)):
            continue
        if row["kind"] == "original_goal":
            original = row["content"][0]
        del entry["content"]
        entry["content_reference"] = "Session conversation"
        changed = True
    if original and original == {"type": "text", "text": data.get("original_goal")}:
        del data["original_goal"]
        data["original_goal_reference"] = "Session conversation"
    if current:
        del data["goal"]
        data["goal_reference"] = "current Session goal"
    elif revision == 1 and original == {"type": "text", "text": data.get("goal")}:
        del data["goal"]
        data["goal_reference"] = "original goal in Session conversation"
    elif not changed:
        return event
    return {**event, "content": [{"type": "text", "text": _json(data)}]}


def select_events(session, messages, history, source, *, actor):
    """Select observations within working input space; keep originals expandable."""
    from aros_research.source_tools import available, name
    intro = (INTRO.replace('knowledge(action="read", ref=..., offset=0)', f'{name(session["tools"])}(ref=..., offset=0)')
             if available(session["tools"]) else INTRO)
    from aros_research.core.context_policy import initial_input_limit, input_limit
    model = session["model"]
    window = model.get("context_window")
    limit, reserve = input_limit(model, session.get("context_policy"))
    measurement = measure({"messages": messages, "tools": session["tools"]}, for_history=True)
    base = measurement["tokens"]
    initial, closing = initial_input_limit(model, session.get("context_policy"), actor=actor)
    # Required goals, memory and handoff are already in the base. Select old
    # native bodies only from the initial allocation, not the live work space.
    available = max(0, initial - base) if initial is not None else None
    policy = history.checkpoint["policy"]
    char_limit = policy["max_chars"]
    if char_limit is not None:
        char_limit = max(0, char_limit - len(history.render(tools=session["tools"])))
    checkpoint = {"schema": "research-step-events.v1", "context_window": window,
                  "output_reserve_tokens": reserve, "input_estimate": measurement["measure"],
                  "working_input_target": (session.get("context_policy") or {}).get("target_input_tokens"),
                  "native_tokens": measurement["native_tokens"],
                  "base_input_estimate": base, "available_estimate": available,
                  "unknown_capacity_recent_steps": policy["recent_full_steps"] if limit is None else None,
                  "steps": []}
    checkpoint.update(initial_input_target=initial, closing_input_target=closing)
    inherited = session.get("inherited_context") or {}
    count = (sum(step["status"] == "committed" for step in session["steps"])
             + sum(history_step_is_complete(step) for step in inherited.get("steps", [])))
    dialogue_count = len(session.get("context_dialogues", []))
    if dialogue_count:
        checkpoint["dialogues"] = []
        checkpoint["unknown_capacity_recent_dialogues"] = policy["recent_full_steps"] if limit is None else None
    footer = {"earlier_steps_not_selected": count}
    if dialogue_count:
        footer["dialogues_not_selected"] = dialogue_count
    reserved = intro + _json(footer) + "\n"
    # Include the transport's JSON string escaping and the extra message, not
    # just the unescaped reading text, when planning against native capacity.
    wrapper = history_size(_json({"message_id": "context-step-events", "role": "user",
                                  "content": [{"type": "text", "text": ""}]})) + 1
    def wire_size(text):
        return history_size(_json(text)) - 2

    def line(value):
        text = _json(value) + "\n"
        return text, wire_size(text)

    used, chars = wrapper + wire_size(reserved), len(reserved)
    selected = []

    def fits(text, size):
        return ((available is None or used + size <= available)
                and (char_limit is None or chars + len(text) <= char_limit))

    if fits("", wire_size("")):
        inherited_view = history.payload.get("inherited_context") or {}
        visible = {m["message_id"] for m in messages}
        humans = {row["id"]: row for row in session["conversation"]
                  if row["id"] in visible and message_author(row) == "human"}
        visible.update(m["id"] for m in inherited_view.get("conversation", []))
        options = {"recent_limit": policy["recent_full_steps"]} if dialogue_count and limit is None else {}
        iterator = iter(source(visible_conversation_ids=visible, **options))
        while len(selected) < count + dialogue_count:
            if limit is None and not dialogue_count and len(selected) >= policy["recent_full_steps"]:
                break
            header, events = next(iterator, (None, None))
            if header is None:
                break
            heading, size = line(_model_header(header))
            if not fits(heading, size):
                break
            used += size
            chars += len(heading)
            chosen = []
            call_ids = {}
            for event in events:
                for call in [*event.get("tool_calls", []), event,
                             (event.get("call") or {}).get("request", {})]:
                    if "tool_call_id" in call:
                        key = (event["source"].get("run_id"), call["tool_call_id"])
                        call_ids.setdefault(key, f"call-{len(call_ids) + 1}")
            for index in range(len(events) - 1, -1, -1):
                item = events[index]
                if header.get("session_id") == session["id"] and item.get("call"):
                    item = _session_read(item, session, humans)
                for event in _candidates(item):
                    view = _model_event(event, call_ids)
                    text, size = line(view)
                    if fits(text, size):
                        used += size
                        chars += len(text)
                        chosen.append((index, event, view, text, size))
                        break
            chosen.reverse()
            rendered, requests = [], {}
            for _, event, view, text, size in chosen:
                if _repeated_arguments(event, requests):
                    del view["call"]["request"]["arguments"]
                    reduced, new_size = line(view)
                    used += new_size - size
                    chars += len(reduced) - len(text)
                    text = reduced
                rendered.append(text)
            selected.append(heading + "".join(rendered))
            bucket = "dialogues" if header["kind"] == "dialogue_source" else "steps"
            checkpoint[bucket].append({"source": header, "selected": [
                {"source": event["source"], "kind": event["kind"], "selection": event["selection"],
                 **({"represented_by": event["represented_by"]} if "represented_by" in event else {}),
                 "projection_sha256": hashlib.sha256(_json(events[index]).encode("utf-8")).hexdigest()}
                for index, event, *_ in chosen],
                                         "omitted_events": len(events) - len(chosen)})
    checkpoint["steps"].reverse()
    checkpoint["earlier_steps_not_selected"] = count - len(checkpoint["steps"])
    footer["earlier_steps_not_selected"] = checkpoint["earlier_steps_not_selected"]
    if dialogue_count:
        checkpoint["dialogues"].reverse()
        checkpoint["dialogues_not_selected"] = dialogue_count - len(checkpoint["dialogues"])
        footer["dialogues_not_selected"] = checkpoint["dialogues_not_selected"]
    text = intro + "".join(reversed(selected)) + _json(footer) if selected else ""
    checkpoint["selected_estimate"] = wrapper + wire_size(text) if text else 0
    return text, checkpoint
