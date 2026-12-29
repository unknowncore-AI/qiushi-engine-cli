from copy import deepcopy

from ..tool_projection import project as project_operations


OPERATIONS = {
    "providers": {"fields": ('detail',), "description": "List configured external search providers."},
    "find": {"fields": ("query", "kind", "category", "filter", "cursor", "limit", "detail"),
        "description": "Find retained materials, notes, topics and references."},
    "read": {"fields": ("ref", "offset", "limit", "pointer", "original", "detail"), "required": ("ref",),
        "description": "Read an original or parsed ref. Resume at next_offset."},
    "entries": {"fields": ("ref", "path", "cursor", "limit", "detail"), "required": ("ref",),
        "description": "Browse a frozen collection by ref."},
    "ingest": {"fields": ("path", "title", "kind", "object_id", "base_version", "sources", "metadata", "text_representation", "detail"),
        "required": ("path",), "description": "Retain a file at path, optionally with parsed text."},
    "save": {"fields": ('kind', 'title', 'text', 'base_ref', 'sources', 'relations', 'metadata', 'profile', 'citations', 'expected_file_text', 'path', 'detail', 'working_text'),
        "required": ("kind", "title", "text"),
        "description": "Supply kind, title and complete Markdown text. Revise with base_ref."},
    "reference": {"fields": ("csl", "attachments", "base_ref", "detail"), "required": ("csl",),
        "description": "Save csl with optional attachments. Revise with base_ref."},
    "history": {"fields": ("object_id", "cursor", "limit", "detail"), "required": ("object_id",),
        "description": "List versions by object_id."},
    "related": {"fields": ('ref', 'cursor', 'limit', 'direction', 'predicate', 'through', 'target_history', 'detail'), "required": ("ref",),
        "description": "Follow links to or from ref."},
    "investigate": {"fields": ('question', 'sources', 'materials', 'context', 'background', 'inquiries', 'detail', 'requirements'),
        "description": "Delegate a knowledge question with relevant inputs, or submit independent inquiries in parallel."},
    "interpret": {"fields": ('question', 'sources', 'context', 'background', 'detail', 'requirements'), "required": ("question",),
        "description": "Request a visual reading with source paths, pages or native image context."},
    "acquire": {"fields": ("sources", "operation_id", "background", "after", "limit", "detail"),
        "description": "Acquire sources or check operation_id. Use the returned read handle for pending work and next_after for paging."},
    "query": {"fields": ("query", "kind", "category", "mode", "include_history", "filter", "cursor", "limit", "detail"),
        "description": "Search retained material by keyword, meaning or relation."},
    "search": {"fields": ("query", "queries", "providers", "operation_id", "offset", "limit", "detail"),
        "description": "Search external providers with query or independent queries. Continue with operation_id and next_offset as offset."},
    "overview": {"fields": ('material_ref', 'representation_ref', 'question', 'context', 'detail', 'requirements', 'sources'), "required": ("material_ref",),
        "description": "Interpret material_ref with representation_ref when available. Collections use frozen members. Retain completed sections when expanding."},
    "synthesize": {"fields": ('materials', 'question', 'context', 'previous_ref', 'detail', 'requirements', 'sources'), "required": ("materials", "question"),
        "description": "Supply materials and question. Compare original passages, treating overviews as interpretations. previous_ref adds an earlier synthesis without its inputs."},
    "map": {"fields": ("kind", "cursor", "limit", "detail"),
        "description": "Browse published summaries and their exact source refs."},
    "result": {"fields": ("task_id", "source_run_id", "section", "offset", "limit", "detail"),
        "required": ("task_id", "source_run_id", "section"),
        "description": "Page a saved section using task_id, source_run_id and section."},
    "status": {"fields": ("task_id", "detail"), "required": ("task_id",),
        "description": "Get state and saved refs by task_id."},
    "wait": {"fields": ("task_id", "detail"), "required": ("task_id",),
        "description": "Wait on task_id for results or a blocker."},
    "input": {"fields": ("task_id", "text", "message", "detail"), "required": ("task_id",),
        "description": "Supply text or a native user message to an existing task."},
    "continue": {"fields": ("task_id", "text", "message", "source_run_id", "detail"),
        "required": ("task_id", "source_run_id"),
        "description": "Follow up on task_id and source_run_id with text or a native user message."},
    "pause": {"fields": ("task_id", "detail"), "required": ("task_id",), "description": "Pause an existing task."},
    "resume": {"fields": ("task_id", "detail"), "required": ("task_id",), "description": "Resume an existing task."},
    "cancel": {"fields": ("task_id", "detail"), "required": ("task_id",), "description": "Cancel an existing task."},
    "library": {"fields": ("ref", "query", "kind", "category", "filter", "cursor", "limit", "detail"),
        "description": "Browse favorites, labels and archive/trash, or read management state for one ref."},
    "organize": {"fields": ("ref", "state", "favorite", "labels", "add_labels", "remove_labels", "expected_revision", "detail"), "required": ("ref",),
        "description": "Update a source's library state without rewriting it; parsed refs select their original."},
    "annotations": {"fields": ("ref", "cursor", "limit", "detail"), "required": ("ref",),
        "description": "List comments on an exact source ref."},
    "annotate": {"fields": ("source_ref", "text", "anchor", "title", "base_ref", "detail"), "required": ("source_ref", "text"),
        "description": "Save a comment linked to source_ref, with optional original quote or location in anchor."},
    "cite": {"fields": ("document_ref", "text", "citations", "detail"),
        "description": "Render a complete document_ref or supplied Markdown text with citation settings. Returns citations and bibliography; detail=detailed includes the formatted body."},
    "citation_styles": {"fields": ('detail',), "description": "List available CSL styles and defaults."},
    'coverage': {"fields": ('assessments', 'coverage_id', 'detail', 'expected_revision', 'question', 'requirements'), "description": 'coverage reads or updates a material requirement set and its evidence; revisions require expected_revision.'},
    'gap_search': {"fields": ('coverage_id', 'detail', 'limit', 'providers', 'query', 'requirement_ids'), "description": 'gap_search searches selected unmet material requirements.'},
}

