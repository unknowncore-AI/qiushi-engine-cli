use aros_universe::{Request, Store, TransferRequest};
use serde_json::{json, Value};
use std::{fs, io::Read, path::Path};

fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"workspace","project_id":"project"})
}
fn run(store: &mut Store, request: Value) -> Value {
    store
        .execute(serde_json::from_value::<Request>(request).unwrap())
        .unwrap()
}
fn file(store: &mut Store, id: &str, kind: &str, text: &str) -> Value {
    run(
        store,
        json!({"op":"publish","scope":scope(),"command_id":id,"object_id":id,
        "kind":kind,"title":id,"text":text,"media_type":"text/plain"}),
    )
}
fn entry(path: &str, object: &Value) -> Value {
    json!({"kind":"file","path":path,"ref":object["ref"],"scope":object["scope"],
        "sha256":object["sha256"],"size_bytes":object["size_bytes"],"media_type":object["media_type"]})
}
fn collection(
    store: &mut Store,
    id: &str,
    owner: &Value,
    archive: Option<&Value>,
    entries: Vec<Value>,
    previous: Option<&Value>,
) -> Value {
    let mut request = json!({"op":"publish","command_id":format!("{id}-{}",previous.is_some()),"object_id":id,
        "scope":owner,"kind":"material","title":id,"media_type":"application/json",
        "metadata":{"collection":{"schema_version":1},"material_type":"code"},
        "text":json!({"schema_version":1,"kind":"material_collection","scope":owner,"entries":entries}).to_string(),
        "relations":entries.iter().filter_map(|item| item.get("ref")).map(|target|
            json!({"predicate":"contains","target":target,"conditions":{"retained":true}})).collect::<Vec<_>>()});
    if let Some(archive) = archive {
        request["metadata"]["archive_ref"] = archive["ref"].clone();
        request["relations"].as_array_mut().unwrap().push(json!({"predicate":"derived_from","target":archive["ref"],"conditions":{"format":"zip"}}));
    }
    if let Some(previous) = previous {
        request["expected_version"] = previous["ref"]["version_id"].clone();
    }
    run(store, request)
}
fn export(store: &mut Store, reference: &Value, path: &Path) -> Value {
    run(
        store,
        json!({"op":"export_bundle","scope":scope(),"refs":[reference],"destination":path}),
    )
}
fn import(store: &mut Store, id: &str, bundle: &Value) -> Value {
    run(
        store,
        json!({"op":"import_bundle","scope":scope(),"command_id":id,
        "source_path":bundle["destination"],"bundle_sha256":bundle["bundle_sha256"]}),
    )
}
fn read(store: &mut Store, owner: &Value, reference: &Value) -> Value {
    run(store, json!({"op":"read","scope":owner,"ref":reference}))
}
fn find(store: &mut Store, owner: &Value, history: bool) -> Value {
    run(
        store,
        json!({"op":"discover","scope":owner,"query":"nestedexchangeleaf","include_history":history}),
    )
}

