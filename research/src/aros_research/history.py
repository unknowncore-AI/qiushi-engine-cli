"""Historical research futures use frozen files and new execution identities."""
from contextlib import ExitStack, suppress
from copy import deepcopy
import json
from pathlib import PurePosixPath

from sqlalchemy.exc import DataError

from .client import HarnessError, host_metadata
from .context.meta_trace import result_text
from .core.closure import read_record
from .core.decisions import freeze_answers
from .core.store import encode, identity, now, validate_session_id
from .core.session_ids import allocate_session_id
from .database import migrate
from .outputs import capture_matches, capture as capture_outputs
from .storage.locks import OperationBusy
from .storage.sql import json_int, json_text, legacy_json_field
from .trace_files import file_lock
from .workspace_layout import workspace_directory


def initialize(db):
    migrate(db, "research_0001")


def capture_execution_environments(service, run, step):
    """Freeze observed execution bindings, never a current environment default.

    Includes earlier attempts and associated support Runs of this Step. A job
    observed from another Run is not adopted: the execution API lists creators.
    Background receipts retain their observed status; this is not a claim that
    the process has finished or that its environment is available for a new Run.
    """
    if service.store.one("SELECT 1 FROM research_environment_snapshots WHERE step_id=:step AND run_id=:run",
                         {"step": step["id"], "run": run["id"]}):
        return
    if service.db.in_transaction:
        raise RuntimeError("Execution receipt reads must run outside the research transaction")
    read = getattr(service.gateway, "list_executions", None)
    captures = []
    for owner in service.store.all("""SELECT id,session_id,step_id,status,actor,kind FROM research_runs
        WHERE session_id=:session AND step_id=:step ORDER BY rowid""",
        {"session": run["session_id"], "step": step["id"]}):
        captured = {"source": {"session_id": owner["session_id"], "step_id": owner["step_id"], "run_id": owner["id"]},
                    "actor": owner["actor"], "kind": owner["kind"], "run_status_at_capture": owner["status"],
                    "receipts": None}
        if read is None:
            captured["unavailable"] = "execution_receipts_interface_unavailable"
        else:
            receipts, after, cursors = [], None, set()
            while True:
                page = read(owner["id"], after=after, limit=100)
                for receipt in page["receipts"]:
                    if receipt.get("run_id") != owner["id"]:
                        raise ValueError("Execution receipt belongs to a different creating Run")
                    receipts.append({key: deepcopy(receipt[key]) for key in
                        ("execution_id", "run_id", "tool_call_id", "status", "started_at", "completed_at",
                         "exit_code", "error", "backend_id", "backend_execution_id", "environment") if key in receipt})
                after = page.get("next_after")
                if after is None:
                    break
                if after in cursors:
                    raise ValueError("Execution receipt pagination repeated a cursor")
                cursors.add(after)
            captured["receipts"] = receipts
        captured["observed_at"] = now()
        captures.append(captured)
    frozen = {"schema": "research-execution-environments.v1", "captured_at": now(), "runs": captures}
    with service.store.transaction(run["session_id"]):
        service.db.execute("""INSERT INTO research_environment_snapshots(step_id,run_id,content)
            VALUES(:step,:run,:content) ON CONFLICT(step_id,run_id) DO NOTHING""",
            {"step": step["id"], "run": run["id"], "content": encode(frozen)})


def _capture_step(service, run):
    """A Run may lose the Step while the Host saves files outside the transaction."""
    step = service.store.require("research_steps", run["step_id"])
    if step["run_id"] == run["id"] and step["status"] not in {"committed", "cancelled"}:
        return step


