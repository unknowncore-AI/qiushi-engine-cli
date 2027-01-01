#[path = "support/collection_discovery.rs"]
mod collection_discovery;
use aros_universe::{Error, Request, Store, CAPTURE_BUFFER_BYTES, TEXT_INDEX_LIMIT_BYTES};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    sync::{mpsc, Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

#[path = "support/relations.rs"]
mod relations;

#[path = "support/publication_receipt.rs"]
mod publication_receipt;

#[path = "support/category.rs"]
mod category;

#[path = "support/material_identity.rs"]
mod material_identity;

#[path = "support/overview_cut.rs"]
mod overview_cut;

#[path = "support/cjk.rs"]
mod cjk;

#[path = "support/catalog_pages.rs"]
mod catalog_pages;

#[path = "support/discovery.rs"]
mod discovery;

#[path = "support/search_fields.rs"]
mod search_fields;

#[path = "support/fulltext.rs"]
mod fulltext;

#[path = "support/profile_index.rs"]
mod profile_index;

#[path = "support/object_prefix.rs"]
mod object_prefix;

#[path = "support/content_pages.rs"]
mod content_pages;

#[test]
fn nul_characters_preserve_content_and_search() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    fulltext::nul_characters_preserve_content_and_search(&mut store);
}

#[test]
fn exact_content_pages_preserve_versions_ranges_and_visibility() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    content_pages::exact_content_pages(&mut store);
}

#[test]
fn object_prefix_filters_before_ranking_and_pages() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    object_prefix::object_prefix_filters_before_ranking_and_pages(&mut store);
}

#[test]
fn scientific_profile_preserves_exact_content_and_versions() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    profile_index::scientific_profile_preserves_exact_content_and_versions(&mut store);
}

#[test]
fn complete_fulltext_upgrade_ranges_and_current_pages() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let state = fulltext::prepare(&mut store, root.path());
    drop(store);
    let db = aros_storage::Connection::open_sqlite(root.path().join("universe.sqlite3")).unwrap();
    fulltext::legacy_prefix(&db, &state);
    drop(db);
    let mut store = Store::open(root.path(), None).unwrap();
    fulltext::upgraded_and_revised(&mut store, &state);
    relevance::relevance_and_continuation(&mut store);
}

#[test]
fn full_scientific_fields_keep_complete_lexical_search_and_upgrade() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let state = search_fields::full_fields(&mut store, root.path());
    drop(store);
    let sql = aros_storage::Connection::open_sqlite(root.path().join("universe.sqlite3")).unwrap();
    search_fields::schema6(&sql);
    drop(sql);
    let mut upgraded = Store::open(root.path(), None).unwrap();
    search_fields::full_fields_verify(&mut upgraded, root.path(), &state, true);
}

#[test]
fn scientific_field_windows_and_structured_change_opt_in() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    search_fields::field_windows(&mut store, root.path());
}

#[test]
fn synthesis_discovery_keeps_kind_and_exact_scientific_location() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    search_fields::synthesis_discovery(&mut store);
}

#[test]
fn scientific_search_fields_preserve_sources_locations_and_legacy_upgrade() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let state = search_fields::exercise(&mut store);
    drop(store);
    let sql = rusqlite::Connection::open(root.path().join("universe.sqlite3")).unwrap();
    sql.execute_batch("DROP TABLE search_field_chunks; DROP TABLE search_fields;
        UPDATE search SET body='internalhashmarker' WHERE rowid IN (SELECT seq FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id WHERE o.kind IN ('material_overview','knowledge_synthesis') AND v.media_type='application/json');
        PRAGMA user_version=5;").unwrap();
    drop(sql);
    let mut upgraded = Store::open(root.path(), None).unwrap();
    search_fields::verify(&mut upgraded, &state);
    let imported_root = tempfile::tempdir().unwrap();
    let mut imported = Store::open(imported_root.path(), None).unwrap();
    search_fields::exchange(&mut upgraded, &mut imported, &root.path().join("science.tar"), &state);
}

#[test]
fn searchable_changes_skip_internal_records() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    discovery::searchable_changes_skip_internal_records(&mut store);
}

