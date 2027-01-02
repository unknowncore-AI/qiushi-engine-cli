"""Small update inputs: prior landscape, original goal and fresh evidence."""
from __future__ import annotations

import json

from aros_research.context.compiler import text_message
from aros_research.context.measurement import history_exceeds, text_size
from aros_research.core.store import encode
from .document import system_prompt
from .references import model_view
from .explanations import select_targets
from .output import instructions as output_instructions
from .sources import EXPANDABLE, STEP_RECORDS, _clip, human_updates, support_excerpt

INPUT_TOKENS = 24_000
SOURCE_TOKENS = 8_000
RUN_TOKENS = 80_000
OUTPUT_TOKENS = 8_192
EXPLANATION_OUTPUT_TOKENS = 2_048
OVERVIEW_OUTPUT_TOKENS = 2_048
EXPLANATION_MEDIA_TYPE = "text/markdown"


def automatic(request):
    """Explicit overview and Step refreshes remain available during a pause."""
    return request.get("follow_session_control", False) or not (request.get("overview_only") or request.get("explanations_only"))


def _excerpt(text, budget, *, goal_id=None):
    def preview(length):
        return _clip(text, length, marker="…") if goal_id else text[:length]

    lower, upper = 0, len(text)
    if len(text) > 4 * budget and history_exceeds(text, budget):
        # Grow from the budget instead of encoding half a long attachment.
        upper = max(1, budget)
        while upper < len(text) and text_size(preview(upper)) <= budget:
            lower, upper = upper, min(2 * upper, len(text))
        upper -= 1
    elif text_size(text) <= budget:
        return {"text": text}
    while lower < upper:
        middle = (lower + upper + 1) // 2
        if text_size(preview(middle)) <= budget:
            lower = middle
        else:
            upper = middle - 1
    result = {"text": preview(lower), "excerpt": True, "source_characters": len(text)}
    if goal_id:
        result["read"] = {"action": "source", "source_id": goal_id}
    return result


def goal_view(original, goal):
    first = _excerpt(original, 3_000, goal_id="original_goal")
    # Compare the complete records. Two different goals can have identical ends.
    if goal["revision"] == 1 and goal["goal"] == original:
        current = {"same_as": "original_goal"} if first.get("excerpt") else first
    else:
        current = _excerpt(goal["goal"], 3_000, goal_id="current_goal")
    return {"original": first, "current": current, "revision": goal["revision"]}


def _evidence(item):
    if not item.get("parts"):
        return [{**{key: value for key, value in item.items() if key != "attempted"},
                 "queue_source_id": item["id"]}]
    result = []
    for part in item["parts"]:
        source = part["ref"]
        ref = {**part.get("request_ref", source)}
        if part.get("uri"):
            ref["uri"] = part["uri"]
        # Already queued observations keep their original identity on upgrade.
        ident = part.get("id") or f"native:{source['run_id']}:{source['revision']}:{source['message_id']}"
        result.append({"id": ident,
                       "event_seq": item["event_seq"], "kind": part["kind"], "text": part["text"],
                       "excerpt": True, "ref": ref, "queue_source_id": item["id"]})
    return result


