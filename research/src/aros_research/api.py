"""Local research-domain adapter. The Rust host remains the execution owner."""
from __future__ import annotations

from concurrent.futures import Future, wait
from contextlib import closing, contextmanager, nullcontext, suppress
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import logging
import os
from pathlib import Path
import socket
import threading
from urllib.parse import parse_qs, unquote, urlsplit

from .client import HarnessError, host_metadata
from .database import StorageConfig, connect
from .storage.connection import SQLITE_POOL_SIZE
from .progress_reads import ProgressReaders
from .storage.sqlite_pool import SQLiteQueue
from .knowledge import UniverseError
from .http_body import BodyError, read_body
from .ttcs import Conflict, NotReady

LOG = logging.getLogger(__name__)
PREFIX = "/v1/research"
# Leave headroom for the response within one 30 s client request.
RECEIPT_WAIT = 20


class ApiError(ValueError):
    def __init__(self, status: int, code: str, message: str):
        self.status, self.code = status, code
        super().__init__(message)


class _LoopStart:
    def __init__(self):
        self.finished = Future()
        self.controls = None


class ResearchApplication:
    def __init__(self, data_dir: str | Path, gateway, *, wake=None, universe_executable=None, user_id=None,
                 personal_user_id=None, storage: StorageConfig | None = None):
        self.data_dir = Path(data_dir)
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.gateway = gateway
        self._pending_session_areas = {}
        self._loop_starts = {}
        self._creating = {}
        self._launch_lock = threading.Lock()
        self._launch_open = threading.Lock()
        from .trace_tools import ScalingReceipts
        self.scaling_receipts = ScalingReceipts()
        self.wake = wake or (lambda _: None)
        self.universe_executable = universe_executable
        self.user_id = os.environ.get("AROS_USER_ID") if user_id is None else user_id
        self.personal_user_id = (os.environ.get("AROS_PERSONAL_USER_ID")
                                 if personal_user_id is None else personal_user_id)
        self.storage = storage or StorageConfig.from_environment()
        # Bursts of watchers otherwise open and discard a copy of the SQLite schema per client.
        self._progress_readers = (ProgressReaders(SQLITE_POOL_SIZE)
                                  if self.storage.kind == "sqlite" else None)
        self._launches = SQLiteQueue(SQLITE_POOL_SIZE) if self.storage.kind == "sqlite" else None
        from .storage.transfer import assert_import_complete
        assert_import_complete(self.data_dir, self.storage)
        from .core.store import ResearchStore
        with closing(connect(self.db_target("research"))) as db:
            ResearchStore(db)

    def db_target(self, domain):
        return self.storage.target(self.data_dir / (domain + ".sqlite"), domain)

    def has_domain(self, domain):
        target = self.db_target(domain)
        if self.storage.kind == "sqlite":
            return target.local_path.is_file()
        with closing(connect(target)) as db:
            return db.execute("SELECT to_regclass(:table)",
                              {"table": target.schema + ".alembic_version"}).fetchone()[0] is not None

    def memory(self):
        from .memory import ResearchMemory
        from .support_api import SupportAPI
        support = SupportAPI(self)
        return ResearchMemory(support.universe(), support.dreaming())

    def tool_handlers(self, service):
        from .tools import ResearchTools
        from .support_api import SupportAPI
        return ResearchTools(self.data_dir, self.gateway, service,
                             universe_executable=self.universe_executable, storage=self.storage,
                             on_run_observed=SupportAPI(self).recover_run).handlers()

    def default_tools(self):
        from .tools import TTCS_TOOL
        from .knowledge.request_tool import KNOWLEDGE_REQUEST_TOOL
        from .source_tools import add_sources
        from .extension_actions import catalog
        capabilities = self.gateway.capabilities()
        tools = catalog([*capabilities["tools"], TTCS_TOOL], services=capabilities.get("extension_services", False))
        if self.universe_executable:
            tools.append(KNOWLEDGE_REQUEST_TOOL)
        add_sources(tools, knowledge=bool(self.universe_executable))
        return tools

    def prepare_session_areas(self, service, session_id):
        """Prepare support and working folders when opening an older Session."""
        from .workspace_layout import support_directory, workspace_folders
        session = service.store.require("research_sessions", session_id)
        key = (session_id, session["workspace_root"], session["session_directory"], session["working_directory"])
        ensure = getattr(self.gateway, "ensure_directory", None)
        pending = self._pending_session_areas.get(key)
        if ensure is None or pending == ():
            return
        if service.lifecycle.get("session", session_id)["deleted_at"]:
            return
        if pending is None:
            root = session["session_directory"]
            areas = {kind: support_directory(session_id, kind, session_root=root) for kind in ("memory", "scaling")}
            areas.update(workspace_folders(session["working_directory"], root))
            pending = areas.items()
        retry = []
        for kind, path in pending:
            try:
                ensure(path)
            except (HarnessError, OSError) as error:
                retry.append((kind, path))
                LOG.warning("Session %s %s area preparation failed: %s", session_id, kind, error)
        self._pending_session_areas[key] = tuple(retry)

    @contextmanager
    def service(self, *, sql_only=False, launching=False, command_id=None):
        """Keep the schema check and a short query batch on one connection when no external calls are needed."""
        from .core import ResearchService
        from .core.service import SessionFilesError
        # Avoid opening hundreds of cold SQLite handles at once. Only launches
        # share this lock, and release it before any queries or Host calls.
        with self._launch_open if launching and self._launches else nullcontext():
            db = connect(self.db_target("research"))
        with closing(db), (db.session() if sql_only else nullcontext()):
            shared_context = (lambda scope, *, task=None: self.memory().shared_context(scope, task=task)) if self.universe_executable else None
            from .long_memory_access import selected
            from .knowledge_access import context_map
            from .support_lifecycle import refresh as support_work
            from .support_controls import control as support_control
            from .knowledge.model_binding import bind_pending
            service = ResearchService(db, self.gateway,
                                  scaling_receipts=self.scaling_receipts,
                                  before_control=self._observe_starts,
                                  shared_context=shared_context,
                                  history_context=(lambda session_id, **kwargs: selected(self, session_id, **kwargs)) if self.universe_executable else None,
                                  knowledge_context=(lambda scope, session_id, **kwargs: context_map(self, scope, session_id, **kwargs)) if self.universe_executable else None,
                                  tool_catalog=self.default_tools,
                                  support_work=lambda service, session, loop, **selection:
                                      support_work(self, service, session, loop, **selection),
                                  support_control=lambda service, session, action, command, **owner:
                                      support_control(self, service, session, action, command, **owner),
                                  bind_deferred_models=lambda session_id, cursor:
                                      bind_pending(self.db_target("knowledge"), session_id, cursor)
                                      if self.has_domain("knowledge") else None)
            if self.universe_executable:
                from .observers.recovery import recover
                service.observer_recovery = lambda snapshot, checkpoint: recover(self, service, snapshot, checkpoint)
            try:
                yield service
            except SessionFilesError as error:
                # Nested operations must resume with the caller's command, not their creation subcommand.
                if command_id:
                    error.error["details"]["command_id"] = command_id
                raise

    @staticmethod
    def maintenance_read(method, target):
        if method != "GET":
            return False
        path = urlsplit(target).path
        if not path.startswith(PREFIX + "/"):
            return False
        parts = [unquote(part) for part in path[len(PREFIX) + 1:].split("/")]
        if len(parts) >= 3 and parts[0] == "projects" and parts[2] == "shared":
            parts = parts[3:]
        return (parts == ["sessions"] or
                len(parts) == 2 and parts[0] == "sessions" or
                len(parts) == 3 and parts[0] == "sessions" and parts[2] in {"messages", "events", "usage", "runs"} or
                len(parts) == 4 and parts[0] == "sessions" and parts[2] == "steps")

    @contextmanager
    def _starting_loop(self, session_id, command_id):
        key = session_id, command_id if isinstance(command_id, str) else None
        start = _LoopStart()
        with self._launch_lock:
            self._loop_starts.setdefault(key, set()).add(start)
        try:
            yield start
        finally:
            with self._launch_lock:
                starts = self._loop_starts[key]
                starts.remove(start)
                if not starts:
                    del self._loop_starts[key]
            start.finished.set_result(None)

    def _observe_starts(self, service, session_id, start=None):
        # A cancellation can be committed before an earlier POST even gets a
        # database handle. Capture the cursor before that write for those POSTs.
        from .core.execution_control import command_cursor

        if start is None:
            with self._launch_lock:
                waiting = [item for (sid, _), items in self._loop_starts.items()
                           if sid == session_id for item in items if item.controls is None]
            if not waiting:
                return
        else:
            waiting = [start]
        position = command_cursor(service, session_id)
        with self._launch_lock:
            for item in waiting:
                if item.controls is None:
                    item.controls = position

    @staticmethod
    def _await_launch(operations):
        if operations and wait(operations, timeout=RECEIPT_WAIT).not_done:
            raise ApiError(503, "launch_pending", "The original request is still in progress.")

    def _loop_receipt(self, session_id, query, project_access):
        """Confirm a default start after a lost reply without issuing another command."""
        from .core.store import CommandConflict
        from .views import read_snapshot

        if project_access and project_access.role == "viewer":
            raise ApiError(403, "read_only", "This project membership is read-only")
        keys = query.get("command_id", [])
        if len(keys) != 1 or not keys[0]:
            raise ApiError(400, "invalid_request", "Select one launch command")
        command_id = keys[0]
        # Wait only for this command, outside SQL. A finished POST is not
        # confirmation: check the committed command and the current Loop.
        with self._launch_lock:
            starts = tuple(item.finished for item in self._loop_starts.get((session_id, command_id), ()))
        self._await_launch(starts)
        with self.service(sql_only=True) as service, read_snapshot(service.db):
            try:
                saved = service.store.replay(command_id, "start_loop",
                    {"session_id": session_id, "goal": None, "mode": None})
            except CommandConflict:
                saved = None
            if saved and service.store.one("""SELECT id FROM research_sessions
                    WHERE id=:session AND current_loop=:loop""", {"session": session_id, "loop": saved["id"]}):
                return {"id": session_id, "command_id": command_id, "current_loop": saved["id"]}
        raise ApiError(404, "not_found", "No matching current launch")

    def _create_session(self, payload, query, command_id, project_access):
        from .core.store import encode
        from .human_identity import current_user_id

        if not isinstance(command_id, str) or not command_id or project_access is not None:
            return self._create(payload, query, command_id, project_access)

        # A second connection can arrive while the first is queued or still
        # preparing its directories. A full Session and a receipt are distinct replies.
        key = current_user_id(), command_id, query.get("view", ["full"])[0]
        with self._launch_lock:
            active = self._creating.get(key)
            if active is None:
                result = Future()
                self._creating[key] = (payload, result)
        if active is not None:
            original, result = active
            self._await_launch([result])
            receipt = result.result()
            if receipt is not None and encode(original) == encode(payload):
                return receipt
            # A failed original may have recorded the command but not finished
            # the workspace. Replay checks the input and completes that work.
            return self._create(payload, query, command_id, project_access)
        receipt = None
        try:
            receipt = self._create(dict(payload), query, command_id, project_access)
            return receipt
        finally:
            with self._launch_lock:
                del self._creating[key]
            result.set_result(receipt)

    def _create(self, payload, query, command_id, project_access):
        from .knowledge.human_sources import bind, validate
        from .views import session_view

        view = query.get("view", ["full"])[0]
        if view not in {"full", "receipt"}:
            raise ApiError(400, "invalid_request", "Choose full or receipt for Session creation")
        goal = payload.pop("goal")
        if "tools" not in payload:
            payload["tools"] = self.default_tools()
            payload["tool_policy"] = "host"

        with self.service(launching=True, command_id=command_id) as service:
            created = service.create_session(goal, command_id=command_id,
                include_snapshot=False, launch_queue=self._launches, **payload,
                source_validator=lambda session, sources: validate(self, session, sources, project_access=project_access))
            original = service.store.one("""SELECT * FROM research_messages
                WHERE session_id=:session AND kind='original_goal' ORDER BY seq LIMIT 1""", {"session": created["id"]})
            if original and json.loads(original["sources"]):
                from .core.service import decoded
                bind(self, service, created["id"], decoded(original, "content"))
            return created if view == "receipt" else session_view(service, created["id"])

    def dispatch(self, method: str, target: str, body=None, *, project_access=None, read_only=False):
        url = urlsplit(target)
        if method == "GET" and url.path == "/health":
            health = {"status": "ready", "component": "research", "protocol": 1}
            if os.environ.get("AROS_INSTANCE_ID"):
                health["instance_id"] = os.environ["AROS_INSTANCE_ID"]
            return health
        if not url.path.startswith(PREFIX + "/"):
            raise ApiError(404, "not_found", "No such research endpoint")
        parts = [unquote(part) for part in url.path[len(PREFIX) + 1:].split("/")]
        messages = method == "GET" and len(parts) >= 3 and parts[-3] == "sessions" and parts[-1] == "messages"
        query = parse_qs(url.query, keep_blank_values=messages)
        from .loop_compat import metadata
        if len(parts) >= 3 and parts[-1] == "cycles":
            parts[-1] = "loops"
        query = metadata(query)
        if len(parts) >= 3 and parts[0] == "projects" and parts[2] == "shared":
            from .shared import dispatch
            return dispatch(self, method, parts[1], parts[3:], query, body, project_access, read_only=read_only)
        payload = metadata(dict(body or {}))
        command_id = payload.pop("command_id", None)
        if self.user_id:
            if "scope" in payload:
                scope = dict(payload["scope"])
                if scope.get("user_id", self.user_id) != self.user_id:
                    raise ApiError(403, "wrong_user", "Research scope belongs to another user")
                scope["user_id"] = self.user_id
                payload["scope"] = scope
            if query.get("user_id", [self.user_id]) != [self.user_id]:
                raise ApiError(403, "wrong_user", "Research scope belongs to another user")
            if method == "GET" and (parts in (["sessions"], ["projects"], ["groups"], ["messages", "search"])
                                    or parts[0] in {"dreaming", "knowledge", "ttcs"}):
                query["user_id"] = [self.user_id]
        if parts == ["seedenv"]:
            from .seedenv_api import dispatch
            workspace = host_metadata(self.gateway)["workspace_root"]
            return dispatch(self, workspace, method, query, payload, command_id)
        if parts == ["extensions"]:
            from .extension_api import dispatch
            workspace = host_metadata(self.gateway)["workspace_root"]
            return dispatch(self, workspace, method, query, payload, command_id)
        if parts[0] in {"ttcs", "dreaming", "universe", "knowledge"}:
            from .support_api import SupportAPI
            return SupportAPI(self).dispatch(method, parts, query, payload, command_id)
        if parts[0] in {"notifications", "notification-channels", "notification-deliveries"}:
            from .notifications.api import dispatch
            return dispatch(self, method, parts, query, payload)
        if method == "GET" and len(parts) == 2 and parts[0] == "sessions" and query.get("view") == ["loop_receipt"]:
            return self._loop_receipt(parts[1], query, project_access)
        if method == "GET" and len(parts) == 2 and parts[0] == "sessions" and query.get("view") == ["progress"]:
            from .core.execution_control import attach_control
            from .views import progress
            after = int(query["events_after"][0]) if "events_after" in query else None
            if self._progress_readers:
                return self._progress_readers.read(self, parts[1], after)
            with self.service(sql_only=True) as service:
                session = progress(service, parts[1], events_after=after)
            return attach_control(self.gateway, session)
        if method == "POST" and parts == ["sessions"]:
            return self._create_session(payload, query, command_id, project_access)
        start = method == "POST" and len(parts) == 3 and parts[0] == "sessions" and parts[2] == "loops"
        pending = self._starting_loop(parts[1], command_id) if start else nullcontext()
        with pending as opening, self.service(launching=start, command_id=command_id) as service:
            if parts == ["model-defaults"]:
                from .core.model_defaults import configure, read
                user_id = (query.get("user_id", [self.user_id])[0] if method == "GET"
                           else payload.pop("user_id", self.user_id))
                if self.user_id is not None and user_id != self.user_id:
                    raise ApiError(403, "wrong_user", "Model defaults belong to another user")
                if method == "GET":
                    return read(service, user_id)
                if method == "POST":
                    return configure(service, user_id=user_id, command_id=command_id, **payload)
                raise ApiError(405, "method_not_allowed", "Model defaults support GET and POST")
            if parts == ["statistics"] and method == "GET":
                from .statistics import research_statistics
                return research_statistics(service, self.user_id)
            if parts == ["scheduled-tasks", "execute"] and method == "POST":
                from .scheduled_tasks import execute
                return execute(self, service, command_id=command_id, **payload)
            if parts == ["legacy", "v08", "continuation"] and method == "POST":
                from .knowledge_access import source_path
                from .legacy_continuation import continue_v08
                root = host_metadata(self.gateway)["workspace_root"]
                source = source_path(payload.pop("source"), root, resolve=False, gateway=self.gateway)
                runtime_source = payload.pop("runtime_source", None)
                if runtime_source is not None:
                    runtime_source = source_path(runtime_source, root, resolve=False, gateway=self.gateway)
                payload.pop("workspace_root", None)
                return continue_v08(service, source, workspace_root=root,
                                    runtime_source=runtime_source, command_id=command_id, **payload)
            if parts == ["project-summaries"] and method == "POST":
                return service.organization.project_summaries(**payload)
            from .views import conversation, session_view, step_view
            if len(parts) == 3 and parts[0] in {"projects", "sessions"} and parts[2] == "purge":
                from .purge import ResearchPurge
                owner = ResearchPurge(self, service)
                kind = "project" if parts[0] == "projects" else "session"
                if method == "GET":
                    return owner.get(kind, parts[1])
                if method == "POST":
                    return owner.request(kind, parts[1], command_id=command_id, **payload)
                raise ApiError(405, "method_not_allowed", "Permanent deletion supports GET and POST")
            if method != "GET" and len(parts) > 1 and parts[0] in {"projects", "sessions"}:
                from .purge import ensure_not_purging
                ensure_not_purging(service, "project" if parts[0] == "projects" else "session", parts[1])
            if parts == ["messages", "search"] and method == "GET":
                from .message_search import search
                scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                return search(service, scope=scope, query=query.get("query", [None])[0],
                              session_id=query.get("session_id", [None])[0],
                              project_filter=query.get("project_filter", ["all"])[0],
                              archive=query.get("archive", ["all"])[0], life=query.get("life", ["active"])[0],
                              limit=int(query.get("limit", ["50"])[0]), cursor=query.get("cursor", [None])[0])
            if len(parts) == 3 and parts[0] in {"projects", "sessions"} and parts[2] == "lifecycle":
                from .lifecycle import lifecycle_request
                kind = "project" if parts[0] == "projects" else "session"
                result = lifecycle_request(service, kind, parts[1], method, payload, command_id)
                if method == "POST":
                    for session_id in result["affected_session_ids"]:
                        self.wake(session_id)
                return result
            if parts[0] in {"projects", "groups"}:
                organization = service.organization
                if len(parts) == 3 and parts[0] == "groups" and parts[2] in {"messages", "control", "controls"}:
                    from .group_commands import group_request
                    result = group_request(service, parts[1], parts[2], method, payload, command_id, query)
                    if method == "POST":
                        for delivery in result["deliveries"]:
                            self.wake(delivery["session_id"])
                    return result
                if len(parts) == 1 and method == "GET":
                    scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                    return organization.list(parts[0], scope=scope, limit=int(query.get("limit", ["100"])[0]),
                                             after=query.get("after", [""])[0], life=query.get("life", ["active"])[0],
                                             query=query.get("query", [""])[0])
                if len(parts) == 2 and method == "GET":
                    if parts[0] == "projects":
                        return organization.project(parts[1])
                    return organization.group(parts[1], revision=int(query["revision"][0]) if "revision" in query else None)
                if len(parts) in {1, 2} and method == "POST":
                    kind = "project" if parts[0] == "projects" else "group"
                    if len(parts) == 2:
                        payload[kind + "_id"] = parts[1]
                    result = getattr(organization, "save_" + kind)(command_id=command_id, **payload)
                    if kind == "group":
                        self.wake(None)
                    return result
                if len(parts) == 3 and parts[0] == "groups" and parts[2] == "exchange" and method == "POST":
                    result = organization.exchange(parts[1], command_id=command_id, **payload)
                    for delivery in result["deliveries"]:
                        self.wake(delivery["session_id"])
                    return result
            if parts == ["sessions"]:
                if method == "GET":
                    scope = {key: query[key][0] for key in ("user_id", "workspace_id", "project_id") if key in query}
                    return service.list_sessions(scope=scope or None, status=query.get("status", [None])[0],
                                                 limit=int(query.get("limit", ["100"])[0]),
                                                 cursor=query.get("cursor", [None])[0], query=query.get("query", [None])[0],
                                                 page=query.get("page", ["0"])[0] == "1", archive=query.get("archive", ["active"])[0],
                                                 life=query.get("life", ["active"])[0],
                                                 project_filter=query.get("project_filter", ["all"])[0])
            if len(parts) >= 2 and parts[0] == "sessions":
                session_id = parts[1]
                action = parts[2] if len(parts) == 3 else None
                if len(parts) == 5 and parts[2] == "messages" and parts[4] == "retry" and method == "POST":
                    result = service.retry_reply(session_id, parts[3], command_id=command_id, **payload)
                    self.wake(session_id)
                    return result
                if action == "work" and method == "GET":
                    from .loop_work import read
                    owner = project_access is None or project_access.actor == project_access.owner
                    return {"session_id": session_id, **read(service, session_id, include_details=owner)}
                if action == "support-results" and method == "GET":
                    from .support_results import list_results
                    service.store.require("research_sessions", session_id)
                    return list_results(service, session_id, loop_id=query.get("loop_id", [None])[0],
                                        after=query.get("after", [None])[0], limit=int(query.get("limit", ["100"])[0]),
                                        result_id=query.get("result_id", [None])[0],
                                        catalog_limit=int(query["catalog_limit"][0]) if "catalog_limit" in query else None,
                                        origin_run_id=query.get("origin_run_id", [None])[0],
                                        kind=query.get("kind", [None])[0], view=query.get("view", ["full"])[0],
                                        order=query.get("order", ["asc"])[0])
                if action == "project":
                    from .session_projects import project_request
                    return project_request(service, session_id, method, payload, command_id, user_id=self.user_id)
                if action == "access" and method == "GET":
                    from .workspace_layout import context_locations
                    self.prepare_session_areas(service, session_id)
                    session = service.store.require("research_sessions", session_id)
                    from .observers.access import require_run, visible_runs
                    if query.get("observer_run_id"):
                        require_run(self, service, session_id, query["observer_run_id"][0])
                    observer_ids = visible_runs(self, service, session_id, query.get("observer_run_ids", []))
                    return {"session_id": session_id, "scope": json.loads(session["scope"]),
                            "observer_run_ids": observer_ids,
                            "session_directory": session["session_directory"],
                            "working_directory": session["working_directory"],
                            "file_locations": context_locations(session["working_directory"], session["session_directory"],
                                                                session_id=session_id)}
                if action == "metadata":
                    from .session_metadata_api import metadata_request
                    return metadata_request(service, session_id, method, payload, command_id)
                if parts[2:] == ["instructions", "files"] and method == "POST":
                    from .instruction_files import sync
                    result = sync(service, session_id, **payload)
                    self.wake(session_id)
                    return {"session_id": session_id, "files": result}
                if action == "instructions" and method in {"GET", "POST"}:
                    from . import instruction_access
                    if method == "GET":
                        return instruction_access.read(service, session_id, target=query.get("target", [None])[0],
                            revision=int(query["revision"][0]) if "revision" in query else None)
                    result = instruction_access.revise(service, session_id, command_id=command_id,
                        source={"kind": "human", "reference": payload.pop("source", None)}, **payload)
                    self.wake(session_id)
                    return result
                if len(parts) == 2 and method == "GET":
                    from .core.execution_control import detail
                    if query.get("view") == ["workspace"] and query.get("projection") == ["watch"]:
                        from .views import watch
                        return detail(service, watch(service, session_id))
                    if query.get("view") == ["workspace"] and query.get("projection") == ["panel"]:
                        return detail(service, session_view(service, session_id, view="workspace",
                                                            include_work=False, panel=True))
                    if query.get("view") == ["workspace"] and query.get("projection") == ["outputs"]:
                        from .views import published_files
                        return published_files(service, session_id, int(query["step"][0]) if "step" in query else None,
                                               previous_files=query.get("previous_files") != ["0"])
                    if not read_only:
                        self.prepare_session_areas(service, session_id)
                    return detail(service, session_view(service, session_id, view=query.get("view", ["full"])[0],
                        include_work=query.get("include_work") != ["false"]))
                if action == "runs" and method == "GET" and len(parts) == 3:
                    from .trace_history import page
                    return page(service, session_id,
                        **{key: query[key][0] for key in ("section", "step_id", "loop_id", "run_id", "before", "after", "around") if key in query},
                        limit=int(query.get("limit", ["10"])[0]))
                if action == "usage" and method == "GET":
                    from .core.allowance import session_usage
                    return session_usage(service, session_id)
                if action == "trace-input" and method == "GET":
                    if project_access is not None and project_access.actor != project_access.owner:
                        raise ApiError(403, "owner_required", "Only the project owner can open original Run inputs")
                    from .trace_tools import read_input
                    return read_input(service, session_id, query.get("path", [""])[0],
                        run_id=query.get("run_id", [None])[0],
                        offset=int(query.get("offset", ["0"])[0]), limit=int(query.get("limit", ["8192"])[0]))
                if parts[2:3] == ["tool-history"] and method == "GET":
                    from . import trace_tools
                    if parts[3:] == ["turn"]:
                        return trace_tools.read_turn(service, session_id, query.get("path", [""])[0],
                            int(query.get("call", ["0"])[0]), offset=int(query["offset"][0]) if "offset" in query else None)
                    if parts[3:] == ["stats"]:
                        return trace_tools.statistics(service, session_id, name=query.get("name", [None])[0])
                    if len(parts) == 3:
                        return trace_tools.page(service, session_id, name=query.get("name", [None])[0],
                            before=int(query["before"][0]) if "before" in query else None,
                            limit=int(query.get("limit", ["20"])[0]))
                    if len(parts) == 5:
                        return trace_tools.read(service, session_id, parts[3], parts[4],
                            summary=query.get("view") == ["summary"], offset=int(query["offset"][0]) if "offset" in query else None)
                if action == "origin" and method == "GET":
                    from .history import inherited, origin_summary
                    service.store.require("research_sessions", session_id)
                    view = query.get("view", ["full"])[0]
                    if view == "summary":
                        return origin_summary(service, session_id)
                    if view != "full":
                        raise ValueError("Unknown origin view")
                    return inherited(service, session_id, native=query.get("native", ["0"])[0] == "1")
                if action == "forks" and method == "POST":
                    from .history import fork
                    result = fork(service, session_id, command_id=command_id, **payload)
                    return session_view(service, result["id"])
                if len(parts) == 4 and parts[2] == "steps" and method == "GET":
                    return step_view(service, session_id, parts[3], view=query.get("view", ["full"])[0],
                                     previous_files=query.get("previous_files", ["0"])[0] == "1")
                if len(parts) >= 3 and parts[2] in {"trajectory", "progress", "copilot"}:
                    from .observers.api import dispatch as observers
                    result = observers(self, service, method, session_id, parts[2:], query, payload, command_id,
                                       viewer=project_access is not None and project_access.role == "viewer")
                    if result is not None:
                        return result
                if parts[2:] == ["explanations", "export"] and method == "GET":
                    from .trajectory_export import read
                    return read(service, session_id, language=query.get("language", ["auto"])[0])
                if parts[2:] == ["explanations", "config"] and method in {"GET", "PUT"}:
                    from .step_explanations import configuration, configure
                    if method == "GET":
                        return configuration(service, session_id)
                    result = configure(service, session_id, command_id=command_id, **payload)
                    self.wake(None)
                    return result
                if len(parts) == 5 and parts[2] == "steps" and parts[4] == "explanations" and method == "GET":
                    from .step_explanations import read
                    return read(service, session_id, parts[3], language=query.get("language", [None])[0],
                                source_version=query.get("source_version", [None])[0])
                if len(parts) == 5 and parts[2] == "steps" and parts[4] == "explanations" and method == "POST":
                    from .progress.spectrum import refresh
                    result = refresh(service, session_id, parts[3], command_id=command_id, **payload)
                    self.wake(None)
                    return result
                if len(parts) == 6 and parts[2] == "steps" and parts[4:] == ["explanations", "source"] and method == "GET":
                    from .step_explanations import read_source
                    return read_source(service, session_id, parts[3], query["source_version"][0])
                if parts[2:] == ["execution-target"] and method in {"GET", "PUT"}:
                    from .core.execution_target import read, configure
                    return read(service, session_id) if method == "GET" else configure(service, session_id, payload)
                if parts[2:] == ["context-policy"] and method in {"GET", "POST"}:
                    from .core.context_policy import configuration, configure
                    if method == "GET":
                        return configuration(service, session_id)
                    result = configure(service, session_id, command_id=command_id, **payload)
                    self.wake(session_id)
                    return result
                if parts[2:] and parts[2] == "context":
                    from .context_recovery import ContextRecovery
                    recovery = ContextRecovery(self, service)
                    if len(parts) == 4 and method == "GET":
                        return recovery.get(session_id, parts[3])
                    if len(parts) == 3 and method == "GET":
                        return recovery.list(session_id, limit=int(query.get("limit", ["100"])[0]))
                    if len(parts) == 3 and method == "POST":
                        result = recovery.request(session_id, command_id=command_id, **payload)
                        self.wake(None)
                        return result
                if action == "messages" and method == "GET":
                    publication = query.get("publication_run_id")
                    response_step = query.get("response_step_id")
                    if response_step is not None and (len(response_step) != 1 or not response_step[0].strip()
                            or "message_ids" in query or query.get("view") == ["outline"]):
                        raise ValueError("Select one reply Step without message IDs or an outline")
                    if publication is not None and (len(publication) != 1 or query.get("view") == ["outline"]):
                        raise ValueError("Select one publication Run without an outline")
                    if query.get("view") == ["outline"]:
                        from .views import conversation_outline
                        return conversation_outline(service, session_id,
                            before=int(query["before"][0]) if "before" in query else None,
                            limit=int(query.get("limit", ["80"])[0]))
                    page = conversation(service, session_id,
                                        before=int(query["before"][0]) if "before" in query else None,
                                        after=int(query["after"][0]) if "after" in query else None,
                                        message_ids=query.get("message_ids"),
                                        publication_run_id=publication[0] if publication else None,
                                        response_step_id=response_step[0] if response_step else None,
                                        include_selections=query.get("include_selections") == ["true"],
                                        include_work=query.get("include_work") != ["false"],
                                        query=query.get("query", [None])[0],
                                        limit=int(query.get("limit", ["80"])[0]))
                    # Older clients decode message outputs with a strict schema.
                    if query.get("file_errors") != ["1"]:
                        for item in page["items"]:
                            if item.get("outputs"):
                                item["outputs"].pop("file_errors", None)
                    return page
                if action == "mode" and method in {"GET", "POST"}:
                    from .core.modes import read, revise, view
                    if method == "POST":
                        result = revise(service, session_id, command_id=command_id, **payload)
                        self.wake(session_id)
                        return result
                    if "revision" in query:
                        return read(service, session_id, int(query["revision"][0]))
                    return view(service, session_id)
                if action == "events" and method == "GET":
                    if query.get("view") == ["cursor"]:
                        from .views import positions
                        return positions(service, session_id)
                    return service.events(session_id, after=int(query.get("after", ["0"])[0]),
                                          limit=int(query.get("limit", ["200"])[0]))
                if action == "memory-sources" and method == "GET":
                    from .capture import sources
                    return sources(service, session_id)
                if len(parts) >= 3 and parts[2] == "spirit-memory":
                    from .spirit.memory_access import dispatch
                    return dispatch(self, service, session_id, method, parts[3:], query, payload, command_id)
                if parts[2:] == ["memory", "history"] and method == "GET":
                    from .long_memory.history_read import history_page
                    service.store.require("research_sessions", session_id)
                    return history_page(self.db_target("long_memory"), session_id,
                                        after=int(query.get("after", ["0"])[0]),
                                        limit=int(query.get("limit", ["50"])[0]))
                if parts[2:] == ["memory", "revisions"] and method == "POST":
                    from .long_memory_access import revise
                    return revise(self, service, session_id, command_id=command_id, **payload)
                if len(parts) == 6 and parts[2:4] == ["memory", "jobs"] and parts[5] == "input" and method == "POST":
                    from .long_memory_access import task_input
                    return task_input(self, service, session_id, parts[4], command_id=command_id, **payload)
                if parts[2:] == ["memory", "search"] and method == "POST":
                    from .long_memory_access import owner
                    service.store.require("research_sessions", session_id)
                    memory = owner(self)
                    return memory.select_memory(session_id, task=payload["query"],
                        limit=payload.get("limit", 20), max_tokens=payload.get("max_tokens", 8192))["retrieved_history"]
                if parts[2:] == ["memory", "source"] and method == "POST":
                    from .long_memory_access import read_source
                    from .views import decode
                    session = decode(service.store.require("research_sessions", session_id), "scope")
                    if payload["ref"].get("session_id") != session_id:
                        raise ApiError(404, "not_found", "No such historical source in this Session")
                    return read_source(self.data_dir, self.gateway, scope=session["scope"], storage=self.storage, **payload)
                if len(parts) == 5 and parts[2:4] == ["memory", "jobs"] and method in {"GET", "POST"}:
                    from .long_memory_access import job_action
                    if method == "POST" and (not command_id or "action" not in payload):
                        raise ApiError(400, "invalid_request", "A memory job operation needs action and command_id")
                    result = job_action(self, service, session_id, parts[4],
                                        payload.get("action") if method == "POST" else None, command_id=command_id,
                                        **({"child_after": query.get("child_after", [None])[0],
                                            "child_limit": int(query.get("child_limit", ["100"])[0])}
                                           if method == "GET" else {}))
                    if method == "POST":
                        self.wake(None)
                    return result
                if action == "memory" and method in {"GET", "POST"}:
                    from .long_memory_access import configure, view
                    if not self.universe_executable:
                        raise ApiError(503, "not_configured", "Long memory requires Universe publication")
                    if method == "POST":
                        configure(self, service, session_id, **payload)
                        self.wake(None)
                    return view(self, service, session_id)
                if action == "models" and method == "GET":
                    from .core.model_view import view
                    return view(service, session_id)
                if action == "extensions":
                    from .extension_api import dispatch
                    workspace = service.store.require("research_sessions", session_id)["workspace_root"]
                    return dispatch(self, workspace, method, query, payload, command_id)
                if method == "POST":
                    if action == "messages":
                        from .knowledge.human_sources import bind, validate
                        result = service.message(session_id, payload["text"], request_reply=True,
                            recipient=payload.get("recipient"), command_id=command_id, sources=payload.get("sources"),
                            source_validator=lambda session, sources: validate(self, session, sources, project_access=project_access))
                        bind(self, service, session_id, result)
                        service.response_to_message(session_id, result["id"],
                                                    command_id="reply:" + result["id"])
                    elif action == "loops":
                        from .loop_compat import start_fields
                        self._observe_starts(service, session_id, opening)
                        result = service.start_loop(session_id, command_id=command_id,
                                                    observed_controls=opening.controls,
                                                    include_snapshot=False, launch_queue=self._launches,
                                                    **start_fields(payload))
                    elif action == "control":
                        operation = payload.pop("action")
                        controls = {"pause": service.pause, "resume": service.resume,
                                    "cancel": service.cancel, "retry": service.retry_step}
                        if operation not in controls:
                            raise ApiError(400, "invalid_request", "Unknown research control")
                        controls[operation](session_id, command_id=command_id, include_snapshot=False, **payload)
                    elif action == "goals":
                        service.revise_goal(session_id, command_id=command_id, include_snapshot=False, **payload)
                    elif action == "budget":
                        from .core.budget import update_budget
                        update_budget(service, session_id, command_id=command_id, include_snapshot=False, **payload)
                    elif action == "models":
                        from .core.models import configure
                        from .core.model_view import applications
                        result = configure(service, session_id, command_id=command_id, **payload)
                        result = {**result, "applications": applications(service, session_id)}
                    elif action == "model-defaults":
                        from .core.model_defaults import apply
                        from .core.model_view import applications
                        result = apply(service, session_id, command_id=command_id, **payload)
                        result = {**result, "applications": applications(service, session_id)}
                    elif action == "spirit":
                        result = service.spirit(session_id, command_id=command_id, **payload)
                    elif action == "branches":
                        result = service.branch(session_id, command_id=command_id, **payload)
                    elif action == "advance":
                        service.advance(session_id, include_snapshot=False)
                    else:
                        raise ApiError(404, "not_found", "No such Session operation")
                    self.wake(session_id)
                    if action == "loops" and query.get("view") == ["receipt"]:
                        return result
                    if action in {"loops", "control", "goals", "budget", "advance"}:
                        from .core.execution_control import detail
                        return detail(service, session_view(service, session_id))
                    return result
            if len(parts) == 3 and parts[0] == "decisions" and parts[2] in {"resolve", "withdraw"} and method == "POST":
                if parts[2] == "withdraw":
                    result = service.withdraw_decision(parts[1], reason=payload.get("reason"), command_id=command_id)
                else:
                    result = service.resolve_decision(parts[1], payload.get("answer"),
                                                      answers=payload.get("answers"), command_id=command_id)
                self.wake(result["session_id"])
                return result
            if len(parts) == 3 and parts[0] == "branches" and parts[2] == "merge" and method == "POST":
                result = service.merge_branch(parts[1], command_id=command_id)
                self.wake(result["session_id"])
                return result
        raise ApiError(404, "not_found", "No such research endpoint")


class ResearchHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    # Absorb connections arriving together while the accept loop is occupied.
    request_queue_size = socket.SOMAXCONN

    def __init__(self, address, application: ResearchApplication, *, maintenance=None):
        from .maintenance import Maintenance
        self.application = application
        self.maintenance = maintenance if maintenance is not None else Maintenance()
        self.maintenance.bind_storage(getattr(application, "data_dir", None))
        self._idle_lock = threading.Lock()
        self._idle: set[socket.socket] = set()
        super().__init__(address, ResearchHandler)

    def server_close(self):
        self.maintenance.begin_shutdown()
        super().server_close()
        # ThreadingHTTPServer closes the listener but leaves persistent clients
        # connected to this owner, even after a replacement binds the same port.
        with self._idle_lock:
            for client in self._idle:
                with suppress(OSError):
                    client.shutdown(socket.SHUT_RDWR)


class ResearchHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def handle_one_request(self):
        with self.server._idle_lock:
            if self.server.fileno() < 0:
                self.close_connection = True
                return
            self.server._idle.add(self.connection)
        super().handle_one_request()

    def finish(self):
        with self.server._idle_lock:
            self.server._idle.discard(self.connection)
        super().finish()

    def log_message(self, format, *args):
        LOG.debug("HTTP " + format, *args)

    def do_GET(self):
        self._dispatch()

    def do_POST(self):
        self._dispatch()

    def do_PUT(self):
        self._dispatch()

    def _dispatch(self):
        with self.server._idle_lock:
            self.server._idle.discard(self.connection)
        path = urlsplit(self.path).path
        control = path == "/_aros/maintenance"
        health = self.command == "GET" and path == "/health"
        read_only = (self.server.maintenance.requested.is_set() and
                     not self.server.maintenance.shutdown_requested.is_set() and
                     self.server.application.maintenance_read(self.command, self.path))
        # Admission includes receiving the body and sending the committed result.
        with self.server.maintenance.operation(allow_draining=control or health or read_only) as admitted:
            if not admitted:
                self.close_connection = True
                self._json(503, {"code": "maintenance", "message": "Research service is draining; retry after restart"})
                return
            self._dispatch_admitted(control, health, read_only)

    def _dispatch_admitted(self, control, health, read_only):
        body = None
        try:
            if control:
                if not self.server.maintenance.authorized(self.headers.get("Authorization")):
                    self.close_connection = True
                    raise ApiError(401, "unauthorized", "Maintenance requires the launcher control token")
                if self.command != "POST":
                    raise ApiError(405, "method_not_allowed", "Maintenance requires POST")
            try:
                raw_body = read_body(self.rfile, self.headers)
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                self.close_connection = True
                return
            if self.command in {"POST", "PUT"}:
                body = json.loads(raw_body) if raw_body else {}
                if not isinstance(body, dict):
                    raise ValueError("Request body must be a JSON object")
            if control:
                if body == {"action": "shutdown"}:
                    result = self.server.maintenance.begin_shutdown()
                elif body == {"action": "quiesce"}:
                    result = self.server.maintenance.begin_quiesce()
                else:
                    raise ApiError(400, "invalid_request", "Maintenance supports action=quiesce or shutdown")
            else:
                from .human_identity import human_request
                from .shared import ProjectAccess
                actor = (self.headers.get("x-aros-actor-user-id") or self.server.application.user_id
                         or self.server.application.personal_user_id)
                with human_request(actor):
                    result = self.server.application.dispatch(self.command, self.path, body,
                        project_access=ProjectAccess.from_headers(self.headers), read_only=read_only)
                if health and self.server.maintenance.requested.is_set():
                    result["status"] = "draining"
            self._json(200, result)
        except BodyError as exc:
            self.close_connection = True
            self._json(exc.status, {"code": "invalid_request", "message": str(exc)})
        except ApiError as exc:
            self._json(exc.status, {"code": exc.code, "message": str(exc)})
        except HarnessError as exc:
            self._json(exc.status, exc.error)
        except (Conflict, NotReady) as exc:
            self._json(409, {"code": "conflict", "message": str(exc)})
        except UniverseError as exc:
            status = {"not_found": 404, "invalid_request": 400, "conflict": 409,
                      "unavailable": 503, "timeout": 503}.get(exc.code, 500)
            details = getattr(exc, "details", None)
            self._json(status, {"code": exc.code, "message": str(exc), **({"details": details} if details else {})})
        except KeyError as exc:
            self._json(404, {"code": "not_found", "message": str(exc)})
        except (ValueError, TypeError) as exc:
            self._json(400, {"code": "invalid_request", "message": str(exc)})
        except Exception as exc:
            from .continuation_errors import category
            if category(exc) == "contention":
                message = "The research database is busy."
                if body and body.get("command_id"):
                    message += " If you retry, use the same command_id and input."
                self._json(503, {"code": "database_busy", "message": message})
                return
            LOG.exception("Research request failed")
            self._json(500, {"code": "research_error", "message": "Research operation failed; see the service log"})

    def _json(self, status, value):
        from .loop_compat import public_aliases
        value = public_aliases(value)
        data = json.dumps(value, ensure_ascii=False).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            if self.server.maintenance.requested.is_set():
                self.close_connection = True
            if self.close_connection:
                self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            self.close_connection = True
