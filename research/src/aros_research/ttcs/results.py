"""Model-facing results; the durable Run and collection records stay intact."""
import json
from copy import deepcopy

from ._runs import Conflict, NotReady, transaction
from aros_research.storage.sql import json_int
from aros_research.workspace_layout import tool_location


def collection_ready(task):
    return (task["terminal"]
            and all(branch["events_complete"] for branch in task["branches"])
            and (not task["integration"] or task["integration"]["events_complete"])
            and all(run["events_complete"] for run in task["runs"]))


def collection_key(result, consumer_id, *, complete):
    from ._runs import digest

    result_hash = digest({"terminal_work": {
        "branches": sorted(branch["branch_id"] for branch in result["branches"]),
        "integration": result["integration"]["branch_id"] if result["integration"] else None,
        "runs": sorted(run.get("planned_run_id") or run["run_id"] for run in result["runs"]),
    }}) if complete else digest(result)
    return result_hash, "ttcs-result-" + digest([result["task_id"], consumer_id, result_hash])


RUN_READ_PROPERTIES = {
    "run_id": {"type": "string", "description": "Copy from trace_ref with revision and event_cursor."},
    "record": {"type": "string", "enum": ["snapshot", "observations", "spec"],
               "description": "Use snapshot for current messages and result, observations for tools and usage."},
    "revision": {"type": "integer", "minimum": 0},
    "event_cursor": {"type": "integer", "minimum": 0},
    "pointer": {"type": "string", "description": "JSON Pointer into the Run record. Offsets count characters."},
}
RUN_READ_DESCRIPTION = "Read with task_id and either source_id or run_id. Page with next_offset."
READ_DESCRIPTIONS = {
    "status": "Status shows progress, blockers, known usage and materials.sources.",
    "wait": "Wait returns contributions, assets and result.materials.sources or an interim update (terminal=false, work continues).",
    "read": RUN_READ_DESCRIPTION,
}
RUN_READ_INSTRUCTION = ("Use ttcs(action=read) with task_id, run_id, revision and event_cursor from trace_ref; "
    "record is snapshot, observations or spec. Page with offset/limit and next_offset, keeping the same reference.")


def reader_tool(tool, actions=("read",), *, report=False):
    from aros_research.tool_projection import project
    fields = {
        "read": {"task_id", "source_id", *RUN_READ_PROPERTIES, "block", "offset", "limit", "original"},
        "status": {"task_id"},
        "wait": {"task_id"},
    }
    result = project(tool, {action: {"fields": names, "required": {"task_id"}}
                            for action, names in fields.items()}, actions)
    schema = result["input_schema"]
    available = schema["properties"]["action"]["enum"]
    result["description"] = " ".join(READ_DESCRIPTIONS[action] for action in available)
    schema["required"] = ["action", "task_id"]
    if report:
        available.append("report")
        schema["properties"]["text"] = {"type": "string", "minLength": 1,
            "description": "Report a new finding or blocker, its conditions, evidence location and implication for Main."}
        schema["required"] = ["action"]
        result["description"] += (" Read your work, dependencies and assigned sources. "
                                  "Report each actionable finding once and continue working. The task is implicit for report.")
    return result


def report_origin(path, spec):
    """Resolve a physical Run, including a material partition, to its own contribution."""
    with transaction(path) as db:
        row = db.execute("""SELECT r.owner,r.branch_id,unit.branch_id AS logical_id
            FROM auxiliary_runs r LEFT JOIN ttcs_work_units unit
              ON r.owner='ttcs:' || unit.task_id AND r.branch_id=unit.unit_id
            WHERE r.run_id=:run""", {"run": spec["run_id"]}).fetchone()
    if (row is None or not row["owner"].startswith("ttcs:")
            or spec["domain"]["id"] != row["owner"] + ":" + row["branch_id"]):
        raise ValueError("Only the assigned Scaling branch can report to Main")
    return row["owner"].removeprefix("ttcs:"), row["logical_id"] or row["branch_id"]


