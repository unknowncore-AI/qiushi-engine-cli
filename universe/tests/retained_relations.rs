use aros_universe::{Error, Request, Store};
use serde_json::{json, Value};

fn execute(store: &mut Store, request: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(request).unwrap())
}

#[test]
fn retained_source_keeps_incoming_annotations_in_the_current_workspace() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let old = json!({"user_id":"researcher","workspace_id":"workspace","project_id":"old"});
    let current = json!({"user_id":"researcher","workspace_id":"workspace","project_id":"current"});
    let shared = json!({"user_id":"researcher","workspace_id":"workspace"});
    let source = execute(&mut store, json!({"op":"publish","scope":old,"command_id":"source",
        "kind":"material","title":"Retained source","text":"Exact original evidence."})).unwrap();
    let annotation = |id: &str, scope: &Value| json!({"op":"publish","scope":scope,
        "command_id":id,"kind":"annotation","title":id,"text":id,
        "relations":[{"predicate":"annotates","target":source["ref"]}]});
    let private = execute(&mut store, annotation("old-private", &old)).unwrap();
    execute(&mut store, annotation("user-wide", &shared)).unwrap();
    let first = execute(&mut store, annotation("current-first", &current)).unwrap();
    let second = execute(&mut store, annotation("current-second", &current)).unwrap();
    let mut request = json!({"op":"related","scope":current,"exact_scope":true,"ref":source["ref"],
        "direction":"in","predicate":"annotates","limit":1});
    assert!(matches!(execute(&mut store, request.clone()), Err(Error::NotFound)));
    request["reference_scope"] = old.clone();
    let page = execute(&mut store, request.clone()).unwrap();
    assert_eq!(page["items"][0]["subject"], first["ref"]);
    assert_eq!(page["items"][0]["target"], source["ref"]);
    let late = execute(&mut store, annotation("current-late", &current)).unwrap();
    request["cursor"] = page["next_cursor"].clone();
    let tail = execute(&mut store, request.clone()).unwrap();
    assert_eq!(tail["source_cut"], page["source_cut"]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["subject"], second["ref"]);
    assert!(tail["next_cursor"].is_null());
    let mut changed = request.clone();
    changed["reference_scope"] = shared;
    assert!(matches!(execute(&mut store, changed), Err(Error::Invalid(_))));
    changed = request.clone();
    changed.as_object_mut().unwrap().remove("reference_scope");
    assert!(matches!(execute(&mut store, changed), Err(Error::Invalid(_))));
    request.as_object_mut().unwrap().remove("cursor");
    request["limit"] = json!(20);
    let fresh = execute(&mut store, request.clone()).unwrap();
    let subjects: Vec<_> = fresh["items"].as_array().unwrap().iter().map(|row| &row["subject"]).collect();
    assert_eq!(subjects, vec![&first["ref"], &second["ref"], &late["ref"]]);
    assert!(!subjects.contains(&&private["ref"]));
    request["reference_scope"] = current;
    assert!(matches!(execute(&mut store, request.clone()), Err(Error::NotFound)));
    request["reference_scope"] = old;
    request["direction"] = json!("out");
    assert!(matches!(execute(&mut store, request), Err(Error::Invalid(_))));
}
