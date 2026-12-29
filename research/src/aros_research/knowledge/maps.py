"""Cumulative reading views over published material interpretations, not a graph store.

Overview receipts select the exact published versions, including reused results.
Universe remains authoritative for their summaries, scope and source references.
Session views contain that Session's completed interpretations; merely preparing
a request or mentioning a source does not establish knowledge of its contents.
"""
from __future__ import annotations

from copy import deepcopy
import json

from ..context.measurement import text_size
from ..storage.sql import json_text
from ._storage import encoded, identity, normalize_scope, scope_filter
from .overview_identity import fields as identity_fields


MAP_ITEM_BUDGET = 2_000


def sized_item(item, render, *, max_chars=None, budget=MAP_ITEM_BUDGET):
    def cost(value):
        if max_chars is not None and len(encoded(value)) > max_chars:
            return MAP_ITEM_BUDGET + 1
        text = render(value)
        return text_size(text) if len(text) <= 12_000 else MAP_ITEM_BUDGET + 1

    size = cost(item)
    if size <= budget:
        return item, size
    if item.get("title") or item.get("material_identity"):
        untitled = {key: value for key, value in item.items() if key not in ("title", "material_identity")}
        size = cost(untitled)
        if size <= budget:
            return untitled, size

    fields = ("overview_ref", "material_ref", "representation_ref", "scope", "read")
    ref = {**{key: item[key] for key in fields}, "summary_status": "reference_only"}
    # An omitted overview does not mean that the whole source was parsed.
    parsing = item["coverage"].get("source_parsing")
    if isinstance(parsing, dict):
        progress = {key: parsing[key] for key in ("status", "coverage", "next_parse_cursor") if key in parsing}
        if progress:
            with_progress = {**ref, "coverage": {"source_parsing": progress}}
            size = cost(with_progress)
            if size <= budget:
                return with_progress, size
    return ref, cost(ref)


def _rows(knowledge, selected, session_id, before, through, limit):
    db = knowledge.db
    visible, values = scope_filter(db.dialect, "scope_json", selected, exact_scope=knowledge.exact_scope)
    if session_id:
        visible += f" AND {json_text(db.dialect, 'request_json', 'spec', 'domain', 'session_id')}=:session"
        values["session"] = session_id
    def ref(key):
        return json_text(db.dialect, "result_json", "overview_ref", key)
    refs = ",".join(ref(key) for key in ("origin", "object_id", "version_id"))
    # Cache reuse creates another receipt, not another material understanding.
    # Filter scope and the immutable completion cut before choosing its latest
    # receipt. Finishing an older pending request cannot displace an unread row.
    return db.execute(f"""WITH published AS (
        SELECT completion_seq,scope_json,result_json,
            ROW_NUMBER() OVER (PARTITION BY {refs} ORDER BY completion_seq DESC) AS occurrence
        FROM knowledge_overviews WHERE {visible} AND status IN ('ready','partial')
            AND {ref('version_id')} IS NOT NULL AND completion_seq<=:through)
        SELECT completion_seq,scope_json,result_json FROM published
        WHERE occurrence=1 AND completion_seq<:before
        ORDER BY completion_seq DESC LIMIT :limit""", {**values, "before": before, "through": through,
                                             "limit": limit + 1}).fetchall()


def _overviews(knowledge, rows, scope, session_id):
    groups = {}
    for index, row in enumerate(rows):
        result = json.loads(row["result_json"])
        owner = None
        if session_id and not knowledge.exact_scope:
            from .session_sources import _same_owner
            published = result.get("overview_scope")
            owner = encoded(published) if published and _same_owner(scope, published) else row["scope_json"]
        groups.setdefault(owner, {})[index] = result["overview_ref"]
    records = [None] * len(rows)
    for owner, refs in groups.items():
        objects = knowledge.universe.read_objects(refs.values(), scope=json.loads(owner) if owner else scope)
        for index, record in zip(refs, objects, strict=True):
            records[index] = record
    return records


def _files(knowledge, items):
    # Reading a map must not need a live Host to rediscover a workspace root.
    if not knowledge.workspace_root or not items:
        return
    from .files import MaterialFiles
    files = MaterialFiles(knowledge.universe, knowledge.state_path, knowledge.workspace_root)
    originals = files.lookup_many(item[name + "_ref"] for item in items for name in ("material", "representation"))
    overviews = files.lookup_many((item["overview_ref"] for item in items), view="overview")
    for item in items:
        for name, bindings in (("material", originals), ("representation", originals), ("overview", overviews)):
            binding = bindings.get(encoded(item[name + "_ref"]))
            if binding:
                item[name + "_file"] = binding


