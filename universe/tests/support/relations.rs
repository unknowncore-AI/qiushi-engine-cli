use aros_universe::{Error, Request, Store};
use serde_json::{json, Value};

fn execute(store: &mut Store, value: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(value).unwrap())
}

pub fn batched_relations_share_cut_and_keep_individual_cursors(store: &mut Store) {
    let shared = json!({"user_id":"batch-reader","workspace_id":"workspace"});
    let project = json!({"user_id":"batch-reader","workspace_id":"workspace","project_id":"project"});
    let publish = |id: &str, scope: &Value, relations: Value| json!({
        "op":"publish","command_id":id,"kind":"material","scope":scope,
        "title":id,"text":id,"relations":relations
    });
    let first = execute(store, publish("first", &shared, json!([]))).unwrap();
    let second = execute(store, publish("second", &shared, json!([]))).unwrap();
    let seed = execute(store, publish("seed", &project, json!([
        {"predicate":"cites","target":first["ref"]},
        {"predicate":"uses","target":second["ref"],"conditions":{"phase":"initial"},"sources":[{"page":2}]}
    ]))).unwrap();
    let edge = json!([{"predicate":"derived_from","target":seed["ref"]}]);
    let incoming = execute(store, publish("incoming", &project, edge.clone())).unwrap();
    execute(store, publish("shared-incoming", &shared, edge.clone())).unwrap();
    let other_scope = json!({"user_id":"batch-reader","workspace_id":"workspace","project_id":"other"});
    let hidden = execute(store, publish("hidden-incoming", &other_scope, edge.clone())).unwrap();
    let refs = json!([seed["ref"],first["ref"],seed["ref"]]);
    let request = json!({"op":"related_batch","refs":refs,"scope":project,"direction":"both","limit":1});
    let batch = execute(store, request.clone()).unwrap();
    assert_eq!(batch["items"].as_array().unwrap().len(), 3);
    assert_eq!(batch["items"][0], batch["items"][2], "duplicate refs retain the same page");
    assert_eq!(batch["items"][0]["ref"], seed["ref"]);
    assert_eq!(batch["items"][0]["items"][0]["subject"], seed["ref"]);
    assert_eq!(batch["items"][0]["items"][0]["target"], first["ref"]);
    assert_eq!(batch["items"][1]["ref"], first["ref"]);
    assert_eq!(batch["items"][1]["items"][0]["subject"], seed["ref"]);
    assert!(batch["items"][1]["next_cursor"].is_null());
    let cut = batch["source_cut"].clone();
    let late = execute(store, publish("late-incoming", &project, edge.clone())).unwrap();
    let next = json!({"op":"related","ref":seed["ref"],"scope":project,"direction":"both",
        "through":cut,"cursor":batch["items"][0]["next_cursor"],"limit":100});
    let rest = execute(store, next.clone()).unwrap();
    assert_eq!(rest["source_cut"], cut);
    assert_eq!(rest["items"].as_array().unwrap().len(), 3);
    assert_eq!(rest["items"][0]["predicate"], "uses");
    assert_eq!(rest["items"][0]["conditions"], json!({"phase":"initial"}));
    assert_eq!(rest["items"][0]["sources"], json!([{"page":2}]));
    assert_eq!(rest["items"][1]["subject"], incoming["ref"]);
    assert!(!rest["items"].as_array().unwrap().iter().any(|item| item["subject"] == late["ref"] || item["subject"] == hidden["ref"]));
    let mut at_cut = request;
    at_cut["through"] = cut.clone();
    assert_eq!(execute(store, at_cut.clone()).unwrap(), batch);
    at_cut["refs"] = json!([seed["ref"]]);
    at_cut["predicate"] = json!("derived_from");
    at_cut["direction"] = json!("in");
    at_cut["limit"] = json!(100);
    at_cut["exact_scope"] = json!(true);
    let exact = execute(store, at_cut.clone()).unwrap();
    assert_eq!(exact["items"][0]["items"].as_array().unwrap().len(), 1);
    assert_eq!(exact["items"][0]["items"][0]["subject"], incoming["ref"]);

    let mut denied = at_cut.clone();
    denied["refs"] = json!([seed["ref"],first["ref"]]);
    assert!(matches!(execute(store, denied), Err(Error::NotFound)), "one inaccessible ref fails the whole batch");
    denied = at_cut.clone();
    denied["refs"] = json!([seed["ref"],hidden["ref"]]);
    denied["exact_scope"] = json!(false);
    assert!(matches!(execute(store, denied), Err(Error::NotFound)));
    denied = at_cut.clone();
    denied["refs"] = json!([late["ref"]]);
    assert!(matches!(execute(store, denied), Err(Error::NotFound)));
    let mut mismatched = next;
    mismatched["through"] = json!(cut.as_u64().unwrap() - 1);
    assert!(matches!(execute(store, mismatched), Err(Error::Invalid(_))));

    let mut revision = publish("seed-next", &project, json!([]));
    revision["object_id"] = seed["ref"]["object_id"].clone();
    revision["expected_version"] = seed["ref"]["version_id"].clone();
    let revised = execute(store, revision).unwrap();
    let history = execute(store, json!({"op":"related_batch","refs":[revised["ref"]],"scope":project,
        "direction":"in","predicate":"derived_from","target_history":true})).unwrap();
    assert_eq!(history["items"][0]["items"].as_array().unwrap().len(), 3);
    let out = execute(store, json!({"op":"related_batch","refs":[seed["ref"],incoming["ref"]],"scope":project})).unwrap();
    assert_eq!(out["items"][0]["items"].as_array().unwrap().len(), 2);
    assert_eq!(out["items"][1]["items"][0]["target"], seed["ref"]);
    for refs in [json!([]), json!(vec![seed["ref"].clone(); 101])] {
        assert!(matches!(execute(store, json!({"op":"related_batch","refs":refs,"scope":project})), Err(Error::Invalid(_))));
    }
}

