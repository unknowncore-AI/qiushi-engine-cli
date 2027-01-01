"""Direct reading of retained sources through their existing domain owners."""
from copy import deepcopy
import json


TRACE_READ = (" Session tool I/O: {kind:trace_tool,path:Turn file,call:1-based position}, character offsets."
              " Original input: {kind:trace_input,path:first Turn or Inputs file}, byte offsets, character limit.")


READ_SOURCE_TOOL = {
    "name": "read_source",
    "description": (
        "Read a retained source directly. Use read or files for workspace paths. "
        "Continue source and result pages with next_offset as offset. "
        "For maps use the returned read handle (ref.cursor). Task status takes only ref."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "ref": {"type": "object", "description": (
                "Copy the exact ref. Sources use origin/object_id/version_id or "
                "kind=native_observation, session_spirit_memory, long_memory_raw. Directory refs "
                "use kind=knowledge_result with task_id/source_run_id/section, "
                "kind=knowledge_map with map_kind/cursor, or kind=knowledge_task with task_id." + TRACE_READ
            )},
            "offset": {"type": "integer", "minimum": 0, "default": 0},
            "limit": {"type": "integer", "minimum": 1, "description": (
                "Bytes for materials/raw memory, "
                "characters for native/Spirit records, items for results or maps."
            )},
            "pointer": {"type": "string", "description": "JSON Pointer within an exact Universe source."},
            "query": {"type": "string", "minLength": 1, "description": (
                "Find the first literal in native_observation or trace_tool at or after offset. "
                "match_offset is null if absent. Continue at next_offset without query."
            )},
            "original": {"type": "boolean", "description": "Return the saved image or inline audio/video selected by ref.content_index."},
        },
        "required": ["ref"],
        "additionalProperties": False,
    },
}


SESSION_SOURCES = ("native_observation", "session_spirit_memory", "long_memory_raw")


def _file_reader(tool):
    fields = tool.get("input_schema", {}).get("properties", {})
    return tool.get("name") == "read" and "format" in fields


def can_read_ref(tool):
    return tool.get("name") == "read_source" or (
        tool.get("name") == "read" and "ref" in tool.get("input_schema", {}).get("properties", {}))


def external_names(tools, *, main=False):
    """Research owns the listed tools and the ref variant of the native reader."""
    names = {"ttcs", "extensions", "knowledge"}
    if main:
        names.update(("active", "session"))
    return [tool["name"] for tool in tools if tool["name"] in names or can_read_ref(tool)]


def is_source_call(call):
    return call.get("name") == "read_source" or (
        call.get("name") == "read" and isinstance(call.get("arguments"), dict) and "ref" in call["arguments"])


def session_reader():
    """A Session can resolve its own observations and memory without Universe."""
    tool = deepcopy(READ_SOURCE_TOOL)
    tool["description"] = "Read a saved Session observation or memory by exact ref. Continue at next_offset."
    fields = tool["input_schema"]["properties"]
    del fields["pointer"]
    fields["ref"]["description"] = "Copy the supplied ref for " + ", ".join(SESSION_SOURCES) + "." + TRACE_READ
    fields["limit"]["description"] = "Characters for observations and Spirit memory, bytes for raw memory."
    return tool


def add_sources(tools, *, knowledge=True):
    """New native readers dispatch path reads locally and delegate only retained refs."""
    for index, tool in enumerate(tools):
        if _file_reader(tool):
            reader = deepcopy(tool)
            schema = reader["input_schema"]
            if "path" in schema.get("required", []):
                schema["required"] = [key for key in schema["required"] if key != "path"]
            fields = schema["properties"]
            for key, field in READ_SOURCE_TOOL["input_schema"]["properties"].items():
                if key not in fields and (key != "pointer" or knowledge):
                    fields[key] = deepcopy(field)
            fields["ref"]["description"] = (
                "Copy ref instead of path. Resume at next_offset. For ref, offset/limit count characters for observations and Spirit, bytes for raw memory"
                + (" and sources, items for results and maps. Maps return the next ref. Task status takes ref alone."
                   if knowledge else ".") + TRACE_READ)
            tools[index] = reader
            return
    tools.append(deepcopy(READ_SOURCE_TOOL) if knowledge else session_reader())


def file_reader(tool):
    """Observers own their own narrow history reader."""
    if tool.get("name") != "read" or not can_read_ref(tool):
        return tool
    tool = deepcopy(tool)
    fields = tool["input_schema"]["properties"]
    for key in ("ref", "original", "pointer", "query"):
        fields.pop(key, None)
    return tool


def available(tools):
    if isinstance(tools, dict):
        tools = tools.get("tools", [])
    return any(can_read_ref(tool) for tool in tools or [])


def name(tools=None):
    catalog = tools.get("tools", []) if isinstance(tools, dict) else tools or []
    for tool in catalog:
        if can_read_ref(tool):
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
        raise ValueError("Supply one retained ref object")
    options = {key: value for key, value in arguments.items() if key != "ref"}
    kind = ref.get("kind")
    if kind in ("knowledge_result", "knowledge_task"):
        keys = ("task_id", "source_run_id", "section") if kind == "knowledge_result" else ("task_id",)
        missing = [key for key in keys if not isinstance(ref.get(key), str) or not ref[key].strip()]
        if missing:
            raise ValueError(f"{kind} needs {', '.join(missing)} in ref. Copy the complete saved ref.")
        if kind == "knowledge_task":
            if options:
                raise ValueError("Task status requires only its ref")
            return {"action": "status", "task_id": ref["task_id"]}
        if set(options) - {"offset", "limit"}:
            raise ValueError("Result directories accept offset and limit")
        return {"action": "result", **{key: ref[key] for key in keys}, **options}
    if kind == "knowledge_map":
        if set(options) - {"limit"}:
            raise ValueError("Knowledge maps continue with ref.cursor and limit")
        map_kind = ref.get("map_kind", "session")
        if map_kind not in ("session", "visible"):
            raise ValueError("Knowledge map_kind must be session or visible")
        return {"action": "map", "kind": map_kind, "cursor": ref.get("cursor"), **options}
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
    if is_source_call(call):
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

    check(run["spec"], call.get("name", "read_source"), call["arguments"])
    if call["arguments"].keys() - READ_SOURCE_TOOL["input_schema"]["properties"].keys():
        raise ValueError("A retained read accepts ref, offset, limit, query, pointer and original")
    request = knowledge_arguments(call["arguments"])
    kind = request.get("ref", {}).get("kind")
    if kind in {"trace_tool", "trace_input", "published_file"}:
        from .tools import tool_result
        from .trace_tools import read_source
        from .outputs import read_published
        reader = read_published if kind == "published_file" else read_source
        return tool_result(call, reader(research_tools.research, run["spec"], call["arguments"]))
    result = research_tools._knowledge(run, {**call, "arguments": request})
    if request["action"] == "map":
        # A map's continuation and source links remain deterministic reads.
        result = deepcopy(result)
        value = json.loads(result["content"][0]["text"])
        value = map_handles(value, request["kind"], run["spec"])
        result["content"][0]["text"] = json.dumps(value, ensure_ascii=False)
    return result
