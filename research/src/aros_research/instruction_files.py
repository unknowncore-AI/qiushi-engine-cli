"""Editable trace files synchronized with the existing instruction owner.

Only the last reflected revision and its path are stored here. Contents and their
history remain in research_instruction_versions; file I/O runs outside SQL.
"""
from hashlib import sha256
import json
from pathlib import PurePosixPath

from .client import HarnessError
from .core import instructions
from .core.store import identity
from .storage.locks import operation_lock

FILENAMES = {"core": "AGENTS.md", "spirit": "Spirit.md"}


def path(service, session_id, target):
    if target not in FILENAMES:
        raise ValueError("Instruction target must be core or spirit")
    session = service.store.require("research_sessions", session_id, columns="session_directory")
    root = session["session_directory"] or "Sessions/" + session_id
    return root.rstrip("/") + "/trace/" + FILENAMES[target]


def enqueue(service, record):
    command = f"instruction-file:{record['session_id']}:{record['target']}:{record['revision']}"
    saved = service.store.one("SELECT state FROM research_outbox WHERE command_id=:id", {"id": command})
    if saved is None:
        service.store.enqueue(record["session_id"], None, "instruction_sync",
                              {"target": record["target"]}, command)
    elif saved["state"] == "done":
        service.db.execute("UPDATE research_outbox SET state='pending',error=NULL WHERE command_id=:id",
                           {"id": command})


def _ack(service, session_id, target, revision):
    with service.store.transaction(session_id):
        service.db.execute("""INSERT INTO research_instruction_files(session_id,target,revision,path)
            VALUES(:session,:target,:revision,:path) ON CONFLICT(session_id,target) DO UPDATE SET
            revision=excluded.revision,path=excluded.path
            WHERE research_instruction_files.revision<=excluded.revision""",
            {"session": session_id, "target": target, "revision": revision,
             "path": path(service, session_id, target)})


def _read(service, filename):
    try:
        return service.gateway.read_text(filename)
    except HarnessError as error:
        if error.status != 404:
            raise
        return None


def _relocate(service, session_id, target, saved, filename, check):
    if saved is None or saved["path"] == filename:
        return
    session = service.store.require("research_sessions", session_id)
    legacy = "Session.md" if target == "core" else "Spirit.md"
    source = saved["path"] or session["working_directory"].rstrip("/") + "/briefing/" + legacy
    source_text = _read(service, source)
    if source_text is not None:
        service.gateway.ensure_directory(filename.rsplit("/", 1)[0])
        # Exclusive rename leaves both files intact on a destination collision.
        # After a lost reply, an absent source resumes from the destination.
        try:
            service.gateway.move_file(source, filename)
        except HarnessError as error:
            if error.status != 409:
                raise
            current = instructions.read(service, session_id, target=target)
            return {"target": target, "path": source, "revision": current["revision"],
                    "status": "conflict", "file_content": _read(service, source),
                    "version_content": current["content"], "base_revision": saved["revision"],
                    "destination_path": filename, "destination_content": _read(service, filename)}
        check()
    check()
    with service.store.transaction(session_id):
        service.db.execute("""UPDATE research_instruction_files SET path=:path
            WHERE session_id=:session AND target=:target""",
            {"session": session_id, "target": target, "path": filename})
        service.store.event(session_id, "instruction_file_relocated", {"target": target, "from": source, "path": filename})
        from .guidance_trace import enqueue_current
        enqueue_current(service, session_id)


def _register_initial(service, session_id, target, filename):
    service.db.execute("""INSERT INTO research_instruction_files(session_id,target,revision,path)
        VALUES(:session,:target,0,:path) ON CONFLICT(session_id,target) DO NOTHING""",
        {"session": session_id, "target": target, "path": filename})


def restore_paths(service, session_id, checkpoint, source_root, target_root):
    """Register checkpoint files and return any restored separate note that needs reconciliation."""
    spirit_path = None
    with service.store.transaction(session_id):
        for record in checkpoint.get("instruction_files", []):
            if record["target"] not in FILENAMES:
                continue
            original = PurePosixPath(record["path"])
            if not original.is_relative_to(source_root):
                continue
            restored = str(PurePosixPath(target_root) / original.relative_to(source_root))
            if record["target"] == "spirit":
                spirit_path = restored
            # Fork instructions have their own revision sequence. Rev0 keeps a
            # differing restored edit distinct from the selected checkpoint.
            _register_initial(service, session_id, record["target"], restored)

    spirit = checkpoint.get("session_instructions", {}).get("spirit")
    if spirit_path and spirit and not spirit["revision"] and callable(getattr(service.gateway, "read_text", None)):
        text = _read(service, spirit_path)
        return bool(text and text != spirit["content"])
    return False


def sync(service, session_id, *, target=None, resolution=None, expected_revision=None,
         expected_file_content=None):
    return _synchronize(service, session_id, target=target, resolution=resolution,
                        expected_revision=expected_revision, expected_file_content=expected_file_content, publish=True)


def sync_at_creation(service, session_id, *, goal_queued):
    # Creation and later goal revisions enqueue their projections atomically.
    # Replaying an older receipt may still need to register its current goal.
    return _synchronize(service, session_id, publish=True, goal_queued=goal_queued)


def refresh(service, session_id, *, target=None):
    return _synchronize(service, session_id, target=target, publish=False)


