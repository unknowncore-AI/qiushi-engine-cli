use aros_storage::{
    params, BackendConfig, Connection, OptionalExtension, PostgresConfig, Sql, StoreConfig,
    TlsMode, TransactionBehavior,
};
const DDL:Sql<'static>=Sql::new("fixture schema",
    "CREATE TABLE records(id TEXT PRIMARY KEY,payload TEXT NOT NULL,amount INTEGER,enabled INTEGER NOT NULL,bytes BLOB)",
    "CREATE TABLE records(id TEXT PRIMARY KEY,payload JSONB NOT NULL,amount BIGINT,enabled BOOLEAN NOT NULL,bytes BYTEA)");
const INSERT: Sql<'static> = Sql::new(
    "insert fixture",
    "INSERT INTO records VALUES(?1,?2,?3,?4,?5)",
    "INSERT INTO records VALUES($1,$2,$3,$4,$5)",
);
const READ: Sql<'static> = Sql::new(
    "read fixture",
    "SELECT payload,amount,enabled,bytes FROM records WHERE id=?1",
    "SELECT payload,amount,enabled,bytes FROM records WHERE id=$1",
);

fn semantics(connection: &mut Connection) {
    connection.execute_batch(DDL).unwrap();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    transaction
        .execute(
            INSERT,
            params![
                "committed",
                "{\"meaning\":42}",
                Some(42_u64),
                true,
                vec![0_u8, 255]
            ],
        )
        .unwrap();
    transaction.commit().unwrap();
    {
        let transaction = connection.transaction().unwrap();
        transaction
            .execute(
                INSERT,
                params!["rollback", "{}", None::<u64>, false, None::<Vec<u8>>],
            )
            .unwrap();
    }
    let missing = connection
        .query_row(READ, ["rollback"], |row| row.get::<_, String>(0))
        .optional()
        .unwrap();
    assert!(missing.is_none());
    let (body, amount, enabled, bytes): (String, Option<u64>, bool, Vec<u8>) = connection
        .query_row(READ, ["committed"], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["meaning"],
        42
    );
    assert_eq!(amount, Some(42));
    assert!(enabled);
    assert_eq!(bytes, [0, 255]);
}

#[test]
fn sqlite_uses_the_same_transaction_and_result_contract() {
    semantics(&mut Connection::open_in_memory().unwrap());
}

#[test]
fn transaction_contention_excludes_lost_sessions_and_unconfirmed_rollback() {
    use aros_storage::Error;
    let sqlite = |code| Error::Sqlite(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None));
    assert!(sqlite(rusqlite::ffi::SQLITE_BUSY).is_transaction_contention());
    assert!(sqlite(rusqlite::ffi::SQLITE_BUSY_SNAPSHOT).is_transaction_contention());
    assert!(!sqlite(rusqlite::ffi::SQLITE_LOCKED).is_transaction_contention());
    assert!(!sqlite(rusqlite::ffi::SQLITE_CONSTRAINT).is_transaction_contention());
    assert!(!Error::Rollback(Box::new(sqlite(rusqlite::ffi::SQLITE_BUSY))).is_transaction_contention());
    assert!(!Error::Unavailable("owner").is_transaction_contention());
    assert!(!Error::Timeout("commit").is_transaction_contention());
    for (code, retryable) in [("40001", true), ("40P01", true), ("55P03", true), ("57014", false), ("23505", false)] {
        assert_eq!(Error::Postgres { operation: "write", code: code.into() }.is_transaction_contention(), retryable);
    }
}

