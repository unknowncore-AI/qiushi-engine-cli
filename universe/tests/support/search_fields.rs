use aros_universe::{Request, Store, TEXT_INDEX_LIMIT_BYTES};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::path::Path;

pub fn scope() -> Value { json!({"user_id":"scientist","workspace_id":"research"}) }
pub fn run(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}
fn discover(store: &mut Store, query: &str) -> Value {
    run(store, json!({"op":"discover","scope":scope(),"query":query,"limit":100}))
}
fn overview(store: &mut Store, id: &str, source: &Value, previous: Option<&Value>, text: &str) -> Value {
    let body = json!({"schema":"aros.knowledge-overview","schema_version":2,
        "context_key":"internalhashmarker", "source":{"material_sha256":"internalhashmarker",
            "unused_owner_payload":"ownerpadding ".repeat(TEXT_INDEX_LIMIT_BYTES / 4)},
        "overview":"A measured cavity. Author prose explains sha256 without removing that term.",
        "request_view":"", "sections":[{"id":"internalhashmarker","overview":text,"request_view":""}],
        "stages":[{"overview":"internalhashmarker"}],
        "material_identity":{"title":"Cavity study","material_type":"paper","tags":["spectral"]}});
    let mut request = json!({"op":"publish","command_id":format!("{id}-{}", previous.is_some()),
        "object_id":id,"scope":scope(),"kind":"material_overview","title":"Cavity study",
        "media_type":"application/json","text":body.to_string(),
        "metadata":{"material_ref":source["ref"],"request_context":null,
            "material_identity":body["material_identity"]},
        "relations":[{"predicate":"derived_from","target":source["ref"]}]});
    if let Some(previous) = previous { request["expected_version"] = previous["ref"]["version_id"].clone(); }
    run(store, request)
}

pub struct State { pub refs: Vec<Value>, pub first: Value, pub saved_page: Value, pub location: Value, pub synthesis: Value }

pub struct FullFields {
    pub saved: Value,
    pub canonical: String,
    pub summary: String,
    pub connection: String,
    pub invalid: Value,
}

pub fn full_fields(store: &mut Store, root: &Path) -> FullFields {
    let summary = format!("prefixlexicalneedle {} summarytailneedle", "结论。".repeat(TEXT_INDEX_LIMIT_BYTES / 6));
    // The selected connection starts after the former lexical budget; its first new
    // character crosses a 64 KiB storage block within this field as well.
    let connection = format!("{}光子晶体 tailsemanticneedle", "序".repeat(21_845));
    let canonical = format!("{{\"summary\":{},\"connections\":[{{\"explanation\":{},\"basis\":\"measured conditions\"}}],\"planning\":{{\"hash\":\"owneronlymarker\"}}}}",
        serde_json::to_string(&summary).unwrap(), serde_json::to_string(&connection).unwrap());
    let saved = run(store, json!({"op":"publish","command_id":"full-fields","object_id":"full-fields",
        "scope":scope(),"kind":"knowledge_synthesis","title":"Long synthesis","media_type":"application/json","text":canonical}));
    assert_eq!(saved["index_coverage"]["reason"], "structured_fields_only");
    let invalid_text = format!("{{\"summary\":{},\"connections\":[{{\"explanation\":\"orphanfieldneedle\"}}],\"planning\":}}",
        serde_json::to_string(&summary).unwrap());
    let invalid = run(store, json!({"op":"publish","command_id":"late-invalid-fields","object_id":"late-invalid-fields",
        "scope":scope(),"kind":"knowledge_synthesis","title":"Malformed structured record","media_type":"application/json","text":invalid_text}));
    assert_eq!(invalid["index_coverage"]["reason"], "invalid_structured_record");
    let state = FullFields { saved, canonical, summary, connection, invalid };
    full_fields_verify(store, root, &state, false);
    // Subsequent source versions do not replace an exact historical field.
    run(store, json!({"op":"publish","command_id":"full-fields-next","object_id":"full-fields",
        "expected_version":state.saved["ref"]["version_id"],"scope":scope(),"kind":"knowledge_synthesis",
        "title":"Revised synthesis","media_type":"application/json","text":"{\"summary\":\"Replacement findings\"}"}));
    state
}

