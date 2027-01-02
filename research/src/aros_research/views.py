"""Bounded product views over research-owned records, without execution side effects."""
from __future__ import annotations

from contextlib import contextmanager, nullcontext
import json

from sqlalchemy.exc import DataError

from . import outputs
from .storage.sql import json_array_length, json_text


@contextmanager
def read_snapshot(db):
    with db.transaction() if not db.in_transaction else nullcontext():
        yield


def decode(row, *fields):
    result = dict(row)
    result.pop("trace_record", None)
    for field in fields:
        if result.get(field) is not None:
            result[field] = json.loads(result[field])
    if "content" in fields:
        for field in ("sources", "conversation_anchor"):
            if isinstance(result.get(field), str):
                result[field] = json.loads(result[field])
    return result


def _conversation_text(dialect):
    # Search visible source text, not JSON keys, encoded media, or native metadata.
    if dialect == "postgresql":
        return """(SELECT string_agg(CASE block->>'type'
            WHEN 'text' THEN block->>'text' WHEN 'audio' THEN block->>'transcript' END,
            chr(10) ORDER BY ordinal)
            FROM jsonb_array_elements(CAST(m.content AS jsonb)) WITH ORDINALITY AS blocks(block,ordinal))"""
    return """(SELECT group_concat(readable,char(10)) FROM (
        SELECT CASE json_extract(value,'$.type')
            WHEN 'text' THEN json_extract(value,'$.text')
            WHEN 'audio' THEN json_extract(value,'$.transcript') END AS readable
        FROM json_each(m.content) ORDER BY CAST(key AS INTEGER)))"""


def _reused_publication(service, session_id, step_id):
    from .spirit.boundary import latest_review_sql, outcome_id_sql

    published = json_text(service.db.dialect, "c.result", "published_message_id")
    return service.store.one(f"""SELECT r.id AS run_id, m.id AS published_message_id
        FROM research_runs r JOIN research_commands c ON c.id={outcome_id_sql("r.id")}
        JOIN research_messages m ON m.id={published} AND m.session_id=r.session_id AND m.step_id=r.step_id
        WHERE r.id=({latest_review_sql(":step")}) AND r.session_id=:session AND c.operation='spirit_completion'
        AND m.kind='communication' AND m.recipient IS NULL""", {"session": session_id, "step": step_id})


def _conversation_status(service, session_id):
    # Reply progress needs these flags. Avoid reloading the entire tool set,
    # goal and instructions on each scroll or message lookup.
    row = service.store.one("SELECT paused,cancelled FROM research_sessions WHERE id=:id", {"id": session_id})
    if row is None:
        raise KeyError(session_id)
    return row


