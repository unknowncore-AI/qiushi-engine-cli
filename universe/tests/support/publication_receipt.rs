use aros_universe::{Error, Request, Store};
use serde_json::{json, Value};

pub fn recovered_publication(store: &mut Store) {
    let execute = |store: &mut Store, request: Value| {
        store.execute(serde_json::from_value::<Request>(request).unwrap())
    };
    let scope = json!({"user_id":"receipt-owner","workspace_id":"research","project_id":"study"});
    let publish = json!({"op":"publish","command_id":"accepted-original","scope":scope,
        "kind":"knowledge","title":"Original result","text":"Original evidence"});
    let first = execute(store, publish.clone()).unwrap();
    let lookup = json!({"op":"publication_receipt","command_id":"accepted-original","scope":scope});
    assert_eq!(execute(store, lookup.clone()).unwrap(), first);
    let mut revise = publish.clone();
    revise["command_id"] = json!("later-version");
    revise["object_id"] = first["ref"]["object_id"].clone();
    revise["expected_version"] = first["ref"]["version_id"].clone();
    revise["text"] = json!("Later evidence");
    let second = execute(store, revise).unwrap();
    assert_ne!(second["ref"], first["ref"]);
    assert_eq!(execute(store, lookup.clone()).unwrap(), first);
    let mut changed = publish;
    changed["metadata"] = json!({"inputs":["new-renderer-field"]});
    assert!(matches!(execute(store, changed), Err(Error::Conflict(_))));
    let collection = execute(store, json!({"op":"library_collection_save","scope":scope,
        "command_id":"saved-collection","title":"Data","description":"Initial","parent_ref":null})).unwrap();
    let saved = json!({"op":"publication_receipt","command_id":"saved-collection","scope":scope});
    execute(store, json!({"op":"library_collection_save","scope":scope,
        "command_id":"revised-collection","title":"Data","description":"Revised","parent_ref":null,
        "base_ref":collection["object"]["ref"]})).unwrap();
    assert_eq!(execute(store, saved.clone()).unwrap(), collection["object"]);
    for other in [
        json!({"user_id":"receipt-owner","workspace_id":"research"}),
        json!({"user_id":"other","workspace_id":"research","project_id":"study"}),
    ] {
        let mut wrong = lookup.clone();
        wrong["scope"] = other.clone();
        let mut other_collection = saved.clone();
        other_collection["scope"] = other;
        assert!(matches!(execute(store, other_collection), Err(Error::NotFound)));
        assert!(matches!(execute(store, wrong), Err(Error::NotFound)));
    }
    let mut missing = lookup;
    missing["command_id"] = json!("not-submitted");
    assert!(execute(store, missing).unwrap().is_null());
}
