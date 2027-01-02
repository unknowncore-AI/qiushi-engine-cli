from __future__ import annotations

import atexit
from collections import OrderedDict
from collections.abc import Mapping
from contextlib import contextmanager, nullcontext
from math import ceil
import os
from pathlib import Path
import sqlite3
from threading import Lock
from time import monotonic

import sqlalchemy as sa
from sqlalchemy.dialects.postgresql import insert as pg_insert
from sqlalchemy.pool import NullPool, QueuePool

from .config import DatabaseTarget, StorageConfigurationError
from .source import initialize_wal, source_fence
from .sqlite import connect_sqlite
from .sqlite_pool import (RetainedSQLitePool, connection_lease, current_engine, leased_connect,
                          observe_identity, writer_turn)


OWNERS = sa.Table("aros_storage_owners", sa.MetaData(),
    sa.Column("kind", sa.Text, primary_key=True), sa.Column("id", sa.Text, primary_key=True))

_POSTGRES_ENGINES = OrderedDict()
_ENGINE_LOCK = Lock()
POSTGRES_POOL_SIZE = 4
SQLITE_POOL_SIZE = 4
# Only the main file serves every Session reader. Keep its idle handle budget
# independent of launch admission, progress batching and worker concurrency.
SQLITE_RESEARCH_IDLE = 16


def _dispose_postgres_engines():
    with _ENGINE_LOCK:
        engines = list(_POSTGRES_ENGINES.values())
        _POSTGRES_ENGINES.clear()
    for engine in engines:
        engine.dispose()


atexit.register(_dispose_postgres_engines)


def _postgres_engine(config):
    value = os.environ.get(config.connection_ref)
    if not value:
        raise StorageConfigurationError("The PostgreSQL connection_ref environment variable is not set")
    key = (config, value)
    with _ENGINE_LOCK:
        engine = _POSTGRES_ENGINES.get(key)
        if engine is not None:
            _POSTGRES_ENGINES.move_to_end(key)
            return engine
        engine = _new_postgres_engine(config, value)
        _POSTGRES_ENGINES[key] = engine
        # Bound idle configuration retention, not concurrent domain operations.
        while len(_POSTGRES_ENGINES) > 8:
            _, previous = _POSTGRES_ENGINES.popitem(last=False)
            previous.dispose()
        return engine


class Row(Mapping):
    """Mapping access for domain rows, with positional access for scalar queries."""
    __slots__ = ("_row", "_mapping")

    def __init__(self, row):
        self._row = row
        self._mapping = row._mapping

    def __getitem__(self, key):
        return self._row[key] if isinstance(key, (int, slice)) else self._mapping[key]

    def __iter__(self):
        return iter(self._mapping)

    def __len__(self):
        return len(self._row)


class Result:
    def __init__(self, cursor):
        self.cursor = cursor

    @property
    def rowcount(self):
        return self.cursor.rowcount if self.cursor is not None else 0

    @property
    def lastrowid(self):
        return self.cursor.lastrowid

    def fetchone(self):
        if self.cursor is None:
            return None
        row = self.cursor.fetchone()
        return Row(row) if row is not None else None

    def fetchall(self):
        return [Row(row) for row in self.cursor.fetchall()] if self.cursor is not None else []

    def __iter__(self):
        return (Row(row) for row in self.cursor)


def _engine(target):
    if target.storage.kind == "sqlite":
        return _sqlite_engine(target)
    return _postgres_engine(target.storage)


