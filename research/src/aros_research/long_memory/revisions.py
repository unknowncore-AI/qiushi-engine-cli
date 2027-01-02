"""Authored revisions keep original coverage and immutable model publications."""
from contextlib import nullcontext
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
        if key in value:
            value[key] = json.loads(value[key]) if value[key] else None
    return value


def latest(memory, session_id, *, fields="*"):
    with transaction(memory.path) as db:
        row = db.execute(f"""SELECT {fields} FROM long_memory_revisions
            WHERE session_id=:session ORDER BY revision DESC LIMIT 1""", {"session": session_id}).fetchone()
    return decode(row)


def read(memory, session_id, revision, *, fields="*", db=None):
    with nullcontext(db) if db is not None else transaction(memory.path) as reader:
        row = reader.execute(f"""SELECT {fields} FROM long_memory_revisions
            WHERE session_id=:session AND revision=:revision""", {"session": session_id, "revision": revision}).fetchone()
    if row is None:
        raise KeyError(revision)
    return decode(row)


def _module_edits(memory, session_id, revision, db):
    current = read(memory, session_id, revision, fields="revision,request,modules,ref", db=db)
    edits = dict.fromkeys(current["request"]["modules"], current)
    for module in current["modules"].keys() - edits.keys():
        change = json_text(db.dialect, "request", "modules", module)
        previous = db.execute(f"""SELECT revision,request,ref FROM long_memory_revisions
            WHERE session_id=:session AND revision<:revision
                AND status='published' AND {change} IS NOT NULL
            ORDER BY revision DESC LIMIT 1""", {"session": session_id, "revision": revision}).fetchone()
        if previous is None:
            raise KeyError((revision, module))
        edits[module] = decode(previous)
    return edits


def module_revisions(memory, session_id, revision):
    if not revision:
        return {}
    with transaction(memory.path) as db:
        return {name: edit["revision"] for name, edit in _module_edits(memory, session_id, revision, db).items()}


def amendment(memory, scope, edit, *, db=None):
    with nullcontext(db) if db is not None else transaction(memory.path) as db:
        owner = json_text(db.dialect, "publication", "scope")
        row = db.execute(f"""SELECT request,{owner} AS scope FROM long_memory_revisions
            WHERE session_id=:session AND status='published' AND ref=:ref""",
            {"session": edit["session_id"], "ref": encode(edit["ref"])}).fetchone()
    owner = json.loads(row["scope"]) if row else {}
    if any(owner.get(key) != scope[key] for key in ("user_id", "workspace_id")):
        raise NotReady("The original memory amendment is unavailable")
    return json.loads(row["request"])


def frozen_edits(memory, scope, bundles):
    """Resolve only the modules covered by each frozen publication, nearest fork first."""
    from .sources import publication_edits
    edits = {}
    for bundle in reversed(list(bundles)):
        for name in bundle.get("incorporated_modules", ()):
            edits.pop(name, None)
        if bundle.get("authored_ref") and not bundle.get("applied_edits"):
            # Older publications named only the last amendment.
            edit = {"session_id": bundle["session_id"], "ref": bundle["authored_ref"]}
            edits.update(dict.fromkeys(amendment(memory, scope, edit)["modules"], edit))
        edits.update(publication_edits(bundle))
    return edits


def view(record):
    return {"session_id": record["session_id"], "revision": record["revision"], "status": record["status"],
            "ref": record["ref"], "coverage": record["bundle"]["coverage"]}


def _command_revision(db, session_id, command_id):
    """Read the idempotency receipt without copying unpublished payloads."""
    return db.execute("""SELECT session_id,revision,status,request,bundle,ref
        FROM long_memory_revisions WHERE session_id=:session AND command_id=:command""",
        {"session": session_id, "command": command_id}).fetchone()