#[test]
fn knowledge_discovery_groups_sources_and_tracks_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    discovery::objects_sources_and_changes(&mut store);
}

#[path = "support/relevance.rs"]
mod relevance;

#[test]
fn relevance_preserves_frozen_pages_and_editable_topics() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    relevance::relevance_and_continuation(&mut store);
}

#[test]
fn full_text_terms_accept_punctuation_and_report_invalid_expressions() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let saved = execute(&mut store, publication("paper", "Paper 2608.10105 studies constructor's long-term memory in notes/memory.md")).unwrap();
    execute(&mut store, publication("other", "Paper 2608.99999 has an unrelated subject")).unwrap();
    for query in ["2608.10105", "constructor's", "long-term", "notes/memory.md", "2608.10105 AND memory", "body:paper AND long-term"] {
        let found = execute(&mut store, json!({"op":"find","scope":scope(),"query":query})).unwrap();
        assert_eq!(found["items"].as_array().unwrap().len(), 1, "{query}");
        assert_eq!(found["items"][0]["ref"], saved["ref"], "{query}");
    }
    for query in ["\"unterminated", "paper OR", "missing_column:paper"] {
        let error = execute(&mut store, json!({"op":"find","scope":scope(),"query":query})).unwrap_err();
        assert_eq!(error.code(), "invalid_request", "{query}: {error}");
    }
}

#[test]
fn catalog_pages_preserve_exact_metadata_order_and_history() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    catalog_pages::exact_pages(&mut store);
}

#[test]
fn cjk_discovery_reads_unspaced_source_bodies() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    cjk::discovery_reads_unspaced_source_bodies(&mut store);
}

#[test]
fn cjk_fragments_phrases_prefixes_and_long_bodies() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    cjk::contract(&mut store);
    assert_eq!(
        cjk::selected(&mut store, "title:光谱 AND ^alpha"),
        vec!["mixed", "prefix"]
    );
    assert_eq!(
        cjk::selected(&mut store, "NEAR(光谱 proof, 1)"),
        Vec::<String>::new()
    );
}

#[test]
fn schema_three_search_upgrade_is_atomic_concurrent_and_preserves_receipts_and_cursors() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), Some("legacy-search")).unwrap();
    let mut first = Value::Null;
    let mut command = Value::Null;
    for id in 1..=33 {
        let mut request = publication(&format!("old-{id}"), "spectral 光谱 原材料");
        request["title"] = json!(format!("光谱界的独立条件 {id}"));
        let receipt = execute(&mut store, request.clone()).unwrap();
        if id == 1 {
            first = receipt;
            command = request;
        }
    }
    let page = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","limit":1}),
    )
    .unwrap();
    let continuation = json!({"op":"find","scope":scope(),"query":"spectral","limit":1,"cursor":page["next_cursor"]});
    let expected_page = execute(&mut store, continuation.clone()).unwrap();
    drop(store);
    let database = rusqlite::Connection::open(root.path().join("universe.sqlite3")).unwrap();
    database.execute_batch("UPDATE search SET title=(SELECT title FROM versions WHERE seq=search.rowid),body='spectral 光谱 原材料'; PRAGMA user_version=3;").unwrap();
    // Inject a failure after the first migration page. Neither that page nor the
    // schema version may commit; repair the fixture and retry concurrently.
    database
        .execute(
            "UPDATE search SET title=CAST(title AS BLOB) WHERE rowid=33",
            [],
        )
        .unwrap();
    assert!(Store::open(root.path(), None).is_err());
    assert_eq!(
        database
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        3
    );
    assert_eq!(
        database
            .query_row("SELECT body FROM search WHERE rowid=1", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "spectral 光谱 原材料"
    );
    database
        .execute(
            "UPDATE search SET title=CAST(title AS TEXT) WHERE rowid=33",
            [],
        )
        .unwrap();
    let barrier = Arc::new(Barrier::new(4));
    let threads = (0..4)
        .map(|_| {
            let path = root.path().to_owned();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                let mut store = Store::open(path, None).unwrap();
                let result = execute(
                    &mut store,
                    json!({"op":"find","scope":scope(),"query":"光谱","limit":100}),
                )
                .unwrap();
                assert_eq!(result["items"].as_array().unwrap().len(), 33);
            })
        })
        .collect::<Vec<_>>();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(
        database
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        10
    );
    let mut store = Store::open(root.path(), Some("legacy-search")).unwrap();
    assert_eq!(execute(&mut store, command).unwrap(), first);
    assert_eq!(execute(&mut store, continuation).unwrap(), expected_page);
    let record = execute(
        &mut store,
        json!({"op":"read","scope":scope(),"ref":first["ref"]}),
    )
    .unwrap();
    assert_eq!(record["text"], "spectral 光谱 原材料");
    assert_eq!(record["object"], first);
}

