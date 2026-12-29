"""Direct reading of retained sources through their existing domain owners."""
from copy import deepcopy
import json


READ_SOURCE_TOOL = {
    "name": "read_source",
    "description": (
        "Read a retained source directly, without starting a Knowledge inquiry. Copy its ref, "
        "then follow next_offset for more. Exact material refs select the original saved version; "
        "pointer selects a JSON field. Native observations and memory refs preserve their saved "
        "revision; original=true reads the selected media block. Knowledge result refs "
        "select one task, source_run_id and section; map and task refs read their saved directory "
        "or current task status. Ordinary workspace paths use read or files."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "ref": {"type": "object", "description": (
                "Copy the supplied exact ref. Source refs use origin/object_id/version_id or "
                "kind=native_observation, session_spirit_memory, long_memory_raw. Directory refs "
                "use kind=knowledge_result with task_id/source_run_id/section, "
                "or kind=knowledge_map with map_kind/cursor. Task status uses kind=knowledge_task with task_id."
            )},
            "offset": {"type": "integer", "minimum": 0, "default": 0},
            "limit": {"type": "integer", "minimum": 1, "description": (
                "Page size in the source's existing units: bytes for materials/raw memory, "
                "characters for native/Spirit records, items for result directories."
            )},
            "pointer": {"type": "string", "description": "JSON Pointer within an exact Universe source."},
            "query": {"type": "string", "minLength": 1, "description": "Find literal text within a native_observation, starting at offset."},
            "original": {"type": "boolean", "description": "Read the saved image or inline recording at ref.content_index."},
        },
        "required": ["ref"],
        "additionalProperties": False,
    },
}


SESSION_SOURCES = ("native_observation", "session_spirit_memory", "long_memory_raw")


def is_reader(tool):
    """A frozen text-only read has no route to a saved research record."""
    return tool.get("name") == "read_source" or (
        tool.get("name") == "read" and "ref" in tool.get("input_schema", {}).get("properties", {}))


def source_call(call):
    return call.get("name") == "read_source" or (
        call.get("name") == "read" and isinstance(call.get("arguments"), dict) and "ref" in call["arguments"])


def add_sources(tools, *, universe=True, combined=True):
    """Extend the Host's file reader, retaining the separate tool on earlier Hosts."""
    source = READ_SOURCE_TOOL if universe else session_reader()
    for index, tool in enumerate(tools):
        if not combined or tool.get("name") != "read" or "format" not in tool.get("input_schema", {}).get("properties", {}):
            continue
        combined = deepcopy(tool)
        schema = combined["input_schema"]
        properties = schema["properties"]
        for key, value in source["input_schema"]["properties"].items():
            properties.setdefault(key, deepcopy(value))
        properties["ref"]["description"] = (
            "Use ref instead of path for a saved version. Continue at next_offset. "
            + properties["ref"]["description"])
        if schema.get("required") == ["path"]:
            del schema["required"]
        tools[index] = combined
        return
    tools.append(source)


def file_reader(tool):
    """Observers use research_read for their own citations, leaving read native."""
    if tool.get("name") != "read" or not is_reader(tool):
        return tool
    native = deepcopy(tool)
    fields = native["input_schema"]["properties"]
    for key in ("ref", "pointer", "query", "original"):
        fields.pop(key, None)
    return native


def session_reader():
    """A Session can resolve its own observations and memory without Universe."""
    tool = deepcopy(READ_SOURCE_TOOL)
    tool["description"] = "Read a saved Session observation or memory by exact ref. Continue at next_offset."
    fields = tool["input_schema"]["properties"]
    del fields["pointer"]
    fields["ref"]["description"] = "Copy the supplied ref for " + ", ".join(SESSION_SOURCES) + "."
    fields["limit"]["description"] = "Characters for observations and Spirit memory, bytes for raw memory."
    return tool


def available(tools):
    if isinstance(tools, dict):
        tools = tools.get("tools", [])
    return any(is_reader(tool) for tool in tools or [])


def name(tools=None):
    catalog = tools.get("tools", []) if isinstance(tools, dict) else tools or []
    for tool in catalog:
        if is_reader(tool):
            return tool["name"]
    names = {tool.get("name") for tool in catalog}
    return "research_read" if "research_read" in names and "knowledge" not in names else "knowledge"


def read_call(tools=None):
    reader = name(tools)
    if reader in {"read_source", "read"}:
        return f"{reader}(ref=...)"
    return "research_read(action=source, ref=...)" if reader == "research_read" else "knowledge(action=read, ref=...)"