def context(memory, session_id, *, for_main=False, inherited=False):
    # A Dense anchor has its own publication lifecycle. It does not advance
    # the interpretation or the source coverage used to start a new Main.
    pointer = "s.sparse_job" if for_main else "s.published_job"
    with transaction(memory.path) as db:
        generated = json_text(db.dialect, "j.publication_request", "text")
        frozen = json_text(db.dialect, "j.request", "inherited_edits") if inherited else "NULL"
        row = db.execute(f"""SELECT {pointer} AS published_job,j.job_id,
            CASE WHEN r.base_job=j.job_id THEN r.bundle ELSE {generated} END AS bundle,
            CASE WHEN r.base_job=j.job_id THEN r.ref ELSE j.publication_ref END AS ref,
            r.revision,r.base_job,r.ref AS edit_ref,{frozen} AS frozen
            FROM long_memory_sessions s
            LEFT JOIN long_memory_jobs j ON j.job_id={pointer} AND j.session_id=s.session_id
            LEFT JOIN (SELECT revision,base_job,bundle,ref FROM long_memory_revisions
                WHERE session_id=:session AND status='published' ORDER BY revision DESC LIMIT 1) r
                ON 1=1
            WHERE s.session_id=:session""", {"session": session_id}).fetchone()
        if row is None:
            raise KeyError(session_id)
        if row["published_job"] and not row["job_id"]:
            raise KeyError(row["published_job"])
        bundle = {**json.loads(row["bundle"]), "ref": json.loads(row["ref"])} if row["job_id"] else None
        if not for_main:
            return bundle
        if bundle and bundle.get("dense_ref") and bundle.get("sparse"):
            dense = {k: v for k, v in bundle.get("dense", {}).items() if not bundle["sparse"].get(k)}
            if dense:
                bundle["dense"] = dense
            else:
                bundle.pop("dense", None)
        applied = dict((bundle or {}).get("applied_edits", {}))
        if row["frozen"]:
            applied.update(json.loads(row["frozen"]))
        after = (bundle or {}).get("authored_revision", 0)
        revision = row["revision"] or 0
        if not revision and not applied:
            return bundle

        edits = _module_edits(memory, session_id, revision, db) if revision else {}
        for name, edit in edits.items():
            if edit["revision"] <= after:
                applied[name] = {"session_id": session_id, "ref": edit["ref"], "source": edit["request"]["source"],
                                 "text": edit["request"]["modules"][name]}
            else:
                applied.pop(name, None)
        if applied:
            bundle["applied_edits"] = applied
        if revision <= after:
            return bundle
        edits = {name: edit for name, edit in edits.items() if edit["revision"] > after}
        ref = json.loads(row["edit_ref"])
        if not bundle:
            bundle = {"schema": "research-memory-edits.v1", "status": "published", "session_id": session_id,
                      "ref": ref, "coverage": [], "dense": {}, "sparse": {}}
        bundle["corrections"] = {
            name: {"ref": edit["ref"], "source": edit["request"]["source"], "text": edit["request"]["modules"][name]}
            for name, edit in edits.items()
        }
        return bundle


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
    target = json_text(db.dialect, "ref", "object_id")
    row = db.execute(f"""SELECT ref FROM long_memory_revisions
        WHERE session_id=:session AND revision<:revision AND status='published' AND {target}=:object
        ORDER BY revision DESC LIMIT 1""", {"session": session_id, "revision": previous["revision"], "object": object_id}).fetchone()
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
        existing = decode(_command_revision(db, session_id, command_id))
        if existing:
            if existing["request"] != request:
                raise Conflict("Memory revision command already names different content or author")
            if existing["status"] == "published":
                return view(existing)
            revision = existing["revision"]
        else:
            state = memory._session(session_id)
            if not state["published_job"]:
                raise NotReady("Publish memory before editing its formal modules")
            if state["active_job"] and memory._job(state["active_job"], fields="status", db=db)["status"] == "publishing":
                raise Conflict("Recover the pending publication before revising its formal memory")
            previous = latest(memory, session_id, fields="revision,status,modules,ref")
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
            elif any(scope[key] != state["scope"][key] for key in ("user_id", "workspace_id")):
                raise Conflict("A Session's saved research cannot move to another owner/workspace")
            object_id = "long-memory-authored-" + digest([scope, session_id])
            publication = {"scope": scope, "kind": "history_memory",
                "title": f"{session_id} authored memory", "text": encode(bundle),
                "sources": [current["ref"]], "object_id": object_id,
                "base_version": _base_version(db, session_id, object_id, previous),
                "operation_id": "long-memory-revise:" + digest([session_id, command_id])}
            db.execute("""INSERT INTO long_memory_revisions
                (session_id,revision,command_id,request,base_job,modules,bundle,publication,status,created_at)
                VALUES(:session,:revision,:command,:request,:job,:modules,:bundle,:publication,'publishing',:created)""",
                {"session": session_id, "revision": revision, "command": command_id, "request": encode(request),
                 "job": state["published_job"], "modules": encode(authored), "bundle": encode(bundle),
                 "publication": encode(publication), "created": now()})
    if existing:
        return resume(memory, session_id, revision)
    return _publish(memory, session_id, revision, publication)


def resume(memory, session_id, revision):
    with transaction(memory.path) as db:
        record = read(memory, session_id, revision, db=db)
        if record["status"] == "published":
            return view(record)
        publication = record["publication"]
        repair = None
        if revision > 1 and publication.get("base_version"):
            previous = read(memory, session_id, revision - 1, fields="revision,ref", db=db)
            ref = previous["ref"]
            if ref["object_id"] != publication["object_id"] and ref["version_id"] == publication["base_version"]:
                publication["base_version"] = _base_version(db, session_id, publication["object_id"], previous)
                repair = encode(publication)
    return _publish(memory, session_id, revision, publication, repair=repair)


def _publish(memory, session_id, revision, publication, *, repair=None):
    ref = memory.publisher.publish_text(**publication)
    with transaction(memory.path, write=True, owner=("long-memory-session", session_id)) as db:
        db.execute("""UPDATE long_memory_revisions SET ref=:ref,status='published',publication=COALESCE(:repair,publication)
            WHERE session_id=:session AND revision=:revision AND status='publishing'""",
            {"ref": encode(ref), "repair": repair, "session": session_id, "revision": revision})
    return view(read(memory, session_id, revision, fields="session_id,revision,status,ref,bundle"))
