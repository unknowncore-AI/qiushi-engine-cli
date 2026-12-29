use aros_universe::{Error, Request, Store, StoreConfig};
use serde_json::{json, Value};
use std::path::Path;

fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"research"})
}
fn execute(store: &mut Store, value: Value) -> Result<Value, Error> {
    store.execute(serde_json::from_value::<Request>(value).unwrap())
}
fn run(store: &mut Store, value: Value) -> Value {
    execute(store, value).unwrap()
}
fn publication(id: &str, kind: &str, text: &str) -> Value {
    json!({"op":"publish","scope":scope(),"command_id":id,"object_id":id,
        "kind":kind,"title":id,"text":text})
}
fn update(reference: &Value, command: &str, patch: Value) -> Value {
    let mut value =
        json!({"op":"library_update","scope":scope(),"ref":reference,"command_id":command});
    value
        .as_object_mut()
        .unwrap()
        .extend(patch.as_object().unwrap().clone());
    value
}
fn items(page: &Value) -> Vec<Value> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["ref"].clone())
        .collect()
}

/// The same native requests exercise organization and actual database queries
/// on both backends. Content/history assertions use the retained exact refs.
fn exercise(store: &mut Store) -> Value {
    let original = run(
        store,
        publication("original", "material", "Immutable source bytes."),
    );
    assert_eq!(
        original["library"],
        json!({"revision":0,"state":"active","favorite":false,"labels":[],"updated_at_ms":0})
    );
    let mut parsed_request = publication(
        "parsed-part",
        "representation_part",
        "libraryneedle spectrum evidence",
    );
    parsed_request["metadata"] = json!({"material_ref":original["ref"],"start":0,"end":35});
    let parsed = run(store, parsed_request);
    let mut source_request = publication("first-link", "note", "libraryneedle spectrum evidence");
    source_request["relations"] = json!([{"predicate":"cites","target":original["ref"]}]);
    let first_link = run(store, source_request);
    let mut archive_request =
        publication("archived-note", "note", "libraryneedle spectrum evidence");
    archive_request["relations"] = json!([{"predicate":"cites","target":original["ref"]}]);
    let archived = run(store, archive_request);
    let ordinary = run(
        store,
        publication("ordinary", "note", "libraryneedle spectrum evidence"),
    );

    let favorite_command = update(
        &original["ref"],
        "favorite-source",
        json!({
        "expected_revision":0,"favorite":true,"labels":[" optics ","物理","optics"]}),
    );
    let favorite = run(store, favorite_command.clone());
    assert_eq!(favorite["ref"], original["ref"]);
    assert_eq!(favorite["sha256"], original["sha256"]);
    assert_eq!(favorite["library"]["revision"], 1);
    assert_eq!(favorite["library"]["labels"], json!(["optics", "物理"]));
    assert!(favorite["library"]["updated_at_ms"].as_u64().unwrap() > 0);
    assert_eq!(run(store, favorite_command.clone()), favorite);
    assert!(matches!(
        execute(
            store,
            update(
                &original["ref"],
                "stale",
                json!({"expected_revision":0,"state":"trashed"})
            )
        ),
        Err(Error::Conflict(_))
    ));
    let mut collision = favorite_command.clone();
    collision["favorite"] = json!(false);
    assert!(matches!(execute(store, collision), Err(Error::Conflict(_))));
    run(
        store,
        update(
            &archived["ref"],
            "archive-note",
            json!({"state":"archived","favorite":true,"labels":["optics","物理"]}),
        ),
    );
    run(
        store,
        update(&first_link["ref"], "trash-link", json!({"state":"trashed"})),
    );
    let filter = json!({"favorite":true,"labels":["optics","物理"]});
    let found = run(
        store,
        json!({"op":"find","scope":scope(),"kind":"material","library_filter":filter,"limit":1}),
    );
    assert_eq!(items(&found), vec![original["ref"].clone()]);
    assert_eq!(found["index_coverage"]["objects"], 1);
    let found = run(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation_part","query":"libraryneedle","library_filter":filter,"limit":1}),
    );
    assert_eq!(
        items(&found),
        vec![parsed["ref"].clone()],
        "parsed search uses its original's favorite/labels"
    );

    for query in ["", "libraryneedle"] {
        let request = json!({"op":"find","scope":scope(),"kind":"note","query":query,"limit":1});
        let mut page = run(store, request.clone());
        let mut found = items(&page);
        while !page["next_cursor"].is_null() {
            let mut next = request.clone();
            next["cursor"] = page["next_cursor"].clone();
            page = run(store, next);
            found.extend(items(&page));
        }
        assert_eq!(found.len(), 2, "trash filtering precedes find limits");
        assert!(found.contains(&archived["ref"]) && found.contains(&ordinary["ref"]));
    }
    let discover = json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":filter,"limit":1});
    let mut page = run(store, discover.clone());
    let mut found = vec![page["items"][0]["object"]["ref"].clone()];
    assert!(!page["next_cursor"].is_null());
    let mut changed_filter = discover.clone();
    changed_filter["cursor"] = page["next_cursor"].clone();
    changed_filter["library_filter"]["favorite"] = json!(false);
    assert!(matches!(
        execute(store, changed_filter),
        Err(Error::Invalid(_))
    ));
    while !page["next_cursor"].is_null() {
        let mut next = discover.clone();
        next["cursor"] = page["next_cursor"].clone();
        page = run(store, next);
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        found.push(page["items"][0]["object"]["ref"].clone());
    }
    assert_eq!(found.len(), 2);
    assert!(found.contains(&original["ref"]) && found.contains(&archived["ref"]));
    let active = run(
        store,
        json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":{"state":"active","favorite":true}}),
    );
    assert_eq!(active["items"][0]["object"]["ref"], original["ref"]);
    assert_eq!(active["items"].as_array().unwrap().len(), 1);
    let archived_only = run(
        store,
        json!({"op":"find","scope":scope(),"library_filter":{"state":"archived"}}),
    );
    assert_eq!(items(&archived_only), vec![archived["ref"].clone()]);
    let no_labels = run(
        store,
        json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":{"labels":["optics","absent"]}}),
    );
    assert!(items(&no_labels).is_empty(), "labels are all-of");
    let nonfavorite = run(
        store,
        json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":{"favorite":false}}),
    );
    assert_eq!(nonfavorite["items"][0]["object"]["ref"], ordinary["ref"]);
    assert_eq!(nonfavorite["items"].as_array().unwrap().len(), 1);
    assert!(matches!(
        execute(
            store,
            json!({"op":"find","scope":scope(),"library_filter":{"state":"unknown"}})
        ),
        Err(Error::Invalid(_))
    ));

    let candidates = json!([
        first_link["ref"],
        original["ref"],
        parsed["ref"],
        archived["ref"],
        ordinary["ref"]
    ]);
    let selected = run(
        store,
        json!({"op":"select","scope":scope(),"refs":candidates,"library_filter":filter}),
    );
    assert_eq!(
        items(&selected),
        vec![
            original["ref"].clone(),
            parsed["ref"].clone(),
            archived["ref"].clone()
        ]
    );
    let incoming = run(
        store,
        json!({"op":"related","scope":scope(),"ref":original["ref"],"direction":"in","limit":1}),
    );
    assert_eq!(incoming["items"].as_array().unwrap().len(), 1);
    assert_eq!(incoming["items"][0]["subject"], archived["ref"]);
    assert!(
        incoming["next_cursor"].is_null(),
        "trashed incoming subject does not consume the page"
    );
    for direction in ["out", "both"] {
        let outgoing = run(
            store,
            json!({"op":"related","scope":scope(),"ref":first_link["ref"],"direction":direction}),
        );
        assert_eq!(
            outgoing["items"].as_array().unwrap().len(),
            1,
            "retained outgoing provenance stays readable"
        );
    }
    let trashed = run(
        store,
        update(
            &original["ref"],
            "trash-source",
            json!({"expected_revision":1,"state":"trashed"}),
        ),
    );
    assert_eq!(trashed["library"]["favorite"], true);
    assert_eq!(trashed["library"]["labels"], favorite["library"]["labels"]);
    assert_eq!(
        run(store, favorite_command),
        favorite,
        "replay returns its committed result after newer mutations"
    );
    let hidden = run(
        store,
        json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":filter}),
    );
    assert_eq!(hidden["items"].as_array().unwrap().len(), 1);
    assert_eq!(hidden["items"][0]["object"]["ref"], archived["ref"]);
    let selected = run(
        store,
        json!({"op":"select","scope":scope(),"refs":candidates}),
    );
    assert_eq!(
        items(&selected),
        vec![archived["ref"].clone(), ordinary["ref"].clone()]
    );
    let hidden_parts = run(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation_part","query":"libraryneedle"}),
    );
    assert!(items(&hidden_parts).is_empty());
    let trash = run(
        store,
        json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":{"state":"trashed"}}),
    );
    let refs: Vec<_> = trash["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["object"]["ref"].clone())
        .collect();
    assert_eq!(refs.len(), 2);
    assert!(refs.contains(&original["ref"]) && refs.contains(&first_link["ref"]));
    let all = run(
        store,
        json!({"op":"discover","scope":scope(),"query":"libraryneedle","library_filter":{"state":"all"}}),
    );
    assert_eq!(all["items"].as_array().unwrap().len(), 4);
    let old_read = run(
        store,
        json!({"op":"read","scope":scope(),"ref":original["ref"]}),
    );
    assert_eq!(old_read["text"], "Immutable source bytes.");
    assert_eq!(old_read["object"]["library"]["state"], "trashed");
    let history = run(
        store,
        json!({"op":"history","scope":scope(),"object_id":"original"}),
    );
    assert_eq!(
        items(&history),
        vec![original["ref"].clone()],
        "organization never publishes new content"
    );

    let mut revise = publication("original", "material", "Second retained source version.");
    revise["command_id"] = json!("revise-source");
    revise["expected_version"] = original["ref"]["version_id"].clone();
    let revised = run(store, revise);
    assert_eq!(
        revised["library"], trashed["library"],
        "state follows the stable object identity"
    );
    let current = run(
        store,
        json!({"op":"library_read","scope":scope(),"ref":original["ref"]}),
    );
    assert_eq!(current["ref"], revised["ref"]);
    let restore_command = update(
        &original["ref"],
        "restore-source",
        json!({"expected_revision":2,"state":"active"}),
    );
    let restored = run(store, restore_command.clone());
    assert_eq!(restored["ref"], revised["ref"]);
    assert_eq!(restored["sha256"], revised["sha256"]);
    assert_eq!(restored["library"]["revision"], 3);
    assert_eq!(run(store, restore_command), restored);
    let old_read = run(
        store,
        json!({"op":"read","scope":scope(),"ref":original["ref"]}),
    );
    assert_eq!(old_read["object"]["sha256"], original["sha256"]);
    assert_eq!(old_read["object"]["library"], restored["library"]);
    let history = run(
        store,
        json!({"op":"history","scope":scope(),"object_id":"original"}),
    );
    assert_eq!(
        items(&history),
        vec![revised["ref"].clone(), original["ref"].clone()]
    );

    let project = json!({"user_id":"owner","workspace_id":"research","project_id":"project"});
    assert_eq!(
        run(
            store,
            json!({"op":"library_read","scope":project,"ref":original["ref"]})
        ),
        restored
    );
    let mut unauthorized = update(
        &original["ref"],
        "project-mutation",
        json!({"favorite":false}),
    );
    unauthorized["scope"] = project.clone();
    assert!(matches!(execute(store, unauthorized), Err(Error::NotFound)));
    let mut project_request = publication("project-owned", "note", "Scoped evidence.");
    project_request["scope"] = project;
    let owned = run(store, project_request);
    assert!(run(
        store,
        json!({"op":"library_read","scope":scope(),"ref":owned["ref"]})
    )
    .is_object());
    assert!(matches!(
        execute(
            store,
            update(&owned["ref"], "userwide-mutation", json!({"favorite":true}))
        ),
        Err(Error::NotFound)
    ));
    let foreign_scope = json!({"user_id":"stranger","workspace_id":"research"});
    assert!(matches!(
        execute(
            store,
            json!({"op":"library_read","scope":foreign_scope,"ref":original["ref"]})
        ),
        Err(Error::NotFound)
    ));
    let mut unauthorized = update(
        &original["ref"],
        "foreign-mutation",
        json!({"favorite":false}),
    );
    unauthorized["scope"] = foreign_scope.clone();
    assert!(matches!(execute(store, unauthorized), Err(Error::NotFound)));

    let mut private_request =
        publication("private-material", "material", "Private retained bytes.");
    private_request["scope"] = foreign_scope.clone();
    let private = run(store, private_request);
    let mut dangling = publication("untrusted-part", "representation_part", "privateneedle");
    dangling["metadata"] = json!({"material_ref":private["ref"]});
    let dangling = run(store, dangling);
    assert!(matches!(execute(store, update(&dangling["ref"], "favorite-untrusted-part", json!({"favorite":true}))), Err(Error::NotFound)));
    let found = run(
        store,
        json!({"op":"find","scope":scope(),"query":"privateneedle","library_filter":{"state":"all"}}),
    );
    assert!(
        items(&found).is_empty(),
        "source metadata does not grant library visibility"
    );
    let private_read = run(
        store,
        json!({"op":"library_read","scope":foreign_scope,"ref":private["ref"]}),
    );
    assert_eq!(
        private_read["library"]["revision"], 0,
        "a parsed object does not grant access to an invisible source owner"
    );
    restored
}

fn rollback(store: &mut Store, root: &Path, storage: &StoreConfig, object: &Value) {
    use aros_storage::{Connection, Sql};
    let db = Connection::open(root.join("universe.sqlite3"), &storage.domain("universe")).unwrap();
    db.execute_batch(Sql::new("fixture command failure",
        "CREATE TRIGGER library_failure BEFORE INSERT ON commands WHEN NEW.command_id='fail-library' BEGIN SELECT RAISE(ABORT,'fixture failure'); END;",
        "CREATE FUNCTION reject_library_command() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.command_id='fail-library' THEN RAISE EXCEPTION 'fixture failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER library_failure BEFORE INSERT ON commands FOR EACH ROW EXECUTE FUNCTION reject_library_command();")).unwrap();
    let command = update(
        &object["ref"],
        "fail-library",
        json!({"expected_revision":3,"state":"trashed"}),
    );
    assert!(execute(store, command.clone()).is_err());
    assert_eq!(
        run(
            store,
            json!({"op":"library_read","scope":scope(),"ref":object["ref"]})
        ),
        *object
    );
    db.execute_batch(Sql::new(
        "remove fixture failure",
        "DROP TRIGGER library_failure",
        "DROP TRIGGER library_failure ON commands; DROP FUNCTION reject_library_command()",
    ))
    .unwrap();
    assert_eq!(
        run(store, command)["library"]["revision"],
        4,
        "failed receipt rolls back the mutation"
    );
}

#[test]
fn library_identity_filters_and_rollback_sqlite() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), Some("library-node")).unwrap();
    // Schema 8 has immutable content/indexes but no library owner yet.
    drop(store);
    let db = rusqlite::Connection::open(root.path().join("universe.sqlite3")).unwrap();
    db.execute_batch("DROP TABLE object_library; PRAGMA user_version=8")
        .unwrap();
    drop(db);
    store = Store::open(root.path(), None).unwrap();
    let object = exercise(&mut store);
    drop(store);
    let mut store = Store::open(root.path(), None).unwrap();
    assert_eq!(
        run(
            &mut store,
            json!({"op":"library_read","scope":scope(),"ref":object["ref"]})
        ),
        object
    );
    let bundle = run(
        &mut store,
        json!({"op":"export_bundle","scope":scope(),"refs":[object["ref"]],"destination":root.path().join("source.tar")}),
    );
    let mut receiver = Store::open(root.path().join("receiver"), Some("receiver")).unwrap();
    let destination_scope = scope();
    run(
        &mut receiver,
        json!({"op":"import_bundle","scope":destination_scope,"command_id":"receive",
        "source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]}),
    );
    let received = run(
        &mut receiver,
        json!({"op":"library_read","scope":destination_scope,"ref":object["ref"]}),
    );
    assert_eq!(received["ref"], object["ref"]);
    assert_eq!(received["sha256"], object["sha256"]);
    assert_eq!(received["library"]["revision"], 0);
    assert_eq!(
        received["library"]["favorite"], false,
        "explicit exchange does not copy personal organization into a recipient"
    );
    rollback(&mut store, root.path(), &StoreConfig::default(), &object);
}

#[cfg(unix)]
#[path = "../../crates/storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[test]
#[ignore = "requires the existing isolated PostgreSQL fixture toolchain"]
fn library_identity_filters_transactions_and_migration_postgres() {
    use aros_storage::{BackendConfig, Connection, PostgresConfig, Sql, TlsMode};
    let pg = postgres::Pg::launch();
    let connection_ref = format!("AROS_LIBRARY_TEST_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(
        &connection_ref,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: "library_test".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: connection_ref.clone(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 5000,
            operation_timeout_ms: 10000,
        }),
    };
    Connection::open("", &config.domain("fixture")).unwrap().execute_batch(Sql::new("UTF8 fixture database", "",
        "CREATE DATABASE library_fixture ENCODING 'UTF8' LC_COLLATE 'C.UTF-8' LC_CTYPE 'C.UTF-8' TEMPLATE template0")).unwrap();
    std::env::set_var(
        &connection_ref,
        format!(
            "host=localhost port={} user=aros_fixture dbname=library_fixture",
            pg.port
        ),
    );
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), Some("library-node"), &config).unwrap();
    drop(store);
    Connection::open(
        root.path().join("universe.sqlite3"),
        &config.domain("universe"),
    )
    .unwrap()
    .execute_batch(Sql::new(
        "schema 8 library upgrade",
        "",
        "DROP TABLE object_library; UPDATE settings SET value='8' WHERE key='aros.catalog_schema'",
    ))
    .unwrap();
    store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let object = exercise(&mut store);
    rollback(&mut store, root.path(), &config, &object);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let writers: Vec<_> = (0..2)
        .map(|i| {
            let (config, root, reference, barrier) = (
                config.clone(),
                root.path().to_owned(),
                object["ref"].clone(),
                barrier.clone(),
            );
            std::thread::spawn(move || {
                let mut store = Store::open_with_storage(root, None, &config).unwrap();
                barrier.wait();
                execute(
                    &mut store,
                    update(
                        &reference,
                        &format!("race-{i}"),
                        json!({"expected_revision":4,"state":"active"}),
                    ),
                )
            })
        })
        .collect();
    let results: Vec<_> = writers
        .into_iter()
        .map(|writer| writer.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(Error::Conflict(_))))
            .count(),
        1
    );

    let source = tempfile::tempdir().unwrap();
    let mut sqlite = Store::open(source.path(), Some("migrated-library")).unwrap();
    let original = run(
        &mut sqlite,
        publication("migration-source", "material", "Retained migration bytes."),
    );
    let command = update(
        &original["ref"],
        "migration-library",
        json!({"state":"archived","favorite":true,"labels":["continuity"]}),
    );
    let expected = run(&mut sqlite, command.clone());
    let mut migrated = config.clone();
    migrated.namespace = "library_migration".into();
    let receipt = Store::migrate_sqlite_to_postgres(source.path(), &migrated).unwrap();
    assert_eq!(receipt.catalog_schema, 10);
    assert_eq!(receipt.rows["object_library"], 1);
    let mut target = Store::open_with_storage(source.path(), None, &migrated).unwrap();
    assert_eq!(run(&mut target, command), expected);
    assert_eq!(
        run(
            &mut target,
            json!({"op":"library_read","scope":scope(),"ref":original["ref"]})
        ),
        expected
    );
    let restored = run(
        &mut target,
        update(
            &original["ref"],
            "restore-migrated",
            json!({"expected_revision":1,"state":"active"}),
        ),
    );
    assert_eq!(restored["ref"], original["ref"]);
    assert_eq!(restored["sha256"], original["sha256"]);
    assert_eq!(
        Store::migrate_sqlite_to_postgres(source.path(), &migrated).unwrap(),
        receipt
    );
}