#[test]
fn sqlite_busy_commit_rolls_back_before_the_connection_is_reused() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("commit.sqlite");
    let mut writer = Connection::open_sqlite(&path).unwrap();
    writer.execute_batch(Sql::new("commit fixture",
        "PRAGMA journal_mode=DELETE; PRAGMA busy_timeout=1; CREATE TABLE values_(value INTEGER); INSERT INTO values_ VALUES(1)", "")).unwrap();
    let reader = rusqlite::Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN; SELECT value FROM values_").unwrap();
    let transaction = writer.transaction().unwrap();
    transaction.execute_batch(Sql::new("uncommitted value", "UPDATE values_ SET value=2", "")).unwrap();
    let error = transaction.commit().unwrap_err();
    assert!(error.is_transaction_contention(), "{error:?}");
    assert!(writer.is_usable());
    reader.execute_batch("ROLLBACK").unwrap();
    assert_eq!(reader.query_row("SELECT value FROM values_", [], |row| row.get::<_, u64>(0)).unwrap(), 1);
    let transaction = writer.transaction().unwrap();
    transaction.execute_batch(Sql::new("committed value", "UPDATE values_ SET value=3", "")).unwrap();
    transaction.commit().unwrap();
    assert_eq!(reader.query_row("SELECT value FROM values_", [], |row| row.get::<_, u64>(0)).unwrap(), 3);
}

#[test]
fn sqlite_busy_snapshot_requires_a_new_transaction() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("snapshot.sqlite");
    let mut owner = Connection::open_sqlite(&path).unwrap();
    owner.execute_batch(Sql::new("snapshot fixture", "CREATE TABLE values_(value INTEGER); INSERT INTO values_ VALUES(1)", "")).unwrap();
    let peer = Connection::open_sqlite(&path).unwrap();
    let transaction = owner.transaction().unwrap();
    let read = Sql::new("read fixture", "SELECT value FROM values_", "");
    assert_eq!(transaction.query_row(read, [], |row| row.get::<_, u64>(0)).unwrap(), 1);
    peer.execute_batch(Sql::new("concurrent write", "UPDATE values_ SET value=2", "")).unwrap();
    let increment = Sql::new("increment fixture", "UPDATE values_ SET value=value+1", "");
    let error = transaction.execute_batch(increment).unwrap_err();
    assert!(matches!(&error, aros_storage::Error::Sqlite(rusqlite::Error::SqliteFailure(error, _))
        if error.extended_code == rusqlite::ffi::SQLITE_BUSY_SNAPSHOT));
    assert!(error.is_transaction_contention());
    transaction.rollback().unwrap();
    let transaction = owner.transaction().unwrap();
    transaction.execute_batch(increment).unwrap();
    transaction.commit().unwrap();
    assert_eq!(owner.query_row(read, [], |row| row.get::<_, u64>(0)).unwrap(), 3);
}

fn snapshot_semantics(reader: &mut Connection, writer: &Connection) {
    let update = Sql::new("change during read", "UPDATE records SET amount=?1 WHERE id='committed'", "UPDATE records SET amount=$1 WHERE id='committed'");
    let snapshot = reader.snapshot_transaction().unwrap();
    assert_eq!(snapshot.query_row(READ, ["committed"], |row| row.get::<_,u64>(1)).unwrap(), 42);
    writer.execute(update, [43]).unwrap();
    assert_eq!(snapshot.query_row(READ, ["committed"], |row| row.get::<_,u64>(1)).unwrap(), 42);
    snapshot.commit().unwrap();
    assert_eq!(reader.query_row(READ, ["committed"], |row| row.get::<_,u64>(1)).unwrap(), 43);
    writer.execute(update, [42]).unwrap();
}

#[test]
fn sqlite_multi_query_snapshot_preserves_one_view_while_a_writer_commits() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("snapshots.sqlite");
    let mut writer = Connection::open_sqlite(&path).unwrap();
    semantics(&mut writer);
    let mut reader = Connection::open_sqlite(&path).unwrap();
    snapshot_semantics(&mut reader, &writer);
}