pub fn exercise(root: &Path, mut open: impl FnMut(&Path, &str) -> Store) {
    let mut a = open(&root.join("a"), "a");
    let mut b = open(&root.join("b"), "b");
    let compressed = file(
        &mut a,
        "outer-archive",
        "material",
        "retained outer archive bytes",
    );
    let inner = file(
        &mut a,
        "inner-archive",
        "collection_member",
        "retained inner archive bytes",
    );
    let leaf = file(
        &mut a,
        "leaf",
        "collection_member",
        "nestedexchangeleaf retained research",
    );
    let twin = file(
        &mut a,
        "same-bytes",
        "collection_member",
        "nestedexchangeleaf retained research",
    );
    let side = file(
        &mut a,
        "side-archive",
        "collection_member",
        "retained opaque sibling archive",
    );
    let excluded = file(
        &mut a,
        "excluded",
        "collection_member",
        "unrelated source contents",
    );
    let hidden = json!({"user_id":"owner","workspace_id":"workspace","project_id":"other"});
    let hidden_parent = collection(
        &mut a,
        "hidden-parent",
        &hidden,
        None,
        vec![entry("inner.zip", &inner)],
        None,
    );
    let outer = collection(
        &mut a,
        "outer-view",
        &scope(),
        Some(&compressed),
        vec![
            entry("packages/inner.zip", &inner),
            entry("packages/side.zip", &side),
            entry("same-bytes.txt", &twin),
        ],
        None,
    );
    let nested = collection(
        &mut a,
        "inner-view",
        &scope(),
        Some(&inner),
        vec![entry("src/result.rs", &leaf)],
        None,
    );
    let side_view = collection(
        &mut a,
        "side-view",
        &scope(),
        Some(&side),
        vec![entry("excluded.txt", &excluded)],
        None,
    );
    let other_original = file(&mut a, "other-archive", "material", "another outer archive");
    let other_parent = collection(
        &mut a,
        "other-parent",
        &scope(),
        Some(&other_original),
        vec![
            entry("inner.zip", &inner),
            entry("unrelated.txt", &excluded),
        ],
        None,
    );
    let bundle = export(&mut a, &nested["ref"], &root.join("nested.tar"));
    assert_eq!(bundle["version_count"],7,"selected expansion, its members, one outer expansion and its complete captured contents/source");
    assert_eq!(
        bundle["blob_count"], 6,
        "equal bytes remain shared across distinct captured identities"
    );
    let mut archive = tar::Archive::new(fs::File::open(root.join("nested.tar")).unwrap());
    let mut bytes = Vec::new();
    archive
        .entries()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    let manifest: Value = serde_json::from_slice(&bytes).unwrap();
    let versions = manifest["versions"].as_array().unwrap();
    for expected in [&nested, &inner, &leaf, &outer, &compressed, &side, &twin] {
        assert!(versions
            .iter()
            .any(|version| version["ref"] == expected["ref"]));
    }
    for absent in [
        &hidden_parent,
        &other_parent,
        &other_original,
        &side_view,
        &excluded,
    ] {
        assert!(!versions
            .iter()
            .any(|version| version["ref"] == absent["ref"]));
    }
    let receipt = import(&mut b, "receive-nested", &bundle);
    assert_eq!(receipt["imported_count"], 7);
    assert_eq!(
        read(&mut b, &scope(), &compressed["ref"])["text"],
        "retained outer archive bytes"
    );
    assert_eq!(
        read(&mut b, &scope(), &inner["ref"])["object"]["kind"],
        "collection_member"
    );
    assert_eq!(
        read(&mut b, &scope(), &leaf["ref"])["text"],
        "nestedexchangeleaf retained research"
    );
    assert!(find(&mut b, &scope(), false)["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["object"]["ref"] == leaf["ref"]));

    let target = json!({"user_id":"recipient","workspace_id":"workspace","project_id":"copy"});
    let request: TransferRequest=serde_json::from_value(json!({"command_id":"copy-nested","peer_id":"source",
        "repository_origin":"a","source_scope":scope(),"target_scope":target,"ref":nested["ref"],"mode":"copy"})).unwrap();
    let copied = b
        .receive_version(
            &request,
            bundle["destination"].as_str().unwrap(),
            bundle["bundle_sha256"].as_str().unwrap(),
        )
        .unwrap();
    assert_eq!(copied["copied_count"], 7);
    let copied_inner = copied["metadata"]["archive_ref"].clone();
    assert_ne!(copied_inner, inner["ref"]);
    let captured = read(&mut b, &target, &copied_inner);
    assert_eq!(captured["text"], "retained inner archive bytes");
    assert_eq!(captured["object"]["kind"], "collection_member");
    let copied_outer = captured["object"]["collection_location"]["collection_ref"].clone();
    assert!(!copied_outer.is_null());
    let enclosing = read(&mut b, &target, &copied_outer);
    assert_eq!(enclosing["object"]["scope"], target);
    let outer_body: Value = serde_json::from_str(enclosing["text"].as_str().unwrap()).unwrap();
    for item in outer_body["entries"].as_array().unwrap() {
        assert_eq!(item["scope"], target);
        assert_eq!(item["ref"]["origin"], "b");
        assert_eq!(
            read(&mut b, &target, &item["ref"])["object"]["kind"],
            "collection_member"
        );
    }
    let copied_original = enclosing["object"]["metadata"]["archive_ref"].clone();
    assert_eq!(
        read(&mut b, &target, &copied_original)["text"],
        "retained outer archive bytes"
    );
    let related = run(
        &mut b,
        json!({"op":"related","scope":target,"ref":copied_outer,"predicate":"contains"}),
    );
    assert!(related["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|edge| edge["target"] == copied_inner && edge["conditions"]["retained"] == true));
    let copied_body: Value = serde_json::from_str(
        read(&mut b, &target, &copied["ref"])["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let copied_leaf = copied_body["entries"][0]["ref"].clone();
    assert_eq!(
        read(&mut b, &target, &copied_leaf)["text"],
        "nestedexchangeleaf retained research"
    );
    assert!(find(&mut b, &target, false)["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["object"]["ref"] == copied_leaf));
    // Re-export proves the copied enclosing manifests refer to their local
    // captured members, rather than accidentally retaining source-scope refs.
    let forwarded = run(
        &mut b,
        json!({"op":"export_bundle","scope":target,"refs":[copied["ref"]],"destination":root.join("forwarded.tar")}),
    );
    assert_eq!(forwarded["version_count"], 7);
    fs::remove_file(root.join("nested.tar")).unwrap();
    assert_eq!(
        b.receive_version(
            &request,
            bundle["destination"].as_str().unwrap(),
            bundle["bundle_sha256"].as_str().unwrap()
        )
        .unwrap(),
        copied
    );
    assert_eq!(import(&mut b, "receive-nested", &bundle), receipt);

    // The other valid path is removed before the outer original advances. A
    // hidden project is never used as an alternative enclosing source.
    collection(
        &mut a,
        "other-parent",
        &scope(),
        Some(&other_original),
        vec![],
        Some(&other_parent),
    );
    let newer = run(
        &mut a,
        json!({"op":"publish","command_id":"outer-new","object_id":"outer-archive",
        "expected_version":compressed["ref"]["version_id"],"scope":scope(),"kind":"material",
        "title":"outer-archive","media_type":"text/plain","text":"replaced outer archive"}),
    );
    let newer_view = collection(
        &mut a,
        "outer-new-view",
        &scope(),
        Some(&newer),
        vec![],
        None,
    );
    assert!(find(&mut a, &scope(), false)["items"]
        .as_array()
        .unwrap()
        .is_empty());
    let new_bundle = export(&mut a, &newer_view["ref"], &root.join("newer.tar"));
    import(&mut b, "receive-newer", &new_bundle);
    assert!(find(&mut b, &scope(), false)["items"]
        .as_array()
        .unwrap()
        .is_empty());
    let historical = export(&mut a, &nested["ref"], &root.join("historical.tar"));
    assert_eq!(historical["version_count"], 7);
    let history_receipt = import(&mut b, "receive-historical", &historical);
    assert_eq!(history_receipt["imported_count"], 0);
    assert!(find(&mut b, &scope(), false)["items"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(find(&mut b, &scope(), true)["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["object"]["ref"] == leaf["ref"]));
    // Copies are explicit independent snapshots in the target scope.
    assert!(find(&mut b, &target, false)["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["object"]["ref"] == copied_leaf));

    let orphan = file(
        &mut a,
        "orphan-inner",
        "collection_member",
        "orphan archive bytes",
    );
    collection(
        &mut a,
        "private-only-parent",
        &hidden,
        None,
        vec![entry("orphan.zip", &orphan)],
        None,
    );
    let orphan_view = collection(
        &mut a,
        "orphan-view",
        &scope(),
        Some(&orphan),
        vec![entry("result.rs", &leaf)],
        None,
    );
    assert!(a
        .execute(
            serde_json::from_value::<Request>(json!({"op":"export_bundle","scope":scope(),
        "refs":[orphan_view["ref"]],"destination":root.join("orphan.tar")}))
            .unwrap()
        )
        .is_err());
}
