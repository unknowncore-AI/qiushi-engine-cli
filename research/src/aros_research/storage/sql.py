"""Explicit JSON expressions for domain-owned SQLite and PostgreSQL queries.

Expressions are source-owned column references, never client input or complete
queries to translate. Callers choose the scalar type of each operation.
"""

from __future__ import annotations

from sqlalchemy.exc import DataError


def read_json_metadata(db, read, *columns):
    """Read counts, IDs or enum values from JSON that may also contain arbitrary text."""
    if db.dialect != "postgresql" or not db.in_transaction:
        try:
            return read(*columns)
        except DataError as error:
            if getattr(error.orig, "sqlstate", None) != "22P05":
                raise
    return read(*(metadata_json(db.dialect, column) for column in columns))


def metadata_json(dialect, column):
    """SQL for metadata only, including writes that cannot retry after a cast error."""
    if dialect != "postgresql":
        return column
    # jsonb rejects NUL even in unrelated fields. Preserve literal backslashes
    # before masking NUL in this projection. Never use this to read source text.
    return rf"replace(replace({column},'\\','\u005c'),'\u0000','\ufffd')"


def legacy_json_field(dialect, name, original, projection, *, when):
    """Return one field from an old record, keeping unprojectable originals lossless."""
    if dialect != "postgresql":
        return f"CASE WHEN {when} THEN {projection} END AS {name}"
    # Authored content must not be changed even if jsonb rejects an escaped NUL.
    raw = rf"strpos({original},'\u0000')>0"
    return (f"CASE WHEN {when} AND {raw} THEN {original} END AS original_{name},"
            f"CASE WHEN {when} AND NOT ({raw}) THEN {projection} END AS {name}")


def _paths(keys: tuple[str, ...]) -> tuple[str, str]:
    if any(not key.isidentifier() for key in keys):
        raise ValueError("JSON field keys must be identifiers")
    return "$" + "".join("." + key for key in keys), "{" + ",".join(keys) + "}"


def json_text(dialect: str, expression: str, *keys: str) -> str:
    """Text scalars or serialized objects/arrays; JSON null is SQL NULL."""
    if keys and keys[-1] == "loop_id":
        # Retained Native/Knowledge/TTCS snapshots use the former domain key.
        # Their original payloads and opaque identities are not rewritten.
        current = _json_text(dialect, expression, *keys)
        previous = _json_text(dialect, expression, *keys[:-1], "cycle_id")
        return f"COALESCE({current},{previous})"
    return _json_text(dialect, expression, *keys)


def _json_text(dialect: str, expression: str, *keys: str) -> str:
    sqlite_path, pg_path = _paths(keys)
    if dialect == "postgresql":
        return f"(CAST({expression} AS jsonb) #>> '{pg_path}')"
    return f"CAST(json_extract({expression},'{sqlite_path}') AS TEXT)"


def json_int(dialect: str, expression: str, *keys: str) -> str:
    return f"CAST({json_text(dialect, expression, *keys)} AS BIGINT)"


def json_bool(dialect: str, expression: str, *keys: str) -> str:
    if dialect == "postgresql":
        return f"CAST({json_text(dialect, expression, *keys)} AS BOOLEAN)"
    sqlite_path, _ = _paths(keys)
    return f"(json_extract({expression},'{sqlite_path}') <> 0)"


def json_array_length(dialect: str, expression: str, *keys: str) -> str:
    sqlite_path, pg_path = _paths(keys)
    if dialect == "postgresql":
        return f"jsonb_array_length(NULLIF(CAST({expression} AS jsonb) #> '{pg_path}', 'null'::jsonb))"
    return f"json_array_length({expression},'{sqlite_path}')"


def pending_run(dialect: str, *, snapshot: str = "snapshot", cursor: str = "cursor") -> str:
    status = json_text(dialect, snapshot, "status")
    through = json_int(dialect, snapshot, "last_event_seq")
    return f"({snapshot} IS NULL OR {status} NOT IN ('completed','cancelled','failed') OR {cursor} < {through})"