pub fn full_fields_verify(store: &mut Store, root: &Path, state: &FullFields, revised: bool) {
    let digest = state.saved["sha256"].as_str().unwrap();
    let original = root.join("content").join(&digest[..2]).join(digest);
    assert_eq!(std::fs::read_to_string(&original).unwrap(), state.canonical);
    let aside = root.join("source-held-aside.json");
    std::fs::rename(&original, &aside).unwrap();
    let (mut ordinal, mut offset) = (0, 0);
    let mut fields = std::collections::BTreeMap::<String, Vec<u8>>::new();
    let mut split = false;
    loop {
        let page = run(store, json!({"op":"search_field","scope":scope(),"ref":state.saved["ref"],
            "ordinal":ordinal,"offset":offset,"limit":65_536}));
        let field = &page["field"];
        let text = fields.entry(field["pointer"].as_str().unwrap().to_owned()).or_default();
        let bytes = STANDARD.decode(field["data_base64"].as_str().unwrap()).unwrap();
        assert!(bytes.len() <= 65_536);
        assert_eq!(text.len() as u64, offset);
        split |= field["text"].is_null();
        text.extend(bytes);
        if let Some(next) = field["next_offset"].as_u64() { offset = next; }
        else {
            assert_eq!(text.len() as u64, field["total_bytes"].as_u64().unwrap());
            if let Some(next) = page["next_field"].as_u64() { ordinal = next; offset = 0; }
            else { break; }
        }
    }
    assert!(split);
    assert_eq!(fields["/summary"], state.summary.as_bytes());
    assert_eq!(fields["/connections/0/explanation"], state.connection.as_bytes());
    assert_eq!(fields["/connections/0/basis"], b"measured conditions");
    assert_eq!(fields.len(), 3);
    let locations = [65_535, 65_538, state.connection.len()];
    let requests: Vec<_> = locations.iter().map(|offset| json!({"ref":state.saved["ref"],
        "pointer":"/connections/0/explanation","offset":offset})).collect();
    let excerpts = run(store, json!({"op":"search_excerpts","scope":scope(),"locations":requests,"limit":4}));
    for (index, offset) in locations.into_iter().enumerate() {
        let item = &excerpts["items"][index];
        assert_eq!(item["excerpt_location"], requests[index]);
        assert_eq!(item["excerpt_start"], state.connection[..offset].chars().count());
        assert_eq!(item["excerpt"], state.connection[offset..].chars().take(4).collect::<String>());
    }
    assert_eq!(excerpts["items"][0]["excerpt"], "光子晶体");
    assert!(store.execute(serde_json::from_value::<Request>(json!({"op":"search_excerpts","scope":scope(),
        "locations":[{"ref":state.saved["ref"],"pointer":"/connections/0/explanation","offset":65_536}]})).unwrap()).is_err());
    let eof = run(store, json!({"op":"search_field","scope":scope(),"ref":state.saved["ref"],
        "ordinal":1,"offset":state.connection.len()}));
    assert_eq!(eof["field"]["text"], "");
    assert!(eof["field"]["next_offset"].is_null());
    let lexical = run(store, json!({"op":"discover","scope":scope(),"query":"prefixlexicalneedle","include_history":true}));
    // Ordinary discover selects each object's latest version. Exact field
    // requests above still read the retained earlier version after revision.
    assert_eq!(lexical["items"].as_array().unwrap().len(), if revised { 0 } else { 1 });
    if !revised {
        assert_eq!(lexical["items"][0]["excerpt_location"]["ref"], state.saved["ref"]);
        assert_eq!(lexical["items"][0]["excerpt_location"]["pointer"], "/summary");
        assert!(lexical["items"][0]["excerpt"].as_str().unwrap().starts_with("prefixlexicalneedle"));
    }
    for query in ["tailsemanticneedle", "summarytailneedle"] {
        let found = run(store, json!({"op":"find","scope":scope(),"query":query}));
        assert_eq!(found["items"].as_array().unwrap().len(), if revised { 0 } else { 1 }, "{query}");
    }
    for query in ["owneronlymarker", "orphanfieldneedle"] {
        let found = run(store, json!({"op":"find","scope":scope(),"query":query}));
        assert!(found["items"].as_array().unwrap().is_empty(), "owner field or invalid-record boundary changed: {query}");
    }
    let invalid_page = run(store, json!({"op":"search_field","scope":scope(),"ref":state.invalid["ref"]}));
    assert!(invalid_page["field"].is_null());
    assert!(store.execute(serde_json::from_value::<Request>(json!({"op":"search_excerpts","scope":scope(),
        "locations":[{"ref":state.invalid["ref"],"pointer":"/summary","offset":0}]})).unwrap()).is_err());
    std::fs::rename(&aside, &original).unwrap();
}

