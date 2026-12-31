from . import trace_views
from .views import read_snapshot
from .support_parent import memory_run


SECTIONS = ("main", "initial", "discussion", "support", "memory", "knowledge", "scaling")
TASK_SECTIONS = {"Knowledge": "knowledge", "TTCS": "scaling"}
TERMINAL = {"completed", "failed", "cancelled"}


def locations(rows):
    by_id = {row["id"]: row for row in rows}
    saved = {}
    result = {}
    for row in rows:
        current, initial = row, True
        path, visited, location = [], set(), {}
        while current and current["id"] not in visited:
            key = current["id"], initial
            if key in saved:
                location = saved[key]
                break
            path.append(key)
            visited.add(current["id"])
            step = current.get("step_id") or current.get("after_step_id")
            if step:
                location = {"step": step}
                break
            if current["kind"] == "spirit" and current.get("purpose") == "dialogue":
                initial = False
            if initial and current.get("purpose") == "initial_dialogue":
                location = {"initial": True}
                break
            current = by_id.get(current.get("parent_run_id"))
        for key in path:
            saved[key] = location
        result[row["id"]] = location
    return result


def run_locations(service, session_id, run_ids):
    """Resolve the same owners for a reply page and a newly admitted trace."""
    ids = list(dict.fromkeys(run_ids))
    result = {}
    for start in range(0, len(ids), 500):
        batch = ids[start:start + 500]
        places = locations(trace_views.directory(service, session_id, lineage=batch))
        result.update((run, places[run]) for run in batch if run in places)
    return result


def support_section(row):
    if row.get("owner_ref") or memory_run(row):
        return "memory"
    if row["kind"] == "auxiliary":
        return TASK_SECTIONS.get(row["actor"].split("/")[0])
    return None


def sections(row, location):
    result = []
    support = support_section(row)
    if support:
        result.append(support)
    if location.get("initial"):
        result.append("initial")
    elif not location.get("step"):
        result.append("support" if row["kind"] == "auxiliary" else "discussion")
    if row["kind"] != "auxiliary" and not support and location:
        result.append("main")
    return result


def counts(rows):
    result = {"total": len(rows), "statuses": {}}
    for row in rows:
        status = row["status"]
        result["statuses"][status] = result["statuses"].get(status, 0) + 1
    return result


def summary(rows, steps):
    places = locations(rows)
    grouped = {section: [] for section in SECTIONS}
    loops = {step["id"]: step["loop_id"] for step in steps}
    by_loop = {}
    preparation = {}
    for row in rows:
        location = places[row["id"]]
        selected = sections(row, location)
        for section in selected:
            grouped[section].append(row)
        loop = loops.get(location.get("step"))
        if loop and "main" in selected:
            by_loop.setdefault(loop, []).append(row)
        if not steps and row["kind"] == "auxiliary":
            key = row["actor"], row["status"]
            preparation[key] = {"actor": row["actor"], "status": row["status"], "run_id": row["id"],
                                "count": preparation.get(key, {}).get("count", 0) + 1}
    return {"sections": {key: counts(value) for key, value in grouped.items()},
            "loops": {key: counts(value) for key, value in by_loop.items()},
            "preparation": list(preparation.values())}, places


def activity(service, session_id, rows, places):
    main = next((row["id"] for row in reversed(rows)
                 if row["kind"] in {"core", "spirit", "dialogue", "branch"}), None)
    selected = [row["id"] for row in rows
                if not row["consumed"] or row["status"] not in TERMINAL or row["id"] == main]
    return _details(service, session_id, selected, places)


def _details(service, session_id, ids, places):
    # Retain first-reference order for parents and bound the number of
    # parameters when many background tasks are still active.
    result = []
    for start in range(0, len(ids), 500):
        batch = ids[start:start + 500]
        rows = trace_views.runs(service, session_id, run_ids=batch, include_usage=False, include_delegations=False)
        by_id = {row["id"]: row for row in rows}
        result.extend({**by_id[run], "location": places[run]} for run in batch)
    return result


