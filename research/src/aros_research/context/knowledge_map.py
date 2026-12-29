"""Bounded Main observations of existing material understanding and its sources."""
from ..knowledge._storage import encoded
from ..knowledge.maps import MAP_ITEM_BUDGET, read, sized_item
from ..knowledge.model_view import summarize_document_links


def prepare(knowledge, *, scope, session_id=None, max_chars=12000, limit=20):
    """Call before entering the research transaction; persist the returned snapshot.

    Session contexts include that Session's requested material understanding.
    The broader visible library remains available through knowledge.map; access
    alone is not a reason to include its summaries in every research context.
    A complete summary either fits or becomes an exact-version reference.
    Page selection and omitted items are reported without inferring relevance.
    """
    kind = "session" if session_id else "visible"
    page = read(knowledge, scope=scope, session_id=session_id or None, limit=limit, item_cursors=True)
    request = {"action": "map", "kind": kind, "cursor": page["next_cursor"]}
    selection = {"kind": kind, "scope": page["scope"], "session_id": page["session_id"],
                 "cursor": None, "next_cursor": page["next_cursor"], "read": request,
                 "unavailable": page["unavailable"], "omitted": 0}
    result = {"schema": "research-knowledge-context.v1", "basis": "published_material_overviews",
              "aggregation": "per_material", "items": [], "pages": [selection]}
    remaining = max_chars - len(encoded(result))
    tokens = MAP_ITEM_BUDGET
    for original in page["items"]:
        item = {key: value for key, value in original.items() if key not in {"cursor", "unavailable_before"}}
        coverage = item.get("coverage")
        if isinstance(coverage, dict) and isinstance(coverage.get("source_parsing"), dict):
            item["coverage"] = {**coverage, "source_parsing": summarize_document_links(coverage["source_parsing"])}
        item["summary_status"] = "complete"
        separator = 1 if result["items"] else 0
        item, size = sized_item(item, lambda value: encoded(_entry(value, None)), max_chars=remaining - separator)
        cost = len(encoded(item)) + separator
        if cost > remaining or size > tokens:
            break
        tokens -= size
        remaining -= cost
        result["items"].append(item)

    # A single continuation cursor can describe only a contiguous prefix.
    while True:
        count = len(result["items"])
        selection["omitted"] = len(page["items"]) - count
        if selection["omitted"]:
            resume = page["items"][count]
            request["cursor"] = resume["cursor"]
            selection["unavailable"] = resume["unavailable_before"]
        if len(encoded(result)) <= max_chars:
            return result
        if not count:
            raise ValueError("max_chars cannot hold the Knowledge map continuation metadata")
        result["items"].pop()


def _entry(item, tools):
    from ..source_tools import arguments

    # The checkpoint and map reader retain file bindings and publication metadata.
    # Keep one callable address per overview, plus its original and parsed sources.
    view = {key: item[key] for key in ("title", "material_identity", "summary", "scope", "coverage",
                                       "material_ref", "representation_ref") if key in item}
    if item.get("summary_status") == "reference_only":
        view["summary_status"] = "reference_only"
    if item.get("read"):
        view["read"] = arguments(item["read"], tools)
    elif "overview_ref" in item:
        view["overview_ref"] = item["overview_ref"]
    if item.get("applicability"):
        view["applicability"] = {key: value for key, value in item["applicability"].items()
                                 if key != "context_key"}
    files = {key: item[key]["uri"] for key in ("material_file", "representation_file", "overview_file")
             if item.get(key, {}).get("uri")}
    view.update(files)
    known = ({"ref": item.get("material_ref")}, {"ref": item.get("representation_ref")})
    extra = [source for source in item.get("sources", []) if source not in known]
    if extra:
        view["sources"] = extra
    return view


def message(snapshot, *, tools=None):
    """Native context entry; the compiler owns placement and checkpoint storage."""
    if not snapshot:
        return None
    from ..source_tools import arguments, name, read_call
    view = {"items": [_entry(item, tools) for item in snapshot["items"]], "pages": []}
    for page in snapshot["pages"]:
        if page["omitted"] or page["next_cursor"] or page.get("unavailable"):
            entry = {key: page[key] for key in ("kind", "omitted", "unavailable") if page.get(key)}
            if page.get("read") and (page["omitted"] or page["next_cursor"]):
                entry["read"] = arguments(page["read"], tools)
            view["pages"].append(entry)
    if not view["items"] and not view["pages"]:
        return None
    if view["items"]:
        hint = ("Published material summaries. Respect source coverage. "
                f"Read originals or representations with {read_call(tools)}. "
                f"Pass read arguments to {name(tools)} for an overview or more entries.")
    elif any("read" in page for page in view["pages"]):
        hint = f"Pass read arguments to {name(tools)} to continue the material map."
    else:
        hint = "Published summaries are unavailable in this scope."
    text = hint + "\n" + encoded(view)
    return {"message_id": "context-knowledge-map", "role": "user", "content": [{"type": "text", "text": text}]}