/// Catalog selection and its subsequent lineage reads use one source cut.
pub fn catalog_cut_pins_related_sources(store: &mut Store) {
    let scope = json!({"user_id":"cut-reader","workspace_id":"workspace"});
    let publish = |id: &str, kind: &str, edges: Value| json!({
        "op":"publish","command_id":id,"scope":scope,"kind":kind,
        "title":id,"text":id,"relations":edges
    });
    let raw = execute(store, publish("source", "material", json!([]))).unwrap();
    let other = execute(store, publish("other", "material", json!([]))).unwrap();
    let edges = json!([{"predicate":"derived_from","target":raw["ref"]}]);
    let first = execute(store, publish("first-parse", "representation", edges.clone())).unwrap();
    let second = execute(store, publish("second-parse", "representation", edges.clone())).unwrap();
    let catalog = json!({"op":"find","scope":scope,"kind":"material","limit":1});
    let selected = execute(store, catalog.clone()).unwrap();
    let cut = selected["source_cut"].clone();
    assert!(cut.as_u64().unwrap() > 0);
    let later = execute(store, publish("late-parse", "representation", edges)).unwrap();
    let mut rest = catalog;
    rest["cursor"] = selected["next_cursor"].clone();
    let rest = execute(store, rest).unwrap();
    assert_eq!(rest["source_cut"], cut);
    assert_eq!(rest["items"][0]["ref"], other["ref"]);
    let request = json!({"op":"related","ref":raw["ref"],"scope":scope,
        "direction":"in","predicate":"derived_from","through":cut,"limit":1});
    let page = execute(store, request.clone()).unwrap();
    assert_eq!(page["source_cut"], cut);
    assert_eq!(page["items"][0]["subject"], first["ref"]);
    let mut next = request.clone();
    next["cursor"] = page["next_cursor"].clone();
    let tail = execute(store, next.clone()).unwrap();
    assert_eq!(tail["items"][0]["subject"], second["ref"]);
    assert!(tail["next_cursor"].is_null());
    next["through"] = json!(cut.as_u64().unwrap() - 1);
    assert!(matches!(execute(store, next), Err(Error::Invalid(_))));
    let mut fresh = request.clone();
    fresh.as_object_mut().unwrap().remove("through");
    fresh["limit"] = json!(100);
    assert_eq!(execute(store, fresh).unwrap()["items"].as_array().unwrap().len(), 3);
    let outgoing = json!({"op":"related","ref":first["ref"],"scope":scope,"through":cut});
    assert_eq!(execute(store, outgoing.clone()).unwrap()["items"][0]["target"], raw["ref"]);
    let mut late_source = outgoing;
    late_source["ref"] = later["ref"].clone();
    assert!(matches!(execute(store, late_source), Err(Error::NotFound)));
    let mut future = request;
    future["through"] = json!(u64::MAX);
    assert!(matches!(execute(store, future), Err(Error::Invalid(_))));
}