#[test]
fn concurrent_sqlite_first_opens_share_wal_without_blocking_initialized_readers() {
    use std::{sync::{Arc, Barrier, mpsc}, thread, time::Duration};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("concurrent.sqlite");
    let start = Arc::new(Barrier::new(32));
    let openers = (0..32).map(|index| {
        let path = path.clone();
        let start = start.clone();
        thread::spawn(move || {
            start.wait();
            let connection = Connection::open_sqlite(path)?;
            connection.execute_batch(Sql::new("initialize", "CREATE TABLE IF NOT EXISTS openers(id INTEGER)", ""))?;
            connection.execute(Sql::new("opened", "INSERT INTO openers VALUES(?1)", ""), [index])?;
            Ok::<_,aros_storage::Error>(connection)
        })
    }).collect::<Vec<_>>();
    let opened = openers.into_iter().map(|worker| worker.join().unwrap()).collect::<Result<Vec<_>,_>>();
    let mut connections = opened.expect("concurrent WAL initialization failed");
    let mut writer = connections.pop().unwrap();
    writer.execute_batch(Sql::new("fixture", "CREATE TABLE visible(value INTEGER); INSERT INTO visible VALUES(7)", "")).unwrap();
    let transaction = writer.transaction_with_behavior(TransactionBehavior::Immediate).unwrap();
    transaction.execute_batch(Sql::new("uncommitted", "UPDATE visible SET value=8", "")).unwrap();
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        let result = Connection::open_sqlite(path).and_then(|connection|
            connection.query_row(Sql::new("visible", "SELECT value FROM visible", ""), [], |row| row.get::<_,u64>(0)));
        send.send(result).unwrap();
    });
    let result = receive.recv_timeout(Duration::from_secs(2));
    transaction.rollback().unwrap();
    reader.join().unwrap();
    assert_eq!(result.expect("initialized reader waited for the writer").unwrap(), 7);
}

#[cfg(unix)]
#[path = "support/postgres.rs"]
mod fixture;

#[cfg(unix)]
fn repeated_reads(owner: &mut Connection, peer: &Connection) {
    const POLL: Sql<'static> = Sql::new("poll", "",
        "SELECT amount + 12 / $1::bigint, name FROM records, pg_prepared_statements WHERE id='committed' AND statement=current_query()");
    let read = |db: &Connection, divisor: i64| {
        let rows = db.query_repeated(POLL, [divisor]).unwrap();
        assert_eq!(rows.len(), 1);
        (rows[0].get::<_, i64>(0).unwrap(), rows[0].get::<_, String>(1).unwrap())
    };
    let (first, plan) = read(owner, 2);
    assert_eq!(first, 48);
    peer.execute_batch(Sql::new("external write", "", "UPDATE records SET amount=43 WHERE id='committed'")).unwrap();
    assert_eq!(read(owner, 3), (47, plan));
    peer.execute_batch(Sql::new("restore record", "", "UPDATE records SET amount=42 WHERE id='committed'")).unwrap();
    let tx = owner.transaction().unwrap();
    tx.execute_batch(Sql::new("switch schema", "", "SET LOCAL search_path TO storage_two")).unwrap();
    tx.execute_batch(Sql::new("local write", "", "UPDATE records SET amount=90 WHERE id='committed'")).unwrap();
    assert_eq!(read(&tx, 3).0, 94);
    for (divisor, state) in [(0, "22012"), (2, "25P02")] {
        let error = tx.query_repeated(POLL, [divisor]).err().unwrap();
        assert!(matches!(&error, aros_storage::Error::Postgres { code, .. } if code == state), "{error:?}");
    }
    tx.rollback().unwrap();
    assert_eq!(read(owner, 3).0, 46);
}

