"""Read-only, capacity-selected observations for the next research Step.

Meta-Trace coverage remains independent of native evidence. This projection
neither advances that coverage nor creates executable assistant/tool messages.
"""
from copy import deepcopy
from itertools import chain
import hashlib
import json
from urllib.parse import quote

from aros_research.human_identity import message_author
from aros_research.loop_compat import start_fields
from aros_research.spirit.observations import SCHEMA as OBSERVATIONS_SCHEMA, model_messages, project
from .compiler import actor_label
from .history_selection import history_step_is_complete
from .measurement import history_exceeds, history_size, measure
from .meta_trace import output_object, result_source, result_text
from .native_source import inherited_steps, iter_snapshots, reference, returned_branch_messages, returned_message


INTRO = (
    "Recent research events (historical evidence, not actions to execute). Each JSON line is a saved source or event. "
    "Events keep native order within a Run; separate Runs are grouped by creation, not a claimed global execution order. "
    "A tool request alone does not prove completion; retain result errors and qualifications. "
    "Call labels are local to each source. Results link to requests by tool_call_id; same_content_as reuses only the named result's text. "
    "Research-Relay rx_task is a future responsibility, not an observed result. Do not replay completed tools. "
    "{source_reader}"
    "Reference-only or unselected bodies remain in the source Run/events; use retained file/output references to read artifacts. "
    "Human conversation references point to the original messages included separately.\n"
)