def conversation(service, session_id, *, before=None, after=None, limit=80, message_ids=None, query=None,
                 publication_run_id=None, response_step_id=None, include_work=True, include_selections=False,
                 defer_work=False):
    if limit < 1 or limit > 1000:
        raise ValueError("Page size must be between 1 and 1000")
    if before is not None and after is not None:
        raise ValueError("Select either before or after for a conversation page")
    if response_step_id is not None and (not response_step_id.strip() or message_ids is not None
                                         or publication_run_id is not None):
        raise ValueError("Select one response Step or a message reference")
    if publication_run_id is not None and (not publication_run_id.strip() or not message_ids
                                            or len(message_ids) != 1 or not message_ids[0].strip()):
        raise ValueError("A publication lookup requires one Run and one message reference")
    if message_ids is not None:
        if before is not None or after is not None:
            raise ValueError("Select message IDs or a conversation page cursor")
        message_ids = list(dict.fromkeys(message_ids))
        if len(message_ids) > limit:
            raise ValueError("Requested message IDs exceed the page limit")
    session = _conversation_status(service, session_id)
    if publication_run_id is not None:
        from .spirit.publication import _published
        run = service.store.one("""SELECT id, session_id, kind, actor, step_id, parent_run_id
            FROM research_runs WHERE id=:run AND session_id=:session""",
            {"run": publication_run_id, "session": session_id})
        published = _published(service, run, message_ids[0], include_recovery=True) if run else None
        message_ids = [published["id"]] if published else []
    params = {"session": session_id, "limit": limit + 1}
    condition = "m.session_id=:session"
    if response_step_id is not None:
        # The closing review can cite a message without attaching new files.
        reused = _reused_publication(service, session_id, response_step_id)
        params["reused"] = reused["published_message_id"] if reused else None
        publisher = json_text(service.db.dialect, "o.request", "source_run_id")
        condition += f""" AND m.step_id=:response_step AND m.actor IN (s.role,'SessionSpirit')
            AND ((m.kind='response' AND (m.source_run_id IS NULL
                OR (m.actor=s.role AND m.source_run_id=s.run_id)
                OR (m.actor='SessionSpirit' AND EXISTS (
                    SELECT 1 FROM research_runs r WHERE r.id=m.source_run_id AND r.kind='spirit'
                    AND r.session_id=m.session_id AND r.step_id=m.step_id AND r.actor=m.actor))))
              OR (m.kind='communication' AND (m.id=:reused OR EXISTS (
                SELECT 1 FROM research_commands o JOIN research_runs r ON r.id={publisher}
                WHERE o.id=:output_prefix || m.id AND o.operation=:operation
                AND r.session_id=m.session_id AND r.step_id=m.step_id AND r.kind='spirit'))))"""
        params.update(response_step=response_step_id, output_prefix=outputs.PREFIX, operation=outputs.OPERATION)
    if query:
        readable = _conversation_text(service.db.dialect)
        contains = "strpos" if service.db.dialect == "postgresql" else "instr"
        condition += f" AND {contains}({readable},:query)>0"
        params["query"] = query
    if message_ids is not None:
        params.update({f"message_{index}": value for index, value in enumerate(message_ids)})
        selected = ",".join(f":message_{index}" for index in range(len(message_ids)))
        condition += f" AND m.id IN ({selected})" if message_ids else " AND 1=0"
    if before is not None:
        condition += " AND m.seq<:before"
        params["before"] = before
    if after is not None:
        condition += " AND m.seq>:after"
        params["after"] = after
    ascending = after is not None or message_ids is not None
    order = "ASC" if ascending else "DESC"
    from .spirit.reply_view import query as reply_query, message as reply_message
    reply_columns, reply_joins = reply_query(service.db.dialect)
    rows = service.db.execute(f"""SELECT m.*,s.ordinal AS step_ordinal,{reply_columns}
        FROM research_messages m {reply_joins}
        LEFT JOIN research_steps s ON s.id=m.step_id AND s.session_id=m.session_id
        WHERE {condition} ORDER BY m.seq {order} LIMIT :limit""", params).fetchall()
    more = len(rows) > limit
    items = [reply_message(session, decode(row, "content")) for row in rows[:limit]]
    items = outputs.messages(service, items)
    from .spirit.publication_view import messages as published_messages
    items = published_messages(service, items, include_selections=include_selections)
    if not defer_work:
        from .work_views import messages as message_work
        items = message_work(service, session_id, items, include_work=include_work)
    if not ascending:
        items.reverse()
    page = {"items": items, "has_more": more,
            "next_before": items[0]["seq"] if items else before,
            "next_after": items[-1]["seq"] if items else after}
    if publication_run_id is not None:
        page["publication_run_id"] = publication_run_id
    return page


def conversation_outline(service, session_id, *, before=None, limit=80):
    """Human message landmarks; read full content only when a landmark is selected."""
    if limit < 1 or limit > 1000:
        raise ValueError("Page size must be between 1 and 1000")
    _conversation_status(service, session_id)
    params = {"session": session_id, "limit": limit + 1}
    condition = "m.session_id=:session AND m.actor='human' AND m.kind!='mode_revision'"
    if before is not None:
        condition += " AND m.seq<:before"
        params["before"] = before
    text = _conversation_text(service.db.dialect)
    rows = service.db.execute(f"""SELECT m.id,m.seq,substr({text},1,180) AS label
        FROM research_messages m WHERE {condition} ORDER BY m.seq DESC LIMIT :limit""", params).fetchall()
    items = [{"id": row["id"], "seq": row["seq"], "label": " ".join((row["label"] or "").split())}
             for row in reversed(rows[:limit])]
    return {"items": items, "has_more": len(rows) > limit,
            "next_before": items[0]["seq"] if items else before}


def progress(service, session_id, *, events_after=None):
    """Read current work and optionally a page of its events in one transaction."""
    return progress_pages(service, [(session_id, events_after)])[0]