COLLECTION_OPERATIONS = {
    "list": {"fields": ("parent_ref", "member_ref", "filter", "cursor", "limit", "detail"),
        "description": "Browse roots, children or containing collections; filter.collection_ref with library/find/query selects members.",
        "properties": {
            "parent_ref": {"description": "For collection list: exact parent whose children to browse; omit for roots."},
            "member_ref": {"description": "For collection list: show collections containing this source."}}},
    "read": {"fields": ("ref", "detail"), "required": ("ref",),
        "description": "Read one exact collection ref."},
    "save": {"fields": ("title", "description", "parent_ref", "base_ref", "detail"),
        "required": ("title", "description", "parent_ref"),
        "description": "Save a collection with title, description and parent_ref; base_ref selects the version to revise.",
        "properties": {
            "title": {"description": "For collection save: complete title, including revisions."},
            "parent_ref": {"description": "For collection save: exact parent ref, or null for a root."}}},
    "member": {"fields": ("collection_ref", "member_ref", "present", "expected_revision", "detail"),
        "required": ("collection_ref", "member_ref", "present"),
        "description": "Add or remove one source membership without changing source content.",
        "properties": {
            "member_ref": {"description": "For collection member: source to add or remove; parsed refs select their original."},
            "expected_revision": {"description": "For collection member: optional revision of this exact collection/member pair."}}},
}

FIELD_DESCRIPTIONS = {
    "ref": "Copy the complete supplied exact ref unchanged. Universe refs use origin, object_id and version_id. Native observation and memory refs retain kind and every owner-provided source/version field.",
    "filter": "Filter retained material by state, favorites, labels or collection membership; include_descendants includes child collections.",
    "category": "Retained original, note, topic or reference category. Parsed passages keep their original material category; all excludes processing records.",
    "context": "Relevant native content blocks, source excerpts, observations or images. Current research goals are supplied automatically.",
    "sources": "Known sources relevant to the question, using their supplied paths, URLs or exact retained references.",
    "cursor": "Continue a list with its next_cursor.",
    "message": "Native user content instead of text for this task.",
    "base_ref": "Exact saved document, annotation, reference or collection version being revised; omit to create. Unchanged provenance is retained.",
    "citations": "CSL style, optional locale (default en-US), and exact reference bindings. Keys contain no whitespace or [];,@. Omit to retain document settings; supplied settings replace them.",
}