def prepare_reader(branch):
    """Extend already authorized reads only in a new Run's copied tool catalog."""
    if "ttcs" not in branch.get("external_tools", []):
        return branch
    tools = []
    for tool in branch["tools"]:
        schema = tool.get("input_schema", {})
        properties = schema.get("properties", {})
        if (tool["name"] == "ttcs" and "read" in properties.get("action", {}).get("enum", [])
                and (not RUN_READ_PROPERTIES.keys() <= properties.keys() or "source_id" in schema.get("required", []))):
            tool = {**tool, "description": tool.get("description", "") + " " + RUN_READ_DESCRIPTION,
                    "input_schema": {**schema, "properties": {**properties, **RUN_READ_PROPERTIES},
                                     "required": [key for key in schema.get("required", []) if key != "source_id"]}}
        tools.append(tool)
    return {**branch, "tools": tools}


def has_run_reader(branch):
    if "ttcs" not in branch.get("external_tools", []):
        return False
    for tool in branch["tools"]:
        schema = tool.get("input_schema", {})
        properties = schema.get("properties", {})
        if (tool["name"] == "ttcs" and "read" in properties.get("action", {}).get("enum", [])
                and "source_id" not in schema.get("required", [])
                and ("run_id" in properties or schema.get("additionalProperties", True) in (True, {}))):
            return True
    return False


def trace_ref(task_id, value):
    if not value.get("run_id"):
        return None
    return {"kind": "ttcs_run", "task_id": task_id, "run_id": value["run_id"],
            "revision": value.get("revision", 0), "event_cursor": value.get("event_cursor", 0)}


def result_view(task_id, value, *, preserve_empty_text=False, compact_assets=True, directories=None):
    result = {key: deepcopy(value[key]) for key in (
        "branch_id", "role", "stage", "status", "content", "preview", "error", "partial",
        "waiting_reason", "events_complete", "native_created", "working_directory",
    ) if key in value}
    if value.get("logical_branch_id") and value["logical_branch_id"] != value.get("branch_id"):
        result["logical_branch_id"] = value["logical_branch_id"]
    if not preserve_empty_text and "content" in result:
        result["content"] = [block for block in result["content"]
                             if block.get("type") != "text" or block.get("text") != ""]
    if "assets" in value:
        result["assets"] = _assets(value["assets"]) if compact_assets else [_asset(asset) for asset in value["assets"]]
    for block in result.get("content", []):
        if block.get("type") in {"image", "audio", "file"} and isinstance(block.get("source"), dict):
            block["source"] = _asset(block["source"])
    result["trace_ref"] = deepcopy(value.get("trace_ref")) or trace_ref(task_id, value)
    run_id = value.get("run_id") or (result["trace_ref"] or {}).get("run_id")
    directory = (directories or {}).get(run_id, value.get("_working_directory"))
    if directory is not None:
        result["working_directory"] = tool_location(directory if directory != "." else "")
    return result


def _asset(value):
    return {key: deepcopy(item) for key, item in value.items()
            if key in {"uri", "media_type", "size_bytes"} and
            not (key == "uri" and str(item).startswith("data:"))}


def _assets(values):
    result = {}
    for index, value in enumerate(values):
        uri = value.get("uri", "")
        if uri.startswith("execution://") and uri.rsplit("/", 1)[-1] in {"stdout", "stderr"}:
            continue
        key = uri if uri else index
        asset = _asset(value)
        result[key] = ({name: item for name, item in result[key].items() if asset.get(name) == item}
                       if key in result else asset)
    return list(result.values())


def material_view(materials):
    sources = []
    for item in materials["sources"]:
        source = item["ref"]["source"]
        sources.append({"source_id": item["source_id"], "blocks": item["blocks"],
                        **{key: source[key] for key in ("path", "kind", "title") if isinstance(source.get(key), str)}})
    return {"state": materials["state"], "sources": sources,
            **({"error": materials["error"]} if materials.get("error") else {})}