def progress_pages(service, requests):
    from .core.status import update_activity
    with read_snapshot(service.db):
        sessions = {sid: {"id": sid} for sid, _ in requests}
        update_activity(service, sessions.values(), include_session=True)
        pages = []
        for session_id, after in requests:
            page = sessions[session_id].copy()
            if after is not None:
                page["event_page"] = service._event_page(session_id, after=after)
            pages.append(page)
        return pages


def positions(service, session_id):
    row = service.store.one("""SELECT
        (SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session) AS last_event_seq,
        (SELECT COALESCE(MAX(seq),0) FROM research_messages WHERE session_id=:session) AS last_message_seq
        FROM research_sessions WHERE id=:session""", {"session": session_id})
    if row is None:
        raise KeyError(session_id)
    return row


def _decisions(service, session_id):
    from .core.decisions import records
    return records(service, service.store.all(
        "SELECT * FROM research_decisions WHERE session_id=:session ORDER BY created_at,id", {"session": session_id}))


def watch(service, session_id):
    """Inline clients page publications separately and follow concurrent replies."""
    from . import trace_history, trace_views
    with read_snapshot(service.db):
        session = progress(service, session_id)
        session.update(positions(service, session_id))
        session["decisions"] = _decisions(service, session_id)
        session["deleted_at"] = service.lifecycle.get("session", session_id)["deleted_at"]
        values = {"session": session_id}
        snapshot = f"COALESCE(trace_snapshot,{json_text(service.db.dialect, 'control_data', 'snapshot')})"
        replies = service.store.all(f"""SELECT id,actor,kind,status,consumed,
            {json_text(service.db.dialect, snapshot, 'waiting_reason')} AS waiting_reason
            FROM research_runs WHERE session_id=:session AND kind IN ('core','spirit','dialogue','branch')
            AND (consumed=0 OR status NOT IN ('completed','failed','cancelled')) ORDER BY created_at,id""", values)
        main = session["main_run"]
        if main and main["step_number"] is None:
            # Step 0 can be inherited from a parent, including in old Sessions.
            directory = trace_views.directory(service, session_id, lineage=[main["id"]])
            places = trace_history.locations(directory)
            for run in replies:
                if run["id"] == main["id"]:
                    run["location"] = places[run["id"]]
                    run["purpose"] = next(row["purpose"] for row in directory if row["id"] == run["id"])
        session["runs"] = replies
        if session["status"] == "budget_exhausted":
            # Distinguish a session or loop step limit from a token stop.
            session["steps"] = service.store.all(
                "SELECT status,loop_id FROM research_steps WHERE session_id=:session", values)
            session["loops"] = service.store.all(
                "SELECT id,status,max_steps FROM research_loops WHERE session_id=:session AND id=:loop",
                {**values, "loop": session["current_loop"]})
            limit = service.store.one("SELECT max_total_tokens FROM research_sessions WHERE id=:session", values)
            usage = {"known_total_tokens": service._known_tokens(session_id)}
            session["budget"] = service._budget({**session, **limit, "usage": usage})
        return session


def _panel_messages(service, session_id):
    """The terminal already has the text. Resolve current ownership and file bindings."""
    from .human_identity import attributed
    rows = service.store.all("""SELECT m.id,m.seq,m.actor,m.kind,m.step_id,m.source_run_id,s.ordinal AS step_ordinal
        FROM research_messages m LEFT JOIN research_steps s ON s.id=m.step_id AND s.session_id=m.session_id
        WHERE m.session_id=:session ORDER BY m.seq DESC LIMIT 81""", {"session": session_id})
    items = outputs.messages(service, [attributed(row) for row in reversed(rows[:80])])
    for item in items:
        if item["outputs"]:
            item["outputs"] = {"files": item["outputs"].get("files", [])}
    return {"items": items, "has_more": len(rows) > 80, "next_before": items[0]["seq"] if items else None}


