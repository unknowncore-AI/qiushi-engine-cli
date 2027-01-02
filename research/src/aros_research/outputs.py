"""Explicit authored outputs, separate from the complete native asset ledger."""
from copy import deepcopy
import json
from os import sep
import posixpath
from urllib.parse import unquote, urlsplit

from .storage.sql import json_text, read_json_metadata


OPERATION = "message_outputs"
PREFIX = "message-outputs:"


def capture_matches(command, run_id):
    """Legacy snapshots without a Run-specific command retain their original scope."""
    return (not run_id or not isinstance(command, str) or not command.startswith("step-files:")
            or command == "step-files:" + run_id)


def visible_snapshot(snapshot, command, run_id):
    if not snapshot or capture_matches(command, run_id):
        return snapshot
    return {"relative_path": snapshot.get("relative_path")}


def visible_files(result, command, run_id):
    if not result or capture_matches(command, run_id):
        return result
    visible = {**result, "files": [f for f in result.get("files", []) if f.get("mode") != "snapshot"]}
    visible.pop("file_errors", None)
    return visible


def _working_directory(run):
    spec = (run.get("snapshot") or {}).get("spec") or run["spec"]
    if isinstance(spec, str):
        spec = json.loads(spec)
    return spec.get("working_directory", ".")


def _files(artifacts, cwd):
    for index, artifact in enumerate(artifacts):
        path = _file_path(artifact, cwd)
        if path not in (None, "."):
            yield index, path


def capture(gateway, run, record, request):
    """Check only the declared members of this Run's capture, in declaration order."""
    root, command = request["relative_path"], request["command_id"]
    inspect = getattr(gateway, "inspect_workspace_snapshot", None)
    if not inspect or not record.get("artifacts"):
        return gateway.snapshot_workspace(root, command)
    paths, outside = [], []
    for _, path in _files(record["artifacts"], _working_directory(run)):
        relative = _snapshot_path(path, root)
        if relative is None:
            outside.append(path)
        else:
            paths.append(relative)
    if paths:
        snapshot, checks = inspect(root, command, paths)
        if checks is None:
            return snapshot
    else:
        snapshot, checks = gateway.snapshot_workspace(root, command), []
    # A file tool can return the canonical URI of a Run rooted at a directory
    # alias. Only the receipt knows that name. Replay the same capture command.
    canonical = snapshot.get("relative_path")
    if outside and command and canonical and canonical != root:
        covered = set(paths)
        extra = [member for path in outside
                 if (member := _snapshot_path(path, canonical)) is not None and member not in covered]
        if extra:
            replay, more = inspect(root, command, extra)
            if replay["snapshot_id"] != snapshot["snapshot_id"]:
                raise ValueError("Workspace capture changed on replay")
            if more is not None:
                paths, checks = paths + extra, checks + more
    errors = {}
    for path, check in zip(paths, checks, strict=True):
        status = check["status"]
        if check["path"] != path or status not in ("file", "missing", "not_file", "unavailable"):
            raise ValueError("Unexpected workspace snapshot file check")
        if status != "file":
            errors[path] = status
    return {**snapshot, "file_errors": errors} if errors else snapshot


def authored(run, record, *, checkpoint=None, file_errors=None):
    """Keep the authored references and distinguish checked failures from file bindings."""
    artifacts = record.get("artifacts")
    if not isinstance(artifacts, list):
        return None
    saved = checkpoint or {}
    snapshot = saved.get("workspace_snapshot") if run["kind"] == "core" else None
    result = {
        "artifacts": deepcopy(artifacts),
        "source_run_id": run["id"],
        "working_directory": _working_directory(run),
        "files": [],
    }
    for index, path in _files(artifacts, result["working_directory"]):
        snapshot_path = None
        if snapshot and snapshot.get("snapshot_id"):
            snapshot_path = _snapshot_path(path, (saved.get("workspace_capture") or {}).get("relative_path"),
                                           snapshot.get("relative_path"))
        if file_errors and snapshot_path in file_errors:
            result.setdefault("file_errors", []).append({"artifact_index": index, "path": path,
                "snapshot_id": snapshot["snapshot_id"], "snapshot_path": snapshot_path,
                "code": file_errors[snapshot_path]})
            continue
        result["files"].append({"artifact_index": index, "path": path,
            "mode": "snapshot" if snapshot_path is not None else "current",
            "snapshot_id": snapshot["snapshot_id"] if snapshot_path is not None else None,
            "snapshot_path": snapshot_path})
    return result


