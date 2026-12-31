"""Disposable Memory files projected from the published Progress owner."""
import json

from aros_research.core.store import encode


def markdown(landscape):
    parts = ["# Progress", landscape["summary"]]
    if landscape["focus"]:
        parts.extend(["## Current Focus", landscape["focus"]])
    for phase in landscape["phases"]:
        parts.extend(["## " + phase["title"], phase["summary"]])
        for item in phase["items"]:
            parts.append(f"- [{item['status']}] {item['text']}")
    if landscape["next"]:
        parts.extend(["## Next", "\n".join("- " + text for text in landscape["next"])])
    return "\n\n".join(parts) + "\n"


def render(service, progress_job_id, target_session_id, *, compact=True):
    # Read one published landscape. The historical jobs already own every
    # source, revision and graph. A delayed writer always sees the live head.
    current = service.store.one("""SELECT s.session_directory, head.landscape
        FROM research_progress_jobs job
        JOIN research_sessions s ON s.id=job.session_id
        JOIN research_progress_state p ON p.session_id=s.id
        JOIN research_progress_jobs head ON head.id=p.published_job_id AND head.session_id=s.id
        WHERE job.id=:id AND job.session_id=:session AND job.state='published'""",
        {"id": progress_job_id, "session": target_session_id})
    if not current:
        raise ValueError("Progress files require a published job from this Session")
    root = current["session_directory"]
    if not root:
        raise ValueError("Progress target has no declared Session directory")
    if not compact:
        job = service.store.require("research_progress_jobs", progress_job_id)
        yield f"{root}/memory/progress/revision-{job['base_revision'] + 1:06d}.json", encode({
            "revision": job["base_revision"] + 1, "through_event": job["through_event"],
            "run_id": job["run_id"], "updated_at": job["finished_at"], "landscape": json.loads(job["landscape"])})
    landscape = json.loads(current["landscape"])
    yield f"{root}/memory/Progress.md", markdown(landscape)
    if landscape.get("memory"):
        memory = landscape["memory"]
        parts = ["# Tracer", memory["overview"]]
        names = {item["id"]: item["title"] for item in memory["threads"]}
        for thread in memory["threads"]:
            parts.extend(["## " + thread["title"], thread["text"]])
            if thread["links"]:
                parts.append("\n".join(f"- {names.get(link['target'], link['target'])}: {link['relation']}"
                                       for link in thread["links"]))
        yield f"{root}/memory/Tracer.md", "\n\n".join(parts) + "\n"
        if not compact:
            yield f"{root}/memory/tracer/graph.json", encode(memory)
