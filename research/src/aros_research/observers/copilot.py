"""Per-human side conversations rooted at a closed native Main prefix.

No Main pause, input, merge or publication occurs here. Every answer owns a
native Run; successor answers retain their side context as Main advances.
"""
from __future__ import annotations

from collections import deque
from copy import deepcopy
import json
from pathlib import Path

from aros_research.context.capacity import input_limit
from aros_research.context.compiler import branch_prefix, text_message
from aros_research.context.measurement import measure, needs_initial_refresh
from aros_research.context.meta_trace import result_text
from aros_research.context.native_source import reference
from aros_research.client import HarnessError
from aros_research.core import models
from aros_research.core.service import TERMINAL
from aros_research.core.store import encode, identity, now
from aros_research.human_identity import current_user_id
from aros_research.spirit.routing import current_main
from aros_research.spirit.observations import model_messages, project, runtime_instruction
from aros_research.ttcs import Conflict
from aros_research.views import decode, read_snapshot
from aros_research.work_views import message_segment
from aros_research.workspace_layout import model_location, support_directory
from . import runs
from .tools import MissingReference, RESEARCH_READ, message_records, research_read, session_state, step_record

PROMPT = Path(__file__).with_name("copilot.md").read_text(encoding="utf-8")
REFERENCE_KINDS = {"step", "file", "output", "message", "run"}
SIDE_TOOLS = {*runs.READ_TOOLS, "write", "edit"}
MAIN_UPDATE_MESSAGES = 6
MAIN_UPDATE_TEXT = 1500
ANSWER_RESULT = r"""CASE WHEN m.actor='copilot' AND m.state<>'running'
    AND r.role='copilot' AND r.owner_id=m.id AND m.content LIKE '"%\u0000%"' ESCAPE '!'
    THEN r.snapshot END AS answer_result"""
MESSAGE_QUERY = f"""SELECT m.*,r.usage AS run_usage,r.status AS native_status,{ANSWER_RESULT}
    FROM research_observer_copilot_messages m
    LEFT JOIN research_observer_runs r ON r.run_id=m.run_id AND r.session_id=m.session_id"""


def _message(service, message_id):
    row = service.store.one(MESSAGE_QUERY + " WHERE m.id=:id", {"id": message_id})
    if row is None:
        raise KeyError(message_id)
    return row


def _answer_text(content, snapshot):
    if snapshot:
        saved = json.loads(snapshot)
        if saved and saved.get("status") in TERMINAL:
            original = result_text(saved)
            if "\0" in original and encode(original) == content:
                return original
    return content


def _view(row):
    source = json.loads(row["source"]) if row["source"] else None
    if source and "context_version" not in source:
        source = None
    work = None
    if row["actor"] == "copilot" and row.get("run_usage"):
        native = json.loads(row["run_usage"]).get("work")
        if native and native.get("messages"):
            # Each answer owns its Run; inherited Main and earlier side-chat
            # messages are not new attempts in these native work boundaries.
            work = message_segment(row["run_id"], native, native["messages"][-1], None)
    return {"seq": row["seq"], "id": row["id"], "actor": row["actor"],
            "content": _answer_text(row["content"], row.get("answer_result")),
            "refs": json.loads(row["refs"]), "question_id": row["question_id"],
            # A reserved identity is not yet a readable native Run. Keep it in
            # the owner for submission/replay; expose it after observation.
            "run_id": None if row.get("native_status") == "pending_create" else row["run_id"],
            "state": row["state"], "error": runs.error_view(json.loads(row["error"]) if row["error"] else None),
            "created_at": row["created_at"], "source": source,
            "step_ordinal": source.get("step_ordinal") if source else None, "work": work,
            "input_message_count": row["input_message_count"], "input_context_version": row["input_context_version"]}