def reported_branches(messages):
    """Track handoffs in this reader's own closed tool exchanges."""
    waits = {call["tool_call_id"]: call["arguments"].get("task_id")
             for message in messages if message["role"] == "assistant"
             for call in message.get("tool_calls", ()) if call.get("name") == "ttcs"
             and isinstance(call.get("arguments"), dict) and call["arguments"].get("action") == "wait"}
    if not waits:
        return set()
    reported = set()
    for message in messages:
        task_id = waits.get(message.get("tool_call_id"))
        if not task_id or message["role"] != "tool" or not message.get("content"):
            continue
        try:
            receipt = json.loads(message["content"][0].get("text", ""))
        except (ValueError, RecursionError):
            continue
        result = receipt.get("result", receipt) if isinstance(receipt, dict) else None
        if not isinstance(result, dict) or result.get("task_id") != task_id:
            continue
        # A previous integration becomes a branch when the task is extended.
        items = result.get("completed_branches", result.get("branches", ()))
        for branch in (*items, result.get("integration")):
            if not branch or branch.get("status", "completed") != "completed" or not branch.get("events_complete", True):
                continue
            ref = branch.get("trace_ref") or {}
            if ref.get("task_id") == task_id and ref.get("run_id"):
                reported.add(ref["run_id"])
    return reported


def branch_update(task, messages, *, organized=()):
    """Expose finished contributions without collecting the unfinished assignment."""
    if task["terminal"]:
        return None
    completed = []
    for branch in task["branches"]:
        if (branch["status"] != "completed" or not branch.get("run_id")
                or not branch["events_complete"] or branch.get("partial")):
            continue
        assets = _assets(branch.get("assets", []))
        if not assets and not any(block.get("type") != "text" or block.get("text")
                                  for block in branch.get("content", ())):
            continue
        completed.append({"branch_id": branch["branch_id"], "role": branch["role"],
                          "trace_ref": trace_ref(task["task_id"], branch),
                          **({"assets": assets} if assets else {})})
    if completed:
        seen = reported_branches(messages).union(organized)
        fresh = [item for item in completed if item["trace_ref"]["run_id"] not in seen]
        if fresh:
            return {"task_id": task["task_id"], "terminal": False, "completed_branches": fresh,
                    "read": "Use ttcs read with task_id, run_id, revision and event_cursor from trace_ref. "
                            "Use pointer /result/content for text. Remaining work continues."}


def status_view(task):
    """Expose progress and known costs without copying branch answers or tool records."""
    def progress(branch):
        item = {key: branch[key] for key in (
            "branch_id", "role", "status", "waiting_reason", "error", "partial", "events_complete",
            "completed_parts", "work_units", "usage",
        ) if branch.get(key) is not None}
        item["trace_ref"] = trace_ref(task["task_id"], branch)
        return item

    usage = dict(task["usage"])
    if "total_tokens" not in usage:
        # A material branch can comprise several separately billed Runs.
        items = task["runs"] if "materials" in task else [
            *task["branches"], *([task["integration"]] if task.get("integration") else [])]
        known = [tokens for item in items if type(tokens := item["usage"].get("total_tokens")) is int]
        if known:
            usage["known_total_tokens"] = sum(known)
    return {"task_id": task["task_id"], "status": task["status"], "terminal": task["terminal"],
            "branches": [progress(branch) for branch in task["branches"]],
            "integration": progress(task["integration"]) if task.get("integration") else None,
            "usage": usage}


def task_view(value, *, preserve_empty_text=False, compact_assets=True, directories=None):
    options = dict(preserve_empty_text=preserve_empty_text, compact_assets=compact_assets, directories=directories)
    if "receipt_id" in value or ("task_id" not in value and isinstance(value.get("result"), dict)):
        # An explicit wait returns the collection's token totals once. Keep
        # background deliveries and retained contribution identities unchanged.
        task = value["result"]
        result = task_view(task, **options)
        if task.get("usage"):
            result["usage"] = deepcopy(task["usage"])
        return {"result": result}
    task_id = value["task_id"]
    return {**{key: deepcopy(value[key]) for key in ("task_id", "goal", "status", "terminal", "input_delivery") if key in value},
            "branches": [result_view(task_id, branch, **options)
                         for branch in value["branches"]],
            "integration": result_view(task_id, value["integration"], **options)
                           if value.get("integration") else None,
            "runs": [result_view(task_id, run, **options)
                     for run in value.get("runs", [])]}