def knowledge_arguments(arguments):
    """Translate only owned read handles; never infer a current source version."""
    ref = arguments.get("ref")
    if not isinstance(ref, dict):
        raise ValueError("Provide one saved source reference in ref")
    options = {key: value for key, value in arguments.items() if key != "ref"}
    kind = ref.get("kind")
    if kind in ("knowledge_result", "knowledge_task"):
        required = ("task_id", "source_run_id", "section") if kind == "knowledge_result" else ("task_id",)
        missing = [key for key in required if not ref.get(key)]
        if missing:
            raise ValueError(f"Provide {', '.join(missing)} in ref for {kind}.")
    if kind == "knowledge_result":
        if set(options) - {"offset", "limit"}:
            raise ValueError("Result directories accept offset and limit")
        return {"action": "result", **{key: ref[key] for key in ("task_id", "source_run_id", "section")}, **options}
    if kind == "knowledge_map":
        if set(options) - {"limit"}:
            raise ValueError("Knowledge maps continue with ref.cursor and limit")
        map_kind = ref.get("map_kind", "session")
        if map_kind not in ("session", "visible"):
            raise ValueError("Knowledge map_kind must be session or visible")
        return {"action": "map", "kind": map_kind, "cursor": ref.get("cursor"), **options}
    if kind == "knowledge_task":
        if options:
            raise ValueError("Task status requires only its ref")
        return {"action": "status", "task_id": ref["task_id"]}
    return {"action": "read", **arguments}


def arguments(read, tools=None):
    """Project a program-owned handle for the actual receiving tool catalog."""
    read = deepcopy(read)
    legacy = read if "action" in read else knowledge_arguments(read)
    if not available(tools):
        if (name(tools) == "research_read" and legacy.get("action") == "read"
                and legacy.get("ref", {}).get("kind") == "native_observation"):
            return {**legacy, "action": "source"}
        return legacy
    action = legacy.get("action")
    if action == "read":
        return {key: value for key, value in legacy.items() if key != "action"}
    if action == "result":
        return {"ref": {"kind": "knowledge_result", **{key: legacy[key] for key in
                ("task_id", "source_run_id", "section") if key in legacy}},
                **{key: legacy[key] for key in ("offset", "limit") if key in legacy}}
    if action == "map":
        return {"ref": {"kind": "knowledge_map", "map_kind": legacy.get("kind", "visible"),
                        "cursor": legacy.get("cursor")},
                **({"limit": legacy["limit"]} if "limit" in legacy else {})}
    if action == "status":
        return {"ref": {"kind": "knowledge_task", "task_id": legacy["task_id"]}}
    raise ValueError("Only source, result, map and task-status reads have source handles")


def call_arguments(call):
    """Identify saved tool receipts across the old and current Main catalogs."""
    if source_call(call):
        return knowledge_arguments(call["arguments"])
    value = call["arguments"]
    if call["name"] == "knowledge" and "action" not in value and "request" in value:
        return {**value, "action": "investigate"}
    return value


def receipt_arguments(call, message, value):
    if not isinstance(value, dict) or value.get("is_error"):
        return None
    if "error" in value and value.keys() <= {"error", "message", "next_action"}:
        return None
    if message.get("is_error") or message.get("provider_extensions", {}).get("is_error"):
        return None
    return call_arguments(call)


def map_handles(page, kind, tools):
    """Render map links in the tool vocabulary used by the current reader."""
    result = {**page, "items": [
        {**item, "read": arguments(item["read"], tools)} if item.get("read") else item
        for item in page.get("items", [])
    ]}
    if page.get("next_cursor") is not None:
        result["read"] = arguments({"action": "map", "kind": kind, "cursor": page["next_cursor"]}, tools)
    return result


def handle(research_tools, run, call):
    from .tool_scope import check

    check(run["spec"], call["name"], call["arguments"])
    if call["arguments"].keys() - READ_SOURCE_TOOL["input_schema"]["properties"].keys():
        raise ValueError("Read a saved ref separately from file arguments. Use offset, limit, query, pointer or original.")
    request = knowledge_arguments(call["arguments"])
    result = research_tools._knowledge(run, {**call, "arguments": request})
    if request["action"] == "map":
        # A map's continuation and source links remain deterministic reads.
        result = deepcopy(result)
        value = json.loads(result["content"][0]["text"])
        if "items" in value:
            value = map_handles(value, request["kind"], run["spec"])
        result["content"][0]["text"] = json.dumps(value, ensure_ascii=False)
    return result
