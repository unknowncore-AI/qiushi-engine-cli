use aros_universe::{Error, Request, Scope, Store, TransferMode, TransferRequest};
use serde_json::{json, Value};
use std::{fs, io::Write, path::Path};

#[cfg(unix)]
#[path = "../../crates/storage/tests/support/postgres.rs"]
mod postgres;

fn run(store: &mut Store, request: Value) -> Value {
    store
        .execute(serde_json::from_value::<Request>(request).unwrap())
        .unwrap()
}
fn scope() -> Value {
    json!({"user_id":"source-user","workspace_id":"research"})
}
fn owner() -> Scope {
    serde_json::from_value(scope()).unwrap()
}
fn exported(store: &mut Store, reference: &Value, destination: &Path) -> Value {
    run(
        store,
        json!({"op":"export_bundle","scope":scope(),"refs":[reference],"destination":destination}),
    )
}
fn imported(store: &mut Store, command: &str, bundle: &Value) -> Value {
    run(
        store,
        json!({"op":"import_bundle","scope":scope(),"command_id":command,
        "source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]}),
    )
}
fn content(root: &Path, object: &Value) -> Vec<u8> {
    let digest = object["sha256"].as_str().unwrap();
    fs::read(root.join("content").join(&digest[..2]).join(digest)).unwrap()
}

#[test]
fn large_collection_roundtrip_copy_and_receipt_pages_preserve_complete_versions() {
    let temp = tempfile::tempdir().unwrap();
    let a_root = temp.path().join("a");
    let b_root = temp.path().join("b");
    let c_root = temp.path().join("c");
    let mut a = Store::open(&a_root, Some("source-node")).unwrap();
    let mut b = Store::open(&b_root, Some("destination-node")).unwrap();
    let mut c = Store::open(&c_root, Some("copy-node")).unwrap();
    let path = temp.path().join("large.collection.json");
    let mut body = fs::File::create(&path).unwrap();
    write!(
        body,
        "{{\"schema_version\":1,\"kind\":\"material_collection\",\"scope\":{},\"entries\":[",
        scope()
    )
    .unwrap();
    let mut first = Value::Null;
    let mut last = Value::Null;
    const MEMBERS: usize = 10_001;
    for ordinal in 0..MEMBERS {
        let member = run(
            &mut a,
            json!({"op":"publish","command_id":format!("member-{ordinal}"),
            "scope":scope(),"kind":"collection_member","object_id":format!("member-{ordinal}"),
            "title":format!("source-{ordinal}"),"media_type":"text/plain","text":"原始证据\n",
            "metadata":{"scientific_note":"x".repeat(1700)}}),
        );
        if ordinal > 0 {
            body.write_all(b",").unwrap();
        }
        serde_json::to_writer(&mut body, &json!({"kind":"file","path":format!("data/{ordinal}.txt"),
            "scope":scope(),"ref":member["ref"],"sha256":member["sha256"],"size_bytes":member["size_bytes"],
            "media_type":"text/plain","annotation":"y".repeat(1700),"mode":0o640})).unwrap();
        if ordinal == 0 {
            first = member.clone();
        }
        last = member;
    }
    body.write_all(b",{\"kind\":\"file\",\"path\":\"unavailable.txt\",\"error\":{\"code\":\"unavailable\"}},{\"kind\":\"symlink\",\"path\":\"link\",\"target\":\"/not-followed\"}],\"author_note\":\"preserve me\"}").unwrap();
    drop(body);
    assert!(path.metadata().unwrap().len() > 16 * 1024 * 1024);
    let root = run(
        &mut a,
        json!({"op":"publish","command_id":"collection","scope":scope(),
        "kind":"material","title":"Large collection","media_type":"application/json","source_path":path,
        "metadata":{"collection":{"schema_version":1}}}),
    );
    let later = run(
        &mut a,
        json!({"op":"publish","command_id":"later-member","scope":scope(),
        "kind":"collection_member","object_id":first["ref"]["object_id"],"expected_version":first["ref"]["version_id"],
        "title":"later live version","text":"must not replace pinned bytes"}),
    );
    let bundle = exported(&mut a, &root["ref"], &temp.path().join("large.tar"));
    assert_eq!(bundle["version_count"], MEMBERS + 1);
    assert_eq!(bundle["blob_count"], 2);
    assert_eq!(bundle["refs"], json!([root["ref"]]));
    let mut tar =
        tar::Archive::new(fs::File::open(bundle["destination"].as_str().unwrap()).unwrap());
    assert!(
        tar.entries().unwrap().next().unwrap().unwrap().size() > 16 * 1024 * 1024,
        "the bundle metadata, independently of collection bytes, also exceeds the old ceiling"
    );
    let receipt = imported(&mut b, "receive", &bundle);
    assert_eq!(receipt["imported_count"], MEMBERS + 1);
    assert_eq!(receipt["refs_count"], MEMBERS + 1);
    assert_eq!(receipt["refs"].as_array().unwrap().len(), 100);
    assert_eq!(receipt["refs"][0], root["ref"]);
    let mut cursor = receipt["next_refs_cursor"].as_str().map(str::to_owned);
    let mut total = 100;
    let mut final_ref = Value::Null;
    while let Some(next) = cursor {
        let page = b
            .bundle_refs(&owner(), "receive", Some(&next), 200)
            .unwrap();
        let refs = page["refs"].as_array().unwrap();
        total += refs.len();
        final_ref = refs.last().unwrap().clone();
        cursor = page["next_refs_cursor"].as_str().map(str::to_owned);
    }
    assert_eq!(total, MEMBERS + 1);
    assert_eq!(final_ref, last["ref"]);
    let wrong = Scope {
        user_id: "another-user".into(),
        ..owner()
    };
    assert!(matches!(
        b.bundle_refs(&wrong, "receive", None, 100),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        b.read(
            &serde_json::from_value(later["ref"].clone()).unwrap(),
            &owner(),
            0,
            20
        ),
        Err(Error::NotFound)
    ));
    assert_eq!(content(&b_root, &root), fs::read(&path).unwrap());
    assert_eq!(
        b.read(
            &serde_json::from_value(first["ref"].clone()).unwrap(),
            &owner(),
            0,
            100
        )
        .unwrap()["text"],
        "原始证据\n"
    );

    let target = Scope {
        user_id: "copy-user".into(),
        workspace_id: "copy-workspace".into(),
        project_id: Some("project".into()),
    };
    let transfer = TransferRequest {
        command_id: "copy-large".into(),
        peer_id: "source".into(),
        repository_origin: "source-node".into(),
        source_scope: owner(),
        target_scope: target.clone(),
        reference: serde_json::from_value(root["ref"].clone()).unwrap(),
        mode: TransferMode::Copy,
    };
    let copied = c
        .receive_version(
            &transfer,
            bundle["destination"].as_str().unwrap(),
            bundle["bundle_sha256"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(copied["copied_count"], MEMBERS + 1);
    assert_ne!(copied["ref"], root["ref"]);
    let body: Value = serde_json::from_slice(&content(&c_root, &copied)).unwrap();
    assert_eq!(body["scope"], json!(target));
    assert_eq!(body["author_note"], "preserve me");
    assert_eq!(body["entries"].as_array().unwrap().len(), MEMBERS + 2);
    assert_eq!(body["entries"][MEMBERS]["error"]["code"], "unavailable");
    assert_eq!(body["entries"][MEMBERS + 1]["target"], "/not-followed");
    for index in [0, MEMBERS - 1] {
        let member = &body["entries"][index];
        assert_eq!(member["scope"], json!(target));
        assert_eq!(member["annotation"], "y".repeat(1700));
        assert_eq!(member["mode"], 0o640);
        let read = c
            .read(
                &serde_json::from_value(member["ref"].clone()).unwrap(),
                &target,
                0,
                100,
            )
            .unwrap();
        assert_eq!(read["text"], "原始证据\n");
        assert_eq!(
            read["object"]["metadata"]["scientific_note"],
            "x".repeat(1700)
        );
    }
    let copy_page = c.bundle_refs(&target, "copy-large", None, 100).unwrap();
    assert_eq!(copy_page["refs"], json!([copied["ref"]]));
    assert_eq!(copy_page["refs_count"], 1);
    assert!(copy_page["next_refs_cursor"].is_null());
    drop(body);
    fs::remove_file(bundle["destination"].as_str().unwrap()).unwrap();
    drop(b);
    drop(c);
    let mut b = Store::open(&b_root, None).unwrap();
    let mut c = Store::open(&c_root, None).unwrap();
    assert_eq!(imported(&mut b, "receive", &bundle), receipt);
    assert_eq!(
        c.receive_version(
            &transfer,
            "/missing",
            bundle["bundle_sha256"].as_str().unwrap()
        )
        .unwrap(),
        copied
    );
    assert_eq!(
        b.bundle_refs(&owner(), "receive", receipt["next_refs_cursor"].as_str(), 1)
            .unwrap()["refs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let small = exported(&mut a, &first["ref"], &temp.path().join("small.tar"));
    let small_receipt = imported(&mut b, "small", &small);
    assert_eq!(
        small_receipt.as_object().unwrap().len(),
        4,
        "small receipt preserves its original shape"
    );
    assert_eq!(
        b.bundle_refs(&owner(), "small", None, 100).unwrap()["refs"],
        json!([first["ref"]])
    );
    assert!(b
        .bundle_refs(&owner(), "small", receipt["next_refs_cursor"].as_str(), 100)
        .is_err());
}

#[cfg(unix)]
#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn receipt_pages_and_legacy_commands_survive_catalog_migration() {
    use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};

    let temp = tempfile::tempdir().unwrap();
    let mut source = Store::open(temp.path().join("source"), Some("source")).unwrap();
    let root = temp.path().join("receiver");
    let mut receiver = Store::open(&root, Some("receiver")).unwrap();
    let mut refs = Vec::new();
    for ordinal in 0..101 {
        let object = run(
            &mut source,
            json!({"op":"publish","scope":scope(),
            "command_id":format!("source-{ordinal}"),"kind":"note","title":format!("note {ordinal}"),"text":"evidence"}),
        );
        refs.push(object["ref"].clone());
    }
    let bundle = run(
        &mut source,
        json!({"op":"export_bundle","scope":scope(),
        "refs":refs,"destination":temp.path().join("pages.tar")}),
    );
    let receipt = imported(&mut receiver, "receive-pages", &bundle);
    let small = exported(&mut source, &refs[0], &temp.path().join("small.tar"));
    let legacy = imported(&mut receiver, "legacy", &small);
    drop(receiver);
    // This is the actual pre-change command shape, not a new receipt with a
    // fabricated format flag. Keep its original request hash and exact refs.
    let sql = rusqlite::Connection::open(root.join("universe.sqlite3")).unwrap();
    sql.execute(
        "UPDATE commands SET response=?1 WHERE command_id='legacy'",
        [legacy.to_string()],
    )
    .unwrap();
    drop(sql);

    let pg = postgres::Pg::launch();
    let connection_ref = format!("AROS_EXCHANGE_TEST_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(
        &connection_ref,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: format!("exchange_{}", uuid::Uuid::new_v4().simple()),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref,
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 5000,
            operation_timeout_ms: 10000,
        }),
    };
    let migration = Store::migrate_sqlite_to_postgres(&root, &config).unwrap();
    assert_eq!(
        migration.verified_content_files, 2,
        "source bytes and full reference receipt both migrate"
    );
    let mut receiver = Store::open_with_storage(&root, None, &config).unwrap();
    let page = receiver
        .bundle_refs(
            &owner(),
            "receive-pages",
            receipt["next_refs_cursor"].as_str(),
            100,
        )
        .unwrap();
    assert_eq!(page["refs"], json!([refs[100]]));
    assert_eq!(page["refs_count"], 101);
    assert!(page["next_refs_cursor"].is_null());
    assert_eq!(
        receiver.bundle_refs(&owner(), "legacy", None, 100).unwrap()["refs"],
        json!([refs[0]])
    );

    // PostgreSQL also writes the same owner receipt, not just a migrated view.
    let new_receipt = imported(&mut receiver, "new-pg-command", &bundle);
    assert_eq!(new_receipt["existing_count"], 101);
    assert_eq!(new_receipt["imported_count"], 0);
    assert_eq!(
        receiver
            .bundle_refs(
                &owner(),
                "new-pg-command",
                new_receipt["next_refs_cursor"].as_str(),
                100
            )
            .unwrap()["refs"],
        json!([refs[100]])
    );
    fs::remove_file(bundle["destination"].as_str().unwrap()).unwrap();
    fs::remove_file(small["destination"].as_str().unwrap()).unwrap();
    drop(receiver);
    let mut reopened = Store::open_with_storage(&root, None, &config).unwrap();
    assert_eq!(imported(&mut reopened, "receive-pages", &bundle), receipt);
    assert_eq!(
        imported(&mut reopened, "new-pg-command", &bundle),
        new_receipt
    );
    assert_eq!(imported(&mut reopened, "legacy", &small), legacy);
    let unrelated = Scope {
        user_id: "unrelated".into(),
        ..owner()
    };
    assert!(matches!(
        reopened.bundle_refs(&unrelated, "legacy", None, 1),
        Err(Error::NotFound)
    ));
    assert!(fs::read_dir(root.join("staging")).unwrap().next().is_none());
}