def _run_refs(runs):
    return {ref["run_id"]: ref for run in runs if (ref := run.get("trace_ref"))}


def _answers(task):
    refs = _run_refs(task.get("runs", []))

    def resolve(item):
        ref = item and item.get("trace_ref")
        if ref and ref["kind"] == "run" and ref["run_id"] in refs:
            return {**item, "trace_ref": refs[ref["run_id"]]}
        return item

    return [resolve(item) for item in task.get("branches", [])], resolve(task.get("integration"))


def same_task_view(left, right):
    if left == right:
        return True
    if not left.get("runs") or not right.get("runs"):
        return False
    if any("logical_branch_id" in run for run in left["runs"]):
        left, right = right, left
    return left == {**right, "runs": [{k: v for k, v in run.items() if k != "logical_branch_id"}
                                      for run in right["runs"]]}


def _only_reference_changed(old, item, updated_refs):
    ref = item.get("trace_ref") or {}
    if (not old or ref.get("kind") != "ttcs_run" or updated_refs.get(ref["run_id"]) != ref
            or item.get("status") != "completed" or item.get("partial") or not item.get("events_complete")
            or not item.get("content") or any(block.get("type") != "text" for block in item["content"])):
        return False
    previous = old.get("trace_ref") or {}
    earlier = {**ref, "revision": previous.get("revision"), "event_cursor": previous.get("event_cursor")}
    return old == {**item, "trace_ref": earlier}


def changes_since(task, previous):
    """Project additions for this recipient without changing either receipt."""
    def changed(items, prior, updated_refs=None):
        earlier = {item["branch_id"]: item for item in prior}
        for item in items:
            old = earlier.get(item["branch_id"])
            if old and item.get("stage") == "answer" and old.get("stage") in (None, "integration"):
                run_id = (item.get("trace_ref") or {}).get("run_id")
                if "stage" not in old or (run_id and run_id == (old.get("trace_ref") or {}).get("run_id")):
                    old = {**old, "stage": "answer"}
            if old and "logical_branch_id" not in old and "logical_branch_id" in item:
                old = {**old, "logical_branch_id": item["logical_branch_id"]}
            if old != item and not (updated_refs and _only_reference_changed(old, item, updated_refs)):
                yield item

    branches, integration = _answers(task)
    prior, prior_integration = _answers(previous)
    if prior_integration:
        prior.append(prior_integration)
    runs = list(changed(task.get("runs", []), previous.get("runs", [])))
    refs = _run_refs(runs)
    if integration and (integration == prior_integration or _only_reference_changed(prior_integration, integration, refs)):
        integration = None
    # Compare the exact references, retaining a branch's compact link only
    # when this same delivery also carries the corresponding observation.
    changed_ids = {item["branch_id"] for item in changed(branches, prior, refs)}
    replies = [item if (item.get("trace_ref") or {}).get("run_id") in refs else resolved
               for item, resolved in zip(task.get("branches", []), branches) if resolved["branch_id"] in changed_ids]
    return {**task, "branches": replies, "runs": runs, "integration": integration}


