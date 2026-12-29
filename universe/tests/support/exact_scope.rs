use aros_universe::{Error, Request, Store};
use serde_json::{json, Value};

fn execute(store: &mut Store, request: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(request).unwrap())
}

pub fn project_library(store: &mut Store) {
    let root = json!({"user_id":"owner","workspace_id":"workspace"});
    let project = json!({"user_id":"owner","workspace_id":"workspace","project_id":"project"});
    let other = json!({"user_id":"owner","workspace_id":"workspace","project_id":"other"});
    let publish = |id: &str, scope: &Value, relations: Value| {
        json!({
            "op":"publish", "command_id":id, "scope":scope, "kind":"material",
            "title":id, "text":"spectral evidence", "relations":relations
        })
    };
    let private = execute(store, publish("private", &root, json!([]))).unwrap();
    let first = execute(store, publish("first", &project, json!([]))).unwrap();
    let edge = json!({"predicate":"cites","target":first["ref"]});
    execute(store, publish("private-citation", &root, json!([edge]))).unwrap();
    execute(store, publish("other-citation", &other, json!([edge]))).unwrap();
    let second = execute(store, publish("second", &project, json!([edge]))).unwrap();
    for query in ["", "spectral"] {
        let request =
            json!({"op":"find","scope":project,"exact_scope":true,"query":query,"limit":1});
        let page = execute(store, request.clone()).unwrap();
        assert_eq!(page["items"][0]["ref"], first["ref"]);
        assert_eq!(page["index_coverage"]["objects"], 2);
        let mut next = request.clone();
        next["cursor"] = page["next_cursor"].clone();
        let last = execute(store, next).unwrap();
        assert_eq!(last["items"][0]["ref"], second["ref"]);
        assert!(last["next_cursor"].is_null());
        let mut inherited = request;
        inherited["exact_scope"] = json!(false);
        inherited["cursor"] = page["next_cursor"].clone();
        assert!(matches!(execute(store, inherited), Err(Error::Invalid(_))));
    }
    let inherited = execute(store, json!({"op":"find","scope":project})).unwrap();
    assert_eq!(inherited["items"].as_array().unwrap().len(), 4);
    let root_only = execute(store, json!({"op":"find","scope":root,"exact_scope":true})).unwrap();
    assert_eq!(root_only["items"].as_array().unwrap().len(), 2);
    for (record, allowed) in [(&private, false), (&first, true)] {
        for request in [
            json!({"op":"read","scope":project,"exact_scope":true,"ref":record["ref"]}),
            json!({"op":"history","scope":project,"exact_scope":true,"object_id":record["ref"]["object_id"]}),
            json!({"op":"related","scope":project,"exact_scope":true,"ref":record["ref"]}),
        ] {
            let result = execute(store, request);
            if allowed {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
            }
        }
    }
    for direction in ["in", "both"] {
        let page = execute(
            store,
            json!({"op":"related","scope":project,"exact_scope":true,
            "ref":first["ref"],"direction":direction,"limit":1}),
        )
        .unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["items"][0]["subject"], second["ref"]);
        assert!(page["next_cursor"].is_null());
    }
    let scope: aros_universe::Scope = serde_json::from_value(project.clone()).unwrap();
    let reference = serde_json::from_value(first["ref"].clone()).unwrap();
    let (record, mut stream) = store
        .open_content(&reference, scope.read_scope(true))
        .unwrap();
    assert_eq!(record, first);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut bytes).unwrap();
    assert_eq!(bytes, b"spectral evidence");
    let private_ref = serde_json::from_value(private["ref"].clone()).unwrap();
    assert!(matches!(
        store.open_content(&private_ref, scope.read_scope(true)),
        Err(Error::NotFound)
    ));
    // Existing personal views and cursors retain their inheritance semantics.
    let page = execute(store, json!({"op":"find","scope":project,"limit":1})).unwrap();
    let old_style = execute(
        store,
        json!({"op":"find","scope":project,"limit":1,
        "cursor":page["next_cursor"],"exact_scope":false}),
    )
    .unwrap();
    assert_eq!(old_style["items"][0]["ref"], first["ref"]);
}
