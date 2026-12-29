use super::*;
use std::io::{Seek, SeekFrom};
use std::process::{Command, Stdio};
use std::time::Instant;

fn legacy(root: &Path, config: &StoreConfig, request: Value) -> Value {
    let BackendConfig::Postgres(pg) = &config.backend else { unreachable!() };
    let mut input = tempfile::tempfile().unwrap();
    serde_json::to_writer(&mut input, &request).unwrap();
    input.seek(SeekFrom::Start(0)).unwrap();
    let output = Command::new(std::env::var_os("AROS_TEST_LEGACY_UNIVERSE").unwrap())
        .arg("--data-dir").arg(root)
        .env_clear()
        .env("AROS_RESEARCH_STORAGE_JSON", serde_json::to_string(config).unwrap())
        .env(&pg.connection_ref, std::env::var(&pg.connection_ref).unwrap())
        .stdin(Stdio::from(input)).output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success() && value["ok"] == true,
        "{value}: {}", String::from_utf8_lossy(&output.stderr));
    value["result"].clone()
}

fn relations(db: &Connection) -> String {
    db.query_row(Sql::new("Search relation identities", "", "
        SELECT json_agg(json_build_array(oid,relfilenode) ORDER BY oid)::TEXT FROM pg_class
        WHERE oid='search'::regclass OR oid IN
            (SELECT indexrelid FROM pg_index WHERE indrelid='search'::regclass)"),
        [], |row| row.get(0)).unwrap()
}

pub fn run() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let body = "optical separated resonance ".repeat(18_000);
    for (id, title, ending) in [
        ("adjacent", "Original study", "optical resonance preserves conditions"),
        ("separated", "Related study", "optical separated resonance preserves conditions"),
        ("title", "Optical resonance", "independent body"),
    ] {
        legacy(root.path(), &config, json!({"op":"publish","scope":scope(),
            "command_id":id,"object_id":id,"kind":"material","title":title,
            "text":format!("{body}{ending}")}));
    }
    let queries: Vec<_> = ["\"optical resonance\"", "optical + reso*", "opt*",
        "optical NOT \"optical resonance\"", "\"resonance preserves conditions\""]
        .into_iter().map(|query| json!({"op":"find","scope":scope(),"query":query,"limit":1})).collect();
    let before: Vec<_> = queries.iter().map(|query| legacy(root.path(), &config, query.clone())).collect();
    let db = direct(root.path(), &config);
    let old_relations = relations(&db);
    let before_schema: String = db.query_row(Sql::new("Original schema", "",
        "SELECT value FROM settings WHERE key='aros.catalog_schema'"), [], |row| row.get(0)).unwrap();
    let started = Instant::now();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let upgrade_ms = started.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(relations(&db), old_relations);
    let after_schema: String = db.query_row(Sql::new("Retained schema", "",
        "SELECT value FROM settings WHERE key='aros.catalog_schema'"), [], |row| row.get(0)).unwrap();
    assert_eq!(before_schema, after_schema);
    for (query, expected) in queries.iter().zip(&before) {
        assert_eq!(execute(&mut store, query.clone()).unwrap(), *expected);
        assert_eq!(legacy(root.path(), &config, query.clone()), *expected);
        if let Some(cursor) = expected.get("next_cursor").filter(|value| !value.is_null()) {
            let mut next = query.clone();
            next["cursor"] = cursor.clone();
            assert_eq!(execute(&mut store, next.clone()).unwrap(), legacy(root.path(), &config, next));
        }
    }
    let published = legacy(root.path(), &config, publication("later", "optical resonance after upgrade"));
    assert_eq!(execute(&mut store, read(&published["ref"])).unwrap()["object"]["ref"], published["ref"]);
    let mut next = queries[0].clone();
    next["cursor"] = before[0]["next_cursor"].clone();
    let page = execute(&mut store, next).unwrap();
    assert!(page["items"].as_array().unwrap().iter().all(|item| item["ref"]["object_id"] != "later"));
    drop(store);
    sql(&db, "BEGIN; LOCK TABLE settings IN SHARE MODE");
    let mut reopened = Store::open_with_storage(root.path(), None, &config).unwrap();
    assert_eq!(execute(&mut reopened, queries[0].clone()).unwrap()["items"].as_array().unwrap().len(), 1);
    sql(&db, "ROLLBACK");
    println!("{}", json!({"upgrade_ms":upgrade_ms,"retained_schema":after_schema,
        "query_cases":queries.len(),"relations_unchanged":true,"old_reader_and_writer":true}));
}
