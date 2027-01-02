"""Session tool history over native calls and Research's saved Run ownership."""
from __future__ import annotations

import json
import posixpath
import re
from urllib.parse import unquote

from .storage.sql import json_text, read_json_metadata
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


def read(service, session_id, run_id, tool_call_id, *, offset=None, summary=False, links=True, source=None):
    owner = service.store.one("SELECT session_id,actor,kind FROM research_runs WHERE id=:run", {"run": run_id})
    if owner is None or owner["session_id"] != session_id:
        raise KeyError(run_id)
    source_reader = getattr(service.gateway, "read_tool_source", None) if source else None
    if source_reader:
        # Older Hosts ignore source_offset and return a complete receipt.
        record = source_reader(run_id, tool_call_id, *source)
        name = record["name"] if "source_page" in record else record["call"]["name"]
    elif offset is None:
        preview = getattr(service.gateway, "read_tool_summary", None) if summary else None
        record = (preview or service.gateway.read_tool_call)(run_id, tool_call_id)
        # An older Host ignores the summary query and returns the full call.
        name = record.get("record", record)["call"]["name"]
    else:
        if not 0 <= offset < 2**63:
            raise ValueError("Use the offset from the previous /tool page")
        reader = getattr(service.gateway, "read_tool_page", None)
        if reader:
            record = reader(run_id, tool_call_id, offset)
        else:
            record = service.gateway.read_tool_call(run_id, tool_call_id)
        # Hosts without display paging ignore the query. Native floating
        # point values also use this path to keep old byte offsets exact.
        if "call" in record:
            record = display_page(record, offset)
        else:
            record = {**record, "related_traces": []}
        name = record["name"]
    if not links:
        return record
    if name == "knowledge":
        traces = _knowledge_traces(service, session_id, run_id, tool_call_id)
        if traces:
            record = {**record, "related_traces": traces}
    elif name == "ttcs" and not offset:
        record = {**record, **_scaling_links(service, session_id, run_id, tool_call_id)}
    if owner["kind"] == "auxiliary":
        parent = None
        if owner["actor"] == "Knowledge":
            parent = _requested_by(service, session_id, run_id)
        elif owner["actor"].startswith("TTCS/") and not offset:
            parent = _scaling_request(service, session_id, run_id)
        if parent:
            record = {**record, "requested_by": parent}
    return record


class ScalingReceipts:
    """Share only immutable result membership across readers of one application."""

    def __init__(self):
        from collections import OrderedDict
        from threading import Lock
        self.recent = OrderedDict()
        self.lock = Lock()

    def read(self, service, row):
        from concurrent.futures import Future

        key = (row["work_id"], row["result_id"])
        with self.lock:
            pending = self.recent.get(key)
            if pending is None:
                self.recent[key] = current = Future()
            else:
                self.recent.move_to_end(key)
        if pending is not None:
            return pending.result()
        # Other assignments can proceed during the DB read. A concurrent
        # reader of the same result never needs the full collection.
        try:
            index = _scaling_index(service, row)
        except BaseException as error:
            with self.lock:
                del self.recent[key]
            current.set_exception(error)
            raise
        with self.lock:
            current.set_result(index)
            if index is None or len(index[0]) > 1024:
                del self.recent[key]
            elif len(self.recent) > 32:
                oldest = next(k for k, value in self.recent.items() if value.done())
                del self.recent[oldest]
        return index


def _scaling_index(service, row):
    saved = service.store.one("""SELECT result FROM research_support_results
        WHERE id=:result AND work_id=:work""", {"result": row["result_id"], "work": row["work_id"]})
    if not saved:
        return
    task = json.loads(saved["result"])
    if not task.get("terminal") or task.get("task_id") != row["task_id"]:
        return
    branches = task.get("branches", [])
    # Old receipts saved run_id directly. A staged branch can own several Runs.
    ids = {}
    runs = task.get("runs") or [*branches, *([task["integration"]] if task.get("integration") else [])]
    for item in runs:
        ref = item.get("trace_ref") or {}
        if ref.get("task_id", row["task_id"]) != row["task_id"]:
            continue
        target = ref.get("run_id") or item.get("run_id")
        if target:
            ids[target] = None
    return (tuple(ids), task.get("status", "unknown"), len(branches),
            sum(branch.get("status") == "completed" for branch in branches))