#[test]
fn category_classifies_only_originals_and_keeps_query_counts_consistent() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    category::classification(&mut store);
}

#[test]
fn semantic_identity_classification_and_search_preserve_original_records() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    material_identity::classification_and_search(&mut store);
}

#[test]
fn semantic_identity_respects_neutrality_and_reader_scope() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    material_identity::visibility_and_neutrality(&mut store);
}

#[test]
fn semantic_identity_pagination_keeps_the_same_understanding_cut() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    material_identity::snapshot_and_revision(&mut store);
}

#[test]
fn neutral_overview_cut_preserves_legacy_and_explicit_absence() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    overview_cut::legacy_and_absence_survive_paging(&mut store);
}

#[test]
fn neutral_overview_cut_pins_original_and_parsed_source_versions() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    overview_cut::parsed_sources_pin_their_own_overview(&mut store);
}

#[test]
fn category_filters_before_pagination_and_pins_version_classification() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    category::paging(&mut store);
}

#[test]
fn category_follows_exact_parsed_originals_with_scope_visibility() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    category::parsed_sources_and_scope(&mut store);
}

#[test]
fn current_source_selection_keeps_the_original_pagination_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    category::current_source_snapshot(&mut store);
}

#[test]
fn publication_receipt_keeps_original_version_and_owner() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    publication_receipt::recovered_publication(&mut store);
}

#[test]
fn batched_relations_share_cut_and_keep_individual_cursors() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    relations::batched_relations_share_cut_and_keep_individual_cursors(&mut store);
}

#[test]
fn incoming_history_keeps_exact_targets_at_source_cut() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    relations::incoming_history_keeps_exact_targets_at_source_cut(&mut store);
}

#[test]
fn catalog_cut_pins_related_sources() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    relations::catalog_cut_pins_related_sources(&mut store);
}

#[test]
fn incoming_relations_preserve_visible_versions_and_stable_pages() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    relations::incident_relations(&mut store);
}

#[test]
fn incoming_relations_preserve_historical_material_lineage() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    relations::historical_lineage(&mut store);
}

fn execute(store: &mut Store, value: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(value).unwrap())
}
fn scope() -> Value {
    json!({"user_id":"researcher","workspace_id":"workspace"})
}
fn publication(command: &str, text: &str) -> Value {
    json!({"op":"publish","command_id":command,"scope":scope(),"kind":"material","title":"Material","text":text})
}