pub fn incoming_history_keeps_exact_targets_at_source_cut(store: &mut Store) {
    let scope = json!({"user_id":"maintenance","workspace_id":"workspace","project_id":"project"});
    let publish = |id: &str, kind: &str, edges: Value| json!({
        "op":"publish","command_id":id,"scope":scope,"kind":kind,"title":id,"text":id,"relations":edges
    });
    let raw1 = execute(store, publish("original-1", "material", json!([]))).unwrap();
    let edge1 = json!([{"predicate":"derived_from","target":raw1["ref"]}]);
    let old = execute(store, publish("old-understanding", "topic", edge1.clone())).unwrap();
    let mut revise = publish("original-2", "material", json!([]));
    revise["object_id"] = raw1["ref"]["object_id"].clone();
    revise["expected_version"] = raw1["ref"]["version_id"].clone();
    let raw2 = execute(store, revise).unwrap();
    let current = execute(store, publish("current-understanding", "topic", json!([
        {"predicate":"derived_from","target":raw2["ref"]}
    ]))).unwrap();
    let request = json!({"op":"related","ref":raw2["ref"],"scope":scope,"direction":"in",
        "predicate":"derived_from","target_history":true,"limit":1});
    let first = execute(store, request.clone()).unwrap();
    assert_eq!(first["items"][0]["subject"], old["ref"]);
    assert_eq!(first["items"][0]["target"], raw1["ref"]);
    execute(store, publish("late-understanding", "topic", edge1.clone())).unwrap();
    let mut hidden = publish("private-understanding", "topic", edge1);
    hidden["scope"]["project_id"] = json!("other-project");
    execute(store, hidden).unwrap();
    let mut revise = publish("original-3", "material", json!([]));
    revise["object_id"] = raw2["ref"]["object_id"].clone();
    revise["expected_version"] = raw2["ref"]["version_id"].clone();
    let raw3 = execute(store, revise).unwrap();
    execute(store, publish("future-understanding", "topic", json!([
        {"predicate":"derived_from","target":raw3["ref"]}
    ]))).unwrap();
    let mut next = request.clone();
    next["cursor"] = first["next_cursor"].clone();
    next["through"] = first["source_cut"].clone();
    let second = execute(store, next.clone()).unwrap();
    assert_eq!(second["items"][0]["subject"], current["ref"]);
    assert_eq!(second["items"][0]["target"], raw2["ref"]);
    assert!(second["next_cursor"].is_null());
    next["target_history"] = json!(false);
    assert!(matches!(execute(store, next), Err(Error::Invalid(_))));
    let mut fresh = request;
    fresh["limit"] = json!(100);
    assert_eq!(execute(store, fresh.clone()).unwrap()["items"].as_array().unwrap().len(), 3);
    fresh["target_history"] = json!(false);
    let exact = execute(store, fresh.clone()).unwrap();
    assert_eq!(exact["items"].as_array().unwrap().len(), 1);
    assert_eq!(exact["items"][0]["target"], raw2["ref"]);
    fresh["target_history"] = json!(true);
    fresh["direction"] = json!("out");
    assert!(matches!(execute(store, fresh), Err(Error::Invalid(_))));
}

