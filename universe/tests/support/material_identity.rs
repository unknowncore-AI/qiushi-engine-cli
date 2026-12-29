use aros_universe::{Error, Request, Store, TEXT_INDEX_LIMIT_BYTES};
use serde_json::{json, Value};

fn user() -> Value {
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
fn material(store: &mut Store, id: &str, scope: Value, extra: Value) -> Value {
    let mut request = json!({"op":"publish","command_id":id,"object_id":id,"scope":scope,
        "kind":"material","title":format!("{id}.pdf"),"text":"retained original bytes",
        "media_type":"application/pdf","metadata":{"license":"retained"}});
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    execute(store, request)
}
fn overview(
    store: &mut Store,
    id: &str,
    original: &Value,
    scope: Value,
    identity: Value,
    extra: Value,
) -> Value {
    let parsed = execute(
        store,
        json!({"op":"publish","command_id":format!("{id}-parsed"),
        "scope":scope,"kind":"representation","title":"Parsed original","text":"parsed retained evidence",
        "sources":[{"ref":original["ref"]}]}),
    );
    let mut request = json!({"op":"publish","command_id":id,"object_id":id,"scope":scope,
        "kind":"material_overview","title":original["title"],"media_type":"application/json",
        "text":json!({"material_identity":identity,"request_context":null}).to_string(),
        "metadata":{"material_ref":original["ref"],"representation_ref":parsed["ref"],
            "request_context":null,"material_identity":identity},
        "sources":[{"ref":original["ref"]},{"ref":parsed["ref"]}],
        "relations":[{"predicate":"derived_from","target":original["ref"]},
            {"predicate":"represents","target":parsed["ref"]}]});
    for (key, value) in extra.as_object().unwrap() {
        if key == "metadata" {
            request["metadata"]
                .as_object_mut()
                .unwrap()
                .extend(value.as_object().unwrap().clone());
        } else {
            request[key] = value.clone();
        }
    }
    execute(store, request)
}
fn read(store: &mut Store, original: &Value, scope: Value) -> Value {
    execute(
        store,
        json!({"op":"read","ref":original["ref"],"scope":scope}),
    )["object"]
        .clone()
}
fn find(store: &mut Store, scope: Value, category: &str, query: &str) -> Value {
    execute(
        store,
        json!({"op":"find","scope":scope,"category":category,"query":query,"limit":100}),
    )
}

pub fn classification_and_search(store: &mut Store) {
    let original = material(store, "upload", user(), json!({}));
    assert_eq!(original["category"], "materials");
    let identity = json!({"title":"Spectral reconstruction methods","material_type":"paper",
        "tags":["光谱", "semantictag"]});
    // Identity fields are intentionally beyond the retained body's index prefix.
    let long = json!({"a_padding":"padding ".repeat(TEXT_INDEX_LIMIT_BYTES / 8 + 100),
        "material_identity":identity,"request_context":null})
    .to_string();
    let neutral = overview(
        store,
        "neutral",
        &original,
        user(),
        identity.clone(),
        json!({"text":long}),
    );
    assert_eq!(neutral["index_coverage"]["reason"], "structured_fields_only");
    let projected = read(store, &original, user());
    for field in ["ref", "title", "metadata", "sha256", "scope"] {
        assert_eq!(
            projected[field], original[field],
            "{field} remains the original record"
        );
    }
    assert_eq!(projected["category"], "papers");
    assert_eq!(
        projected["material_identity"],
        json!({"overview_ref":neutral["ref"],
        "title":identity["title"],"material_type":"paper","tags":identity["tags"]})
    );
    for query in ["Spectral", "semantictag", "光谱"] {
        let page = find(store, user(), "papers", query);
        assert_eq!(page["items"], json!([projected]), "{query}");
        assert_eq!(page["index_coverage"]["objects"], 1);
    }
    let parsed = execute(
        store,
        json!({"op":"find","scope":user(),"kind":"representation",
        "category":"papers","query":"parsed","current_sources_only":true}),
    );
    assert_eq!(
        parsed["items"][0]["ref"],
        neutral["metadata"]["representation_ref"]
    );
    assert!(parsed["items"][0].get("material_identity").is_none());

    overview(
        store,
        "task-view",
        &original,
        user(),
        json!({"material_type":"book","tags":["tasksecret"]}),
        json!({"metadata":{"request_context":{"question":"one task"}}}),
    );
    assert_eq!(read(store, &original, user()), projected);
    assert!(find(store, user(), "all", "tasksecret")["items"]
        .as_array()
        .unwrap()
        .is_empty());
    for (id, extra, expected) in [
        (
            "human",
            json!({"metadata":{"material_type":"book","tags":["human-tag"]}}),
            "books",
        ),
        (
            "source",
            json!({"sources":[{"object_type":"software"}]}),
            "code",
        ),
        ("typed", json!({"kind":"dataset"}), "data"),
        (
            "explicit-general",
            json!({"metadata":{"category":"materials"}}),
            "materials",
        ),
    ] {
        let item = material(store, id, user(), extra);
        overview(
            store,
            &format!("{id}-overview"),
            &item,
            user(),
            identity.clone(),
            json!({}),
        );
        let record = read(store, &item, user());
        assert_eq!(record["category"], expected);
        assert_eq!(record["metadata"], item["metadata"]);
    }
    let newer = material(
        store,
        "upload-new",
        user(),
        json!({"object_id":"upload",
        "expected_version":original["ref"]["version_id"]}),
    );
    assert_eq!(newer["category"], "materials");
    assert!(read(store, &newer, user())
        .get("material_identity")
        .is_none());
    assert_eq!(
        read(store, &original, user()),
        projected,
        "old ref keeps its own understanding"
    );

    // A derived projection must not become immutable original metadata.
    // Import rebuilds identity search from retained neutral overview metadata.
    let temp = tempfile::tempdir().unwrap();
    let bundle = execute(
        store,
        json!({"op":"export_bundle","scope":user(),
        "refs":[original["ref"],neutral["ref"]],"destination":temp.path().join("identity.tar")}),
    );
    let mut target = Store::open(temp.path().join("target"), None).unwrap();
    execute(
        &mut target,
        json!({"op":"import_bundle","command_id":"receive",
        "scope":user(),"source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]}),
    );
    assert_eq!(read(&mut target, &original, user()), projected);
    assert_eq!(
        find(&mut target, user(), "papers", "semantictag")["items"],
        json!([projected])
    );
}

pub fn visibility_and_neutrality(store: &mut Store) {
    let original = material(store, "shared", user(), json!({}));
    let global = overview(
        store,
        "global",
        &original,
        user(),
        json!({"material_type":"paper"}),
        json!({}),
    );
    let one = overview(
        store,
        "one",
        &original,
        project("one"),
        json!({"material_type":"book","tags":["privateone"]}),
        json!({}),
    );
    let two = overview(
        store,
        "two",
        &original,
        project("two"),
        json!({"material_type":"code","tags":["privatetwo"]}),
        json!({}),
    );
    assert_eq!(
        read(store, &original, user())["material_identity"]["overview_ref"],
        global["ref"]
    );
    assert_eq!(
        read(store, &original, project("one"))["material_identity"]["overview_ref"],
        one["ref"]
    );
    assert_eq!(
        read(store, &original, project("two"))["material_identity"]["overview_ref"],
        two["ref"]
    );
    for (scope, query) in [(user(), "privateone"), (project("one"), "privatetwo")] {
        assert!(find(store, scope, "all", query)["items"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    let latest_global = overview(
        store,
        "later-global",
        &original,
        user(),
        json!({"material_type":"note"}),
        json!({}),
    );
    assert_eq!(
        read(store, &original, user())["material_identity"]["overview_ref"],
        latest_global["ref"]
    );
    assert_eq!(
        read(store, &original, project("one"))["material_identity"]["overview_ref"],
        one["ref"],
        "project neutral understanding takes precedence over inherited user understanding"
    );
    let exact = store.execute(
        serde_json::from_value::<Request>(json!({"op":"read",
        "scope":project("one"),"exact_scope":true,"ref":original["ref"]}))
        .unwrap(),
    );
    assert!(matches!(exact, Err(Error::NotFound)));

    let private = material(store, "private", project("one"), json!({}));
    overview(
        store,
        "foreign-project",
        &private,
        project("two"),
        json!({"material_type":"code"}),
        json!({}),
    );
    overview(
        store,
        "foreign-user",
        &private,
        json!({"user_id":"stranger","workspace_id":"work"}),
        json!({"material_type":"code"}),
        json!({}),
    );
    overview(
        store,
        "wrong-original",
        &private,
        project("one"),
        json!({"material_type":"code"}),
        json!({"metadata":{"material_ref":original["ref"]}}),
    );
    overview(
        store,
        "not-neutral",
        &private,
        project("one"),
        json!({"material_type":"code"}),
        json!({"metadata":{"request_context":{}}}),
    );
    overview(
        store,
        "wrong-kind",
        &private,
        project("one"),
        json!({"material_type":"code"}),
        json!({"kind":"overview_view"}),
    );
    execute(
        store,
        json!({"op":"publish","command_id":"legacy-context","scope":project("one"),
        "kind":"material_overview","title":"Old overview","text":"not explicitly neutral",
        "metadata":{"material_ref":private["ref"],"material_identity":{"material_type":"paper"}},
        "relations":[{"predicate":"derived_from","target":private["ref"]}]}),
    );
    assert!(read(store, &private, user())
        .get("material_identity")
        .is_none());
    assert!(read(store, &private, project("one"))
        .get("material_identity")
        .is_none());
    let inherited = overview(
        store,
        "inherited",
        &private,
        user(),
        json!({"material_type":"paper"}),
        json!({}),
    );
    assert_eq!(
        read(store, &private, project("one"))["material_identity"]["overview_ref"],
        inherited["ref"]
    );
    let exact = execute(
        store,
        json!({"op":"read","scope":project("one"),"exact_scope":true,"ref":private["ref"]}),
    );
    assert!(exact["object"].get("material_identity").is_none());
    let own = overview(
        store,
        "private-own",
        &private,
        project("one"),
        json!({"material_type":"book"}),
        json!({}),
    );
    let exact = execute(
        store,
        json!({"op":"read","scope":project("one"),"exact_scope":true,"ref":private["ref"]}),
    );
    assert_eq!(
        exact["object"]["material_identity"]["overview_ref"],
        own["ref"]
    );
}

pub fn snapshot_and_revision(store: &mut Store) {
    let first = material(store, "first", user(), json!({}));
    let second = material(store, "second", user(), json!({}));
    let later = material(store, "later", user(), json!({}));
    let initial =
        json!({"material_type":"paper","title":"Original interpretation","tags":["frozen"]});
    overview(
        store,
        "first-overview",
        &first,
        user(),
        initial.clone(),
        json!({}),
    );
    let old = overview(
        store,
        "second-overview",
        &second,
        user(),
        initial.clone(),
        json!({}),
    );
    let page = execute(
        store,
        json!({"op":"find","scope":user(),"category":"papers","query":"frozen","limit":1}),
    );
    assert_eq!(page["items"][0]["ref"], first["ref"]);
    assert_eq!(page["index_coverage"]["objects"], 2);
    let update = overview(
        store,
        "second-update",
        &second,
        user(),
        json!({"material_type":"book","title":"New interpretation","tags":["future"]}),
        json!({"object_id":old["ref"]["object_id"],"expected_version":old["ref"]["version_id"]}),
    );
    overview(store, "later-overview", &later, user(), initial, json!({}));
    let next = execute(
        store,
        json!({"op":"find","scope":user(),"category":"papers","query":"frozen",
        "limit":1,"cursor":page["next_cursor"]}),
    );
    assert_eq!(next["items"][0]["ref"], second["ref"]);
    assert_eq!(next["items"][0]["category"], "papers");
    assert_eq!(
        next["items"][0]["material_identity"]["overview_ref"],
        old["ref"]
    );
    assert_eq!(
        next["items"][0]["material_identity"]["title"],
        "Original interpretation"
    );
    assert_eq!(next["items"][0]["metadata"], second["metadata"]);
    assert_eq!(next["index_coverage"]["objects"], 2);
    assert!(next["next_cursor"].is_null());
    assert_eq!(
        find(store, user(), "papers", "frozen")["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let current = find(store, user(), "books", "future");
    assert_eq!(current["items"][0]["ref"], second["ref"]);
    assert_eq!(
        current["items"][0]["material_identity"]["overview_ref"],
        update["ref"]
    );
    // A later neutral revision can explicitly withdraw identity without falling
    // back to an older revision of that same overview.
    overview(
        store,
        "withdraw",
        &second,
        user(),
        Value::Null,
        json!({"object_id":update["ref"]["object_id"],"expected_version":update["ref"]["version_id"]}),
    );
    let current = read(store, &second, user());
    assert_eq!(current["category"], "materials");
    assert!(current.get("material_identity").is_none());
}