def capture_run(service, run):
    if run["kind"] != "core" or run["status"] != "completed":
        return
    step = _capture_step(service, run)
    if not step:
        return
    if service._pending_decisions(run["session_id"]):
        return
    try:
        record = read_record(service, step, run, result_text(run["snapshot"]))
    except ValueError:
        return
    capture_execution_environments(service, run, step)
    if service.store.one("SELECT step_id FROM research_workspace_snapshots WHERE step_id=:step AND run_id=:run",
                         {"step": step["id"], "run": run["id"]}):
        return
    if (getattr(service.gateway, "capabilities", None) is None
            or not host_metadata(service.gateway).get("workspace_snapshots", False)):
        return
    with service.store.transaction(run["session_id"]):
        step = _capture_step(service, run)
        if not step:
            return
        checkpoint = json.loads(step["checkpoint"])
        if checkpoint.get("workspace_snapshot_error", {}).get("run_id") == run["id"]:
            return
        request = checkpoint.get("workspace_capture")
        if request is None or not capture_matches(request.get("command_id"), run["id"]):
            # Old prepared Steps may already have a Host receipt for cwd-only
            # capture. Their saved context has no Session-root declaration.
            cwd = checkpoint.get("working_directory") or service.store.require(
                "research_sessions", run["session_id"])["working_directory"]
            directory = checkpoint.get("session_directory") or cwd
            request = {"relative_path": directory, "command_id": "step-files:" + run["id"],
                       "working_directory": str(PurePosixPath(cwd).relative_to(directory))}
            checkpoint["workspace_capture"] = request
            service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                               {"checkpoint": encode(checkpoint), "id": step["id"]})
    try:
        with ExitStack() as capture:
            with suppress(OperationBusy):
                capture.enter_context(file_lock(service, run["session_id"], blocking=False))
            reference = capture_outputs(service.gateway, run, record, request)
    except HarnessError as exc:
        if exc.error.get("code") != "snapshot_source_changed":
            raise
        with service.store.transaction(run["session_id"]):
            step = _capture_step(service, run)
            if not step:
                return
            checkpoint = json.loads(step["checkpoint"])
            checkpoint["workspace_snapshot_error"] = {"run_id": run["id"], "code": exc.error["code"],
                "message": str(exc), "path": exc.error.get("details", {}).get("path")}
            service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                               {"checkpoint": encode(checkpoint), "id": step["id"]})
        return
    with service.store.transaction(run["session_id"]):
        service.db.execute("""INSERT INTO research_workspace_snapshots(step_id,run_id,reference)
            VALUES(:step,:run,:reference) ON CONFLICT(step_id,run_id) DO NOTHING""",
            {"step": step["id"], "run": run["id"], "reference": encode(reference)})
        step = _capture_step(service, run)
        if not step:
            return
        checkpoint = json.loads(step["checkpoint"])
        if checkpoint.pop("workspace_snapshot_error", None) is not None:
            service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                               {"checkpoint": encode(checkpoint), "id": step["id"]})


def snapshot_working_directory(checkpoint, reference, session_id):
    capture = checkpoint.get("workspace_capture")
    if capture is not None:
        return capture["working_directory"]
    # Earlier whole-Session captures could reach SQL before their Step commit.
    # Recover that known layout without comparing aliases to canonical paths.
    root = f"Sessions/{session_id}"
    cwd = checkpoint.get("working_directory") or checkpoint.get("session_config", {}).get("working_directory")
    if reference and reference["relative_path"] == root and cwd == root + "/workspace":
        return "workspace"
    return checkpoint.get("workspace_working_directory") or "."


def fork(service, source_session, step_id, *, command_id, max_steps=None, max_total_tokens=None,
         session_id=None, target_directory=None, model=None):
    from .loop_work import coordinate
    from .purge import ensure_not_purging
    with coordinate(service, source_session):
        accepted = service.store.one("SELECT command_id FROM research_forks WHERE command_id=:id",
                                     {"id": command_id})
        if not accepted:
            ensure_not_purging(service, "session", source_session)
        return _fork(service, source_session, step_id, command_id=command_id, max_steps=max_steps,
                     max_total_tokens=max_total_tokens, session_id=session_id,
                     target_directory=target_directory, model=model)


def _fork_briefing(service, source_session, config):
    """Rebuild generated attachment links, leaving human citations and frozen history alone."""
    from .core.briefing import initial_goal

    original = config["original_goal"]
    cwd = config.get("working_directory")
    if not cwd or "/briefing/" not in original:
        return original, None
    params = {"session": source_session}
    created = service.store.one("""SELECT data FROM research_events
        WHERE session_id=:session AND kind='session_created' ORDER BY seq LIMIT 1""", params)
    files = json.loads(created["data"]).get("briefing_files") if created else None
    if files:
        links = initial_goal("", cwd, files)
        text = "" if original == links else original.removesuffix("\n\n" + links)
    else:
        # Older releases recorded the submitted text and file names only in the creation receipt.
        receipt = service.store.one(f"""SELECT request FROM research_commands
            WHERE operation='create_session' AND {json_text(service.db.dialect, 'result', 'id')}=:session""", params)
        request = json.loads(receipt["request"]) if receipt else {}
        files = request.get("briefing_files")
        text = request.get("goal")
    if files and isinstance(text, str) and initial_goal(text, cwd, files) == original:
        return text, files
    return original, None


