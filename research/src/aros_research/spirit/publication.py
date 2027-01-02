"""Explicit human publication and reuse, independent of Run completion."""
from __future__ import annotations

import json

from aros_research.context.meta_trace import is_meta_trace, result_source

RESPONSE_METHODS = frozenset({"Spirit-Response", "Main-Response", "Meta-Trace"})


def is_response(record):
    method = record.get("Method")
    return is_meta_trace(record) or isinstance(method, str) and method in RESPONSE_METHODS


def _recent_communication(service, run, content):
    from aros_research.core.store import encode

    return service.store.one(
        "SELECT prior.id FROM research_messages prior WHERE prior.session_id=:session AND prior.source_run_id=:run "
        "AND prior.actor=:actor AND prior.kind='communication' AND prior.content=:content "
        "AND NOT EXISTS (SELECT 1 FROM research_messages human WHERE human.session_id=:session "
        "AND human.actor='human' AND human.kind<>'mode_revision' AND human.seq>prior.seq) "
        "ORDER BY prior.seq DESC LIMIT 1",
        {"session": run["session_id"], "run": run["id"], "actor": run["actor"], "content": encode(content)})


def publish_active(service, run, tool_call_id, text, *, has_choices=False):
    from aros_research.core.service import decoded, nonempty

    nonempty(text, "message")
    run_id, session_id, actor = run["id"], run["session_id"], run["actor"]
    command = f"active:{run_id}:{tool_call_id}"
    # Keep existing command receipts replayable without rewriting old messages.
    request = dict(session_id=session_id, text=text, actor=actor, recipient=None)
    snapshot = json.loads(run["snapshot"]) if run["snapshot"] else {}
    native = next((message for message in reversed(snapshot.get("messages", []))
                   if message.get("role") == "assistant" and any(
                       call.get("tool_call_id") == tool_call_id for call in message.get("tool_calls", []))), None)
    with service.store.transaction(session_id, command_id=command):
        saved = service.store.replay(command, "message", request)
        if saved:
            mid = saved["id"]
        elif has_choices:
            raise ValueError("Communication publishes text only. Use inquiry for an optional answer or "
                             "decision when work depends on the answer. Nothing was published.")
        else:
            content = [{"type": "text", "text": text}]
            repeated = _recent_communication(service, run, content)
            if repeated:
                mid = repeated["id"]
            else:
                mid = service.store.message(session_id, actor, content,
                    step_id=run["step_id"], source_run_id=run_id,
                    source_message_id=native.get("message_id") if native else None,
                    source_tool_call_id=tool_call_id)
                service._deliver_message(mid, source_run_id=run_id)
            service.store.remember(command, "message", request, {"id": mid})
    return decoded(service.store.require("research_messages", mid), "content")


def _core_sources(service, run):
    sources, seen = [], set()
    current = run
    while (current and current["kind"] == "core" and current["step_id"]
            and current["session_id"] == run["session_id"] and current["step_id"] == run["step_id"]
            and current["actor"] == run["actor"] and current["id"] not in seen):
        sources.append(current)
        seen.add(current["id"])
        current = service.store.one("SELECT id,session_id,step_id,actor,kind,parent_run_id FROM research_runs WHERE id=:id",
            {"id": current["parent_run_id"]})
    return sources


def _step_sources(service, run):
    if run["kind"] == "core":
        return _core_sources(service, run)[1:]
    if run["kind"] != "spirit" or run["actor"] != "SessionSpirit" or not run["step_id"]:
        return []
    saved = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
    checkpoint = json.loads(saved["checkpoint"]) if saved else {}
    if (checkpoint.get("purpose") != "step_boundary" or checkpoint.get("after_step_id") != run["step_id"]
            or checkpoint.get("step_handoff", {}).get("step_id") != run["step_id"]):
        return []
    source = service.store.one("""SELECT r.id,r.session_id,r.step_id,r.actor,r.kind,r.parent_run_id
        FROM research_steps s JOIN research_runs r ON r.id=s.run_id
        WHERE s.id=:step AND s.session_id=:session AND s.status='committed'
        AND r.session_id=s.session_id AND r.step_id=s.id AND r.kind='core' AND r.actor=s.role""",
        {"step": run["step_id"], "session": run["session_id"]})
    return _core_sources(service, source) if source else []