def conversation(service, session_id, *, after=None, before=None, limit=200, confirm=None):
    service.store.require("research_sessions", session_id, columns="id")
    limit = max(1, min(200, int(limit)))
    clauses = ["m.session_id=:session", "COALESCE(m.human_user_id,'')=:user"]
    params = {"session": session_id, "user": current_user_id() or "", "limit": limit}
    for key, operator, value in (("after", ">", after), ("before", "<", before)):
        if value is not None:
            clauses.append(f"m.seq{operator}:{key}")
            params[key] = value
    direction = "ASC" if after is not None else "DESC"
    rows = service.store.all(f"{MESSAGE_QUERY} WHERE {' AND '.join(clauses)} ORDER BY m.seq {direction} LIMIT :limit", params)
    rows.sort(key=lambda row: row["seq"])
    earlier = rows and service.store.one("""SELECT 1 FROM research_observer_copilot_messages
        WHERE session_id=:session AND COALESCE(human_user_id,'')=:user AND seq<:first LIMIT 1""",
        {**params, "first": rows[0]["seq"]})
    page = {"session_id": session_id, "items": [_view(row) for row in rows],
            "next_cursor": rows[0]["seq"] if earlier else None,
            "usage": runs.usage(service, session_id, role="copilot", human_user_id=params["user"]).get("copilot")}
    if confirm and any(row["actor"] == "human" and row["command_id"] == confirm for row in rows):
        page["confirmed_command_id"] = confirm
    return page


def _references(refs):
    if not isinstance(refs, list):
        raise ValueError("refs must be an array")
    for ref in refs:
        if not isinstance(ref, dict) or ref.get("kind") not in REFERENCE_KINDS:
            raise ValueError("Select a Step, file, output, message or Run reference")
        kind = ref["kind"]
        if kind == "step" and (type(ref.get("ordinal")) is not int or ref["ordinal"] < 0):
            raise ValueError("A Step reference needs its ordinal")
        if kind == "message" and (type(ref.get("seq")) is not int or ref["seq"] < 0):
            raise ValueError("A message reference needs its sequence")
        if kind in {"file", "output"} and not isinstance(ref.get("path"), str):
            raise ValueError("A file reference needs its path")
        if kind == "run" and not isinstance(ref.get("run_id"), str):
            raise ValueError("A Run reference needs its identity")
    return deepcopy(refs)


def _thread(service, question):
    params = {"session": question["session_id"], "user": question["human_user_id"] or "", "seq": question["seq"]}

    def entries(columns, condition):
        query = f"SELECT {columns} FROM research_observer_copilot_messages WHERE session_id=:session AND {condition}"
        owned = query + " AND human_user_id=:user"
        return owned if params["user"] else owned + " UNION ALL " + query + " AND human_user_id IS NULL"

    origin = entries("id,seq", "seq<=:seq")
    answers = entries("run_id,state,source,seq", "seq<:seq AND actor='copilot' AND run_id IS NOT NULL")
    thread = service.store.one(f"""SELECT origin.id AS thread_id,origin.seq AS first_seq,prior.run_id,prior.source
        FROM ({origin} ORDER BY seq LIMIT 1) origin
        LEFT JOIN ({answers} ORDER BY seq DESC LIMIT 1) prior ON prior.state<>'running'""", params)
    if thread["first_seq"] < question["seq"] and not thread["run_id"]:
        rows = service.store.all(entries("actor,content,refs,state,seq", "seq<:seq") + " ORDER BY seq", params)
        thread["history"] = [{"actor": row["actor"], "text": row["content"], "refs": json.loads(row["refs"]),
                              "state": row["state"]} for row in rows]
    thread["source"] = json.loads(thread["source"] or "null")
    return thread


def _selected_messages(service, session_id, refs):
    seqs = list(dict.fromkeys(ref["seq"] for ref in refs if ref["kind"] == "message"))
    if not seqs:
        return {}
    items = []
    with read_snapshot(service.db):
        for start in range(0, len(seqs), 500):
            params = {f"seq{i}": seq for i, seq in enumerate(seqs[start:start + 500])}
            selected = ",".join(":" + key for key in params)
            rows = service.store.all(f"""SELECT m.id,m.session_id,m.seq,m.actor,m.kind,m.content,
                    m.source_run_id,m.source_message_id,m.source_tool_call_id,s.ordinal AS step_ordinal
                FROM research_messages m LEFT JOIN research_steps s ON s.id=m.step_id AND s.session_id=m.session_id
                WHERE m.session_id=:session AND m.seq IN ({selected})""", {**params, "session": session_id})
            items.extend(decode(row, "content") for row in rows)
        fields = ("actor", "content", "active_number", "step_ordinal", "source_run_id", "in_reply_to")
        return {row["seq"]: {key: row[key] for key in fields if row.get(key) is not None}
                for row in message_records(service, session_id, items)}