/// Run the same visibility/version/pagination scenario on both SQL backends.
pub fn incident_relations(store: &mut Store) {
    let shared = json!({"user_id":"relations-owner","workspace_id":"workspace"});
    let project = json!({"user_id":"relations-owner","workspace_id":"workspace","project_id":"p1"});
    let publish = |id: &str, scope: &Value, edges: Value| {
        json!({
            "op":"publish","command_id":id,"scope":scope,"kind":"material",
            "title":id,"text":id,"relations":edges
        })
    };
    let unrelated = execute(store, publish("unrelated", &shared, json!([]))).unwrap();
    let source = execute(
        store,
        publish(
            "source",
            &shared,
            json!([{"predicate":"cites","target":unrelated["ref"]}]),
        ),
    )
    .unwrap();
    let edge = json!({"predicate":"derived_from","target":source["ref"],
        "conditions":{"complete":true},"sources":[{"page":2}]});
    let a = execute(store, publish("a", &shared, json!([edge, edge]))).unwrap();
    let b = execute(store, publish("b", &project, json!([edge]))).unwrap();
    for (id, hidden) in [
        (
            "other-project",
            json!({"user_id":"relations-owner","workspace_id":"workspace","project_id":"p2"}),
        ),
        (
            "other-user",
            json!({"user_id":"other","workspace_id":"workspace"}),
        ),
        (
            "other-workspace",
            json!({"user_id":"relations-owner","workspace_id":"other"}),
        ),
    ] {
        execute(store, publish(id, &hidden, json!([edge]))).unwrap();
    }
    let incoming = json!({"op":"related","ref":source["ref"],"scope":project,
        "direction":"in","predicate":"derived_from","limit":1});
    let first = execute(store, incoming.clone()).unwrap();
    assert_eq!(first["items"][0]["subject"], a["ref"]);
    assert_eq!(first["items"][0]["target"], source["ref"]);
    assert_eq!(first["items"][0]["conditions"], edge["conditions"]);
    assert_eq!(first["items"][0]["sources"], edge["sources"]);

    let both = execute(
        store,
        json!({"op":"related","ref":source["ref"],
        "scope":project,"direction":"both"}),
    )
    .unwrap();
    assert_eq!(both["items"].as_array().unwrap().len(), 4);
    assert_eq!(both["items"][0]["subject"], source["ref"]);
    assert_eq!(both["items"][0]["target"], unrelated["ref"]);
    // Missing direction retains the old outgoing-only contract.
    let outgoing = execute(
        store,
        json!({"op":"related","ref":source["ref"],"scope":project}),
    )
    .unwrap();
    assert_eq!(outgoing["items"].as_array().unwrap().len(), 1);

    // Revisions retain historical edges. An opened page also excludes later
    // publications while a fresh query discovers them.
    let mut revision = publish("a-revised", &shared, json!([]));
    revision["object_id"] = a["ref"]["object_id"].clone();
    revision["expected_version"] = a["ref"]["version_id"].clone();
    execute(store, revision).unwrap();
    let later = execute(store, publish("later", &shared, json!([edge]))).unwrap();
    let mut request = incoming.clone();
    request["cursor"] = first["next_cursor"].clone();
    let second = execute(store, request.clone()).unwrap();
    assert_eq!(second["items"][0]["subject"], a["ref"]);
    request["cursor"] = second["next_cursor"].clone();
    let third = execute(store, request.clone()).unwrap();
    assert_eq!(third["items"][0]["subject"], b["ref"]);
    assert!(third["next_cursor"].is_null());

    let mut fresh = incoming.clone();
    fresh["limit"] = json!(100);
    let page = execute(store, fresh.clone()).unwrap();
    let subjects: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["subject"].clone())
        .collect();
    assert_eq!(
        subjects,
        vec![
            a["ref"].clone(),
            a["ref"].clone(),
            b["ref"].clone(),
            later["ref"].clone()
        ]
    );
    fresh["scope"] = shared.clone();
    assert_eq!(
        execute(store, fresh).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    for (field, value) in [
        ("direction", json!("both")),
        ("predicate", json!("cites")),
        ("scope", shared.clone()),
    ] {
        let mut changed = request.clone();
        changed[field] = value;
        assert!(matches!(execute(store, changed), Err(Error::Invalid(_))));
    }
    let mut denied = incoming.clone();
    denied["scope"]["user_id"] = json!("other");
    assert!(matches!(execute(store, denied), Err(Error::NotFound)));

    let mut update_source = publish("source-revised", &shared, json!([]));
    update_source["object_id"] = source["ref"]["object_id"].clone();
    update_source["expected_version"] = source["ref"]["version_id"].clone();
    let new_source = execute(store, update_source).unwrap();
    let mut newer = incoming;
    newer["ref"] = new_source["ref"].clone();
    assert!(execute(store, newer).unwrap()["items"]
        .as_array()
        .unwrap()
        .is_empty());
}

