use aros_universe::{Request, Scope, Store};
use serde_json::{json, Value};

fn scope() -> Value {
    json!({"user_id":"prefix-reader","workspace_id":"research","project_id":"current"})
}

fn run(store: &mut Store, request: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(request).unwrap()).unwrap()
}

fn publish(store: &mut Store, id: &str, owner: Value, title: &str, body: &str) -> Value {
    run(store, json!({"op":"publish","scope":owner,"kind":"memory_summary",
        "command_id":id,"object_id":id,"title":title,"text":body}))
}

fn request(query: &str, limit: usize) -> Value {
    json!({"op":"find","scope":scope(),"exact_scope":true,"kind":"memory_summary",
        "query":query,"limit":limit,"object_id_prefix":"dreaming-"})
}

fn refs(page: &Value) -> Vec<Value> {
    page["items"].as_array().unwrap().iter().map(|item| item["ref"].clone()).collect()
}

pub fn object_prefix_filters_before_ranking_and_pages(store: &mut Store) {
    for n in 0..25 {
        publish(store, &format!("session-memory-{n}"), scope(), "cavity", "cavity cavity cavity");
    }
    let first = publish(store, "dreaming-first", scope(), "Prior experiment", "cavity evidence");
    let second = publish(store, "dreaming-second", scope(), "Prior experiment", "cavity evidence");
    for (id, owner) in [
        ("dreaming-shared", json!({"user_id":"prefix-reader","workspace_id":"research"})),
        ("dreaming-project", json!({"user_id":"prefix-reader","workspace_id":"research","project_id":"other"})),
        ("dreaming-foreign", json!({"user_id":"other","workspace_id":"research","project_id":"current"})),
    ] {
        publish(store, id, owner, "cavity", "cavity cavity cavity");
    }
    let mut ordinary = request("cavity", 20);
    ordinary.as_object_mut().unwrap().remove("object_id_prefix");
    let ordinary_page = run(store, ordinary.clone());
    assert_eq!(ordinary_page["items"].as_array().unwrap().len(), 20);
    assert!(ordinary_page["items"].as_array().unwrap().iter().all(|item|
        item["ref"]["object_id"].as_str().unwrap().starts_with("session-memory-")));
    ordinary["cursor"] = ordinary_page["next_cursor"].clone();
    assert_eq!(run(store, ordinary)["items"].as_array().unwrap().len(), 7);

    let expected = vec![first["ref"].clone(), second["ref"].clone()];
    for query in ["", "cavity"] {
        let page = run(store, request(query, 20));
        assert_eq!(refs(&page), expected, "prefix eligibility precedes page limit");
        assert_eq!(page["index_coverage"]["objects"], 2);
    }
    // The existing public wrapper still means no prefix.
    let owner: Scope = serde_json::from_value(scope()).unwrap();
    let ordinary = store.find_category_filtered(owner.read_scope(true), "", Some("memory_summary"),
        None, false, None, 100, None).unwrap();
    assert_eq!(ordinary["items"].as_array().unwrap().len(), 27);

    let page = run(store, request("cavity", 1));
    assert_eq!(refs(&page), vec![first["ref"].clone()]);
    let revised = run(store, json!({"op":"publish","scope":scope(),"kind":"memory_summary",
        "command_id":"revise-second","object_id":"dreaming-second",
        "expected_version":second["ref"]["version_id"],"title":"Revised evidence","text":"unrelated content"}));
    let late = publish(store, "dreaming-late", scope(), "Prior experiment", "cavity evidence");
    let mut next = request("cavity", 1);
    next["cursor"] = page["next_cursor"].clone();
    let next_page = run(store, next.clone());
    assert_eq!(refs(&next_page), vec![second["ref"].clone()]);
    assert!(next_page["next_cursor"].is_null());
    assert_eq!(next_page["index_coverage"]["objects"], 2);
    assert_eq!(refs(&run(store, request("cavity", 20))), vec![first["ref"].clone(), late["ref"].clone()]);
    assert!(refs(&run(store, request("", 20))).contains(&revised["ref"]));

    next["object_id_prefix"] = json!("session-memory-");
    assert!(store.execute(serde_json::from_value::<Request>(next.clone()).unwrap()).is_err());
    next.as_object_mut().unwrap().remove("object_id_prefix");
    assert!(store.execute(serde_json::from_value::<Request>(next).unwrap()).is_err());

    // Removing exact_scope admits shared objects as before, never foreign projects/users.
    let mut shared = request("cavity", 20);
    shared["exact_scope"] = json!(false);
    let visible = run(store, shared);
    assert_eq!(visible["items"].as_array().unwrap().len(), 3);
    assert!(visible["items"].as_array().unwrap().iter().any(|item| item["ref"]["object_id"] == "dreaming-shared"));
}