def _synchronize(service, session_id, *, publish, target=None, resolution=None,
                 expected_revision=None, expected_file_content=None, goal_queued=False):
    if service.db.in_transaction:
        raise RuntimeError("Instruction file I/O must run outside the research transaction")
    if resolution not in (None, "file", "version"):
        raise ValueError("Resolve using file or version")
    if resolution is not None and (target is None or expected_revision is None
                                   or not isinstance(expected_file_content, str)):
        raise ValueError("Resolving concurrent edits needs target, expected_revision and expected_file_content")
    # Domain-only adapters need no filesystem. Product adapters use the user's
    # Runtime, including when execution and the research service are remote.
    if not callable(getattr(service.gateway, "read_text", None)):
        return []
    results = []
    database = service.db.target
    absent = [] if goal_queued and service.db.dialect == "sqlite" else None
    try:
        for name in ([target] if target is not None else instructions.TARGETS):
            key = json.dumps([session_id, name])
            lock_path = database.local_path.with_name(database.local_path.name + ".instruction-locks") / sha256(key.encode()).hexdigest()
            with operation_lock(database, lock_path, "instruction-file", key) as check:
                results.append(_sync(service, session_id, name, resolution, expected_revision, expected_file_content, check,
                                     publish=publish, goal_queued=goal_queued, absent=absent))
    finally:
        # Missing defaults have no file effect. Retain the first observation even if the
        # next read fails, and never replace an intervening synchronization.
        if absent:
            with service.store.transaction(session_id):
                for name, filename in absent:
                    _register_initial(service, session_id, name, filename)
    return results


def _sync(service, session_id, target, resolution, expected_revision, expected_file_content, check, *, publish,
          goal_queued, absent):
    filename = path(service, session_id, target)
    saved = service.store.one("""SELECT revision,path FROM research_instruction_files
        WHERE session_id=:session AND target=:target""", {"session": session_id, "target": target})
    if saved is None and not goal_queued:
        from .guidance_trace import enqueue_current
        enqueue_current(service, session_id)
    base = instructions.read(service, session_id, target=target, revision=saved["revision"]) if saved else None
    conflict = _relocate(service, session_id, target, saved, filename, check)
    if conflict:
        return conflict
    text = _read(service, filename)
    check()
    # Read the selected version after the file: another publisher may advance
    # both the file and its base while this call is in Runtime I/O.
    current = instructions.read(service, session_id, target=target)
    if expected_revision is not None and current["revision"] != expected_revision:
        raise instructions.RevisionConflict(target, expected_revision, current["revision"])
    result = {"target": target, "path": filename, "revision": current["revision"], "status": "synced"}
    if resolution is not None and text != expected_file_content:
        return {**result, "status": "conflict", "file_content": text,
                "version_content": current["content"], "base_revision": base["revision"] if base else None}
    # Revision zero inherits the shared text. Only a distinct Spirit edit
    # needs a second document. Keep previously registered copies intact.
    inherited = target == "spirit" and current["revision"] == 0
    if text == current["content"] or text is None and (inherited or not current["content"]):
        if publish and text == "" and current["revision"] == 0:
            from .trace_native import remove_legacy
            remove_legacy(service.gateway, {"path": filename, "sha256": sha256(b"").hexdigest()},
                          identity("instruction-empty"))
            check()
        if (absent is not None and saved is None and text is None
                and current["revision"] == 0 and not current["content"]):
            absent.append((target, filename))
        elif saved is None or saved["revision"] != current["revision"]:
            _ack(service, session_id, target, current["revision"])
        return result
    file_changed = text is not None and (base is None or text != base["content"])
    version_changed = current["revision"] != (base["revision"] if base else 0)
    if file_changed and version_changed and resolution is None:
        return {**result, "status": "conflict", "file_content": text,
                "version_content": current["content"], "base_revision": base["revision"] if base else None}
    if file_changed and resolution != "version":
        from .instruction_access import revise
        try:
            updated = revise(service, session_id, target=target, content=text,
                expected_revision=current["revision"], reason="Adopt edited Session instructions",
                source={"kind": "file", "path": filename}, command_id=identity("instruction-file-import"),
                synchronize=False)
        except instructions.RevisionConflict:
            updated = instructions.read(service, session_id, target=target)
            if updated["content"] != text:
                return {**result, "status": "conflict", "revision": updated["revision"],
                        "file_content": text, "version_content": updated["content"],
                        "base_revision": base["revision"] if base else None}
        _ack(service, session_id, target, updated["revision"])
        return {**result, "revision": updated["revision"], "status": "imported"}
    if not publish:
        with service.store.transaction(session_id):
            enqueue(service, current)
        return {**result, "status": "pending"}
    expected = "" if text is None else sha256(text.encode("utf-8")).hexdigest()
    try:
        service.gateway.write_text(filename, current["content"], expected_sha256=expected)
    except HarnessError as error:
        if error.status != 409:
            raise
        try:
            changed_text = service.gateway.read_text(filename)
        except HarnessError as read_error:
            if read_error.status != 404:
                raise
            changed_text = None
        check()
        selected = instructions.read(service, session_id, target=target)
        return {**result, "status": "conflict", "revision": selected["revision"],
                "file_content": changed_text, "version_content": selected["content"],
                "base_revision": base["revision"] if base else None}
    check()
    _ack(service, session_id, target, current["revision"])
    return {**result, "status": "published"}


def advance(service, command):
    result = sync(service, command["session_id"], target=json.loads(command["payload"])["target"])
    with service.store.transaction(command["session_id"]):
        changed = service.db.execute("""UPDATE research_outbox SET state='done',error=NULL
            WHERE command_id=:id AND state='pending'""", {"id": command["command_id"]}).rowcount
        if changed:
            service.store.event(command["session_id"], "instruction_files_synced", {"files": result})
    return result
