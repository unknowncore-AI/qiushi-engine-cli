use aros_storage::{params, Connection, Sql};
use aros_universe::{Request, Store, TEXT_INDEX_LIMIT_BYTES};
use serde_json::{json, Value};
use std::{fmt::Write, path::Path};

fn scope() -> Value { json!({"user_id":"fulltext","workspace_id":"research"}) }
fn run(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}
fn find(store: &mut Store, query: &str) -> Value {
    run(store, json!({"op":"find","scope":scope(),"query":query}))
}

pub fn nul_characters_preserve_content_and_search(store: &mut Store) {
    for (id, text, query) in [
        ("nul-latin", "prefixalpha\0suffixomega", "\"prefixalpha suffixomega\""),
        ("nul-cjk", "光\0谱 mixed\0research", "光谱 AND \"mixed research\""),
    ] {
        let request = json!({"op":"publish","command_id":id,"object_id":id,
            "scope":scope(),"kind":"representation","title":"Retained parsed content","text":text});
        let saved = run(store, request.clone());
        assert_eq!(saved["index_coverage"]["body"], "complete");
        assert_eq!(saved["index_coverage"]["indexed_bytes"], text.len());
        assert_eq!(find(store, query)["items"][0]["ref"], saved["ref"]);
        assert_eq!(run(store, request)["ref"], saved["ref"]);
        let read = run(store, json!({"op":"read","scope":scope(),"ref":saved["ref"],"limit":4096}));
        assert_eq!(read["text"], text);
        let offset = text.find('\0').unwrap() + 1;
        let tail = run(store, json!({"op":"read","scope":scope(),"ref":saved["ref"],"offset":offset,"limit":4096}));
        assert_eq!(tail["text"], &text[offset..]);
    }
    for query in ["prefixalphasuffixomega", "mixedresearch"] {
        assert!(find(store, query)["items"].as_array().unwrap().is_empty());
    }
    let summary = "fieldalpha\0fieldomega 光\0谱";
    let canonical = json!({"summary":summary}).to_string();
    let saved = run(store, json!({"op":"publish","command_id":"nul-fields","scope":scope(),
        "kind":"knowledge_synthesis","title":"Retained scientific fields","media_type":"application/json",
        "text":canonical}));
    assert_eq!(find(store, "\"fieldalpha fieldomega\"")["items"][0]["ref"], saved["ref"]);
    let read = run(store, json!({"op":"read","scope":scope(),"ref":saved["ref"],"limit":4096}));
    assert_eq!(read["text"], canonical);
    let fields = run(store, json!({"op":"search_field","scope":scope(),"ref":saved["ref"],
        "ordinal":0,"offset":0,"limit":4096}));
    assert_eq!(fields["field"]["pointer"], "/summary");
    assert_eq!(fields["field"]["text"], summary);
}

pub struct State {
    pub source: Value,
    summary: Value,
    text: String,
    field: String,
    locations: Vec<Value>,
    cursor: Value,
}

pub fn prepare(store: &mut Store, root: &Path) -> State {
    // Enough distinct lexemes to exceed PostgreSQL's 1 MiB TSVECTOR limit,
    // plus a phrase straddling the former UTF-8 prefix boundary.
    let mut text = "prefixmarker bridge elsewhere. ".to_owned();
    while text.len() + 8 < TEXT_INDEX_LIMIT_BYTES { text.push_str("context "); }
    while text.len() < TEXT_INDEX_LIMIT_BYTES - 4 { text.push(' '); }
    text.push_str("bridge\nboundary. ");
    for i in 0..90_000 { write!(text, "distinctlexeme{i:06} ").unwrap(); }
    text.push_str("研究 resonant photon terminalneedle.");
    let path = root.join("long-source.txt");
    std::fs::write(&path, &text).unwrap();
    let source = run(store, json!({"op":"publish","command_id":"fulltext-source","object_id":"fulltext-source",
        "scope":scope(),"kind":"note","title":"Broad research notebook","source_path":path,"media_type":"text/plain"}));
    assert_eq!(source["index_coverage"]["body"], "complete");
    assert_eq!(source["index_coverage"]["indexed_bytes"], text.len());
    for query in ["prefixmarker AND terminalneedle", "\"bridge boundary\"", "\"resonant photon\"", "terminalnee*"] {
        assert_eq!(find(store, query)["items"][0]["ref"], source["ref"], "{query}");
    }
    assert!(find(store, "prefixmarker NOT terminalneedle")["items"].as_array().unwrap().is_empty());
    let mut locations = Vec::new();
    for (query, expected) in [("terminalneedle", "terminalneedle"), ("\"bridge boundary\"", "bridge\nboundary")] {
        let page = run(store, json!({"op":"discover","scope":scope(),"query":query}));
        let hit = &page["items"][0];
        let location = hit["excerpt_location"].clone();
        assert!(location.get("pointer").is_none());
        assert_eq!(location["ref"], source["ref"]);
        let offset = location["offset"].as_u64().unwrap() as usize;
        assert!(offset > TEXT_INDEX_LIMIT_BYTES - 1000);
        assert!(hit["excerpt"].as_str().unwrap().contains(expected));
        assert_eq!(hit["excerpt_start"], text[..offset].chars().count());
        let read = run(store, json!({"op":"read","scope":scope(),"ref":source["ref"],"offset":offset,"limit":4096}));
        assert!(read["text"].as_str().unwrap().starts_with(hit["excerpt"].as_str().unwrap()));
        locations.push(location);
    }
    let field = format!("{}\n科学结果 finalfieldphrase photon", "条件。".repeat(TEXT_INDEX_LIMIT_BYTES / 3));
    let summary = run(store, json!({"op":"publish","command_id":"fulltext-summary","object_id":"fulltext-summary",
        "scope":scope(),"kind":"knowledge_synthesis","title":"Scientific interpretation","media_type":"application/json",
        "text":json!({"summary":field,"planning":{"internal":"owneronlymarker"}}).to_string()}));
    assert_eq!(summary["index_coverage"]["reason"], "structured_fields_only");
    let hit = run(store, json!({"op":"discover","scope":scope(),"query":"\"finalfieldphrase photon\""}));
    let location = hit["items"][0]["excerpt_location"].clone();
    assert_eq!(location["pointer"], "/summary");
    assert!(location["offset"].as_u64().unwrap() > TEXT_INDEX_LIMIT_BYTES as u64);
    assert!(hit["items"][0]["excerpt"].as_str().unwrap().contains("finalfieldphrase photon"));
    locations.push(location);
    assert!(find(store, "owneronlymarker")["items"].as_array().unwrap().is_empty());
    let title = run(store, json!({"op":"publish","command_id":"fulltext-title","scope":scope(),"kind":"topic",
        "title":"terminalneedle","text":"Focused result.","metadata":{"document_profile":{"aliases":["fulltextalias"]}}}));
    assert_eq!(find(store, "fulltextalias")["items"][0]["ref"], title["ref"]);
    let alias = run(store, json!({"op":"discover","scope":scope(),"query":"fulltextalias"}));
    assert_eq!(alias["items"][0]["ref"], title["ref"]);
    assert!(alias["items"][0].get("excerpt_location").is_none(), "an alias match must not invent a body hit");
    let first = run(store, json!({"op":"find","scope":scope(),"query":"terminalneedle","limit":1}));
    assert_eq!(first["items"][0]["ref"], title["ref"]);
    assert!(first["next_cursor"].is_string());
    State { source, summary, text, field, locations, cursor: first["next_cursor"].clone() }
}