// Reconstruct the actual previous schema: only a clipped fields_json cache.
// The next open must rebuild from immutable source bytes, not copy this cache.
pub fn schema6(connection: &aros_storage::Connection) {
    const OLD: &str = "DROP TABLE search_field_chunks; DROP TABLE search_fields;
        CREATE TABLE search_fields(seq BIGINT PRIMARY KEY REFERENCES versions(seq),fields_json TEXT NOT NULL);
        INSERT INTO search_fields(seq,fields_json) SELECT v.seq,'[{\"pointer\":\"/summary\",\"text\":\"old cached prefix\"}]'
        FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id WHERE o.kind='knowledge_synthesis';";
    connection.execute_batch(aros_storage::Sql::new("Reconstruct schema 6 cache", OLD, OLD)).unwrap();
    connection.execute_batch(aros_storage::Sql::new("Downgrade fixture to schema 6", "PRAGMA user_version=6;",
        "UPDATE settings SET value='6' WHERE key='aros.catalog_schema';")).unwrap();
}

pub fn field_windows(store: &mut Store, root: &Path) {
    let body = json!({"summary":"光子晶体 cavity conditions.",
        "connections":[{"explanation":"耦合与实验一致。","basis":"reported","input_ids":["owneronlymarker"]}],
        "planning":{"hash":"owneronlymarker"}});
    let saved = run(store, json!({"op":"publish","command_id":"field-windows","object_id":"field-windows",
        "scope":scope(),"kind":"knowledge_synthesis","title":"Scientific fields","media_type":"application/json","text":body.to_string()}));
    let normal = run(store, json!({"op":"changes","scope":scope(),"searchable_only":true}));
    assert!(normal["items"].as_array().unwrap().is_empty());
    let included = run(store, json!({"op":"changes","scope":scope(),"searchable_only":true,"include_structured":true}));
    assert_eq!(included["items"].as_array().unwrap().len(), 1);
    assert_eq!(included["items"][0]["object"]["ref"], saved["ref"]);

    // The field reader must use its derived projection rather than reopen raw
    // JSON. Temporarily remove only this fixture's immutable content file.
    let digest = saved["sha256"].as_str().unwrap();
    let original = root.join("content").join(&digest[..2]).join(digest);
    let aside = root.join("retained-science.json");
    std::fs::rename(&original, &aside).unwrap();
    let (mut ordinal, mut offset, mut split_utf8) = (0, 0, false);
    let mut texts = std::collections::BTreeMap::<String, Vec<u8>>::new();
    loop {
        let page = run(store, json!({"op":"search_field","scope":scope(),"ref":saved["ref"],
            "ordinal":ordinal,"offset":offset,"limit":5}));
        assert_eq!(page["index_coverage"], saved["index_coverage"]);
        let field = &page["field"];
        assert!(!field.is_null());
        assert_eq!(field["offset"], offset);
        let bytes = STANDARD.decode(field["data_base64"].as_str().unwrap()).unwrap();
        assert!(bytes.len() <= 5);
        split_utf8 |= field["text"].is_null();
        let text = texts.entry(field["pointer"].as_str().unwrap().to_owned()).or_default();
        assert_eq!(text.len() as u64, offset);
        text.extend(bytes);
        if let Some(next) = field["next_offset"].as_u64() { offset = next; }
        else {
            assert_eq!(text.len() as u64, field["total_bytes"].as_u64().unwrap());
            if let Some(next) = page["next_field"].as_u64() { ordinal = next; offset = 0; }
            else { break; }
        }
    }
    std::fs::rename(&aside, &original).unwrap();
    assert!(split_utf8);
    assert_eq!(texts.len(), 3);
    for (pointer, bytes) in &texts { assert_eq!(std::str::from_utf8(bytes).unwrap(), body.pointer(pointer).unwrap().as_str().unwrap()); }
    assert!(!texts.values().any(|text| std::str::from_utf8(text).unwrap().contains("owneronlymarker")));
    let ended = run(store, json!({"op":"search_field","scope":scope(),"ref":saved["ref"],"ordinal":texts.len()}));
    assert!(ended["field"].is_null() && ended["next_field"].is_null());

    let next = run(store, json!({"op":"publish","command_id":"field-windows-next","object_id":"field-windows",
        "scope":scope(),"kind":"knowledge_synthesis","expected_version":saved["ref"]["version_id"],
        "title":"Updated fields","media_type":"application/json","text":json!({"summary":"New evidence."}).to_string()}));
    let old = run(store, json!({"op":"search_field","scope":scope(),"ref":saved["ref"]}));
    let old_pointer = old["field"]["pointer"].as_str().unwrap();
    assert_eq!(old["field"]["text"], body.pointer(old_pointer).unwrap().clone());
    let changes = run(store, json!({"op":"changes","scope":scope(),"searchable_only":true,"include_structured":true,"after":included["through"]}));
    assert_eq!(changes["items"].as_array().unwrap().len(), 1);
    assert_eq!(changes["items"][0]["object"]["ref"], next["ref"]);
    let empty = run(store, json!({"op":"publish","command_id":"empty-fields","scope":scope(),
        "kind":"knowledge_synthesis","title":"No scientific output","media_type":"application/json",
        "text":json!({"planning":{"hash":"owneronlymarker"}}).to_string()}));
    let empty_page = run(store, json!({"op":"search_field","scope":scope(),"ref":empty["ref"]}));
    assert!(empty_page["field"].is_null() && empty_page["next_field"].is_null());
    let project = json!({"user_id":"scientist","workspace_id":"research","project_id":"project"});
    assert!(!run(store, json!({"op":"search_field","scope":project,"ref":saved["ref"]}))["field"].is_null());
    assert!(store.execute(serde_json::from_value::<Request>(json!({"op":"search_field","scope":project,
        "exact_scope":true,"ref":saved["ref"]})).unwrap()).is_err());
    assert!(store.execute(serde_json::from_value::<Request>(json!({"op":"search_field","scope":scope(),
        "ref":saved["ref"],"offset":99999})).unwrap()).is_err());
}

