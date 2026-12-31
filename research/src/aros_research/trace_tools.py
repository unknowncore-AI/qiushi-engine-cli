"""Session tool history over native calls and Research's saved Run ownership."""
from __future__ import annotations

import json
import posixpath
import re
from urllib.parse import unquote

from .storage.sql import json_text
from .workspace_layout import model_location


def statistics(service, session_id, *, name=None):
    session = service.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
    if session is None:
        raise KeyError(session_id)
    value = service.gateway.tool_statistics(json.loads(session["scope"]), session_id,
                                            name=name, exclude_observers=True)
    owners = {row["id"] for row in service.store.all("SELECT id FROM research_runs WHERE session_id=:session",
                                                    {"session": session_id})}
    result = {"total": 0, "errors": 0, "statuses": {}}
    for run_id, counts in value["runs"].items():
        if run_id not in owners:
            continue
        result["total"] += counts["total"]
        # Error results also belong to their original status, usually completed.
        result["errors"] += counts["errors"]
        for status, count in counts["statuses"].items():
            result["statuses"][status] = result["statuses"].get(status, 0) + count
    return result


def page(service, session_id, *, name=None, before=None, limit=20):
    session = service.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
    if session is None:
        raise KeyError(session_id)
    scope = json.loads(session["scope"])
    # Project moves retain the owner/workspace and frozen Runs. Authorize the
    # current project at the route, then keep this Session's historical calls.
    value = service.gateway.tool_history(scope, session_id, name=name, before=before,
                                         limit=limit, exclude_observers=True)
    identifiers = {item["run_id"] for item in value["items"]}
    parameters = {f"run_{index}": identifier for index, identifier in enumerate(sorted(identifiers))}
    rows = service.store.all(f"""SELECT id,actor,kind,step_id FROM research_runs
        WHERE session_id=:session AND id IN ({','.join(':' + key for key in parameters)})""",
        {**parameters, "session": session_id}) if parameters else []
    owners = {row["id"]: row for row in rows}
    # Native domain metadata does not replace the Research owner's association.
    # Preserve its native cursor even if a page includes an unregistered Run.
    return {**value, "items": [dict(item, **{key: owners[item["run_id"]][key]
        for key in ("actor", "kind", "step_id")}) for item in value["items"] if item["run_id"] in owners]}


def read(service, session_id, run_id, tool_call_id):
    owner = service.store.one("SELECT session_id,actor,kind FROM research_runs WHERE id=:run", {"run": run_id})
    if owner is None or owner["session_id"] != session_id:
        raise KeyError(run_id)
    record = service.gateway.read_tool_call(run_id, tool_call_id)
    if record["call"]["name"] == "knowledge":
        traces = _knowledge_traces(service, session_id, run_id, tool_call_id)
        if traces:
            record = {**record, "related_traces": traces}
    if owner["actor"] == "Knowledge" and owner["kind"] == "auxiliary":
        parent = _requested_by(service, session_id, run_id)
        if parent:
            record = {**record, "requested_by": parent}
    return record


def _knowledge_edges(service, session_id, run_id, call_id=None):
    """Find the opposite end of a recorded assignment in this Session."""
    result_run = json_text(service.db.dialect, "result.result", "run_id")
    task = json_text(service.db.dialect, "child.control_data", "spec", "domain", "id")
    # A cancellation or a live task has no published result. The logical
    # assignment remains the same when a continuation creates another Run.
    params = {"session": session_id, "run": run_id}
    if call_id is None:
        condition, target = "child.id=:run", "w.origin_run_id"
    else:
        params["call"] = call_id
        condition, target = "w.origin_run_id=:run AND w.tool_call_id=:call", "child.id"
    return service.store.all(f"""SELECT o.payload, w.tool_call_id, {target} AS target
        FROM research_support_work w
        JOIN research_runs child ON child.session_id=w.session_id AND child.actor='Knowledge'
          AND ({task}='knowledge:' || w.task_id OR EXISTS (
            SELECT 1 FROM research_support_results result
            WHERE result.work_id=w.id AND child.id={result_run}))
        JOIN research_runs parent ON parent.id=w.origin_run_id AND parent.session_id=w.session_id
        JOIN research_outbox o ON o.session_id=w.session_id
            AND o.command_id='trace-native:' || w.session_id || ':' || {target}
        WHERE w.session_id=:session AND {condition}
          AND w.kind='knowledge' AND child.kind='auxiliary' AND o.operation='trace_export'
        ORDER BY o.seq""", params)