def _path(value):
    if not isinstance(value, str) or not value or "\\" in value or "\x00" in value:
        return None
    if value.startswith("/"):
        return None
    try:
        if urlsplit(value).scheme:
            return None
    except ValueError:
        return None
    normalized = posixpath.normpath(value)
    return None if normalized == ".." or normalized.startswith("../") else normalized


def _workspace_uri(value):
    if not isinstance(value, str) or not value.startswith("workspace:///"):
        return None
    try:
        uri = urlsplit(value)
        if uri.query or uri.fragment:
            return None
        return _path(unquote(uri.path[1:], errors="strict"))
    except (UnicodeError, ValueError):
        return None


def _file_path(artifact, cwd):
    if not isinstance(artifact, dict):
        return None
    path = _workspace_uri(artifact.get("uri"))
    if path is not None:
        return path
    file = artifact.get("file")
    if isinstance(file, dict):
        if file.get("relative_to") == "working_directory":
            return _file_path({"path": file.get("path"), "uri": file.get("uri")}, cwd)
        # Retained Knowledge file bindings use user-root-relative paths.
        return _workspace_uri(file.get("uri")) or _workspace_uri(file.get("path")) or _path(file.get("path"))
    path = artifact.get("path")
    if path is None:
        path = artifact.get("uri")
    if not isinstance(path, str) or not path:
        return None
    explicit = _workspace_uri(path)
    if explicit is not None:
        return explicit
    # The local Harness accepts native separators in Run-relative paths.
    # Workspace URIs and stored Knowledge bindings remain portable.
    if artifact.get("path_relative_to", artifact.get("relative_to")) == "workspace":
        return _path(path)
    if artifact.get("path") is not None:
        # Artifact paths can cross a service boundary before they are bound.
        # Accept either platform's separator for relative paths; absolute and
        # parent-escaping paths are still rejected by _path below.
        path = path.replace("\\", "/").replace(sep, "/")
    try:
        if path.startswith("/") or urlsplit(path).scheme:
            return None
        return _path(posixpath.join(cwd, path))
    except ValueError:
        return None


def _snapshot_path(path, *roots):
    # Prefer the saved requested root: the Host's relative_path may canonicalize
    # a workspace alias. Both names refer to this existing capture, not live I/O.
    for root in roots:
        root = _path(root)
        if root is not None:
            relative = _path(posixpath.relpath(path, root))
            if relative is not None:
                return relative
    return None


def associate(service, message_id, outputs):
    """Persist alongside publication, including reuse of an earlier active reply."""
    if outputs is not None:
        service.store.remember(PREFIX + message_id, OPERATION,
            {"message_id": message_id, "source_run_id": outputs["source_run_id"]}, outputs)


def _association(service, message_id):
    row = service.store.one("SELECT result FROM research_commands WHERE id=:id AND operation=:operation",
        {"id": PREFIX + message_id, "operation": OPERATION})
    return json.loads(row["result"]) if row else None


def reuse_association(service, message_id, outputs):
    original = _association(service, message_id)
    if original is None:
        associate(service, message_id, outputs)
        return True
    return _can_reuse(original, outputs)


def _can_reuse(original, outputs):
    if outputs is None or not outputs["artifacts"]:
        return True

    def declared_paths(result):
        # Reusing a publication retains its snapshot findings even when the
        # citing Run can only address the working copy.
        return {file.get("artifact_index"): file["path"] for key in ("files", "file_errors")
                for file in result.get(key, [])}

    return original.get("artifacts") == outputs["artifacts"] and declared_paths(original) == declared_paths(outputs)