def messages_for(request, *, prompt=None):
    """Render one frozen request with the current Tracer instructions."""
    request["step_explanation_media_type"] = EXPLANATION_MEDIA_TYPE
    wire, request["source_refs"] = model_view(request)
    targets = wire.get("step_explanations", [])
    limit = request.get("previous_text_chars")
    if limit == 0:
        for target in targets:
            target.pop("previous_texts", None)
    previous = [text for target in targets for text in target.get("previous_texts", [])]
    for text in previous:
        original = text["text"]
        value = original if limit is None else _clip(original, limit, marker="…")
        text.update(_excerpt(value, max(1, INPUT_TOKENS // (4 * len(previous)))))
        if value != original:
            text.update(excerpt=True, source_characters=len(original))
    goals = wire.pop("goal").copy()
    original = goals.pop("original")
    if isinstance(original, dict) and not original.get("excerpt") and original.get("text"):
        if goals.get("revision") == 1 and goals.get("current") == original:
            goals["current"] = {"same_as": "original_goal"}
        for saved, item in zip(request["fresh"], wire["fresh"]):
            ref = saved.get("ref", {})
            if (ref.get("kind", "research_message") == "research_message" and ref.get("field") == "original_goal"
                    and ref.get("session_id", request["session_id"]) == request["session_id"]
                    and not item.get("excerpt") and item.get("text") == original["text"]):
                del item["text"]
                item["text_ref"] = "original_goal"
    task = {"goal": goals,
            "step_explanations": [{key: target[key] for key in ("source_id", "ordinal", "languages")}
                                  for target in wire.get("step_explanations", [])]}
    selected_prompt = system_prompt(
        explanations_only=request.get("explanations_only", False),
        include_step_guidance=bool(request.get("step_explanations")),
    ) if prompt is None else prompt
    return [text_message("progress-system", "system", selected_prompt),
            text_message("progress-goal", "user", encode({"session_id": request["session_id"], "original_goal": original})),
            text_message("progress-task", "user", encode(task)),
            text_message("progress-update", "user", json.dumps(wire, ensure_ascii=False, separators=(",", ":"))),
            text_message("progress-output", "user", output_instructions(request))]


def derived_message_ids(messages):
    """Evidence can be organized; goals, output instructions and exact targets stay native."""
    return [message["message_id"] for message in messages if message["message_id"] == "progress-update"]


def retained_update(service, snapshot):
    """Protect the original human corrections when a progress page is reorganized."""
    update = next((message for message in snapshot["messages"] if message["message_id"] == "progress-update"), None)
    if not update:
        return None
    try:
        wire = json.loads(update["content"][0]["text"])
    except (KeyError, IndexError, TypeError, json.JSONDecodeError):
        return None
    session = snapshot["spec"]["domain"]["session_id"]
    if isinstance(wire, dict) and wire.get("session_id") == session and isinstance(wire.get("fresh"), list):
        inputs = human_updates(service, session, wire["fresh"], wire.get("sources") or ())
        if inputs:
            return text_message("progress-update", "user", encode({"fresh": inputs}))
    return None


def _trace_input(request, index, text, length, prompt):
    body = _clip(text, length)
    trial = request["fresh"].copy()
    part = {**trial[index], "text": body, "excerpt": length < len(text)}
    if part["excerpt"]:
        part["source_characters"] = len(text)
    else:
        part.pop("source_characters", None)
    trial[index] = part
    messages = messages_for({**request, "fresh": trial}, prompt=prompt)
    return part, messages, text_size(encode(messages))


def expand_traces(request, messages, tools, read, *, capacity=None):
    def priority(entry):
        item = entry[1]
        if item["kind"] != "human_message":
            return 0
        return -item["event_seq"] if request.get("explanations_only") else 1

    fresh = request["fresh"]
    selected = [(index, item) for index, item in enumerate(fresh)
                if item["kind"] in EXPANDABLE and item.get("excerpt") and item["text"]]
    for index, item in sorted(selected, key=priority):
        human = item["kind"] == "human_message"
        if human and item.get("ref", {}).get("field") == "original_goal":
            continue
        text = read(item)
        if not text or len(text) <= len(item["text"]):
            continue
        if capacity is None:
            capacity = INPUT_TOKENS - text_size(encode(list(tools)))
        lower = 0 if item.get("source_characters") else len(item["text"])
        upper = len(text)
        length = min(upper, 2 * max(1, len(item["text"])))
        while lower < upper:
            trial = _trace_input(request, index, text, length, messages[0]["content"][0]["text"])
            if trial[2] <= capacity and (not human or text_size(trial[0]["text"]) <= SOURCE_TOKENS):
                fresh[index], messages, size = trial
                if size == capacity:
                    return messages
                lower = length
            else:
                upper = length - 1
            length = min(upper, 2 * length) if upper == len(text) else (lower + upper + 1) // 2
    return messages


def _fit(upper, capacity, render, *, minimum=None):
    best = render(0) if minimum is None else minimum
    if best[-1] > capacity:
        raise ValueError("Progress source references exceed the remaining input capacity")
    lower = 0
    while lower < upper:
        middle = (lower + upper + 1) // 2
        trial = render(middle)
        if trial[-1] <= capacity:
            best, lower = trial, middle
        else:
            upper = middle - 1
    return best


def fit_retained(projections, snapshot, limit, measure):
    """Leave the Tracer its existing final-read allowance after context recovery."""
    from ..auxiliary_recovery import route
    from ..context.capacity import input_limit
    from ..continuation import CapacityUnknown
    from .sources import TEXT_LIMIT, human_excerpt

    spec = snapshot["spec"]
    target, _ = input_limit(route(snapshot)[0], spec.get("context_policy"))
    limit = min(limit, target)
    reserve = (spec.get("finalization") or {}).get("context_reserve_tokens", 0)
    measured = measure()
    if measured["tokens"] is None or measured["tokens"] < limit - reserve:
        return measured
    update = projections["progress-update"]["content"][0]
    fresh = json.loads(update["text"])["fresh"]
    fits = measured["tokens"] < limit
    if fits and not any(item.get("excerpt") for item in fresh):
        return measured

    def shorten(item, width):
        # A legacy raw event has no issued short ID for fetching an omitted passage.
        if "ref" in item or (not item.get("excerpt") and (fits or len(item["text"]) <= TEXT_LIMIT)):
            return item
        return human_excerpt(item, width)

    def render(width):
        update["text"] = encode({"fresh": [shorten(item, width) for item in fresh]})
        result = measure()
        return update["text"], result, result["tokens"]

    minimum = render(0)
    if minimum[-1] >= limit:
        raise CapacityUnknown("The retained corrections and their source references fill the input window")
    capacity = limit - reserve - 1 if minimum[-1] < limit - reserve else limit - 1
    longest = max(len(item["text"]) for item in fresh)
    update["text"], measurement, _ = _fit(longest, capacity, render, minimum=minimum)
    return measurement


def rewrite_messages(request, tools, originals, previews, *, trace_capacity=None):
    capacity = (INPUT_TOKENS if trace_capacity is None else trace_capacity) - text_size(encode(list(tools)))

    def read(item):
        return originals[item["id"]]["text"]

    def shorten(item, length):
        if len(item["text"]) <= length:
            return item
        parts = previews.get(item["id"])
        if not length:
            text = ""
        elif parts:
            text = support_excerpt(*parts, length)
        else:
            text = _clip(item["text"], length, marker="…")
        return {**item, "text": text, "excerpt": True}

    def bounded(item):
        text = item["text"]
        if len(text.encode("utf-8")) <= SOURCE_TOKENS or text_size(text) <= SOURCE_TOKENS:
            return item

        def trial(length):
            part = shorten(item, length)
            return part, text_size(part["text"])

        return _fit(len(text), SOURCE_TOKENS, trial)[0]

    items = [bounded(item) for item in request["fresh"]]
    request["fresh"] = items
    messages = messages_for(request)
    if text_size(encode(messages)) <= capacity:
        messages = expand_traces(request, messages, tools, read, capacity=capacity)
        if not any(item["kind"] == "human_message" and item.get("excerpt") for item in items):
            return messages

    prompt = messages[0]["content"][0]["text"]
    primary = {}

    def render(length):
        fresh = [primary.get(item["id"]) or shorten(item, length) for item in items]
        trial = messages_for({**request, "fresh": fresh}, prompt=prompt)
        return fresh, trial, text_size(encode(trial))

    human = (item for item in items if item["kind"] == "human_message"
             and item.get("ref", {}).get("field") != "original_goal")
    for item in sorted(human, key=lambda item: item["event_seq"], reverse=True):
        text = read(item)
        if len(text.encode("utf-8")) > SOURCE_TOKENS and text_size(text) > SOURCE_TOKENS:
            break
        primary[item["id"]] = {**item, "text": text, "excerpt": False}
        primary[item["id"]].pop("source_characters", None)
        if render(0)[2] > capacity:
            del primary[item["id"]]
            break

    base = {**request, "fresh": [primary.get(item["id"], item) if item["kind"] in EXPANDABLE else shorten(item, 0)
                                for item in items]}
    baseline = messages_for(base, prompt=prompt)
    if text_size(encode(baseline)) <= capacity:
        expand_traces(base, baseline, tools, read, capacity=capacity)
        primary = {item["id"]: item for item in base["fresh"] if item["kind"] in EXPANDABLE}

    request["fresh"], messages, _ = _fit(max(len(item["text"]) for item in items), capacity, render)
    return messages


def prepare(session, goal, previous, items, *, tools=(), name_session=False, step_explanations=(),
            overview_only=False, output_tokens=OUTPUT_TOKENS, read_record=None, trace_capacity=None):
    """Freeze the previous interpretation and leave unselected events pending.

    An oversized individual source is explicitly excerpted, not silently
    summarized. Its exact reference remains available to the read tools.
    """
    prompt = system_prompt(include_step_guidance=bool(step_explanations) and not overview_only)
    goals = goal_view(session["original_goal"], goal)
    brief = {"session_id": session["id"], "goal": goals, "previous": previous}
    if overview_only:
        brief["overview_only"] = True
    if name_session:
        brief["name_session"] = True
    tool_tokens = text_size(encode(list(tools)))
    targets = {ident: item for item in step_explanations
               for ident in item.get("source_ids", [item["source_id"]])}
    if any(target.get("previous_texts") for target in step_explanations):
        brief["previous_text_chars"] = 0
    explanation_limit = max(1, (output_tokens - OVERVIEW_OUTPUT_TOKENS) // EXPLANATION_OUTPUT_TOKENS)
    views = iter(("outline", "reference") if previous and not overview_only else ())

    def render(fresh, *, fit=None):
        selected = select_targets(step_explanations, fresh, limit=explanation_limit)
        request = {**brief, "fresh": fresh, "step_explanations": selected}
        messages = messages_for(request, prompt=prompt)
        size = text_size(encode(messages)) + tool_tokens
        while fit is not None and size > fit and (mode := next(views, None)):
            reduced = {**request, "previous_view": mode}
            trial = messages_for(reduced, prompt=prompt)
            trial_size = text_size(encode(trial)) + tool_tokens
            if trial_size < size:
                brief["previous_view"] = mode
                request, messages, size = reduced, trial, trial_size
        return request, messages, size

    # Size each Step from its original before deciding how many Steps to publish.
    # Keep the queue compact and leave the next complete record for the next batch.
    room = INPUT_TOKENS if trace_capacity is None else trace_capacity
    target_size = min(room, INPUT_TOKENS)
    request, messages, base = render([], fit=room - 256)
    if room - base < 256:
        raise ValueError(
            f"Progress needs an estimated {base} tokens before adding evidence "
            f"({tool_tokens} for tools). The {room} token limit must leave at least 256 for evidence."
        )
    consumed = 0
    originals = {}
    active_trace = None
    total = base
    for item in items:
        target = targets.get(item["id"])
        same_step = target is not None and target is active_trace
        if consumed and not same_step and target_size - total < 256:
            break
        group = _evidence(item)
        kind = item.get("kind")
        record = kind in STEP_RECORDS
        primary = kind in EXPANDABLE
        if not record:
            for part in group:
                part.update(_excerpt(part["text"], SOURCE_TOKENS))
        if primary and read_record and item.get("excerpt") and item.get("ref", {}).get("field") != "original_goal":
            text = read_record(item)
            originals[item["id"]] = text
            if text and (record or text_size(text) <= SOURCE_TOKENS):
                group[0].update(text=text, excerpt=False)
                group[0].pop("source_characters", None)
        capacity = room if record or same_step or base + 256 >= target_size else target_size
        fit = capacity if primary and (not consumed or same_step) else None
        candidate, rendered, total = render([*request["fresh"], *group], fit=fit)
        if target and not any(item["id"] in entry["queue_source_ids"] for entry in candidate["step_explanations"]):
            break
        if total > capacity and originals.get(item["id"]) and render(group)[2] > room:
            # A record too large even on its own keeps its reference. Expand it
            # into the remaining space after admitting the rest of its Step.
            group = _evidence(item)
            candidate, rendered, total = render([*request["fresh"], *group])
        if consumed and total > capacity:
            break
        if total > capacity:
            def clipped(length):
                return [{**part, "excerpt": True,
                         "text": _clip(part["text"], length, marker="…") if record else part["text"][:length],
                         "source_characters": part.get("source_characters", len(part["text"]))}
                        for part in group]

            candidate, rendered, total = _fit(max(len(part["text"]) for part in group), capacity,
                                              lambda length: render(clipped(length)))
        request, messages = candidate, rendered
        active_trace = target if primary or same_step else None
        consumed += 1
    if originals or read_record:
        def read(part):
            if part["kind"] == "human_message" and read_record and part["id"] not in originals:
                return read_record(part)
            return originals.get(part["id"])

        messages = expand_traces(request, messages, tools, read, capacity=room - tool_tokens)
    request.pop("previous_text_chars", None)
    previous_lengths = [len(row["text"]) for target in request["step_explanations"]
                        for row in target.get("previous_texts", []) if row["language"] in target["languages"]]
    if previous_lengths:
        def with_previous(length):
            trial = messages_for({**request, "previous_text_chars": length}, prompt=prompt)
            return length, trial, text_size(encode(trial)) + tool_tokens

        messages = messages_for(request, prompt=prompt)
        if text_size(encode(messages)) + tool_tokens > room:
            request["previous_text_chars"], messages, _ = _fit(max(previous_lengths), room, with_previous)
    return request, messages, consumed
