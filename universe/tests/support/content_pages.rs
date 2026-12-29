use aros_universe::{Request, Store};
use serde_json::{json, Value};

fn run(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}

pub fn exact_content_pages(store: &mut Store) {
    let scope = json!({"user_id":"reader","workspace_id":"research"});
    let project = json!({"user_id":"reader","workspace_id":"research","project_id":"optics"});
    let shared = run(store, json!({"op":"publish","command_id":"shared","scope":scope,
        "kind":"material","title":"Reference","text":"Shared source","metadata":{"title":"Source details"}}));
    let old = run(store, json!({"op":"publish","command_id":"first","scope":project,
        "kind":"note","title":"First conditions","text":"abc\u{03bb}defghi"}));
    let current = run(store, json!({"op":"publish","command_id":"second","scope":project,
        "object_id":old["ref"]["object_id"],"expected_version":old["ref"]["version_id"],
        "kind":"note","title":"New conditions","text":"Revised source"}));
    for reference in [&old["ref"], &current["ref"], &shared["ref"]] {
        let request = json!({"op":"read","ref":reference,"scope":project,"offset":2,"limit":2});
        let full = run(store, request.clone());
        let mut content_request = request;
        content_request["include_object"] = json!(false);
        let content = run(store, content_request);
        let mut expected = full.clone();
        assert!(expected.as_object_mut().unwrap().remove("object").is_some());
        assert_eq!(content, expected, "exact bytes and cursor do not depend on metadata projection");
    }
    let ranges = json!([
        {"ref":current["ref"],"offset":1,"limit":4},
        {"ref":old["ref"],"offset":3,"limit":1},
        {"ref":shared["ref"],"offset":13,"limit":4},
        {"ref":old["ref"],"offset":0,"limit":7}
    ]);
    let mut expected = run(store, json!({"op":"read_batch","scope":project,"ranges":ranges}));
    for item in expected["items"].as_array_mut().unwrap() {
        assert!(item.as_object_mut().unwrap().remove("object").is_some());
    }
    let content = run(store, json!({"op":"read_batch","scope":project,"ranges":ranges,"include_object":false}));
    assert_eq!(content, expected, "mixed versions, duplicate refs, byte offsets and EOF retain request order");
    let prefixes = run(store, json!({"op":"read_batch","scope":scope,
        "refs":[old["ref"],shared["ref"]],"limit":3,"include_object":false}));
    assert_eq!(prefixes["items"][0]["ref"], old["ref"]);
    assert_eq!(prefixes["items"][1]["ref"], shared["ref"]);

    // Content and full-record reads share visibility, including exact-owner reads.
    for (reader, exact, reference, visible) in [
        (scope.clone(), false, old["ref"].clone(), true),
        (scope.clone(), true, old["ref"].clone(), false),
        (project.clone(), true, old["ref"].clone(), true),
        (project.clone(), true, shared["ref"].clone(), false),
        (json!({"user_id":"reader","workspace_id":"research","project_id":"biology"}), false, old["ref"].clone(), false),
        (json!({"user_id":"other","workspace_id":"research"}), false, shared["ref"].clone(), false),
        (json!({"user_id":"reader","workspace_id":"other"}), false, shared["ref"].clone(), false),
        (scope.clone(), false, json!({"origin":"absent","object_id":old["ref"]["object_id"],"version_id":old["ref"]["version_id"]}), false),
    ] {
        for include in [true, false] {
            for batch in [true, false] {
                let request = if batch {
                    json!({"op":"read_batch","refs":[reference],"scope":reader,
                        "exact_scope":exact,"include_object":include})
                } else {
                    json!({"op":"read","ref":reference,"scope":reader,
                        "exact_scope":exact,"include_object":include,"limit":1})
                };
                let result = store.execute(serde_json::from_value::<Request>(request).unwrap());
                if visible { assert!(result.is_ok()); }
                else { assert_eq!(result.unwrap_err().code(), "not_found"); }
            }
        }
    }
    for (op, offset, limit) in [("read", 999, 1), ("read", 0, 0), ("read_batch", 999, 1), ("read_batch", 0, 65_537)] {
        for include in [true, false] {
            let mut request = json!({"op":op,"scope":scope,"offset":offset,"limit":limit,"include_object":include});
            request[if op == "read" { "ref" } else { "refs" }] =
                if op == "read" { old["ref"].clone() } else { json!([old["ref"]]) };
            assert_eq!(store.execute(serde_json::from_value::<Request>(request).unwrap()).unwrap_err().code(), "invalid_request");
        }
    }
}