#[test]
fn real_import_replay_revision_conflict_and_restart_keep_old_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("material.txt");
    fs::write(&path, "original evidence").unwrap();
    let root = temp.path().join("store");
    let mut store = Store::open(&root, Some("node-a")).unwrap();
    let command = json!({"op":"publish","command_id":"import-1","scope":scope(),"kind":"material","title":"Paper","source_path":path,"media_type":"text/plain","sources":[{"doi":"10.example/source"}]});
    let first = execute(&mut store, command.clone()).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(execute(&mut store, command).unwrap(), first);
    let mut revise = publication("revision-1", "corrected evidence");
    revise["object_id"] = first["ref"]["object_id"].clone();
    revise["expected_version"] = first["ref"]["version_id"].clone();
    let second = execute(&mut store, revise.clone()).unwrap();
    assert_eq!(execute(&mut store, revise.clone()).unwrap(), second);
    revise["command_id"] = json!("stale-revision");
    assert!(matches!(
        execute(&mut store, revise),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        execute(&mut store, publication("revision-1", "different payload")),
        Err(Error::Conflict(_))
    ));
    drop(store);
    let mut store = Store::open(&root, None).unwrap();
    let original = execute(
        &mut store,
        json!({"op":"read","ref":first["ref"],"scope":scope()}),
    )
    .unwrap();
    assert_eq!(original["text"], "original evidence");
    assert_eq!(original["object"]["sources"][0]["doi"], "10.example/source");
    let history = execute(
        &mut store,
        json!({"op":"history","object_id":first["ref"]["object_id"],"scope":scope(),"limit":1}),
    )
    .unwrap();
    assert_eq!(history["items"][0]["ref"], second["ref"]);
    let older = execute(&mut store, json!({"op":"history","object_id":first["ref"]["object_id"],"scope":scope(),"cursor":history["next_cursor"]})).unwrap();
    assert_eq!(older["items"][0]["ref"], first["ref"]);
}

#[test]
fn scoped_search_has_stable_pages_across_new_revisions() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    // The shorter body ranks first. Revise the unseen record after reading page one.
    let second = execute(&mut store, publication("a", "spectral method alpha")).unwrap();
    let first = execute(&mut store, publication("b", "spectral method beta")).unwrap();
    let page = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","limit":1}),
    )
    .unwrap();
    assert_eq!(page["items"][0]["ref"], first["ref"]);
    let mut revise = publication("a-revised", "different subject");
    revise["object_id"] = second["ref"]["object_id"].clone();
    revise["expected_version"] = second["ref"]["version_id"].clone();
    execute(&mut store, revise).unwrap();
    let mistyped = format!("{}\"", page["next_cursor"].as_str().unwrap());
    let error = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","cursor":mistyped}),
    )
    .unwrap_err();
    assert!(matches!(error, Error::Invalid(ref message) if message.contains("next_cursor")));
    let continuation = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","cursor":page["next_cursor"]}),
    )
    .unwrap();
    assert_eq!(continuation["items"][0]["ref"], second["ref"]);
    let current = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral"}),
    )
    .unwrap();
    assert_eq!(current["items"].as_array().unwrap().len(), 1);
    assert_eq!(current["items"][0]["ref"], first["ref"]);
    let other = json!({"user_id":"other","workspace_id":"workspace"});
    assert_eq!(
        execute(
            &mut store,
            json!({"op":"find","scope":other,"query":"spectral"})
        )
        .unwrap()["items"],
        json!([])
    );
    assert!(matches!(
        execute(
            &mut store,
            json!({"op":"read","scope":other,"ref":first["ref"]})
        ),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        execute(
            &mut store,
            json!({"op":"find","scope":scope(),"query":"different","cursor":page["next_cursor"]})
        ),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn relations_are_pinned_to_versions_and_page_without_losing_sources() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    let source = execute(&mut store, publication("source", "evidence")).unwrap();
    let mut method = publication("method", "conditional method");
    method["relations"] = json!([
        {"predicate":"derived_from","target":source["ref"],"conditions":{"domain":"compact"},"sources":[{"selector":{"lines":[1,8]}}]},
        {"predicate":"cites","target":source["ref"]}
    ]);
    let result = execute(&mut store, method).unwrap();
    let page = execute(
        &mut store,
        json!({"op":"related","ref":result["ref"],"scope":scope(),"limit":1}),
    )
    .unwrap();
    assert_eq!(page["items"][0]["conditions"]["domain"], "compact");
    assert_eq!(page["items"][0]["target"], source["ref"]);
    let next = execute(
        &mut store,
        json!({"op":"related","ref":result["ref"],"scope":scope(),"cursor":page["next_cursor"]}),
    )
    .unwrap();
    assert_eq!(next["items"][0]["predicate"], "cites");
    assert!(next["next_cursor"].is_null());
}

#[test]
fn concurrent_writers_cannot_both_replace_the_same_version() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    let original = execute(&mut store, publication("base", "base")).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let writers: Vec<_> = (0..2)
        .map(|i| {
            let root = temp.path().to_owned();
            let original = original.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let mut store = Store::open(root, None).unwrap();
                let mut request = publication(&format!("writer-{i}"), &format!("new-{i}"));
                request["object_id"] = original["ref"]["object_id"].clone();
                request["expected_version"] = original["ref"]["version_id"].clone();
                barrier.wait();
                execute(&mut store, request)
            })
        })
        .collect();
    let results: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(Error::Conflict(_))))
            .count(),
        1
    );
}