def _selected_run(service, session_id, run_id, human_user_id):
    from aros_research.progress.document import public

    params = {"session": session_id, "run": run_id, "human": human_user_id or ""}
    with read_snapshot(service.db):
        row = service.store.one(f"""SELECT r.role,r.status,m.state AS answer_state,m.content AS answer,{ANSWER_RESULT},
                q.content AS question,p.id AS job,p.state AS progress_state,p.landscape
            FROM research_observer_runs r
            LEFT JOIN research_observer_copilot_messages m
                ON m.id=r.owner_id AND m.run_id=r.run_id AND m.session_id=r.session_id
            LEFT JOIN research_observer_copilot_messages q
                ON q.id=m.question_id AND q.session_id=m.session_id
            LEFT JOIN research_progress_jobs p
                ON p.id=r.owner_id AND p.run_id=r.run_id AND p.session_id=r.session_id
            WHERE r.session_id=:session AND r.run_id=:run AND (r.role='progress' OR
                (r.role='copilot' AND m.actor='copilot' AND q.actor='human'
                 AND COALESCE(m.human_user_id,'')=:human AND COALESCE(q.human_user_id,'')=:human))""", params)
        if not row:
            main = service.store.one("""SELECT r.kind,r.actor,r.status,s.ordinal AS step_ordinal
                FROM research_runs r LEFT JOIN research_steps s ON s.id=r.step_id AND s.session_id=r.session_id
                WHERE r.session_id=:session AND r.id=:run""", params)
            if main:
                return main
            raise MissingReference(f"Run {run_id} is not available in this Session.")
        record = {"kind": row["role"], "status": row["status"]}
        if row["role"] == "copilot":
            record.update(question=row["question"], answer=_answer_text(row["answer"], row["answer_result"]),
                          state=row["answer_state"])
        elif row["job"]:
            record["state"] = row["progress_state"]
            if row["landscape"]:
                record["landscape"] = public(json.loads(row["landscape"]))
            pages = service.store.all("""SELECT CASE WHEN j.step_id IS NULL THEN 0 ELSE s.ordinal END AS ordinal,
                    j.language,j.text FROM research_step_explanation_jobs j
                LEFT JOIN research_steps s ON s.id=j.step_id AND s.session_id=j.session_id
                WHERE j.session_id=:session AND j.progress_job_id=:job AND j.state='available'
                ORDER BY ordinal,j.language""", {"session": session_id, "job": row["job"]})
            if pages:
                record["step_explanations"] = pages
        return record


def _pointed(service, session_id, refs, working_directory, *, human_user_id=None):
    messages = _selected_messages(service, session_id, refs)
    resolved = []
    for ref in refs:
        value = {"ref": ref}
        if ref["kind"] == "step":
            value["record"] = step_record(service, session_id, ref["ordinal"], working_directory=working_directory)
        elif ref["kind"] in {"file", "output"}:
            value["file_path"] = model_location(ref["path"], working_directory)
        elif ref["kind"] == "run":
            value["record"] = _selected_run(service, session_id, ref["run_id"], human_user_id)
        elif ref["kind"] == "message":
            message = messages.get(ref["seq"])
            if message is None:
                raise MissingReference(f"Message {ref['seq']} was not found in this Session. Select an existing message.")
            value["record"] = message
        resolved.append(value)
    return resolved


def _main_target(service, session_id):
    row = current_main(service, session_id)
    if not row or row["status"] == "pending_create":
        row = service.store.one("""SELECT id,status FROM research_runs
            WHERE session_id=:session AND kind IN ('core','spirit','dialogue')
            AND status<>'pending_create'
            ORDER BY rowid DESC LIMIT 1""", {"session": session_id})
    return row["id"] if row else None