def _scaling_results(service, session_id, run_id, call_id=None):
    """Keep the submitted call intact. Resolve physical Runs from published work."""
    from .support_results import FINAL_RECEIPT

    params = {"session": session_id, "run": run_id}
    if call_id is not None:
        params["call"] = call_id
        selection = "w.origin_run_id=:run AND w.tool_call_id=:call"
    else:
        # Colons can occur in both IDs. A prefix only narrows the candidates.
        # The published Run reference below establishes membership.
        domain = json_text(service.db.dialect, "child.control_data", "spec", "domain", "id")
        prefix = "'ttcs:' || w.task_id || ':'"
        selection = f"""EXISTS (SELECT 1 FROM research_runs child WHERE child.id=:run
            AND child.session_id=w.session_id AND substr({domain},1,length({prefix}))={prefix})"""
    rows = service.db.execute(f"""SELECT w.task_id,w.origin_run_id,w.tool_call_id,w.id AS work_id,r.id AS result_id
        FROM research_support_work w JOIN research_support_results r ON r.work_id=w.id
        WHERE w.session_id=:session AND w.kind='ttcs' AND {selection} AND {FINAL_RECEIPT}
        ORDER BY r.created_at DESC,r.id DESC""", params)
    # Authorize the assignment again and use fresh export paths every time.
    # A continuation publishes a new result ID even for the same submission.
    for row in rows:
        index = (service.scaling_receipts.read(service, row) if service.scaling_receipts is not None
                 else _scaling_index(service, row))
        if index is None or (call_id is None and run_id not in index[0]):
            continue
        ids, status, total, completed = index
        yield row, ids, {"status": status, "total": total, "completed": completed}


_TRACE_FIELDS = ("run_id", "source_session", "target_session")


def _postgres_projection(fields, detail):
    # An escaped NUL in an active page blocks jsonb even for a finished
    # turn. Decode that export intact so opaque IDs keep their exact values.
    return rf"""CASE WHEN strpos(o.payload,'\u0000')>0 THEN o.payload ELSE
        (SELECT CAST(jsonb_build_array({fields},{detail}) AS TEXT)
         FROM (SELECT CAST(o.payload AS jsonb)->'projection' AS p OFFSET 0) saved) END"""


def _link_projection(dialect, call=None):
    """Pick a child's first published page or the parent's exact request in storage."""
    names = _TRACE_FIELDS + ("directory",)
    if dialect == "postgresql":
        fields = ",".join(f"p->'{field}'" for field in names)
        detail = """SELECT jsonb_build_array(value->'directory')
            FROM jsonb_each(p->'turns') WHERE value->>'page_available'='true'
            ORDER BY CAST(value->>'ordinal' AS bigint) LIMIT 1""" if call is None else f"""
            SELECT jsonb_build_array(t->'directory',tool->'name',position)
            FROM (SELECT p->'tools'->CAST({call} AS text) AS tool) request
            CROSS JOIN LATERAL (SELECT p->'turns'->(tool->>'turn') AS t) turn_page
            CROSS JOIN jsonb_array_elements_text(t->'tool_ids') WITH ORDINALITY ids(id,position)
            WHERE t->>'page_available'='true' AND ids.id={call} LIMIT 1"""
        return _postgres_projection(fields, f"({detail})")
    fields = ",".join(f"json_extract(o.payload,'$.projection.{field}')" for field in names)
    detail = """SELECT json_array(json_extract(value,'$.directory'))
        FROM json_each(o.payload,'$.projection.turns') WHERE json_extract(value,'$.page_available')
        ORDER BY json_extract(value,'$.ordinal') LIMIT 1""" if call is None else f"""
        SELECT json_array(json_extract(t.value,'$.directory'),json_extract(tool.value,'$.name'),ids.key+1)
        FROM json_each(o.payload,'$.projection.tools') tool
        JOIN json_each(o.payload,'$.projection.turns') t ON t.key=json_extract(tool.value,'$.turn')
        JOIN json_each(t.value,'$.tool_ids') ids ON ids.value=tool.key
        WHERE tool.key={call} AND json_extract(t.value,'$.page_available') LIMIT 1"""
    return f"json_array({fields},json(({detail})))"


