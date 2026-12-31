"""Session/Loop/Step authority using the shared Rust Run gateway."""
from __future__ import annotations

from copy import deepcopy
from contextlib import nullcontext
from functools import cached_property
import base64
import json
from pathlib import PurePosixPath
from typing import TYPE_CHECKING, Literal

from aros_research.client import HarnessError
from aros_research.context import ContextCompiler, MODES, ROLES
from aros_research.context.compiler import text_message
from aros_research.database import Connection
from aros_research.storage.sql import json_text
from aros_research.spirit.communication import validate_actor, tool_result
from aros_research.workspace_layout import session_directory as standard_session_directory
from aros_research.workspace_layout import initial_directories, workspace_directory
from .session_ids import allocate_session_id
from .context_policy import UNSET
from .store import ResearchStore, encode, identity, now, validate_session_id

if TYPE_CHECKING:
    from aros_research.harness import RunGateway

TERMINAL = {"completed", "failed", "cancelled"}


def decoded(row, *fields):
    if row is None:
        return None
    result = dict(row)
    for key in ("trace_spec", "trace_snapshot", "trace_checkpoint", "trace_record", "control_data"):
        result.pop(key, None)
    for key in fields:
        if result.get(key) is not None:
            result[key] = json.loads(result[key])
    if "content" in fields:
        for key in ("sources", "conversation_anchor"):
            if isinstance(result.get(key), str):
                result[key] = json.loads(result[key])
    return result


def nonempty(value, label):
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{label} must be nonempty text")
    return value


class SessionFilesError(HarnessError):
    """The Session is committed even though its files are not ready."""

    def __init__(self, session_id, cause):
        super().__init__(cause.status, {
            **cause.error,
            "message": f"Session {session_id} was saved. File setup failed. {cause}",
            "details": {**(cause.error.get("details") or {}), "session_id": session_id},
        })