def _published(service, run, message_id, *, include_recovery=False):
    from aros_research.core import active_numbers
    message_id = active_numbers.message_id(service, run["session_id"], message_id)
    if not isinstance(message_id, str) or not message_id or "\x00" in message_id:
        return None
    message = service.store.one("SELECT * FROM research_messages WHERE id=:id", {"id": message_id})
    if (not message or message["session_id"] != run["session_id"] or message["kind"] not in ("communication", "decision_request")):
        return None
    if (message["source_run_id"] == run["id"] and message["actor"] == run["actor"]
            and message["source_tool_call_id"]):
        return message
    owners = [run, *_step_sources(service, run)]
    if include_recovery:
        from .response_recovery import recovery_sources
        owners.extend(recovery_sources(service, run))
    owners = [owner for owner in owners if owner["actor"] == message["actor"]]
    if message["source_run_id"] in {owner["id"] for owner in owners} and message["source_tool_call_id"]:
        return message
    # Older active receipts establish the same ownership without backfilling history.
    if message["source_run_id"] is None:
        for owner in owners:
            prefix = f"active:{owner['id']}:"
            for receipt in service.store.all("SELECT id,result FROM research_commands WHERE operation='message' AND id LIKE :prefix",
                                            {"prefix": prefix + "%"}):
                if receipt["id"].startswith(prefix) and json.loads(receipt["result"]).get("id") == message_id:
                    return message
    return None


def _deliver_spirit(service, run, message_id, *, reuse=False):
    if run["kind"] != "spirit":
        return
    from aros_research.context.compiler import native_observations
    from .response_recovery import observation_prefix
    snapshot = run["snapshot"] or {}
    # A Spirit can finish while Core is already working, e.g. after wait_for.
    # Publication and delivery share its consumption transaction and identity.
    service._deliver_message(message_id, source_run_id=run["id"], reuse=reuse, observations={
        "run_id": run["id"], "revision": snapshot["revision"],
        "messages": native_observations(snapshot, prefix=observation_prefix(service, run["id"])),
        "result": snapshot.get("result")})


def _closing_communication(run, published):
    return (published and published["kind"] == "communication" and published["recipient"] is None
            and published["step_id"] == run["step_id"])


def delivery_file_error(service, run, record):
    """Resolve the same file bindings as publication before asking the Host about them."""
    from aros_research import outputs

    declared = outputs.authored(run, record) if _has_content(record.get("artifacts")) else None
    prior = None
    if record.get("published_message_id") is not None and not (record.get("message") or "").strip():
        prior = _published(service, run, record["published_message_id"], include_recovery=True)
    if not declared and not _closing_communication(run, prior):
        return
    invalid = outputs.unavailable_files(service, declared, message_id=prior["id"] if prior else None)
    if None in invalid:
        return ("A file on the cited message is unavailable. To publish replacements, omit "
                "published_message_id and list all intended files in artifacts.")
    if invalid:
        indices = ", ".join(f"artifacts[{i}]" for i in sorted(invalid))
        if prior and not declared:
            return (f"The workspace could not open {indices} for this delivery. Reusing a message keeps its original files. "
                    "To publish replacements, omit published_message_id and list all intended files in artifacts. "
                    "Use Continue if work remains.")
        return (f"The workspace could not open {indices} as files. Correct the paths or continue "
                "the unfinished work. Retain all intended files in the corrected reply.")


def core_delivery_error(service, run, review, *, observe):
    """An answer or file already published by this Step needs no second publication."""
    from aros_research.outputs import external_references, unavailable_paths, visible_files
    from aros_research.storage.sql import json_text, read_json_metadata

    def select(checkpoint):
        revision = json_text(service.db.dialect, checkpoint, "goal_revision")
        capture = json_text(service.db.dialect, checkpoint, "workspace_capture", "command_id")
        return service.store.one(f"""SELECT s.run_id, {capture} AS capture,
                COALESCE(s.trace_record, s.checkpoint) AS record, m.content
            FROM research_steps s LEFT JOIN research_messages m ON m.session_id=s.session_id
                AND m.step_id=s.id AND m.source_run_id=s.run_id AND m.actor=s.role
                AND m.kind='response' AND m.recipient IS NULL
            WHERE s.id=:step AND s.session_id=:session AND s.loop_id=:loop
                AND s.status='committed' AND {revision}=:revision""",
            {"session": run["session_id"], "step": run["step_id"], "loop": review["loop_id"],
             "revision": str(review["goal_revision"])})

    missing = ("There is no user-facing publication for this Step's delivery. "
               "Use top-level message, published_message_id or artifacts. For an earlier or external "
               "delivery, tell the person where to find it in message. If work remains, use Continue.")
    row = read_json_metadata(service.db, select, "s.checkpoint")
    if not row:
        return missing
    if row["content"] and any(isinstance(block.get("text"), str) and block["text"].strip()
                              for block in json.loads(row["content"])):
        return
    outputs = json.loads(row["record"]).get("outputs")
    if not outputs or outputs.get("source_run_id") != row["run_id"]:
        return missing
    files = visible_files(outputs, row["capture"], row["run_id"]).get("files", [])
    if any(file.get("mode") != "current" for file in files):
        return
    if any(_has_content(item) for item in external_references(outputs)):
        return
    if not files:
        return missing
    # A single independent answer suffices. Only the pre-transaction read
    # may ask the Host about working copies. Recheck ownership at commit.
    if observe:
        paths = [file["path"] for file in files]
        if unavailable_paths(service, paths).issuperset(paths):
            return (f"No current file from this Step is available, including {paths[0]}. "
                    "Restore the files, provide the result in message or artifacts, or use Continue.")