def _goal_versions(service, session_id, checkpoint):
    revision = checkpoint["goal_revision"]
    params = {"session": session_id, "revision": revision}
    goals = service.store.all("""SELECT * FROM research_goals
        WHERE session_id=:session AND revision<=:revision ORDER BY revision""", params)
    if not goals or goals[-1]["revision"] != revision:
        raise ValueError("The selected Step's goal revision is missing")
    if revision == 1:
        return goals
    sources = {}
    if checkpoint.get("initial_goal_revision", revision) == revision and checkpoint.get("goal") == goals[-1]["goal"]:
        sources[revision] = checkpoint.get("goal_source") or {}
    for row in service.db.execute(f"""SELECT data FROM research_events WHERE session_id=:session
            AND kind='goal_revised' AND {json_int(service.db.dialect, 'data', 'revision')}<=:revision""", params):
        change = json.loads(row["data"])
        if change.get("actor"):
            sources[change["revision"]] = change
    for goal in goals:
        source = sources.get(goal["revision"], {})
        goal.update({key: source[key] for key in ("actor", "source_actor") if source.get(key)})
    return goals


def step_event_bounds(service, session_id, step_ids=None):
    values = {f"step{i}": key for i, key in enumerate(step_ids or ())}
    selection = "AND s.id IN (" + ",".join(f":{key}" for key in values) + ")" if values else ""
    step_id = json_text(service.db.dialect, "data", "step_id")
    return service.store.all(f"""WITH commits AS (
        SELECT {step_id} AS id,MIN(seq) AS through_event FROM research_events
        WHERE session_id=:session AND kind='step_committed' GROUP BY {step_id}
    ), cuts AS (
        SELECT id,through_event,COALESCE(LAG(through_event) OVER (ORDER BY through_event),0) AS after_event
        FROM commits
    ) SELECT s.id,c.through_event,c.after_event FROM cuts c JOIN research_steps s ON s.id=c.id
        WHERE s.session_id=:session AND s.status='committed' {selection}
        ORDER BY c.through_event""", {**values, "session": session_id})


def _records_at_commit(service, step):
    dialect = service.db.dialect
    params = {"session": step["session_id"], "step": step["id"], "committed": step["committed_at"]}
    bounds = step_event_bounds(service, step["session_id"])
    params["through"] = next((row["through_event"] for row in bounds if row["id"] == step["id"]), None)
    conversation = service.store.all(f"""WITH sent AS (
        SELECT {json_text(dialect, 'data', 'message_id')} AS id, MIN(seq) AS seq
        FROM research_events WHERE session_id=:session AND kind='message' GROUP BY 1
    ) SELECT m.*,sent.seq AS event_seq FROM research_messages m LEFT JOIN sent ON sent.id=m.id
      WHERE m.session_id=:session AND COALESCE(sent.seq<=:through,
          m.created_at<=:committed OR (m.step_id=:step AND m.kind='response'))
      ORDER BY m.seq""", params)
    mind = service.store.one(f"""WITH published AS (
        SELECT {json_int(dialect, 'data', 'revision')} AS revision, MIN(seq) AS seq
        FROM research_events WHERE session_id=:session AND kind IN ('spirit_memory_revised','spirit_memory_published')
        GROUP BY 1
    ) SELECT m.* FROM research_spirit_memory m LEFT JOIN published ON published.revision=m.revision
      WHERE m.session_id=:session AND COALESCE(published.seq<=:through, m.created_at<=:committed)
      ORDER BY m.revision DESC LIMIT 1""", params)
    for message in conversation:
        message["content"] = json.loads(message["content"])
        message["sources"] = json.loads(message["sources"])
    freeze_answers(service, step["session_id"], conversation)
    return conversation, mind, bounds