/// A newer representation can reference a newer material without erasing the
/// historical derivation of the exact older material version.
pub fn historical_lineage(store: &mut Store) {
    let scope = json!({"user_id":"lineage-owner","workspace_id":"workspace"});
    let material = |id: &str| {
        json!({"op":"publish","command_id":id,"scope":scope,"kind":"material",
            "title":id,"text":id})
    };
    let m1 = execute(store, material("material-v1")).unwrap();
    let mut update = material("material-v2");
    update["object_id"] = m1["ref"]["object_id"].clone();
    update["expected_version"] = m1["ref"]["version_id"].clone();
    let m2 = execute(store, update).unwrap();
    let representation = |id: &str, target: &Value| {
        json!({"op":"publish","command_id":id,"scope":scope,"kind":"representation",
            "title":id,"text":id,"relations":[{"predicate":"derived_from","target":target,
            "conditions":{"interpretation":id}}]})
    };
    let r1 = execute(store, representation("representation-v1", &m1["ref"])).unwrap();
    let mut update = representation("representation-v2", &m2["ref"]);
    update["object_id"] = r1["ref"]["object_id"].clone();
    update["expected_version"] = r1["ref"]["version_id"].clone();
    let r2 = execute(store, update).unwrap();
    let incoming = |target: &Value| {
        json!({"op":"related","ref":target,"scope":scope,
            "direction":"in","predicate":"derived_from"})
    };
    let old = execute(store, incoming(&m1["ref"])).unwrap();
    assert_eq!(old["items"].as_array().unwrap().len(), 1);
    assert_eq!(old["items"][0]["subject"], r1["ref"]);
    assert_eq!(
        old["items"][0]["conditions"]["interpretation"],
        "representation-v1"
    );
    let new = execute(store, incoming(&m2["ref"])).unwrap();
    assert_eq!(new["items"][0]["subject"], r2["ref"]);

    // Multiple interpretations of one exact material version are all evidence;
    // the relationship API does not select the latest interpretation for callers.
    let mut revisit = representation("representation-v3", &m1["ref"]);
    revisit["object_id"] = r2["ref"]["object_id"].clone();
    revisit["expected_version"] = r2["ref"]["version_id"].clone();
    let r3 = execute(store, revisit).unwrap();
    let old = execute(store, incoming(&m1["ref"])).unwrap();
    assert_eq!(old["items"].as_array().unwrap().len(), 2);
    assert_eq!(old["items"][0]["subject"], r1["ref"]);
    assert_eq!(old["items"][1]["subject"], r3["ref"]);
    let new = execute(store, incoming(&m2["ref"])).unwrap();
    assert_eq!(new["items"].as_array().unwrap().len(), 1);
    assert_eq!(new["items"][0]["subject"], r2["ref"]);
}
