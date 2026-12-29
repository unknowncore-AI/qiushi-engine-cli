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


def frozen_bundles(research, session_id):
    selection = json_text(research.db.dialect, "payload", "checkpoint", "history_selection")
    saved = research.store.one(f"SELECT {selection} AS selection FROM research_inherited_context WHERE session_id=:session",
                               {"session": session_id})
    if not saved or not saved["selection"]:
        return []
    selection = json.loads(saved["selection"])
    return [bundle for bundle in [selection.get("published_memory"), *selection.get("inherited_publications", [])]
            if bundle and bundle.get("status", "published") == "published" and bundle.get("session_id")]


def _inherited_publications(research, session_id, *, include_edits=False):
    publications = []
    for bundle in frozen_bundles(research, session_id):
        publications.extend((bundle["session_id"], bundle[key]) for key in ("ref", "dense_ref") if bundle.get(key))
        if include_edits:
            if bundle.get("authored_ref"):
                publications.append((bundle["session_id"], bundle["authored_ref"]))
            publications.extend((bundle["session_id"], edit["ref"]) for edit in
                                bundle.get("corrections", {}).values() if edit.get("ref"))
            publications.extend((edit["session_id"], edit["ref"]) for name, edit in
                                bundle.get("applied_edits", {}).items() if name not in bundle.get("corrections", {}))
    return publications


def _published_receipt(research, ref, owners, *, include_edits=False):
    target = research.db.target
    target = target.storage.target(target.local_path.with_name("long_memory.sqlite"), "long_memory")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        return None
    with closing(connect(target)) as db:
        values = {f"session{i}": owner for i, owner in enumerate(sorted(owners))}
        parameters = ",".join(f":{key}" for key in values)

        def present(table):
            if db.dialect == "sqlite":
                return db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name=:table",
                                  {"table": table}).fetchone()
            return db.execute("SELECT to_regclass(:table)", {"table": table}).fetchone()[0]

        def match(field):
            return " AND ".join(f"{json_text(db.dialect, field, key)}=:{key}"
                                for key in ("origin", "object_id", "version_id"))

        if include_edits and present("long_memory_revisions"):
            scope = json_text(db.dialect, "publication", "scope")
            row = db.execute(f"""SELECT {scope} AS scope FROM long_memory_revisions
                WHERE session_id IN ({parameters}) AND status='published' AND {match("ref")}""",
                {**values, **ref}).fetchone()
            if row:
                return row
        if not present("long_memory_jobs"):
            return None
        original = json_text(db.dialect, "publication_request", "scope")
        sources = json_text(db.dialect, "publication_request", "sources")
        return db.execute(f"""SELECT {original} AS scope,{sources} AS sources FROM long_memory_jobs
            WHERE session_id IN ({parameters}) AND status='published' AND {match("publication_ref")}""",
            {**values, **ref}).fetchone()


def publication_scope(research, ref, *, scope, session_id):
    """Return an exact published version's proven scope, never a project grant.

    Knowledge's authenticated read adapter can use this only after an ordinary
    scoped read misses. The owning Session keeps its publications after a move;
    a fork keeps only the versions explicitly frozen in its checkpoint.
    """
    if (not session_id or set(ref) != {"origin", "object_id", "version_id"}
            or not _readable_session(research, scope, session_id)):
        return None
    inherited = _inherited_publications(research, session_id, include_edits=True)
    owners = {session_id, *(owner for owner, saved in inherited if saved == ref)}
    row = _published_receipt(research, ref, owners, include_edits=True)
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
    for owner, publication in _inherited_publications(research, session_id):
        if owner != ref.get("session_id"):
            continue
        row = _published_receipt(research, publication, {owner})
        if row and _same_owner(json.loads(row["scope"]), scope) and any(
                ref == saved or ref == reference(saved) for saved in json.loads(row["sources"])):
            return True
    return False