pub fn legacy_prefix(connection: &Connection, state: &State) {
    for source in [&state.source, &state.summary] {
        connection.execute(Sql::new("Restore legacy lexical prefix",
            "UPDATE search SET body=substr(body,1,262144) WHERE rowid=(SELECT seq FROM versions WHERE origin=?1 AND version_id=?2)",
            "UPDATE search SET body=substr(body,1,262144) WHERE rowid=(SELECT seq FROM versions WHERE origin=$1 AND version_id=$2)"),
            params![source["ref"]["origin"].as_str().unwrap(), source["ref"]["version_id"].as_str().unwrap()]).unwrap();
    }
    connection.execute(Sql::new("Restore legacy body coverage",
        "UPDATE versions SET body_index_status='prefix',body_indexed_bytes=262144,body_index_reason='size_limit' WHERE origin=?1 AND version_id=?2",
        "UPDATE versions SET body_index_status='prefix',body_indexed_bytes=262144,body_index_reason='size_limit' WHERE origin=$1 AND version_id=$2"),
        params![state.source["ref"]["origin"].as_str().unwrap(), state.source["ref"]["version_id"].as_str().unwrap()]).unwrap();
    connection.execute_batch(Sql::new("Restore schema 7", "PRAGMA user_version=7",
        "UPDATE settings SET value='7' WHERE key='aros.catalog_schema'")).unwrap();
}

pub fn upgraded_and_revised(store: &mut Store, state: &State) {
    assert_eq!(find(store,"prefixmarker AND terminalneedle")["items"][0]["ref"], state.source["ref"]);
    assert_eq!(find(store,"finalfieldphrase")["items"][0]["ref"], state.summary["ref"]);
    for (id, old) in [("fulltext-source", &state.source), ("fulltext-summary", &state.summary)] {
        run(store, json!({"op":"publish","command_id":format!("{id}-revised"),"object_id":id,
            "expected_version":old["ref"]["version_id"],"scope":scope(),"kind":old["kind"],"title":"Revised result",
            "media_type":old["media_type"],"text":if id.ends_with("summary") { "{\"summary\":\"Replacement result\"}" } else { "Replacement result" }}));
    }
    assert_eq!(find(store,"terminalneedle")["items"].as_array().unwrap().len(),1);
    assert!(find(store,"finalfieldphrase")["items"].as_array().unwrap().is_empty());
    let next = run(store, json!({"op":"find","scope":scope(),"query":"terminalneedle","limit":1,"cursor":state.cursor}));
    assert_eq!(next["items"][0]["ref"], state.source["ref"], "catalog cut retains the exact original hit");
    assert!(next["next_cursor"].is_null());
    let excerpts = run(store, json!({"op":"search_excerpts","scope":scope(),"locations":state.locations}));
    for (index, item) in excerpts["items"].as_array().unwrap().iter().enumerate() {
        let location = &state.locations[index];
        let offset = location["offset"].as_u64().unwrap() as usize;
        let text = if index == 2 { &state.field } else { &state.text };
        assert_eq!(item["excerpt_location"], *location);
        assert_eq!(item["excerpt"], text[offset..].chars().take(1000).collect::<String>());
        assert_eq!(item["excerpt_start"], text[..offset].chars().count());
    }
}
