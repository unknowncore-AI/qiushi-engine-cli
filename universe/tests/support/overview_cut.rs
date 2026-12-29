use aros_universe::{Request, Store};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"work"})
}
fn project(name: &str) -> Value {
    json!({"user_id":"owner","workspace_id":"work","project_id":name})
}
fn execute(store: &mut Store, value: Value) -> Value {
    store
        .execute(serde_json::from_value::<Request>(value).unwrap())
        .unwrap()
}
fn publish(store: &mut Store, id: &str, kind: &str, extra: Value) -> Value {
    let mut request = json!({"op":"publish","command_id":id,"object_id":id,"scope":scope(),
        "kind":kind,"title":id,"text":"retained segment"});
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    execute(store, request)
}
fn parsed(store: &mut Store, id: &str, original: &Value, extra: Value) -> Value {
    let mut extra = extra.as_object().unwrap().clone();
    extra.insert("sources".into(), json!([{"ref":original["ref"]}]));
    publish(store, id, "representation", Value::Object(extra))
}
fn part(
    store: &mut Store,
    id: &str,
    original: &Value,
    representation: &Value,
    owner: Value,
) -> Value {
    publish(
        store,
        id,
        "representation_part",
        json!({"scope":owner,
        "metadata":{"material_ref":original["ref"],"representation_ref":representation["ref"]}}),
    )
}
fn legacy() -> Value {
    json!({"context_key":format!("{:x}", Sha256::digest(b"null"))})
}
fn overview(
    store: &mut Store,
    id: &str,
    original: &Value,
    representation: &Value,
    context: Value,
    extra: Value,
) -> Value {
    let mut metadata = json!({"material_ref":original["ref"],"representation_ref":representation["ref"],"detail":"overview"});
    metadata
        .as_object_mut()
        .unwrap()
        .extend(context.as_object().unwrap().clone());
    let mut extra = extra.as_object().unwrap().clone();
    extra.insert("metadata".into(), metadata);
    extra.insert("media_type".into(), json!("application/json"));
    extra.insert(
        "text".into(),
        json!(
            json!({"schema":"aros.knowledge-overview","schema_version":1,
        "source":{"material_ref":original["ref"],"representation_ref":representation["ref"]},
        "request_context":context.get("request_context").unwrap_or(&Value::Null),"overview":id})
            .to_string()
        ),
    );
    extra.insert(
        "relations".into(),
        json!([{"predicate":"derived_from","target":original["ref"]},
        {"predicate":"represents","target":representation["ref"]}]),
    );
    publish(store, id, "material_overview", Value::Object(extra))
}
fn read(store: &mut Store, object: &Value, scope: Value) -> Value {
    execute(
        store,
        json!({"op":"read","ref":object["ref"],"scope":scope}),
    )["object"]
        .clone()
}

pub fn legacy_and_absence_survive_paging(store: &mut Store) {
    let first = publish(store, "first", "material", json!({}));
    let second = publish(store, "second", "material", json!({}));
    let absent = publish(store, "absent", "material", json!({}));
    let p1 = parsed(store, "parsed-first", &first, json!({}));
    let p2 = parsed(store, "parsed-second", &second, json!({}));
    let p3 = parsed(store, "parsed-absent", &absent, json!({}));
    let old1 = overview(store, "old-first", &first, &p1, legacy(), json!({}));
    let old2 = overview(store, "old-second", &second, &p2, legacy(), json!({}));
    for (id, context) in [
        ("unknown", json!({})),
        ("unproven", json!({"context_key":"not-the-neutral-key"})),
        (
            "request-view",
            json!({"request_context":{"question":"specific task"},"context_key":legacy()["context_key"]}),
        ),
        (
            "false-is-not-null",
            json!({"request_context":false,"context_key":legacy()["context_key"]}),
        ),
    ] {
        overview(store, id, &first, &p1, context, json!({}));
    }
    let page = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"material","category":"all","limit":1}),
    );
    assert_eq!(page["items"][0]["neutral_overview_ref"], old1["ref"]);
    assert!(page["items"][0].get("material_identity").is_none());
    let newer = overview(
        store,
        "new-second",
        &second,
        &p2,
        json!({"request_context":null,"context_key":"obsolete-key"}),
        json!({"object_id":old2["ref"]["object_id"],"expected_version":old2["ref"]["version_id"]}),
    );
    let new3 = overview(
        store,
        "new-third",
        &absent,
        &p3,
        json!({"request_context":null}),
        json!({}),
    );
    let next = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"material","category":"all",
        "limit":1,"cursor":page["next_cursor"]}),
    );
    assert_eq!(next["items"][0]["ref"], second["ref"]);
    assert_eq!(next["items"][0]["neutral_overview_ref"], old2["ref"]);
    let last = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"material","category":"all",
        "limit":1,"cursor":next["next_cursor"]}),
    );
    assert_eq!(last["items"][0]["ref"], absent["ref"]);
    assert_eq!(
        last["items"][0].get("neutral_overview_ref"),
        Some(&Value::Null)
    );
    assert!(last["next_cursor"].is_null());
    assert_eq!(
        read(store, &second, scope())["neutral_overview_ref"],
        newer["ref"]
    );
    assert_eq!(
        read(store, &absent, scope())["neutral_overview_ref"],
        new3["ref"]
    );
    let unrelated = publish(store, "memory", "memory", json!({}));
    assert!(unrelated.get("neutral_overview_ref").is_none());
}