pub fn synthesis_discovery(store: &mut Store) {
    let synthesis = run(store, json!({"op":"publish","command_id":"discover-synthesis",
        "scope":scope(),"kind":"knowledge_synthesis","title":"Joint finding","media_type":"application/json",
        "text":json!({"summary":"cavitycomparison distinguishes the coupling mechanisms.",
            "planning":{"internal_hash":"owneronlymarker"}}).to_string()}));
    run(store, json!({"op":"publish","command_id":"overview-not-independent",
        "scope":scope(),"kind":"material_overview","title":"Attached reading","media_type":"application/json",
        "text":json!({"overview":"cavitycomparison provides source context."}).to_string()}));
    for category in ["all", "topics"] {
        let page = run(store, json!({"op":"discover","scope":scope(),"category":category,"query":"cavitycomparison"}));
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        let hit = &page["items"][0];
        assert_eq!(hit["kind"], "knowledge_synthesis");
        assert_eq!(hit["category"], "topics");
        assert_eq!(hit["object"]["ref"], synthesis["ref"]);
        assert_eq!(hit["excerpt_location"], json!({"ref":synthesis["ref"],"pointer":"/summary","offset":0}));
        assert_eq!(hit["excerpt"], "cavitycomparison distinguishes the coupling mechanisms.");
    }
    let selected = run(store, json!({"op":"select","scope":scope(),"category":"topics","refs":[synthesis["ref"]]}));
    assert_eq!(selected["items"][0]["ref"], synthesis["ref"]);
    let changes = run(store, json!({"op":"changes","scope":scope(),"searchable_only":true}));
    assert!(changes["items"].as_array().unwrap().is_empty(), "raw synthesis JSON must not enter semantic ingestion");
}

