"""Short references for Main publications within one Session."""
from __future__ import annotations


_AUTHORS = ("SessionSpirit", "Agent1", "Agent2", "Agent3", "Agent4")
_PUBLISHED = f"""session_id=:session AND (kind='decision_request'
    OR (kind='communication' AND actor IN {_AUTHORS}))"""


def publication(row):
    return row["kind"] == "decision_request" or (row["kind"] == "communication" and row.get("actor") in _AUTHORS)


def numbers(service, session_id, message_ids):
    """Count the prefix in storage and number only the requested publication span."""
    ids = list(dict.fromkeys(message_ids))
    result = {}
    for start in range(0, len(ids), 500):
        params = {f"id{i}": mid for i, mid in enumerate(ids[start:start + 500])}
        selected = ",".join(f"(:{key})" for key in params)
        rows = service.db.execute(f"""WITH picked(id) AS (VALUES {selected}), span AS (
                SELECT MIN(m.seq) AS first_seq,MAX(m.seq) AS last_seq FROM picked
                JOIN research_messages m ON m.id=picked.id WHERE m.session_id=:session),
            numbered AS (
                SELECT id,ROW_NUMBER() OVER (ORDER BY seq) AS position FROM research_messages
                WHERE {_PUBLISHED} AND seq BETWEEN (SELECT first_seq FROM span) AND (SELECT last_seq FROM span))
            SELECT id,position+(SELECT COUNT(*) FROM research_messages
                WHERE {_PUBLISHED} AND seq<(SELECT first_seq FROM span)) AS number
            FROM numbered WHERE id IN (SELECT id FROM picked)""", {**params, "session": session_id})
        result.update((row[0], row[1]) for row in rows)
    return result


def short_ref(record):
    # Existing tool schemas use string identifiers.
    return str(record.get("active_number") or record["id"])


def message_id(service, sid, ref):
    if type(ref) is int:
        ref = str(ref)
    if not isinstance(ref, str) or not ref.isdecimal():
        return ref
    # Only canonical positive decimal references can match a stored ordinal.
    if not ref.isascii() or ref.startswith("0") or len(ref) > 19 or int(ref) >= 2**63:
        return None
    row = service.store.one(f"""SELECT id FROM research_messages WHERE {_PUBLISHED}
        ORDER BY seq LIMIT 1 OFFSET :offset""", {"session": sid, "offset": int(ref) - 1})
    return row["id"] if row else None