def _window(service, session_id, section, before, after, around, limit):
    """Count scalar rows and fetch the requested range before resolving ancestry."""
    where = "session_id=:session"
    values = {"session": session_id}
    if section:
        actor = next(actor for actor, name in TASK_SECTIONS.items() if name == section)
        where += " AND kind='auxiliary' AND (actor=:actor OR substr(actor,1,:size)=:prefix)"
        values.update(actor=actor, size=len(actor) + 1, prefix=actor + "/")
    cursor = before or after or around
    rank = "0"
    boundary = ""
    if cursor is not None:
        anchor = service.store.one(f"SELECT created_at FROM research_runs WHERE {where} AND id=:cursor",
                                   {**values, "cursor": cursor})
        if anchor is None:
            raise ValueError("The selected Run is not in this history section")
        values.update(stamp=anchor["created_at"], cursor=cursor)
        rank = "SUM(CASE WHEN (created_at,id)<(:stamp,:cursor) THEN 1 ELSE 0 END)"
        comparison = ">" if after else "<" if before else "<="
        boundary = f" AND (created_at,id){comparison}(:stamp,:cursor)"
    groups = service.store.all(f"""SELECT status,COUNT(*) AS n,{rank} AS earlier
        FROM research_runs WHERE {where} GROUP BY status""", values)
    statuses = {row["status"]: row["n"] for row in groups}
    total = sum(statuses.values())
    order = "ASC" if after else "DESC"
    selected = service.store.all(f"""SELECT id,parent_run_id FROM research_runs WHERE {where}{boundary}
        ORDER BY created_at {order},id {order} LIMIT :limit""", {**values, "limit": limit})
    if not after:
        selected.reverse()
    position = sum(row["earlier"] for row in groups) if cursor is not None else total
    start = position + 1 if after else position + int(bool(around)) - len(selected)
    return selected, start, {"statuses": statuses, "total": total}


def page(service, session_id, *, section=None, step_id=None, loop_id=None, run_id=None,
         before=None, after=None, around=None, limit=10):
    if section is not None and section not in SECTIONS:
        raise ValueError("Unknown research Run section")
    if limit < 1 or limit > 100:
        raise ValueError("Run page size must be between 1 and 100")
    if sum(value is not None for value in (before, after, around)) > 1:
        raise ValueError("Select one Run page cursor")
    with read_snapshot(service.db):
        if not service.store.one("SELECT id FROM research_sessions WHERE id=:id", {"id": session_id}):
            raise KeyError(session_id)
        if (section is None or section in TASK_SECTIONS.values()) and step_id is None and loop_id is None and run_id is None:
            selected, start, statistics = _window(service, session_id, section, before, after, around, limit)
            places = locations(trace_views.directory(service, session_id, lineage=[row["id"] for row in selected]))
            return _page_details(service, session_id, selected, places, start, statistics)
        directory = trace_views.directory(service, session_id, step_id=step_id,
                                          lineage=[run_id] if run_id is not None else None)
        places = locations(directory)
        steps = service.store.history_rows({"id": "id"}, "research_steps WHERE session_id=:session AND loop_id=:loop",
                                           "ordinal", {"session": session_id, "loop": loop_id}) if loop_id else []
        loop_steps = {step["id"] for step in steps}
        matching = [row for row in directory
                    if (section is None or section in sections(row, places[row["id"]]))
                    and (step_id is None or places[row["id"]].get("step") == step_id)
                    and (loop_id is None or places[row["id"]].get("step") in loop_steps)
                    and (run_id is None or row["id"] == run_id)]
        cursor = before or after or around
        end = len(matching)
        if cursor is not None:
            position = next((i for i, row in enumerate(matching) if row["id"] == cursor), None)
            if position is None:
                raise ValueError("The selected Run is not in this history section")
            end = position if before else position + 1
        if after:
            start = end
            end = min(len(matching), start + limit)
        else:
            start = max(0, end - limit)
        return _page_details(service, session_id, matching[start:end], places, start, counts(matching))


def _page_details(service, session_id, selected, places, start, statistics):
    identifiers = {row["id"] for row in selected}
    parents = dict.fromkeys(row["parent_run_id"] for row in selected
                            if row["parent_run_id"] in places and row["parent_run_id"] not in identifiers)
    ancestors = _details(service, session_id, list(parents), places)
    items = trace_views.runs(service, session_id, run_ids=identifiers)
    for item in items:
        item["location"] = places[item["id"]]
    return {"items": items, "ancestors": ancestors, "statistics": statistics,
            "start": start, "has_before": start > 0, "has_after": start + len(selected) < statistics["total"],
            "first_id": selected[0]["id"] if selected else None,
            "last_id": selected[-1]["id"] if selected else None}


def step_runs(service, session_id, step_id):
    with read_snapshot(service.db):
        directory = trace_views.directory(service, session_id, step_id=step_id)
        places = locations(directory)
        selected = [row["id"] for row in directory if places[row["id"]].get("step") == step_id]
        return [{**row, "location": places[row["id"]]}
                for row in trace_views.runs(service, session_id, run_ids=selected)]
