"""Original shared human inputs alongside, not inside, authored Meta-Trace."""
from copy import deepcopy
import json

from aros_research.core.decisions import answered_question
from aros_research.history import step_event_bounds
from aros_research.human_identity import message_author
from aros_research.storage.sql import json_text


FIELDS = ("id", "session_id", "actor", "recipient", "kind", "created_at", "human_user_id", "content", "sources",
          "in_reply_to")
CAPTURE_COMMAND = "history-human-inputs-v2:"


def upgrade_capture(research, session_id):
    """Replay old capture cursors once; immutable sources/jobs stay untouched."""
    command = CAPTURE_COMMAND + session_id
    request = {"session_id": session_id, "source_format": "history-human-inputs.v2"}
    if research.store.replay(command, "upgrade_history_capture", request) is not None:
        return
    with research.store.transaction(session_id, command_id=command):
        if research.store.replay(command, "upgrade_history_capture", request) is not None:
            return
        research.db.execute("DELETE FROM research_history_cursors WHERE session_id=:session", {"session": session_id})
        research.db.execute("DELETE FROM research_inherited_history_cursors WHERE session_id=:session", {"session": session_id})
        research.store.remember(command, "upgrade_history_capture", request, {"scheduled": True})


def attach(research, session_id, steps, *, inherited=None):
    """Attach each broadcast input to its first following committed Step.

    This is a Session chronology, not proof that the Step's model received or
    adopted the input. Forks use their frozen conversation, never today's parent
    messages. A legacy import without modern boundaries keeps its archive.
    """
    result = deepcopy(steps)
    groups = {}
    for step in result:
        source_session = step.get("source", {}).get("session_id", session_id)
        groups.setdefault(source_session, {})[step["id"]] = step
    for source_session, selected in groups.items():
        frozen = (inherited or {}).get("input_events", {}).get(source_session)
        bounds = ([row for row in frozen["steps"] if row["id"] in selected] if frozen is not None
                  else step_event_bounds(research, source_session, selected))
        if not bounds:
            continue
        message_id = json_text(research.db.dialect, "e.data", "message_id")
        interval = {"session": source_session, "after": bounds[0]["after_event"], "through": bounds[-1]["through_event"]}
        if inherited is None:
            rows = research.store.all(f"""SELECT m.id,m.session_id,m.actor,m.recipient,m.kind,m.created_at,
                m.human_user_id,m.content,m.sources,e.seq AS event_seq
                FROM research_events e JOIN research_messages m ON m.id={message_id} AND m.session_id=e.session_id
                WHERE e.session_id=:session AND e.kind='message' AND m.actor='human' AND m.recipient IS NULL
                AND e.seq>:after AND e.seq<=:through ORDER BY e.seq""", interval)
            rows = [{**row, "content": json.loads(row["content"])} for row in rows]
        else:
            event_seqs = frozen["messages"] if frozen is not None else {
                row["id"]: row["seq"] for row in research.store.all(f"""SELECT {message_id} AS id,e.seq
                    FROM research_events e WHERE e.session_id=:session AND e.kind='message'
                    AND e.seq>:after AND e.seq<=:through ORDER BY e.seq""", interval)}
            rows = [{**row, "event_seq": event_seqs[row["id"]]} for row in inherited.get("conversation", [])
                    if row.get("actor") == "human" and row.get("recipient") is None
                    and row.get("id") in event_seqs
                    and interval["after"] < event_seqs[row["id"]] <= interval["through"]
                    and row.get("session_id", row.get("source_session_id", inherited["origin"]["session_id"])) == source_session]
            rows.sort(key=lambda row: row["event_seq"])
        rows = [row for row in rows if message_author(row) == "human"]
        for row in rows:
            if frozen is None and "in_reply_to" not in row:
                question = answered_question(research, source_session, row, row["event_seq"])
                if question is not None:
                    row["in_reply_to"] = question
            if isinstance(row.get("sources"), str):
                row["sources"] = json.loads(row["sources"])
        for bound in bounds:
            inputs = [{**{key: deepcopy(row[key]) for key in FIELDS
                          if key in row and (key != "sources" or row[key])}, "session_id": source_session}
                      for row in rows if bound["after_event"] < row["event_seq"] <= bound["through_event"]]
            selected[bound["id"]]["human_inputs"] = inputs
            selected[bound["id"]]["human_inputs_cut"] = {
                "session_id": source_session, "after_event": bound["after_event"], "through_event": bound["through_event"]}
    return result