#[test]
fn concurrent_first_opens_keep_one_origin() {
    let temp = tempfile::tempdir().unwrap();
    let barrier = Arc::new(Barrier::new(4));
    let openers: Vec<_> = (0..4)
        .map(|_| {
            let root = temp.path().to_owned();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                Store::open(root, None).map(|store| store.origin().to_owned())
            })
        })
        .collect();
    let origins: Vec<_> = openers
        .into_iter()
        .map(|opener| opener.join().unwrap().unwrap())
        .collect();
    assert!(origins.iter().all(|origin| origin == &origins[0]));
}

#[test]
fn concurrent_read_open_and_find_do_not_wait_for_catalog_writer() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), Some("known-origin")).unwrap();
    let original = execute(&mut store, publication("base", "stable evidence")).unwrap();
    let writer = rusqlite::Connection::open(temp.path().join("universe.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO settings VALUES('uncommitted-probe','write in progress');").unwrap();
    let root = temp.path().to_owned();
    let reference = original["ref"].clone();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let result = (|| -> aros_universe::Result<(Value, Value)> {
            let mut reopened = Store::open(root, Some("known-origin"))?;
            let read = execute(
                &mut reopened,
                json!({"op":"read","ref":reference,"scope":scope()}),
            )?;
            let found = execute(
                &mut reopened,
                json!({"op":"find","scope":scope(),"query":"stable"}),
            )?;
            Ok((read, found))
        })();
        sender.send(result).unwrap();
    });
    let result = receiver.recv_timeout(Duration::from_secs(3));
    writer.execute_batch("ROLLBACK;").unwrap();
    reader.join().unwrap();
    let (read, found) = result
        .expect("current-schema open/read/find waited for the catalog write lock")
        .unwrap();
    assert_eq!(read["text"], "stable evidence");
    assert_eq!(found["items"][0]["ref"], original["ref"]);
}

