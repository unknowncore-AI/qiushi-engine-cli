"""Expand exact native observations through Knowledge without another archive."""
from copy import deepcopy
from contextlib import closing
from heapq import merge
import json

from aros_research.core.run_identity import registered, same_owner
from aros_research.core.store import encode
from aros_research.database import connect
from aros_research.spirit.observations import SCHEMA as OBSERVATIONS_SCHEMA, project
from aros_research.storage.sql import json_text


KIND = "native_observation"
FIELDS = ("run_id", "revision", "message_id", "snapshot_id", "continuation_job_id", "content_index")


def reference(source):
    return {"kind": KIND, **{key: source[key] for key in FIELDS if key in source}}


def bind_content_refs(message, origin):
    for block in message.get("content", []):
        if block.get("type") == "source_reference":
            block["native_ref"] = reference({**origin, **block["native_ref"]})


def inherited_steps(service, context):
    """Resolve only the ancestor Steps frozen by the existing fork manifest.

    Each ancestor has its own committed boundary. Native reads below that cut
    use saved captures, never the ancestor's mutable Run tail.
    """
    if not context:
        return []
    from .history_selection import history_step_is_complete
    records, boundaries = [], {}
    for step in context.get("steps", []):
        if not history_step_is_complete(step):
            continue
        source = step.get("source", {})
        session_id = source.get("session_id") or step.get("source_session_id") or context["origin"]["session_id"]
        records.append((session_id, step))
        if session_id not in boundaries or step["ordinal"] > boundaries[session_id]["ordinal"]:
            boundaries[session_id] = step
    cuts = {}
    for session_id, boundary in boundaries.items():
        saved = service.store.one("""SELECT committed_at FROM research_steps
            WHERE id=:step AND session_id=:session AND ordinal=:ordinal AND status='committed'""",
            {"step": boundary["id"], "session": session_id, "ordinal": boundary["ordinal"]})
        if saved and saved["committed_at"]:
            cuts[session_id] = saved["committed_at"]
    return [(session_id, step, cuts[session_id]) for session_id, step in records if session_id in cuts]


