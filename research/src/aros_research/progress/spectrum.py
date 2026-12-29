"""Explicit Spectrum regeneration through the existing Progress observer."""
import json

from aros_research import spectrum_sources, step_explanations
from aros_research.core.store import encode
from aros_research.ttcs import NotReady
from . import context, models, sources
from .tools import RESEARCH_READ


def missing_pages(service, session_id, steps, *, manual=False):
    """Group failed pages by the job that still owns the source and language."""
    config = step_explanations.configuration(service, session_id)
    missing = {}
    for step in dict.fromkeys(steps):
        current = spectrum_sources.latest(service, session_id, step)
        if current is None:
            continue
        for language, page in spectrum_sources.page_states(service, current["version"]).items():
            if page["state"] != "failed" or not page["progress_job_id"]:
                continue
            if manual or (config["enabled"] and language in config["languages"]):
                missing.setdefault(page["progress_job_id"], {})[step, language] = current["version"]
    return missing


def retry_targets(request, missing):
    result = []
    for target in request.get("step_explanations", []):
        step = target["step_id"]
        languages = [lang for lang in target["languages"] if (step, lang) in missing]
        if languages:
            result.append({**target, "languages": languages, "source_version": missing[step, languages[0]]})
    return result


def repair(service, session_id, queued):
    attempted = [item for item in queued if item.get("attempted")]
    if not attempted:
        return None
    ownership = spectrum_sources.Ownership(service, session_id)
    steps = [location[0] for item in attempted if (location := ownership.locate(item))]
    pending = {item["id"] for item in attempted}
    for owner, missing in missing_pages(service, session_id, steps).items():
        job = service.store.require("research_progress_jobs", owner)
        request = json.loads(job["request"])
        if job["state"] != "published" and not request.get("explanations_only"):
            continue
        pages = [page for page in retry_targets(request, missing)
                 if pending.intersection(page.get("source_ids", [page["source_id"]]))]
        if pages:
            ids = {ident for page in pages for ident in page.get("source_ids", [page["source_id"]])}
            return {**job, "repair": {"session_id": session_id, "previous": None, "goal": request["goal"],
                "fresh": [item for item in request["fresh"] if item["id"] in ids],
                "step_explanations": pages, "explanations_only": True, "retry_of": owner}}


def _target(service, session_id, step_id, language, command_id, *, retry_wait=False):
    request = {"session_id": session_id, "step_id": step_id, "language": language}
    replay = service.store.replay(command_id, "spectrum.refresh", request)
    if replay is not None:
        return replay
    service.store.require("research_sessions", session_id)
    from aros_research.purge import ensure_not_purging
    ensure_not_purging(service, "session", session_id)
    if step_id is not None:
        step_explanations._step(service, session_id, step_id)
    source = spectrum_sources.latest(service, session_id, step_id)
    if source is None:
        raise NotReady("This Step has no saved explanation source yet")
    active = service.store.one("""SELECT id,progress_job_id FROM research_step_explanation_jobs
        WHERE session_id=:session AND source_version=:source AND language=:language AND state='running'
        ORDER BY created_at DESC,id DESC LIMIT 1""",
        {"session": session_id, "source": source["version"], "language": language})
    if active:
        if retry_wait and active["progress_job_id"]:
            job = service.store.one("""SELECT p.id,p.run_id,p.session_id,o.snapshot,o.checkpoint
                FROM research_progress_jobs p JOIN research_observer_runs o ON o.run_id=p.run_id
                WHERE p.id=:id AND p.state='running' AND o.status='waiting'""", {"id": active["progress_job_id"]})
            if job:
                # Valid sibling pages remain running until the correction is published.
                rewrite = json.loads(job["checkpoint"]).get("summary_rewrite")
                page = {"step_id": step_id, "language": language}
                outcome = json.loads(job["snapshot"])
                if (outcome.get("waiting_reason") in models.MODEL_WAITS
                        and (rewrite is None or page in rewrite["targets"])):
                    return {"job": job, "outcome": outcome, "receipt": ("spectrum.refresh", request, active["id"])}
        service.store.remember(command_id, "spectrum.refresh", request, active["id"])
        return active["id"]
    service.db.execute("""INSERT INTO research_progress_state(session_id)
        VALUES(:session) ON CONFLICT(session_id) DO NOTHING""", {"session": session_id})
    state = service.store.one("SELECT * FROM research_progress_state WHERE session_id=:session", {"session": session_id})
    if state["active_job_id"]:
        raise NotReady("Tracer is processing another update; retry when it finishes")
    return source, state