def _fork(service, source_session, step_id, *, command_id, max_steps=None, max_total_tokens=None,
          session_id=None, target_directory=None, model=None):
    if not command_id:
        raise ValueError("Historical forks need a stable command_id")
    step = service.store.require("research_steps", step_id)
    if step["session_id"] != source_session or step["status"] != "committed":
        raise ValueError("Select a committed Step in the source Session")
    checkpoint = json.loads(step["checkpoint"])
    reference = checkpoint.get("workspace_snapshot")
    if not reference:
        if checkpoint.get("workspace_snapshot_error", {}).get("code") == "snapshot_source_changed":
            raise ValueError("This Step's research record is saved, but files changed during capture. "
                             "No consistent workspace snapshot is available for a historical fork.")
        raise ValueError("This historical Step has no saved workspace version")
    inside = snapshot_working_directory(checkpoint, reference, source_session)
    source_root = checkpoint.get("session_directory") or checkpoint.get("session_config", {}).get("session_directory")
    captured_path = checkpoint.get("workspace_capture", {}).get("relative_path", reference["relative_path"])
    whole_session = inside != "." or (source_root is not None and captured_path == source_root)
    if ((max_steps is not None and (type(max_steps) is not int or max_steps < 1)) or
            (max_total_tokens is not None and (type(max_total_tokens) is not int or max_total_tokens < 1))):
        raise ValueError("Select positive or unspecified Step and token budgets")
    if target_directory is not None:
        target_directory = workspace_directory(target_directory, "target_directory")
    request = dict(source_session=source_session, step_id=step_id, max_steps=max_steps,
                   max_total_tokens=max_total_tokens, session_id=session_id, target_directory=target_directory, model=model)
    with service.store.transaction(owner=("fork", command_id), command_id=command_id):
        existing = service.store.one("SELECT * FROM research_forks WHERE command_id=:command", {"command": command_id})
        saved_request = json.loads(existing["request"]) if existing else {}
        resolved_target = saved_request.pop("_resolved_target_directory", None)
        resolved_cwd = saved_request.pop("_resolved_working_directory", None)
        declared_root_saved = "_resolved_session_directory" in saved_request
        resolved_root = saved_request.pop("_resolved_session_directory", None)
        saved_target = saved_request.get("target_directory")
        if saved_target:
            saved_request["target_directory"] = PurePosixPath(saved_target).as_posix()
        if existing and encode(saved_request) != encode(request):
            raise ValueError("Fork command already identifies a different request")
        if existing and existing["state"] == "completed":
            return service.snapshot(existing["session_id"])
        capture = checkpoint.get("workspace_capture") or {}
        if not capture_matches(capture.get("command_id"), step["run_id"]):
            raise ValueError("The saved files belong to an earlier Run of this Step. "
                             "Choose a Step with a matching workspace snapshot.")
        destination = existing["session_id"] if existing else allocate_session_id(service.store) if session_id is None else session_id
        if not existing:
            validate_session_id(destination)
            if service.store.one("SELECT id FROM research_sessions WHERE id=:session", {"session": destination}):
                raise ValueError("Fork destination Session already exists")
            target = target_directory or (f"Sessions/{destination}" if whole_session else f"Sessions/{destination}/workspace")
            working_directory = workspace_directory(str(PurePosixPath(target) / inside), "working_directory")
            restored_session_directory = target if whole_session else None
            service.db.execute("""INSERT INTO research_forks(command_id,request,session_id,state)
                VALUES(:command,:request,:session,'pending')""",
                {"command": command_id, "request": encode({**request, "_resolved_target_directory": target,
                    "_resolved_working_directory": working_directory,
                    "_resolved_session_directory": restored_session_directory}), "session": destination})
        else:
            # Old pending commands may already have restored this legacy path.
            # Continue that exact side effect instead of changing its destination.
            target = resolved_target or saved_target or "Sessions/" + destination
            working_directory = resolved_cwd or target
            restored_session_directory = (resolved_root if declared_root_saved else
                target if whole_session and resolved_cwd is not None else None)
    _validate_target(target)
    restored = service.gateway.restore_workspace(reference["snapshot_id"], target, "fork-files:" + command_id)
    config = deepcopy(checkpoint["session_config"])
    goal_versions = _goal_versions(service, source_session, checkpoint)
    selected_goal = goal_versions[-1]
    creation = service.store.one("SELECT request FROM research_commands WHERE id=:id AND operation='create_session'",
                                {"id": "fork-session:" + command_id})
    # A pre-upgrade creation may already be committed. Replay its exact request;
    # attach the saved restore root in the final fork transaction below.
    saved = json.loads(creation["request"]) if creation else checkpoint
    create_root = saved.get("session_directory") if creation else restored_session_directory
    if creation and not saved.get("briefing_files"):
        text, files = config["original_goal"], None
    else:
        text, files = _fork_briefing(service, source_session, config)
    creation_policy = {"context_policy": saved["context_policy"]} if "context_policy" in saved else {}
    service.create_session(text, briefing_files=files, scope=config["scope"], workspace_root=config["workspace_root"],
        working_directory=working_directory, model=model or config["model"], tools=config["tools"], mode=config["mode"],
        instructions=config["instructions"], max_steps=max_steps, max_total_tokens=max_total_tokens,
        session_id=destination, command_id="fork-session:" + command_id, sync_instruction_files=False,
        **({"session_directory": create_root} if create_root else {}), **creation_policy)
    from .core.instructions import read, revise, source_reference
    from .instruction_files import restore_paths, sync
    late_note = restore_paths(service, destination, checkpoint, reference["relative_path"], target)
    for instruction_target, record in checkpoint.get("session_instructions", {}).items():
        content = record["content"]
        if instruction_target == "spirit" and record["revision"] == 0:
            if not late_note:
                continue
            content = ""  # At admission only the shared guide existed.
        if read(service, destination, target=instruction_target)["revision"] == 0:
            revise(service, destination, target=instruction_target, content=content, expected_revision=0,
                reason="Continue the selected historical Step's guidance",
                source=source_reference({"kind": "historical_step", "session_id": source_session,
                    "step_id": step_id, "instruction": record}), command_id=f"fork-instructions:{command_id}:{instruction_target}")
    # The checkpoint selects the historical guidance. A differing restored
    # instruction file remains a concurrent edit, not an implicit replacement.
    sync(service, destination)
    with service.store.transaction(destination, command_id=command_id):
        job = service.store.one("SELECT state FROM research_forks WHERE command_id=:command", {"command": command_id})
        if job["state"] == "completed":
            return service.snapshot(destination)
        if restored_session_directory is not None:
            service.db.execute("UPDATE research_sessions SET session_directory=:root WHERE id=:id",
                               {"root": restored_session_directory, "id": destination})
        if selected_goal["goal"] != config["original_goal"]:
            session = service.store.require("research_sessions", destination)
            selected_goal.setdefault("actor", "unknown")
            selected_goal["fork_revision"] = service._revise_goal(session, selected_goal["goal"],
                "Continue the goal at the selected historical Step", None,
                actor=selected_goal["actor"], source_actor=selected_goal.get("source_actor"))
        # Only the committed checkpoint establishes what a Step recorded. A capture
        # can exist separately even when an older checkpoint has no environment.
        dialect = service.db.dialect
        earlier = legacy_json_field(dialect, "environments", "checkpoint",
            json_text(dialect, "checkpoint", "execution_environments"), when="id<>:selected")
        history = [dict(row) for row in service.db.execute(
            f"""SELECT id,loop_id,run_id,ordinal,role,phase,status,meta_trace,artifacts,{earlier}
                FROM research_steps WHERE session_id=:session AND ordinal<=:ordinal AND status='committed' ORDER BY ordinal""",
            {"session": source_session, "ordinal": step["ordinal"], "selected": step_id})]
        for item in history:
            projected = item.pop("environments")
            original = item.pop("original_environments", None)
            if item["id"] == step_id:
                environments = checkpoint.get("execution_environments")
            elif original is not None:
                environments = json.loads(original).get("execution_environments")
            else:
                environments = json.loads(projected) if projected is not None else None
            if environments is not None:
                item["execution_environments"] = environments
            item.update(meta_trace=json.loads(item["meta_trace"]), artifacts=json.loads(item["artifacts"]), source_session_id=source_session)
        prior = inherited(service, source_session)
        native_id = checkpoint["completed_run_snapshot"]["id"]
        native = json.loads(service.store.require("research_native_snapshots", native_id)["snapshot"])
        conversation, mind, bounds = _records_at_commit(service, step)
        selected = {item["id"] for item in history}
        events = {"steps": [row for row in bounds if row["id"] in selected], "messages": {}}
        for message in conversation:
            seq = message.pop("event_seq")
            if seq is not None and message["actor"] == "human" and message["recipient"] is None:
                events["messages"][message["id"]] = seq
        if prior:
            history = prior["steps"] + history
            conversation = prior.get("conversation", []) + conversation
        if mind:
            mind.update(content=json.loads(mind["content"]), artifacts=json.loads(mind["artifacts"]))
        elif prior:
            mind = prior.get("spirit_memory")
        payload = {"origin": {"session_id": source_session, "step_id": step_id, "snapshot_id": reference["snapshot_id"],
                              "source_directory": reference["relative_path"], "target_directory": target,
                              "working_directory": working_directory},
                   "steps": history, "conversation": conversation, "spirit_memory": mind,
                   "input_events": {**(prior or {}).get("input_events", {}), source_session: events},
                   "goal_versions": goal_versions,
                   "checkpoint": checkpoint, "restored_files": restored}
        if prior:
            for name in ("memories", "legacy_pending_decisions", "legacy_origin"):
                if name in prior:
                    payload[name] = deepcopy(prior[name])
            if prior["origin"].get("format") == "qiushi-v08":
                # The import archive belongs to its original user-space path,
                # not the newly restored working directory or fork snapshot.
                payload["legacy_origin"] = deepcopy(prior["origin"])
        service.db.execute("""INSERT INTO research_inherited_context(session_id,payload,native)
            VALUES(:session,:payload,:native)""", {"session": destination, "payload": encode(payload), "native": encode(native)})
        from .trace_files import enqueue_step
        for source in history:
            native_step = service.store.one("SELECT id FROM research_steps WHERE id=:id AND status='committed'",
                                           {"id": source["id"]})
            if native_step:
                enqueue_step(service, native_step, target_session_id=destination)
        models = checkpoint.get("role_models", {})
        choices = deepcopy(models.get("roles", {}))
        for mode, actors in models.get("modes", {}).items():
            for actor, choice in actors.items():
                config = {"inherit": True} if choice.get("inherit") else {
                    key: deepcopy(value) for key, value in choice.items() if key != "revision"}
                choices.setdefault(actor, {"inherit": True}).setdefault("modes", {})[mode] = {**config, "revision": 1}
        if "default" in models:
            choices["default"] = {"fallback_models": models["default"].get("fallback_models", [])}
        for actor, choice in choices.items():
            config = {"inherit": True} if choice.get("inherit") else {key: value for key, value in choice.items() if key != "revision"}
            if choice.get("modes"):
                config["modes"] = choice["modes"]
            service.db.execute("""INSERT INTO research_role_models(session_id,actor,config,revision,updated_at)
                VALUES(:session,:actor,:config,1,:updated)""",
                {"session": destination, "actor": actor, "config": encode(config), "updated": now()})
        service.store.event(destination, "historical_fork", payload["origin"])
        service.db.execute("UPDATE research_forks SET state='completed' WHERE command_id=:command", {"command": command_id})
    return service.snapshot(destination)


