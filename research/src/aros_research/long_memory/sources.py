"""Resolve exact memory sources from their existing publication/fork receipts."""
from contextlib import closing
import json

from aros_research.core.run_identity import registered_scope
from aros_research.database import connect
from aros_research.storage.sql import json_text
from .model_view import reference, source_identity


def _same_owner(left, right):
    return all(left.get(key) == right.get(key) for key in ("user_id", "workspace_id"))


def _readable_session(research, scope, session_id):
    session = research.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
    if session is None:
        return False
    current = json.loads(session["scope"])
    return (_same_owner(current, scope) and (current.get("project_id") == scope.get("project_id")
            or registered_scope(research, session_id, scope)))


def _inherited_selection(research, session_id):
    selection = json_text(research.db.dialect, "payload", "checkpoint", "history_selection")
    saved = research.store.one(f"SELECT {selection} AS selection FROM research_inherited_context WHERE session_id=:session",
                               {"session": session_id})
    return json.loads(saved["selection"]) if saved and saved["selection"] else {}


def _inherited_bundles(selection):
    for bundle in [selection.get("published_memory"), *selection.get("inherited_publications", [])]:
        if bundle and bundle.get("status", "published") == "published" and bundle.get("session_id"):
            yield bundle


def publication_edits(bundle):
    owner = bundle["session_id"]
    edits = dict(bundle.get("applied_edits", {}))
    amendment = bundle.get("amendment")
    source = amendment.get("source") if isinstance(amendment, dict) else None
    if isinstance(source, dict) and source.get("kind") in {"human", "file"}:
        for name, text in amendment.get("modules", {}).items():
            edits[name] = {"session_id": owner, "text": text, "ref": bundle["ref"], "source": source}
    pending = bundle.get("pending_edits") or {}
    modules = pending.get("modules", {})
    origins = pending.get("origins", {})
    for name in modules.keys() | origins.keys():
        text = modules[name] if name in modules else bundle["sparse"][name]
        edits[name] = {"session_id": owner, "text": text, **origins.get(name, {})}
    for name, edit in bundle.get("corrections", {}).items():
        edits[name] = {"session_id": owner, **edit}
    return edits


def frozen_bundles(research, session_id):
    return list(_inherited_bundles(_inherited_selection(research, session_id)))


def _inherited_publications(research, session_id, keys):
    publications = []
    selection = _inherited_selection(research, session_id)
    for bundle in _inherited_bundles(selection):
        publications.extend((bundle["session_id"], bundle[key]) for key in keys if bundle.get(key))
        if "authored_ref" in keys:
            if pending := bundle.get("pending_edits"):
                publications.append((bundle["session_id"], pending["ref"]))
            publications.extend((edit["session_id"], edit["ref"]) for edit in publication_edits(bundle).values()
                                if edit.get("ref"))
    return publications


def _published_receipt(research, ref, owners, *, with_sources=False):
    target = research.db.target
    target = target.storage.target(target.local_path.with_name("long_memory.sqlite"), "long_memory")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        return None
    with closing(connect(target)) as db:
        def installed(table):
            query = ("SELECT name FROM sqlite_master WHERE type='table' AND name=:name"
                     if db.dialect == "sqlite" else "SELECT to_regclass(:name)")
            row = db.execute(query, {"name": table}).fetchone()
            return row and row[0]

        if not installed("long_memory_jobs"):
            return None
        values = {f"session{i}": owner for i, owner in enumerate(sorted(owners))}
        parameters = ",".join(f":{key}" for key in values)
        sources = ", " + json_text(db.dialect, "j.publication_request", "sources") + " AS sources" if with_sources else ""

        def match(column):
            return " AND ".join(f"{json_text(db.dialect, column, key)}=:{key}"
                                for key in ("origin", "object_id", "version_id"))

        original = json_text(db.dialect, "j.publication_request", "scope")
        owned = f"j.session_id IN ({parameters}) AND j.status='published'"
        row = db.execute(f"""SELECT {original} AS scope{sources} FROM long_memory_jobs j
            WHERE {owned} AND {match('j.publication_ref')}""", {**values, **ref}).fetchone()
        if row or not installed("long_memory_revisions"):
            return row
        amended = json_text(db.dialect, "r.publication", "scope")
        return db.execute(f"""SELECT {amended} AS scope{sources} FROM long_memory_revisions r
            JOIN long_memory_jobs j ON j.job_id=r.base_job AND j.session_id=r.session_id
            WHERE {owned} AND r.status='published' AND {match('r.ref')}""", {**values, **ref}).fetchone()


def publication_scope(research, ref, *, scope, session_id):
    """Return an exact published version's proven scope, never a project grant.

    Knowledge's authenticated read adapter can use this only after an ordinary
    scoped read misses. The owning Session keeps its publications after a move;
    a fork keeps only the versions explicitly frozen in its checkpoint.
    """
    if (not session_id or set(ref) != {"origin", "object_id", "version_id"}
            or not _readable_session(research, scope, session_id)):
        return None
    inherited = _inherited_publications(research, session_id, ("ref", "dense_ref", "authored_ref"))
    owners = {session_id, *(owner for owner, saved in inherited if saved == ref)}
    row = _published_receipt(research, ref, owners)
    if row:
        source_scope = json.loads(row["scope"])
        if _same_owner(source_scope, scope):
            return source_scope
    return None


def inherited_source(research, ref, *, scope, session_id):
    """Allow only raw versions listed by an exactly frozen publication receipt."""
    ref = source_identity(ref)
    if not session_id or not _readable_session(research, scope, session_id):
        return False
    for owner, publication in _inherited_publications(research, session_id, ("ref", "dense_ref")):
        if owner != ref.get("session_id"):
            continue
        row = _published_receipt(research, publication, {owner}, with_sources=True)
        if row and _same_owner(json.loads(row["scope"]), scope) and any(
                ref == saved or ref == reference(saved) for saved in json.loads(row["sources"])):
            return True
    return False
