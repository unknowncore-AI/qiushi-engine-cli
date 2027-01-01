"""Research-facing history, separate from exact selection and coverage records."""
from copy import deepcopy

from aros_research.long_memory.model_view import reading_reference, record as step, reference
from .compiler import _model_json
from .measurement import history_size


def _pick(value, fields):
    return {key: deepcopy(value[key]) for key in fields if key in value}


def publication(value):
    result = {key: deepcopy(item) for key, item in value.items()
              if key not in {"schema", "session_id", "status", "coverage", "coverage_sha256", "ref",
                             "authored_ref", "authored_revision", "amendment"}}
    # Sparse can stand in for its Dense anchor. Keep that one exact expansion
    # address; the fully inline publication does not need another object ledger.
    if isinstance(result.get("dense_ref"), dict):
        result["dense_ref"] = reference(result["dense_ref"])
    return result


def inherited(value, *, tools=None):
    # Project nested records before copying. The source may include every
    # dialogue since the Session began.
    result = {}
    if isinstance(value.get("origin"), dict):
        result["origin"] = _pick(value["origin"], ("session_id", "format", "archive"))
    if isinstance(value.get("legacy_origin"), dict):
        result["legacy_origin"] = _pick(value["legacy_origin"], ("session_id", "format", "archive"))
    if isinstance(value.get("goal_versions"), list):
        result["goal_versions"] = [_pick(goal, ("goal", "reason", "actor", "source_actor")) if isinstance(goal, dict) else deepcopy(goal)
                                   for goal in value["goal_versions"]]
    if isinstance(value.get("conversation"), list):
        result["conversation"] = [_pick(message, ("actor", "kind", "content", "sources", "in_reply_to", "recipient", "human_user_id"))
                                  for message in value["conversation"]]
    if memory := value.get("spirit_memory"):
        fields = ("content", "session_id", "revision") if memory.get("session_id") else ("content",)
        result["spirit_memory"] = _pick(memory, fields)
    for key in value:
        if key not in result:
            result[key] = deepcopy(value[key])
    return result


def history(value, *, tools=None):
    result = {key: deepcopy(item) for key, item in value.items()
              if key not in {"steps", "inherited_publications", "inherited_context", "published_memory"}
              or item is None}
    if value.get("published_memory") is not None:
        result["published_memory"] = publication(value["published_memory"])
    if value.get("inherited_context") is not None:
        result["inherited_context"] = inherited(value["inherited_context"], tools=tools)
    if "inherited_publications" in value:
        result["inherited_publications"] = [publication(item) for item in value["inherited_publications"]]
    if "steps" in value:
        result["steps"] = [step(item) for item in value["steps"]]
    return result


def _link_inputs(item, view, visible):
    # Only link an exact copy in this request. An old Step may be inherited,
    # carry another version of a source, or precede the current dialogue cut.
    ref = item.get("ref") or {}
    session = view.get("source", {}).get("session_id")
    if (not session or ref.get("kind") != "long_memory_raw"
            or not ref.get("version_id") or ref.get("session_id") != session):
        return
    original = item["record"]["human_inputs"]
    shown = view["record"]["human_inputs"]
    linked = []
    for row, projected in zip(original, shown):
        index, current = visible.get(row.get("id"), (None, None))
        if (current and row.get("content") and row.get("session_id") == session
                and all(row.get(key) == current.get(key) for key in
                        ("session_id", "actor", "kind", "recipient", "human_user_id", "content", "in_reply_to"))
                and row.get("sources", []) == current.get("sources", [])):
            projected = {**_pick(row, ("actor", "kind", "human_user_id")),
                         "content_reference": f"Session conversation, human input {index}"}
        linked.append(projected)
    if linked == shown:
        return

    def cost(inputs, **fields):
        # The history is itself JSON text within a message.
        return history_size(_model_json(_model_json({"human_inputs": inputs, **fields})))

    ref = reference(ref)
    if cost(linked, ref=ref, complete=False) < cost(shown, complete=True):
        view["record"]["human_inputs"] = linked
        view.update(complete=False, ref=ref)


def retrieved(value, *, conversation=()):
    visible = None
    items = []
    for item in value.get("items", []):
        view = _pick(item, ("ordinal", "actor", "human_user_id", "complete", "excerpt", "excerpt_kind",
                            "character_range", "byte_range"))
        if isinstance(item.get("source"), dict) and item["source"].get("session_id"):
            view["source"] = {"session_id": item["source"]["session_id"]}
        if isinstance(item.get("record"), dict):
            view["record"] = step(item["record"])
            if (conversation and item.get("complete") and item["record"].get("human_inputs")
                    and value.get("session_id") == view.get("source", {}).get("session_id")):
                if visible is None:
                    humans = (row for row in conversation if row["actor"] == "human")
                    visible = {row["id"]: (index, row) for index, row in enumerate(humans, 1)}
                _link_inputs(item, view, visible)
        if item.get("ref") and (not item.get("complete") or "record" not in view):
            # Ranges address the saved JSON. A projected reading can move every offset.
            link = reference if "character_range" in item else reading_reference
            view["ref"] = link(item["ref"])
        items.append(view)
    return {"items": items}


def instruction_conflicts(values):
    return [_pick(value, ("target", "path", "file_content", "version_content",
                          "destination_path", "destination_content")) for value in values]