def origin_summary(service, session_id):
    # Imported Step numbers need not be consecutive. Project the last saved
    # ordinal without transferring the conversation, checkpoints or native data.
    if service.db.dialect == "postgresql":
        # Extract both fields together. Index the steps array itself: PostgreSQL
        # 14 json #>> with a nested -1 can count an earlier array instead.
        query = """SELECT CAST(v.origin AS text),v.steps -> -1 ->> 'ordinal'
            FROM research_inherited_context, json_to_record(CAST(payload AS json)) AS v(origin json,steps json)
            WHERE session_id=:session"""
    else:
        query = """SELECT json_extract(payload,'$.origin'),json_extract(payload,'$.steps[#-1].ordinal')
            FROM research_inherited_context WHERE session_id=:session"""
    try:
        row = service.db.execute(query, {"session": session_id}).fetchone()
    except DataError as error:
        # v08 source records can contain escaped NUL, legal JSON that PostgreSQL
        # cannot convert to text. Only retry a standalone read on this error.
        if getattr(error.orig, "sqlstate", None) != "22P05" or service.db.in_transaction:
            raise
        saved = inherited(service, session_id)
        if not saved or saved.get("origin") is None:
            return None
        steps = saved.get("steps")
        return {"origin": saved["origin"], "ordinal": steps[-1].get("ordinal") if steps else None}
    if row is None or row[0] is None:
        return None
    return {"origin": json.loads(row[0]), "ordinal": int(row[1]) if row[1] is not None else None}


def inherited(service, session_id, *, native=False):
    columns = "payload,native" if native else "payload"
    row = service.store.one(f"SELECT {columns} FROM research_inherited_context WHERE session_id=:session",
                            {"session": session_id})
    if row is None:
        return None
    result = json.loads(row["payload"])
    if native:
        result["native"] = json.loads(row["native"])
    return result


def _validate_target(target):
    if not isinstance(target, str) or not target or "\x00" in target:
        raise ValueError("Fork target must be a new directory inside the user workspace")
    path = PurePosixPath(target)
    if path.is_absolute() or ".." in path.parts or "\\" in target or str(path) == ".":
        raise ValueError("Fork target must be a new directory inside the user workspace")