#[test]
fn concurrent_publication_persists_content_before_waiting_for_catalog_lock() {
    let temp = tempfile::tempdir().unwrap();
    let mut reader = Store::open(temp.path(), None).unwrap();
    let writer = rusqlite::Connection::open(temp.path().join("universe.sqlite3")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let text = "complete content before catalog admission";
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let path = temp.path().join("content").join(&digest[..2]).join(&digest);
    let root = temp.path().to_owned();
    let publisher = thread::spawn(move || {
        let mut store = Store::open(root, None)?;
        execute(&mut store, publication("waiting-publisher", text))
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let persisted_before_lock = path.exists();
    let hidden = execute(&mut reader, json!({"op":"find","scope":scope()}));
    writer.execute_batch("ROLLBACK;").unwrap();
    let published = publisher.join().unwrap().unwrap();
    assert!(
        persisted_before_lock,
        "content installation waited inside the catalog transaction"
    );
    assert_eq!(fs::read(&path).unwrap(), text.as_bytes());
    assert_eq!(hidden.unwrap()["items"], json!([]));
    let visible = execute(&mut reader, json!({"op":"find","scope":scope()})).unwrap();
    assert_eq!(visible["items"][0]["ref"], published["ref"]);
}

#[test]
fn large_file_capture_is_outside_catalog_and_reads_across_buffer_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("model.bin");
    let mut file = fs::File::create(&source).unwrap();
    let block: Vec<u8> = (0..CAPTURE_BUFFER_BYTES).map(|i| (i % 251) as u8).collect();
    let mut hasher = Sha256::new();
    for _ in 0..129 {
        file.write_all(&block).unwrap();
        hasher.update(&block);
    }
    file.write_all(&block[..41]).unwrap();
    hasher.update(&block[..41]);
    drop(file);
    let total = CAPTURE_BUFFER_BYTES * 129 + 41;
    let root = temp.path().join("store");
    let mut store = Store::open(&root, None).unwrap();
    let request = json!({"op":"publish","command_id":"large-import","scope":scope(),"kind":"model","title":"Binary model asset","source_path":source});
    let object = execute(&mut store, request.clone()).unwrap();
    assert_eq!(object["size_bytes"], total);
    assert_eq!(object["sha256"], format!("{:x}", hasher.finalize()));
    assert_eq!(object["index_coverage"]["body"], "not_indexed");
    assert_eq!(object["index_coverage"]["indexed_bytes"], 0);
    let mut duplicate = request.clone();
    duplicate["command_id"] = json!("same-bytes-another-object");
    let second = execute(&mut store, duplicate).unwrap();
    assert_ne!(object["ref"]["object_id"], second["ref"]["object_id"]);
    assert_eq!(object["sha256"], second["sha256"]);
    fs::remove_file(&source).unwrap();
    assert_eq!(execute(&mut store, request).unwrap(), object);
    for (offset, limit) in [
        (CAPTURE_BUFFER_BYTES - 7, 19),
        (CAPTURE_BUFFER_BYTES * 98 + 13, 100003),
        (total - 9, 200),
    ] {
        let page = execute(
            &mut store,
            json!({"op":"read","ref":object["ref"],"scope":scope(),"offset":offset,"limit":limit}),
        )
        .unwrap();
        let actual = STANDARD
            .decode(page["data_base64"].as_str().unwrap())
            .unwrap();
        let count = limit.min(total - offset);
        let expected: Vec<u8> = (offset..offset + count)
            .map(|i| ((i % CAPTURE_BUFFER_BYTES) % 251) as u8)
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(
            page["next_offset"],
            if offset + count < total {
                json!(offset + count)
            } else {
                Value::Null
            }
        );
    }
    let database = rusqlite::Connection::open(root.join("universe.sqlite3")).unwrap();
    let catalog_bytes: u64 = database
        .query_row(
            "SELECT page_count*page_size FROM pragma_page_count(),pragma_page_size()",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        catalog_bytes < total as u64 / 8,
        "large asset bytes leaked into the catalog database"
    );
    let content_files: Vec<_> = fs::read_dir(root.join("content"))
        .unwrap()
        .flat_map(|dir| {
            fs::read_dir(dir.unwrap().path())
                .unwrap()
                .map(|f| f.unwrap().path())
        })
        .collect();
    assert_eq!(content_files.len(), 1);
    assert_eq!(fs::metadata(&content_files[0]).unwrap().len(), total as u64);
    assert_eq!(fs::read_dir(root.join("staging")).unwrap().count(), 0);
    // A truncated object is an integrity failure, never a successful short page.
    fs::OpenOptions::new()
        .write(true)
        .open(&content_files[0])
        .unwrap()
        .set_len(1)
        .unwrap();
    assert!(matches!(
        execute(
            &mut store,
            json!({"op":"read","ref":object["ref"],"scope":scope()})
        ),
        Err(Error::Integrity(_))
    ));
}

#[test]
fn complete_text_index_reports_invalid_encoding_and_coverage() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    let complete = execute(&mut store, publication("small", "complete evidence")).unwrap();
    assert_eq!(complete["index_coverage"]["body"], "complete");
    let mut text = "prefixmarker ".to_string();
    text.push_str(&" ".repeat(TEXT_INDEX_LIMIT_BYTES - 1 - text.len()));
    text.push_str("\u{7814}\u{7a76} tailmarker");
    let large = execute(&mut store, publication("large-text", &text)).unwrap();
    assert_eq!(large["index_coverage"]["body"], "complete");
    assert_eq!(large["index_coverage"]["indexed_bytes"], text.len());
    assert!(large["index_coverage"]["reason"].is_null());
    let file = temp.path().join("invalid.txt");
    fs::write(&file, b"invalid\xfftext").unwrap();
    let invalid = execute(&mut store,json!({"op":"publish","command_id":"invalid-text","scope":scope(),"kind":"material","title":"Invalid text","source_path":file,"media_type":"text/plain"})).unwrap();
    assert_eq!(invalid["index_coverage"]["body"], "not_indexed");
    assert_eq!(invalid["index_coverage"]["reason"], "invalid_utf8");
    let result = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"tailmarker"}),
    )
    .unwrap();
    assert_eq!(result["items"][0]["ref"], large["ref"]);
    assert_eq!(
        result["index_coverage"],
        json!({"objects":3,"complete_bodies":2,"prefix_bodies":0,"unindexed_bodies":1,"body_complete":false,"title_complete":true})
    );
    let matched = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"prefixmarker"}),
    )
    .unwrap();
    assert_eq!(matched["items"][0]["ref"], large["ref"]);
    let unread_tail = execute(
        &mut store,
        json!({"op":"read","scope":scope(),"ref":large["ref"],"offset":TEXT_INDEX_LIMIT_BYTES-1}),
    )
    .unwrap();
    assert_eq!(unread_tail["text"], "\u{7814}\u{7a76} tailmarker");
}