def returned_branch_messages(service, context, session_id, step_id, run_id, scope, *, requested=None):
    """Select returned tools for history, or one exact message for an explicit read."""
    from aros_research.spirit.response_recovery import correction_sources
    from .file_locations import MARKER

    cut = None
    if context is not None:
        cuts = {step["id"]: step["through_event"] for step in
                context.get("input_events", {}).get(session_id, {}).get("steps", []) if step.get("through_event")}
        if step_id not in cuts:
            return {}
        cut = max(cuts.values())
    dialect = service.db.dialect
    row = service.store.one(f"""WITH RECURSIVE candidates(id) AS (
            SELECT CAST(:run AS TEXT)
            UNION SELECT r.id FROM candidates c JOIN research_runs r ON r.parent_run_id=c.id
                WHERE r.kind='branch' AND r.session_id=:session AND r.step_id=:step
        )
        SELECT b.id AS branch_id,b.receipt_message_id,b.snapshot_id,b.source_run_id,p.revision AS parent_revision,o.payload,
               r.id,r.session_id,r.step_id,r.kind,r.actor,r.parent_run_id,r.control_data
        FROM research_branches b JOIN research_runs p ON p.id=b.source_run_id AND p.session_id=b.session_id
        JOIN research_runs r ON r.id=b.run_id AND r.step_id=p.step_id AND r.session_id=b.session_id
        JOIN research_outbox o ON o.command_id='branch-result:' || b.id AND o.operation='input'
            AND o.session_id=b.session_id AND o.run_id=p.id
        WHERE b.run_id IN (SELECT id FROM candidates) AND b.session_id=:session AND b.status='merged'
            AND r.kind='branch' AND p.kind IN ('core','spirit') AND p.step_id=:step AND EXISTS (
                SELECT 1 FROM research_events e WHERE e.session_id=b.session_id
                    AND e.kind='branch_merged' AND (CAST(:cut AS BIGINT) IS NULL OR e.seq<=:cut)
                    AND {json_text(dialect, 'e.data', 'branch_id')}=b.id
                    AND {json_text(dialect, 'e.data', 'message_id')}=b.receipt_message_id)""",
        {"run": run_id, "session": session_id, "step": step_id, "cut": cut})
    if not row:
        return {}
    sources = []
    if row["parent_run_id"] and row["parent_run_id"] != row["source_run_id"]:
        sources = correction_sources(service, row)
        if not sources or sources[0]["parent_run_id"] != row["source_run_id"]:
            return {}
    sources.append(row)
    ids = {source["id"] for source in sources}
    if run_id not in ids:
        return {}
    if context is not None and not any(m.get("session_id") == session_id and m.get("source_run_id") in ids
            and m["id"] == row["receipt_message_id"] and not m.get("recipient") for m in context.get("conversation", [])):
        return {}
    wire = json.loads(row["payload"])
    if wire.get("message_id") != row["receipt_message_id"] or wire.get("role") != "user":
        return {}
    try:
        # Input delivery can append a file location notice after the handoff.
        blocks = wire["content"]
        block = blocks[-2] if blocks[-1].get("text", "").startswith(MARKER) else blocks[-1]
        receipt = json.loads(block["text"].partition("\n")[2])
    except (KeyError, IndexError, ValueError):
        return {}
    if (not isinstance(receipt, dict) or receipt.get("schema") != OBSERVATIONS_SCHEMA
            or receipt.get("branch_id") != row["branch_id"]
            or receipt.get("source_snapshot") != row["snapshot_id"] or receipt.get("run_id") != row["id"]
            or type(receipt.get("revision")) is not int or not isinstance(receipt.get("messages"), list)):
        return {}
    messages = {}
    for item in receipt["messages"]:
        if not isinstance(item, dict) or not isinstance(item.get("message_id"), str):
            return {}
        mid = item["message_id"]
        if requested is not None and requested != mid:
            continue
        if mid in messages:
            return {}
        if item.get("role") == "tool" or (item.get("role") == "assistant" and (requested or item.get("tool_calls"))):
            messages[mid] = item
        elif requested:
            return {}
    if not messages:
        return {}
    row["revision"] = receipt["revision"]
    result = {}
    for source in sources:
        owner = json.loads(source["control_data"]).get("spec") or {}
        registered_scope = owner.get("scope") or {}
        if (source["step_id"] != step_id or type(source["revision"]) is not int
                or (owner.get("domain") or {}).get("session_id") != session_id
                or any(registered_scope.get(k) != scope.get(k) for k in ("user_id", "workspace_id"))):
            return {}
        result[source["id"]] = {"revision": source["revision"], "run_id": source["id"],
                                "owner": owner, "messages": messages}
    if requested and messages[requested]["role"] == "assistant" and not messages[requested].get("tool_calls"):
        result[run_id]["handoff"] = ({"id": row["source_run_id"], "revision": row["parent_revision"]}, wire)
    return result


def _received_handoff(service, session_id, through, parent, wire):
    """A retained outbox item alone does not show that the parent saw a prose link."""
    def captures():
        # The committed parent normally contains the reply. An earlier
        # archive matters when its context changed before the Step ended.
        latest = _capture(service, session_id, parent["id"], parent["revision"], through)
        if latest:
            yield json.loads(latest["snapshot"])
        earlier = dict(parent, revision=parent["revision"] - 1) if latest else parent
        for _, snapshot in iter_snapshots(service, earlier, session_id, through=through):
            yield snapshot

    for snapshot in captures():
        received = [m for m in snapshot.get("messages", []) if m["message_id"] == wire["message_id"]]
        if received:
            return ((snapshot.get("spec") or {}).get("run_id") == parent["id"]
                    and len(received) == 1 and received[0].get("role") == "user"
                    and received[0].get("content") == wire["content"])
    return False