def _sqlite_engine(target, *, pooled=False):
    if str(target.local_path) != ":memory:":
        target.local_path.parent.mkdir(parents=True, exist_ok=True)
    create = ((lambda: leased_connect(connect_sqlite, target.local_path, timeout=5, check_same_thread=False))
              if pooled else (lambda: connect_sqlite(target.local_path, timeout=5,
                                                     check_same_thread=str(target.local_path) == ":memory:")))
    retained = SQLITE_RESEARCH_IDLE if target.domain == "research" else SQLITE_POOL_SIZE
    engine = sa.create_engine(sa.URL.create("sqlite+pysqlite", database=str(target.local_path)),
        isolation_level="AUTOCOMMIT", hide_parameters=True, creator=create,
        **({"poolclass": RetainedSQLitePool, "pool_size": retained, "max_overflow": -1}
           if pooled else {"poolclass": NullPool}))

    @sa.event.listens_for(engine, "connect")
    def configure(dbapi, _):
        dbapi.execute("PRAGMA foreign_keys=ON")
        if dbapi.execute("PRAGMA journal_mode").fetchone()[0] != "wal":
            with initialize_wal(target.local_path):
                if dbapi.execute("PRAGMA journal_mode").fetchone()[0] != "wal":
                    dbapi.execute("PRAGMA journal_mode=WAL")

    if str(target.local_path) != ":memory:":
        observe_identity(target.local_path, engine, pooled=pooled)
    return engine


def _pooled_sqlite_engine(target):
    return _sqlite_engine(target, pooled=True)


def _new_postgres_engine(config, value):
    try:
        import psycopg
    except ImportError:
        raise StorageConfigurationError("Install aros-research[postgres] for PostgreSQL storage") from None

    def create():
        try:
            parameters = psycopg.conninfo.conninfo_to_dict(value)
            parameters.setdefault("application_name", "aros-research")
            parameters.update(sslmode=config.tls_mode, connect_timeout=ceil(config.connect_timeout_ms / 1000),
                options=f"-c statement_timeout={config.operation_timeout_ms} -c lock_timeout={config.operation_timeout_ms}")
            if config.tls_ca_file:
                parameters["sslrootcert"] = config.tls_ca_file
            return psycopg.connect(**parameters, autocommit=True)
        except (psycopg.Error, ValueError):
            raise StorageConfigurationError("Could not open the configured PostgreSQL connection") from None

    return sa.create_engine("postgresql+psycopg://", creator=create, isolation_level="AUTOCOMMIT",
                            poolclass=QueuePool, pool_size=POSTGRES_POOL_SIZE, max_overflow=-1,
                            hide_parameters=True)


