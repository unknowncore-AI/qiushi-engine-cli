"""Select original dialogue not yet represented by published working memory."""

from aros_research.human_identity import attributed
from aros_research.outputs import published_ref
from aros_research.spirit.communication import MAIN_ACTORS
from aros_research.workspace_layout import tool_location


def goal_editor(session, source):
    """Keep the human instruction and the Main's full revision separately addressable."""
    if not source["source_message_id"] and session.get("inherited_context"):
        inherited = session["inherited_context"]
        goals = inherited.get("goal_versions")
        if goals and isinstance(goals[-1], dict):
            edit = goals[-1]
            # The earlier fork format stored the parent's revision at the checkpoint.
            if (edit.get("fork_revision") == session["goal_revision"] or
                    ("fork_revision" not in edit and session["goal_revision"] == 2
                     and inherited.get("origin", {}).get("step_id") and edit.get("revision")
                     and edit["revision"] == inherited.get("checkpoint", {}).get("goal_revision")
                     and edit.get("goal") == session["goal"] != session["original_goal"])):
                return {**source, **{key: edit[key] for key in ("actor", "source_actor") if key in edit}}
    if source["actor"] == "human" and source["source_message_id"]:
        latest = next((m for m in reversed(session["conversation"]) if m["kind"] == "goal_revision"), None)
        if (latest and latest["actor"] in MAIN_ACTORS
                and latest["source_message_id"] == source["source_message_id"]
                and latest["content"] == [{"type": "text", "text": session["goal"]}]):
            return {**source, "actor": latest["actor"], "source_actor": "human", "revision_message_id": latest["id"]}
    return source


def authored_goal_revision(session, conversation):
    source = session.get("goal_source") or {}
    if source.get("actor") not in MAIN_ACTORS:
        return None
    current = source.get("revision_message_id") or source.get("source_message_id")
    return next((row for row in conversation if row["id"] == current
                 and row["actor"] == source["actor"] and row["kind"] == "goal_revision"
                 and row["content"] == [{"type": "text", "text": session["goal"]}]), None)


def superseded_goal(row, session):
    if row.get("kind") != "goal_revision" or row["actor"] not in MAIN_ACTORS:
        return False
    source = session.get("goal_source") or {}
    current = source.get("revision_message_id") or source.get("source_message_id")
    return (row["id"] != current and bool(row.get("source_run_id") or row.get("source_message_id"))
            and len(row["content"]) == 1 and row["content"][0].get("type") == "text" and not row.get("sources"))


def retrieval_input(conversation):
    """Supplement the current goal with the latest human input, never a superseded goal."""
    row = next((item for item in reversed(conversation)
                if item["actor"] == "human" and item["kind"] != "mode_revision"), None)
    if not row or row["kind"] == "goal_revision":
        return ""
    # The first block of the opening message is the goal. Later blocks carry material references.
    blocks = row["content"][1:] if row["kind"] == "original_goal" else row["content"]
    parts = [block["text"] for block in blocks if block.get("text")]
    # Rendered answers include labels and free text. Labels alone may be ambiguous.
    prompt = row.get("in_reply_to") or {}
    selections = prompt.get("selected_options") or {}
    for question in prompt.get("questions", []):
        chosen = set(selections.get(question["id"], []))
        for option in question["options"]:
            if isinstance(option, dict) and option.get("value", option["label"]) in chosen:
                if option.get("value") and option["value"] != option["label"]:
                    parts.append(option["value"])
                if option.get("description"):
                    parts.append(option["description"])
    return "\n".join(parts)


def is_conversation_input(session, actor, row):
    return row.get("recipient") in (None, actor) and not superseded_goal(row, session)


def select_conversation(session, actor, published=None):
    rows = [attributed(row) for row in session["conversation"]
            if is_conversation_input(session, actor, row)]
    latest = next((row["id"] for row in reversed(rows) if row["actor"] == "human"), None)
    pending = set(session.get("pending_human_message_ids", []))
    through = (published.get("source_cut") or {}).get("through_message", 0) if published else 0
    # A published narrative covers earlier dialogue, not its reply/control state.
    # Keep the latest addressed human words verbatim even when already covered.
    return [row for row in rows if row["id"] == latest or row["id"] in pending or not through
            or row.get("seq", through + 1) > through]


def delivered_files(session, actor, conversation, history, source, *, readable=False):
    selected = {row["id"] for row in conversation}
    retained = {item["step_id"]: item["ordinal"] for item in history.checkpoint["retained"]}
    publications = [row for row in session["conversation"]
                    if row["actor"] in MAIN_ACTORS and row.get("recipient") in (None, actor)
                    and row["kind"] in ("communication", "decision_request", "response", "branch_result")
                    and (row["id"] in selected or row.get("step_id") in retained)]
    if source and publications:
        publications = source(publications)
    result = []
    for row in publications:
        files = (row.get("outputs") or {}).get("files")
        if not files:
            continue
        entry = {"actor": row["actor"]}
        if row.get("step_id") in retained:
            entry["step"] = retained[row["step_id"]]
        if row.get("active_number"):
            entry["active_number"] = row["active_number"]
        for file in files:
            if file["mode"] == "current":
                entry.setdefault("current", []).append(tool_location(file["path"]))
                continue
            if readable and (ref := published_ref(row, file)):
                entry.setdefault("ref", ref)
                entry.setdefault("published", []).append([file["artifact_index"], file["path"]])
                continue
            entry.setdefault("snapshot", []).append(file["path"])
            if file.get("snapshot_id") and file.get("snapshot_path"):
                entry["snapshot_id"] = file["snapshot_id"]
                entry.setdefault("snapshot_paths", []).append(file["snapshot_path"])
        result.append(entry)
    return result