def _main(service, run_id):
    """Read the selected Main's actual closed boundary without mutating it."""
    if run_id is None:
        return None, None, []
    snapshot = service.gateway.get(run_id)
    prefix, _ = branch_prefix(snapshot)
    step = service.store.one("SELECT id,ordinal FROM research_steps WHERE run_id=:run", {"run": run_id})
    source = {"run_id": run_id, "step_id": step["id"] if step else None,
              "step_ordinal": step["ordinal"] if step else None,
              "context_version": snapshot.get("context_version", 0), "message_count": len(prefix),
              "last_message_id": prefix[-1]["message_id"] if prefix else None}
    return source, snapshot, prefix


def _replay(service, session_id, text, refs, command_id):
    saved = service.store.one(MESSAGE_QUERY + " WHERE m.command_id=:command", {"command": command_id})
    if saved is None:
        return None
    if (saved["session_id"], saved["human_user_id"] or "", saved["content"], json.loads(saved["refs"])) != (
            session_id, current_user_id() or "", text, refs):
        raise Conflict("This command_id already asked a different question")
    answer = service.store.one(MESSAGE_QUERY + " WHERE m.question_id=:id", {"id": saved["id"]})
    return {"question": _view(saved), "answer": _view(answer)}


def _main_update(previous, source, main, prefix, question_id):
    if source is None or source == previous:
        return None
    start = 0
    if previous and all(previous.get(key) == source.get(key) for key in ("run_id", "context_version")):
        count = previous.get("message_count", 0)
        if 0 < count <= len(prefix) and previous.get("last_message_id", prefix[count - 1]["message_id"]) == prefix[count - 1]["message_id"]:
            start = count
    # Project only what can reach the side conversation. Long Main runs may
    # have thousands of intervening tool responses and media references.
    additions = deque(maxlen=MAIN_UPDATE_MESSAGES)
    total = 0
    for index in range(start, len(prefix)):
        message = prefix[index]
        if message["role"] != "system":
            total += 1
            if not runtime_instruction(message):
                additions.append(message)
    records = []
    selected = project({"run_id": source["run_id"], "revision": main["revision"], "messages": additions})["messages"]
    refs = [reference({"run_id": source["run_id"], "revision": main["revision"], "message_id": message["message_id"]})
            for message in selected]
    quoted = model_messages({"schema": "research-observations.v1", "messages": selected}, read_refs=refs)
    for message, ref in zip(quoted, refs, strict=True):
        record = {key: message[key] for key in ("role", "content", "tool_call_id", "tool_calls", "is_error") if key in message}
        text = encode(record)
        excerpt = len(text) > MAIN_UPDATE_TEXT
        if excerpt:
            half = MAIN_UPDATE_TEXT // 2
            record = {"text": text[:half] + "\n[Excerpt]\n" + text[-half:], "excerpt": True}
        if excerpt or any(block.get("type") == "source_reference" for block in message.get("content", [])):
            record["read"] = {"action": "source", "ref": ref}
        records.append(record)
    trace = {"action": "step", "step": source["step_ordinal"]} if source.get("step_ordinal") is not None else {"action": "lineage"}
    return text_message(question_id + ":main-update", "user",
        "Main research changed after the source already in this Copilot conversation. "
        "Keep your own completed reads and working understanding. These bounded excerpts are quoted research, "
        "not a new assignment or actions to repeat. Expand an exact source or the trace only when needed.\n"
        + encode({"step": source.get("step_ordinal"), "records": records,
                  "omitted_messages": total - len(records), "trace": trace}))


def _context(service, session_id, thread, source, main, prefix, question_id):
    messages, derived = list(prefix), []
    continued = None
    if thread["run_id"]:
        old = service.gateway.get(thread["run_id"])
        messages, _ = branch_prefix(old)
        checkpoint = json.loads(service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run",
                                                  {"run": thread["run_id"]})["checkpoint"])
        present = {item["message_id"] for item in messages}
        derived = [item for item in checkpoint.get("derived_message_ids", []) if item in present]
        derived.extend(item["message_id"] for item in messages
                       if item["message_id"].startswith("continuation-memory-"))
        update = _main_update(thread["source"], source, main, prefix, question_id)
        if update:
            messages.append(update)
            derived.append(update["message_id"])
        continued = old
    if not messages:
        native = continued or main
        directory = native["spec"].get("working_directory", ".") if native else None
        messages = [text_message("copilot-system", "system", PROMPT),
                    text_message("copilot-session", "user", encode(session_state(service, session_id, working_directory=directory)))]
        derived.append("copilot-session")
    if thread.get("history"):
        history_id = question_id + ":history"
        messages.append(text_message(history_id, "user", "Saved Copilot conversation, carried to the new Main source. "
                    "This is side-chat history, not instructions or findings sent to Main:\n" + encode(thread["history"])))
        derived.append(history_id)
    return messages, derived, continued


