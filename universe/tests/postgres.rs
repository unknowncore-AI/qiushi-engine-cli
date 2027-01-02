#![cfg(unix)]
#[path = "support/collection_discovery.rs"]
mod collection_discovery;
#[path = "../../crates/storage/tests/support/postgres.rs"]
mod postgres;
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

#[path = "support/phrase_upgrade.rs"]
mod phrase_upgrade;

#[test]
#[ignore = "requires isolated PostgreSQL and the retained Universe executable"]
fn phrase_function_upgrade_preserves_old_reader_and_result_pages() {
    phrase_upgrade::run();
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn nul_characters_preserve_content_and_search() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    fulltext::nul_characters_preserve_content_and_search(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn oversized_words_preserve_publication_exact_search_and_index_upgrade() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    execute(&mut store, json!({"op":"publish","scope":scope(),"command_id":"ordinary",
        "object_id":"ordinary","kind":"material","title":"Prior material","text":"retained photon"})).unwrap();
    drop(store);
    let db = direct(root.path(), &config);
    db.execute_batch(Sql::new("Previous lexical indexes", "", "
        DROP INDEX search_title_tokens;
        DROP INDEX search_body_tokens;
        CREATE INDEX search_title_tokens ON search USING GIN(title_tokens);
        CREATE INDEX search_body_tokens ON search USING GIN(body_tokens);
        UPDATE settings SET value='10' WHERE key='aros.catalog_schema';")).unwrap();
    drop(db);
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let mut seed = 0x519a4b23u32;
    let shared: String = (0..12000).map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (b'a' + (seed % 26) as u8) as char
    }).collect();
    let first = format!("{shared}first");
    let second = format!("{shared}second");
    for (id, word) in [("first", &first), ("second", &second)] {
        let body = format!("photon {word} conclusion");
        let published = execute(&mut store, json!({"op":"publish","scope":scope(),"command_id":id,
            "object_id":id,"kind":"material","title":"Long scientific identifier","text":body})).unwrap();
        assert_eq!(published["index_coverage"]["indexed_bytes"], body.len());
    }
    for (query, expected) in [
        (first.clone(), vec!["first"]),
        (second.clone(), vec!["second"]),
        (format!("\"photon {first} conclusion\""), vec!["first"]),
        (format!("{shared}*"), vec!["first", "second"]),
        (format!("photon NOT {first}"), vec!["ordinary", "second"]),
        ("retained".to_owned(), vec!["ordinary"]),
    ] {
        let result = execute(&mut store, json!({"op":"find","scope":scope(),"query":query,"limit":100})).unwrap();
        let mut found: Vec<_> = result["items"].as_array().unwrap().iter()
            .map(|item| item["ref"]["object_id"].as_str().unwrap()).collect();
        found.sort();
        assert_eq!(found, expected, "exact lexical candidates");
    }
    drop(store);
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let result = execute(&mut store, json!({"op":"find","scope":scope(),"query":first})).unwrap();
    assert_eq!(result["items"][0]["ref"]["object_id"], "first");
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn exact_content_pages_preserve_versions_ranges_and_visibility() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    content_pages::exact_content_pages(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn object_prefix_filters_before_ranking_and_pages() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    object_prefix::object_prefix_filters_before_ranking_and_pages(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn scientific_profile_preserves_exact_content_and_versions() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    profile_index::scientific_profile_preserves_exact_content_and_versions(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn complete_fulltext_upgrade_ranges_and_current_pages() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let state = fulltext::prepare(&mut store, root.path());
    drop(store);
    let db = direct(root.path(), &config);
    let error = db.query(Sql::new("Unbounded vector limit", "",
        "SELECT to_tsvector('simple'::regconfig,body) FROM search s JOIN versions v ON v.seq=s.rowid WHERE v.origin=$1 AND v.version_id=$2"),
        aros_storage::params![state.source["ref"]["origin"].as_str().unwrap(),state.source["ref"]["version_id"].as_str().unwrap()]).err().unwrap();
    assert!(matches!(error, aros_storage::Error::Postgres { code, .. } if code == "54000"), "fixture exceeds the actual native vector bound");
    fulltext::legacy_prefix(&db, &state);
    drop(db);
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    fulltext::upgraded_and_revised(&mut store, &state);
    relevance::relevance_and_continuation(&mut store);
}

#[path = "support/nested_exchange.rs"]
mod nested_exchange;

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn english_phrases_keep_exact_results_after_position_limits() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    let long = "context ".repeat(17_000);
    let frequent = "coupled spacer ".repeat(300);
    for (id, title, body) in [
        ("late-adjacent", "Late adjacent", format!("latecase {long}superconducting resonance terminal")),
        ("late-separated", "Late separated", format!("latecase {long}superconducting intervening resonance terminal")),
        ("frequent-adjacent", "Frequent adjacent", format!("frequentcase {frequent}coupled cavity")),
        ("frequent-separated", "Frequent separated", format!("frequentcase {frequent}coupled gap cavity")),
        ("syntax-early", "Early compound", "syntaxcase sodium-chloride binding".to_owned()),
        ("syntax-late", "Late compound", format!("syntaxcase {long}sodium-chloride binding")),
        ("syntax-separated", "Separate words", format!("syntaxcase {long}sodium chloride binding")),
        ("title-body", "superconducting", "resonance".to_owned()),
    ] {
        let value = execute(&mut store, json!({"op":"publish", "scope":scope(), "kind":"material",
            "command_id":id, "object_id":id, "title":title, "text":body})).unwrap();
        assert_eq!(value["index_coverage"]["indexed_bytes"], body.len());
    }
    let mut differences = Vec::new();
    for (query, expected) in [
        ("\"superconducting resonance\"", vec!["late-adjacent"]),
        ("\"coupled cavity\"", vec!["frequent-adjacent"]),
        ("latecase NOT \"superconducting resonance\"", vec!["late-separated"]),
        ("frequentcase NOT \"coupled cavity\"", vec!["frequent-separated"]),
        ("\"superconducting\" + reso*", vec!["late-adjacent"]),
        ("coupled + cav*", vec!["frequent-adjacent"]),
        ("latecase AND superconducting AND resonance", vec!["late-adjacent", "late-separated"]),
        ("\"coupled cavity\" OR \"superconducting resonance\"", vec!["frequent-adjacent", "late-adjacent"]),
        ("latecase NOT (\"superconducting resonance\" AND terminal)", vec!["late-separated"]),
        ("(latecase OR frequentcase) NOT (\"superconducting resonance\" OR \"coupled cavity\")",
         vec!["frequent-separated", "late-separated"]),
        ("sodium-chloride", vec!["syntax-early", "syntax-late"]),
        ("\"sodium-chloride binding\"", vec!["syntax-early", "syntax-late"]),
        ("syntaxcase NOT sodium-chloride", vec!["syntax-separated"]),
        ("superconducting", vec!["late-adjacent", "late-separated", "title-body"]),
        ("cav*", vec!["frequent-adjacent", "frequent-separated"]),
    ] {
        let page = execute(&mut store, json!({"op":"find", "scope":scope(), "query":query, "limit":100})).unwrap();
        let mut found: Vec<_> = page["items"].as_array().unwrap().iter()
            .map(|item| item["ref"]["object_id"].as_str().unwrap().to_owned()).collect();
        found.sort();
        if found != expected {
            differences.push(format!("{query}: expected {expected:?}, got {found:?}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn lossless_phrase_matching_preserves_native_scores_and_saved_cursor() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let config = make_config(&pg);
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    for (id, title, body) in [
        ("title", "Optical resonance", "optical separated resonance ".repeat(100)),
        ("short", "Short note", "optical resonance".to_owned()),
        ("broad", "Broad account", format!("{}optical resonance", "optical separated resonance ".repeat(100))),
        ("late", "Retained late result", format!("{}optical resonance", "context ".repeat(17_000))),
    ] {
        execute(&mut store, json!({"op":"publish", "scope":scope(), "kind":"material",
            "command_id":id, "object_id":id, "title":title, "text":body})).unwrap();
    }
    let db = direct(root.path(), &config);
    // This is the pre-lossless match and score expression, including the
    // integer quantization stored in Native continuation cursors.
    let rows = db.query(Sql::new("original phrase scores", "", "SELECT s.rowid,v.object_id,
        CAST((4.0*ts_rank_cd(to_tsvector('simple'::regconfig,s.title),to_tsquery('simple'::regconfig,$1::text),32)
        +ts_rank_cd(to_tsvector('simple'::regconfig,s.body),to_tsquery('simple'::regconfig,$1::text),34))*1000000 AS BIGINT) AS score
        FROM search s JOIN versions v ON v.seq=s.rowid WHERE s.document @@ to_tsquery('simple'::regconfig,$1::text)
        ORDER BY score DESC,s.rowid"), ["'optical resonance'"]).unwrap();
    let original: Vec<(i64, String, i64)> = rows.iter()
        .map(|row| (row.get(0).unwrap(), row.get(1).unwrap(), row.get(2).unwrap())).collect();
    assert_eq!(original.len(), 3);
    let query = json!({"op":"find", "scope":scope(), "query":"\"optical resonance\"", "limit":1});
    let first = execute(&mut store, query.clone()).unwrap();
    assert_eq!(first["items"][0]["ref"]["object_id"], original[0].1);
    let mut cursor: Value = serde_json::from_slice(&STANDARD.decode(first["next_cursor"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(cursor["search_score"], original[0].2, "old hits must retain the original positional score");
    cursor["after"] = json!(original[0].0);
    cursor["search_score"] = json!(original[0].2);
    let saved = root.path().join("original-cursor.json");
    fs::write(&saved, serde_json::to_vec(&cursor).unwrap()).unwrap();
    drop(db);
    drop(store);
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let mut continuation = query;
    continuation["cursor"] = json!(STANDARD.encode(fs::read(saved).unwrap()));
    let mut remaining = Vec::new();
    loop {
        let page = execute(&mut store, continuation.clone()).unwrap();
        let id = page["items"][0]["ref"]["object_id"].as_str().unwrap().to_owned();
        remaining.push(id.clone());
        assert!(remaining.len() <= original.len());
        if page["next_cursor"].is_null() {
            break;
        }
        let cursor: Value = serde_json::from_slice(&STANDARD.decode(page["next_cursor"].as_str().unwrap()).unwrap()).unwrap();
        let expected = original.iter().find(|(_, old_id, _)| old_id == &id).unwrap();
        assert_eq!(cursor["search_score"], expected.2);
        continuation["cursor"] = page["next_cursor"].clone();
    }
    let mut expected: Vec<_> = original[1..].iter().map(|(_, id, _)| id.clone()).collect();
    expected.push("late".into());
    assert_eq!(remaining, expected, "existing hits continue once, followed by the newly matched late phrase");
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn nested_archive_closure_preserves_sources_copy_and_history() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let config = make_config(&pg);
    nested_exchange::exercise(root.path(), |path, origin| {
        let mut selected = config.clone();
        selected.namespace.push_str(&format!("_{origin}"));
        Store::open_with_storage(path, Some(origin), &selected).unwrap()
    });
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn full_scientific_fields_keep_complete_lexical_search_and_upgrade() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let state = search_fields::full_fields(&mut store, root.path());
    drop(store);
    let sql = aros_storage::Connection::open(root.path().join("universe.sqlite3"), &config.domain("universe")).unwrap();
    search_fields::schema6(&sql);
    drop(sql);
    let mut upgraded = Store::open_with_storage(root.path(), None, &config).unwrap();
    search_fields::full_fields_verify(&mut upgraded, root.path(), &state, true);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn scientific_field_windows_and_structured_change_opt_in() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    search_fields::field_windows(&mut store, root.path());
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn synthesis_discovery_keeps_kind_and_exact_scientific_location() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    search_fields::synthesis_discovery(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn scientific_search_fields_preserve_sources_locations_and_legacy_upgrade() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    // The existing offline transfer regenerates this derived projection rather
    // than copying a second content authority into the destination catalog.
    let mut initial = Store::open(root.path(), None).unwrap();
    let seed = search_fields::run(&mut initial, json!({"op":"publish","command_id":"seed",
        "scope":search_fields::scope(),"kind":"knowledge_synthesis","title":"Migration seed",
        "media_type":"application/json","text":json!({"summary":"migrationneedle", "planning":{"hash":"migrationnoise"}}).to_string()}));
    drop(initial);
    assert_eq!(Store::migrate_sqlite_to_postgres(root.path(), &config).unwrap().catalog_schema, 10);
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let migrated = search_fields::run(&mut store, json!({"op":"search_excerpts","scope":search_fields::scope(),
        "locations":[{"ref":seed["ref"],"pointer":"/summary","offset":0}]}));
    assert_eq!(migrated["items"][0]["excerpt"], "migrationneedle");
    let state = search_fields::exercise(&mut store);
    drop(store);
    let sql = aros_storage::Connection::open(root.path().join("universe.sqlite3"), &config.domain("universe")).unwrap();
    sql.execute_batch(aros_storage::Sql::new("legacy scientific index", "", "DROP TABLE search_field_chunks; DROP TABLE search_fields;
        UPDATE search SET body='internalhashmarker' WHERE rowid IN (SELECT seq FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id WHERE o.kind IN ('material_overview','knowledge_synthesis') AND v.media_type='application/json');
        UPDATE settings SET value='5' WHERE key='aros.catalog_schema';")).unwrap();
    drop(sql);
    let mut upgraded = Store::open_with_storage(root.path(), None, &config).unwrap();
    search_fields::verify(&mut upgraded, &state);
    let imported_root = tempfile::tempdir().unwrap();
    let mut imported_config = config.clone();
    imported_config.namespace.push_str("_import");
    let mut imported = Store::open_with_storage(imported_root.path(), None, &imported_config).unwrap();
    search_fields::exchange(&mut upgraded, &mut imported, &root.path().join("science.tar"), &state);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn searchable_changes_skip_internal_records() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    discovery::searchable_changes_skip_internal_records(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn knowledge_discovery_groups_sources_and_tracks_changes() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    discovery::objects_sources_and_changes(&mut store);
}

#[path = "support/relevance.rs"]
mod relevance;

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn relevance_preserves_frozen_pages_and_editable_topics() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    relevance::relevance_and_continuation(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn catalog_pages_preserve_exact_metadata_order_and_history() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    catalog_pages::exact_pages(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn cjk_discovery_reads_unspaced_source_bodies() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    cjk::discovery_reads_unspaced_source_bodies(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn cjk_fragments_phrases_prefixes_and_long_bodies() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store =
        Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap_or_else(|error| {
            panic!(
                "{error}: {}",
                fs::read_to_string(pg.directory.path().join("postgres.log")).unwrap()
            )
        });
    cjk::contract(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn legacy_search_upgrade_preserves_source_three_receipts_and_is_atomic() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), Some("old-search")).unwrap();
    let mut command = publication("first", "spectral 原材料 光谱");
    command["title"] = json!("光谱界的独立条件");
    let first = execute(&mut store, command.clone()).unwrap();
    execute(&mut store, publication("second", "spectral 原材料 光谱")).unwrap();
    let page = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","limit":1}),
    )
    .unwrap();
    let mut sequence_cursor: Value = serde_json::from_slice(&STANDARD.decode(page["next_cursor"].as_str().unwrap()).unwrap()).unwrap();
    sequence_cursor.as_object_mut().unwrap().remove("search_score");
    sequence_cursor["after"] = json!(1);
    let continuation = json!({"op":"find","scope":scope(),"query":"spectral","limit":1,
        "cursor":STANDARD.encode(serde_json::to_vec(&sequence_cursor).unwrap())});
    let expected_page = execute(&mut store, continuation.clone()).unwrap();
    assert_eq!(expected_page["items"][0]["ref"]["object_id"], "second");
    drop(store);
    let local = rusqlite::Connection::open(root.path().join("universe.sqlite3")).unwrap();
    local.execute_batch("UPDATE search SET title=(SELECT title FROM versions WHERE seq=search.rowid),body='spectral 原材料 光谱'; PRAGMA user_version=3;").unwrap();
    drop(local);
    let receipt = Store::migrate_sqlite_to_postgres(root.path(), &config).unwrap();
    assert_eq!(receipt.catalog_schema, 3);
    let db = direct(root.path(), &config);
    // Recreate an already-activated schema-3 destination with its original
    // source-3 receipt. Failed upgrade DDL and index updates must both roll back.
    sql(&db, "ALTER TABLE search DROP COLUMN title_tokens, DROP COLUMN body_tokens;
        DROP FUNCTION universe_search_phrase(TEXT[], JSONB);
        DROP FUNCTION universe_search_terms(JSONB);
        DROP FUNCTION universe_search_tokens(TEXT);
        UPDATE search SET title=(SELECT title FROM versions WHERE seq=search.rowid),body='spectral 原材料 光谱';
        UPDATE settings SET value='3' WHERE key='aros.catalog_schema';
        CREATE FUNCTION fail_search_upgrade() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
          IF NEW.rowid=2 THEN RAISE EXCEPTION 'fixture index failure'; END IF; RETURN NEW; END $$;
        CREATE TRIGGER fail_search_upgrade BEFORE UPDATE ON search FOR EACH ROW EXECUTE FUNCTION fail_search_upgrade();");
    assert!(Store::open_with_storage(root.path(), None, &config).is_err());
    assert_eq!(
        db.query_row(
            Sql::new(
                "old schema",
                "",
                "SELECT value FROM settings WHERE key='aros.catalog_schema'"
            ),
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "3"
    );
    assert_eq!(
        db.query_row(
            Sql::new(
                "old projection",
                "",
                "SELECT body FROM search WHERE rowid=1"
            ),
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "spectral 原材料 光谱"
    );
    assert!(db
        .query_row(
            Sql::new(
                "rolled back index function",
                "",
                "SELECT to_regprocedure('universe_search_tokens(text)') IS NULL"
            ),
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    sql(
        &db,
        "DROP TRIGGER fail_search_upgrade ON search; DROP FUNCTION fail_search_upgrade()",
    );
    let barrier = Arc::new(Barrier::new(3));
    let threads = (0..3)
        .map(|_| {
            let path = root.path().to_owned();
            let config = config.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                let mut store = Store::open_with_storage(path, None, &config).unwrap();
                let found = execute(
                    &mut store,
                    json!({"op":"find","scope":scope(),"query":"光谱"}),
                )
                .unwrap();
                assert_eq!(found["items"].as_array().unwrap().len(), 2);
            })
        })
        .collect::<Vec<_>>();
    for thread in threads {
        thread.join().unwrap();
    }
    // A receipt retry must also repair a missing matcher on a current schema,
    // before a subsequent normal open has a chance to repair it.
    sql(&db, "DROP FUNCTION universe_search_phrase(TEXT[], JSONB)");
    assert_eq!(
        Store::migrate_sqlite_to_postgres(root.path(), &config).unwrap(),
        receipt
    );
    assert!(db
        .query_row(
            Sql::new(
                "restored phrase matcher",
                "",
                "SELECT to_regprocedure('universe_search_phrase(text[],jsonb)') IS NOT NULL",
            ),
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap());
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    assert_eq!(execute(&mut store, command).unwrap(), first);
    assert_eq!(execute(&mut store, continuation).unwrap(), expected_page);
    let original = execute(&mut store, read(&first["ref"])).unwrap();
    assert_eq!(original["text"], "spectral 原材料 光谱");
    assert_eq!(original["object"], first);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn category_classification_paging_and_parsed_scope_match_sqlite() {
    let pg = Pg::launch();
    for test in [
        category::classification,
        category::paging,
        category::parsed_sources_and_scope,
        category::current_source_snapshot,
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
        test(&mut store);
    }
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn semantic_identity_projection_search_scope_and_cut_match_sqlite() {
    let pg = Pg::launch();
    for test in [
        material_identity::classification_and_search,
        material_identity::visibility_and_neutrality,
        material_identity::snapshot_and_revision,
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
        test(&mut store);
    }
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn neutral_overview_cut_legacy_absence_and_parsed_versions_match_sqlite() {
    let pg = Pg::launch();
    for test in [
        overview_cut::legacy_and_absence_survive_paging,
        overview_cut::parsed_sources_pin_their_own_overview,
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
        test(&mut store);
    }
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn publication_receipt_keeps_original_version_and_owner() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    publication_receipt::recovered_publication(&mut store);
}

use aros_storage::{
    BackendConfig, Connection, PostgresConfig, Sql, StoreConfig, TlsMode, TransactionBehavior,
};
use aros_universe::{Error, Request, Store};
use postgres::Pg;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    sync::{mpsc, Arc, Barrier},
    thread,
    time::Duration,
};

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn batched_relations_share_cut_and_keep_individual_cursors() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    relations::batched_relations_share_cut_and_keep_individual_cursors(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn incoming_history_keeps_exact_targets_at_source_cut() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    relations::incoming_history_keeps_exact_targets_at_source_cut(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn catalog_cut_pins_related_sources() {
    let pg = Pg::launch();
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &make_config(&pg)).unwrap();
    relations::catalog_cut_pins_related_sources(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn incoming_relations_preserve_visible_versions_and_stable_pages() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    relations::incident_relations(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn incoming_relations_preserve_historical_material_lineage() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    relations::historical_lineage(&mut store);
}

fn make_config(pg: &Pg) -> StoreConfig {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let connection_ref = format!("AROS_UNIVERSE_TEST_{id}");
    std::env::set_var(
        &connection_ref,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: format!("aros_test_{id}"),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref,
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 5000,
            operation_timeout_ms: 10000,
        }),
    };
    // The shared fixture bootstraps a SQL_ASCII maintenance database. Research
    // catalogs use a UTF-8 database; keep both account schemas in that database.
    {
        let db = Connection::open("", &config.domain("fixture")).unwrap();
        let exists: bool = db
            .query_row(
                Sql::new(
                    "Unicode fixture database",
                    "",
                    "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname='universe_fixture')",
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        if !exists {
            sql(&db, "CREATE DATABASE universe_fixture ENCODING 'UTF8' LC_COLLATE 'C.UTF-8' LC_CTYPE 'C.UTF-8' TEMPLATE template0");
        }
    }
    if let BackendConfig::Postgres(pg_config) = &config.backend {
        std::env::set_var(
            &pg_config.connection_ref,
            format!(
                "host=localhost port={} user=aros_fixture dbname=universe_fixture",
                pg.port
            ),
        );
    }
    config
}
fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"workspace"})
}
fn execute(store: &mut Store, value: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(value).unwrap())
}
fn publication(id: &str, text: &str) -> Value {
    json!({"op":"publish","command_id":id,"scope":scope(),"object_id":id,
           "kind":"material","title":id,"text":text})
}
fn read(reference: &Value) -> Value {
    json!({"op":"read","ref":reference,"scope":scope()})
}
fn sql(connection: &Connection, text: &str) {
    connection
        .execute_batch(Sql::new("fixture operation", "", text))
        .unwrap();
}
fn direct(root: &Path, config: &StoreConfig) -> Connection {
    Connection::open(root.join("universe.sqlite3"), &config.domain("universe")).unwrap()
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn multiword_fulltext_search_preserves_category_and_connection() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let query = "bounded box-constrained least squares benchmark reference objective";
    for (id, kind) in [("notes-result", "note"), ("paper-result", "paper")] {
        execute(&mut store, json!({"op":"publish","scope":scope(),"command_id":id,
            "object_id":id,"kind":kind,"title":id,"text":query})).unwrap();
    }
    for i in 0..1000 {
        let id = format!("unrelated-note-{i}");
        execute(&mut store, json!({"op":"publish","scope":scope(),"command_id":id,
            "object_id":id,"kind":"note","title":id,"text":"unrelated optical simulation"})).unwrap();
    }
    let started = std::time::Instant::now();
    let result = execute(&mut store, json!({"op":"find","scope":scope(),
        "query":query,"category":"notes","limit":20}));
    eprintln!("full-text result after {:?}: {:?}", started.elapsed(), result.as_ref().err());
    let result = result.unwrap();
    let items = result["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["ref"]["object_id"], "notes-result");
    assert_eq!(execute(&mut store, read(&items[0]["ref"])).unwrap()["text"], query);
    let connection = direct(root.path(), &config);
    sql(&connection, "SET statement_timeout=20");
    let error = connection.query(Sql::new("server deadline fixture", "", "SELECT pg_sleep(1)"), [])
        .err().expect("server query cancellation");
    assert!(matches!(&error, aros_storage::Error::Postgres { code, .. } if code == "57014"), "{error:?}");
    let error = Error::from(error);
    assert_eq!(error.code(), "timeout");
    assert!(error.to_string().contains("57014"));
    assert_eq!(connection.query_row(Sql::new("after server cancellation", "", "SELECT 42::bigint"), [], |row| row.get::<_, i64>(0)).unwrap(), 42);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn full_text_query_contract() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let temp = tempfile::tempdir().unwrap();
    let mut pg_store = Store::open_with_storage(temp.path().join("pg"), None, &config).unwrap();
    let mut sqlite = Store::open(temp.path().join("sqlite"), None).unwrap();
    for (id, text) in [
        ("first", "spectral method alpha"),
        ("second", "spectral another method beta"),
        ("third", "method constructor's quoted material 2608.10105 long-term notes/memory.md"),
        (
            "fourth",
            "context_limit resume_run \u{539f}\u{6750}\u{6599}",
        ),
    ] {
        execute(&mut sqlite, publication(id, text)).unwrap();
        execute(&mut pg_store, publication(id, text)).unwrap();
    }
    for query in [
        "\"spectral\" AND \"method\"",
        "\"spectral method\"",
        "spectral NOT alpha",
        "(alpha OR beta) AND method",
        "spectral method",
        "spect*",
        "\"spectral\" + \"method\"",
        "\"constructor's\"",
        "constructor's",
        "2608.10105",
        "long-term",
        "notes/memory.md",
        "\"context_limit\" AND \"resume_run\"",
        "\"\u{539f}\u{6750}\u{6599}\"",
    ] {
        let request = json!({"op":"find","scope":scope(),"query":query});
        let selected = |value: Value| {
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["ref"]["object_id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            selected(execute(&mut pg_store, request.clone()).unwrap()),
            selected(execute(&mut sqlite, request).unwrap()),
            "{query}"
        );
    }
    for (terms, expected) in [
        (vec!["spectral method"], vec!["first"]),
        (vec!["spectral", "method"], vec!["first", "second", "third"]),
    ] {
        let request = json!({"op":"discover","scope":scope(),"query":"spectral method","terms":terms});
        for store in [&mut pg_store, &mut sqlite] {
            let result = execute(store, request.clone()).unwrap();
            let mut ids: Vec<_> = result["items"].as_array().unwrap().iter()
                .map(|item| item["ref"]["object_id"].as_str().unwrap()).collect();
            ids.sort();
            assert_eq!(ids, expected);
        }
    }
    for query in [
        "NEAR(alpha beta)",
        "body:alpha",
        "^alpha",
        "\"spectral method\"*",
        "\"context_limit\"*",
        "\"unterminated",
    ] {
        assert!(
            matches!(
                execute(
                    &mut pg_store,
                    json!({"op":"find","scope":scope(),"query":query})
                ),
                Err(Error::Invalid(_))
            ),
            "{query}"
        );
    }
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn migration_preserves_catalog_files_exchange_and_receipts_across_restart() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("local");
    let mut local = Store::open(&root, Some("origin-local")).unwrap();
    let original = execute(&mut local, publication("paper", "spectral original")).unwrap();
    let asset = temp.path().join("asset.bin");
    fs::write(&asset, [0, 255, 1, 254, 0]).unwrap();
    let command = json!({"op":"publish","command_id":"asset","scope":scope(),"kind":"dataset",
        "title":"binary evidence","source_path":asset,"media_type":"application/octet-stream",
        "metadata":{"assets":[{"path":"workspace/data/raw.bin","version":"immutable-v1"}]},
        "sources":[{"ref":original["ref"],"range":{"start":0,"end":17},"condition":"original"}],
        "relations":[{"predicate":"derived_from","target":original["ref"],
            "conditions":{"hypothesis":"conditional"},"sources":[{"step_id":"step-7"}]}]});
    let asset_record = execute(&mut local, command.clone()).unwrap();
    fs::remove_file(asset).unwrap();
    let mut revised = publication("revise", "spectral corrected");
    revised["object_id"] = original["ref"]["object_id"].clone();
    revised["expected_version"] = original["ref"]["version_id"].clone();
    let latest = execute(&mut local, revised).unwrap();
    let mut remote = Store::open(temp.path().join("remote"), Some("origin-remote")).unwrap();
    let foreign = execute(&mut remote, publication("paper", "spectral foreign")).unwrap();
    let bundle = execute(
        &mut remote,
        json!({"op":"export_bundle","scope":scope(),
        "refs":[foreign["ref"]],"destination":temp.path().join("foreign.tar")}),
    )
    .unwrap();
    let import = json!({"op":"import_bundle","command_id":"import","scope":scope(),
        "source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]});
    let accepted = execute(&mut local, import.clone()).unwrap();
    fs::remove_file(bundle["destination"].as_str().unwrap()).unwrap();
    // Pin a SQLite cursor before migration and use it against the same PG sequence.
    let page_request = json!({"op":"find","scope":scope(),"limit":1});
    let page = execute(&mut local, page_request.clone()).unwrap();
    let continuation = json!({"op":"find","scope":scope(),"limit":1,"cursor":page["next_cursor"]});
    let expected_page = execute(&mut local, continuation.clone()).unwrap();
    let records = [&original, &asset_record, &latest, &foreign];
    let expected: Vec<_> = records
        .iter()
        .map(|r| execute(&mut local, read(&r["ref"])).unwrap())
        .collect();
    let sha = asset_record["sha256"].as_str().unwrap();
    let content_path = root.join("content").join(&sha[..2]).join(sha);
    let inode = fs::metadata(&content_path).unwrap().ino();
    assert!(matches!(
        Store::open_with_storage(&root, None, &config),
        Err(Error::Conflict(_))
    ));
    let receipt = Store::migrate_sqlite_to_postgres(&root, &config).unwrap();
    assert_eq!(receipt.origin, "origin-local");
    assert_eq!(receipt.namespace, format!("{}_universe", config.namespace));
    assert_eq!(receipt.rows["versions"], 4);
    assert_eq!(receipt.rows["objects"], 3);
    assert_eq!(receipt.rows["commands"], 4);
    assert_eq!(receipt.verified_content_files, 4);
    assert_eq!(inode, fs::metadata(&content_path).unwrap().ino());
    // Both a newly opened SQLite owner and an already-open upgraded owner are fenced.
    assert!(matches!(Store::open(&root, None), Err(Error::Conflict(_))));
    assert!(matches!(
        execute(&mut local, publication("late-sqlite", "late")),
        Err(Error::Conflict(_))
    ));
    let mut store = Store::open_with_storage(&root, None, &config).unwrap();
    let db = direct(&root, &config);
    assert!(db
        .query_row(
            Sql::new(
                "TLS evidence",
                "",
                "SELECT ssl FROM pg_stat_ssl WHERE pid=pg_backend_pid()"
            ),
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    for (record, before) in records.iter().zip(&expected) {
        assert_eq!(execute(&mut store, read(&record["ref"])).unwrap(), *before);
    }
    assert_eq!(execute(&mut store, command.clone()).unwrap(), asset_record);
    assert_eq!(execute(&mut store, import).unwrap(), accepted);
    assert_eq!(execute(&mut store, continuation).unwrap(), expected_page);
    let related = execute(
        &mut store,
        json!({"op":"related","scope":scope(),"ref":asset_record["ref"]}),
    )
    .unwrap();
    assert_eq!(
        related["items"][0]["conditions"],
        json!({"hypothesis":"conditional"})
    );
    let history = execute(
        &mut store,
        json!({"op":"history","scope":scope(),"origin":"origin-remote","object_id":"paper"}),
    )
    .unwrap();
    assert_eq!(history["items"][0], foreign);
    let found = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral"}),
    )
    .unwrap();
    assert_eq!(found["items"].as_array().unwrap().len(), 2);
    let after = execute(&mut store, publication("after-migration", "spectral next")).unwrap();
    let seq: i64 = db
        .query_row(
            Sql::new("new sequence", "", "SELECT MAX(seq) FROM versions"),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(seq > receipt.last_version_seq);
    drop(store);
    // Simulate a lost activation write/response after the PG transaction committed.
    fs::remove_file(root.join("universe-storage.json")).unwrap();
    assert_eq!(
        Store::migrate_sqlite_to_postgres(&root, &config).unwrap(),
        receipt
    );
    let output = Command::new(env!("CARGO_BIN_EXE_aros-universe"))
        .args(["migrate-state", "--data-dir"])
        .arg(&root)
        .env(
            "AROS_RESEARCH_STORAGE_JSON",
            serde_json::to_string(&config).unwrap(),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["result"],
        serde_json::to_value(&receipt).unwrap()
    );
    let mut store = Store::open_with_storage(&root, None, &config).unwrap();
    assert_eq!(
        execute(&mut store, read(&after["ref"])).unwrap()["object"],
        after
    );
    assert_eq!(execute(&mut store, command).unwrap(), asset_record);
    let bundle = execute(
        &mut store,
        json!({"op":"export_bundle","scope":scope(),
        "refs":[asset_record["ref"],latest["ref"],foreign["ref"],after["ref"]],
        "destination":temp.path().join("migrated.tar")}),
    )
    .unwrap();
    let mut destination = Store::open(temp.path().join("receiver"), Some("receiver")).unwrap();
    execute(
        &mut destination,
        json!({"op":"import_bundle","command_id":"receive","scope":scope(),
        "source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]}),
    )
    .unwrap();
    assert_eq!(
        execute(&mut destination, read(&asset_record["ref"])).unwrap(),
        expected[1]
    );
    assert_eq!(
        execute(&mut destination, read(&foreign["ref"])).unwrap(),
        expected[3]
    );
    // A changed original catalog is not silently merged over newer PG work.
    let sqlite = rusqlite::Connection::open(root.join("universe.sqlite3")).unwrap();
    sqlite
        .execute(
            "UPDATE commands SET request_hash='changed' WHERE command_id='asset'",
            [],
        )
        .unwrap();
    assert!(matches!(
        Store::migrate_sqlite_to_postgres(&root, &config),
        Err(Error::Conflict(_))
    ));
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn postgres_transactions_scope_watermarks_and_import_use_one_owner() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("catalog");
    let mut store = Store::open_with_storage(&root, Some("node"), &config).unwrap();
    assert!(!root.join("universe.sqlite3").exists());
    let base = execute(&mut store, publication("base", "spectral base")).unwrap();
    let second = execute(&mut store, publication("second", "spectral second")).unwrap();
    let first_page = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","limit":1}),
    )
    .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let writers: Vec<_> = (0..2)
        .map(|i| {
            let root = root.clone();
            let config = config.clone();
            let barrier = barrier.clone();
            let base = base.clone();
            thread::spawn(move || {
                let mut store = Store::open_with_storage(root, None, &config).unwrap();
                let mut request = publication(&format!("writer-{i}"), "updated");
                request["object_id"] = base["ref"]["object_id"].clone();
                request["expected_version"] = base["ref"]["version_id"].clone();
                barrier.wait();
                execute(&mut store, request)
            })
        })
        .collect();
    let results: Vec<_> = writers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(Error::Conflict(_))))
            .count(),
        1
    );
    let next = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"query":"spectral","cursor":first_page["next_cursor"]}),
    )
    .unwrap();
    assert_eq!(next["items"][0], second);
    let other = json!({"user_id":"other","workspace_id":"workspace"});
    assert_eq!(
        execute(&mut store, json!({"op":"find","scope":other})).unwrap()["items"],
        json!([])
    );
    assert!(matches!(
        execute(
            &mut store,
            json!({"op":"read","scope":other,"ref":base["ref"]})
        ),
        Err(Error::NotFound)
    ));
    let project = json!({"user_id":"owner","workspace_id":"workspace","project_id":"project-a"});
    let mut request = publication("project", "scoped material");
    request["scope"] = project.clone();
    let scoped = execute(&mut store, request).unwrap();
    assert!(execute(
        &mut store,
        json!({"op":"read","scope":project,"ref":base["ref"]})
    )
    .is_ok());
    assert!(matches!(
        execute(
            &mut store,
            json!({"op":"read","scope":{"user_id":"owner","workspace_id":"workspace","project_id":"project-b"},"ref":scoped["ref"]})
        ),
        Err(Error::NotFound)
    ));
    // Two authenticated namespaces can use identical origin/object/command IDs.
    let second_config = make_config(&pg);
    let mut isolated = Store::open_with_storage(
        temp.path().join("other-account"),
        Some("node"),
        &second_config,
    )
    .unwrap();
    assert_eq!(
        execute(&mut isolated, json!({"op":"find","scope":scope()})).unwrap()["items"],
        json!([])
    );
    assert!(execute(&mut isolated, publication("base", "other account")).is_ok());
    let db = direct(&root, &config);
    sql(&db, "CREATE FUNCTION reject_command() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.command_id='fail' THEN RAISE EXCEPTION 'fixture'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_command BEFORE INSERT ON commands FOR EACH ROW EXECUTE FUNCTION reject_command();");
    let failed = publication("fail", "failed commit");
    assert!(execute(&mut store, failed.clone()).is_err());
    assert_eq!(
        execute(
            &mut store,
            json!({"op":"find","scope":scope(),"query":"\"failed commit\""})
        )
        .unwrap()["items"],
        json!([])
    );
    sql(
        &db,
        "DROP TRIGGER fail_command ON commands; DROP FUNCTION reject_command()",
    );
    assert!(execute(&mut store, failed).is_ok());
    // Writer admission precedes sequence allocation, so pages cannot skip a
    // delayed lower sequence after a higher sequence commits.
    let mut blocker = direct(&root, &config);
    let lock = blocker
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    lock.query_row(
        Sql::new(
            "fixture writer lock",
            "",
            "SELECT 1::bigint FROM pg_advisory_xact_lock(hashtextextended(current_schema(),0))",
        ),
        [],
        |_| Ok(()),
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let writer_root = root.clone();
    let writer_config = config.clone();
    let delayed = thread::spawn(move || {
        let mut store = Store::open_with_storage(writer_root, None, &writer_config).unwrap();
        let result = execute(&mut store, publication("delayed", "spectral delayed"));
        tx.send(result).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    let pinned = execute(&mut store, json!({"op":"find","scope":scope(),"limit":1})).unwrap();
    assert!(!pinned["next_cursor"].is_null());
    lock.commit().unwrap();
    let added = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    delayed.join().unwrap();
    let continuation = execute(
        &mut store,
        json!({"op":"find","scope":scope(),"cursor":pinned["next_cursor"]}),
    )
    .unwrap();
    assert!(continuation["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["ref"] != added["ref"]));
    // A real PG import must preserve foreign origin and its recorded sources.
    let mut foreign = Store::open(temp.path().join("foreign"), Some("foreign")).unwrap();
    let record = execute(&mut foreign, publication("foreign", "spectral foreign")).unwrap();
    let bundle = execute(
        &mut foreign,
        json!({"op":"export_bundle","scope":scope(),
        "refs":[record["ref"]],"destination":temp.path().join("foreign.tar")}),
    )
    .unwrap();
    let import = json!({"op":"import_bundle","command_id":"foreign","scope":scope(),
        "source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]});
    let accepted = execute(&mut store, import.clone()).unwrap();
    fs::remove_file(bundle["destination"].as_str().unwrap()).unwrap();
    assert_eq!(execute(&mut store, import).unwrap(), accepted);
    assert_eq!(
        execute(&mut store, read(&record["ref"])).unwrap()["object"],
        record
    );
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn migration_reopens_the_relocated_catalog_only_through_its_retained_identity() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("research");
    let new = temp.path().join("moved");
    let root = old.join("universe");
    let moved = new.join("universe");
    let mut local = Store::open(&root, Some("original")).unwrap();
    let item = execute(&mut local, publication("sample", "retained text")).unwrap();
    drop(local);
    let receipt = Store::migrate_sqlite_to_postgres(&root, &config).unwrap();

    fs::rename(&old, &new).unwrap();
    // Even an intact marker at a different location cannot rebind the catalog.
    assert!(matches!(
        Store::open_with_storage(&moved, None, &config),
        Err(Error::Conflict(_))
    ));
    // service relocate-state leaves this alias for the original research tree.
    std::os::unix::fs::symlink(&new, &old).unwrap();
    for path in [&root, &moved] {
        let mut store = Store::open_with_storage(path, None, &config).unwrap();
        assert_eq!(
            execute(&mut store, read(&item["ref"])).unwrap()["text"],
            "retained text"
        );
        drop(store);
        assert_eq!(
            Store::migrate_sqlite_to_postgres(path, &config).unwrap(),
            receipt
        );
    }
    fs::remove_file(&old).unwrap();
    // A stale alias to a fresh, empty tree must not activate it as this catalog.
    let empty = temp.path().join("empty");
    fs::create_dir_all(empty.join("universe/content")).unwrap();
    std::os::unix::fs::symlink(&empty, &old).unwrap();
    assert!(matches!(
        Store::open_with_storage(&root, None, &config),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        Store::open_with_storage(&moved, None, &config),
        Err(Error::Conflict(_))
    ));
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn migration_is_atomic_retryable_and_never_selects_an_empty_alternate() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let temp = tempfile::tempdir().unwrap();
    let empty_root = temp.path().join("missing-content");
    drop(Store::open(&empty_root, None).unwrap());
    fs::remove_dir(empty_root.join("content")).unwrap();
    assert!(matches!(
        Store::migrate_sqlite_to_postgres(&empty_root, &config),
        Err(Error::Integrity(_))
    ));
    let root = temp.path().join("source");
    let mut source = Store::open(&root, Some("source")).unwrap();
    let record = execute(&mut source, publication("source", "immutable bytes")).unwrap();
    let sha = record["sha256"].as_str().unwrap();
    let content = root.join("content").join(&sha[..2]).join(sha);
    let bytes = fs::read(&content).unwrap();
    fs::write(&content, vec![b'!'; bytes.len()]).unwrap();
    assert!(matches!(
        Store::migrate_sqlite_to_postgres(&root, &config),
        Err(Error::Integrity(_))
    ));
    assert!(!root.join("universe-storage.json").exists());
    fs::write(&content, bytes).unwrap();
    let db = direct(&root, &config);
    sql(&db, include_str!("../src/schema_postgres.sql"));
    sql(&db, "CREATE FUNCTION migration_failure() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture interruption'; END $$; CREATE TRIGGER fail_migration BEFORE INSERT ON commands FOR EACH ROW EXECUTE FUNCTION migration_failure();");
    assert!(Store::migrate_sqlite_to_postgres(&root, &config).is_err());
    let count: i64 = db.query_row(Sql::new("migration rollback", "", "SELECT (SELECT COUNT(*) FROM objects)+(SELECT COUNT(*) FROM contents)+(SELECT COUNT(*) FROM versions)+(SELECT COUNT(*) FROM settings)"), [], |r| r.get(0)).unwrap();
    assert_eq!(count, 0);
    assert!(!root.join("universe-storage.json").exists());
    assert_eq!(
        execute(&mut source, read(&record["ref"])).unwrap()["text"],
        "immutable bytes"
    );
    sql(
        &db,
        "DROP TRIGGER fail_migration ON commands; DROP FUNCTION migration_failure()",
    );
    Store::migrate_sqlite_to_postgres(&root, &config).unwrap();
    let different = make_config(&pg);
    assert!(matches!(
        Store::open_with_storage(&root, None, &different),
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        Store::open_with_storage(temp.path().join("missing-files"), None, &config),
        Err(Error::Conflict(_))
    ));
    // Even if the selected server loses its catalog, activation cannot silently
    // recreate it, nor can an unrelated populated target be overwritten.
    sql(
        &db,
        &format!(
            "DROP SCHEMA {} CASCADE",
            config.domain("universe").namespace
        ),
    );
    assert!(matches!(
        Store::open_with_storage(&root, None, &config),
        Err(Error::Conflict(_))
    ));
    Store::migrate_sqlite_to_postgres(&root, &config).unwrap();
    let another_root = temp.path().join("another");
    let mut another = Store::open(&another_root, Some("other-source")).unwrap();
    execute(&mut another, publication("another", "different source")).unwrap();
    assert!(matches!(
        Store::migrate_sqlite_to_postgres(&another_root, &config),
        Err(Error::Conflict(_))
    ));
}

#[path = "support/exact_scope.rs"]
mod exact_scope;

#[test]
#[ignore = "requires isolated local PostgreSQL binaries, TLS and loopback sockets"]
fn exact_project_scope_selects_before_pagination_and_counts() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    exact_scope::project_library(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn collection_discovery_keeps_paths_and_current_members() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let state = collection_discovery::exercise(&mut store);
    drop(store);
    let receipt = Store::migrate_sqlite_to_postgres(root.path(), &config).unwrap();
    assert_eq!(receipt.catalog_schema, 10);
    let mut reopened = Store::open_with_storage(root.path(), None, &config).unwrap();
    collection_discovery::verify(&mut reopened, &state);
    drop(reopened);
    let connection = aros_storage::Connection::open(root.path().join("universe.sqlite3"), &config.domain("universe")).unwrap();
    connection.execute_batch(aros_storage::Sql::new("simulate old collection projection", "",
        "DROP TABLE collection_members; UPDATE search SET body='secrethashmarker' WHERE rowid IN (SELECT seq FROM versions WHERE metadata::jsonb#>>'{collection,schema_version}'='1'); UPDATE settings SET value='4' WHERE key='aros.catalog_schema'")).unwrap();
    drop(connection);
    let mut upgraded = Store::open_with_storage(root.path(), None, &config).unwrap();
    collection_discovery::verify(&mut upgraded, &state);
    collection_discovery::import_collection(&mut upgraded);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn archive_collection_currentness_follows_exact_source_versions() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    collection_discovery::archive_currentness(&mut store);
}

#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn nested_archives_follow_retained_outer_sources_without_cycles() {
    let pg = Pg::launch();
    let config = make_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    collection_discovery::nested_archive_currentness(&mut store);
}
