"""Authored revisions keep original coverage and immutable model publications."""
from copy import deepcopy
import json

from aros_research.core.store import now
from aros_research.storage.sql import json_text
from aros_research.ttcs._runs import Conflict, NotReady, digest, encode, transaction
from .prompts import MODULES


def decode(row):
    if row is None:
        return None
    value = dict(row)
    for key in ("request", "modules", "bundle", "publication", "ref"):
        value[key] = json.loads(value[key]) if value[key] else None
    return value


def latest(memory, session_id):
    with transaction(memory.path) as db:
        return decode(db.execute("SELECT * FROM long_memory_revisions WHERE session_id=:session ORDER BY revision DESC LIMIT 1",
                                 {"session": session_id}).fetchone())


def pending_feedback(memory, session_id, received):
    """Publication and notification use separate stores. Recover the unacknowledged tail in order."""
    pending = []
    with transaction(memory.path) as db:
        row = db.execute("""SELECT revision,ref FROM long_memory_revisions
            WHERE session_id=:session AND status='published' ORDER BY revision DESC LIMIT 1""",
            {"session": session_id}).fetchone()
        while row:
            revision, ref = row["revision"], json.loads(row["ref"])
            if received(revision, ref):
                break
            request = db.execute("""SELECT request FROM long_memory_revisions
                WHERE session_id=:session AND revision=:revision""",
                {"session": session_id, "revision": revision}).fetchone()
            pending.append({"revision": revision, "ref": ref, "request": json.loads(request["request"])})
            row = db.execute("""SELECT revision,ref FROM long_memory_revisions
                WHERE session_id=:session AND status='published' AND revision=:previous""",
                {"session": session_id, "previous": revision - 1}).fetchone()
    return reversed(pending)


def read(memory, session_id, revision):
    with transaction(memory.path) as db:
        row = db.execute("SELECT * FROM long_memory_revisions WHERE session_id=:session AND revision=:revision",
                         {"session": session_id, "revision": revision}).fetchone()
    if row is None:
        raise KeyError(revision)
    return decode(row)


def module_edits(memory, authored):
    """Cumulative text does not establish who edited each module or when."""
    session_id = authored["session_id"]
    edits = {}
    with transaction(memory.path) as db:
        for name in authored["modules"]:
            if name in authored["request"]["modules"]:
                ref = authored["ref"]
            else:
                text = json_text(db.dialect, "request", "modules", name)
                row = db.execute(f"""SELECT ref FROM long_memory_revisions
                    WHERE session_id=:session AND status='published' AND revision<:revision
                        AND {text} IS NOT NULL ORDER BY revision DESC LIMIT 1""",
                    {"session": session_id, "revision": authored["revision"]}).fetchone()
                ref = json.loads(row["ref"])
            edits[name] = {"session_id": session_id, "ref": ref}
    return edits


def amendment(memory, scope, edit):
    with transaction(memory.path) as db:
        owner = json_text(db.dialect, "publication", "scope")
        row = db.execute(f"""SELECT request,{owner} AS scope FROM long_memory_revisions
            WHERE session_id=:session AND status='published' AND ref=:ref""",
            {"session": edit["session_id"], "ref": encode(edit["ref"])}).fetchone()
    owner = json.loads(row["scope"]) if row else {}
    if any(owner.get(key) != scope[key] for key in ("user_id", "workspace_id")):
        raise NotReady("The original memory amendment is unavailable")
    return json.loads(row["request"])


def frozen_edits(memory, scope, bundles):
    """The nearest fork wins per module, even before its first Sparse publication."""
    edits = {}
    for bundle in reversed(bundles):
        for name in bundle.get("incorporated_modules", ()):
            edits.pop(name, None)
        if bundle.get("applied_edits"):
            edits.update(bundle["applied_edits"])
        elif bundle.get("authored_ref"):
            # Older publications identify only the last amendment. Do not
            # attribute the entire cumulative set to that one author.
            edit = {"session_id": bundle["session_id"], "ref": bundle["authored_ref"]}
            edits.update(dict.fromkeys(amendment(memory, scope, edit)["modules"], edit))
        for name, correction in bundle.get("corrections", {}).items():
            if correction.get("ref"):
                edits[name] = {"session_id": bundle["session_id"], "ref": correction["ref"]}
    return edits


def view(record):
    return {"session_id": record["session_id"], "revision": record["revision"], "status": record["status"],
            "ref": record["ref"], "coverage": record["bundle"]["coverage"]}


def context(memory, state, generated):
    edited = latest(memory, state["session_id"])
    if edited and edited["status"] == "published" and edited["base_job"] == state["published_job"]:
        return {**edited["bundle"], "ref": edited["ref"]}
    return generated