def returned_message(receipt, snapshot, origin, message, *, requested=None):
    """Match a saved observation to its full or compact delivery, including its original location."""
    from aros_research.source_tools import name
    from aros_research.spirit.branch_context import compact_observation

    spec = snapshot.get("spec") or {}
    sent = receipt["messages"].get(message["message_id"])
    if (not sent or spec.get("run_id") != receipt["run_id"] or not spec.get("scope") or not spec.get("domain")
            or not same_owner(spec, receipt["owner"]) or snapshot["revision"] > receipt["revision"]):
        return False
    ref = reference({"run_id": spec["run_id"], "revision": snapshot["revision"],
                     "message_id": message["message_id"]})
    if "handoff" in receipt:
        # Plain answers have their own publication. Only honor the exact link
        # supplied when a long answer or a correction attempt was compacted.
        link = {key: value for key, value in (requested or {}).items() if key != "content_index"}
        return bool(link and sent != message and compact_observation(message, name(spec), link) == sent)
    # A direct return can predate a second, pinned locator for the same revision.
    if origin and snapshot["revision"] == receipt["revision"]:
        if message == sent or compact_observation(message, name(spec), ref) == sent:
            return True
    ref.update(origin)
    bind_content_refs(message, origin)
    if sent.get("read_ref") == ref and message.get("tool_call_id"):
        return sent.get("tool_call_id") == message["tool_call_id"]
    return message == sent or compact_observation(message, name(spec), ref) == sent


def _observer_owner(service, session_id, caller, run_id):
    if caller.get("run_id") == run_id:
        return caller if registered(service, session_id, caller) else None
    dialect = service.db.dialect
    rows = service.store.all(f"""SELECT r.run_id, m.seq, m.human_user_id,
        {json_text(dialect, 'r.checkpoint', 'thread_id')} AS thread_id,
        {json_text(dialect, 'r.spec', 'scope')} AS scope, {json_text(dialect, 'r.spec', 'domain')} AS domain
        FROM research_observer_runs r JOIN research_observer_copilot_messages m
        ON m.session_id=r.session_id AND m.id=r.owner_id AND m.run_id=r.run_id
        JOIN research_observer_copilot_messages q ON q.id=m.question_id AND q.session_id=r.session_id
            AND q.actor='human' AND COALESCE(q.human_user_id,'')=COALESCE(m.human_user_id,'')
        JOIN research_observer_copilot_messages root
            ON root.id={json_text(dialect, 'r.checkpoint', 'thread_id')} AND root.session_id=r.session_id
            AND root.actor='human' AND COALESCE(root.human_user_id,'')=COALESCE(q.human_user_id,'')
        WHERE r.session_id=:session AND r.role='copilot' AND m.actor='copilot'
        AND r.run_id IN (:source,:caller) ORDER BY q.seq""",
        {"session": session_id, "source": run_id, "caller": caller.get("run_id")})
    if len(rows) != 2:
        return None
    source, current = rows
    if (source["run_id"] != run_id or not source["thread_id"] or source["thread_id"] != current["thread_id"]
            or (source["human_user_id"] or "") != (current["human_user_id"] or "")):
        return None
    owner = {"scope": json.loads(current["scope"]), "domain": json.loads(current["domain"])}
    if not same_owner(caller, owner):
        return None
    return {"scope": json.loads(source["scope"]), "domain": json.loads(source["domain"])}


def _message_selection(dialect, returned_branch, *, job=False):
    """Return the unique top-level message and the fields needed to verify its owner."""
    column = "record" if job else "snapshot"
    if dialect == "postgresql":
        root = f"CAST({column} AS json)" + ("->'snapshot'" if job else "")
        # Preserve the original JSON number spelling and member order. PostgreSQL
        # cannot extract text from JSON containing escaped NULs, even in other turns.
        catalog = ",spec->'tools'" if returned_branch else ""
        own = """AND NOT EXISTS (SELECT 1 FROM json_array_elements(spec->'messages') prefix
                 WHERE prefix->>'message_id'=:message)""" if returned_branch else ""
        return rf"""CASE WHEN strpos({column},'\u0000')>0 THEN {column} ELSE (
            SELECT CAST(json_build_array(s->'revision',spec->'run_id',spec->'scope',spec->'domain',
                                         spec->'working_directory',m{catalog}) AS text)
            FROM (SELECT {root} AS s OFFSET 0) saved
            CROSS JOIN LATERAL (SELECT s->'spec' AS spec OFFSET 0) owner
            CROSS JOIN LATERAL (SELECT value AS m, count(*) OVER () AS copies
                FROM json_array_elements(s->'messages') WHERE value->>'message_id'=:message) matching
            WHERE copies=1 {own}) END"""
    root = "$.snapshot" if job else "$"
    catalog = f", '{root}.spec.tools'" if returned_branch else ""
    # A fork needs the reader catalog to match a compact receipt, but cannot
    # claim a call copied from the input. Ignore IDs inside tool arguments.
    own = f"""AND NOT EXISTS (SELECT 1 FROM json_tree({column}, '{root}.spec.messages')
            WHERE key='message_id' AND value=:message AND instr(path, '].')=0)""" if returned_branch else ""
    return f"""json_extract({column}, '{root}.revision', '{root}.spec.run_id', '{root}.spec.scope',
        '{root}.spec.domain', '{root}.spec.working_directory',
        (SELECT CASE WHEN count(*)=1 THEN min(path) END FROM json_tree({column}, '{root}.messages')
         WHERE key='message_id' AND value=:message AND instr(path, '].')=0 {own}){catalog})"""