def workspace_reference(item):
    """A failed file binding still denotes a file, even with the default base."""
    if not isinstance(item, dict):
        return False
    for ref in (item, item.get("file")):
        if not isinstance(ref, dict):
            continue
        for key in ("uri", "path"):
            if key not in ref or ref[key] is None:
                continue
            value = ref[key]
            if not isinstance(value, str):
                return True
            try:
                scheme = urlsplit(value).scheme
            except ValueError:
                return True
            # A Windows drive letter is parsed as a one-letter URI scheme.
            if not scheme or scheme in ("workspace", "file") or (len(scheme) == 1 and value[2:3] in ("/", "\\")):
                return True
    return False


def external_references(outputs):
    """Do not count a failed or hidden local file again as a standalone reference."""
    local = {f.get("artifact_index") for key in ("files", "file_errors") for f in outputs.get(key, [])}
    artifacts = outputs.get("artifacts", [])
    if None in local:
        # Older file lists lack declaration indices. Use the original path rules.
        local.update(index for index, _ in _files(artifacts, outputs.get("working_directory") or "."))
    return (item for index, item in enumerate(artifacts) if index not in local and not workspace_reference(item))


def unavailable_files(service, bindings, *, message_id=None):
    """Check the files the reply will publish, including those retained by reference."""
    missing = set()
    original = _association(service, message_id) if message_id else None
    if original and _can_reuse(original, bindings):
        # Match before filtering. A working copy cannot validate a hidden snapshot.
        bindings = original
        run = original.get("source_run_id")
        captures = _capture_commands(service, [original])
        if not capture_matches(captures.get(run), run):
            missing.update(f.get("artifact_index") for f in original.get("files", []) if f.get("mode") == "snapshot")
    if not bindings:
        return missing
    missing.update(f.get("artifact_index") for f in bindings.get("file_errors", []))
    # A legacy file list without indices cannot identify an unbound declaration by position.
    bound = {file.get("artifact_index") for file in bindings.get("files", [])}
    if None not in bound:
        missing.update(i for i, item in enumerate(bindings.get("artifacts", []))
                       if i not in bound and workspace_reference(item))
    current = [f for f in bindings.get("files", []) if f.get("mode") == "current"]
    unavailable = unavailable_paths(service, (f["path"] for f in current))
    missing.update(f.get("artifact_index") for f in current if f["path"] in unavailable)
    return missing


def unavailable_paths(service, paths):
    """Observe each working copy once, without consulting or replacing snapshots."""
    from .client import HarnessError

    missing = set()
    observe = getattr(service.gateway, "observe_files", None)
    if not observe:
        return missing
    paths = list(dict.fromkeys(paths))
    for start in range(0, len(paths), 256):
        try:
            page = observe(paths[start:start + 256])
        except HarnessError as error:
            if error.status in (404, 405) and error.error.get("code") == "http_error":
                return missing  # Older Hosts have no file observation route.
            raise
        missing.update(item["path"] for item in page["items"] if item["state"] != "present")
    return missing


def messages(service, items):
    """Batch primary-key lookups, never parse native histories on a page read."""
    saved = {}
    for start in range(0, len(items), 500):
        params = {f"id{index}": PREFIX + item["id"] for index, item in enumerate(items[start:start + 500])}
        placeholders = ",".join(":" + key for key in params)
        for row in service.store.all(
                f"SELECT id,result FROM research_commands WHERE operation=:operation AND id IN ({placeholders})",
                {"operation": OPERATION, **params}):
            saved[row["id"]] = json.loads(row["result"])
    captures = _capture_commands(service, saved.values())
    for key, entry in saved.items():
        run = entry and entry.get("source_run_id")
        if run in captures:
            saved[key] = visible_files(entry, captures[run], run)
    return [{**item, "outputs": saved.get(PREFIX + item["id"])} for item in items]


def _capture_commands(service, entries):
    # Only messages with archived files need the capture identity. Read one
    # scalar per Run and leave the original publications untouched.
    runs = list({entry["source_run_id"] for entry in entries
                 if entry and entry.get("source_run_id")
                 and (entry.get("file_errors") or any(f.get("mode") == "snapshot" for f in entry.get("files", [])))})
    captures = {}
    for start in range(0, len(runs), 500):
        params = {f"r{i}": run for i, run in enumerate(runs[start:start + 500])}
        keys = ",".join(":" + key for key in params)

        def select(checkpoint):
            command = json_text(service.db.dialect, checkpoint, "workspace_capture", "command_id")
            return service.store.all(f"""SELECT r.id, {command} AS capture FROM research_runs r
                JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id WHERE r.id IN ({keys})""", params)

        rows = read_json_metadata(service.db, select, "s.checkpoint")
        captures.update((row["id"], row["capture"]) for row in rows)
    return captures