def _published_index(row, session_id):
    index = json.loads(row["payload"]).get("projection") or {}
    if (index.get("run_id") == row["target"]
            and index.get("source_session") == index.get("target_session") == session_id):
        return index
    return {}


def _requested_by(service, session_id, run_id):
    rows = _knowledge_edges(service, session_id, run_id)
    if len(rows) != 1:
        return None
    row, = rows
    index = _published_index(row, session_id)
    call = row["tool_call_id"]
    tool = index.get("tools", {}).get(call, {})
    turn = index.get("turns", {}).get(tool.get("turn"), {})
    if tool.get("name") == "knowledge" and turn.get("page_available") and call in turn.get("tool_ids", []):
        return {"kind": "trace_tool", "path": index["directory"] + "/" + turn["directory"] + ".md",
                "call": turn["tool_ids"].index(call) + 1}


def _knowledge_traces(service, session_id, run_id, call_id):
    paths = []
    for row in _knowledge_edges(service, session_id, run_id, call_id):
        index = _published_index(row, session_id)
        turns = (turn for turn in index.get("turns", {}).values() if turn.get("page_available"))
        first = min(turns, key=lambda turn: turn["ordinal"], default=None)
        if first:
            paths.append(index["directory"] + "/" + first["directory"] + ".md")
    return list(dict.fromkeys(paths))


def read_turn(service, session_id, path, call, *, cwd=None):
    """Resolve a numbered call through the acknowledged turn, never through editable Markdown."""
    from .trace_files import trace_directory

    if not isinstance(path, str) or type(call) is not int or call < 1:
        raise ValueError("Choose a Turn file and a call number starting at 1")
    root = trace_directory(service, session_id)
    if path.startswith("workspace:///"):
        path = unquote(path.removeprefix("workspace:///"))
    path = path.replace("\\", "/")
    # Prefer the full registered location over a short alias. A custom cwd
    # can be inside the Step itself, so a link to a sibling may start with ../.
    relative = path.removeprefix("trace/")
    if path.startswith(root + "/"):
        relative = path[len(root) + 1:]
    elif cwd and not path.startswith(("trace/", "Step_", "Step-", "Activity/", "Session/")):
        candidate = posixpath.normpath(posixpath.join(model_location(cwd), path))
        if candidate.startswith(root + "/") and model_location(candidate, cwd) == path:
            relative = candidate[len(root) + 1:]
    directory, _, page = relative.rpartition("/")
    if not directory or any(part in {"", ".", ".."} for part in relative.split("/")):
        raise ValueError("Use the path below this Session's trace directory")
    # Only registered Research Runs in the current Session are readable. An
    # inherited page or a private observer export is not such a Run.
    saved = json_text(service.db.dialect, "o.payload", "projection", "directory")
    parameters = {"session": session_id, "directory": root + "/" + directory}
    step_filter = ""
    step = re.fullmatch(r"Step[_-]([0-9]{1,18})", directory.partition("/")[0])
    if step:
        # Select candidates before inspecting the export JSON. Context and
        # auxiliary Runs can be filed under a Step without owning a step_id.
        parameters["ordinal"] = int(step[1])
        step_filter = """AND (r.step_id IS NULL OR r.step_id=(
            SELECT id FROM research_steps WHERE session_id=:session AND ordinal=:ordinal))"""
    rows = service.store.all(f"""SELECT r.id,o.payload FROM research_runs r
        JOIN research_outbox o ON o.session_id=r.session_id
          AND o.command_id='trace-native:' || r.session_id || ':' || r.id
        WHERE r.session_id=:session {step_filter}
          AND o.operation='trace_export' AND {saved}=:directory LIMIT 2""", parameters)
    missing = KeyError("No saved tool call at this position in the Session trace")
    if len(rows) != 1:
        raise missing
    row, = rows
    index = json.loads(row["payload"])["projection"]
    if (index.get("run_id") != row["id"] or index.get("source_session") != session_id
            or index.get("target_session") != session_id):
        raise missing
    turns = [(key, turn) for key, turn in index["turns"].items()
             if turn.get("page_available") and turn["directory"] + ".md" == page]
    if len(turns) != 1 or call > len(turns[0][1].get("tool_ids", [])):
        raise missing
    turn_id, turn = turns[0]
    call_id = turn["tool_ids"][call - 1]
    if index["tools"][call_id]["turn"] != turn_id:
        raise missing
    return read(service, session_id, row["id"], call_id)


