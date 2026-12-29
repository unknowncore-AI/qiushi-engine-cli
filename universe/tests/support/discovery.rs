use aros_universe::{Request, Store};
use serde_json::{json, Value};

fn run(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}

pub fn searchable_changes_skip_internal_records(store: &mut Store) {
    let scope = json!({"user_id":"reader","workspace_id":"research"});
    let mut expected = Vec::new();
    for i in 0..64 {
        run(store, json!({"op":"publish","command_id":format!("internal-{i}"),"scope":scope,
            "kind":"research_task","title":"Internal invocation","text":"Retained execution record."}));
        if i % 20 == 0 {
            expected.push(run(store, json!({"op":"publish","command_id":format!("source-{i}"),"scope":scope,
                "kind":"note","title":"Research finding","text":"Original evidence."}))["ref"].clone());
        }
    }
    run(store, json!({"op":"publish","command_id":"private","scope":{
        "user_id":"another","workspace_id":"research"},"kind":"note","title":"Hidden","text":"Private."}));
    let parsed = run(store, json!({"op":"publish","command_id":"part","scope":scope,
        "kind":"representation_part","title":"Source passage","text":"Located evidence.",
        "metadata":{"material_ref":expected[0],"start":0,"end":17}}));
    expected.push(parsed["ref"].clone());
    let query = json!({"op":"changes","scope":scope,"searchable_only":true,"limit":2});
    let mut page = run(store, query.clone());
    assert_eq!(page["remaining"], 5);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["has_more"], true);
    let mut found = Vec::new();
    loop {
        found.extend(page["items"].as_array().unwrap().iter().map(|item|item["object"]["ref"].clone()));
        if page["has_more"] == false { break; }
        let mut next = query.clone();
        next["after"] = page["next_after"].clone();
        next["include_count"] = json!(false);
        page = run(store, next);
        assert!(page.get("remaining").is_none(), "worker pages do not request an exact backlog count");
    }
    assert_eq!(found, expected, "internal rows must not consume the searchable page window");
    assert_eq!(page["next_after"], page["through"], "cursor passes invisible and internal trailing records");
    let mut next = query.clone();
    next["after"] = page["next_after"].clone();
    let end = run(store, next);
    assert_eq!(end["remaining"], 0);
    assert!(end["items"].as_array().unwrap().is_empty());
    let ordinary = run(store, json!({"op":"changes","scope":scope,"limit":1}));
    assert_eq!(ordinary["remaining"], 69, "default consumers retain the full change stream");
    assert_eq!(ordinary["items"][0]["object"]["kind"], "research_task");
}

pub fn objects_sources_and_changes(store: &mut Store) {
    let scope = json!({"user_id":"reader","workspace_id":"research"});
    let material = run(store, json!({"op":"publish","command_id":"source","scope":scope,
        "kind":"material","title":"A retained study","text":"Original bytes."}));
    let parsed = run(store, json!({"op":"publish","command_id":"parsed","scope":scope,
        "kind":"representation","title":"Study text","text":"Optical lens design",
        "sources":[{"ref":material["ref"]}]}));
    let mut parts = Vec::new();
    for i in 0..3 {
        parts.push(run(store, json!({"op":"publish","command_id":format!("part{i}"),"scope":scope,
            "kind":"representation_part","title":"Study text","text":"Optical lens design",
            "metadata":{"material_ref":material["ref"],"representation_ref":parsed["ref"],"start":i*20,"end":(i+1)*20},
            "sources":[{"ref":material["ref"]}]}))["ref"].clone());
    }
    let note = run(store, json!({"op":"publish","command_id":"note","scope":scope,
        "kind":"note","title":"Optical lens","text":"Conditions for fabrication."}));
    let bibliography = run(store, json!({"op":"publish","command_id":"reference","scope":scope,
        "kind":"reference","title":"Lens reference","text":"Bibliographic fields."}));
    let private = run(store, json!({"op":"publish","command_id":"private","scope":{
        "user_id":"another","workspace_id":"research"},"kind":"note","title":"Lens","text":"Private."}));
    run(store, json!({"op":"publish","command_id":"internal","scope":scope,
        "kind":"research_task","title":"Lens","text":"Internal task instructions."}));
    let query = json!({"op":"discover","scope":scope,"query":"lens","limit":1});
    let mut page = run(store, query.clone());
    let cut = page["source_cut"].as_u64().unwrap();
    let mut found = vec![page["items"][0].clone()];
    run(store, json!({"op":"publish","command_id":"source-revision","scope":scope,
        "kind":"material","title":"Unrelated revision","text":"Changed research data.",
        "object_id":material["ref"]["object_id"],"expected_version":material["ref"]["version_id"]}));
    while !page["next_cursor"].is_null() {
        let mut next = query.clone();
        next["cursor"] = page["next_cursor"].clone();
        page = run(store, next);
        found.extend(page["items"].as_array().unwrap().iter().cloned());
    }
    assert_eq!(found.len(), 3, "multiple paragraphs from one source occupy one result");
    for original in [&material, &note, &bibliography] {
        assert!(found.iter().any(|item| item["object"]["ref"] == original["ref"]));
    }
    let latest = run(store, json!({"op":"discover","scope":scope,"query":"lens","limit":20}));
    assert_eq!(latest["items"].as_array().unwrap().len(), 2, "new queries exclude obsolete source parses");
    let reference = run(store, json!({"op":"discover","scope":scope,"query":"lens","kind":"reference"}));
    assert_eq!(reference["items"][0]["ref"], bibliography["ref"]);
    let candidates = json!([private["ref"], parts[0], note["ref"], material["ref"], bibliography["ref"]]);
    let selected = run(store, json!({"op":"select","scope":scope,"refs":candidates}));
    assert_eq!(selected["items"].as_array().unwrap().iter().map(|item|item["ref"].clone()).collect::<Vec<_>>(),
        vec![note["ref"].clone(), bibliography["ref"].clone()], "candidate validation preserves order while excluding invisible and obsolete sources");
    let frozen = run(store, json!({"op":"select","scope":scope,"refs":candidates,"through":cut}));
    assert_eq!(frozen["items"].as_array().unwrap().len(), 4, "the original source cut remains readable");
    let reference = run(store, json!({"op":"select","scope":scope,"refs":candidates,"category":"references"}));
    assert_eq!(reference["items"].as_array().unwrap().len(), 1);
    assert_eq!(reference["items"][0]["ref"], bibliography["ref"]);
    let changes = run(store, json!({"op":"changes","scope":scope,"after":cut,"limit":2}));
    assert_eq!(changes["remaining"], 1);
    assert_eq!(changes["items"].as_array().unwrap().len(), 1);
    assert_eq!(changes["items"][0]["object"]["revision"], 2);
    assert_eq!(changes["has_more"], false);
    let end = run(store, json!({"op":"changes","scope":scope,"after":changes["next_after"]}));
    assert!(end["items"].as_array().unwrap().is_empty());
    assert_eq!(end["remaining"], 0);
    let historical = run(store, json!({"op":"select","scope":scope,"refs":[material["ref"]],"include_history":true}));
    assert_eq!(historical["items"][0]["ref"], material["ref"]);
}