#[cfg(unix)]
#[test]
#[ignore = "starts an isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
fn postgres_normal_close_does_not_abandon_database_sessions() {
    let pg = fixture::Pg::launch();
    std::env::set_var(
        "AROS_STORAGE_CLOSE_TEST_DSN",
        format!("host=localhost port={} user=aros_fixture dbname=postgres", pg.port),
    );
    let config = PostgresConfig {
        connection_ref: "AROS_STORAGE_CLOSE_TEST_DSN".into(),
        tls_mode: TlsMode::Disable,
        tls_ca_file: None,
        connect_timeout_ms: 2000,
        operation_timeout_ms: 2000,
    };
    let observer = Connection::open_postgres(&config, "storage_close").unwrap();
    for _ in 0..32 {
        let connection = Connection::open_postgres(&config, "storage_close").unwrap();
        assert_eq!(connection.query_row(
            Sql::new("completed read", "", "SELECT 42::bigint"), [], |row| row.get::<_, i64>(0),
        ).unwrap(), 42);
        drop(connection);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        observer.execute_batch(Sql::new("refresh connection statistics", "", "SELECT pg_stat_clear_snapshot()"))
            .unwrap();
        let counts = observer.query_row(
            Sql::new("closed connection statistics", "",
                "SELECT sessions,sessions_abandoned,sessions_fatal FROM pg_stat_database WHERE datname=current_database()"),
            [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        ).unwrap();
        if counts.0 >= 32 {
            assert_eq!(counts.1, 0, "normal completion abandoned database sessions: {counts:?}");
            assert_eq!(counts.2, 0, "normal completion ended database sessions fatally: {counts:?}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "database statistics did not arrive: {counts:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
#[ignore = "starts an isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
fn postgres_tls_namespace_owner_and_connection_loss_are_real_boundaries() {
    let pg = fixture::Pg::launch();
    std::env::set_var(
        "AROS_STORAGE_TEST_DSN",
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: "storage_one".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: "AROS_STORAGE_TEST_DSN".into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 2000,
        }),
    };
    let local = pg.directory.path().join("must-not-create.sqlite");
    let mut owner = Connection::open(&local, &config).unwrap();
    owner.acquire_owner(0).unwrap();
    semantics(&mut owner);
    assert!(
        !local.exists(),
        "PostgreSQL is the sole selected state store"
    );
    let mut peer = Connection::open(&local, &config).unwrap();
    snapshot_semantics(&mut peer, &owner);
    {
        let transaction = owner.transaction().unwrap();
        let error = transaction.query_row(
            Sql::new("typed parameter", "", "SELECT $1::bigint"),
            ["invalid integer"],
            |row| row.get::<_, i64>(0),
        ).unwrap_err();
        assert!(matches!(error, aros_storage::Error::PostgresClient { .. }), "{error:?}");
        assert!(error.to_string().contains("serializing parameter 0"));
        assert_eq!(transaction.query_row(READ, ["committed"], |row| row.get::<_, u64>(1)).unwrap(), 42);
        transaction.commit().unwrap();
    }
    assert!(owner.session_health().is_alive());
    assert!(owner.is_usable());
    {
        let held = peer.transaction().unwrap();
        held.execute_batch(Sql::new("hold row", "", "UPDATE records SET amount=43 WHERE id='committed'")).unwrap();
        let transaction = owner.transaction().unwrap();
        transaction.execute_batch(Sql::new("short lock wait", "", "SET LOCAL lock_timeout='20ms'")).unwrap();
        let error = transaction.execute_batch(Sql::new("contended row", "", "UPDATE records SET amount=44 WHERE id='committed'")).unwrap_err();
        assert!(matches!(&error, aros_storage::Error::Postgres { code, .. } if code == "55P03"), "{error:?}");
        assert!(error.is_transaction_contention());
        transaction.rollback().unwrap();
        held.rollback().unwrap();
    }
    {
        let transaction = owner.snapshot_transaction().unwrap();
        assert_eq!(transaction.query_row(READ, ["committed"], |row| row.get::<_, u64>(1)).unwrap(), 42);
        peer.execute_batch(Sql::new("concurrent row", "", "UPDATE records SET amount=43 WHERE id='committed'")).unwrap();
        let error = transaction.execute_batch(Sql::new("snapshot row", "", "UPDATE records SET amount=44 WHERE id='committed'")).unwrap_err();
        assert!(matches!(&error, aros_storage::Error::Postgres { code, .. } if code == "40001"), "{error:?}");
        assert!(error.is_transaction_contention());
        transaction.rollback().unwrap();
        owner.execute_batch(Sql::new("restore row", "", "UPDATE records SET amount=42 WHERE id='committed'")).unwrap();
    }
    {
        peer.execute(INSERT, params!["serializable-other", "{}", 1, false, None::<Vec<u8>>]).unwrap();
        let first = owner.transaction().unwrap();
        let second = peer.transaction().unwrap();
        for transaction in [&first, &second] {
            transaction.execute_batch(Sql::new("serializable fixture", "", "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")).unwrap();
            transaction.query(Sql::new("shared predicate", "", "SELECT amount FROM records"), []).unwrap();
        }
        first.execute_batch(Sql::new("first serializable write", "", "UPDATE records SET amount=43 WHERE id='committed'")).unwrap();
        second.execute_batch(Sql::new("second serializable write", "", "UPDATE records SET amount=2 WHERE id='serializable-other'")).unwrap();
        first.commit().unwrap();
        let error = second.commit().unwrap_err();
        assert!(matches!(&error, aros_storage::Error::Postgres { code, .. } if code == "40001"), "{error:?}");
        assert!(error.is_transaction_contention());
        assert!(peer.is_usable());
        owner.execute_batch(Sql::new("restore serializable rows", "", "UPDATE records SET amount=42 WHERE id='committed'; DELETE FROM records WHERE id='serializable-other'")).unwrap();
    }
    assert!(owner.is_usable());
    assert!(owner.session_health().is_alive());
    assert!(matches!(
        peer.acquire_owner(0),
        Err(aros_storage::Error::AlreadyOwned)
    ));
    assert_eq!(
        peer.query_row(READ, ["committed"], |row| row.get::<_, u64>(1))
            .unwrap(),
        42
    );
    let mut other = Connection::open(
        &local,
        &StoreConfig {
            namespace: "storage_two".into(),
            ..config.clone()
        },
    )
    .unwrap();
    other.acquire_owner(0).unwrap();
    semantics(&mut other);
    repeated_reads(&mut owner, &peer);
    let BackendConfig::Postgres(settings) = &config.backend else { unreachable!() };
    let settings = PostgresConfig { operation_timeout_ms: 100, ..settings.clone() };
    peer.execute_batch(Sql::new("hold namespace initialization", "", "SELECT pg_advisory_lock(hashtextextended('aros-storage:storage_init_failure',0))")).unwrap();
    let error = Connection::open_postgres(&settings, "storage_init_failure")
        .err().expect("namespace initialization timeout");
    assert!(matches!(error, aros_storage::Error::Timeout("namespace initialization")), "{error:?}");
    assert_eq!(peer.query_row(READ, ["committed"], |row| row.get::<_, u64>(1)).unwrap(), 42);
    peer.execute_batch(Sql::new("release namespace initialization", "", "SELECT pg_advisory_unlock(hashtextextended('aros-storage:storage_init_failure',0))")).unwrap();
    let initialized = Connection::open_postgres(&settings, "storage_init_failure").unwrap();
    initialized.acquire_owner(0).unwrap();
    drop(initialized);
    let deadline = Connection::open_postgres(&settings, "storage_timeout").unwrap();
    deadline.acquire_owner(0).unwrap();
    deadline.execute_batch(Sql::new("client deadline fixture", "", "SET statement_timeout=0")).unwrap();
    let error = deadline.query(Sql::new("slow read", "", "SELECT pg_sleep(1)"), []).err().expect("read timeout");
    assert!(matches!(error, aros_storage::Error::Timeout("slow read")), "{error:?}");
    assert!(!deadline.session_health().is_alive());
    assert!(!deadline.is_usable());
    drop(deadline);
    let replacement = Connection::open_postgres(&settings, "storage_timeout").unwrap();
    let released_by = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while let Err(error) = replacement.acquire_owner(0) {
        assert!(matches!(error, aros_storage::Error::AlreadyOwned)
            && std::time::Instant::now() < released_by, "{error:?}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(owner);
    peer.acquire_owner(0).unwrap();
    pg.stop();
    assert!(peer
        .query_row(READ, ["committed"], |row| row.get::<_, String>(0))
        .is_err());
    pg.start();
    assert!(
        peer.query_row(READ, ["committed"], |row| row.get::<_, String>(0))
            .is_err(),
        "old owner must stay fenced after DB restart"
    );
    let recovered = Connection::open(&local, &config).unwrap();
    recovered.acquire_owner(0).unwrap();
    assert_eq!(
        recovered
            .query_row(READ, ["committed"], |row| row.get::<_, u64>(1))
            .unwrap(),
        42
    );
}