def first_delivery(view):
    """Share the initial text allowance across independent answers, never the saved records."""
    from aros_research.context.measurement import text_size

    task = view.get("result", view)
    task["branches"], task["integration"] = _answers(task)
    branches = task["branches"]
    if not task.get("terminal") or task.get("integration") or len(branches) < 2:
        return view

    # Partial work can come from messages rather than the final result.
    texts = []
    for branch in branches:
        blocks = branch.get("content", [])
        if (branch.get("status") == "completed" and not branch.get("partial") and branch.get("trace_ref")
                and len(blocks) == 1 and blocks[0].get("type") == "text"):
            texts.append((branch, blocks[0]["text"]))

    remaining = 2000
    projected = any("preview" in branch for branch in branches)
    if not projected and sum(len(text.encode()) for _, text in texts) > remaining:
        sizes = sorted(((text_size(text), branch, text) for branch, text in texts), key=lambda item: item[0])
        excess = sum(size for size, _, _ in sizes) - remaining
        candidates = []
        for index, (size, branch, text) in enumerate(sizes):
            share = remaining // (len(sizes) - index)
            if size <= share:
                remaining -= size
                continue
            # Show whole passages as a preview. Leave an indivisible argument inline.
            body = text.strip()
            divider = "\n\n" if body.count("\n\n") >= 2 else "\n"
            opening, _, rest = body.partition(divider)
            middle, _, closing = rest.rpartition(divider)
            if not middle:
                continue
            # A Markdown heading alone conveys no finding. Keep the first paragraph with it.
            if opening.startswith("#") and "\n" not in opening:
                lead, _, tail = middle.partition(divider)
                if not tail.strip():
                    continue
                opening += divider + lead
            excerpt_size = text_size(opening) + text_size(closing)
            if excerpt_size > share:
                continue
            preview = {"opening": opening, "closing": closing, "characters": len(text)}
            candidates.append((size - excerpt_size, branch, preview))
            remaining -= share
        # Each preview costs the reader a separate lookup. Use the fewest
        # eligible previews that bring the combined text within its allowance.
        for saved, branch, preview in sorted(candidates, key=lambda item: item[0], reverse=True):
            if excess <= 0:
                break
            branch["preview"] = preview
            del branch["content"]
            projected = True
            excess -= saved
    if projected:
        task["expand"] = ("Previews omit part of the argument. Before relying on one, use ttcs(action=read) with its "
                          "trace_ref, record=snapshot and pointer=/result/content. Follow next_offset.")
        # The answer Run is already identified on the branch. Keep distinct material partitions.
        answers = {branch["trace_ref"]["run_id"] for branch in branches if branch.get("trace_ref")}
        task["runs"] = [item for item in task["runs"] if item.get("stage") != "answer"
                        or (item.get("trace_ref") or {}).get("run_id") not in answers]
    return view


def evidence(task_id, value, contribution, *, directories=None, compact_assets=True):
    return {"contribution": contribution, **{key: item for key, item in result_view(
            task_id, value, directories=directories, compact_assets=compact_assets).items()
            if key in {"role", "status", "content", "assets", "usage", "error", "partial",
                       "waiting_reason", "events_complete", "trace_ref", "working_directory"}}}


def legacy_evidence(value, contribution):
    return {"contribution": contribution, **{key: value.get(key) for key in
            ("role", "status", "content", "assets", "tool_results", "error")}}


def _published_content(db, task_id, run_id, revision, event_cursor):
    if db.dialect == "postgresql":
        branches = r"""json_to_record(CAST(replace(c.receipt, '\u', '\u005cu') AS json)->'result')
            AS task(branches JSON, integration JSON)
            CROSS JOIN LATERAL (SELECT value FROM json_array_elements(task.branches)
                UNION ALL SELECT task.integration WHERE task.integration IS NOT NULL) answer
            CROSS JOIN json_to_record(answer.value)
            AS b(run_id TEXT, status TEXT, events_complete BOOLEAN, partial BOOLEAN,
                 revision BIGINT, event_cursor BIGINT, content JSON)"""
        content = r"replace(CAST(b.content AS TEXT), '\u005cu', '\u')"
        matches = """b.run_id=:run AND b.status='completed'
            AND b.events_complete AND NOT COALESCE(b.partial,false) AND b.revision=:revision AND b.event_cursor=:cursor"""
    else:
        branches = """json_each(json_insert(json_extract(c.receipt,'$.result.branches'),'$[#]',
            json_extract(c.receipt,'$.result.integration'))) b"""
        content = "json_extract(b.value,'$.content')"
        matches = """json_extract(b.value,'$.run_id')=:run AND json_extract(b.value,'$.status')='completed'
            AND json_extract(b.value,'$.events_complete')=1 AND COALESCE(json_extract(b.value,'$.partial'),0)=0
            AND json_extract(b.value,'$.revision')=:revision AND json_extract(b.value,'$.event_cursor')=:cursor"""
    return db.execute(f"""SELECT {content} AS content FROM ttcs_collections c CROSS JOIN {branches}
        WHERE c.task_id=:task AND {matches}
        LIMIT 1""", {"task": task_id, "run": run_id, "revision": revision, "cursor": event_cursor}).fetchone()