def _scaling_links(service, session_id, run_id, call_id):
    result = next(_scaling_results(service, session_id, run_id, call_id), None)
    if not result:
        return {}
    _, ids, status = result
    paths = {}
    for start in range(0, len(ids), 256):
        batch = ids[start:start + 256]
        parameters = {f"r{i}": key for i, key in enumerate(batch)}
        selected = ",".join(":" + key for key in parameters)
        rows = service.db.execute(f"""SELECT child.id AS target,{_link_projection(service.db.dialect)} AS payload
            FROM research_runs child JOIN research_outbox o ON o.session_id=child.session_id
              AND o.command_id='trace-native:' || child.session_id || ':' || child.id
            WHERE child.session_id=:session AND child.id IN ({selected})
              AND child.kind='auxiliary' AND child.actor LIKE 'TTCS/%' AND o.operation='trace_export'""",
            {"session": session_id, **parameters})
        for row in rows:
            if path := _published_link(row, session_id):
                paths[row["target"]] = path
    return {"scaling_result": status, "related_traces": [paths[key] for key in ids if key in paths]}


def _scaling_request(service, session_id, run_id):
    for row, _, _ in _scaling_results(service, session_id, run_id):
        projection = _link_projection(service.db.dialect, ":call")
        parent = service.store.one(f"""SELECT parent.id AS target,{projection} AS payload FROM research_runs parent
            JOIN research_outbox o ON o.session_id=parent.session_id
              AND o.command_id='trace-native:' || parent.session_id || ':' || parent.id
            WHERE parent.session_id=:session AND parent.id=:parent AND o.operation='trace_export'""",
            {"session": session_id, "parent": row["origin_run_id"], "call": row["tool_call_id"]})
        if parent:
            return _published_link(parent, session_id, row["tool_call_id"], "ttcs")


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
    projection = _link_projection(service.db.dialect, "w.tool_call_id" if call_id is None else None)
    return service.store.all(f"""SELECT {projection} AS payload, w.tool_call_id, {target} AS target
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


def _published_link(row, session_id, call=None, name=None):
    if name and not call:
        return None
    saved = json.loads(row["payload"])
    if isinstance(saved, dict):
        index = saved.get("projection") or {}
        run, source, target = (index.get(key) for key in _TRACE_FIELDS)
        directory = index.get("directory")
        if call is None:
            turns = (t for t in index.get("turns", {}).values() if t.get("page_available"))
            turn = min(turns, key=lambda t: t["ordinal"], default=None)
            page = turn and [turn["directory"]]
        else:
            tool = index.get("tools", {}).get(call, {})
            turn = index.get("turns", {}).get(tool.get("turn"), {})
            ids = turn.get("tool_ids") or []
            if not turn.get("page_available") or call not in ids:
                return None
            page = [turn["directory"], tool.get("name"), ids.index(call) + 1]
    else:
        run, source, target, directory, page = saved
    if not page or run != row["target"] or source != session_id or target != session_id:
        return None
    path = directory + "/" + page[0] + ".md"
    if call is None:
        return path
    if page[1] == name:
        return {"kind": "trace_tool", "path": path, "call": page[2]}


def _requested_by(service, session_id, run_id):
    rows = _knowledge_edges(service, session_id, run_id)
    if len(rows) != 1:
        return None
    row, = rows
    return _published_link(row, session_id, row["tool_call_id"], "knowledge")


def _knowledge_traces(service, session_id, run_id, call_id):
    rows = _knowledge_edges(service, session_id, run_id, call_id)
    return list(dict.fromkeys(path for row in rows if (path := _published_link(row, session_id))))


def _input_projection(dialect, turn):
    """Resolve the saved input in storage. Keep two matches to detect ambiguous paths."""
    if dialect == "postgresql":
        fields = ",".join(f"p->'{field}'" for field in _TRACE_FIELDS)
        if turn:
            # Older exports have only ordinals. Do not substitute the first
            # visible Turn when the actual first Turn was never published.
            matches = """SELECT CAST(NULL AS jsonb) AS event FROM (SELECT CASE WHEN p->>'initial_turn' IS NULL THEN
                (SELECT value FROM jsonb_each(p->'turns') ORDER BY CAST(value->>'ordinal' AS bigint) LIMIT 1)
                ELSE p->'turns'->(p->>'initial_turn') END AS t) first_turn
                WHERE p->>'created_event' IS NOT NULL AND t->>'page_available'='true'
                  AND (t->>'directory') || '.md'=:page"""
        else:
            matches = """SELECT value->'event' AS event FROM jsonb_array_elements(p->'inputs')
                WHERE value->>'path'=:page AND value->>'event' IS NOT NULL
                UNION ALL SELECT CASE WHEN key!='0' THEN value->'event' END
                FROM jsonb_each(p->'contexts') WHERE value->>'path'=:page
                  AND (key='0' OR value->>'event' IS NOT NULL) LIMIT 2"""
        return _postgres_projection(fields, f"(SELECT jsonb_agg(event) FROM ({matches}) matching)")
    fields = ",".join(f"json_extract(o.payload,'$.projection.{field}')" for field in _TRACE_FIELDS)
    if turn:
        initial = "json_extract(o.payload,'$.projection.initial_turn')"
        matches = f"""SELECT NULL AS event FROM (SELECT value AS t FROM json_each(o.payload,'$.projection.turns')
            WHERE {initial} IS NULL OR key={initial}
            ORDER BY json_extract(value,'$.ordinal') LIMIT 1) first_turn
            WHERE json_extract(o.payload,'$.projection.created_event') AND json_extract(t,'$.page_available')
              AND json_extract(t,'$.directory') || '.md'=:page"""
    else:
        import sqlite3
        each = "jsonb_each" if sqlite3.sqlite_version_info >= (3, 51) else "json_each"
        matches = f"""SELECT json_extract(value,'$.event') AS event FROM {each}(o.payload,'$.projection.inputs')
            WHERE json_extract(value,'$.path')=:page AND json_extract(value,'$.event') IS NOT NULL
            UNION ALL SELECT CASE WHEN key!='0' THEN json_extract(value,'$.event') END
            FROM {each}(o.payload,'$.projection.contexts') WHERE json_extract(value,'$.path')=:page
              AND (key='0' OR json_extract(value,'$.event') IS NOT NULL) LIMIT 2"""
    return f"json_array({fields},json((SELECT json_group_array(event) FROM ({matches}) matching)))"


def _tool_projection(dialect):
    """Keep unfinished output and unrelated turns in storage when paging a saved call."""
    if dialect == "postgresql":
        fields = ",".join(f"p->'{field}'" for field in _TRACE_FIELDS)
        detail = """(SELECT jsonb_agg(jsonb_build_array(id,call,p->'tools'->call->>'turn'))
             FROM (SELECT key AS id,value->'tool_ids'->>CAST(:position AS integer) AS call
                   FROM jsonb_each(p->'turns')
                   WHERE value->>'page_available'='true' AND (value->>'directory') || '.md'=:page
                   LIMIT 2) matching)"""
        return _postgres_projection(fields, detail)
    # A Turn or call ID can contain quotes. Compare decoded keys, since older
    # SQLite JSON paths cannot address every quoted object member.
    fields = ",".join(f"json_extract(o.payload,'$.projection.{field}')" for field in _TRACE_FIELDS)
    return f"""json_array({fields},json((SELECT json_group_array(json_array(id,call,
            (SELECT json_extract(tool.value,'$.turn') FROM json_each(o.payload,'$.projection.tools') tool
             WHERE tool.key=matching.call)))
            FROM (SELECT key AS id,json_extract(value,'$.tool_ids[' || :position || ']') AS call
                  FROM json_each(o.payload,'$.projection.turns')
                  WHERE json_extract(value,'$.page_available') AND json_extract(value,'$.directory') || '.md'=:page
                  LIMIT 2) matching)))"""


def _trace_page(service, session_id, path, cwd, *, call=None):
    """Resolve a page through its acknowledged export, never through editable Markdown."""
    from .trace_files import trace_directory

    if not isinstance(path, str):
        raise ValueError("Choose a file in this Session's trace")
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
    if directory.endswith("/Inputs"):
        directory, page = directory[:-7], "Inputs/" + page
    if not directory or any(part in {"", ".", ".."} for part in relative.split("/")):
        raise ValueError("Use the path below this Session's trace directory")
    # Only registered Research Runs in the current Session are readable. An
    # inherited page or a private observer export is not such a Run.
    parameters = {"session": session_id, "directory": root + "/" + directory}
    step_filter = ""
    step = re.fullmatch(r"Step[_-]([0-9]{1,18})", directory.partition("/")[0])
    if step:
        # Select candidates before inspecting the export JSON. Context and
        # auxiliary Runs can be filed under a Step without owning a step_id.
        parameters["ordinal"] = int(step[1])
        step_filter = """AND (r.step_id IS NULL OR r.step_id=(
            SELECT id FROM research_steps WHERE session_id=:session AND ordinal=:ordinal))"""
    parameters["page"] = page
    if call is None:
        selection = _input_projection(service.db.dialect, page.startswith(("Turn_", "Turn-")))
    else:
        parameters["position"] = call - 1
        selection = _tool_projection(service.db.dialect)

    def lookup(column):
        saved = json_text(service.db.dialect, column, "projection", "directory")
        return service.store.all(f"""SELECT r.id,{selection} AS payload FROM research_runs r
            JOIN research_outbox o ON o.session_id=r.session_id
              AND o.command_id='trace-native:' || r.session_id || ':' || r.id
            WHERE r.session_id=:session {step_filter}
              AND o.operation='trace_export' AND {saved}=:directory LIMIT 2""", parameters)

    rows = read_json_metadata(service.db, lookup, "o.payload")
    missing = KeyError("No matching Run in this Session's trace")
    if len(rows) != 1:
        raise missing
    row, = rows
    payload = json.loads(row["payload"])
    if isinstance(payload, dict):
        index = payload.get("projection") or {}
        if index.get("directory") != parameters["directory"]:
            raise missing
        turns = index.get("turns", {})
        if call is None:
            first = (turns.get(index["initial_turn"]) if index.get("initial_turn") else
                     min(turns.values(), key=lambda turn: turn["ordinal"], default=None))
            if first and first.get("page_available") and page == first["directory"] + ".md" and index.get("created_event"):
                index["matches"] = [None]
            else:
                index["matches"] = [entry["event"] for entry in index.get("inputs", [])
                                    if entry.get("path") == page and entry.get("event")]
                index["matches"].extend(None if key == "0" else entry["event"]
                                        for key, entry in index.get("contexts", {}).items()
                                        if entry.get("path") == page and (key == "0" or entry.get("event")))
        else:
            index["matches"] = []
            for key, turn in turns.items():
                if turn.get("page_available") and turn["directory"] + ".md" == page:
                    ids = turn.get("tool_ids") or []
                    ident = ids[call - 1] if call <= len(ids) else None
                    owner = index.get("tools", {}).get(ident, {}).get("turn")
                    index["matches"].append((key, ident, owner))
    else:
        index = dict(zip(_TRACE_FIELDS, payload))
        index["matches"] = payload[-1] or []
    if (index.get("run_id") != row["id"] or index.get("source_session") != session_id
            or index.get("target_session") != session_id):
        raise missing
    return index


def read_input(service, session_id, path, *, run_id=None, cwd=None, offset=0, limit=8192, caller=None):
    if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
        raise ValueError("Use a nonnegative offset and positive character limit")
    limit = min(limit, 32768)
    if run_id is not None:
        # The owner's Run view can precede file export. Only the initial
        # input is addressed by Run. Later inputs need a published page.
        if path or caller is not None:
            raise ValueError("Choose a trace path or a Run")
        if not service.store.one("SELECT id FROM research_runs WHERE session_id=:session AND id=:run",
                                 {"session": session_id, "run": run_id}):
            raise KeyError("No matching Run in this Session")
        return service.gateway.read_input_page(run_id, event=None, offset=offset, limit=limit)
    index = _trace_page(service, session_id, path, cwd)
    if caller and caller["domain"].get("kind") == "research_task" and caller["run_id"] != index["run_id"]:
        # A delegated task does not inherit the other agents' assembled inputs.
        # The supplied assignment and task-specific readers govern those sources.
        raise KeyError("Choose an input from this task's own Run")
    if len(index["matches"]) != 1:
        raise KeyError("Choose the first Turn or a saved input from this Session")
    event, = index["matches"]
    if event is not None and (type(event) is not int or event < 1):
        raise KeyError("No saved event for this input")
    return service.gateway.read_input_page(index["run_id"], event=event, offset=offset, limit=limit)


def read_turn(service, session_id, path, call, *, cwd=None, offset=None, links=True, source=None):
    if type(call) is not int or call < 1:
        raise ValueError("Choose a Turn file and a call number starting at 1")
    missing = KeyError("No saved tool call at this position in the Session trace")
    if call > 2**31:
        raise missing
    index = _trace_page(service, session_id, path, cwd, call=call)
    if len(index["matches"]) != 1:
        raise missing
    (turn_id, call_id, owner), = index["matches"]
    if not call_id or owner != turn_id:
        raise missing
    return read(service, session_id, index["run_id"], call_id, offset=offset, links=links, source=source)


def _display_fragments(record):
    from .context.native_source import json_fragments
    yield "Arguments\n"
    yield from json_fragments(record["call"]["arguments"], indent="")
    yield "\n\nResult\n"
    yield from json_fragments(record.get("result"), indent="")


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
    result = record.get("result")
    return {"name": record["call"]["name"], "status": record.get("status"),
            **({"is_error": result["is_error"]} if isinstance(result, dict) and "is_error" in result else {}),
            "working_directory": record.get("working_directory", "."),
            "related_traces": record.get("related_traces", []),
            **({"requested_by": record["requested_by"]} if "requested_by" in record else {}),
            "text": page[:end].decode(), "next_offset": offset + end if end < len(page) else None}


def read_source(service, caller, arguments):
    """Read one Session tool receipt in character pages without reinserting it into every context."""
    from .context.native_source import json_page
    from .core.run_identity import registered

    ref = arguments["ref"]
    offset, limit = arguments.get("offset", 0), arguments.get("limit", 8192)
    if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
        raise ValueError("Use a nonnegative offset and positive character limit")
    domain = caller["domain"]
    session_id = domain.get("session_id")
    if not session_id or domain.get("kind") == "observer" or not registered(service, session_id, caller):
        raise KeyError("No Session trace available to this Run")
    cwd = caller.get("working_directory", ".")
    if ref["kind"] == "trace_input":
        if set(ref) != {"kind", "path"} or arguments.keys() - {"ref", "offset", "limit"}:
            raise ValueError("A trace_input ref needs a path. Use offset and limit to read it.")
        return {"ref": ref, **read_input(service, session_id, ref["path"], cwd=cwd, offset=offset,
                                        limit=limit, caller=caller)}
    if set(ref) != {"kind", "path", "call"} or arguments.keys() - {"ref", "offset", "limit", "query"}:
        raise ValueError("A trace_tool ref needs path and call. Use offset, limit or query to read it.")
    # A continuation already has the assignment links. A fresh search may
    # start at any character position and should still show the surrounding work.
    query = arguments.get("query")
    limit = min(limit, 32768)
    source = (offset, limit) if query is None and offset < 2**63 else None
    record = read_turn(service, session_id, ref["path"], ref["call"], cwd=cwd,
                       links=not offset or bool(query), source=source)
    page = record.get("source_page")
    if page is None:
        body = {"name": record["call"]["name"], "arguments": record["call"]["arguments"],
                "result": record.get("result")}
        page = json_page(body, offset, limit, query)
    parent = record.get("requested_by")
    return {"ref": ref, "media_type": "application/json", "offset_unit": "characters",
            "working_directory": record.get("working_directory", "."),
            **({"requested_by": {**parent, "path": model_location(parent["path"], cwd)}} if parent else {}),
            **({"scaling_result": record["scaling_result"]} if "scaling_result" in record else {}),
            **({"related_traces": [model_location(path, cwd) for path in record["related_traces"]]}
               if record.get("related_traces") else {}), **page}
