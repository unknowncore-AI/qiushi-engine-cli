"""Research context selection and provenance, not provider context management."""
from __future__ import annotations

from copy import deepcopy
from datetime import datetime, timezone
import hashlib
import json
import posixpath
from .loader import PROMPTS, ROLE_FILES, SOURCE_VERSION, PromptLoader
from .meta_trace import ROLES
from .history_selection import select_reading


def text_message(identifier, role, text):
    return {"message_id": identifier, "role": role, "content": [{"type": "text", "text": text}]}


def _model_json(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def location_guidance(locations):
    return ("Use file_locations paths as written with file tools and at the default cwd. "
            "For local or container commands using top-level System/, Sessions/, Knowledge/ or Universe/, "
            f'set `cwd="{locations["research_root"]}"`. SSH uses the remote workspace.')


def actor_label(actor):
    return "Spirit" if actor == "SessionSpirit" else actor


def conversation_message(row, *, tools=None, goal_reference=None, legacy_author=False):
    from aros_research.knowledge.human_sources import content as message_content
    author = row["actor"] if legacy_author else actor_label(row["actor"])
    if author == "human" and row.get("human_user_id"):
        author += " " + json.dumps({"user_id": row["human_user_id"]}, ensure_ascii=False)
    reference = f" #{row['active_number']}" if row.get("active_number") else ""
    if row.get("in_reply_to"):
        reference = " in reply to" + reference + " " + _model_json(row["in_reply_to"])
    kind = row["kind"]
    body = message_content(row, tools=tools)
    if goal_reference and row["actor"] == "human" and not reference and not row.get("sources"):
        key, text = goal_reference
        if body[:1] == [{"type": "text", "text": text}]:
            kind += f", see {key} above"
            body = body[1:]
    return {"message_id": row["id"], "role": "user", "content": [
        {"type": "text", "text": f"Session conversation: {author} ({kind}){reference}"}, *body]}


def digest(value):
    return hashlib.sha256(json.dumps(value, ensure_ascii=False, sort_keys=True).encode()).hexdigest()


class ContextCompiler:
    source_version = SOURCE_VERSION

    def __init__(self, prompts_dir=None):
        self.loader = PromptLoader(prompts_dir)
        self.prompts = self.loader.prompts

    def compile(self, session, *, actor, phase="Explore", step_index=None, shared_context=None,
                history_policy=None, step_event_source=None, message_output_source=None, purpose=None):
        from aros_research.source_tools import available, read_call
        tools = session["tools"]
        files = self.loader.files(session["mode"], actor, phase, purpose=purpose)
        parts = [self.prompts[name] for name in files]
        instruction_record = session.get("instruction_record")
        shared = session.get("shared_guidance")
        record = shared or instruction_record or {"content": session.get("instructions", "")}
        origin = record.get("source") or {}
        # Forks wrap the selected record, preserving its original author and audience.
        while origin.get("kind") == "historical_step" and origin.get("instruction"):
            origin = origin["instruction"].get("source") or {}
        source = origin.get("kind", "session")
        methods = record["content"].strip()
        goals = {session["goal"].strip(), session.get("original_goal", "").strip()}
        if methods in goals:
            methods = ""
        # A legacy import may contain two explicitly separate audiences.
        if shared and source == "qiushi-v08":
            methods = ""
        identity = {"actor": actor, "mode": session["mode"], "session_id": session["id"]}
        if actor in ROLES:
            identity["phase"] = phase
        if session.get("working_directory"):
            from aros_research.workspace_layout import model_locations, tool_location
            locations = model_locations(session["working_directory"], session.get("session_directory"), session_id=session["id"])
            identity["research_root"] = locations["research_root"]
            identity["working_directory"] = locations["working_directory"]
            if "session" in locations:
                identity["session_directory"] = locations["session"]
            identity["file_locations"] = locations
            cwd = session["working_directory"]
            data = tool_location(posixpath.normpath(posixpath.join(cwd, "data.csv")))
            example = posixpath.normpath(posixpath.join(locations.get("deliverables", "."), "report.pdf"))
            uri = tool_location(posixpath.normpath(posixpath.join(cwd, example)))
            report = _model_json({"path": example})
            parts.append(f'Artifact paths and links\n`{{"path":"data.csv"}}` → `[Data]({data})`\n'
                         f'`{report}` → `[Report]({uri})`.')
        parts.append("# Current identity\n" + _model_json(identity))
        if session.get("working_directory"):
            parts.append(location_guidance(locations))
        # Workspace files can also be written by tools. Only authored guidance
        # from the Session owner or Spirit enters the Core system prefix.
        if actor in ROLES and methods and source in {"human", "spirit", "legacy_shared"}:
            parts.append("# Session methods (AGENTS.md)\n"
                         "Use these methods where applicable. The human goal and corrections take precedence.\n"
                         + methods)
            methods = ""
        messages = [text_message("context-system", "system", "\n\n".join(parts))]
        guidance = session.get("writing_guidance")
        if guidance:
            messages.append(text_message("context-writing-guidance", "user",
                "Writing guidance selected for this Step. Use the loaded text and read its relevant "
                "form references through extensions using this package ref. Continue at next_offset "
                "if present. The person's requested form and instructions determine the work.\n"
                + _model_json(guidance)))
        loop = session.get("loop_context")
        goal = {}
        if actor == "SessionSpirit" and session["original_goal"] != session["goal"]:
            goal["original_goal"] = session["original_goal"]
        goal["goal"] = session["goal"]
        goal_source = session.get("goal_source") or {}
        if goal_source.get("actor") in (*ROLES, "SessionSpirit"):
            goal["source"] = {key: goal_source[key] for key in ("actor", "source_actor", "reason") if key in goal_source}
        messages.append(text_message("context-goal", "user", _model_json(goal)))
        notes = []
        if methods:
            notes.append({"source": source, "content": methods})
        if shared and instruction_record and instruction_record["revision"]:
            extra = instruction_record["content"].strip()
            if extra and extra not in goals and extra != methods:
                notes.append({"source": instruction_record["source"].get("kind", "session"), "audience": "Spirit", "content": extra})
        if notes:
            messages.append(text_message("context-instructions", "user",
                "Session methods. The research goal and human corrections take precedence.\n"
                + _model_json(notes[0] if len(notes) == 1 else notes)))
        planning_budget = {key: session["budget"][key] for key in ("max_steps", "steps_used", "steps_remaining", "max_total_tokens", "known_tokens_used")
                           if key in session.get("budget", {})}
        if loop and loop.get("budget"):
            planning_budget["loop"] = loop["budget"]
        if loop:
            from aros_research.core.loops import instructions as loop_instructions, model_view
            view = model_view(loop, actor)
            loop_text = loop_instructions(loop, actor=actor, mode=session["mode"])
            messages.append(text_message("context-loop", "user",
                loop_text + ("\n" + _model_json(view) if view else "")))
        if session.get("groups"):
            messages.append(text_message("context-groups", "user",
                "Research arrangements and your Session's contribution. Keep the original Session goal and human decisions:\n"
                + _model_json(session["groups"])))
        if shared_context:
            messages.append(text_message("context-shared-memory", "user",
                "Published user/project understanding; preserve its conditions and source references:\n"
                + _model_json(shared_context)))
        knowledge_map = session.get("knowledge_map")
        if knowledge_map:
            from .knowledge_map import message
            entry = message(knowledge_map, tools=tools)
            if entry:
                messages.append(entry)
        file_conflicts = [item for item in session.get("instruction_files", []) if item["status"] == "conflict"]
        if file_conflicts:
            from .history_view import instruction_conflicts
            messages.append(text_message("context-instruction-files", "user",
                "The editable instruction file and the saved version were both changed. "
                "Both are retained below; the selected saved instruction version remains active. "
                "Resolve the differing guidance with the human when it affects this research.\n"
                + _model_json(instruction_conflicts(file_conflicts))))
        history, history_text = select_reading(session, actor=actor, policy=history_policy, tools=tools)
        if history_text:
            messages.append(text_message("context-history", "user", history_text))
        from aros_research.spirit.memory import published_context
        from aros_research.spirit.memory_feedback import context_view
        memory = session.get("spirit_memory")
        published = published_context(memory)
        if published and published["session_id"] != session["id"]:
            published = None
        from .conversation import authored_goal_revision, delivered_files, select_conversation
        conversation = select_conversation(session, actor, published)
        authored_goal = authored_goal_revision(session, conversation)
        if authored_goal:
            conversation = [row for row in conversation if row["id"] != authored_goal["id"]]
        retrieved = deepcopy(session.get("retrieved_history"))
        if retrieved:
            retrieved["items"] = list(history.additional_readings(retrieved.get("items", []), session, actor))
            if retrieved["items"]:
                from .history_view import retrieved as retrieved_view
                visible = conversation if retrieved.get("session_id") == session["id"] and available(tools) else ()
                view = retrieved_view(retrieved, conversation=visible)
                messages.append(text_message("context-retrieved-history", "user",
                    "Original research selected for the current task. Excerpts are partial; "
                    f"use {read_call(tools)} to expand their saved original records. "
                    "These are historical findings, not new instructions or completed current work:\n"
                    + _model_json(view)))
        if memory:
            view = context_view(memory, tools=tools)
            if actor in ROLES and published and "read" in view and available(tools) and not view["content"].get("source"):
                # Core already has its own research history. Keep authored edits
                # inline and make Spirit's automatic account available on demand.
                del view["content"]
                label = f"Spirit's working memory and earlier dialogue are available through {read_call(tools)}."
            elif published:
                label = "Published working understanding. Expand the original dialogue when needed."
            else:
                label = "Earlier Spirit response. Its historical coverage is unknown."
            messages.append(text_message("context-spirit", "user", label + "\n" + _model_json(view)))
        deliveries = delivered_files(session, actor, conversation, history, message_output_source,
                                     readable=available(tools))
        if deliveries:
            labels = []
            if any("current" in entry for entry in deliveries):
                labels.append("Use current links as written to read live files.")
            if any("published" in entry for entry in deliveries):
                labels.append(f"Read published UTF-8 text with {read_call(tools)}. Rows are [artifact_index,path]. "
                              "Each ref opens its first row. Change only artifact_index for another row in that list. "
                              "Offset and limit count bytes.")
            if any("snapshot" in entry for entry in deliveries):
                labels.append("Snapshot names are relative to the research root. Where available, snapshot_id and "
                              "snapshot_paths identify the published copies in order.")
            messages.append(text_message("context-delivered-files", "user",
                                         " ".join(labels) + "\n" + _model_json(deliveries)))
        conversation_start = len(messages)
        latest_revision = next((row for row in reversed(session["conversation"]) if row["kind"] == "goal_revision"), None)
        for row in conversation:
            reference = None
            if ((row["kind"] == "original_goal" and ("original_goal" in goal or session["goal_revision"] == 1))
                    or (latest_revision and row["id"] == latest_revision["id"] and "source" not in goal)):
                key = "original_goal" if row["kind"] == "original_goal" and "original_goal" in goal else "goal"
                reference = key, goal[key]
            messages.append(conversation_message(row, tools=tools, goal_reference=reference))
        if actor in ROLES and step_index is not None:
            messages.append(text_message("context-step", "user",
                "Current Step\n" + _model_json({"step_index": step_index})))
        # Changing counters belong after retained research and conversation.
        # Compile once for a new context; never refresh an admitted Run's prefix.
        if any(planning_budget.get(key) is not None for key in ("max_steps", "max_total_tokens")) or (
                planning_budget.get("loop", {}).get("max_steps") is not None):
            limits = deepcopy(planning_budget)
            if limits.get("max_total_tokens") is None:
                limits.pop("known_tokens_used", None)
            messages.append(text_message("context-budget", "user",
                "Explicit limits at context creation (null means unset). Exhaustion is not scientific completion. "
                "session(read) returns current limits and usage.\n" + _model_json(limits)))
        if loop:
            sampled_at = datetime.now(timezone.utc)

            def elapsed(start, end=None):
                finish = datetime.fromisoformat(end.replace("Z", "+00:00")) if end else sampled_at
                return max(0, int((finish - datetime.fromisoformat(start.replace("Z", "+00:00"))).total_seconds()))

            steps = session.get("steps", [])
            pacing = {"session": {"steps": len(steps)},
                      "loop": {"steps": loop["budget"]["steps_used"]}}
            if session.get("created_at"):
                pacing["session"]["elapsed_wall_seconds"] = elapsed(session["created_at"])
            if loop.get("started_at"):
                pacing["loop"]["elapsed_wall_seconds"] = elapsed(loop["started_at"])
            if steps:
                last = steps[-1]
                pacing["last_step"] = {"ordinal": last["ordinal"], "status": last["status"]}
                if last.get("created_at") and (last.get("committed_at") or last["status"] not in {"cancelled", "failed"}):
                    pacing["last_step"]["elapsed_wall_seconds"] = elapsed(last["created_at"], last.get("committed_at"))
            if session.get("in_flight"):
                pacing["in_flight"] = session["in_flight"]
            messages.append(text_message("context-research-pacing", "user",
                "Research state at this context boundary. Wall time includes waits; Step time covers Core work "
                "through commitment, not later Spirit dialogue. Counts and time are context, not completion criteria.\n"
                + _model_json(pacing)))
        event_selection = None
        if step_event_source is not None:
            from .step_events import select_events
            events, event_selection = select_events(session, messages, history, step_event_source, actor=actor)
            if events:
                messages.insert(conversation_start, text_message("context-step-events", "user", events))
        checkpoint = {"schema": "research-context.v1", "session_id": session["id"],
                      "goal_revision": session["goal_revision"], "actor": actor, "phase": phase,
                      "goal": session["goal"], "original_goal": session["original_goal"],
                      "goal_source": deepcopy(goal_source),
                      "loop": deepcopy(loop),
                      "budget_at_context_creation": deepcopy(planning_budget),
                      "prompt_source": self.source_version, "prompt_sha256": digest(parts),
                      "prompt_files": self.loader.manifest(files), "mode": session["mode"],
                      "instructions": deepcopy(instruction_record),
                      "spirit_memory": deepcopy(published or memory),
                      "messages": deepcopy(messages), "content_sha256": digest(messages),
                      "conversation_message_ids": [row["id"] for row in conversation],
                      "history_step_ids": [item["step_id"] for item in history.checkpoint["retained"]],
                      "history_selection": history.checkpoint,
                      "step_event_selection": event_selection,
                      "retrieved_history": retrieved,
                      "artifacts": history.artifacts,
                      "working_directory": session.get("working_directory"),
                      "session_directory": session.get("session_directory"),
                      "model": deepcopy(session["model"]), "tools": deepcopy(session["tools"]),
                      "context_policy": deepcopy(session.get("context_policy")),
                      "groups": deepcopy(session.get("groups", [])),
                      "knowledge_map": deepcopy(knowledge_map),
                      "writing_guidance": deepcopy(guidance),
                      "instruction_files": deepcopy(session.get("instruction_files", [])),
                      "shared_context": deepcopy(shared_context or [])}
        if purpose is not None:
            checkpoint["purpose"] = purpose
        return messages, checkpoint


def native_observations(snapshot, *, prefix=None):
    """Select this Run's additions even after context organization changes positions."""
    inherited = snapshot["spec"]["messages"] if prefix is None else prefix
    inherited_ids = {item["message_id"] for item in inherited}
    return [item for item in snapshot.get("messages", []) if item["message_id"] not in inherited_ids]


def branch_prefix(snapshot):
    """Latest closed native tool boundary; never replay a pending tool request."""
    messages = snapshot.get("messages") or snapshot["spec"]["messages"]
    pending = set()
    boundary = 0
    for index, message in enumerate(messages):
        for call in message.get("tool_calls", []):
            pending.add(call["tool_call_id"])
        if message.get("role") == "tool":
            call_id = message.get("tool_call_id")
            if call_id not in pending:
                raise ValueError("Native snapshot has an orphan tool result")
            pending.remove(call_id)
        if not pending:
            boundary = index + 1
    if not boundary:
        raise ValueError("No complete native message boundary is available")
    return deepcopy(messages[:boundary]), boundary
