use aros_universe::{Request, Store};
use serde_json::{json, Value};

fn scope() -> Value { json!({"user_id":"profile-reader","workspace_id":"research"}) }
fn run(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}
fn find(store: &mut Store, query: &str) -> Value {
    run(store, json!({"op":"find","scope":scope(),"query":query}))
}

pub fn scientific_profile_preserves_exact_content_and_versions(store: &mut Store) {
    let body = "# Retained document\nOriginal body bytes.\n";
    let opaque = json!({"origin":"opaqueoriginneedle","object_id":"opaqueobjectneedle","version_id":"opaqueversionneedle"});
    let source = json!({"origin":"sourceoriginneedle","object_id":"sourceobjectneedle","version_id":"sourceversionneedle"});
    let profile = json!({"aliases":[],"summary":"summaryneedle","properties":[
        {"name":"parameterneedle","value":"scalarneedle","unit":"unitneedle",
         "conditions":{"pressure":"conditionneedle","nested":[{"regime":"nestedneedle"},opaque]},"sources":[source]},
        {"name":"numberneedle","value":314159,"unit":"numericunitneedle"},
        {"name":"booleanneedle","value":true},
        {"name":"unsetneedle","value":null},
        {"name":"relationneedle","value":opaque,"sources":[source]}]});
    let mut saved = Vec::new();
    for kind in ["note","topic"] {
        saved.push(run(store, json!({"op":"publish","command_id":format!("profile-{kind}"),
            "object_id":format!("profile-{kind}"),"scope":scope(),"kind":kind,
            "title":"Retained document","text":body,"metadata":{"document_profile":profile}})));
    }
    let expected: Vec<Value> = saved.iter().map(|item| item["ref"].clone()).collect();
    for query in ["summaryneedle","parameterneedle","scalarneedle","unitneedle","pressure",
        "conditionneedle","nestedneedle","314159","numericunitneedle","true","null","relationneedle"] {
        let page = find(store, query);
        let refs: Vec<Value> = page["items"].as_array().unwrap().iter().map(|item|item["ref"].clone()).collect();
        assert_eq!(refs, expected, "profile scientific text participates in {query}");
    }
    for query in ["opaqueoriginneedle","opaqueobjectneedle","opaqueversionneedle",
        "sourceoriginneedle","sourceobjectneedle","sourceversionneedle"] {
        assert!(find(store,query)["items"].as_array().unwrap().is_empty(), "opaque ref leaked into search: {query}");
    }
    for query in ["summaryneedle","scalarneedle","conditionneedle"] {
        let hits = run(store, json!({"op":"discover","scope":scope(),"query":query}));
        assert_eq!(hits["items"].as_array().unwrap().len(),2);
        for item in hits["items"].as_array().unwrap() {
            assert!(item.get("excerpt_location").is_none(), "metadata-only matches have no body hit");
            assert_eq!(item["metadata"]["document_profile"], profile);
        }
    }
    let first = run(store, json!({"op":"find","scope":scope(),"query":"summaryneedle","limit":1}));
    assert_eq!(first["items"][0]["ref"], saved[0]["ref"]);
    let replacement = json!({"aliases":[],"summary":"replacementneedle","properties":[]});
    let revised = run(store, json!({"op":"publish","command_id":"profile-topic-revised",
        "object_id":"profile-topic","expected_version":saved[1]["ref"]["version_id"],
        "scope":scope(),"kind":"topic","title":"Retained document","text":body,
        "metadata":{"document_profile":replacement}}));
    let current = find(store,"summaryneedle");
    assert_eq!(current["items"].as_array().unwrap().len(),1);
    assert_eq!(current["items"][0]["ref"],saved[0]["ref"]);
    assert_eq!(find(store,"replacementneedle")["items"][0]["ref"],revised["ref"]);
    let next = run(store, json!({"op":"find","scope":scope(),"query":"summaryneedle","limit":1,"cursor":first["next_cursor"]}));
    assert_eq!(next["items"][0]["ref"],saved[1]["ref"]);
    assert!(next["next_cursor"].is_null());
    let history = run(store, json!({"op":"history","scope":scope(),"object_id":"profile-topic"}));
    assert_eq!(history["items"][0]["ref"],revised["ref"]);
    assert_eq!(history["items"][1]["ref"],saved[1]["ref"]);
    for item in &saved {
        let exact = run(store, json!({"op":"read","scope":scope(),"ref":item["ref"]}));
        assert_eq!(exact["text"],body);
        assert_eq!(exact["object"]["metadata"]["document_profile"],profile);
        assert_eq!(exact["object"]["sha256"],item["sha256"]);
    }
    assert_eq!(revised["sha256"],saved[1]["sha256"], "a profile revision does not modify original bytes");
}