def _source_input(service, source, previews):
    sid, step_id = source["session_id"], source["step_id"]
    payload = json.loads(source["payload"])
    refs = payload.get("source_refs", [])
    if refs:
        fresh = sources.read_frozen(service, sid, refs, step=payload.get("step"), previews=previews)
    else:
        ref = {"step_id": step_id, "explanation_source": {"step_id": step_id, "source_version": source["version"]}}
        item = {"id": source["version"], "event_seq": source["source_event"],
                "kind": "step_explanation_source", "ref": ref, **context._excerpt(encode(payload), context.SOURCE_TOKENS)}
        fresh = [item]
    target = {"source_id": fresh[0]["id"], "source_ids": [item["id"] for item in fresh], "step_id": step_id,
              "ordinal": payload["step"]["ordinal"] if payload["step"] else 0, "evidence_refs": refs}
    goal = payload["goal"]
    request = {"session_id": sid, "goal": {"original": context._excerpt(payload["original_goal"], 3_000),
                "current": context._excerpt(goal["goal"], 3_000), "revision": goal["revision"]},
               "previous": None, "fresh": fresh}
    return request, target, payload.get("previous_source_version")


def _input(service, source, language, *, tools=(), trace_capacity=None):
    """Reuse the original observation cuts, not previous rewrites or the current Run."""
    previews = {}
    request, target, previous = _source_input(service, source, previews)
    observations = [(request, target)]
    while previous:
        ancestor = service.store.one(f"""SELECT * FROM research_step_explanation_sources
            WHERE session_id=:session AND {spectrum_sources.OWNER} AND version=:version""",
            {"session": source["session_id"], "step": source["step_id"], "version": previous})
        if ancestor is None:
            raise KeyError(previous)
        prior_request, prior_target, previous = _source_input(service, ancestor, previews)
        observations.append((prior_request, prior_target))
    fresh, refs = {}, {}
    for observation, observed_target in reversed(observations):
        fresh.update((item["id"], item) for item in observation["fresh"])
        refs.update((ref["id"], ref) for ref in observed_target.get("evidence_refs", []))
    request["fresh"] = [sources.queue_item(item) for item in fresh.values()]
    request["previous"] = None
    target["source_ids"] = list(fresh)
    if refs:
        target["evidence_refs"] = list(refs.values())
    target.pop("previous_texts", None)
    target.update(languages=[language], source_version=source["version"])
    request["step_explanations"] = [target]
    request["explanations_only"] = True
    request.pop("overview_only", None)
    request.pop("name_session", None)
    messages = context.rewrite_messages(request, tools, fresh, previews, trace_capacity=trace_capacity)
    return request, messages


def refresh(service, session_id, step_id, *, language="auto", command_id):
    """Keep each attempt and coalesce explicit requests for an in-flight result."""
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("A Step Summary refresh needs a command_id")
    language = step_explanations._language(language)
    step_id = None if step_id == "initial" else step_id
    with service.store.transaction(session_id, command_id=command_id):
        target = _target(service, session_id, step_id, language, command_id, retry_wait=True)
        if isinstance(target, str):
            return step_explanations.get(service, target)
    if isinstance(target, dict):
        models.recover(service, **target, command_id=command_id, start=False)
        operation, request, _ = target["receipt"]
        retry = service.store.replay(command_id, operation, request)
        if retry is None:
            raise NotReady("The Step Summary or its model selection changed; retry the refresh")
        return step_explanations.get(service, retry)
    source, state = target
    from aros_research.observers import runs
    native_tools = runs.read_tools(service)
    model, fallbacks, selection = models.select(service, session_id)
    request, messages = _input(service, source, language, tools=[*native_tools, RESEARCH_READ],
                               trace_capacity=models.trace_capacity(model, *fallbacks, selection=selection))
    with service.store.transaction(session_id, command_id=command_id):
        current = _target(service, session_id, step_id, language, command_id)
        if isinstance(current, str):
            return step_explanations.get(service, current)
        current_source, current_state = current
        if (current_source["version"] != source["version"] or current_state["revision"] != state["revision"]
                or models.configuration_key(service, session_id) != selection["configuration"]):
            raise NotReady("The saved source or Tracer model changed; retry the refresh")
        from .service import _start_job
        progress_id = _start_job(service, session_id, current_state, request, messages, model, fallbacks, selection,
                                 native_tools=native_tools,
                                 from_event=source["source_event"], through_event=source["source_event"])
        job = service.store.one("""SELECT id FROM research_step_explanation_jobs
            WHERE progress_job_id=:progress AND source_version=:source AND language=:language""",
            {"progress": progress_id, "source": source["version"], "language": language})
        service.store.remember(command_id, "spectrum.refresh",
            {"session_id": session_id, "step_id": step_id, "language": language}, job["id"])
        return step_explanations.get(service, job["id"])