ACTION_DESCRIPTIONS = {
    "expected_revision": {
        "organize": "For organize: optional library.revision condition for full replacement; omit for independent add_labels/remove_labels intents."},
    "path": {
        "ingest": "For ingest: existing local file relative to the current working directory, including ../ paths to shared research areas.",
        "save": "For save: optional Markdown path under Knowledge/notes/ or Universe/topics/, relative to the research root; revisions retain the existing file. Current-directory paths and workspace:/// paths are also accepted.",
        "entries": "For entries: directory within the frozen collection; empty selects its root."},
    "question": {
        "investigate": "For investigate: the knowledge question or organization goal, its scope and desired result.",
        "interpret": "For interpret: the question to answer from the supplied visual sources.",
        "overview": "For overview: optional question or reading goal for the selected material.",
        "synthesize": "For synthesize: the question to resolve by comparing the selected material versions."},
    "materials": {
        "investigate": "For investigate: exact retained source versions; representation_ref may be null for an original without parsed text.",
        "synthesize": "For synthesize: exact retained material versions and optional saved overviews. Original sources remain available through their references."},
    "background": {
        "investigate": "For investigate: return immediately and deliver the contribution when ready.",
        "interpret": "For interpret: return immediately and deliver the visual reading when ready.",
        "acquire": "For acquire: accept sources immediately and return operation_id plus a material page; refresh that page while remaining sources continue."},
    "text": {
        "save": "For save: complete Markdown note/topic, never a paginated excerpt.",
        "cite": "For cite: complete Markdown document, including unsaved editor text; never a paginated excerpt.",
        "annotate": "For annotate: the source comment.",
        "input": "For input: new information for the existing task, instead of message.",
        "continue": "For continue: the follow-up question or correction, instead of message."},
    "kind": {
        "find": "Retained object kind.", "query": "Retained object kind.",
        "library": "Retained object kind.", "ingest": "For ingest: default material.",
        "save": "For save: note or topic.", "map": "For map: session selects this Session, otherwise all visible materials."},
    "title": {
        "ingest": "For ingest: optional source title.", "save": "For save: complete title, including revisions.",
        "annotate": "For annotate: optional comment title."},
    "sources": {
        "acquire": "For a new acquire: URLs, paths or retained source references. For partial parsing, pass parsing.next_source unchanged; older responses use material.ref and parsing.next_parse_cursor with the same parsing options.",
        "ingest": "For ingest: retained source provenance for the local file.",
        "save": "For save: exact evidence references with origin, object_id and version_id.",
        "investigate": "For investigate: known URLs, paths or retained sources relevant to the question.",
        "interpret": "For interpret: selected visual source paths or pages."},
    "operation_id": {
        "search": "For search: omit query, queries and providers.",
        "acquire": "For acquire: page with after, omitting sources."},
    "source_run_id": {
        "result": "For result: exact completed Run identified by the saved contribution.",
        "continue": "For continue: exact completed Run to follow up from status/wait."},
    "limit": {
        "read": "For read: 8192 by default, up to 32768 bytes for files or characters for native text.",
        "search": "For search: 5 results per query and provider (max 10). With operation_id: 20 per page (max 100).",
        "acquire": "For acquire: 20 materials (max 200).",
        "entries": "For entries: 50 members (max 200).",
        "result": "For result: 20 items (max 100)."},
}


def _accepted_edit(knowledge, action, scope, command_id):
    if action == "save":
        return knowledge.documents().has_command(scope=scope, command_id=command_id)
    if action == "reference":
        from .bibliography import KnowledgeBibliography
        return KnowledgeBibliography(knowledge).has_command(scope=scope, command_id=command_id)
    if action == "annotate":
        from .annotations import publication_id
        command_id = publication_id(scope, command_id)
    return knowledge.universe.publication_receipt(command_id, scope=scope) is not None


def validate_edit(knowledge, arguments, *, scope, command_id):
    """A discarded version selector would turn a revision into a new publication."""
    action = arguments["action"]
    if action == "collection" and arguments.get("collection_action") == "save":
        operation = COLLECTION_OPERATIONS["save"]
        selectors = {"action", "collection_action"}
    elif action in {"save", "reference", "annotate", "ingest"}:
        operation = OPERATIONS[action]
        selectors = {"action"}
    else:
        return
    unexpected = arguments.keys() - operation["fields"] - selectors
    if not unexpected or not set(operation["required"]).issubset(arguments):
        return  # The action handler explains how to supply any missing content.
    # An older tool may already have applied this call. Let the original owner
    # check its recorded arguments and return the result in that case.
    if not _accepted_edit(knowledge, action, scope, command_id):
        hint = ("To revise, pass object_id and base_version from the saved material."
                if action == "ingest" else "To revise, pass the exact version being edited as base_ref.")
        if action == "save":
            hint += " To cite a source, use sources."
        raise ValueError(f"knowledge {action} does not accept {', '.join(sorted(unexpected))}. {hint}")


def project_tool(tool, actions=None):
    operations = deepcopy(OPERATIONS)
    fields = tool.get("input_schema", {}).get("properties", {})
    if not {"operation_id", "after"} <= fields.keys():
        operations["acquire"]["fields"] = tuple(name for name in operations["acquire"]["fields"] if name != "background")
    if "collection_action" in fields:
        collection = project_operations(tool, COLLECTION_OPERATIONS, selector="collection_action")
        schema = collection["input_schema"]
        schema["properties"].pop("action", None)
        schema["properties"]["collection_action"]["description"] = (
            "Collection operation." + (" Defaults to list." if "list" in fields["collection_action"].get("enum", []) else ""))
        operations["collection"] = {"fields": tuple(schema["properties"]),
            "required": tuple(name for name in schema.get("required", []) if name not in {"action", "collection_action"}),
            "description": collection["description"], "properties": schema["properties"]}
    # Cursor lists share one limit. Only name actions this particular reader can call.
    choices = fields.get("action", {}).get("enum", ())
    lists = [a for a in choices if (actions is None or a in actions)
             and a in operations and "limit" in operations[a]["fields"] and a not in ACTION_DESCRIPTIONS["limit"]]
    if lists:
        page = {"description": f"For {', '.join(lists)}: up to 20 items."}
        for action in lists:
            operations[action].setdefault("properties", {})["limit"] = page
    for action, operation in operations.items():
        properties = operation.setdefault("properties", {})
        for name in operation["fields"]:
            description = ACTION_DESCRIPTIONS.get(name, {}).get(action, FIELD_DESCRIPTIONS.get(name))
            if description:
                properties.setdefault(name, {})["description"] = description
    return project_operations(tool, operations, actions)