def _has_content(value):
    if isinstance(value, dict):
        return any(_has_content(item) for item in value.values())
    if isinstance(value, list):
        return any(_has_content(item) for item in value)
    return bool(value.strip() if isinstance(value, str) else value)


def publish_handoff(service, run, record, *, final):
    """Route privately. Keep deliveries and replies explicitly assigned to this Run."""
    text = record.get("message")
    if isinstance(text, str) and text.strip() and (final or service.store.one(
            "SELECT message_id FROM research_replies WHERE run_id=:run AND state='awaiting' LIMIT 1",
            {"run": run["id"]})):
        prior = _recent_communication(service, run, [{"type": "text", "text": text}])
        if not prior:
            return publish_result(service, run, record)
        record = {**record, "published_message_id": prior["id"]}
    artifacts = record.get("artifacts")
    if isinstance(artifacts, list) and _has_content(artifacts):
        # A saved handoff can attach files to an existing publication.
        return publish_result(service, run, {**record, "message": ""})
    if final and record.get("published_message_id") is not None:
        published = _published(service, run, record["published_message_id"], include_recovery=True)
        if _closing_communication(run, published):
            return _reuse(service, run, published["id"])


def _reuse(service, run, reference):
    source = result_source(run["id"], run["snapshot"] or {})
    service.store.event(run["session_id"], "response_reused",
        {"run_id": run["id"], "published_message_id": reference,
         "source_message_id": source["source_message_id"]})
    _deliver_spirit(service, run, reference, reuse=True)
    return reference, False


def publish_result(service, run, record, *, fallback="", kind="response", outputs=None):
    """Return (message_id, created); a reference never discards new authored text."""
    from aros_research.outputs import associate, authored, reuse_association

    structured = is_response(record)
    if outputs is None and structured:
        outputs = authored(run, record)
    reference = record.get("published_message_id") if structured else None
    published = (_published(service, run, reference,
                            include_recovery=record.get("Method") == "Spirit-Response")
                 if reference is not None else None)
    if published:
        reference = published["id"]
    if not structured and fallback:
        from aros_research.context.meta_trace import strip_leading_thinking
        stripped, offset = strip_leading_thinking(fallback, block_only=True)
        if offset:
            fallback = stripped.lstrip()
    text = record.get("message", "") if structured else fallback
    if published and not text and reuse_association(service, reference, outputs):
        return _reuse(service, run, reference)
    if reference is not None and not published:
        service.store.event(run["session_id"], "publication_reference_invalid",
            {"run_id": run["id"], "published_message_id": reference})
    has_artifacts = bool(outputs and outputs["artifacts"])
    # Intermediate Core files normally stay on the Step. When an explicit
    # publication cannot carry them, keep that delivery with its real author.
    if run["kind"] == "core":
        needs_receipt = structured and reference is not None and has_artifacts
    else:
        needs_receipt = structured and (kind == "branch_result" or reference is not None or has_artifacts)
    if not text and not needs_receipt:
        return None, False
    from aros_research.conversation_order import publication_anchor
    source = result_source(run["id"], run["snapshot"] or {})
    anchor = publication_anchor(service, run, run["snapshot"] or {}, source["source_message_id"])
    # A result may contain only artifacts/observations. Keep its source and
    # delivery identity without promoting the internal envelope to human prose.
    content = [{"type": "text", "text": text}] if text else []
    mid = service.store.message(run["session_id"], run["actor"], content,
                                kind=kind, step_id=run["step_id"], conversation_anchor=anchor, **source)
    associate(service, mid, outputs)
    _deliver_spirit(service, run, mid)
    return mid, True
