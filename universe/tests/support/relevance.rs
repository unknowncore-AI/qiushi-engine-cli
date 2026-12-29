use aros_universe::{Request, Store};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

fn run(store: &mut Store, command: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(command).unwrap()).unwrap()
}

pub fn relevance_and_continuation(store: &mut Store) {
    let scope = json!({"user_id":"reader","workspace_id":"research"});
    let body = run(store, json!({"op":"publish","command_id":"broad","scope":scope,
        "kind":"note","title":"Notebook","text":"An optical lens is one part of this account."}));
    let title = run(store, json!({"op":"publish","command_id":"focused","scope":scope,
        "kind":"topic","title":"Optical lens 光学透镜","text":"Design and fabrication."}));
    run(store, json!({"op":"publish","command_id":"other-user","scope":{
        "user_id":"someone-else","workspace_id":"research"},"kind":"topic",
        "title":"Optical lens","text":"Private results."}));
    let query = json!({"op":"find","scope":scope,"category":"all","query":"lens","limit":1});
    let first = run(store, query.clone());
    assert_eq!(first["items"][0]["ref"], title["ref"], "relevant titles precede older incidental mentions");
    assert_eq!(first["items"][0]["category"], "topics");
    run(store, json!({"op":"publish","command_id":"revise","scope":scope,
        "kind":"note","object_id":body["ref"]["object_id"],
        "expected_version":body["ref"]["version_id"],"title":"Optical lens",
        "text":"A revised, focused result."}));
    // New documents and revisions cannot change the score of frozen versions.
    for i in 0..15 {
        run(store, json!({"op":"publish","command_id":format!("later-{i}"),"scope":scope,
            "kind":"note","title":"Optical lens","text":"Lens design lens focus."}));
    }
    let mut next = query.clone();
    next["cursor"] = first["next_cursor"].clone();
    let second = run(store, next);
    assert_eq!(second["items"][0]["ref"], body["ref"]);
    assert!(second["next_cursor"].is_null());
    // An old client retains a previously issued sequence cursor after upgrade.
    let mut legacy: Value = serde_json::from_slice(&STANDARD.decode(first["next_cursor"].as_str().unwrap()).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("search_score");
    legacy["after"] = json!(0);
    let mut old = query;
    old["cursor"] = json!(STANDARD.encode(serde_json::to_vec(&legacy).unwrap()));
    let old_first = run(store, old);
    assert_eq!(old_first["items"][0]["ref"], body["ref"]);
    let topics = run(store, json!({"op":"find","scope":scope,"category":"topics","query":"光学透镜","limit":1}));
    assert_eq!(topics["items"][0]["ref"], title["ref"]);
    assert!(topics["next_cursor"].is_null());
    let batch = run(store, json!({"op":"read_batch","scope":scope,
        "refs":[title["ref"],body["ref"]],"limit":7}));
    for (item, original) in batch["items"].as_array().unwrap().iter().zip([&title, &body]) {
        assert_eq!(item["object"], *original);
        assert_eq!(item["next_offset"], 7);
        assert_eq!(STANDARD.decode(item["data_base64"].as_str().unwrap()).unwrap().len(), 7);
    }
    let continuation = run(store, json!({"op":"read_batch","scope":scope,
        "refs":[title["ref"],body["ref"]],"offset":7,"limit":7}));
    for item in continuation["items"].as_array().unwrap() {
        assert_eq!(item["offset"], 7);
        assert_eq!(item["next_offset"], 14);
    }
    let forbidden = serde_json::from_value::<Request>(json!({"op":"read_batch",
        "scope":{"user_id":"someone-else","workspace_id":"research"},
        "refs":[title["ref"]]})).unwrap();
    assert!(store.execute(forbidden).is_err());
}
