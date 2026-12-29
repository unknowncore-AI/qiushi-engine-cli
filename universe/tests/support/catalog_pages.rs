use aros_universe::{Request, Store};
use serde_json::{json, Value};

fn execute(store: &mut Store, value: Value) -> Value {
    store
        .execute(serde_json::from_value::<Request>(value).unwrap())
        .unwrap()
}

pub fn exact_pages(store: &mut Store) {
    let user = json!({"user_id":"reader","workspace_id":"research"});
    let project = json!({"user_id":"reader","workspace_id":"research","project_id":"one"});
    let mut expected = Vec::new();
    let mut project_only = Vec::new();
    for number in 0..33 {
        let scope = match number % 3 {
            0 => user.clone(),
            1 => project.clone(),
            _ => json!({"user_id":"reader","workspace_id":"research","project_id":"two"}),
        };
        let value = execute(
            store,
            json!({
                "op":"publish", "command_id":format!("material-{number}"),
                "scope":scope, "kind":"material", "object_id":format!("material-{number}"),
                "title":format!("光谱材料 {number}"), "text":format!("spectral evidence {number}"),
                "metadata":{"material_type":"paper","tags":["光谱",format!("topic-{number}")]},
                "sources":[{"url":format!("https://example.test/papers/{number}")}]
            }),
        );
        if number % 3 != 2 {
            expected.push(value.clone());
        }
        if number % 3 == 1 {
            project_only.push(value);
        }
    }
    let mut page = execute(
        store,
        json!({"op":"find","scope":project,"query":"光谱","limit":11}),
    );
    let original = expected.last().unwrap();
    let revised = execute(
        store,
        json!({
            "op":"publish", "command_id":"revise-later-member", "scope":original["scope"],
            "kind":"material", "object_id":original["ref"]["object_id"],
            "expected_version":original["ref"]["version_id"], "title":"Changed classification",
            "text":"unrelated new text", "metadata":{"material_type":"book"}
        }),
    );
    execute(
        store,
        json!({"op":"publish","command_id":"future","scope":project,
        "kind":"material","title":"未来光谱材料","text":"spectral late evidence"}),
    );
    let mut actual = Vec::new();
    loop {
        actual.extend(page["items"].as_array().unwrap().iter().cloned());
        if page["next_cursor"].is_null() {
            break;
        }
        page = execute(
            store,
            json!({"op":"find","scope":project,"query":"光谱", "limit":11,
            "cursor":page["next_cursor"]}),
        );
    }
    assert_eq!(
        actual, expected,
        "batch projection retains exact refs, order, scope and all metadata"
    );
    for item in &actual {
        let read = execute(
            store,
            json!({"op":"read","scope":project,"ref":item["ref"]}),
        );
        assert_eq!(&read["object"], item);
    }
    let history = execute(
        store,
        json!({"op":"history","scope":project,
        "object_id":original["ref"]["object_id"],"limit":100}),
    );
    assert_eq!(history["items"], json!([revised, original]));
    let exact_page = execute(
        store,
        json!({"op":"find","scope":project,"exact_scope":true,"query":"光谱","limit":100}),
    );
    // The final old project member was revised and the new material is last.
    assert_eq!(
        &exact_page["items"].as_array().unwrap()[..project_only.len() - 1],
        &project_only[..project_only.len() - 1]
    );
}