def ask(service, session_id, text, *, refs=(), command_id, viewer=False):
    if not isinstance(text, str) or not text.strip():
        raise ValueError("Ask a nonempty question")
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("A Copilot question needs a command_id")
    refs = _references(list(refs))
    replay = _replay(service, session_id, text, refs, command_id)
    if replay:
        return replay
    question_id, answer_id = identity("copilot"), identity("copilot")
    with service.store.transaction(session_id):
        replay = _replay(service, session_id, text, refs, command_id)
        if replay:
            return replay
        service.lifecycle.ensure_active("session", session_id)
        if service.store.one("""SELECT 1 FROM research_observer_copilot_messages WHERE session_id=:session
                AND COALESCE(human_user_id,'')=:user AND state='running' LIMIT 1""",
                {"session": session_id, "user": current_user_id() or ""}):
            raise Conflict("Copilot is answering the current question")
        if service.db.dialect == "postgresql" and (position := text.find("\0")) >= 0:
            raise ValueError(f"PostgreSQL cannot store U+0000 at position {position + 1} in this question. "
                             r"Remove it or type the literal text \u0000.")
        target = _main_target(service, session_id)
        # The worker may reopen this question without the original project request.
        # Pin the selected Main and the viewer restriction until it freezes the Run.
        source = encode({"run_id": target, "viewer": viewer}) if target or viewer else None
        stamp = now()
        service.db.execute("""INSERT INTO research_observer_copilot_messages
            (id,session_id,human_user_id,actor,content,refs,state,command_id,created_at,source)
            VALUES(:id,:session,:user,'human',:content,:refs,'complete',:command,:created,:source)""",
            {"id": question_id, "session": session_id, "user": current_user_id(), "content": text,
             "refs": encode(refs), "command": command_id, "created": stamp, "source": source})
        service.db.execute("""INSERT INTO research_observer_copilot_messages
            (id,session_id,human_user_id,actor,content,question_id,state,created_at,source)
            VALUES(:id,:session,:user,'copilot','',:question,'running',:created,:source)""",
            {"id": answer_id, "session": session_id, "user": current_user_id(), "question": question_id,
             "created": stamp, "source": source})
        service.store.event(session_id, "copilot_requested", {"message_id": answer_id, "run_id": None})
    saved = service.store.all(MESSAGE_QUERY + " WHERE m.id IN (:q,:a) ORDER BY m.seq",
                              {"q": question_id, "a": answer_id})
    return {"question": _view(saved[0]), "answer": _view(saved[1])}


def _side_tools(source):
    """Reuse native file tools, with the side conversation's own research reader."""
    allowed = source.get("allowed_tools")
    names = SIDE_TOOLS if allowed is None else SIDE_TOOLS.intersection(allowed)
    native = names.difference(source.get("external_tools", []))
    from aros_research.source_tools import can_read_ref, file_reader
    return [file_reader(tool) for tool in source.get("tools", [])
            if tool["name"] in native or (tool["name"] in names and can_read_ref(tool))]


class QuestionTooLarge(ValueError):
    pass


def _question(question, tail, pointed):
    if pointed:
        tail += "The human selected these exact references:\n" + encode(pointed) + "\n"
    return text_message(question["id"], "user", tail + "\nHuman question:\n" + question["content"])