def _json(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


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


def _goal_receipt(event, arguments):
    blocks = event["content"]
    if len(blocks) != 1 or blocks[0].get("type") != "text" or not isinstance(arguments.get("goal"), str):
        return None
    try:
        receipt = json.loads(blocks[0]["text"])
    except (ValueError, KeyError, TypeError):
        return None
    # Existing PostgreSQL receipts also include the storage rowid.
    fields = {"session_id", "revision", "goal", "source_message_id", "reason", "created_at", "rowid"}
    if (isinstance(receipt, dict) and receipt.keys() <= fields and receipt.get("goal") == arguments["goal"]
            and type(receipt.get("revision")) is int and "source_message_id" in receipt):
        return receipt["revision"]


def _run_events(run, snapshots, conversation, visible, *, seen=None, coverage=None, returned=None):
    from aros_research.spirit.native_coverage import message_digest

    prefix, emitted = None, set()
    events, calls = [], {}
    tracked = coverage is not None and coverage.tracks(run)
    captures, candidates_for_memory = {}, []

    def needed(message):
        mid = message["message_id"]
        if mid in emitted:
            # Cumulative captures repeat every earlier assistant request.
            # A different Run may still need the request for an inherited result.
            return any(call["tool_call_id"] not in calls for call in message.get("tool_calls", []))
        return mid not in prefix or message["role"] == "tool" or message.get("tool_calls")

    for origin, snapshot in snapshots:
        if prefix is None:
            # Only an inherited prefix can repeat another Run's observations.
            prefix = {message["message_id"] for message in run["spec"]["messages"]}
            if seen is not None:
                emitted = prefix.intersection(seen)
        if tracked and "snapshot_id" in origin and "spec" in snapshot:
            # A later capture can vouch for a message first seen here.
            # Keep its owner, never the cumulative prompt or conversation.
            spec = snapshot["spec"]
            captures[(origin["snapshot_id"], snapshot["revision"])] = {
                "domain": spec["domain"], "scope": spec["scope"]}
        spirit_message, spirit_result = _spirit_result(run, snapshot)
        candidates = enumerate(snapshot.get("messages", []))
        if run["kind"] == "branch":
            candidates = ((i, m) for i, m in candidates if m["message_id"] not in prefix
                          and (returned is None or m["message_id"] in returned["messages"]))
        originals = [(index, message) for index, message in candidates if needed(message)]
        projected = project({"run_id": run["id"], "revision": snapshot["revision"],
                             "messages": [message for _, message in originals]})["messages"]
        projected = {message["message_id"]: message for message in projected}
        for index, original in originals:
            message = projected.get(original["message_id"])
            if message is None or (returned and not returned_message(returned, snapshot, origin, message)):
                continue
            source = _ref(run, snapshot, message, index, origin)
            for call in message.get("tool_calls", []):
                calls.setdefault(call["tool_call_id"], {"request": call, "source": source})
            mid = message["message_id"]
            if mid in emitted or (mid in prefix and message["role"] != "tool" and not message.get("tool_calls")):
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
                    # The compiler already supplies the current actor's note.
                    # Retain the original lookup without replaying both actors' old notes.
                    request = call["request"]
                    args = request.get("arguments")
                    if (request.get("name") == "session" and isinstance(args, dict)
                            and args.get("action") in ("methods", "set_methods", "read_instructions", "revise_instructions")
                            and not event.get("is_error")):
                        args.pop("content", None)
                        event = _reference(event)
                    elif (request.get("name") == "session" and isinstance(args, dict)
                          and args.get("action") in ("revise_goal", "align_goal") and not event.get("is_error")):
                        revision = _goal_receipt(event, args)
                        if revision is not None:
                            # Only the projected call and its receipt share this copy.
                            # The current goal is separate and the original remains addressable.
                            del args["goal"]
                            request["goal_revision"] = revision
                            event = _reference(event)
                            event["goal_revision"] = revision
                else:
                    event["call_unavailable"] = True
            elif message["role"] == "assistant" and message.get("tool_calls"):
                event.update(kind="tool_request", tool_calls=message["tool_calls"],
                             content=message.get("content", []))
            elif message["role"] == "user":
                original = conversation.get(mid) or conversation.get(mid.removesuffix(":" + run["id"]))
                if original and message_author(original) == "human":
                    if original["id"] not in visible:
                        continue
                    event.update(kind="human_input", conversation_message_id=original["id"])
                else:
                    event.update(kind="input_observation", content=message.get("content", []))
                    if (original and original.get("kind") == "goal_revision" and len(event["content"]) == 2
                            and event["content"][1:] == original["content"]):
                        event = _reference(event)
                        event["conversation_message_id"] = original["id"]
            elif mid == spirit_message and spirit_result:
                event.update(kind="spirit_response", content=[{"type": "text", "text": _json(spirit_result)}])
            else:
                # Final Meta-Trace and human-facing replies have their own
                # context projections. Assistant prose is not execution proof.
                continue
            emitted.add(mid)
            if tracked and event["kind"] != "human_input":
                candidates_for_memory.append((len(events), (mid, message_digest(message))))
            events.append(event)
    if candidates_for_memory:
        represented = coverage.lookup(run, captures)
        for index, key in candidates_for_memory:
            if key in represented:
                events[index] = _reference(events[index], arguments=False)
                events[index]["represented_by"] = represented[key]
    if seen is not None:
        seen.update(emitted)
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


CURRENT_INPUT = """r.control_data, CASE WHEN NOT EXISTS (
    SELECT 1 FROM research_native_snapshots n
    WHERE n.run_id=r.id AND n.revision=r.revision AND n.session_id=r.session_id
) THEN r.snapshot END AS snapshot"""

# A responsive branch can return after its parent has finished. Read that
# branch's observations from the original Run unless the parent got them.
STEP_RUNS = """SELECT r.id,r.actor,r.kind,r.step_id,r.revision,r.status,{payload},
        b.receipt_message_id,r.parent_run_id<>b.source_run_id AS corrected
    FROM research_runs r LEFT JOIN research_branches b ON r.kind='branch'
        AND b.run_id=r.id AND b.session_id=r.session_id AND b.status='merged'
    WHERE r.session_id=:session AND r.step_id=:step AND (
        r.kind IN ('core','spirit') OR (b.receipt_message_id IS NOT NULL AND EXISTS (
            SELECT 1 FROM research_outbox o JOIN research_runs parent ON parent.id=o.run_id
            WHERE o.command_id='branch-result:' || b.id AND o.run_id=b.source_run_id
                AND parent.step_id=r.step_id AND parent.status IN ('completed','failed','cancelled')
                AND o.state IN ('pending','retained'))))
    ORDER BY r.created_at,b.id IS NOT NULL,r.id"""


def _step_runs(service, rows, seen, excluded, session, session_id):
    inherited = (session.get("inherited_context") or {}) if session_id != session["id"] else None
    for run in rows:
        if run["id"] in excluded or run["receipt_message_id"] in seen:
            continue
        if run["kind"] == "branch" and (inherited is not None or run["corrected"]):
            # A syntax correction keeps earlier observations in the new prefix.
            # Use their original Runs and omit that prefix in the final Run.
            sources = returned_branch_messages(service, inherited, session_id, run["step_id"], run["id"], session["scope"])
            for ident, returned in sources.items():
                if ident not in excluded and (ident != run["id"] or inherited is not None):
                    yield dict(run, id=ident, revision=returned["revision"], snapshot=None), returned
            if inherited is not None:
                continue
        yield run, None


def _frozen_snapshots(run, snapshots):
    # The initial messages belong to the Run and survive context replacement.
    # Its header must describe the last allowed capture, never the live parent.
    last = None
    for origin, snapshot in snapshots:
        run["spec"] = snapshot["spec"]
        last = snapshot
        yield origin, snapshot
    if last is not None:
        run.update(revision=last["revision"], status=last["status"])


def _current_snapshots(service, session_id, run):
    from aros_research.core.run_identity import same_owner

    # The Harness keeps the original input in spec even when the working
    # context changes. Only its message IDs are needed alongside the owner.
    snapshots = iter_snapshots(service, run, session_id)
    first = next(snapshots, None)
    snapshot = first[1] if first else {}
    native = snapshot.get("spec") or {}
    owner = json.loads(run.pop("control_data")).get("spec") or {}
    if (snapshot.get("revision") == run["revision"] and native.get("run_id") == run["id"]
            and native.get("messages") and owner.get("working_directory")
            and all(spec.get("scope") and spec.get("domain") for spec in (native, owner))
            and same_owner(native, owner)):
        run["spec"] = {**owner, "messages": native["messages"]}
    else:
        row = service.store.one("SELECT spec FROM research_runs WHERE id=:id AND session_id=:session",
                                {"id": run["id"], "session": session_id})
        if row is None:
            raise KeyError(run["id"])
        run["spec"] = json.loads(row["spec"])
    return chain((first,), snapshots) if first else ()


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
    conversation = {row["id"]: row for row in inherited.get("conversation", []) + session["conversation"]}
    from aros_research.spirit.native_coverage import NativeCoverage
    coverage = NativeCoverage(service, session["id"], session.get("spirit_memory"))
    selected = {"step": 0, "dialogue": 0}
    for _, _, session_id, step, through, dialogue in sources:
        kind = "step" if step else "dialogue"
        if recent_limit is not None and selected[kind] >= recent_limit:
            continue
        selected[kind] += 1
        payload = CURRENT_INPUT if through is None else "NULL AS snapshot"
        if dialogue:
            run = service.store.one(f"""SELECT r.id,r.actor,r.kind,r.step_id,r.revision,r.status,{payload}
                FROM research_runs r WHERE r.session_id=:session AND r.id=:run""",
                {"session": session_id, "run": dialogue["id"]})
            if run is None:
                raise KeyError(dialogue["id"])
            snapshots = _current_snapshots(service, session_id, run)
            events = _run_events(run, snapshots, conversation,
                                 visible_conversation_ids, coverage=coverage)
            yield {"kind": "dialogue_source", "session_id": session_id,
                   "run_id": run["id"], "runs": [_run_source(run)], "events_available": len(events)}, events
            continue
        source = {"kind": "step_source", "session_id": session_id, "step_id": step["id"],
                  "ordinal": step["ordinal"], "role": step["role"], "phase": step["phase"],
                  "step_ref": f"/v1/research/sessions/{quote(session_id, safe='')}/steps/{quote(step['id'], safe='')}",
                  "runs": []}
        events, seen = [], set()
        rows = service.store.all(STEP_RUNS.format(payload=payload),
            {"session": session_id, "step": step["id"]})
        for run, returned in _step_runs(service, rows, seen, excluded_run_ids, session, session_id):
            if through is None and not returned:
                snapshots = _current_snapshots(service, session_id, run)
            else:
                cuts = iter_snapshots(service, run, session_id, through=through, returned=returned)
                snapshots = _frozen_snapshots(run, cuts)
            additions = _run_events(run, snapshots, conversation, visible_conversation_ids, seen=seen,
                                    returned=returned, coverage=coverage if session_id == session["id"] else None)
            events.extend(additions)
            if "spec" in run and (not returned or additions):
                source["runs"].append(_run_source(run))
        source["events_available"] = len(events)
        yield source, events


def _reference(event, *, arguments=True):
    # The saved projection includes body size. Transient candidates never expose it.
    result = _without_body(event, arguments=arguments)
    if "body_bytes" not in result:
        result["body_bytes"] = len(_json(event).encode("utf-8"))
    return result


def _without_body(event, *, arguments=True):
    result = {key: deepcopy(value) for key, value in event.items()
              if key not in {"content", "call", "tool_calls", "selection"}}
    result["selection"] = "reference_only"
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
        event = _without_body(event)
        yield event
    if "arguments" in event.get("call", {}).get("request", {}) or any(
            "arguments" in item for item in event.get("tool_calls", [])):
        yield _without_body(event, arguments=False)


def _model_header(header):
    view = {key: deepcopy(header[key]) for key in ("kind", "ordinal", "role", "phase", "events_available") if key in header}
    view["runs"] = [{key: run[key] for key in ("actor", "kind", "working_directory") if key in run}
                    for run in header.get("runs", [])]
    for run in view["runs"]:
        if "actor" in run:
            run["actor"] = actor_label(run["actor"])
    return view


def _visible_conversation(session, messages):
    # A publication can be outside this actor's selected conversation.
    visible = {m["message_id"]: m["content"] for m in messages if m["role"] == "user"}
    publications, humans = {}, {}
    for row in session.get("conversation", []):
        if row["id"] not in visible:
            continue
        # Only a verbatim body following its conversation header can replace
        # the same message in a saved session.read page.
        if (row.get("actor") == "human" and row.get("content")
                and visible[row["id"]][1:] == row["content"]):
            humans[row["id"]] = row
        if row.get("kind") != "communication" or not row.get("active_number"):
            continue
        key = (row.get("source_run_id"), row.get("source_message_id"), row.get("source_tool_call_id"))
        if all(key):
            publications[key] = (str(row["active_number"]), visible[row["id"]])
    return publications, humans


def _session_read_view(view, session, humans):
    # An old read can predate a goal change. Match by revision or original
    # message identity, never by wording alone.
    blocks = view.get("content", [])
    if view.get("is_error") or len(blocks) != 1 or blocks[0].get("type") != "text":
        return
    try:
        result = json.loads(blocks[0]["text"])
    except (ValueError, KeyError, TypeError):
        return
    if not isinstance(result, dict) or not isinstance(result.get("human_messages"), list):
        return
    current = (result.get("goal_revision") == session["goal_revision"]
               and result.get("goal") == session["goal"])
    if current:
        del result["goal"]
        result["goal_reference"] = "current goal above"
    changed = current
    for row in result["human_messages"]:
        if not isinstance(row, dict):
            continue
        if current and row.get("goal_reference") == "goal":
            row["goal_reference"] = result["goal_reference"]
            continue
        if (current and row.get("kind") == "original_goal"
                and row.get("content") == [{"type": "text", "text": session["goal"]}]):
            row.pop("content")
            row["goal_reference"] = result["goal_reference"]
            continue
        mid = row.get("id")
        original = humans.get(mid) if isinstance(mid, str) else None
        if original and all(row.get(k) == original.get(k) for k in
                            ("seq", "kind", "human_user_id", "recipient", "content")):
            if (row.get("kind") == "original_goal" and result.get("goal_revision") == 1
                    and session["goal_revision"] > 1
                    and row["content"] == [{"type": "text", "text": result.get("goal")}]):
                del result["goal"]
                result["goal_reference"] = "original goal in Session conversation"
            del row["content"]
            row["content_reference"] = "Session conversation"
            changed = True
    if changed:
        view["content"] = [{**blocks[0], "text": _json(result)}]


def _branch_body(text, run):
    try:
        body = json.loads(text.partition("\n")[2])
    except ValueError:
        return None
    if (isinstance(body, dict) and body.get("schema") == OBSERVATIONS_SCHEMA
            and body.get("run_id") == run and body.get("status") == "completed"
            and isinstance(body.get("messages"), list) and not any(
                m.get("is_error") or m.get("selection") == "reference_only" for m in body["messages"])):
        return body


def _sibling_receipts(header, events, branches):
    """Link a quoted sibling result only after both inputs reached the same Main."""
    if len(branches) < 2:
        return {}
    mains = {r["run_id"] for r in header["runs"] if r.get("kind") in ("core", "spirit")}
    received, shortened = {}, {}
    for index, event in enumerate(events):
        if event["kind"] != "input_observation" or event["selection"] != "complete":
            continue
        ref = event["source"]["read_ref"]
        parent, mid = ref["run_id"], ref["message_id"]
        run = branches.get((header["session_id"], mid))
        blocks = event.get("content", [])
        if not run or parent not in mains or not blocks:
            continue
        text = blocks[0].get("text", "")
        received[parent, mid] = (ref, run, text)
        if len(received) == 1 or ":" + run not in text or not (receipt := _branch_body(text, run)):
            continue
        changed = False
        for item in receipt["messages"]:
            key = item["message_id"]
            if item["role"] != "user" or not key.endswith(":" + run) or len(item["content"]) < 2:
                continue
            sibling = received.get((parent, key.removesuffix(":" + run)))
            if sibling is None or sibling[1] == run:
                continue
            ref, owner, original = sibling
            quotation = item["content"][1]
            label, _, body = quotation.get("text", "").partition("\n")
            link = _json({"source": {"read_ref": ref}})
            if len(body) <= len(link) or not (prior := _branch_body(original, owner)):
                continue
            # A sibling can have received a different projection of the same operation.
            refs = [reference({**prior, "message_id": m["message_id"]}) for m in prior["messages"]]
            if body == _json({"messages": model_messages(prior, read_refs=refs)}):
                quotation["text"] = label + "\n" + link
                changed = True
        if changed:
            shortened[index] = [{**blocks[0], "text": text.partition("\n")[0] + "\n" + _json(receipt)}, *blocks[1:]]
    return shortened


def _model_event(event, call_ids, publications, humans, session):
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
            if (result.get("name") == "active" and isinstance(arguments, dict)
                    and arguments.get("mode") == "communication" and arguments.get("message")):
                publication = publications.get((key[0], origin.get("message_id"), key[1]))
                if publication and {"type": "text", "text": arguments["message"]} in publication[1]:
                    result["arguments"] = {k: v for k, v in arguments.items() if k != "message"}
                    result["published_message_id"] = publication[0]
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
        request = call(saved["request"], saved["source"])
        view["call"] = {"source": source(saved["source"]), "request": request}
        args = request.get("arguments")
        if (session and request.get("name") == "session" and isinstance(args, dict)
                and args.get("action") == "read"):
            _session_read_view(view, session, humans)
    return view


def _matching_results(event, pending):
    """Only a complete, identical request can replace its copies in later results."""
    if event["selection"] != "complete":
        return
    for item in event.get("tool_calls", []):
        if "arguments" not in item:
            continue
        key = (event["source"].get("run_id"), item["tool_call_id"])
        for position, saved, view, size in pending.get(key, ()):
            if saved["source"] == event["source"] and saved["request"] == item:
                yield position, view, size


def _result_text_key(view, run_id):
    # Compare only the exact projected text. Never share an error, media,
    # a partial selection or a result from another Run or tool.
    if (view["kind"] != "tool_result" or view["selection"] != "complete"
            or view.get("is_error") or not run_id or not view.get("call")):
        return None
    blocks = view.get("content", [])
    if len(blocks) == 1 and blocks[0].keys() == {"type", "text"} and blocks[0]["type"] == "text":
        return run_id, view["call"]["request"]["name"], blocks[0]["text"]


def select_events(session, messages, history, source, *, actor):
    """Select observations within working input space; keep originals expandable."""
    from aros_research.source_tools import available as can_expand, name, read_call
    tools = session["tools"]
    reader = name(tools)
    instruction = ""
    if any(tool["name"] == reader for tool in tools):
        instruction = f"Expand a source.read_ref with {read_call(tools)} and follow next_offset. "
    intro = INTRO.format(source_reader=instruction)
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
        char_limit = max(0, char_limit - history.checkpoint["required_chars"])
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

    used, chars = wrapper + wire_size(reserved), len(reserved)
    selected = []

    def price(text, released_tokens=0, released_chars=0):
        # A character cut can reject a large payload without tokenizing it.
        if char_limit is not None and chars + len(text) - released_chars > char_limit:
            return None
        # wire_size discounts the two enclosing JSON quotes.
        if available is not None and history_exceeds(text, available - used + released_tokens + 2):
            return None
        size = wire_size(text)
        if available is None or used + size - released_tokens <= available:
            return size

    if price("") is not None:
        publications, humans = _visible_conversation(session, messages)
        branches = {(row["session_id"], row["id"]): row["source_run_id"]
                    for row in chain(session.get("conversation", []), inherited.get("conversation", []))
                    if row.get("kind") == "branch_result" and row.get("source_run_id")
                    and row.get("session_id") and not row.get("recipient")} if can_expand(tools) else {}
        inherited_view = history.payload.get("inherited_context") or {}
        visible = ({m["message_id"] for m in messages}
                   | {m["id"] for m in inherited_view.get("conversation", [])})
        options = {"recent_limit": policy["recent_full_steps"]} if dialogue_count and limit is None else {}
        iterator = iter(source(visible_conversation_ids=visible, **options))
        while len(selected) < count + dialogue_count:
            if limit is None and not dialogue_count and len(selected) >= policy["recent_full_steps"]:
                break
            header, events = next(iterator, (None, None))
            if header is None:
                break
            local = session if header.get("session_id") == session["id"] else None
            heading = _json(_model_header(header)) + "\n"
            size = price(heading)
            if size is None:
                break
            used += size
            chars += len(heading)
            chosen, rendered, pending = [], [], {}
            call_ids = {}
            for event in events:
                for call in [*event.get("tool_calls", []), event,
                             (event.get("call") or {}).get("request", {})]:
                    if "tool_call_id" in call:
                        key = (event["source"].get("run_id"), call["tool_call_id"])
                        call_ids.setdefault(key, f"call-{len(call_ids) + 1}")
            # Selection is newest first. Only an already admitted, fully
            # printed result in this group can serve as a text reference.
            printed = {}
            receipts = _sibling_receipts(header, events, branches)
            for index in range(len(events) - 1, -1, -1):
                for event in _candidates(events[index]):
                    if index in receipts and event["selection"] == "complete":
                        event = {**event, "content": receipts[index]}
                    view = _model_event(event, call_ids, publications, humans, local)
                    key = _result_text_key(view, event["source"].get("run_id"))
                    if key in printed and printed[key] != view["tool_call_id"]:
                        view["same_content_as"] = printed[key]
                        del view["content"]
                    # A selected result carries its request until the original
                    # request fits. Price the replacement together, or the
                    # duplicated arguments can crowd out the request itself.
                    replacements = {}
                    released_tokens = released_chars = 0
                    for pos, result, old_size in _matching_results(event, pending):
                        if pos in replacements:
                            continue
                        reduced = _json({k: v for k, v in result.items() if k != "call"}) + "\n"
                        replacements[pos] = reduced
                        released_tokens += old_size - wire_size(reduced)
                        released_chars += len(rendered[pos]) - len(reduced)
                    text = _json(view) + "\n"
                    size = price(text, released_tokens, released_chars)
                    if size is not None:
                        if key is not None and "content" in view:
                            printed[key] = view["tool_call_id"]
                        for pos, reduced in replacements.items():
                            rendered[pos] = reduced
                        for item in event.get("tool_calls", []):
                            pending.pop((event["source"].get("run_id"), item["tool_call_id"]), None)
                        if saved := event.get("call"):
                            call_key = (saved["source"].get("run_id"), saved["request"]["tool_call_id"])
                            pending.setdefault(call_key, []).append((len(rendered), saved, view, size))
                        used += size - released_tokens
                        chars += len(text) - released_chars
                        chosen.append((index, event))
                        rendered.append(text)
                        break
            selected.append(heading + "".join(reversed(rendered)))
            bucket = "dialogues" if header["kind"] == "dialogue_source" else "steps"
            checkpoint[bucket].append({"source": header, "selected": [
                {"source": event["source"], "kind": event["kind"], "selection": event["selection"],
                 **({"represented_by": event["represented_by"]} if "represented_by" in event else {}),
                 "projection_sha256": hashlib.sha256(_json(events[index]).encode("utf-8")).hexdigest()}
                for index, event in reversed(chosen)],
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
