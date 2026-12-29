"""One same-source Tracer revision of a Progress result."""
from copy import deepcopy
import json

from aros_research.auxiliary_recovery import route
from aros_research.context.capacity import output_limit
from aros_research.context.compiler import text_message
from aros_research.context.measurement import measure
from aros_research.core.store import encode
from aros_research.observers import runs
from . import context, models


def previous_attempt(service, job):
    row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run",
                            {"run": job["run_id"]})
    revision = json.loads(row["checkpoint"]).get("summary_rewrite")
    if revision is None:
        return None, None
    original = service.store.one("SELECT snapshot FROM research_observer_runs WHERE run_id=:run",
                                 {"run": revision["source_run_id"]})
    return revision, json.loads(original["snapshot"])


def correction_token_error(budget, usage):
    limit = budget.get("max_total_tokens")
    if limit is None:
        return None
    used = usage.get("total_tokens")
    if any(type(count) is int and count >= limit for count in (used, usage.get("known_total_tokens"))):
        return "The Progress token allowance is exhausted."
    if usage.get("in_flight_attempt_ids"):
        return "Progress correction requires the usage of model requests still in flight."
    if type(used) is not int or usage.get("unknown_attempt_ids"):
        return "The remaining Progress token allowance is unknown because token usage was not fully reported."
    return None


def start_rewrite(service, job, request, invalid, *, output_error):
    """Return an error if the original publication cannot reserve one correction."""
    row = service.store.one("SELECT checkpoint,usage FROM research_observer_runs WHERE run_id=:run",
                            {"run": job["run_id"]})
    checkpoint = json.loads(row["checkpoint"])
    if checkpoint.get("summary_rewrite"):
        return {"message": "The Progress result already received one correction."}
    native = service.gateway.get(job["run_id"])
    usage = json.loads(row["usage"]) if row["usage"] else {}
    budget = deepcopy(native["spec"].get("budget", {}))
    if error := correction_token_error(budget, usage):
        return {"message": error}
    if budget.get("max_total_tokens") is not None:
        budget["max_total_tokens"] -= usage["total_tokens"]

    turns = budget.get("max_turns")
    if turns is not None and native["turn_count"] >= turns:
        return {"message": "The Progress model-turn allowance is exhausted."}
    if turns is not None:
        budget["max_turns"] = turns - native["turn_count"]

    names = {source["id"]: short for short, source in request["source_refs"].items()}
    targets = [{"source_id": names[target["source_id"]], "language": language,
                "correction": invalid[(target["step_id"], language)]}
               for target in request["step_explanations"] for language in target["languages"]
               if (target["step_id"], language) in invalid]
    instruction = (
        "Correct this Progress result using the frozen request and completed work above. "
        "Return the complete landscape and research-map update with the invalid references or structure corrected. "
        "Preserve the supported research meaning, intended relationships and valid fields; do not discard "
        "a relationship to make its invalid reference disappear. Use research_read(action=memory) to "
        "find or expand the saved threads when needed. These reads use the same frozen research; "
        "do not perform new research or repeat completed actions. Return step_explanations only for "
        "the listed targets; the other valid summaries are retained from the original result.\n"
        + encode({"error": output_error, "step_explanations": targets}))
    if output_error is None:
        instruction = (
            "Rewrite only the listed Step Summaries using the saved research above. Return only "
            "step_explanations; all other valid fields and summaries are retained. Explain the research "
            "question, work done, result and progress in complete sentences. Keep necessary context and conditions "
            "and the final selected follow-up with its prerequisites when useful. A visual is optional. Follow the attached "
            "one-page writing guidance and the corrections below. Do not perform new research.\n"
            + encode({"step_explanations": targets}))
    messages = [*deepcopy(native["messages"]), text_message("progress-output-correction", "user", instruction)]
    source_spec = deepcopy(native["spec"])
    source_spec.update(tools=[tool for tool in source_spec.get("tools", []) if tool["name"] == "research_read"],
                       external_tools=["research_read"], allowed_tools=["research_read"])
    model, fallbacks = route(native)
    choices = [models.for_run(choice) for choice in [model, *fallbacks]]
    remaining = budget.get("max_total_tokens")
    if remaining is not None:
        estimate = measure({"messages": messages, "tools": source_spec["tools"]})["tokens"]
        available = remaining - estimate
        if available <= 0:
            return {"code": "budget_input_too_large",
                    "message": f"The estimated Progress correction input needs {estimate} tokens. "
                               f"Only {remaining} remain for input and output."}
        choices = [runs.with_output_limit(choice, min(output_limit(choice) or available, available))
                   for choice in choices]
    model, *fallbacks = choices
    revision = {"source_run_id": job["run_id"],
                "targets": [{"step_id": key[0], "language": key[1]} for key in invalid]}
    revision["output_error"] = output_error
    with service.store.transaction(job["session_id"]):
        current = service.store.require("research_progress_jobs", job["id"])
        if current["state"] != "running" or current["run_id"] != job["run_id"]:
            return
        successor = runs.create(service, job["session_id"], role="progress", owner_id=job["id"],
            follow_session_control=context.automatic(request),
            messages=messages, source_spec=source_spec, model=model, fallback_models=fallbacks,
            budget=budget, checkpoint={"summary_rewrite": revision,
                "derived_message_ids": checkpoint.get("derived_message_ids", [])})
        service.db.execute("UPDATE research_progress_jobs SET run_id=:run,error=NULL WHERE id=:job",
                           {"run": successor, "job": job["id"]})
        service.store.event(job["session_id"], "progress_updated", {"job_id": job["id"], "run_id": successor})