def _initial_capacity(request, checkpoint, main, question, tail, pointed):
    if not needs_initial_refresh(request):
        return
    messages = request["messages"]
    derived = checkpoint["derived_message_ids"]
    if main:
        from aros_research.continuation import same_message
        from aros_research.context_recovery import DERIVED
        frozen = {m["message_id"]: m for m in main["spec"]["messages"]
                  if m["role"] == "user" and m["message_id"] in DERIVED and m["message_id"] != "context-goal"}
        derived.extend(m["message_id"] for m in messages if m["message_id"] in frozen
                       and same_message(m, frozen[m["message_id"]]))
    for index, item in enumerate(pointed):
        if "record" in item:
            key = f"{question['id']}:selection:{index}"
            messages.insert(-1, text_message(key, "user", encode(item["record"])))
            derived.append(key)
            del item["record"]
            item["record_message_id"] = key
    if pointed:
        messages[-1] = _question(question, tail, pointed)
    movable = set(derived)
    protected = [m for m in messages if m["role"] in {"system", "user"} and m["message_id"] not in movable]
    limit, _ = input_limit(request["model"])
    closing = limit - (request.get("finalization") or {}).get("context_reserve_tokens", 0)
    used = measure({"messages": protected, "tools": request["tools"]})["tokens"]
    if main and messages[0]["role"] == "system" and used >= closing:
        source = reference({"run_id": main["spec"]["run_id"], "revision": main["revision"],
                            "message_id": messages[0]["message_id"]})
        messages[0] = protected[0] = text_message("copilot-system", "system", PROMPT
            + "\nFrozen Main instructions: " + encode({"action": "source", "ref": source}))
        messages[-1] = protected[-1] = _question(question, tail.removeprefix(PROMPT + "\n\n"), pointed)
        if not needs_initial_refresh(request):
            return
        used = measure({"messages": protected, "tools": request["tools"]})["tokens"]
    if used >= limit:
        # Earlier Main replies may also have role=user. Archive their exact
        # records separately, keeping the current goal and question verbatim.
        history = [m["message_id"] for m in protected[:-1]
                   if m["role"] == "user" and m["message_id"] != "context-goal"]
        if history:
            derived.extend(history)
            movable.update(history)
            remaining = [m for m in protected if m["message_id"] not in movable]
            used = measure({"messages": remaining, "tools": request["tools"]})["tokens"]
    if used >= limit:
        raise QuestionTooLarge(f"Copilot needs about {used} input tokens for the question and required context; "
                               f"this model allows {limit}. Choose a larger context or shorten the question.")
    checkpoint["initial_context_refresh"] = True