def _selected_snapshot(raw, *, job=False):
    if raw is None:
        return None
    selected = json.loads(raw)
    if isinstance(selected, dict):
        return selected.get("snapshot") if job else selected
    revision, owner, scope, domain, cwd, message, *tools = selected
    if message is None:
        return None
    spec = {"run_id": owner, "scope": scope, "domain": domain, "working_directory": cwd or "."}
    if tools:
        spec["tools"] = tools[0] or []
    return {"revision": revision, "messages": [message], "spec": spec}


def _saved_snapshot(db, run_id, job_id, *, message_id=None, returned_branch=False):
    if message_id is not None:
        selection = _message_selection(db.dialect, returned_branch, job=True)
        row = db.execute(f"""SELECT {selection} AS selected FROM continuation_jobs
            WHERE run_id=:run AND job_id=:job""",
            {"run": run_id, "job": job_id, "message": message_id}).fetchone()
        return _selected_snapshot(row["selected"], job=True) if row else None
    row = db.execute("SELECT record FROM continuation_jobs WHERE run_id=:run AND job_id=:job",
                     {"run": run_id, "job": job_id}).fetchone()
    return json.loads(row["record"]).get("snapshot") if row else None


def _ordered_jobs(db, run_id, owners):
    """Order by the source revision, breaking ties in the continuation owner's insertion order."""
    if len(owners) == 1:
        return owners.items()
    jobs, order = list(owners), []
    for offset in range(0, len(jobs), 200):
        values = {f"job{i}": value for i, value in enumerate(jobs[offset:offset + 200])}
        names = ",".join(":" + key for key in values)
        for row in db.execute(f"SELECT job_id,rowid FROM continuation_jobs "
                              f"WHERE run_id=:run AND job_id IN ({names})", {**values, "run": run_id}):
            key = row["job_id"]
            position = owners[key]
            if position is None:
                # Older requests and a crash before the first job receipt may
                # lack a cursor. Retain only their order, never all the bodies.
                position = (_saved_snapshot(db, run_id, key) or {}).get("revision")
            if position is not None:
                order.append((position, row["rowid"], key))
    return ((key, position) for position, _, key in sorted(order))