pub fn parsed_sources_pin_their_own_overview(store: &mut Store) {
    let original = publish(store, "original", "material", json!({}));
    let first = parsed(store, "parsed", &original, json!({}));
    let second = parsed(
        store,
        "parsed-new",
        &original,
        json!({"object_id":first["ref"]["object_id"],
        "expected_version":first["ref"]["version_id"]}),
    );
    let one = part(store, "part-one", &original, &first, scope());
    let two = part(store, "part-two", &original, &first, scope());
    let three = part(store, "part-three", &original, &second, scope());
    let old1 = overview(
        store,
        "overview-first",
        &original,
        &first,
        legacy(),
        json!({}),
    );
    let old2 = overview(
        store,
        "overview-second",
        &original,
        &second,
        legacy(),
        json!({}),
    );
    assert_eq!(
        read(store, &original, scope())["neutral_overview_ref"],
        old2["ref"]
    );
    assert_eq!(
        read(store, &first, scope())["neutral_overview_ref"],
        old1["ref"]
    );
    assert_eq!(
        read(store, &second, scope())["neutral_overview_ref"],
        old2["ref"]
    );
    let page = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation_part","query":"segment","limit":1}),
    );
    assert_eq!(page["items"][0]["ref"], one["ref"]);
    assert_eq!(page["items"][0]["neutral_overview_ref"], old1["ref"]);
    let newer = overview(
        store,
        "overview-update",
        &original,
        &first,
        json!({"request_context":null}),
        json!({"object_id":old1["ref"]["object_id"],"expected_version":old1["ref"]["version_id"]}),
    );
    let next = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation_part","query":"segment",
        "limit":1,"cursor":page["next_cursor"]}),
    );
    assert_eq!(next["items"][0]["ref"], two["ref"]);
    assert_eq!(next["items"][0]["neutral_overview_ref"], old1["ref"]);
    let last = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation_part","query":"segment",
        "limit":1,"cursor":next["next_cursor"]}),
    );
    assert_eq!(last["items"][0]["ref"], three["ref"]);
    assert_eq!(last["items"][0]["neutral_overview_ref"], old2["ref"]);
    assert_eq!(
        read(store, &one, scope())["neutral_overview_ref"],
        newer["ref"]
    );
    assert_eq!(
        read(store, &first, scope())["neutral_overview_ref"],
        newer["ref"]
    );
    assert!(read(store, &one, scope())
        .get("material_identity")
        .is_none());

    let different = publish(store, "different", "material", json!({}));
    let mismatch = part(store, "mismatch", &different, &first, scope());
    assert_eq!(
        read(store, &mismatch, scope()).get("neutral_overview_ref"),
        Some(&Value::Null)
    );
    let hidden = parsed(
        store,
        "hidden-parser",
        &original,
        json!({"scope":project("hidden")}),
    );
    let hidden_part = part(store, "hidden-part", &original, &hidden, scope());
    overview(
        store,
        "hidden-parser-overview",
        &original,
        &hidden,
        legacy(),
        json!({}),
    );
    assert_eq!(
        read(store, &hidden_part, project("reader")).get("neutral_overview_ref"),
        Some(&Value::Null)
    );
    let own = part(store, "project-part", &original, &first, project("reader"));
    let exact = execute(
        store,
        json!({"op":"read","scope":project("reader"),"exact_scope":true,"ref":own["ref"]}),
    );
    assert_eq!(
        exact["object"].get("neutral_overview_ref"),
        Some(&Value::Null)
    );
    assert_eq!(
        read(store, &own, project("reader"))["neutral_overview_ref"],
        newer["ref"]
    );
}