def session_view(service, session_id, *, view="full", include_work=True, panel=False):
    if view not in {"full", "workspace"}:
        raise ValueError("Session view must be full or workspace")
    with read_snapshot(service.db):
        session = decode(service.store.require("research_sessions", session_id), "scope", "model", "tools", "execution_target")
        from .workspace_layout import context_locations
        session["file_locations"] = context_locations(session["working_directory"], session["session_directory"],
                                                       session_id=session_id)
        from .core.context_policy import configuration
        session["context_policy"] = configuration(service, session_id)["context_policy"]
        goals = service.store.all("SELECT * FROM research_goals WHERE session_id=:session ORDER BY revision"
                                  + (" DESC LIMIT 1" if panel else ""), {"session": session_id})
        loops = service.store.all("SELECT * FROM research_loops WHERE session_id=:session ORDER BY ordinal", {"session": session_id})
        columns = "id loop_id ordinal role phase status run_id".split()
        if not panel:
            columns.extend(("session_id", "error", "created_at", "committed_at"))
        steps = service.store.history_rows({key: key for key in columns}, "research_steps WHERE session_id=:session",
                                           "ordinal", {"session": session_id})
        from . import trace_views
        runs = (trace_views.directory(service, session_id, workspace=True) if view == "workspace"
                else trace_views.runs(service, session_id))
        from .run_statistics import step_counts
        step_counts(steps, runs)
        decisions = _decisions(service, session_id)
        # Resolve reply work outside this read transaction. Host may be busy.
        page = (_panel_messages(service, session_id) if panel
                else conversation(service, session_id, defer_work=True))
        from .core.status import update_activity
        update_activity(service, [session], include_session=True, runs=runs)
        usage = service._usage(session_id, runs=runs)
        if view == "workspace":
            from .trace_history import activity as active_runs, summary
            session["run_history"], places = summary(runs, steps)
            runs = active_runs(service, session_id, runs, places)
        watermark = service.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session", {"session": session_id}).fetchone()[0]
        session.update(goal=goals[-1]["goal"], goal_versions=goals, loops=loops, steps=steps, runs=runs,
                       conversation=page["items"], conversation_has_more=page["has_more"],
                       conversation_before=page["next_before"], decisions=decisions,
                       last_event_seq=watermark, usage=usage)
        session["budget"] = service._budget(session)
        if panel:
            session["projection"] = "panel"
            del session["goal_versions"]
        session.update(service.metadata.get(session_id))
        session["lifecycle"] = service.lifecycle.get("session", session_id)
        session.update(deleted_at=session["lifecycle"]["deleted_at"], lifecycle_revision=session["lifecycle"]["revision"])
        from .core.modes import view as mode_view
        session["mode_selection"] = mode_view(service, session_id)
    from .work_views import messages as message_work
    session["conversation"] = message_work(service, session_id, session["conversation"], include_work=include_work)
    return session


def _step_record(service, session_id, *, step_id=None, before=None, files_only=False, ordinal=None):
    dialect = service.db.dialect
    source = "COALESCE(trace_record, checkpoint)"

    def select(fields, file_count_source):
        if files_only:
            where = "status='committed'" if ordinal is None else "ordinal=:ordinal"
            params = {"session": session_id}
            if ordinal is not None:
                params["ordinal"] = ordinal
            # Limit the row set before PostgreSQL projects JSON for a possible sort.
            return service.store.one(f"""SELECT id,session_id,ordinal,status,run_id,{fields}
                FROM (SELECT id,session_id,ordinal,status,run_id,checkpoint,trace_record
                      FROM research_steps WHERE session_id=:session AND {where}
                      ORDER BY ordinal DESC LIMIT 1) AS selected""", params)
        if before is None:
            return service.store.one(f"""SELECT id,session_id,loop_id,ordinal,role,phase,status,run_id,
                    meta_trace,artifacts,error,created_at,committed_at,{fields}
                FROM research_steps WHERE id=:step AND session_id=:session""",
                {"step": step_id, "session": session_id})
        length = json_array_length(dialect, file_count_source, "outputs", "files")
        return service.store.one(f"""SELECT ordinal,run_id,{fields} FROM research_steps
            WHERE session_id=:session AND status='committed' AND ordinal>0 AND ordinal<:before AND {length}>0
            ORDER BY ordinal DESC LIMIT 1""", {"session": session_id, "before": before})

    path = ("outputs", "files") if files_only or before is not None else ("outputs",)
    fields = f"""{json_text(dialect, 'checkpoint', 'workspace_capture', 'command_id')} AS capture_command,
        {json_text(dialect, source, *path)} AS outputs"""
    if files_only:
        fields += f", {json_text(dialect, source, 'outputs', 'file_errors')} AS file_errors"
    try:
        row = select(fields, source)
    except DataError as error:
        if getattr(error.orig, "sqlstate", None) != "22P05" or service.db.in_transaction:
            raise
        # PostgreSQL cannot decode escaped NUL in unrelated legacy text. Only
        # count the files on a sanitized expression. Decode the selected originals.
        row = select("checkpoint,trace_record", f"replace({source},chr(92)||'u0000',chr(92)||'u0001')")
        if not row:
            return None
        checkpoint = json.loads(row.pop("checkpoint"))
        record = row.pop("trace_record")
        saved = (json.loads(record) if record is not None else checkpoint).get("outputs")
        if files_only:
            issues = (saved or {}).get("file_errors")
            saved = {"files": (saved or {}).get("files", [])}
            if issues:
                saved["file_errors"] = issues
        command = (checkpoint.get("workspace_capture") or {}).get("command_id")
    else:
        if not row:
            return None
        saved = json.loads(row["outputs"]) if row["outputs"] is not None else None
        if before is not None or files_only:
            saved = {"files": saved or []}
            if files_only and (errors := row.pop("file_errors")):
                saved["file_errors"] = json.loads(errors)
        command = row.pop("capture_command")
    row["outputs"] = outputs.visible_files(saved, command, row["run_id"])
    return row