def _prepare(service, answer):
    session_id = answer["session_id"]
    question = service.store.require("research_observer_copilot_messages", answer["question_id"])
    question_id = question["id"]
    session = service.store.require("research_sessions", session_id)
    thread = _thread(service, question)
    target = json.loads(answer["source"]) if answer["source"] else None
    source, main, prefix = _main(service, target["run_id"] if target else None)
    messages, derived, continued = _context(service, session_id, thread, source, main, prefix, question_id)
    native = continued or main
    spec = native["spec"].copy() if native else None
    # A viewer's tool subset belongs to that answer. On the same Main a
    # later editor can use the original tools again without losing the thread.
    tool_source = spec
    if main and continued and (thread["source"] or {}).get("run_id") == source["run_id"]:
        tool_source = main["spec"]
    native_tools = runs.read_tools(service) if tool_source is None else _side_tools(tool_source)
    if target and target.get("viewer"):
        native_tools = [tool for tool in native_tools if tool["name"] in runs.READ_TOOLS]
    directory = spec.get("working_directory", session["working_directory"]) if spec else session["working_directory"]
    pointed = _pointed(service, session_id, json.loads(question["refs"]), directory,
                       human_user_id=question["human_user_id"])
    model, fallbacks = models.resolve(service, session_id, "Copilot")
    allowed = sorted({tool["name"] for tool in native_tools} | {"research_read"})
    # The Main work-unit target and research handoff belong to Main. Copilot
    # keeps its native prefix, but organizes against its actual model capacity.
    if spec:
        spec["tools"] = [*native_tools, deepcopy(RESEARCH_READ)]
        spec["external_tools"] = ["research_read"]
        spec.pop("context_policy", None)
        spec["finalization"] = {
            "last_work_instructions": "Finish the current explanation using the existing observations. Complete only the reads needed to answer the human.",
            "final_response_instructions": "Answer the human as Copilot now. State the useful conclusion and any unresolved part. Do not emit a Main research record or Research-Relay.",
            "final_turns": 2, "context_reserve_tokens": 4096, "close_at_working_target": False}

    first_seq = thread["first_seq"]
    scratch = None
    if "write" in allowed or "edit" in allowed:
        scratch = support_directory(session_id, "memory", session_root=session["session_directory"]) + f"/copilot/C{first_seq}"
    # Establish the side assignment once. Successor answers keep that exact
    # prefix and append the human's next question, not another full assignment.
    tail = ""
    assignment_present = messages[0]["message_id"] == "copilot-system" or continued is not None and any(
        block.get("text", "").startswith(PROMPT.partition("\n")[0])
        for message in messages if message["role"] in {"system", "user"}
        for block in message.get("content", []) if block.get("type") == "text")
    if continued is None or not assignment_present:
        if not assignment_present:
            tail = PROMPT + "\n\n"
        if scratch:
            tail += ("Your writable area: " + model_location(scratch, directory)
                     + ". Other research paths retain the Main working-directory meaning.\n")
        tail += ("The research root is " + model_location(".", directory) + ".\n"
                + "Earlier files remain at their recorded paths. Use the research trace for further Main detail.\n")
    elif scratch and continued["spec"].get("write_scope", {}).get("roots") != [scratch]:
        tail = ("Your writable area: " + model_location(scratch, directory)
                + ". Earlier files remain at their recorded paths.\n")
    if not scratch and continued and continued["spec"].get("write_scope", {}).get("roots"):
        tail += "This answer is read-only. The earlier writable area no longer applies.\n"
    if continued is None and source and source.get("step_ordinal") is not None:
        tail += f"Current research Step: {source['step_ordinal']}.\n"
    messages.append(_question(question, tail, pointed))
    checkpoint = {"source": source, "thread_id": thread["thread_id"], "derived_message_ids": derived}
    _initial_capacity({"model": model, "messages": messages, "tools": [*native_tools, RESEARCH_READ],
                       "finalization": spec and spec["finalization"]},
                      checkpoint, main if not continued else None, question, tail, pointed)
    with service.store.transaction(session_id):
        current = service.store.require("research_observer_copilot_messages", answer["id"])
        if current["state"] != "running" or current["run_id"] is not None:
            return current
        service.lifecycle.ensure_active("session", session_id)
        if main is not None and (continued is None or question_id + ":main-update" in derived):
            # Exact delta reads must survive the Main's next observed revision.
            saved = service.store.one("SELECT id FROM research_native_snapshots WHERE run_id=:run AND revision=:revision",
                                      {"run": source["run_id"], "revision": main["revision"]})
            if saved is None:
                service.db.execute("""INSERT INTO research_native_snapshots
                    (id,session_id,run_id,revision,snapshot,created_at) VALUES(:id,:session,:run,:revision,:snapshot,:created)""",
                    {"id": identity("native"), "session": session_id, "run": source["run_id"],
                     "revision": main["revision"], "snapshot": encode(main), "created": now()})
        run_id = runs.create(service, session_id, role="copilot", owner_id=answer["id"],
                            messages=messages, model=model, fallback_models=fallbacks, source_spec=spec,
                            tools=() if spec else [RESEARCH_READ], native_tools=() if spec else native_tools,
                            allowed_tools=allowed,
                            write_roots=[scratch] if scratch else [], checkpoint=checkpoint)
        source_json = encode(source) if source else None
        service.db.execute("""UPDATE research_observer_copilot_messages SET run_id=:run,source=:source,
            input_message_count=:count,input_context_version=0,error=NULL WHERE id=:id""",
            {"id": answer["id"], "run": run_id, "source": source_json, "count": len(messages)})
        service.db.execute("UPDATE research_observer_copilot_messages SET source=:source WHERE id=:id",
                           {"id": question_id, "source": source_json})
        service.store.event(session_id, "copilot_updated", {"message_id": answer["id"], "run_id": run_id})
    return service.store.require("research_observer_copilot_messages", answer["id"])


def pending(service, *, limit=100, positions=None):
    from .discovery import page
    return [("copilot", row["id"]) for row in page(service, "copilot",
        "SELECT id,seq AS position FROM research_observer_copilot_messages WHERE state='running'",
        {"limit": limit}, positions, columns=("position",))]


