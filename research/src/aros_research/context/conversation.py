"""Select original dialogue not yet represented by published working memory."""

from aros_research.human_identity import attributed
from aros_research.spirit.communication import MAIN_ACTORS
from aros_research.workspace_layout import tool_location


def goal_editor(session):
    """The source of an instruction and the editor of its wording can differ."""
    source = session["goal_source"]
    if session["goal_revision"] == 2 and not source.get("source_message_id"):
        # A fork creates the original goal and, if different, the selected revision.
        # A message ID from the parent cannot be a source in the child.
        inherited = session.get("inherited_context") or {}
        goals = inherited.get("goal_versions")
        if goals and inherited.get("origin", {}).get("step_id"):
            selected = goals[-1]
            if (selected.get("revision") == inherited.get("checkpoint", {}).get("goal_revision")
                    and selected.get("goal") == session["goal"] != session["original_goal"]):
                return {**source, **{key: selected[key] for key in ("actor", "source_actor") if key in selected}}
    if source.get("actor") == "human" and source.get("source_message_id") and session["goal_revision"] > 1:
        edit = next((m for m in reversed(session["conversation"]) if m["kind"] == "goal_revision"), None)
        if (edit and edit["actor"] in MAIN_ACTORS and edit["source_message_id"] == source["source_message_id"]
                and edit["content"] == [{"type": "text", "text": session["goal"]}]):
            return dict(source, actor=edit["actor"], revision_message_id=edit["id"], source_actor="human")
    return source


def authored_goal_revision(session, conversation):
    source = session.get("goal_source") or {}
    if source.get("actor") not in MAIN_ACTORS:
        return None
    current = source.get("revision_message_id") or source.get("source_message_id")
    return next((row for row in conversation if row["id"] == current
                 and row["actor"] == source["actor"] and row["kind"] == "goal_revision"
                 and row["content"] == [{"type": "text", "text": session["goal"]}]), None)


def select_conversation(session, actor, published=None):
    source = session.get("goal_source") or {}
    current = source.get("revision_message_id") or source.get("source_message_id")
    rows = []
    for row in session["conversation"]:
        if row.get("recipient") not in (None, actor):
            continue
        # A superseded, standalone Main rewrite remains in the Session archive.
        if (row["kind"] == "goal_revision" and row["actor"] in MAIN_ACTORS and row["id"] != current
                and (row.get("source_message_id") or row.get("source_run_id"))
                and not row.get("sources") and len(row["content"]) == 1 and row["content"][0].get("type") == "text"):
            continue
        rows.append(attributed(row))
    latest = next((row["id"] for row in reversed(rows) if row["actor"] == "human"), None)
    pending = set(session.get("pending_human_message_ids", []))
    through = (published.get("source_cut") or {}).get("through_message", 0) if published else 0
    # A published narrative covers earlier dialogue, not its reply/control state.
    # Keep the latest addressed human words verbatim even when already covered.
    return [row for row in rows if row["id"] == latest or row["id"] in pending or not through
            or row.get("seq", through + 1) > through]


def delivered_files(session, actor, conversation, retained, load_outputs):
    """A selected Step can still own files after its message text entered memory."""
    steps = {item["step_id"]: item["ordinal"] for item in retained}
    visible = {row["id"] for row in conversation}
    publications = [row for row in session["conversation"]
                    if row["actor"] in MAIN_ACTORS and row.get("recipient") in (None, actor)
                    and row["kind"] in {"communication", "decision_request", "response", "branch_result"}
                    and (row["id"] in visible or row.get("step_id") in steps)]
    if publications and load_outputs:
        publications = load_outputs(publications)
    for row in publications:
        files = (row.get("outputs") or {}).get("files", [])
        if not files:
            continue
        entry = {"actor": row["actor"]}
        if row.get("step_id") in steps:
            entry["step"] = steps[row["step_id"]]
        if row.get("active_number"):
            entry["active_number"] = row["active_number"]
        for file in files:
            if file["mode"] == "current":
                entry.setdefault("current", []).append(tool_location(file["path"]))
                continue
            entry.setdefault("snapshot", []).append(file["path"])
            if file.get("snapshot_id") and file.get("snapshot_path"):
                entry["snapshot_id"] = file["snapshot_id"]
                entry.setdefault("snapshot_paths", []).append(file["snapshot_path"])
        yield entry
