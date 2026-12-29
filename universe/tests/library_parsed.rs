use aros_universe::{Error, Request, Store, StoreConfig};
use serde_json::{json, Value};

fn run(store: &mut Store, value: Value) -> Result<Value, Error> {
    store.execute(serde_json::from_value::<Request>(value).unwrap())
}
fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"research"})
}
fn publish(
    store: &mut Store,
    id: &str,
    kind: &str,
    owner: Value,
    metadata: Value,
    sources: Value,
) -> Value {
    run(store, json!({"op":"publish","command_id":id,"object_id":id,"scope":owner,
        "kind":kind,"title":id,"text":"boundaryterm retained content","metadata":metadata,"sources":sources})).unwrap()
}
fn update(reference: &Value, command: &str, owner: Value, revision: u64, favorite: bool) -> Value {
    json!({"op":"library_update","scope":owner,"ref":reference,"command_id":command,
        "expected_revision":revision,"favorite":favorite})
}

fn parsed_owner_boundary(store: &mut Store) {
    let original = publish(store, "source", "material", scope(), json!({}), json!([]));
    let part = publish(
        store,
        "part",
        "representation_part",
        scope(),
        json!({"material_ref":original["ref"]}),
        json!([]),
    );
    let representation = publish(
        store,
        "representation",
        "representation",
        scope(),
        json!({}),
        json!([{"ref":original["ref"]}]),
    );
    let current = run(
        store,
        json!({"op":"library_read","scope":scope(),"ref":part["ref"]}),
    )
    .unwrap();
    assert_eq!(current["ref"], original["ref"]);
    let command = update(&part["ref"], "favorite-part", scope(), 0, true);
    let favorite = run(store, command.clone()).unwrap();
    assert_eq!(favorite["ref"], original["ref"]);
    assert_eq!(favorite["library"]["revision"], 1);
    assert_eq!(run(store, command).unwrap(), favorite);
    assert_eq!(
        run(
            store,
            json!({"op":"library_read","scope":scope(),"ref":representation["ref"]})
        )
        .unwrap(),
        favorite
    );
    let found = run(
        store,
        json!({"op":"find","scope":scope(),"kind":"material","library_filter":{"favorite":true}}),
    )
    .unwrap();
    assert_eq!(found["items"][0]["ref"], original["ref"]);
    let selected = run(store,json!({"op":"select","scope":scope(),"refs":[part["ref"]],"library_filter":{"favorite":true}})).unwrap();
    assert_eq!(selected["items"][0]["ref"], part["ref"]);
    let read = run(
        store,
        json!({"op":"read","scope":scope(),"ref":part["ref"]}),
    )
    .unwrap();
    assert_eq!(read["object"]["ref"], part["ref"]);
    assert_eq!(read["text"], "boundaryterm retained content");
    assert_eq!(
        read["object"]["library"]["revision"], 0,
        "source state is not copied into the parsed object"
    );
    let updated = run(
        store,
        update(
            &representation["ref"],
            "unfavorite-representation",
            scope(),
            1,
            false,
        ),
    )
    .unwrap();
    assert_eq!(updated["ref"], original["ref"]);
    assert_eq!(updated["library"]["revision"], 2);

    let project = json!({"user_id":"owner","workspace_id":"research","project_id":"project"});
    let project_part = publish(
        store,
        "project-part",
        "representation_part",
        project.clone(),
        json!({"material_ref":original["ref"]}),
        json!([]),
    );
    assert_eq!(
        run(
            store,
            json!({"op":"library_read","scope":project,"ref":project_part["ref"]})
        )
        .unwrap(),
        updated
    );
    assert!(matches!(
        run(
            store,
            update(
                &project_part["ref"],
                "wrong-owner",
                project.clone(),
                2,
                true
            )
        ),
        Err(Error::NotFound)
    ));
    let correct = run(
        store,
        update(&project_part["ref"], "actual-owner", scope(), 2, true),
    )
    .unwrap();
    assert_eq!(correct["ref"], original["ref"]);
    assert_eq!(correct["scope"], scope());
    assert_eq!(
        correct["library"]["revision"], 3,
        "the denied attempt made no mutation"
    );
    let other_project =
        json!({"user_id":"owner","workspace_id":"research","project_id":"other-project"});
    assert!(matches!(
        run(
            store,
            update(
                &project_part["ref"],
                "invisible-input",
                other_project,
                3,
                false
            )
        ),
        Err(Error::NotFound)
    ));
    let revised = json!({"op":"publish","command_id":"revise","object_id":"source","scope":scope(),
        "kind":"material","title":"Source revision","text":"Revised source bytes","expected_version":original["ref"]["version_id"]});
    let latest = run(store, revised).unwrap();
    assert_eq!(
        run(
            store,
            json!({"op":"library_read","scope":scope(),"ref":part["ref"]})
        )
        .unwrap()["ref"],
        latest["ref"]
    );

    let private_scope = json!({"user_id":"stranger","workspace_id":"research"});
    let private = publish(
        store,
        "private",
        "material",
        private_scope,
        json!({}),
        json!([]),
    );
    let forged = publish(
        store,
        "invisible-source",
        "representation_part",
        scope(),
        json!({"material_ref":private["ref"]}),
        json!([]),
    );
    assert!(matches!(
        run(
            store,
            json!({"op":"library_read","scope":scope(),"ref":forged["ref"]})
        ),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        run(
            store,
            update(&forged["ref"], "invisible-owner", scope(), 0, true)
        ),
        Err(Error::NotFound)
    ));
}

#[test]
fn parsed_library_owner_sqlite() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), Some("boundary")).unwrap();
    parsed_owner_boundary(&mut store);
}

#[cfg(unix)]
#[path = "../../crates/storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[test]
#[ignore = "requires the existing isolated PostgreSQL fixture toolchain"]
fn parsed_library_owner_postgres() {
    use aros_storage::{BackendConfig, PostgresConfig, TlsMode};
    let pg = postgres::Pg::launch();
    let connection_ref = format!("AROS_LIBRARY_BOUNDARY_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(
        &connection_ref,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: "library_boundary".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref,
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 5000,
            operation_timeout_ms: 10000,
        }),
    };
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), Some("boundary"), &config).unwrap();
    parsed_owner_boundary(&mut store);
}