def _continuation_snapshots(service, session_id, run_id, *, revision=None, job_id=None, through=None, observer=None,
                            max_revision=None, message_id=None, returned_branch=False):
    if observer:
        owners = {job_id: None}
    else:
        values = {"session": session_id, "run": run_id, "cut": through}
        condition = ""
        saved = json_text(service.db.dialect, "job", "source_cursor", "revision")
        if service.db.dialect == "postgresql":
            saved = rf"CASE WHEN strpos(job, '\u0000') = 0 THEN {saved} END"
        if job_id is not None:
            condition = "AND id=:job"
            values["job"] = job_id
            saved = "NULL"
        elif revision is not None:
            condition = f"AND COALESCE({saved},:revision)=:revision"
            values["revision"] = str(revision)
            saved = "NULL"
        owners = {}
        for row in service.db.execute(f"""SELECT id,{saved} AS position FROM research_context_requests
            WHERE session_id=:session AND run_id=:run AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut)
            {condition}""", values):
            position = row["position"]
            owners[row["id"]] = int(position) if position and position.isdecimal() else revision
    if not owners:
        return
    # ResearchApplication uses sibling domain targets with the same storage
    # owner. Do not instantiate ContinuationService: reads must not migrate it.
    research_target = service.db.target
    target = research_target.storage.target(research_target.local_path.with_name("continuation.sqlite"), "continuation")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        return
    with closing(connect(target)) as db, db.session():
        present = (db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='continuation_jobs'").fetchone()
                   if db.dialect == "sqlite" else db.execute("SELECT to_regclass('continuation_jobs')").fetchone()[0])
        if not present:
            return
        previous = None
        for key, position in _ordered_jobs(db, run_id, owners):
            # A retry only loses its place after an earlier copy of this
            # revision passed the owner checks. Direct reads name their job.
            if max_revision is not None and position is not None:
                if position > max_revision:
                    break
                if position == previous:
                    continue
            snapshot = _saved_snapshot(db, run_id, key, message_id=message_id, returned_branch=returned_branch)
            if not snapshot or (revision is not None and snapshot.get("revision") != revision):
                continue
            spec = snapshot.get("spec", {})
            if observer and not same_owner(spec, observer):
                continue
            if spec.get("run_id") == run_id and spec.get("domain", {}).get("session_id") == session_id:
                previous = snapshot["revision"]
                yield {"continuation_job_id": key}, snapshot


def snapshots(service, run, session_id, *, through=None):
    return list(iter_snapshots(service, run, session_id, through=through))


def _capture(service, session_id, run_id, revision, through):
    return service.store.one("""SELECT id,snapshot FROM research_native_snapshots
        WHERE run_id=:run AND revision=:revision AND session_id=:session
            AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut)""",
        {"run": run_id, "revision": revision, "session": session_id, "cut": through})


def _run_snapshot(service, session_id, run_id, revision):
    return service.store.one("""SELECT snapshot FROM research_runs
        WHERE id=:run AND revision=:revision AND session_id=:session AND snapshot IS NOT NULL""",
        {"run": run_id, "revision": revision, "session": session_id})


def iter_snapshots(service, run, session_id, *, through=None, returned=None):
    """Merge sources in revision order. Decode only the winning copy of each cut."""
    organized = ((snap["revision"], origin, snap) for origin, snap in
                 _continuation_snapshots(service, session_id, run["id"], through=through, max_revision=run["revision"])
                 if snap["revision"] <= run["revision"])
    rows = service.db.execute("""SELECT id,revision,snapshot FROM research_native_snapshots
            WHERE session_id=:session AND run_id=:run AND revision<=:revision
                AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut) ORDER BY revision""",
            {"session": session_id, "run": run["id"], "revision": run["revision"], "cut": through})
    captured = ((row["revision"], {"snapshot_id": row["id"]}, row["snapshot"]) for row in rows)
    live = [(run["revision"], {}, run["snapshot"])] if through is None and run.get("snapshot") else []
    # Branch receipts identify a terminal revision which may never have been pinned separately.
    if returned:
        row = _run_snapshot(service, session_id, run["id"], returned["revision"])
        if row:
            live = [(returned["revision"], {}, row["snapshot"])]
    # For ties keep the organizer's original cut, then the pinned capture,
    # then the live Run. A fork never reads a later live tail.
    previous = None
    for revision, origin, raw in merge(organized, captured, live, key=lambda item: item[0]):
        if revision != previous:
            previous = revision
            yield origin, raw if isinstance(raw, dict) else json.loads(raw)


