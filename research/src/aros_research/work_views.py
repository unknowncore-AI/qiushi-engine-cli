"""Reply work from native cumulative boundaries, without loading Run histories."""
from __future__ import annotations

from urllib.error import URLError

from .client import HarnessError
from .trace_history import run_locations
from .views import read_snapshot


COUNTERS = ("known_input_tokens", "known_output_tokens", "known_total_tokens",
            "unknown_attempt_count", "in_flight_attempt_count")


def message_segment(run_id, work, current, previous):
    result = {"run_id": run_id, "source_message_id": current["message_id"],
              "previous_message_id": previous["message_id"] if previous else None,
              "as_of": work["as_of"],
              "started_at": previous["occurred_at"] if previous else work["started_at"],
              "finished_at": current["occurred_at"]}
    for key in (*COUNTERS, "active_ms", "elapsed_ms"):
        end = current.get(key)
        start = previous.get(key) if previous else 0
        if end is None or start is None:
            result[key] = None
        elif end < start:
            return None
        else:
            result[key] = end - start
    return result


def run_steps(service, session_id, run_ids):
    """Attach Step numbers only for owners from the requested Session."""
    with read_snapshot(service.db):
        places = run_locations(service, session_id, run_ids)
        ids = list(dict.fromkeys(place["step"] for place in places.values() if "step" in place))
        ordinals = {}
        for start in range(0, len(ids), 500):
            params = {f"step_{i}": step for i, step in enumerate(ids[start:start + 500])}
            selected = ",".join(":" + key for key in params)
            rows = service.db.execute(f"""SELECT id,ordinal FROM research_steps
                WHERE session_id=:session AND id IN ({selected})""", {**params, "session": session_id})
            ordinals.update((row[0], row[1]) for row in rows)
        result = {}
        for run, place in places.items():
            step = place.get("step")
            ordinal = 0 if place.get("initial") else ordinals.get(step)
            result[run] = {"step_id": step, "step_ordinal": ordinal} if ordinal is not None else None
        return result


def native_work(gateway, run_ids):
    read = getattr(gateway, "work_batch", None)
    if read is not None:
        try:
            return {row["run_id"]: row["work"] for row in read(run_ids)["items"]}
        except HarnessError as exc:
            if exc.status != 404:
                raise
    read = getattr(gateway, "usage_batch", None)
    return ({row["run_id"]: row["usage"].get("work") for row in read(run_ids)["items"]}
            if read is not None else {})


def messages(service, session_id, items, *, include_work=True):
    authored = [item for item in items if item["actor"] != "human"
                and item.get("source_run_id") and (not item.get("step_id")
                or (include_work and item.get("source_message_id")))]
    if not authored:
        return items
    locations = run_steps(service, session_id, [item["source_run_id"] for item in authored])
    for item in authored:
        if not item.get("step_id"):
            item["step_ordinal"] = (locations.get(item["source_run_id"]) or {}).get("step_ordinal")
    if not include_work:
        return items
    authored = [item for item in authored if item.get("source_message_id")]
    if not authored:
        return items
    run_ids = list(dict.fromkeys(item["source_run_id"] for item in authored))
    params = {f"run_{i}": run_id for i, run_id in enumerate(run_ids)}
    selected = ",".join(":" + key for key in params)
    params["session"] = session_id
    by_run = {run_id: None for run_id in run_ids if run_id in locations}

    # Publication predecessors are independent of page boundaries and search filters.
    # Fetch only identities, not prose, tool payloads or the native snapshot.
    params["last_seq"] = max(item["seq"] for item in authored)
    sources = service.store.all(f"""SELECT source_run_id,source_message_id,seq
        FROM research_messages WHERE session_id=:session
        AND source_run_id IN ({selected}) AND source_message_id IS NOT NULL
        AND actor!='human' AND seq<=:last_seq ORDER BY seq""", params)
    previous, last = {}, {}
    for source in sources:
        run_id, message_id = source["source_run_id"], source["source_message_id"]
        if (run_id, message_id) not in previous:
            previous[(run_id, message_id)] = last.get(run_id)
            last[run_id] = message_id

    if by_run:
        try:
            response = native_work(service.gateway, list(by_run))
        except HarnessError as exc:
            # Recorded conversations remain readable while the executor is unavailable.
            if exc.status not in {404, 502, 503, 504}:
                raise
        except (URLError, TimeoutError, ConnectionError):
            pass
        else:
            for run_id, work in response.items():
                if run_id in by_run:
                    by_run[run_id] = work

    boundaries = {run_id: {item["message_id"]: item for item in work.get("messages", [])}
                  for run_id, work in by_run.items() if work}
    for item in authored:
        run_id, message_id = item["source_run_id"], item["source_message_id"]
        native = boundaries.get(run_id, {})
        before = previous.get((run_id, message_id))
        item["work"] = None
        if message_id in native and (before is None or before in native):
            item["work"] = message_segment(run_id, by_run[run_id], native[message_id], native.get(before))
    return items