pub fn exercise(store: &mut Store) -> State {
    let mut originals = Vec::new();
    let mut readings = Vec::new();
    for id in ["first", "second"] {
        let original = run(store, json!({"op":"publish","command_id":id,"object_id":id,
            "scope":scope(),"kind":"material","title":"Retained cavity source","text":"Raw measurements only."}));
        let text = format!("{}研究光子晶体腔的损耗与耦合机制，sectionneedle 指出适用条件。", "条件。".repeat(100));
        readings.push(overview(store, &format!("{id}-reading"), &original, None, &text));
        originals.push(original);
    }
    let note = run(store, json!({"op":"publish","command_id":"authored","object_id":"authored",
        "scope":scope(),"kind":"note","title":"Authored notebook","media_type":"text/markdown",
        "text":"The author deliberately discusses internalhashmarker and the key sha256."}));
    let authored_json = run(store, json!({"op":"publish","command_id":"authored-topic",
        "scope":scope(),"kind":"topic","title":"Authored JSON example","media_type":"application/json",
        "text":json!({"sha256":"authoredchecksum"}).to_string()}));
    assert_eq!(discover(store, "authoredchecksum")["items"][0]["ref"], authored_json["ref"]);
    let legacy_text = run(store, json!({"op":"publish","command_id":"legacy-text",
        "scope":scope(),"kind":"material_overview","title":"Legacy prose","text":"legacyplainneedle"}));
    assert_eq!(run(store, json!({"op":"find","scope":scope(),"query":"legacyplainneedle"}))["items"][0]["ref"], legacy_text["ref"]);
    let synthesis_body = json!({"schema":"aros.knowledge-synthesis","schema_version":2,
        "question":"Which coupling condition?", "summary":"A scientificchecksum is reported in the experiment.",
        "connections":[{"explanation":"光子晶体与耦合的跨来源联系。","basis":"inferred","input_ids":["internalhashmarker"]}],
        "inputs":[{"source":{"sha256":"internalhashmarker"}}],"planning":{"ownerhash":"internalhashmarker"},
        "parts":[{"ref":{"version_id":"internalhashmarker"}}]});
    let synthesis = run(store, json!({"op":"publish","command_id":"synthesis","object_id":"synthesis",
        "scope":scope(),"kind":"knowledge_synthesis","title":"Joint evidence","media_type":"application/json",
        "text":synthesis_body.to_string()}));
    assert_eq!(discover(store, "internalhashmarker")["items"].as_array().unwrap().iter()
        .map(|item| item["ref"].clone()).collect::<Vec<_>>(), vec![note["ref"].clone()]);
    let hashes = run(store, json!({"op":"find","scope":scope(),"kind":"knowledge_synthesis","query":"internalhashmarker"}));
    assert!(hashes["items"].as_array().unwrap().is_empty());
    let science = run(store, json!({"op":"find","scope":scope(),"kind":"knowledge_synthesis","query":"光子晶体"}));
    assert_eq!(science["items"][0]["ref"], synthesis["ref"]);
    let read = run(store, json!({"op":"read","scope":scope(),"ref":synthesis["ref"]}));
    assert_eq!(read["text"], synthesis_body.to_string());
    let large = run(store, json!({"op":"publish","command_id":"large-summary","scope":scope(),
        "kind":"knowledge_synthesis","title":"Long interpretation","media_type":"application/json",
        "text":json!({"summary":format!("structuredprefixneedle {} suffixscientificneedle", "结论。".repeat(TEXT_INDEX_LIMIT_BYTES / 3))}).to_string()}));
    assert_eq!(large["index_coverage"]["reason"], "structured_fields_only");
    let clipped = run(store, json!({"op":"search_excerpts","scope":scope(),"locations":[{"ref":large["ref"],"pointer":"/summary","offset":0}]}));
    assert!(clipped["items"][0]["excerpt"].as_str().unwrap().starts_with("structuredprefixneedle"));
    assert_eq!(run(store, json!({"op":"find","scope":scope(),"query":"suffixscientificneedle"}))["items"][0]["ref"], large["ref"]);
    let mut first = run(store, json!({"op":"discover","scope":scope(),"query":"sectionneedle","limit":1}));
    assert_eq!(first["items"][0]["object"]["ref"], originals[0]["ref"]);
    assert_eq!(first["items"][0]["excerpt_location"]["ref"], readings[0]["ref"]);
    assert_eq!(first["items"][0]["excerpt_location"]["pointer"], "/sections/0/overview");
    assert!(first["items"][0]["excerpt"].as_str().unwrap().contains("sectionneedle"));
    let location = first["items"][0]["excerpt_location"].clone();
    assert!(location["offset"].as_u64().unwrap() > first["items"][0]["excerpt_start"].as_u64().unwrap());
    let repeated = run(store, json!({"op":"search_excerpts","scope":scope(),"locations":[location.clone(),location.clone()]}));
    for item in repeated["items"].as_array().unwrap() {
        for name in ["excerpt","excerpt_start","excerpt_location"] { assert_eq!(item[name], first["items"][0][name]); }
    }
    let field = run(store, json!({"op":"search_excerpts","scope":scope(),"locations":[{
        "ref":synthesis["ref"],"pointer":"/connections/0/explanation","offset":0}],"limit":4}));
    assert_eq!(field["items"][0]["excerpt"], "光子晶体");
    for request in [
        json!({"op":"search_excerpts","scope":{"user_id":"other","workspace_id":"research"},"locations":[location.clone()]}),
        json!({"op":"search_excerpts","scope":scope(),"locations":[{"ref":synthesis["ref"],"pointer":"/planning/ownerhash","offset":0}]}),
        json!({"op":"search_excerpts","scope":scope(),"locations":[{"ref":synthesis["ref"],"pointer":"/connections/0/explanation","offset":1}]})
    ] { assert!(store.execute(serde_json::from_value::<Request>(request).unwrap()).is_err()); }
    let updated = overview(store, "second-reading", &originals[1], Some(&readings[1]), "A revised independent conclusion.");
    let saved_page = run(store, json!({"op":"discover","scope":scope(),"query":"sectionneedle","limit":1,"cursor":first["next_cursor"]}));
    assert_eq!(saved_page["items"][0]["excerpt_location"]["ref"], readings[1]["ref"]);
    assert_eq!(discover(store, "sectionneedle")["items"].as_array().unwrap().len(), 1);
    first["continuation"] = json!({"op":"discover","scope":scope(),"query":"sectionneedle","limit":1,"cursor":first["next_cursor"]});
    assert_eq!(readings[0]["index_coverage"]["reason"], "structured_fields_only");
    let refs = [originals, readings, vec![note, synthesis.clone(), updated]].concat().into_iter().map(|item| item["ref"].clone()).collect();
    State { refs, first, saved_page, location, synthesis }
}