def _organizer_source(service, ref, caller):
    index = ref.get("source_index")
    owner = caller.get("domain", {}).get("id", "")
    if (set(ref) - {"kind", "source_index", "content_index"} or type(index) is not int or index < 1
            or not owner.startswith("continuation:")):
        raise ValueError("Use the source_index supplied by this context organizer")
    target = service.db.target
    target = target.storage.target(target.local_path.with_name("continuation.sqlite"), "continuation")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        raise KeyError("The context organizer source is unavailable")
    with closing(connect(target)) as db:
        row = db.execute("SELECT record FROM continuation_jobs "
                         "WHERE job_id=:job AND EXISTS(SELECT 1 FROM auxiliary_runs "
                         "WHERE owner=:owner AND run_id=:run)",
                         {"job": owner.removeprefix("continuation:"),
                          "owner": owner, "run": caller["run_id"]}).fetchone()
    if row is None:
        raise KeyError("The context organizer source is unavailable")
    snapshot = json.loads(row["record"])["snapshot"]
    messages, spec = snapshot["messages"], snapshot["spec"]
    if index > len(messages):
        raise KeyError("The context organizer source is unavailable")
    if (spec["scope"] != caller["scope"] or spec.get("domain", {}).get("session_id") != caller.get("domain", {}).get("session_id")):
        raise KeyError("The context organizer source belongs to a different research space")
    return spec, messages[index - 1], snapshot["revision"]


def _media(ref, spec, message):
    index = ref.get("content_index")
    if type(index) is not int or not 0 <= index < len(message.get("content", [])):
        raise ValueError("Select one saved media block with content_index")
    block = message["content"][index]
    kind = block.get("type")
    if kind != "image":
        source = block.get("source", {})
        mime = source.get("media_type", "")
        if (kind not in {"audio", "file"} or not mime.startswith(("audio/", "video/"))
                or not source.get("uri", "").startswith(f"data:{mime};base64,")):
            raise ValueError("Select a saved image or an inline audio or video recording")
    return {"ref": deepcopy(ref), "working_directory": spec.get("working_directory", "."),
            "content": [deepcopy(block)]}