def guard(memory, job, db):
    if job["kind"] == "review":
        return True
    row = db.execute("SELECT revision FROM long_memory_revisions WHERE session_id=:session ORDER BY revision DESC LIMIT 1",
                     {"session": job["session_id"]}).fetchone()
    if row and row["revision"] != job["request"]["plan"].get("authored_revision", 0):
        db.execute("UPDATE long_memory_jobs SET status='conflict',errors=:errors WHERE job_id=:job",
                   {"job": job["job_id"], "errors": encode({"publication":
                       "Formal memory changed after preparation; the candidate remains readable"})})
        db.execute("UPDATE long_memory_sessions SET active_job=NULL WHERE session_id=:session AND active_job=:job",
                   {"session": job["session_id"], "job": job["job_id"]})
        return False
    return True


def _base_version(db, session_id, object_id, previous):
    if previous is None:
        return None
    if previous["ref"]["object_id"] == object_id:
        return previous["ref"]["version_id"]
    name = json_text(db.dialect, "ref", "object_id")
    row = db.execute(f"""SELECT ref FROM long_memory_revisions
        WHERE session_id=:session AND status='published' AND {name}=:object
        ORDER BY revision DESC LIMIT 1""", {"session": session_id, "object": object_id}).fetchone()
    return json.loads(row["ref"])["version_id"] if row else None


def revise(memory, session_id, *, expected_ref, modules, command_id, source, scope=None):
    if (not isinstance(modules, dict) or not modules or set(modules) - set(MODULES)
            or any(not isinstance(value, str) or not value.strip() for value in modules.values())):
        raise ValueError("Provide nonempty complete history, evidence or trajectory module text")
    if (not isinstance(expected_ref, dict) or set(expected_ref) != {"object_id", "version_id"}
            or any(not isinstance(value, str) or not value for value in expected_ref.values())
            or not isinstance(command_id, str) or not command_id.strip()):
        raise ValueError("The current exact publication ref and command_id are required")
    request = dict(expected_ref=expected_ref, modules=modules, source=source)
    with transaction(memory.path, write=True, owner=("long-memory-session", session_id)) as db:
        existing = decode(db.execute("SELECT * FROM long_memory_revisions WHERE session_id=:session AND command_id=:command",
                                     {"session": session_id, "command": command_id}).fetchone())
        if existing:
            if existing["request"] != request:
                raise Conflict("Memory revision command already names different content or author")
            revision = existing["revision"]
        else:
            state = memory._session(session_id)
            if not state["published_job"]:
                raise NotReady("Publish memory before editing its formal modules")
            if state["active_job"] and memory._job(state["active_job"])["status"] == "publishing":
                raise Conflict("Recover the pending publication before revising its formal memory")
            previous = latest(memory, session_id)
            if previous and previous["status"] != "published":
                raise NotReady("Recover the existing authored publication first")
            current = memory.context(session_id)
            if {key: current["ref"][key] for key in expected_ref} != expected_ref:
                raise Conflict("The selected memory publication changed")
            revision = previous["revision"] + 1 if previous else 1
            authored = {**(previous["modules"] if previous else {}), **modules}
            bundle = deepcopy(current)
            bundle.pop("ref", None)
            for module, text in modules.items():
                layer = "sparse" if bundle.get("sparse", {}).get(module) else "dense"
                bundle.setdefault(layer, {})[module] = text
            bundle["amendment"] = {"revision": revision, "previous_ref": expected_ref,
                                   "source": source, "modules": deepcopy(modules)}
            if scope is None:
                scope = state["scope"]
            if any(state["scope"][key] != scope[key] for key in ("user_id", "workspace_id")):
                raise Conflict("A Session's saved research cannot move to another owner/workspace")
            object_id = "long-memory-authored-" + digest([scope, session_id])
            publication = {"scope": scope, "kind": "history_memory",
                "title": f"{session_id} authored memory", "text": encode(bundle),
                "sources": [expected_ref], "object_id": object_id,
                "base_version": _base_version(db, session_id, object_id, previous),
                "operation_id": "long-memory-revise:" + digest([session_id, command_id])}
            db.execute("""INSERT INTO long_memory_revisions
                (session_id,revision,command_id,request,base_job,modules,bundle,publication,status,created_at)
                VALUES(:session,:revision,:command,:request,:job,:modules,:bundle,:publication,'publishing',:created)""",
                {"session": session_id, "revision": revision, "command": command_id, "request": encode(request),
                 "job": state["published_job"], "modules": encode(authored), "bundle": encode(bundle),
                 "publication": encode(publication), "created": now()})
    return resume(memory, session_id, revision)


def resume(memory, session_id, revision):
    record = read(memory, session_id, revision)
    if record["status"] == "published":
        return view(record)
    ref = memory.publisher.publish_text(**record["publication"])
    with transaction(memory.path, write=True, owner=("long-memory-session", session_id)) as db:
        db.execute("UPDATE long_memory_revisions SET ref=:ref,status='published' WHERE session_id=:session AND revision=:revision",
                   {"ref": encode(ref), "session": session_id, "revision": revision})
    return view(read(memory, session_id, revision))