pub fn verify(store: &mut Store, state: &State) {
    assert_eq!(run(store, state.first["continuation"].clone()), state.saved_page);
    assert_eq!(discover(store, "internalhashmarker")["items"].as_array().unwrap().len(), 1);
    let saved = run(store, json!({"op":"search_excerpts","scope":scope(),"locations":[state.location.clone()]}));
    assert_eq!(saved["items"][0]["excerpt"], state.first["items"][0]["excerpt"]);
    let scientific = run(store, json!({"op":"find","scope":scope(),"kind":"knowledge_synthesis","query":"scientificchecksum"}));
    assert_eq!(scientific["items"][0]["ref"], state.synthesis["ref"]);
}

pub fn exchange(source: &mut Store, destination: &mut Store, path: &Path, state: &State) {
    let bundle = run(source, json!({"op":"export_bundle","scope":scope(),"refs":state.refs,"destination":path}));
    run(destination, json!({"op":"import_bundle","scope":scope(),"command_id":"import-science",
        "source_path":path,"bundle_sha256":bundle["bundle_sha256"]}));
    let found = discover(destination, "sectionneedle");
    assert_eq!(found["items"].as_array().unwrap().len(), 1);
    assert_eq!(found["items"][0]["excerpt_location"], state.location);
    assert_eq!(discover(destination, "internalhashmarker")["items"].as_array().unwrap().len(), 1);
    let original = run(destination, json!({"op":"read","scope":scope(),"ref":state.synthesis["ref"]}));
    assert!(original["text"].as_str().unwrap().contains("internalhashmarker"));
}