def match_start(offset, match, width, limit):
    # Leave room for a sign, label or condition immediately before the match.
    return max(offset, match - max(0, limit - width) // 2)


def text_page(text, offset, limit, query=None):
    result = {"total_characters": len(text)}
    if query is not None:
        if not isinstance(query, str) or not query:
            raise ValueError("source query must be a nonempty string")
        match = text.find(query, offset)
        if match < 0:
            return {**result, "match_offset": None, "text": "", "offset": offset, "next_offset": None}
        result["match_offset"] = match
        offset = match_start(offset, match, len(query), limit)
    end = min(len(text), offset + limit)
    return {**result, "text": text[offset:end], "offset": offset,
            "next_offset": end if end < len(text) else None}


def json_fragments(value, indent=None):
    """Emit sorted compact source JSON, or indented terminal JSON in field order.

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
    elif indent is None and isinstance(value, list) and len(value) >= 128:
        # Keep the native encoder's throughput for tables. A source page
        # needs the total length, so every row has to be counted anyway.
        yield "["
        for start in range(0, len(value), 128):
            if start:
                yield ","
            yield encode(value[start:start + 128])[1:-1]
        yield "]"
    elif isinstance(value, (list, dict)):
        obj = isinstance(value, dict)
        yield "{" if obj else "["
        child = None if indent is None else indent + "  "
        items = value.items() if obj else ((None, item) for item in value)
        if obj and indent is None:
            items = sorted(items)
        for index, (key, item) in enumerate(items):
            if index:
                yield ","
            if child is not None:
                yield "\n" + child
            if obj:
                yield from json_fragments(key if isinstance(key, str) else json.dumps(key))
                yield ":" if indent is None else ": "
            yield from json_fragments(item, child)
        if value and indent is not None:
            yield "\n" + indent
        yield "}" if obj else "]"
    else:
        yield json.dumps(value)


def _blocks(value, size):
    parts, length = [], 0
    for part in json_fragments(value):
        parts.append(part)
        length += len(part)
        if length >= size:
            yield "".join(parts)
            parts, length = [], 0
    if parts:
        yield "".join(parts)


def json_page(value, offset, limit, query=None):
    """Keep the exact source length, match context and cursor without joining the document."""
    if query is not None and (not isinstance(query, str) or not query):
        raise ValueError("source query must be a nonempty string")
    total, match, tail, page = 0, None, "", []
    for block in _blocks(value, max(8192, len(query or ""))):
        start = total
        total += len(block)
        if total <= offset:
            continue
        if query is not None and match is None:
            # The first match may span blocks. Retain its possible prefix and
            # enough preceding characters to center the match in the page.
            start -= len(tail)
            block = tail + block
            position = block.find(query, max(0, offset - start))
            if position < 0:
                tail = block[-(len(query) + limit // 2):]
                continue
            match = start + position
            offset = match_start(offset, match, len(query), limit)
        if start < offset + limit:
            page.append(block[max(0, offset - start):offset + limit - start])
    end = offset + limit
    return {"total_characters": total, "text": "".join(page), "offset": offset,
            "next_offset": end if page and end < total else None,
            **({"match_offset": match} if query is not None else {})}


def _page(ref, spec, message, offset, limit, query):
    return {"ref": deepcopy(ref), "media_type": "application/json",
            "working_directory": spec.get("working_directory", "."),
            "offset_unit": "characters", **json_page(message, offset, limit, query)}


def read_source(service, ref, *, caller, offset=0, limit=65536, original=False, include_runtime=True, query=None):
    """Read one projected original, using the same character pages as Spirit sources.

    The adapter supplies the native caller spec. A Session's registered old Run
    retains access after a project move. Forks can read ancestor evidence within
    their saved Step boundary, not later work or unmerged branches. No gateway
    refresh, snapshot creation, or latest-version alias. original=True returns
    one explicitly selected saved media block.
    """
    if not isinstance(ref, dict):
        raise ValueError("Copy the complete saved observation object into ref")
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 1048576:
        raise ValueError("Use a nonnegative character offset and a read size from 1 to 1048576")
    if ref.get("kind") == KIND and "source_index" in ref:
        spec, saved, revision = _organizer_source(service, ref, caller)
        if original:
            return _media(ref, spec, saved)
        from aros_research.spirit.observations import model_messages
        message = model_messages({"run_id": spec["run_id"], "revision": revision,
                                  "messages": [saved]}, read_refs=[ref], include_runtime=include_runtime)[0]
        if "content_index" in ref:
            index = ref["content_index"]
            if type(index) is not int or not 0 <= index < len(saved.get("content", [])):
                raise KeyError(index)
            message["content"] = [message["content"][index]]
        return _page(ref, spec, message, offset, limit, query)
    directory = "continuation_job_id" in ref and "message_id" not in ref
    if (ref.get("kind") != KIND or set(ref) - {"kind", *FIELDS}
            or not isinstance(ref.get("run_id"), str) or not ref["run_id"]
            or (directory and (original or "content_index" in ref))
            or (not directory and (not isinstance(ref.get("message_id"), str) or not ref["message_id"]))
            or type(ref.get("revision")) is not int or ref["revision"] < 0
            or any(key in ref and (not isinstance(ref[key], str) or not ref[key])
                   for key in ("snapshot_id", "continuation_job_id"))
            or {"snapshot_id", "continuation_job_id"} <= set(ref)):
        raise ValueError("Select run_id, revision, message_id and optionally one snapshot_id or continuation_job_id")
    missing = KeyError(f"Native observation unavailable: {ref['run_id']} revision {ref['revision']} message {ref.get('message_id', '')}")
    run = service.store.one("SELECT session_id,step_id,kind FROM research_runs WHERE id=:run", {"run": ref["run_id"]})
    session_id = caller.get("domain", {}).get("session_id")
    if not session_id:
        raise missing
    observer = None
    if run is None:
        if caller["domain"].get("kind") != "observer" or "continuation_job_id" not in ref:
            raise missing
        observer = _observer_owner(service, session_id, caller, ref["run_id"])
        if not observer:
            raise missing
        run = {"session_id": session_id}
    current = json.loads(service.store.require("research_sessions", session_id, columns="scope")["scope"])
    scope = caller["scope"]
    if (any(scope.get(key) != current.get(key) for key in ("user_id", "workspace_id"))
            or (scope != current and not registered(service, session_id, caller))):
        raise missing

    through = returned = None
    if run["session_id"] != session_id:
        inherited = service.store.one("SELECT payload FROM research_inherited_context WHERE session_id=:session",
                                      {"session": session_id})
        if inherited and run["kind"] in {"core", "spirit", "branch"}:
            context = json.loads(inherited["payload"])
            through = next((cut for owner, step, cut in inherited_steps(service, context)
                            if owner == run["session_id"] and step["id"] == run["step_id"]), None)
        if through is None:
            raise missing
        if run["kind"] == "branch":
            sources = returned_branch_messages(service, context, run["session_id"], run["step_id"], ref["run_id"],
                                               current, requested=ref.get("message_id"))
            returned = sources.get(ref["run_id"])
            if (not returned or ref["revision"] > returned["revision"]
                    or ref.get("message_id") not in returned["messages"]):
                raise missing
    source_session = run["session_id"]
    values = {"run": ref["run_id"], "revision": ref["revision"], "session": source_session,
              "cut": through, "message": ref.get("message_id")}
    origin, snapshot = {}, None
    if "continuation_job_id" in ref:
        origin, snapshot = next(iter(_continuation_snapshots(service, source_session, ref["run_id"],
            revision=ref["revision"], job_id=ref["continuation_job_id"], through=through,
            observer=observer, message_id=ref.get("message_id"), returned_branch=bool(returned))), ({}, None))
    else:
        selection = _message_selection(service.db.dialect, bool(returned))
        pinned = "AND id=:snapshot" if "snapshot_id" in ref else ""
        saved = service.store.one(f"""SELECT id,{selection} AS selected FROM research_native_snapshots
            WHERE run_id=:run AND revision=:revision AND session_id=:session {pinned}
                AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut)""",
            {**values, "snapshot": ref.get("snapshot_id")})
        if saved is not None:
            snapshot = _selected_snapshot(saved["selected"])
            origin = {"snapshot_id": saved["id"]}
        elif not pinned:
            origin, snapshot = next(iter(_continuation_snapshots(service, source_session, ref["run_id"],
                revision=ref["revision"], through=through)), ({}, None))
            terminal = returned and ref["revision"] == returned["revision"]
            if snapshot is None and (through is None or terminal):
                live = service.store.one(f"""SELECT {selection} AS selected FROM research_runs
                    WHERE id=:run AND revision=:revision AND session_id=:session AND snapshot IS NOT NULL""", values)
                if live:
                    snapshot = _selected_snapshot(live["selected"])
    if snapshot is None:
        raise missing
    spec = snapshot.get("spec", {})
    if (snapshot.get("revision") != ref["revision"] or spec.get("run_id") != ref["run_id"]
            or spec.get("domain", {}).get("session_id") != source_session
            or any(spec.get("scope", {}).get(key) != current.get(key) for key in ("user_id", "workspace_id"))):
        raise missing
    if directory:
        entries = [{"message_id": item["message_id"], "role": item["role"],
                    **({"tools": [call["name"] for call in item["tool_calls"]]} if item.get("tool_calls") else {})}
                   for item in snapshot["messages"]]
        return _page(ref, spec, {"messages": entries}, offset, limit, query)
    messages = [message for message in snapshot.get("messages", []) if message["message_id"] == ref["message_id"]]
    if len(messages) != 1:
        raise missing
    if returned:
        # A corrected response inherits its predecessor's tools in the input.
        # Only the Run that performed a call can supply its reference.
        if any(m["message_id"] == ref["message_id"] for m in spec.get("messages", [])):
            raise missing
        observed = project({"run_id": ref["run_id"], "revision": ref["revision"], "messages": messages})["messages"]
        if not observed or not returned_message(returned, snapshot, origin, observed[0], requested=ref):
            raise missing
        if "handoff" in returned and not _received_handoff(service, source_session, through, *returned["handoff"]):
            raise missing
    resolved = reference({**ref, **origin})
    if original:
        return _media(resolved, spec, messages[0])
    message = project({"run_id": ref["run_id"], "revision": ref["revision"], "messages": messages},
                      include_runtime=include_runtime)["messages"][0]
    bind_content_refs(message, origin)
    if "content_index" in ref:
        index = ref["content_index"]
        if type(index) is not int or not 0 <= index < len(message.get("content", [])):
            raise KeyError(index)
        message["content"] = [message["content"][index]]
    return _page(resolved, spec, message, offset, limit, query)