class Connection:
    def __init__(self, target: DatabaseTarget, *, migration=False):
        self.target = target
        self._source_lease = connection_lease(target.local_path) if target.storage.kind == "sqlite" else None
        if self._source_lease:
            self._source_lease.__enter__()
        try:
            self._shared_engine = current_engine(target, _pooled_sqlite_engine)
            self.engine = self._shared_engine if self._shared_engine is not None else _engine(target)
            self.dialect = self.engine.dialect.name
            self.connection = self.engine.connect() if self.dialect == "sqlite" else None
        except BaseException:
            if self._source_lease:
                self._source_lease.__exit__(None, None, None)
            raise
        self._closed = False
        self._session_depth = 0
        self._depth = 0
        self._owners = ()
        self._write = False
        self._rollback_only = False
        if self.dialect == "postgresql":
            try:
                if not migration and target.local_path.is_file() and target.local_path.stat().st_size:
                    with self.session():
                        if not self._source_imported():
                            raise StorageConfigurationError("Existing SQLite state requires explicit storage migration before selecting PostgreSQL")
            except BaseException:
                self.close()
                raise

    def _source_imported(self):
        schema = self.engine.dialect.identifier_preparer.quote_schema(self.target.schema)
        table = self.execute("SELECT to_regclass(:name)", {"name": schema + ".aros_storage_imports"}).fetchone()[0]
        if not table:
            return False
        path = self.target.local_path.resolve()
        if self.execute("SELECT 1 FROM aros_storage_imports WHERE source_path=:path", {"path": str(path)}).fetchone():
            return True
        # The receipt keeps its original path after a directory move. Only
        # the corresponding frozen source can use that receipt via an alias.
        fence = source_fence(path)
        if not fence or fence.get("namespace") != self.target.storage.namespace:
            return False
        return self.execute("SELECT 1 FROM aros_storage_imports WHERE cut_id=:cut AND source_path=:path",
                            {"cut": fence.get("cut_id"), "path": fence["source_path"]}).fetchone() is not None

    @property
    def in_transaction(self):
        if self.connection is None or self.connection.closed or self.connection.invalidated:
            return False
        driver = self.connection.connection.driver_connection
        return driver.in_transaction if self.dialect == "sqlite" else int(driver.info.transaction_status) in {2, 3}

    def sqlite_cell_bytes(self, table, column, rowid, offset, limit):
        """Use the current read transaction so the selected row and slice agree."""
        driver = self.connection.connection.driver_connection
        with driver.blobopen(table, column, rowid, readonly=True) as cell:
            size = len(cell)
            if offset >= size:
                return size, b""
            cell.seek(offset)
            return size, cell.read(limit)

    @contextmanager
    def session(self):
        """Keep one driver session for a transaction, lock or raw SQL consumer."""
        if self._closed:
            raise sa.exc.ResourceClosedError("The domain connection is closed")
        if self.dialect == "sqlite":
            yield self
            return
        outer = self._session_depth == 0
        if outer:
            for attempt in range(2):
                self.connection = self.engine.connect()
                try:
                    schema = self.engine.dialect.identifier_preparer.quote_schema(self.target.schema)
                    self.connection.execute(sa.text("SELECT set_config('search_path', :path, false)"),
                                            {"path": schema + ",pg_catalog"})
                    break
                except sa.exc.DBAPIError as error:
                    self.connection.close()
                    if attempt or not error.connection_invalidated:
                        raise
                except BaseException:
                    self.connection.close()
                    raise
        elif self.connection.invalidated:
            raise sa.exc.PendingRollbackError("The PostgreSQL session was lost; finish its owning scope")
        self._session_depth += 1
        try:
            yield self
        finally:
            self._session_depth -= 1
            if outer:
                try:
                    self._finish(False)
                finally:
                    self.connection.close()

    @property
    def row_factory(self):
        return Row

    @property
    def total_changes(self):
        if self.dialect != "sqlite":
            raise AttributeError("total_changes is a SQLite diagnostic, not domain state")
        return self.connection.connection.driver_connection.total_changes

    @row_factory.setter
    def row_factory(self, factory):
        if factory not in (sqlite3.Row, Row):
            raise ValueError("Domain connections provide mapping rows")

    def execute(self, statement, parameters=None):
        try:
            with self.session():
                if isinstance(statement, str) and self.dialect == "sqlite":
                    # SQLite accepts :name directly. Keep the driver statement
                    # stable across repeated calls inside the single writer.
                    if parameters is not None and not isinstance(parameters, dict):
                        parameters = dict(parameters) if isinstance(parameters, Mapping) else tuple(parameters)
                    cursor = self.connection.exec_driver_sql(statement, parameters)
                else:
                    if isinstance(statement, str):
                        if parameters is not None and not isinstance(parameters, Mapping):
                            raise ValueError("PostgreSQL operations require named parameters or SQLAlchemy expressions")
                        statement = sa.text(statement)
                    cursor = self.connection.execute(statement, parameters or {})
                return Result(cursor)
        except sa.exc.DBAPIError as error:
            if self.dialect == "sqlite":
                raise error.orig from None
            raise

    def executemany(self, statement, parameters):
        values = list(parameters)
        if not values:
            return Result(None)
        with self.session():
            if isinstance(statement, str) and not isinstance(values[0], Mapping):
                if self.dialect != "sqlite":
                    raise ValueError("PostgreSQL operations require named parameters")
                return Result(self.connection.exec_driver_sql(statement, values))
            return Result(self.connection.execute(sa.text(statement) if isinstance(statement, str) else statement, values))

    def executescript(self, script):
        if self.dialect != "sqlite":
            raise ValueError("PostgreSQL DDL requires an explicit versioned migration")
        if self.in_transaction:
            raise ValueError("SQLite executescript would implicitly commit the current transaction")
        self.connection.connection.driver_connection.executescript(script)

    def _finish(self, commit):
        if self.connection is None:
            return
        if not self.connection.closed and not self.connection.invalidated and self.in_transaction:
            self.connection.exec_driver_sql("COMMIT" if commit else "ROLLBACK")
        self.connection.commit() if commit else self.connection.rollback()

    def commit(self):
        if self._depth:
            raise ValueError("The owner transaction context owns commit")
        self._finish(True)

    def rollback(self):
        if self._depth:
            self._rollback_only = True
        self._finish(False)

    def close(self):
        self._closed = True
        try:
            self._finish(False)
        finally:
            try:
                if self.connection is not None:
                    self.connection.close()
                if self.dialect == "sqlite" and self._shared_engine is None:
                    self.engine.dispose()
            finally:
                if self._source_lease:
                    self._source_lease.__exit__(None, None, None)
                    self._source_lease = None

    @contextmanager
    def wait_for_turn(self, queue):
        """Leave the SQLite pool free while waiting outside a transaction."""
        if self._shared_engine is None or self.in_transaction or self._depth:
            with queue.turn():
                yield
            return
        self.connection.close()
        self.connection = None
        with queue.turn():
            self.connection = self.engine.connect()
            yield

    def _begin_queued_write(self, turn):
        # Share the configured busy timeout with SQLite if another process also writes.
        raw = self.connection.connection.driver_connection
        timeout = raw.execute("PRAGMA busy_timeout").fetchone()[0]
        start = monotonic()
        if not turn.wait(timeout / 1000):
            error = sqlite3.OperationalError("database is locked")
            error.sqlite_errorcode = sqlite3.SQLITE_BUSY
            error.sqlite_errorname = "SQLITE_BUSY"
            raise error
        remaining = max(0, timeout - int((monotonic() - start) * 1000))
        raw.execute(f"PRAGMA busy_timeout={remaining}")
        try:
            self.execute("BEGIN IMMEDIATE")
        finally:
            raw.execute(f"PRAGMA busy_timeout={timeout}")

    @contextmanager
    def transaction(self, *, write=False, owner=None, owners=()):
        keys = tuple(sorted(set((*owners, *((owner,) if owner is not None else ())))))
        if any(not isinstance(key, tuple) or len(key) != 2 or not all(isinstance(v, str) and v for v in key) for key in keys):
            raise ValueError("Transaction owners must be nonempty (kind, id) pairs")
        if self._depth:
            if write and not self._write or not set(keys) <= set(self._owners):
                raise ValueError("Nested transactions cannot widen their owner locks")
            self._depth += 1
            try:
                yield self
            except BaseException:
                self._rollback_only = True
                raise
            finally:
                self._depth -= 1
            return
        if self.in_transaction:
            raise ValueError("An unmanaged transaction is already active")
        if write and self.dialect == "postgresql" and not keys:
            raise ValueError("A PostgreSQL write transaction needs its domain owner")
        sqlite_write = write and self.dialect == "sqlite"
        writers = writer_turn(self.connection) if sqlite_write else nullcontext()
        with self.session(), writers as turn:
            try:
                if turn is not None:
                    self._begin_queued_write(turn)
                elif sqlite_write:
                    self.execute("BEGIN IMMEDIATE")
                elif not write and self.dialect == "postgresql":
                    self.execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                else:
                    self.execute("BEGIN")
                self._write, self._owners, self._rollback_only = write, keys, False
                self._depth = 1
                if write and self.dialect == "postgresql":
                    try:
                        for kind, ident in keys:
                            self.execute(pg_insert(OWNERS).values(kind=kind, id=ident).on_conflict_do_nothing())
                            self.execute(sa.select(OWNERS).where(OWNERS.c.kind == kind, OWNERS.c.id == ident).with_for_update()).fetchone()
                    except sa.exc.DBAPIError as error:
                        if getattr(error.orig, "sqlstate", None) != "57014":
                            raise
                        from .locks import OperationBusy
                        raise OperationBusy("Timed out waiting for the transaction owner") from error
                yield self
                if self._rollback_only:
                    raise RuntimeError("An inner owner transaction failed; all changes were rolled back")
                self._finish(True)
            except BaseException:
                self._finish(False)
                raise
            finally:
                self._depth, self._owners, self._write = 0, (), False


def connect(target: DatabaseTarget | str | Path, *, migration=False) -> Connection:
    return Connection(target if isinstance(target, DatabaseTarget) else DatabaseTarget(Path(target)), migration=migration)


@contextmanager
def transaction(target, *, write=False, owner=None, owners=()):
    db = connect(target)
    try:
        with db.transaction(write=write, owner=owner, owners=owners):
            yield db
    finally:
        db.close()