def step(item):
    checkpoint = item.get("checkpoint") or {}
    command = (checkpoint.get("workspace_capture") or {}).get("command_id")
    run = item.get("run_id")
    result = visible_files(checkpoint.get("outputs"), command, run)
    if not capture_matches(command, run):
        item = {**item, "checkpoint": {**checkpoint, "outputs": result, "workspace_snapshot": None}}
    return {**item, "outputs": deepcopy(result)}


def published_ref(message, file):
    """A message binds its authored artifacts once. Use their original, unfiltered indices."""
    index = file.get("artifact_index")
    if (file["mode"] == "snapshot" and file.get("snapshot_id") and file.get("snapshot_path")
            and message.get("source_run_id") and message["source_run_id"] == message["outputs"].get("source_run_id")
            and type(index) is int and index >= 0):
        return {"kind": "published_file", "message_id": message["id"], "artifact_index": index}


def _received_file(spec, ref):
    """Check the original, program-generated directory even after context replacement."""
    for message in spec.get("messages", []):
        if message["message_id"] == "context-delivered-files" and message["role"] == "user":
            entries = json.loads(message["content"][0]["text"].partition("\n")[2])
            for entry in entries:
                files = entry.get("published", [])
                if "ref" in entry:
                    if (entry["ref"]["message_id"] == ref["message_id"]
                            and any(index == ref["artifact_index"] for index, _ in files)):
                        return True
                # Earlier directories carried the complete ref on each file.
                elif any(item["ref"] == ref for item in files):
                    return True
    return False


def read_published(service, caller, arguments):
    """Resolve only the published file this Run received, never the live workspace path."""
    from .client import HarnessError
    from .core.run_identity import registered

    ref = arguments["ref"]
    offset, limit = arguments.get("offset", 0), arguments.get("limit", 8192)
    if (set(ref) != {"kind", "message_id", "artifact_index"} or not isinstance(ref["message_id"], str)
            or type(ref["artifact_index"]) is not int or ref["artifact_index"] < 0
            or arguments.keys() - {"ref", "offset", "limit"}):
        raise ValueError("Copy the published_file ref. Only offset and limit may be added.")
    if type(offset) is not int or not 0 <= offset < 2**64 or type(limit) is not int or limit < 1:
        raise ValueError("Use a nonnegative byte offset and positive byte limit")
    sid = caller["domain"].get("session_id")
    missing = KeyError("No such published file was delivered to this Run")
    if not sid or not registered(service, sid, caller) or not _received_file(caller, ref):
        raise missing
    message = service.store.one("""SELECT m.id,m.source_run_id,s.scope FROM research_messages m
        JOIN research_runs r ON r.session_id=m.session_id
        JOIN research_sessions s ON s.id=m.session_id
        WHERE m.id=:message AND r.id=:run AND m.session_id=:session
          AND (m.recipient IS NULL OR m.recipient=r.actor)""",
        {"message": ref["message_id"], "run": caller["run_id"], "session": sid})
    if not message:
        raise missing
    scope = json.loads(message["scope"])
    if any(scope.get(k) != caller["scope"].get(k) for k in ("user_id", "workspace_id")):
        raise missing
    published, = messages(service, [message])
    files = (published["outputs"] or {}).get("files", [])
    found = [file for file in files if published_ref(published, file) == ref]
    if len(found) != 1:
        raise missing
    binding, = found
    try:
        page = service.gateway.snapshot_text(binding["snapshot_id"], binding["snapshot_path"],
                                             offset=offset, limit=min(limit, 32768))
    except HarnessError as error:
        if error.status in (400, 403, 404) or error.error.get("code") == "execution_error":
            raise ValueError(f"Cannot read the published file as UTF-8 text: {error}") from error
        raise
    return {**page, "ref": ref, "path": binding["path"], "offset_unit": "bytes",
            "next_offset": page["next_offset"] if page["truncated"] else None}