class ResearchService:
    """One connection per worker. Reads never dispatch research or model work."""

    def __init__(self, database: Connection, gateway: RunGateway, *, shared_context=None, history_context=None,
                 knowledge_context=None, tool_catalog=None, support_work=None, support_control=None,
                 bind_deferred_models=None, scaling_receipts=None, before_control=None):
        self.store = ResearchStore(database)
        self.db = database
        self.gateway = gateway
        self.shared_context = shared_context or (lambda scope, *, task=None: [])
        self.history_context = history_context
        self.knowledge_context = knowledge_context or (lambda scope, session_id, **kwargs: None)
        self.tool_catalog = tool_catalog
        self.support_work = support_work
        self.support_control = support_control
        self.bind_deferred_models = bind_deferred_models
        self.scaling_receipts = scaling_receipts
        self.before_control = before_control
        from aros_research.lifecycle import ResearchLifecycle
        self.lifecycle = ResearchLifecycle(self)
        from aros_research.organization import ResearchOrganization
        self.organization = ResearchOrganization(self)
        from aros_research.session_metadata import SessionMetadata
        self.metadata = SessionMetadata(self)

    @cached_property
    def compiler(self):
        return ContextCompiler()

    def read_shared_context(self, session_id, *, task=None, for_admission=False, run_id=None):
        if self.db.in_transaction:
            raise RuntimeError("Shared context I/O must run outside the domain transaction")
        from .tool_catalog import refresh
        refresh(self, session_id)
        from aros_research.instruction_files import refresh as refresh_instructions
        instruction_files = refresh_instructions(self, session_id)
        with self.db.transaction():
            source_cursor = self.store.event_cursor(session_id)
            state = self.context_state(session_id) if not task or self.history_context or for_admission else None
            session = state if state is not None else decoded(
                self.store.require("research_sessions", session_id, columns="scope,workspace_root"), "scope")
            scope = deepcopy(session["scope"])
            admission_source = self.admission_context_source(state) if for_admission else None
            review = None
            if not task:
                from aros_research.context.conversation import retrieval_input
                from aros_research.context.meta_trace import research_relay
                from aros_research.spirit.boundary import continuation
                review = (deepcopy(admission_source["completion_review"]) if for_admission
                          else continuation(self, session_id))
                previous = next((step for step in reversed(state["steps"])
                    if step["loop_id"] == state["current_loop"] and step["status"] == "committed"), None)
                relay = research_relay(previous["meta_trace"]).get("rx_task", "") if previous else ""
                text = retrieval_input(state["conversation"])
                task = "\n".join(dict.fromkeys(item for item in (state["goal"], relay, text) if item))
        entries = deepcopy(self.shared_context(scope, task=task))
        history = {}
        if self.history_context:
            history = self.history_context(session_id, task=task, history_state=state) or {}
        knowledge = self.knowledge_context(scope, session_id, workspace_root=session["workspace_root"])
        guidance = None
        if for_admission and run_id is not None:
            from aros_research.context.skills import writing_guidance
            guidance = writing_guidance(session, run_id)
        return {"entries": entries, "history_memory": history.get("published_memory"),
                "retrieved_history": history.get("retrieved_history"), "knowledge_map": knowledge,
                "writing_guidance": guidance,
                "instruction_files": instruction_files, "read_at": now(),
                "source_cursor": source_cursor, "completion_review": review,
                "admission_source": admission_source}

    def admission_context_source(self, session, *, model=None):
        from .models import resolve
        from aros_research.spirit.boundary import continuation

        parameters = {"session": session["id"]}
        loop = next((row for row in session["loops"] if row["status"] == "active"), None)
        if model is None and loop:
            model = resolve(self, session["id"], loop["next_role"], mode=session["mode"])
        return {
            "session": {key: value for key, value in session.items()
                        if key not in {"steps", "conversation", "spirit_memory", "usage", "budget", "pending_human_message_ids"}},
            "pending_human_message_ids": sorted(session["pending_human_message_ids"]),
            "steps": [(step["id"], step["run_id"], step["status"]) for step in session["steps"]],
            "conversation_seq": session["conversation"][-1]["seq"] if session["conversation"] else 0,
            "authored_memory_revision": self.store.one("""SELECT MAX(revision) AS revision
                FROM research_spirit_memory WHERE session_id=:session AND run_id IS NULL""", parameters)["revision"] or 0,
            "instructions": self.store.all("""SELECT target,MAX(revision) AS revision
                FROM research_instruction_versions WHERE session_id=:session GROUP BY target ORDER BY target""", parameters),
            "model": model,
            "completion_review": continuation(self, session["id"]),
            "groups": self.store.all("""SELECT g.id,g.revision FROM research_groups g
                JOIN research_group_members m ON m.group_id=g.id WHERE m.session_id=:session ORDER BY g.id""", parameters),
        }

    def compile_context(self, session, *, shared_snapshot=None, step_event_excluded_runs=(), **kwargs):
        from .models import resolve
        from .instructions import read
        from aros_research.instruction_access import main_tools
        model_mode = None if kwargs.get("kind") == "dialogue" else session["mode"]
        model, _ = resolve(self, session["id"], kwargs["actor"], mode=model_mode)
        from .context_policy import configuration
        session = {**session, "model": model, "groups": self.organization.for_session(session["id"]),
                   "context_policy": configuration(self, session["id"], model=model)["context_policy"]}
        shared = shared_snapshot if shared_snapshot is not None else self.read_shared_context(session["id"])
        records = {target: read(self, session["id"], target=target) for target in ("core", "spirit")}
        spirit = kwargs["actor"] == "SessionSpirit"
        session["instruction_record"] = records["spirit" if spirit else "core"]
        if spirit:
            session["shared_guidance"] = records["core"]
        session["tools"] = main_tools(session["tools"], kwargs["actor"], kind=kwargs.pop("kind", None))
        from .loops import context as loop_context
        session["loop_context"] = loop_context(self, session)
        session["published_memory"] = shared.get("history_memory")
        session["retrieved_history"] = shared.get("retrieved_history")
        session["knowledge_map"] = shared.get("knowledge_map")
        session["instruction_files"] = shared.get("instruction_files", [])
        if session["mode"] == "writing" and kwargs["actor"] in ROLES:
            session["writing_guidance"] = shared.get("writing_guidance")
        from aros_research import outputs
        from aros_research.context.step_events import dialogue_runs, read_steps
        session["context_dialogues"] = dialogue_runs(self, session["id"], step_event_excluded_runs)
        messages, checkpoint = self.compiler.compile(session, shared_context=shared["entries"],
            message_output_source=lambda items: outputs.messages(self, items),
            step_event_source=lambda **selection: read_steps(self, session,
                excluded_run_ids=step_event_excluded_runs, **selection), **kwargs)
        checkpoint["session_instructions"] = records
        checkpoint["shared_context_read_at"] = shared["read_at"]
        from .modes import read as read_mode
        checkpoint["mode_selection"] = read_mode(self, session["id"])
        return messages, checkpoint

    def create_session(self, goal, *, scope, workspace_root, model=None, models=None, mode="discovery",
                       max_steps=UNSET, max_total_tokens=None, instructions="", tools=None,
                       session_id=None, command_id=None, working_directory=None, tool_policy="fixed",
                       session_directory=None, sync_instruction_files=True, include_snapshot=True,
                       context_policy=UNSET, sources=None, source_validator=None, briefing_files=None,
                       briefing_sha256=None, briefing_references=None, draft=False, execution_target=UNSET,
                       launch_queue=None):
        from .briefing import initial_goal, initial_message, normalize_files, normalize_references, normalize_sha256, reference_text
        from aros_research.knowledge.human_sources import normalize
        from aros_research.human_identity import current_user_id
        default_steps = max_steps is UNSET
        if default_steps:
            max_steps = None
        briefing_files = normalize_files(briefing_files)
        references = normalize_references(briefing_references)
        sources = normalize(sources)
        if type(draft) is not bool:
            raise ValueError("draft must be a boolean")
        if not isinstance(goal, str) or not (briefing_files or (draft and not references)):
            nonempty(goal, "goal")
        nonempty(workspace_root, "workspace_root")
        if working_directory is not None:
            working_directory = workspace_directory(working_directory, "working_directory", allow_root=True)
        if session_directory is not None:
            session_directory = workspace_directory(session_directory, "session_directory")
            if working_directory is not None and not PurePosixPath(working_directory).is_relative_to(session_directory):
                raise ValueError("working_directory must be inside session_directory")
        if mode not in MODES or (max_steps is not None and (type(max_steps) is not int or max_steps < 1)):
            raise ValueError("Select a supported research mode and a positive or unspecified Step budget")
        if max_total_tokens is not None and (type(max_total_tokens) is not int or max_total_tokens < 1):
            raise ValueError("Token budget must be positive or unspecified")
        if not scope.get("user_id") or not scope.get("workspace_id"):
            raise ValueError("A user/workspace scope and model configuration are required")
        if model is not None and (not isinstance(model, dict) or not model.get("model")):
            raise ValueError("A model configuration is required")
        if model is None and models is not None:
            raise ValueError("Explicit role choices require an explicit default model")
        if tool_policy not in {"fixed", "host"}:
            raise ValueError("Choose fixed tools or the current Host catalog")
        from .tool_catalog import main_tools
        catalog = main_tools(tools or [])
        request = dict(goal=goal, scope=scope, workspace_root=workspace_root, model=model,
                       mode=mode, max_steps=max_steps, max_total_tokens=max_total_tokens,
                       instructions=instructions, tools=catalog, session_id=session_id)
        if model is None:
            request.pop("model")
        if models is not None:
            request["models"] = models
        if draft:
            request["draft"] = True
        if default_steps:
            request.pop("max_steps")
        if sources:
            request["sources"] = sources
        if briefing_files:
            request["briefing_files"] = briefing_files
        if briefing_sha256 is not None:
            request["briefing_sha256"] = normalize_sha256(briefing_files, briefing_sha256)
        if references:
            request["briefing_references"] = references
        human_id = current_user_id()
        if human_id is not None:
            request["human_user_id"] = human_id
        if working_directory is not None:
            request["working_directory"] = working_directory
        if session_directory is not None:
            request["session_directory"] = session_directory
        if tool_policy == "host":
            request["tool_policy"] = tool_policy
            # The caller selects the Host catalog policy, not its current
            # generated definitions. The selected catalog is saved on Session.
            request.pop("tools")
        if context_policy is not UNSET:
            from .context_policy import validate
            request["context_policy"] = validate(context_policy)
        if execution_target is not UNSET:
            from .execution_target import validate
            request["execution_target"] = execution_target = validate(execution_target)
        ident = None if session_id is None else validate_session_id(session_id)
        project = scope.get("project_id")
        replay_request = request
        previous = None
        if command_id:
            previous = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
            if previous and previous["operation"] == "create_session":
                retained = json.loads(previous["request"])
                prior = dict(retained)
                for key in ("working_directory", "session_directory"):
                    if prior.get(key):
                        prior[key] = PurePosixPath(prior[key]).as_posix()
                if working_directory == "." and "working_directory" not in prior:
                    # Older receipts omitted "." and the default Session cwd alike.
                    original = self.store.one("SELECT working_directory FROM research_sessions WHERE id=:id",
                                              {"id": json.loads(previous["result"])["id"]})
                    if original and original["working_directory"] == ".":
                        prior["working_directory"] = "."
                if default_steps and prior.get("max_steps") is None:
                    # Older creation commands did not distinguish omission from null.
                    prior.pop("max_steps", None)
                if prior.get("tool_policy") == "host":
                    prior.pop("tools", None)
                if references and "briefing_references" not in prior and prior.get("goal") == goal + "\n\n" + reference_text(references):
                    prior.update(goal=goal, briefing_references=references)
                if prior == request:
                    replay_request = retained
                elif human_id is not None and prior == {key: value for key, value in request.items() if key != "human_user_id"}:
                    original = self.store.one("""SELECT human_user_id FROM research_messages
                        WHERE session_id=:session AND kind='original_goal' ORDER BY seq LIMIT 1""",
                        {"session": json.loads(previous["result"])["id"]})
                    if original and original["human_user_id"] in (None, human_id):
                        replay_request = retained
        verified = []
        if sources and not self.store.replay(command_id, "create_session", replay_request):
            if source_validator is None:
                raise ValueError("Goal sources require authenticated Universe validation")
            verified = source_validator({"scope": encode(scope)}, sources)
        # An existing receipt must not wait behind fresh launches to finish
        # directory work. Recheck identity and input inside the transaction.
        opening = self.db.wait_for_turn(launch_queue) if launch_queue and not previous else nullcontext()
        with opening, self.store.transaction(ident, command_id=command_id,
                owner=("session_create", identity("create")) if ident is None and not command_id else None,
                owners=[("project", project)] if project else ()):
            saved = self.store.replay(command_id, "create_session", replay_request)
            goal_queued = False
            if saved:
                ident = saved["id"]
            else:
                selected_model, selected_models, defaults_revision = model, models, None
                if selected_model is None:
                    from .model_defaults import initial
                    selected_model, selected_models, defaults_revision = initial(self, scope["user_id"])
                if project:
                    self.lifecycle.ensure_active("project", project)
                while True:
                    if session_id is None:
                        ident = allocate_session_id(self.store)
                    if self.store.one("SELECT id FROM research_deleted_objects WHERE kind='session' AND id=:id", {"id": ident}):
                        raise ValueError("Session id is already retained by its lifecycle record")
                    directory = working_directory if working_directory is not None else (session_directory or f"Sessions/{ident}") + "/workspace"
                    parent = session_directory or standard_session_directory(ident, directory)
                    original_goal = initial_goal(goal, directory, briefing_files)
                    inserted = self.db.execute("""INSERT INTO research_sessions
                        (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,
                         instructions,max_steps,max_total_tokens,created_at,working_directory,session_directory,paused)
                        VALUES(:id,:goal,1,:scope,:workspace,:model,:tools,:mode,:instructions,:steps,:tokens,:created,:cwd,:parent,:paused)
                        ON CONFLICT(id) DO NOTHING RETURNING id""",
                        {"id": ident, "goal": original_goal, "scope": encode(scope), "workspace": workspace_root, "model": encode(selected_model),
                         "tools": encode(catalog), "mode": mode, "instructions": instructions, "steps": max_steps,
                         "tokens": max_total_tokens, "created": now(), "cwd": directory, "parent": parent, "paused":int(draft)}).fetchone()
                    if inserted:
                        break
                    if session_id is not None:
                        raise ValueError("Session id already exists")
                if selected_models is not None:
                    from .models import initialize_choices
                    initialize_choices(self, ident, selected_model, selected_models, defaults_revision=defaults_revision)
                if tool_policy == "host":
                    self.db.execute("INSERT INTO research_default_tools(session_id) VALUES(:id)", {"id": ident})
                if execution_target is not UNSET:
                    self.db.execute("UPDATE research_sessions SET execution_target=:target WHERE id=:id",
                                    {"target": encode(execution_target), "id": ident})
                if context_policy is not UNSET:
                    self.db.execute("""INSERT INTO research_context_policies(session_id,policy,revision)
                        VALUES(:session,:policy,1)""", {"session": ident, "policy": encode(context_policy)})
                self.db.execute("""INSERT INTO research_goals(session_id,revision,goal,reason,source_message_id,created_at)
                    VALUES(:id,1,:goal,:reason,NULL,:created)""",
                    {"id": ident, "goal": original_goal, "reason": "Original human request", "created": now()})
                self.metadata.initialize(ident)
                if original_goal.strip():
                    self.store.message(ident, "human", initial_message(original_goal, references), kind="original_goal", sources=verified)
                created = {"session_id": ident, "trace_layout": "numbered"}
                if briefing_files:
                    created["briefing_files"] = briefing_files
                self.store.event(ident, "session_created", created)
                from aros_research.step_explanations import initialize as initialize_explanations
                initialize_explanations(self, ident)
                from aros_research.guidance_trace import enqueue_current
                goal_queued = bool(enqueue_current(self, ident))
                saved = {"id": ident, "directories": initial_directories(directory, parent)}
                if briefing_files:
                    briefing = (PurePosixPath(directory) / "briefing").as_posix()
                    if briefing not in saved["directories"]:
                        saved["directories"].append(briefing)
                self.store.remember(command_id, "create_session", request, saved)
        # Replay the committed layout in order, with all Host I/O outside SQL.
        try:
            directories = saved.get("directories")
            ensure_directories = getattr(self.gateway, "ensure_directories", None)
            if directories and ensure_directories:
                ensure_directories(directories)
            elif ensure_directory := getattr(self.gateway, "ensure_directory", None):
                if directories is None:
                    directories = [self.store.require("research_sessions", ident)["working_directory"]]
                for directory in directories:
                    ensure_directory(directory)
            if sync_instruction_files:
                from aros_research.instruction_files import sync_at_creation
                sync_at_creation(self, ident, goal_queued=goal_queued)
        except HarnessError as error:
            raise SessionFilesError(ident, error) from error
        if include_snapshot:
            return self.snapshot(ident)
        return {"id": ident, "command_id": command_id}

    def start_loop(self, session_id, *, goal=None, mode=None, max_steps=UNSET, stage=None,
                    agent=None, phase=None, delivery=False, command_id=None, caller_run_id=None,
                    expected_domain_revision=None, include_snapshot=True, launch_queue=None,
                    observed_controls=None):
        from aros_research.loop_work import coordinate, refresh
        from .execution_control import command_cursor
        # A later cancellation must not turn an outstanding start into a restart.
        if observed_controls is None:
            observed_controls = command_cursor(self, session_id)
        with coordinate(self, session_id):
            if not self.db.in_transaction:
                refresh(self, session_id)
            result = self._start_loop(session_id, goal=goal, mode=mode, max_steps=max_steps, stage=stage,
                                      agent=agent, phase=phase, delivery=delivery,
                                      command_id=command_id, caller_run_id=caller_run_id,
                                      expected_domain_revision=expected_domain_revision,
                                      observed_controls=observed_controls, launch_queue=launch_queue)
            return self.snapshot(session_id) if include_snapshot else result

    def _start_loop(self, session_id, *, goal=None, mode=None, max_steps=UNSET, stage=None,
                    agent=None, phase=None, delivery=False, command_id=None, caller_run_id=None,
                    expected_domain_revision=None, observed_controls=None, launch_queue=None):
        from aros_research.loop_work import can_start_session, cancelled_handoff, check
        from aros_research.client import HarnessError
        from .execution_control import command_cursor, dispatch_controls, read
        request = dict(session_id=session_id, goal=goal, mode=mode)
        if expected_domain_revision is not None:
            if type(expected_domain_revision) is not int or expected_domain_revision < 0:
                raise ValueError("expected_domain_revision must be a nonnegative integer")
            request["expected_domain_revision"] = expected_domain_revision
        if max_steps is not UNSET:
            request["max_steps"] = max_steps
        from .loops import check_start_stage, start_options
        request.update(start_options(agent, phase, delivery, stage=stage, mode=mode,
                                     max_steps=None if max_steps is UNSET else max_steps))
        if command_id and max_steps is UNSET:
            previous = self.store.one("SELECT operation,request FROM research_commands WHERE id=:id", {"id": command_id})
            if previous and previous["operation"] == "start_loop":
                from aros_research.loop_compat import start_fields
                retained = start_fields(json.loads(previous["request"]))
                if retained.get("max_steps") is None and {key: value for key, value in retained.items() if key != "max_steps"} == request:
                    request = retained
        def check_controls():
            if observed_controls is not None and command_cursor(self, session_id) != observed_controls:
                raise HarnessError(409, {"code": "execution_control_conflict", "message": "Session control changed before this Loop could start"})

        domain_revision = None
        restarting = self.store.require("research_sessions", session_id)["cancelled"]
        if not self.store.replay(command_id, "start_loop", request) and (restarting or expected_domain_revision is not None):
            check_controls()
            dispatch_controls(self, session_id)
            if self.store.one("""SELECT command_id FROM research_outbox WHERE session_id=:session
                    AND operation='domain_control' AND state='pending' LIMIT 1""", {"session": session_id}):
                raise HarnessError(503, {"code": "execution_control_pending", "message": "The earlier Session control is still pending"})
            if observed_controls is None:
                observed_controls = command_cursor(self, session_id)
            actual_revision = read(self, session_id)["revision"]
            if expected_domain_revision is not None and actual_revision != expected_domain_revision:
                raise HarnessError(409, {"code": "execution_control_conflict", "message": "Session control changed before this Loop could start"})
            if restarting:
                domain_revision = actual_revision
        # Network observations and the per-Session lock must not hold up other launches.
        # Keep a revision-sensitive restart adjacent to its Host observation.
        queued = launch_queue is not None and not restarting and expected_domain_revision is None
        opening = self.db.wait_for_turn(launch_queue) if queued else nullcontext()
        with opening, self.store.transaction(session_id, command_id=command_id):
            check(self, session_id)
            saved = self.store.replay(command_id, "start_loop", request)
            if not saved:
                check_controls()
                session = self.lifecycle.ensure_active("session", session_id)
                if self._pending_decisions(session_id):
                    raise ValueError("A consequential human decision is still pending")
                if self.store.one("SELECT id FROM research_loops WHERE session_id=:session AND status='active'", {"session": session_id}):
                    raise ValueError("This Session already has an active Loop")
                if not can_start_session(self, session, caller_run_id=caller_run_id):
                    source = "previous Loop" if session["current_loop"] else "initial discussion"
                    raise ValueError(f"The {source} still owns unfinished work or unobserved results; let it settle before starting another Loop")
                previous_loop = session["current_loop"] is not None
                handoff = cancelled_handoff(self, session_id) if previous_loop or session["cancelled"] else None
                if session["paused"]:
                    raise ValueError("Resume the explicitly paused Session before starting a Loop")
                mode = mode or session["mode"]
                if mode != session["mode"]:
                    from .modes import change
                    change(self, session_id, mode=mode, reason="Selected the mode for the agreed research plan",
                           source={"kind": "loop_start"}, command_id=command_id)
                if goal is not None:
                    self._revise_goal(session, nonempty(goal, "goal"), "Human started a new Loop", None)
                    session = self.store.require("research_sessions", session_id)
                current_goal = self.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                    {"session":session_id,"revision":session["goal_revision"]})["goal"]
                nonempty(current_goal, "goal")
                from .loops import create, completed_handoff
                next_stage = stage
                if next_stage is None:
                    prior_research = previous_loop and completed_handoff(self, session_id, research_only=True)
                    next_stage = "delivery" if prior_research else "research"
                    check_start_stage(next_stage, delivery)
                limit = None if max_steps is UNSET else max_steps
                if session["max_steps"] is not None:
                    count = self._step_count(session_id)
                    available = session["max_steps"] - count
                    limit = available if limit is None else limit
                    if available <= 0 or limit > available:
                        raise ValueError("Loop exceeds the remaining cumulative Step budget. "
                                         f"This Session has used {count} of {session['max_steps']} Steps.")
                if previous_loop:
                    handoff = completed_handoff(self, session_id) or handoff
                ident = create(self, session, mode=mode, max_steps=limit, stage=next_stage,
                               agent=agent, phase=phase, delivery=delivery, handoff=handoff,
                               initiator_run_id=caller_run_id, expected_domain_revision=domain_revision)
                transition = {"handoff": handoff} if handoff is not None else {}
                if domain_revision is not None:
                    transition["expected_domain_revision"] = domain_revision
                    transition["domain_command_id"] = f"loop-domain-resume:{ident}"
                self.store.remember(command_id, "start_loop", request, {"id": ident, **transition})
                current_loop = ident
            else:
                current_loop = saved["id"]
                if current_loop != self.store.require("research_sessions", session_id)["current_loop"]:
                    raise HarnessError(409, {"code": "loop_superseded", "message":
                        "This command already started an earlier Loop. The Session has since moved on."})
            check(self, session_id)
        return {"id": session_id, "current_loop": current_loop}

    def _revise_goal(self, session, goal, reason, source_message_id, *, actor="human", source_actor=None):
        revision = session["goal_revision"] + 1
        if source_message_id:
            message = self.store.require("research_messages", source_message_id)
            if message["session_id"] != session["id"] or message["actor"] != (source_actor or actor):
                raise ValueError("A goal revision must cite its source in this Session")
        self.db.execute("""INSERT INTO research_goals(session_id,revision,goal,reason,source_message_id,created_at)
            VALUES(:session,:revision,:goal,:reason,:source,:created)""",
            {"session": session["id"], "revision": revision, "goal": goal, "reason": reason,
             "source": source_message_id, "created": now()})
        self.db.execute("UPDATE research_sessions SET goal_revision=:revision WHERE id=:session", {"revision": revision, "session": session["id"]})
        change = {"revision": revision, "reason": reason, "actor": actor}
        if source_actor and source_actor != actor:
            change["source_actor"] = source_actor
        self.store.event(session["id"], "goal_revised", change)
        from aros_research.guidance_trace import enqueue_goal
        enqueue_goal(self, session["id"], revision)
        return revision

    def revise_goal(self, session_id, goal, *, reason, expected_revision, source_message_id=None, command_id=None, include_snapshot=True, author="human"):
        nonempty(goal, "goal")
        nonempty(reason, "reason")
        request = dict(session_id=session_id, goal=goal, reason=reason, expected_revision=expected_revision,
                       source_message_id=source_message_id)
        with self.store.transaction(session_id, command_id=command_id):
            if not self.store.replay(command_id, "revise_goal", request):
                session = self.store.require("research_sessions", session_id)
                if expected_revision != session["goal_revision"]:
                    raise ValueError("Goal changed; read its current revision")
                self._revise_goal(session, goal, reason, source_message_id, actor=author, source_actor="human")
                mid = self.store.message(session_id, author, [{"type": "text", "text": goal}],
                                         kind="goal_revision", source_message_id=source_message_id)
                self._deliver_message(mid)
                self.store.remember(command_id, "revise_goal", request, {"revision": expected_revision + 1})
        return self.snapshot(session_id) if include_snapshot else {"id": session_id}

    def _step_count(self, session_id):
        return self.db.execute("SELECT COUNT(*) FROM research_steps WHERE session_id=:session", {"session": session_id}).fetchone()[0]

    def _pending_decisions(self, session_id):
        return self.store.all("SELECT * FROM research_decisions WHERE session_id=:session AND status='pending'", {"session": session_id})

    def control_status(self, session_id):
        from .status import control_view
        command = self.store.one(f"""SELECT command_id,{json_text(self.db.dialect, 'payload', 'action')} AS action,
            state AS control_state,created_at AS requested_at,error AS control_error FROM research_outbox
            WHERE session_id=:session AND operation='domain_control' ORDER BY seq DESC LIMIT 1""",
            {"session": session_id})
        return control_view(command) if command else None

    def _known_tokens(self, session_id):
        from .allowance import known_tokens_sql
        query = known_tokens_sql(self.db.dialect, ":session")
        return int(self.db.execute(query, {"session": session_id}).fetchone()[0])

    def _usage(self, session_id, *, runs=None):
        rows = runs if runs is not None else self.store.all(
            "SELECT id,usage FROM research_runs WHERE session_id=:session", {"session": session_id})
        totals = {key: 0 for key in ("input_tokens", "output_tokens", "total_tokens")}
        known = {key: True for key in totals}
        known_totals = {key: 0 for key in totals}
        unknown = []
        unknown_attempts, in_flight = [], []
        cache = {"known_cache_read_tokens": None, "known_cache_write_tokens": None}
        cache_unknown = {"cache_read_unknown_attempt_count": 0, "cache_write_unknown_attempt_count": 0}
        for row in rows:
            usage = (row["usage"] if runs is not None else json.loads(row["usage"])) if row["usage"] else {}
            if usage.get("total_tokens") is None:
                unknown.append(row["id"])
            unknown_attempts.extend(usage.get("unknown_attempt_ids", []))
            in_flight.extend(usage.get("in_flight_attempt_ids", []))
            for key in cache:
                if usage.get(key) is not None:
                    cache[key] = (cache[key] or 0) + usage[key]
            for key in cache_unknown:
                if cache_unknown[key] is not None and usage.get(key) is not None:
                    cache_unknown[key] += usage[key]
                else:
                    cache_unknown[key] = None
            for key in totals:
                amount = usage.get("known_" + key)
                known_totals[key] += amount if amount is not None else (usage.get(key) or 0)
                if usage.get(key) is not None:
                    totals[key] += usage[key]
                else:
                    known[key] = False
        return {**{key: value if known[key] else None for key, value in totals.items()},
                **{"known_" + key: value for key, value in known_totals.items()},
                **cache, **{key: value for key, value in cache_unknown.items() if value is not None},
                "unknown_runs": unknown,
                "unknown_attempt_ids": unknown_attempts, "in_flight_attempt_ids": in_flight,
                "run_count": len(rows)}

    def _budget(self, session):
        steps, limit = len(session["steps"]), session["max_steps"]
        tokens = session["usage"]["known_total_tokens"]
        run = session.get("main_run") or {}
        error = run.get("error") or {}
        if (session.get("status") == "budget_exhausted" and run.get("status") == "waiting"
                and error.get("code") == "budget_input_too_large"):
            # The shared admission decision can reach Research before the last Run
            # usage. Its known count excludes estimates and reservations.
            group = self.store.one("SELECT group_id FROM research_budget_groups WHERE session_id=:session",
                                   {"session": session["id"]})
            for row in (error.get("details") or {}).get("token_budgets", []):
                known = row.get("known_total_tokens")
                if (group and row.get("scope") == "budget_group" and row.get("budget_group_id") == group["group_id"]
                        and row.get("max_total_tokens") == session["max_total_tokens"] and type(known) is int):
                    tokens = max(tokens, known)
        return {"max_steps": limit, "steps_used": steps,
                "steps_remaining": None if limit is None else max(0, limit - steps),
                "max_total_tokens": session["max_total_tokens"], "known_tokens_used": tokens}

    def _status(self, session_id):
        from .status import session_status_sql
        return self.store.one(f"SELECT {session_status_sql(self)} AS status FROM research_sessions s WHERE s.id=:session",
                              {"session": session_id})["status"]

    def context_state(self, session_id, *, recheck: Literal["core", "dialogue", "branch"] | None = None):
        """Load compiler inputs, or the fields needed to admit an already prepared request."""
        return self.context_from_row(self.store.require("research_sessions", session_id), recheck=recheck)

    def context_from_row(self, row, *, recheck):
        session_id = row["id"]
        session = decoded(row, "scope", "model", "tools", "execution_target")
        from .context_policy import configuration
        session["context_policy"] = configuration(self, session_id)["context_policy"]
        from aros_research.history import inherited
        session["inherited_context"] = inherited(self, session_id)
        goal = self.store.one("""SELECT g.goal,g.reason,g.source_message_id,m.actor FROM research_goals g
            LEFT JOIN research_messages m ON m.id=g.source_message_id AND m.session_id=g.session_id
            WHERE g.session_id=:session AND g.revision=:revision""",
            {"session": session_id, "revision": session["goal_revision"]})
        session["goal"] = goal.pop("goal")
        params = {"session": session_id}
        if recheck in {"core", "branch"}:
            # The admission source compares the last sequence. Only goal_editor
            # needs any message body, including when a later reply follows it.
            messages = self.store.all("""SELECT seq,id,actor,kind,
                CASE WHEN kind='goal_revision' THEN source_message_id END AS source_message_id,
                CASE WHEN kind='goal_revision' THEN content END AS content
                FROM research_messages WHERE session_id=:session AND seq IN (
                    SELECT MAX(seq) FROM research_messages WHERE session_id=:session
                    UNION ALL SELECT MAX(seq) FROM research_messages WHERE session_id=:session AND kind='goal_revision')
                ORDER BY seq""", params)
        elif recheck == "dialogue":
            # Addressing and decision annotations are needed for the recheck.
            # Only goal edits inspect the original blocks and attached sources.
            columns = {name: name for name in ("seq", "id", "actor", "recipient", "kind")}
            messages = self.store.history_rows(columns, "research_messages WHERE session_id=:session", "seq", params)
            edits = {row["id"]: row for row in messages if row["kind"] == "goal_revision"}
            if edits:
                # A CASE in the ranked SQLite query still materializes large
                # bodies before evaluating the projection. Fetch edits separately.
                for edit in self.store.all("""SELECT id,content,sources,source_run_id,source_message_id
                        FROM research_messages WHERE session_id=:session AND kind='goal_revision'""", params):
                    edits[edit["id"]].update(edit)
        else:
            messages = self.store.all("SELECT * FROM research_messages WHERE session_id=:session ORDER BY seq", params)
        session["conversation"] = [decoded(row, "content") for row in messages]
        from aros_research.context.conversation import goal_editor
        session["goal_source"] = goal_editor(session, goal)
        if not recheck or session["max_total_tokens"] is not None:
            # Compiler budgets need the amount, never individual attempt lists.
            session["usage"] = {"known_total_tokens": self._known_tokens(session_id)}
        if recheck == "branch":
            return session
        session["loops"] = self.store.all("SELECT * FROM research_loops WHERE session_id=:session ORDER BY ordinal", params)
        if recheck:
            session["steps"] = self.store.history_rows(
                {name: name for name in ("id", "loop_id", "run_id", "status")},
                "research_steps WHERE session_id=:session", "ordinal", params)
        else:
            session["steps"] = [decoded(row, "meta_trace", "artifacts") for row in self.store.all(
                "SELECT id,loop_id,ordinal,role,phase,status,run_id,meta_trace,artifacts,created_at,committed_at FROM research_steps WHERE session_id=:session ORDER BY ordinal", params)]
        if recheck != "core":
            from .decisions import annotate
            annotate(self, session_id, session["conversation"], for_model=True, complete=True)
        session["pending_human_message_ids"] = [row["message_id"] for row in self.store.all(
            "SELECT message_id FROM research_replies WHERE session_id=:session AND state IN ('pending','awaiting','needs_attention')",
            {"session": session_id})]
        if recheck:
            return session
        session["spirit_memory"] = decoded(self.store.one("SELECT * FROM research_spirit_memory WHERE session_id=:session ORDER BY revision DESC LIMIT 1", {"session": session_id}), "content", "artifacts", "source_cut")
        session["budget"] = self._budget(session)
        return session

    def snapshot(self, session_id):
        # A read transaction prevents a mixed-generation snapshot across tables.
        from aros_research import outputs

        with self.db.transaction() if not self.db.in_transaction else nullcontext():
            session = decoded(self.store.require("research_sessions", session_id), "scope", "model", "tools", "execution_target")
            from .context_policy import configuration
            session["context_policy"] = configuration(self, session_id)["context_policy"]
            goals = self.store.all("SELECT * FROM research_goals WHERE session_id=:session ORDER BY revision", {"session": session_id})
            loops = self.store.all("SELECT * FROM research_loops WHERE session_id=:session ORDER BY ordinal", {"session": session_id})
            steps = [outputs.step(decoded(row, "meta_trace", "artifacts", "checkpoint")) for row in
                     self.store.all("SELECT * FROM research_steps WHERE session_id=:session ORDER BY ordinal", {"session": session_id})]
            runs = [decoded(row, "spec", "snapshot", "usage", "checkpoint") for row in
                    self.store.all("SELECT r.*,c.checkpoint FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id WHERE r.session_id=:session ORDER BY r.created_at,r.id", {"session": session_id})]
            conversation = [decoded(row, "content") for row in self.store.all(
                "SELECT * FROM research_messages WHERE session_id=:session ORDER BY seq", {"session": session_id})]
            conversation = outputs.messages(self, conversation)
            from aros_research.spirit.publication_view import messages as published_messages
            conversation = published_messages(self, conversation)
            from .decisions import records as decision_records
            decisions = decision_records(self, self.store.all(
                "SELECT * FROM research_decisions WHERE session_id=:session ORDER BY created_at,id", {"session": session_id}))
            memory = decoded(self.store.one("SELECT * FROM research_spirit_memory WHERE session_id=:session ORDER BY revision DESC LIMIT 1", {"session": session_id}), "content", "artifacts", "source_cut")
            usage = self._usage(session_id, runs=runs)
            session.update(goal=goals[-1]["goal"], goal_versions=goals, loops=loops, steps=steps, runs=runs,
                           conversation=conversation, decisions=decisions, spirit_memory=memory, usage=usage,
                           status=self._status(session_id),
                           last_event_seq=self.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session", {"session": session_id}).fetchone()[0])
            from .status import update_activity
            update_activity(self, [session])
            session["budget"] = self._budget(session)
            session.update(self.metadata.get(session_id))
            session["lifecycle"] = self.lifecycle.get("session", session_id)
            session.update(deleted_at=session["lifecycle"]["deleted_at"], lifecycle_revision=session["lifecycle"]["revision"])
            from .modes import view as mode_view
            session["mode_selection"] = mode_view(self, session_id, steps=steps)
            from aros_research.workspace_layout import context_locations
            session["file_locations"] = context_locations(session["working_directory"], session["session_directory"], session_id=session_id)
        from .execution_control import detail
        return detail(self, session)

    def list_sessions(self, scope=None, *, status=None, limit=100, cursor=None, query=None, page=False, archive="active", life="active",
                      project_filter="all"):
        from aros_research.session_metadata import LIST_COLUMNS, LIST_JOIN, TITLE_SQL, listing_condition
        from aros_research.lifecycle import listing_condition as life_condition
        if not 1 <= limit <= 1000:
            raise ValueError("limit must be between 1 and 1000")
        if project_filter not in ("all", "unassigned"):
            raise ValueError("project_filter must be all or unassigned")
        if project_filter == "unassigned" and (scope or {}).get("project_id"):
            raise ValueError("project_filter=unassigned cannot select a project_id")
        conditions, values = [listing_condition(archive), life_condition("session", life)], {}
        if project_filter == "unassigned":
            conditions.append(f"{json_text(self.db.dialect, 's.scope', 'project_id')} IS NULL")
        for key, value in (scope or {}).items():
            if key not in {"user_id", "workspace_id", "project_id"}:
                raise ValueError("Unknown scope field")
            if key == "project_id" and project_filter == "unassigned":
                continue
            conditions.append(f"{json_text(self.db.dialect, 's.scope', key)}=:scope_{key}")
            values[f"scope_{key}"] = value
        if cursor:
            try:
                created_at, ident = json.loads(base64.urlsafe_b64decode(cursor.encode()))
                if not isinstance(created_at, str) or not isinstance(ident, str):
                    raise ValueError()
            except (ValueError, TypeError, UnicodeError) as exc:
                raise ValueError("Invalid Session cursor") from exc
            conditions.append("(s.created_at < :created OR (s.created_at = :created AND s.id > :id))")
            values.update(created=created_at, id=ident)
        if query:
            term = "%" + query.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_") + "%"
            conditions.append(f"(LOWER(s.id) LIKE LOWER(:term) ESCAPE '\\' OR LOWER(s.original_goal) LIKE LOWER(:term) ESCAPE '\\' OR LOWER(g.goal) LIKE LOWER(:term) ESCAPE '\\' OR LOWER({TITLE_SQL}) LIKE LOWER(:term) ESCAPE '\\')")
            values["term"] = term
        from .status import session_status_sql, update_activity
        sql = f"""SELECT s.id,s.original_goal,s.goal_revision,s.scope,s.mode,s.created_at,s.current_loop,
          g.goal, s.max_steps, {LIST_COLUMNS}, ld.deleted_at, COALESCE(ld.revision,0) AS lifecycle_revision,
          (SELECT COUNT(*) FROM research_steps st WHERE st.session_id=s.id) AS steps_used,
          (SELECT COALESCE(MAX(seq),0) FROM research_events e WHERE e.session_id=s.id) AS last_event_seq,
          {session_status_sql(self, batch=True)} AS status
          FROM research_sessions s JOIN research_goals g ON g.session_id=s.id AND g.revision=s.goal_revision {LIST_JOIN}
          LEFT JOIN research_deleted_objects ld ON ld.kind='session' AND ld.id=s.id"""
        if conditions:
            sql += " WHERE " + " AND ".join(conditions)
        sql = "SELECT * FROM (" + sql + ") AS sessions"
        if status:
            sql += " WHERE status=:status"
            values["status"] = status
        sql += " ORDER BY created_at DESC,id LIMIT :limit"
        values["limit"] = limit + int(page)
        with self.db.transaction() if not self.db.in_transaction else nullcontext():
            items = [decoded(row, "scope") for row in self.store.all(sql, values)]
            next_cursor = None
            if len(items) > limit:
                items = items[:limit]
                next_cursor = base64.urlsafe_b64encode(encode([items[-1]["created_at"], items[-1]["id"]]).encode()).decode()
            update_activity(self, items)
            for item in items:
                item["archived"] = bool(item["archived"])
        from .execution_control import details
        details(self, items)
        return {"items": items, "next_cursor": next_cursor} if page else items

    def pending_sessions(self):
        from aros_research.spirit.boundary import awaiting_retry_sql
        from .decisions import pending_sql
        from .dispatch import parked_core_sql
        from .loops import handoff_spirit_sql, pending_handoff_sessions_sql
        # Filter in the operation/state/sequence index before opening outbox rows.
        # A backlog of trace files should not load their payloads on every poll.
        outbox = """SELECT session_id AS id FROM research_outbox WHERE seq IN (
            SELECT seq FROM research_outbox WHERE state='pending' AND operation!='trace_export')"""
        if self.db.dialect != "sqlite":
            outbox = "SELECT session_id AS id FROM research_outbox WHERE state='pending' AND operation!='trace_export'"
        return [row["id"] for row in self.store.all(f"""WITH {handoff_spirit_sql(self.db.dialect)}, pending AS (
          {outbox}
          UNION
          SELECT b.session_id FROM research_budget_groups b WHERE b.revision>b.synced_revision
          UNION
          SELECT r.session_id FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
            WHERE s.cancelled=1 AND r.consumed=0
          UNION
          SELECT r.session_id FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
            WHERE s.paused=0 AND s.cancelled=0 AND r.kind!='auxiliary' AND r.consumed=0
              AND NOT {parked_core_sql(batch=True)}
          UNION
          SELECT q.session_id FROM research_replies q JOIN research_sessions s ON s.id=q.session_id
            WHERE s.paused=0 AND s.cancelled=0 AND q.state IN ('pending','awaiting')
          UNION
          SELECT session_id FROM handoff_spirit WHERE run_id IS NULL
          UNION
          {pending_handoff_sessions_sql(self.db.dialect)}
          UNION
          SELECT s.id FROM research_loops c JOIN research_sessions s ON s.id=c.session_id
            WHERE c.status='active' AND s.paused=0 AND s.cancelled=0
            AND s.id NOT IN (SELECT h.session_id FROM handoff_spirit h
                WHERE {awaiting_retry_sql(self.db.dialect, 'h.run_id')})
            AND NOT {pending_sql('s.id', batch=True)}
            AND NOT EXISTS(SELECT 1 FROM research_steps t WHERE t.session_id=s.id AND t.status='needs_attention'))
          SELECT s.id FROM research_sessions s JOIN pending p ON p.id=s.id ORDER BY s.created_at,s.id""")]

    def events(self, session_id, after=0, limit=200):
        rows = self._event_page(session_id, after, limit)
        if not rows and not self.store.one("SELECT 1 FROM research_sessions WHERE id=:id", {"id": session_id}):
            raise KeyError(session_id)
        return rows

    def _event_page(self, session_id, after, limit=200):
        from aros_research.loop_compat import EVENTS, metadata
        if not 0 <= after < 2**63 or not 1 <= limit <= 1000:
            raise ValueError("Invalid cursor or page size")
        rows = self.store.all(
            "SELECT seq,kind,data,created_at FROM research_events WHERE session_id=:session AND seq>:after ORDER BY seq LIMIT :limit",
            {"session": session_id, "after": after, "limit": limit})
        return [{**row, "kind": EVENTS.get(row["kind"], row["kind"]), "data": metadata(json.loads(row["data"]))}
                for row in rows]

    def message(self, session_id, text, *, actor="human", recipient=None, command_id=None,
                sources=None, source_validator=None, request_reply=False):
        from aros_research.knowledge.human_sources import normalize
        sources = normalize(sources)
        validate_actor(actor, human=True)
        if request_reply and actor != "human":
            raise ValueError("Only human messages can request a reply")
        if recipient is not None:
            validate_actor(recipient)
        if not sources:
            nonempty(text, "message")
        elif actor != "human" or not isinstance(text, str):
            raise ValueError("Only human messages can attach Knowledge sources")
        request = dict(session_id=session_id, text=text, actor=actor, recipient=recipient)
        if sources:
            request["sources"] = sources
        from aros_research.human_identity import current_user_id
        human_id = current_user_id() if actor == "human" else None
        if human_id is not None:
            request["human_user_id"] = human_id
        replay_request = request
        if command_id and human_id is not None:
            previous = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
            legacy = {key: value for key, value in request.items() if key != "human_user_id"}
            if previous and previous["operation"] == "message" and json.loads(previous["request"]) == legacy:
                old_message = self.store.require("research_messages", json.loads(previous["result"])["id"])
                if old_message["human_user_id"] is None:
                    replay_request = legacy
        # A retry of a committed message can read the original without joining
        # the writer queue. A concurrent first delivery still resolves inside the transaction.
        saved = self.store.replay(command_id, "message", replay_request)
        if saved:
            return decoded(self.store.require("research_messages", saved["id"]), "content")
        verified = []
        if sources:
            if source_validator is None:
                raise ValueError("Message sources require authenticated Universe validation")
            verified = source_validator(self.store.require("research_sessions", session_id), sources)
        with self.store.transaction(session_id, command_id=command_id):
            self.store.require("research_sessions", session_id)
            saved = self.store.replay(command_id, "message", replay_request)
            if saved:
                mid = saved["id"]
            else:
                mid = self.store.message(session_id, actor, [{"type": "text", "text": text}], recipient=recipient,
                                         sources=verified)
                self._deliver_message(mid, request_reply=request_reply)
                self.store.remember(command_id, "message", request, {"id": mid})
                if request_reply:
                    from aros_research.spirit.replies import record_reply
                    record_reply(self, session_id, mid, "reply:" + mid)
        return decoded(self.store.require("research_messages", mid), "content")

    def communication(self, session_id, text, *, actor, command_id=None):
        return self.message(session_id, text, actor=actor, command_id=command_id)

    def _deliver_message(self, message_id, *, source_run_id=None, observations=None, observation_refs=None,
                         exclude_run_ids=(), reuse=False, in_reply_to=None, request_reply=False):
        from aros_research.knowledge.human_sources import content as message_content
        message = decoded(self.store.require("research_messages", message_id), "content")
        delivery_id = f"{message_id}:result:{source_run_id}" if reuse else message_id
        condition = "session_id=:session AND consumed=0 AND kind IN ('core','spirit','branch','dialogue')"
        params = {"session": message["session_id"]}
        parallel_source = pending_reply = None
        # A mode notice follows the same route as the selection that prompted it.
        # A revised goal still applies to every active Main.
        if message["kind"] == "mode_revision" or (message["actor"] == "human" and message["kind"] != "goal_revision"):
            from aros_research.spirit.routing import reply_route
            current, plan = reply_route(self, message["session_id"], message["recipient"])
            if current is None:
                return
            condition += " AND (id=:main OR id=:reply)"
            params.update(main=current["id"], reply=plan.get("run_id"))
            if message["kind"] == "communication" and (plan["kind"] == "branch" or plan.get("branch_id")):
                parallel_source = current["id"]
            elif request_reply and plan["kind"] == "reuse":
                pending_reply = current["id"]
        observation_text = {}
        for run in self.store.all(f"SELECT id,actor,status FROM research_runs WHERE {condition}", params):
            if run["status"] in TERMINAL or run["id"] == source_run_id or run["id"] in exclude_run_ids:
                continue
            if source_run_id is None and run["actor"] == message["actor"] and message["kind"] != "goal_revision":
                continue
            if message["recipient"] not in (None, run["actor"]):
                continue
            author = message["actor"]
            if author == "human" and message.get("human_user_id"):
                author += " " + encode({"user_id": message["human_user_id"]})
            tools = []
            if not reuse and message.get("sources"):
                spec = self.store.one("SELECT spec FROM research_runs WHERE id=:id", {"id": run["id"]})
                tools = json.loads(spec["spec"]).get("tools") or []
            content = ([{"type": "text", "text": "Additional observations for the previously published message."}]
                       if reuse else [{"type": "text", "text": f"Session message from {author} ({message['kind']})"},
                                      *message_content(message, tools=tools)])
            if in_reply_to:
                from .active_numbers import short_ref
                from .decisions import prompt
                content[0]["text"] += f" in reply to #{short_ref(in_reply_to)} " + encode(prompt(in_reply_to))
            if run["id"] == parallel_source:
                from aros_research.spirit.replies import BRANCH_NOTICE
                content[0]["text"] += BRANCH_NOTICE
            if (observations and message["kind"] == "branch_result"
                    and any(item["message_id"] == message["source_message_id"] for item in observations["messages"])):
                # The branch's final message is already present in the observations below.
                content = content[:1]
            wire = {"message_id": f"{delivery_id}:{run['id']}", "role": "user", "content": content}
            if run["id"] == pending_reply:
                # Resolve the owner once at first dispatch, before the Host can accept this input.
                wire["pending_reply_id"] = message_id
            if source_run_id and observations is not None:
                if not observation_text:
                    from aros_research.spirit.observations import model_messages, project
                    from aros_research.context.native_source import reference
                    from aros_research.support_results import delivered_waits
                    view = project(observations)
                    refs = [observation_refs[item["message_id"]] if observation_refs else
                            reference({**view, "message_id": item["message_id"]}) for item in view["messages"]]
                    received = delivered_waits(self, message["session_id"], view)
                owner = run["id"] if run["id"] in received else None
                if owner not in observation_text:
                    observation_text[owner] = (
                        "These operations already occurred; do not replay them. "
                        "Their observations do not commit a research Step.\n" +
                        encode({"messages": model_messages(view, read_refs=refs, delivered=received.get(owner))}))
                wire["content"].append({"type": "text", "text": observation_text[owner]})
            self.store.enqueue(message["session_id"], run["id"], "input", wire, f"input:{run['id']}:{delivery_id}")

    def request_decision(self, session_id, question, options, *, actor, questions=None, step_id=None,
                         run_id=None, tool_call_id=None, command_id=None, inquiry=False):
        from .decisions import questions as question_list, read as read_decision
        validate_actor(actor)
        nonempty(question, "question")
        if not isinstance(options, list) or any(not isinstance(item, str) or not item.strip() for item in options):
            raise ValueError("options must be a list of nonempty choices")
        questions = question_list(questions)
        command_id = command_id or (f"active:{run_id}:{tool_call_id}" if tool_call_id else None)
        request = dict(session_id=session_id, question=question, options=options, actor=actor,
                       step_id=step_id, run_id=run_id, tool_call_id=tool_call_id)
        if inquiry:
            request["inquiry"] = True
        if questions is not None:
            request["questions"] = questions
        with self.store.transaction(session_id, command_id=command_id):
            saved = self.store.replay(command_id, "decision", request)
            if saved:
                ident = saved["id"]
            else:
                session = self.store.require("research_sessions", session_id)
                if run_id:
                    run = self.store.require("research_runs", run_id, columns="session_id,actor,step_id")
                    if run["session_id"] != session_id or run["actor"] != actor:
                        raise ValueError("Decision actor and Session must match the owning Run")
                    step_id = step_id or run["step_id"]
                if step_id and self.store.require("research_steps", step_id)["session_id"] != session_id:
                    raise ValueError("Step belongs to another Session")
                ident = identity("decision")
                self.db.execute("""INSERT INTO research_decisions
                    (id,session_id,actor,step_id,run_id,tool_call_id,question,options,questions,goal_revision,status,created_at)
                    VALUES(:id,:session,:actor,:step,:run,:call,:question,:options,:questions,:revision,:status,:created)""",
                    {"id": ident, "session": session_id, "actor": actor, "step": step_id, "run": run_id,
                     "call": tool_call_id, "question": question, "options": encode(options),
                     "questions": encode(questions) if questions is not None else None,
                     "revision": session["goal_revision"], "created": now(), "status": "open" if inquiry else "pending"})
                mid = self.store.message(session_id, actor, [{"type": "text", "text": question}],
                    kind="decision_request", step_id=step_id, source_run_id=run_id, source_tool_call_id=tool_call_id)
                self.store.event(session_id, "decision_requested", {"decision_id": ident, "actor": actor, "message_id": mid,
                    **({"inquiry": True} if inquiry else {})})
                self.store.remember(command_id, "decision", request, {"id": ident})
        return read_decision(self, ident)

    def resolve_decision(self, decision_id, answer=None, *, answers=None, command_id=None):
        from .decisions import read as read_decision, response
        original = decoded(self.store.require("research_decisions", decision_id), "questions")
        if answers is not None:
            additional = answer
            answer, answers = response(original["questions"], answers)
            if additional is not None:
                if not isinstance(additional, str):
                    raise ValueError("human answer must be text")
                if additional.strip() and additional != answer:
                    answer += "\n\n" + additional
        nonempty(answer, "human answer")
        request = dict(decision_id=decision_id, answer=answer)
        if answers is not None:
            request["answers"] = answers
        from aros_research.human_identity import current_user_id
        human_id = current_user_id()
        if human_id is not None:
            request["human_user_id"] = human_id
        session_id = original["session_id"]
        with self.store.transaction(session_id, command_id=command_id):
            replay_request = request
            if command_id and human_id is not None:
                old = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
                legacy = {key: value for key, value in request.items() if key != "human_user_id"}
                if old and old["operation"] == "resolve_decision" and old["request"] == encode(legacy):
                    # The original event links an old receipt to its authored answer, not matching prose.
                    decision_key = json_text(self.db.dialect, "e.data", "decision_id")
                    message_key = json_text(self.db.dialect, "e.data", "message_id")
                    reply = self.store.one(f"""SELECT m.human_user_id FROM research_events e
                        JOIN research_messages m ON m.id={message_key}
                        WHERE e.session_id=:session AND e.kind='decision_resolved' AND {decision_key}=:decision
                        ORDER BY e.seq LIMIT 1""", {"session": session_id, "decision": decision_id})
                    if reply and reply["human_user_id"] in (None, human_id):
                        replay_request = legacy
            if not self.store.replay(command_id, "resolve_decision", replay_request):
                decision = read_decision(self, decision_id)
                if decision["status"] == "withdrawn":
                    raise ValueError("This decision was withdrawn; it has no human answer")
                if decision["status"] not in ("pending", "open"):
                    if decision["answer"] != answer or decision["answers"] != answers:
                        raise ValueError("Decision already answered; send a new correction")
                else:
                    self.db.execute("UPDATE research_decisions SET status='resolved',answer=:answer,answers=:answers,resolved_at=:resolved WHERE id=:id",
                                    {"answer": answer, "answers": encode(answers) if answers is not None else None,
                                     "resolved": now(), "id": decision_id})
                    mid = self.store.message(decision["session_id"], "human", [{"type": "text", "text": answer}],
                                             kind="decision_reply", step_id=decision["step_id"])
                    if decision["status"] == "open":
                        # The question already returned its receipt. Its answer belongs to the active Main.
                        self._deliver_message(mid, in_reply_to={**decision, "answers": answers})
                    elif decision["tool_call_id"]:
                        asked_by_session = self.store.one("SELECT id FROM research_commands WHERE id=:id",
                            {"id": f"session-decision:{decision['run_id']}:{decision['tool_call_id']}"})
                        from .active_numbers import short_ref
                        result = tool_result(decision["tool_call_id"], {"decision_id": short_ref(decision),
                            "status": "resolved", "human_response": answer,
                            **({"answers": answers} if answers is not None else {}),
                            "goal_revision_at_request": decision["goal_revision"],
                            **({"instruction": "The person has answered; nothing is scheduled yet. If the answer "
                                "allows it, call session again with the same action and this decision_id."}
                               if asked_by_session else {})})
                        self.store.enqueue(decision["session_id"], decision["run_id"], "tool_result", result, f"decision-result:{decision_id}")
                    else:
                        self._deliver_message(mid)
                        if decision["step_id"]:
                            self.db.execute("UPDATE research_steps SET status='continuation_ready' WHERE id=:id AND status='waiting_for_human'", {"id": decision["step_id"]})
                    self.store.event(decision["session_id"], "decision_resolved", {"decision_id": decision_id, "message_id": mid})
                self.store.remember(command_id, "resolve_decision", request, {"id": decision_id})
        return read_decision(self, decision_id)

    def withdraw_decision(self, decision_id, *, reason, command_id):
        from .decisions import withdraw
        return withdraw(self, decision_id, reason=reason, command_id=command_id)

    def handle_active(self, session_id, arguments, *, actor, run_id, tool_call_id):
        mode = arguments.get("mode")
        is_question = mode in ("inquiry", "decision", "decision_request")
        run = self.store.require("research_runs", run_id, columns="id,session_id,actor" if is_question else "*")
        if run["session_id"] != session_id or run["actor"] != actor:
            raise ValueError("Use the actual Run's actor and Session")
        from .active_numbers import numbers, short_ref
        command = f"active:{run_id}:{tool_call_id}"
        if "inquiry_id" in arguments:
            from .decisions import require_inquiry
            if mode != "decision" or set(arguments) != {"mode", "inquiry_id"}:
                raise ValueError("Use only mode=decision and inquiry_id to wait on the original question")
            return require_inquiry(self, run, tool_call_id, arguments["inquiry_id"])
        if mode == "communication":
            from aros_research.spirit.publication import publish_active
            message = publish_active(self, run, tool_call_id, arguments.get("message"),
                has_choices=bool(arguments.get("questions") or arguments.get("options")))
            ref = str(numbers(self, session_id, [message["id"]]).get(message["id"], message["id"]))
            if run["kind"] == "spirit" and run["step_id"]:
                from aros_research.spirit.boundary import _review
                if (_review(self, run_id) or {}).get("routing"):
                    return {"status": "completed", "result": tool_result(tool_call_id, {
                        "status": "recorded", "published_message_id": ref,
                        "instruction": "Only the message was published. To use it as the closing reply, "
                            "include published_message_id alongside handoff. List files in artifacts "
                            "to publish their saved versions. Links alone open working copies."})}
            return {"status": "completed", "result": tool_result(tool_call_id, {
                "status": "recorded", "published_message_id": ref,
                "final_response": {
                    **({} if run["kind"] == "core" else {"Method": "Spirit-Response" if actor == "SessionSpirit" else "Main-Response"}),
                    "published_message_id": ref, "message": ""},
                "instruction": "The human can see this message. This publication receipt needs no acknowledgement. "
                    "When finished, return the final response directly without another active call. "
                    "Reuse this answer with published_message_id and an empty or omitted message. "
                    "Use message for new content. For file delivery, include references in artifacts even "
                    "when reusing this message. Workspace links alone open the current files. "
                    "Keep all required fields, including the full Meta-Trace for a Core Step."})}
        if is_question:
            decision = self.request_decision(session_id, arguments.get("message"), arguments.get("options", []),
                actor=actor, questions=arguments.get("questions"), run_id=run_id,
                tool_call_id=tool_call_id, command_id=command, inquiry=mode == "inquiry")
            if mode == "inquiry":
                return {"status": "completed", "result": tool_result(tool_call_id, {
                    "status": "published", "inquiry_id": short_ref(decision),
                    "published_message_id": short_ref(decision),
                    "instruction": "Continue research. An optional reply will arrive as a Session message."})}
            return {"status": "waiting_for_human", "decision": decision}
        raise ValueError("active supports communication, inquiry or decision")

    def handle_session(self, session_id, arguments, *, actor, run_id, tool_call_id, snapshot=None, link_wait_input=False):
        from aros_research.spirit.control import handle_session
        return handle_session(self, session_id, arguments, actor=actor, run_id=run_id,
                              tool_call_id=tool_call_id, snapshot=snapshot, link_wait_input=link_wait_input)

    def advance(self, session_id, *, include_snapshot=True, observe_runs=True):
        from .dispatch import advance
        return advance(self, session_id, include_snapshot=include_snapshot, observe_runs=observe_runs)

    def pause(self, session_id, *, command_id=None, include_snapshot=True):
        return self._control(session_id, "pause", command_id, include_snapshot=include_snapshot)

    def resume(self, session_id, *, command_id=None, expected_domain_revision=None, include_snapshot=True):
        return self._control(session_id, "resume", command_id, expected_domain_revision=expected_domain_revision,
                             include_snapshot=include_snapshot)

    def cancel(self, session_id, *, command_id=None, include_snapshot=True):
        return self._control(session_id, "cancel", command_id, include_snapshot=include_snapshot)

    def _queue_domain_control(self, session, action, command_id, *, expected_revision=None):
        payload = {"scope": json.loads(session["scope"]), "action": action, "loop_id": session["current_loop"]}
        if expected_revision is not None:
            payload["expected_revision"] = expected_revision
        if self.before_control:
            self.before_control(self, session["id"])
        self.store.enqueue(session["id"], None, "domain_control",
                           payload, command_id)

    def _control(self, session_id, operation, command_id, *, expected_domain_revision=None, include_snapshot=True):
        request = dict(session_id=session_id)
        if expected_domain_revision is not None:
            if type(expected_domain_revision) is not int or expected_domain_revision < 0:
                raise ValueError("expected_domain_revision must be a nonnegative integer")
            request["expected_domain_revision"] = expected_domain_revision
        domain_command = None
        with self.store.transaction(session_id, command_id=command_id):
            saved = self.store.replay(command_id, operation, request)
            if saved:
                domain_command = saved.get("domain_command_id")
            else:
                if operation == "resume":
                    self.lifecycle.ensure_active("session", session_id)
                session = self.store.require("research_sessions", session_id)
                if operation == "resume":
                    current_goal = self.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                        {"session":session_id,"revision":session["goal_revision"]})["goal"]
                    if not current_goal.strip():
                        raise ValueError("Set a research goal before resuming this draft")
                if operation != "cancel" and session["cancelled"]:
                    raise ValueError("A cancelled Session is not resumed implicitly; explicitly start a new Loop")
                if operation != "resume":
                    self.db.execute("UPDATE research_sessions SET paused=:paused,cancelled=:cancelled WHERE id=:id",
                        {"paused": int(operation == "pause"), "cancelled": int(operation == "cancel"), "id": session_id})
                domain_command = command_id or identity("domain_" + operation)
                self._queue_domain_control(session, operation, domain_command, expected_revision=expected_domain_revision)
                if operation == "cancel":
                    self.db.execute("""UPDATE research_outbox SET operation='reconcile_create',
                        error='Session cancelled; inspect but do not replay an old Run creation'
                        WHERE session_id=:session AND operation='create' AND state='pending'""", {"session": session_id})
                    self.db.execute("UPDATE research_loops SET status='cancelled' WHERE session_id=:session AND status='active'", {"session": session_id})
                    self.db.execute("UPDATE research_steps SET status='cancelled' WHERE session_id=:session AND status!='committed'", {"session": session_id})
                self.store.event(session_id, operation, {"source": "human", "command_id": domain_command})
                result = {"id": session_id, "domain_command_id": domain_command}
                if expected_domain_revision is not None:
                    result["expected_domain_revision"] = expected_domain_revision
                self.store.remember(command_id, operation, request, result)
        if operation == "resume" and not self.db.in_transaction:
            from .execution_control import dispatch_controls
            dispatch_controls(self, session_id, raise_for=domain_command)
        return self.snapshot(session_id) if include_snapshot else {"id": session_id}

    def retry_step(self, session_id, *, instruction="", command_id=None, include_snapshot=True):
        request = dict(session_id=session_id, instruction=instruction)
        with self.store.transaction(session_id, command_id=command_id):
            if not self.store.replay(command_id, "retry_step", request):
                self.lifecycle.ensure_active("session", session_id)
                step = self.store.one("SELECT * FROM research_steps WHERE session_id=:session AND status IN ('needs_attention','continuation_ready')", {"session": session_id})
                if not step:
                    from aros_research.spirit.boundary import request_retry
                    step_id = request_retry(self, session_id)
                    if step_id is None:
                        raise ValueError("No recoverable Step or terminal Spirit judgment needs continuation")
                else:
                    step_id = step["id"]
                    self.db.execute("UPDATE research_steps SET status='continuation_ready' WHERE id=:id", {"id": step_id})
                if instruction:
                    self.store.message(session_id, "human", [{"type": "text", "text": instruction}])
                if step:
                    self.store.event(session_id, "step_continuation_requested", {"step_id": step_id})
                self.store.remember(command_id, "retry_step", request, {"step_id": step_id})
        return self.snapshot(session_id) if include_snapshot else {"id": session_id}

    def observe_related_run(self, snapshot, actor="auxiliary"):
        from .dispatch import observe_related_run
        return observe_related_run(self, snapshot, actor)

    def spirit(self, session_id, task="", *, command_id=None):
        from aros_research.spirit.dialogue import spirit
        return spirit(self, session_id, task, command_id=command_id)

    def capture_snapshot(self, run_id):
        from aros_research.spirit.dialogue import capture_snapshot
        return capture_snapshot(self, run_id)

    def branch(self, session_id, run_id, prompt, *, command_id=None):
        from aros_research.spirit.dialogue import branch
        return branch(self, session_id, run_id, prompt, command_id=command_id)

    def merge_branch(self, branch_id, *, command_id=None):
        from aros_research.spirit.dialogue import merge_branch
        return merge_branch(self, branch_id, command_id=command_id)

    def response_to_message(self, session_id, message_id, command_id=None):
        from aros_research.spirit.dialogue import response_to_message
        return response_to_message(self, session_id, message_id, command_id=command_id)

    def retry_reply(self, session_id, message_id, *, command_id):
        from aros_research.spirit.replies import retry_reply
        return retry_reply(self, session_id, message_id, command_id=command_id)