#[test]
fn failed_catalog_commit_never_exposes_unpublished_content_and_retry_reuses_it() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path(), None).unwrap();
    let database = rusqlite::Connection::open(temp.path().join("universe.sqlite3")).unwrap();
    database.execute_batch("CREATE TABLE fail_commit(parent TEXT REFERENCES settings(key) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER fail_publication AFTER INSERT ON commands BEGIN INSERT INTO fail_commit VALUES('absent-parent'); END;").unwrap();
    let request = publication(
        "transactional-publish",
        "complete but initially unpublished content",
    );
    assert!(matches!(
        execute(&mut store, request.clone()),
        Err(Error::Database(_))
    ));
    let hidden = execute(&mut store, json!({"op":"find","scope":scope()})).unwrap();
    assert_eq!(hidden["items"], json!([]));
    database
        .execute_batch("DROP TRIGGER fail_publication; DROP TABLE fail_commit;")
        .unwrap();
    let published = execute(&mut store, request.clone()).unwrap();
    assert_eq!(execute(&mut store, request).unwrap(), published);
    assert_eq!(
        execute(
            &mut store,
            json!({"op":"read","scope":scope(),"ref":published["ref"]})
        )
        .unwrap()["text"],
        "complete but initially unpublished content"
    );
    let files = fs::read_dir(temp.path().join("content"))
        .unwrap()
        .map(|dir| fs::read_dir(dir.unwrap().path()).unwrap().count())
        .sum::<usize>();
    assert_eq!(files, 1);
}

#[path = "support/exact_scope.rs"]
mod exact_scope;

#[test]
fn exact_project_scope_selects_before_pagination_and_counts() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    exact_scope::project_library(&mut store);
}

#[test]
fn collection_discovery_keeps_paths_and_current_members() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let state = collection_discovery::exercise(&mut store);
    drop(store);
    // An old catalog has the same manifests and members, without the derived
    // membership table. Opening upgrades it without changing any source ref.
    let sql = rusqlite::Connection::open(root.path().join("universe.sqlite3")).unwrap();
    sql.execute_batch("DROP TABLE collection_members; UPDATE search SET body='secrethashmarker' WHERE rowid IN (SELECT seq FROM versions WHERE json_extract(metadata,'$.collection.schema_version')=1); PRAGMA user_version=4").unwrap();
    drop(sql);
    let mut reopened = Store::open(root.path(), None).unwrap();
    collection_discovery::verify(&mut reopened, &state);
    collection_discovery::import_collection(&mut reopened);
}

#[test]
fn archive_collection_currentness_follows_exact_source_versions() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    collection_discovery::archive_currentness(&mut store);
}

#[test]
fn nested_archives_follow_retained_outer_sources_without_cycles() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    collection_discovery::nested_archive_currentness(&mut store);
}