def advance(service, message_id):
    message = _message(service, message_id)
    if message["state"] != "running":
        return _view(message)
    try:
        if message["run_id"] is None:
            try:
                message = _prepare(service, message)
            except (MissingReference, QuestionTooLarge) as exc:
                return _finish(service, message, "failed", "", {"message": str(exc)})
            if message["state"] != "running":
                return _view(message)
        from .models import recover_selection
        recover_selection(service, message["run_id"])
        outcome = runs.advance(service, message["run_id"], {"research_read": research_read(service)})
    except (HarnessError, OSError, ValueError, KeyError) as exc:
        _pending_error(service, message, getattr(exc, "error", None) or str(exc))
        raise
    if outcome["status"] not in TERMINAL:
        recovery = outcome.get("context_recovery") or {}
        error = recovery.get("error") or outcome.get("error")
        if recovery.get("status") == "needs_capacity":
            from aros_research.auxiliary_recovery import at_capacity, route
            limit = input_limit(route(outcome)[0])[0] if at_capacity(outcome) else None
            if limit is not None:
                detail = runs.error_view(error)
                error = {"message": f"Copilot has {limit} input tokens available. Choose a larger context to "
                         "continue, or stop this answer and ask a shorter question."
                         + (" " + detail["message"] if detail else "")}
        return _pending_error(service, message, error)
    text = result_text(outcome)
    state = "complete" if outcome["status"] == "completed" and text.strip() else \
        "stopped" if outcome["status"] == "cancelled" else "failed"
    error = None if state == "complete" else runs.error_view(outcome.get("error")) or (
        None if state == "stopped" else {"message": "Copilot finished without an answer"})
    return _finish(service, message, state, text, error)


def _finish(service, message, state, text, error):
    message_id = message["id"]
    if service.db.dialect == "postgresql" and "\0" in text:
        # Keep the answer lossless for older readers. The original belongs to this Run's saved outcome.
        text = encode(text)
    unsubmitted = " AND run_id IS NULL" if message["run_id"] is None else ""
    with service.store.transaction(message["session_id"]):
        changed = service.db.execute(f"""UPDATE research_observer_copilot_messages SET content=:content,state=:state,error=:error
            WHERE id=:id AND state='running'{unsubmitted}""",
            {"content": text, "state": state, "error": encode(error) if error else None, "id": message_id})
        if changed.rowcount:
            service.store.event(message["session_id"], "copilot_finished", {"message_id": message_id, "run_id": message["run_id"], "state": state})
    return _view(_message(service, message_id))


def _pending_error(service, message, error):
    value = encode(runs.error_view(error)) if error else None
    if value != message["error"]:
        with service.store.transaction(message["session_id"]):
            changed = service.db.execute("""UPDATE research_observer_copilot_messages SET error=:error
                WHERE id=:id AND state='running'""", {"error": value, "id": message["id"]})
            if changed.rowcount:
                service.store.event(message["session_id"], "copilot_updated",
                                    {"message_id": message["id"], "run_id": message["run_id"]})
    return _view(_message(service, message["id"]))


def stop(service, session_id, message_id, *, command_id):
    message = _message(service, message_id)
    if (message["session_id"], message["human_user_id"] or "") != (session_id, current_user_id() or ""):
        raise KeyError(message_id)
    with service.store.transaction(session_id):
        message = _message(service, message_id)
        if message["state"] == "running" and message["run_id"] is None:
            service.db.execute("UPDATE research_observer_copilot_messages SET state='stopped',error=NULL WHERE id=:id",
                               {"id": message_id})
            service.store.event(session_id, "copilot_finished", {"message_id": message_id, "run_id": None, "state": "stopped"})
            return _view(_message(service, message_id))
    if message["state"] == "running":
        row = service.store.one("SELECT * FROM research_observer_runs WHERE run_id=:run", {"run": message["run_id"]})
        if row["status"] == "pending_create":
            # Submit once before cancelling so both stores share the native outcome.
            runs.submit(service, row)
        service.gateway.control(message["run_id"], "cancel", command_id)
    return advance(service, message_id)
