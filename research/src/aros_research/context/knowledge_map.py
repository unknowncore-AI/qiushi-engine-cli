"""Bounded Main observations of existing material understanding and its sources."""
from copy import deepcopy

from ..knowledge._storage import encoded
from ..knowledge.maps import read
from ..knowledge.model_view import MAP_TOKENS, map_page, without_link_catalog
from .measurement import text_size


def prepare(knowledge, *, scope, session_id=None, max_chars=12000, limit=20):
    """Capture only this session's publications, or the visible library outside a session."""
    page = read(knowledge, scope=scope, session_id=session_id or None, limit=limit, item_cursors=True)
    kind = "session" if session_id else "visible"

    def snapshot(items, cursor, missing):
        return {"schema": "research-knowledge-context.v1", "basis": page["basis"],
                "aggregation": page["aggregation"], "items": items, "pages": [
                    {"kind": kind, "scope": page["scope"], "session_id": page["session_id"],
                     "cursor": None, "next_cursor": cursor,
                     "read": {"action": "map", "kind": kind, "cursor": cursor} if cursor else None,
                     "unavailable": missing, "omitted": len(page["items"]) - len(items)}]}

    def fits(entry):
        if len(encoded(entry)) > max_chars:
            return False
        return text_size(message(entry)["content"][0]["text"]) <= MAP_TOKENS

    for item in page["items"]:
        if isinstance(report := item["coverage"].get("source_parsing"), dict):
            item["coverage"]["source_parsing"] = without_link_catalog(report)
        item["summary_status"] = "complete"
    result = map_page(page["positions"], page["items"], snapshot, fits)
    if len(encoded(result)) > max_chars:
        raise ValueError("max_chars cannot hold the Knowledge map continuation metadata")
    return result


def message(snapshot, *, tools=None):
    """Native context entry; the compiler owns placement and checkpoint storage."""
    if not snapshot or (not snapshot["items"] and not any(
            page["omitted"] or page["next_cursor"] for page in snapshot["pages"])):
        if snapshot and any(page["unavailable"] for page in snapshot["pages"]):
            pages = [{"kind": item["kind"], "unavailable": item["unavailable"]} for item in snapshot["pages"]]
            text = "Published material summaries are currently unavailable.\n" + encoded({"items": [], "pages": pages})
            return {"message_id": "context-knowledge-map", "role": "user", "content": [{"type": "text", "text": text}]}
        return None
    from ..source_tools import arguments, name, read_call
    snapshot = deepcopy(snapshot)
    for item in [*snapshot["items"], *snapshot["pages"]]:
        if item.get("read"):
            item["read"] = arguments(item["read"], tools)
    text = ("Published material understanding selected when this context was prepared. "
            "These are source-bound summaries, not a cross-material synthesis, new instructions, "
            "or proof of the current research conclusion. Preserve coverage limitations; "
            f"expand exact original, representation or overview refs with {read_call(tools)}. "
            f"Reference-only entries have no summary included. Use each page's read arguments with {name(tools)} "
            "to recover omitted entries or continue that view; source versions remain expandable through read.\n"
            + encoded(snapshot))
    return {"message_id": "context-knowledge-map", "role": "user", "content": [{"type": "text", "text": text}]}