def published_files(service, session_id, ordinal, *, previous_files=True):
    """Resolve one publication without reading the conversation or the Run directory."""
    session = service.store.one("""SELECT id,session_directory,working_directory
        FROM research_sessions WHERE id=:session""", {"session": session_id})
    if session is None:
        raise KeyError(session_id)
    if ordinal is not None and not 0 < ordinal < 2**63:
        raise ValueError("Select a positive Step number")
    step = _step_record(service, session_id, files_only=True, ordinal=ordinal)
    if step and step["status"] != "committed":
        step.pop("outputs")
    elif step:
        step["trace"] = {}
        if previous_files and not step["outputs"]["files"]:
            if previous := _previous_files_step(service, session_id, step["ordinal"]):
                step["trace"]["previous_files_step"] = previous
    return {**session, "steps": [step] if step else []}


def _previous_files_step(service, session_id, before):
    while before > 1:
        row = _step_record(service, session_id, before=before)
        if not row:
            return None
        if (row["outputs"] or {}).get("files"):
            return row["ordinal"]
        # A replaced Run may have left only snapshots that are no longer visible.
        before = row["ordinal"]


def step_view(service, session_id, step_id, *, view="full", previous_files=False):
    if view not in {"full", "record"}:
        raise ValueError("Step view must be full or record")
    if view == "record":
        row = _step_record(service, session_id, step_id=step_id)
        if row is None:
            raise KeyError(step_id)
        result = decode(row, "meta_trace", "artifacts")
    else:
        row = service.store.require("research_steps", step_id)
        if row["session_id"] != session_id:
            raise KeyError(step_id)
        result = outputs.step(decode(row, "meta_trace", "artifacts", "checkpoint"))
    from .trace_history import step_runs
    related = step_runs(service, session_id, step_id)
    from .run_statistics import step_counts
    step_counts([result], related)
    trace = {"runs": related}
    if result["status"] == "committed" and (reused := _reused_publication(service, session_id, step_id)):
        trace["reused_publication"] = reused
    record = result.get("meta_trace") or {}
    delivery = result.get("outputs") or {}
    if previous_files and view == "record" and result["status"] == "committed" and not delivery.get("files"):
        if previous := _previous_files_step(service, session_id, result["ordinal"]):
            trace["previous_files_step"] = previous
    if (result["status"] == "committed" and result["run_id"] and "reused_publication" not in trace
            and not record.get("message") and not record.get("published_message_id")):
        from .spirit.boundary import latest_review_sql

        # A public update can help readers even without a closing publication.
        # Do not reach into another Step, a superseded review or a later conversation.
        note = service.store.one(f"""SELECT m.id,m.seq,m.actor,m.step_id,m.source_run_id,
                {_conversation_text(service.db.dialect)} AS text
            FROM research_messages m WHERE m.session_id=:session AND m.step_id=:step
            AND m.kind='communication' AND m.recipient IS NULL AND m.source_tool_call_id IS NOT NULL
            AND ((m.actor=:actor AND m.source_run_id=:run) OR
                 (m.actor='SessionSpirit' AND m.source_run_id=({latest_review_sql(':step')})))
            ORDER BY m.seq DESC LIMIT 1""",
            {"session": session_id, "step": step_id, "actor": result["role"], "run": result["run_id"]})
        if note and note["text"]:
            trace["last_communication"] = note
    return {**result, "trace": trace}