def model_items(page):
    """Reserve space for the resumable link before accepting an entire summary."""
    from ..source_tools import READ_SOURCE_TOOL, map_handles
    from .model_view import map_item

    kind = "session" if page.get("session_id") else "visible"
    chosen, remaining = [], MAP_ITEM_BUDGET
    for index, item in enumerate(page["items"]):
        next_item = page["items"][index + 1] if index + 1 < len(page["items"]) else None
        cursor = next_item["cursor"] if next_item else page["next_cursor"]
        if cursor:
            header = map_handles({"next_cursor": cursor}, kind, [READ_SOURCE_TOOL])
            overhead = text_size(json.dumps(header, ensure_ascii=False))
        else:
            overhead = 0
        current, cost = sized_item(item, lambda value: json.dumps(map_item(value), ensure_ascii=False),
                                   budget=MAP_ITEM_BUDGET - overhead)
        if cost + overhead > remaining:
            if chosen:
                return {**page, "items": chosen, "next_cursor": item["cursor"],
                        "unavailable": item["unavailable_before"]}
            raise ValueError("The first Knowledge reference exceeds the page budget. Use detail=detailed.")
        remaining -= cost
        chosen.append(current)
    return {**page, "items": chosen}


def read(knowledge, *, scope, session_id=None, cursor=None, limit=20, item_cursors=False, model_page=False):
    """Read already published summaries, newest completed receipts first.

    Callers bind scope/session_id through their existing authorization owner.
    A Session keeps its own exact results after a project move; this never
    enumerates the previous project's other materials. No models or writes run.
    A filtered page may be empty with a next_cursor and must still be continued.
    """
    if knowledge.db.in_transaction:
        raise RuntimeError("Knowledge map I/O must run outside a database transaction")
    if not isinstance(limit, int) or isinstance(limit, bool) or not 1 <= limit <= 100:
        raise ValueError("limit must be between 1 and 100")
    scope = normalize_scope(scope)
    selected = scope
    if session_id and not knowledge.exact_scope:
        selected = {key: scope[key] for key in ("user_id", "workspace_id")}

    def selection_for(owner):
        return identity(["overview-completion.v1", owner, session_id] + (["exact"] if knowledge.exact_scope else []))

    selection = selection_for(selected)
    if cursor is not None:
        try:
            saved = json.loads(cursor)
        except (TypeError, ValueError):
            saved = None
        if not isinstance(saved, dict) or any(
                type(saved.get(key)) is not int or saved[key] < 0 for key in ("before", "through")):
            raise ValueError("Use the next_cursor returned by the Knowledge map")
        if saved.get("selection") != selection and (scope == selected or saved.get("selection") != selection_for(scope)):
            raise ValueError("Knowledge map cursor belongs to a different selection. "
                             "Reopen the map without a cursor in the current scope.")
        before, through = saved["before"], saved["through"]
    else:
        through = knowledge.db.execute("SELECT COALESCE(MAX(completion_seq),0) FROM knowledge_overviews").fetchone()[0]
        before = through + 1

    def position(before):
        return encoded({"selection": selection, "before": before, "through": through})

    rows = _rows(knowledge, selected, session_id, before, through, limit)
    items, unavailable = [], 0
    next_cursor = position(rows[limit - 1]["completion_seq"]) if len(rows) > limit else None
    for row, record in zip(rows, _overviews(knowledge, rows[:limit], scope, session_id)):
        if record is None:
            unavailable += 1
            continue
        meta = record["metadata"]
        item = {"title": record["title"], "scope": record["scope"],
            "overview_ref": record["ref"], "material_ref": meta["material_ref"],
            "representation_ref": meta["representation_ref"], "summary": meta["summary"],
            **identity_fields(meta),
            "coverage": meta["coverage"], "sources": record["sources"],
            "applicability": {"detail": meta["detail"], "context_key": meta["context_key"],
                              "request_specific": meta["context_key"] != identity(None)},
            "read": {"action": "read", "ref": record["ref"]}}
        items.append(item)
        if item_cursors or model_page:
            items[-1]["cursor"] = position(row["completion_seq"] + 1)
            items[-1]["unavailable_before"] = unavailable
    if not model_page:
        _files(knowledge, items)
    page = {"schema": "research-knowledge-map.v1", "scope": scope, "session_id": session_id,
            "basis": "published_material_overviews", "aggregation": "per_material",
            "items": items, "next_cursor": next_cursor, "unavailable": unavailable}
    if model_page:
        page = model_items(page)
        for entry in page["items"]:
            entry.pop("cursor", None)
            entry.pop("unavailable_before", None)
    return deepcopy(page)


def render(page):
    """Render complete saved summaries; source limitations remain alongside them."""
    label = "Session" if page["session_id"] else "Project" if page["scope"].get("project_id") else "User"
    lines = [f"# {label} Knowledge", "", "Published material interpretations; no cross-material synthesis.", ""]
    for item in page["items"]:
        lines.extend(["## " + " ".join(item["title"].split()), "", item["summary"], "",
                      "Coverage: `" + encoded(item["coverage"]) + "`", ""])
        for name in ("overview", "material", "representation"):
            binding = item.get(name + "_file")
            if binding:
                lines.append(f"[{name}]({binding['uri']})")
        lines.extend(["", "```json", json.dumps({key: item[key] for key in
            ("overview_ref", "material_ref", "representation_ref", "sources", "applicability")},
            ensure_ascii=False, indent=2), "```", ""])
    if page["unavailable"]:
        lines.extend([f"Unavailable in this scope: {page['unavailable']}.", ""])
    if page["next_cursor"]:
        lines.extend(["Continuation cursor:", "```json", page["next_cursor"], "```", ""])
    return "\n".join(lines)