def read_run(path, task_id, run_id, *, record="snapshot", revision=None, event_cursor=None,
             pointer=None, offset=0, limit=16384):
    """Page stored JSON directly, or select a node from just the requested record."""
    if record not in ("snapshot", "observations", "spec"):
        raise ValueError("record must be snapshot, observations or spec")
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 65536:
        raise ValueError("offset must be nonnegative and limit between 1 and 65536")
    for name, value in (("revision", revision), ("event_cursor", event_cursor)):
        if value is not None and (type(value) is not int or value < 0):
            raise ValueError(name + " must be a nonnegative integer")
    if pointer is not None and (not isinstance(pointer, str) or pointer and not pointer.startswith("/")):
        raise ValueError("pointer must be an empty string or a JSON Pointer starting with /")
    selection = record if pointer else f"substr({record},:start,:length)"
    size = "0" if pointer else f"length({record})"
    # Both stores cap text below the signed 32-bit end position used by substr.
    # Past that point still check ownership and version, then return an empty page.
    end = 2**31 - 1
    start = min(offset + 1, end)
    with transaction(path) as db:
        version = json_int(db.dialect, 'control_data', 'snapshot', 'revision')
        pinned_content = (record == "snapshot" and revision is not None and event_cursor is not None
                          and (pointer == "/result/content" or (pointer or "").startswith("/result/content/")))
        if record == "snapshot" and pointer and pointer.startswith("/result/"):
            if db.dialect == "postgresql":
                selection = r"""CASE WHEN strpos(snapshot, '\u0000') = 0
                    THEN COALESCE('{"result":' || CAST(CAST(snapshot AS json)->'result' AS TEXT) || '}', snapshot)
                    ELSE snapshot END"""
            else:
                selection = "json_remove(snapshot,'$.messages','$.spec')"
        if pinned_content:
            selection = f"CASE WHEN COALESCE({version},0)=:revision AND cursor=:cursor THEN {selection} END"
        row = db.execute(f"""SELECT run_id,cursor,{version} AS revision,
            {size} AS size,{selection} AS text
            FROM auxiliary_runs WHERE owner=:owner AND run_id=:run""",
            {"owner": "ttcs:" + task_id, "run": run_id, "start": start, "length": min(limit, end - start),
             "revision": revision, "cursor": event_cursor}).fetchone()
        if pinned_content and row is not None and (revision != (row["revision"] or 0) or event_cursor != row["cursor"]):
            saved = _published_content(db, task_id, run_id, revision, event_cursor)
            if saved and saved["content"] is not None:
                row = {"run_id": run_id, "cursor": event_cursor, "revision": revision, "size": 0,
                       "text": '{"result":{"content":' + saved["content"] + '}}'}
    if row is None:
        raise KeyError(run_id)
    if revision is not None and revision != (row["revision"] or 0):
        raise Conflict("Run revision changed; read the current task's trace_ref")
    if event_cursor is not None and event_cursor != row["cursor"]:
        raise Conflict("Run observations changed; read the current task's trace_ref")
    if row["text"] is None:
        raise NotReady("The Run snapshot has not been observed yet")
    size, text = row["size"], row["text"]
    if pointer:
        from aros_research.knowledge.structured import select
        value = select(json.loads(text), pointer)
        text = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, separators=(",", ":"))
        size, text = len(text), text[offset:offset + limit]
    return {"ref": trace_ref(task_id, {**dict(row), "revision": row["revision"] or 0, "event_cursor": row["cursor"]}),
            "record": record, **({"pointer": pointer} if pointer is not None else {}),
            "offset": offset, "total_characters": size, "range_unit": "characters",
            "next_offset": offset + limit if offset + limit < size else None,
            "content": [{"type": "text", "text": text}]}