def _display_json(value, indent=""):
    """Match json.dumps(indent=2, ensure_ascii=False) for native JSON values.

    JSONEncoder.iterencode still quotes an entire string at once. Escape
    slices of a long field before encoding, so one page never needs its tail.
    """
    if isinstance(value, str):
        if len(value) <= 8192:
            yield json.encoder.encode_basestring(value)
        else:
            yield '"'
            for start in range(0, len(value), 8192):
                yield json.encoder.encode_basestring(value[start:start + 8192])[1:-1]
            yield '"'
    elif isinstance(value, (list, dict)):
        obj = isinstance(value, dict)
        yield "{" if obj else "["
        child = indent + "  "
        items = value.items() if obj else ((None, item) for item in value)
        for index, (key, item) in enumerate(items):
            yield (",\n" if index else "\n") + child
            if obj:
                yield from _display_json(key)
                yield ": "
            yield from _display_json(item, child)
        if value:
            yield "\n" + indent
        yield "}" if obj else "]"
    else:
        yield json.dumps(value)


def _display_fragments(record):
    yield "Arguments\n"
    yield from _display_json(record["call"]["arguments"])
    yield "\n\nResult\n"
    yield from _display_json(record.get("result"))


def display_page(record, offset):
    """One byte of lookahead distinguishes a full last page from a split character."""
    limit = 32768
    page = bytearray()
    skip = offset
    for fragment in _display_fragments(record):
        chunk = fragment.encode()
        if skip >= len(chunk):
            skip -= len(chunk)
            continue
        page.extend(chunk[skip:skip + limit + 1 - len(page)])
        if len(page) > limit:
            break
        skip = 0
    if offset < 0 or not page or page[0] & 0xc0 == 0x80:
        raise ValueError("Use the offset from the previous /tool page")
    end = min(limit, len(page))
    while end < len(page) and page[end] & 0xc0 == 0x80:
        end -= 1
    return {"name": record["call"]["name"], "status": record.get("status"),
            "working_directory": record.get("working_directory", "."),
            "related_traces": record.get("related_traces", []),
            **({"requested_by": record["requested_by"]} if "requested_by" in record else {}),
            "text": page[:end].decode(), "next_offset": offset + end if end < len(page) else None}


def read_source(service, caller, arguments):
    """Read one Session tool receipt in character pages without reinserting it into every context."""
    from .context.native_source import text_page
    from .core.run_identity import registered
    from .core.store import encode

    ref = arguments["ref"]
    if set(ref) != {"kind", "path", "call"} or arguments.keys() - {"ref", "offset", "limit", "query"}:
        raise ValueError("A trace_tool ref needs path and call. Use offset, limit or query to read it.")
    offset, limit = arguments.get("offset", 0), arguments.get("limit", 8192)
    if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
        raise ValueError("Use a nonnegative offset and positive character limit")
    domain = caller["domain"]
    session_id = domain.get("session_id")
    if not session_id or domain.get("kind") == "observer" or not registered(service, session_id, caller):
        raise KeyError("No Session trace available to this Run")
    cwd = caller.get("working_directory", ".")
    record = read_turn(service, session_id, ref["path"], ref["call"], cwd=cwd)
    body = {"name": record["call"]["name"], "arguments": record["call"]["arguments"],
            "result": record.get("result")}
    page = text_page(encode(body), offset, min(limit, 32768), arguments.get("query"))
    parent = record.get("requested_by")
    return {"ref": ref, "media_type": "application/json", "offset_unit": "characters",
            "working_directory": record.get("working_directory", "."),
            **({"requested_by": {**parent, "path": model_location(parent["path"], cwd)}} if parent else {}),
            **({"related_traces": [model_location(path, cwd) for path in record["related_traces"]]}
               if record.get("related_traces") else {}), **page}
