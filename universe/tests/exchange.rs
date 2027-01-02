use aros_universe::{Error, PublishRequest, Request, Store, TransferRequest};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};

#[path = "support/nested_exchange.rs"]
mod nested_exchange;

#[test]
fn nested_archive_closure_preserves_sources_copy_and_history() {
    let root = tempfile::tempdir().unwrap();
    nested_exchange::exercise(root.path(), |path, origin| {
        Store::open(path, Some(origin)).unwrap()
    });
}

fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"workspace"})
}
fn execute(store: &mut Store, value: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(value).unwrap())
}
fn publish(store: &mut Store, id: &str, text: &str) -> Value {
    execute(store,json!({"op":"publish","command_id":id,"scope":scope(),"kind":"material","object_id":id,"title":id,"text":text,"sources":[{"uri":"https://source.invalid/paper","source_version":"pinned"}],"metadata":{"license":"fixture"}})).unwrap()
}
fn export(store: &mut Store, refs: Vec<Value>, path: &Path) -> Value {
    execute(
        store,
        json!({"op":"export_bundle","refs":refs,"scope":scope(),"destination":path}),
    )
    .unwrap()
}
fn import(store: &mut Store, command: &str, receipt: &Value) -> aros_universe::Result<Value> {
    execute(
        store,
        json!({"op":"import_bundle","command_id":command,"scope":scope(),"source_path":receipt["destination"],"bundle_sha256":receipt["bundle_sha256"]}),
    )
}
fn find(store: &mut Store, query: &str) -> Value {
    execute(store, json!({"op":"find","scope":scope(),"query":query})).unwrap()
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn collection_file(path: &str, member: &Value) -> Value {
    json!({"path":path,"kind":"file","mode":0o640,"ref":member["ref"],
        "scope":member["scope"],"sha256":member["sha256"],
        "size_bytes":member["size_bytes"],"media_type":member["media_type"]})
}

fn collection(store: &mut Store, id: &str, owner: Value, files: Vec<Value>) -> Value {
    let body = json!({"schema_version":1,"kind":"material_collection","title":id,
        "scope":owner,"entries":files});
    execute(
        store,
        json!({"op":"publish","command_id":id,"object_id":id,
        "scope":owner,"kind":"material","title":format!("{id}.collection.json"),
        "media_type":"application/json","text":body.to_string(),
        "metadata":{"collection":{"schema_version":1}}}),
    )
    .unwrap()
}

#[test]
fn collection_roundtrip_keeps_fixed_members_without_following_json_or_live_files() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let path = temp.path().join("active.txt");
    fs::write(&path, "original captured member").unwrap();
    let member = execute(
        &mut a,
        json!({"op":"publish","command_id":"member-one",
        "object_id":"member","scope":scope(),"kind":"collection_member",
        "title":"member","source_path":path,"media_type":"text/plain"}),
    )
    .unwrap();
    let unrelated = publish(&mut a, "unrelated", "must not export this material");
    let nested_body = json!({"schema_version":1,"kind":"material_collection","scope":scope(),
        "entries":[{"kind":"file","ref":unrelated["ref"]},
                   {"kind":"file","ref":{"origin":"a","object_id":"cycle","version_id":"self"}}]});
    let nested = execute(
        &mut a,
        json!({"op":"publish","command_id":"nested-json",
        "scope":scope(),"kind":"collection_member","title":"nested.collection.json",
        "media_type":"application/json","text":nested_body.to_string()}),
    )
    .unwrap();
    let root = collection(
        &mut a,
        "directory",
        scope(),
        vec![
            json!({"path":"sub","kind":"directory","mode":0o750}),
            collection_file("sub/original.txt", &member),
            collection_file("same-content.txt", &member),
            collection_file("nested.collection.json", &nested),
            json!({"path":"link","kind":"symlink","mode":0o777,"target":"/never-follow-this"}),
        ],
    );
    fs::write(&path, "changed active file").unwrap();
    let later = execute(
        &mut a,
        json!({"op":"publish","command_id":"member-two",
        "object_id":"member","expected_version":member["ref"]["version_id"],
        "scope":scope(),"kind":"collection_member","title":"member",
        "source_path":path,"media_type":"text/plain"}),
    )
    .unwrap();
    let bundle = export(
        &mut a,
        vec![root["ref"].clone(), member["ref"].clone()],
        &temp.path().join("collection.tar"),
    );
    assert_eq!(bundle["version_count"], 3);
    assert_eq!(bundle["blob_count"], 3);
    assert_eq!(
        import(&mut b, "receive-directory", &bundle).unwrap()["imported_count"],
        3
    );
    let read = execute(
        &mut b,
        json!({"op":"read","ref":root["ref"],"scope":scope()}),
    )
    .unwrap();
    let manifest: Value = serde_json::from_str(read["text"].as_str().unwrap()).unwrap();
    for entry in manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "file")
    {
        let retained = execute(
            &mut b,
            json!({"op":"read","ref":entry["ref"],"scope":entry["scope"]}),
        )
        .unwrap();
        assert_eq!(retained["object"]["sha256"], entry["sha256"]);
        assert_eq!(retained["object"]["size_bytes"], entry["size_bytes"]);
        if entry["ref"] == member["ref"] {
            assert_eq!(retained["text"], "original captured member");
        } else {
            assert_eq!(retained["text"], nested_body.to_string());
        }
    }
    for excluded in [&unrelated, &later] {
        assert!(matches!(
            execute(
                &mut b,
                json!({"op":"read","ref":excluded["ref"],"scope":scope()})
            ),
            Err(Error::NotFound)
        ));
    }
    // An arbitrary JSON material has no collection marker and remains one object.
    let ordinary = execute(
        &mut a,
        json!({"op":"publish","command_id":"ordinary-json",
        "scope":scope(),"kind":"material","title":"ordinary","media_type":"application/json",
        "text":nested_body.to_string()}),
    )
    .unwrap();
    assert_eq!(
        export(
            &mut a,
            vec![ordinary["ref"].clone()],
            &temp.path().join("ordinary.tar")
        )["version_count"],
        1
    );
}

#[test]
fn partial_collection_retains_failed_paths_across_index_and_exchange() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let member = execute(&mut a, json!({"op":"publish","command_id":"captured",
        "scope":scope(),"kind":"collection_member","title":"Retained collection member",
        "text":"capturedneedle","media_type":"text/plain"})).unwrap();
    let unavailable = json!({"kind":"file","path":"src/damagedentry.rs",
        "error":{"code":"archive_read_failed","message":"unreadable archive member","retryable":false}});
    let root = collection(&mut a, "partial", scope(), vec![
        collection_file("src/retained.rs", &member), unavailable.clone()]);
    let bundle = export(&mut a, vec![root["ref"].clone()], &temp.path().join("partial.tar"));
    assert_eq!(bundle["version_count"], 2, "no fabricated member for the failed capture");
    assert_eq!(import(&mut b, "receive-partial", &bundle).unwrap()["imported_count"], 2);
    for store in [&mut a, &mut b] {
        let read = execute(store, json!({"op":"read","scope":scope(),"ref":root["ref"]})).unwrap();
        let body: Value = serde_json::from_str(read["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["entries"][1], unavailable);
        let members = execute(store, json!({"op":"collection_members","scope":scope(),"ref":root["ref"]})).unwrap();
        assert_eq!(members["items"], json!([{"path":"src/retained.rs","ref":member["ref"]}]));
        assert!(members["next_cursor"].is_null());
        let retained = execute(store, json!({"op":"discover","scope":scope(),"query":"capturedneedle"})).unwrap();
        assert_eq!(retained["items"][0]["object"]["ref"], member["ref"]);
        let paths = execute(store, json!({"op":"discover","scope":scope(),"query":"damagedentry"})).unwrap();
        assert_eq!(paths["items"][0]["object"]["ref"], root["ref"]);
    }
    let target = json!({"user_id":"recipient","workspace_id":"workspace"});
    let copied = receive(&mut b, &transfer("copy-partial", "copy", &root["ref"], target.clone()), &bundle).unwrap();
    assert_eq!(copied["copied_count"], 2);
    let read = execute(&mut b, json!({"op":"read","scope":target,"ref":copied["ref"]})).unwrap();
    let body: Value = serde_json::from_str(read["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["entries"][1], unavailable);
    let copied_members = execute(&mut b, json!({"op":"collection_members","scope":target,"ref":copied["ref"]})).unwrap();
    assert_eq!(copied_members["items"].as_array().unwrap().len(), 1);
    assert_ne!(copied_members["items"][0]["ref"], member["ref"]);

    // A present reference still declares a captured member. Missing capture
    // fields and malformed refs must not silently become an unavailable entry.
    let mut missing_capture = unavailable.clone();
    missing_capture["ref"] = member["ref"].clone();
    let invalid = collection(&mut a, "missing-capture", scope(), vec![missing_capture]);
    assert!(execute(&mut a, json!({"op":"export_bundle","scope":scope(),"refs":[invalid["ref"]],
        "destination":temp.path().join("invalid.tar")})).is_err());
    let mut malformed = unavailable;
    malformed["ref"] = Value::Null;
    let text = json!({"schema_version":1,"kind":"material_collection","scope":scope(),"entries":[malformed]}).to_string();
    assert!(execute(&mut a, json!({"op":"publish","command_id":"bad-reference","scope":scope(),
        "kind":"material","title":"invalid reference","media_type":"application/json","text":text,
        "metadata":{"collection":{"schema_version":1}}})).is_err());
}

#[test]
fn archive_collection_exchange_preserves_current_sources_and_copy_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let mut archives: Vec<Value> = Vec::new();
    let mut roots = Vec::new();
    for index in 0..2 {
        let mut capture = json!({"op":"publish","command_id":format!("archive-{index}"),"object_id":"package-archive",
            "scope":scope(),"kind":"material","title":"package.zip","media_type":"application/zip",
            "text":format!("retained archive bytes {index}")});
        if index == 1 { capture["expected_version"] = archives[0]["ref"]["version_id"].clone(); }
        let original: Value = execute(&mut a, capture).unwrap();
        let member = execute(&mut a, json!({"op":"publish","command_id":format!("file-{index}"),"scope":scope(),
            "kind":"collection_member","title":"Retained collection member","media_type":"text/plain",
            "text":if index == 0 { "removedneedle" } else { "currentneedle" }})).unwrap();
        let body = json!({"schema_version":1,"kind":"material_collection","scope":scope(),
            "entries":[collection_file(&format!("src/version{index}.rs"), &member)]});
        let root = execute(&mut a, json!({"op":"publish","command_id":format!("expansion-{index}"),
            "scope":scope(),"kind":"material","title":"Archive expansion","media_type":"application/json","text":body.to_string(),
            "metadata":{"collection":{"schema_version":1},"archive_ref":original["ref"]},
            "relations":[{"predicate":"derived_from","target":original["ref"],"conditions":{"format":"zip"}}]})).unwrap();
        archives.push(original);
        roots.push(root);
    }
    let newer = export(&mut a, vec![roots[1]["ref"].clone()], &temp.path().join("newer.tar"));
    assert_eq!(newer["version_count"], 3, "manifest, exact compressed original, and retained member");
    let received = import(&mut b, "receive-new", &newer).unwrap();
    assert_eq!(received["imported_count"], 3);
    assert!(received["refs"].as_array().unwrap().contains(&archives[1]["ref"]));
    let older = export(&mut a, vec![roots[0]["ref"].clone()], &temp.path().join("older.tar"));
    assert_eq!(import(&mut b, "receive-old-late", &older).unwrap()["imported_count"], 3);
    let current = execute(&mut b, json!({"op":"discover","scope":scope(),"query":"currentneedle"})).unwrap();
    assert_eq!(current["items"].as_array().unwrap().len(), 1);
    let removed = execute(&mut b, json!({"op":"discover","scope":scope(),"query":"removedneedle"})).unwrap();
    assert!(removed["items"].as_array().unwrap().is_empty());
    let historical = execute(&mut b, json!({"op":"discover","scope":scope(),"query":"removedneedle","include_history":true})).unwrap();
    assert_eq!(historical["items"].as_array().unwrap().len(), 1);
    let previous = execute(&mut b, json!({"op":"collection_members","scope":scope(),"ref":roots[1]["ref"],"previous_version":true})).unwrap();
    assert_eq!(previous["ref"], roots[0]["ref"]);

    let target = json!({"user_id":"recipient","workspace_id":"copy-space"});
    let copied = receive(&mut b, &transfer("copy-archive", "copy", &roots[1]["ref"], target.clone()), &newer).unwrap();
    assert_eq!(copied["copied_count"], 3);
    let archive_ref = copied["metadata"]["archive_ref"].clone();
    assert_ne!(archive_ref, archives[1]["ref"]);
    assert_eq!(archive_ref["origin"], "b");
    let original = execute(&mut b, json!({"op":"read","scope":target,"ref":archive_ref})).unwrap();
    assert_eq!(original["text"], "retained archive bytes 1");
    let related = execute(&mut b, json!({"op":"related","scope":target,"ref":copied["ref"],"predicate":"derived_from"})).unwrap();
    assert!(related["items"].as_array().unwrap().iter().any(|edge|
        edge["target"] == archive_ref && edge["conditions"]["format"] == "zip"));
    let found = execute(&mut b, json!({"op":"discover","scope":target,"query":"currentneedle"})).unwrap();
    assert_eq!(found["items"].as_array().unwrap().len(), 1);
    assert_eq!(found["items"][0]["object"]["collection_location"]["collection_ref"], copied["ref"]);
    let forwarded = execute(&mut b, json!({"op":"export_bundle","scope":target,"refs":[copied["ref"]],
        "destination":temp.path().join("copy.tar")})).unwrap();
    assert_eq!(forwarded["version_count"], 3);

    let mut data = entries(Path::new(newer["destination"].as_str().unwrap()));
    let mut manifest: Value = serde_json::from_slice(&data[0].1).unwrap();
    manifest["versions"].as_array_mut().unwrap().retain(|version| version["ref"] != archives[1]["ref"]);
    data[0].1 = serde_json::to_vec(&manifest).unwrap();
    data.retain(|(path, _)| path != &format!("blobs/{}", archives[1]["sha256"].as_str().unwrap()));
    let incomplete = archive(&temp.path().join("incomplete-archive.tar"), &data, false);
    let mut c = Store::open(temp.path().join("c"), Some("c")).unwrap();
    assert!(matches!(import(&mut c, "missing-source", &incomplete), Err(Error::Integrity(_))));
}

#[test]
fn collection_export_rejects_missing_mismatched_and_invisible_members() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Store::open(temp.path().join("source"), Some("source")).unwrap();
    let project = json!({"user_id":"owner","workspace_id":"workspace","project_id":"p"});
    let other = json!({"user_id":"owner","workspace_id":"workspace","project_id":"other"});
    let member = execute(
        &mut store,
        json!({"op":"publish","command_id":"member",
        "scope":project,"kind":"collection_member","title":"member","text":"exact bytes"}),
    )
    .unwrap();
    let hidden = execute(
        &mut store,
        json!({"op":"publish","command_id":"hidden",
        "scope":other,"kind":"collection_member","title":"hidden","text":"other project"}),
    )
    .unwrap();
    for case in [
        "missing",
        "scope",
        "digest",
        "media",
        "size",
        "invisible",
        "not-member",
    ] {
        let mut entry = collection_file(
            "file.txt",
            if case == "invisible" {
                &hidden
            } else {
                &member
            },
        );
        match case {
            "missing" => entry["ref"]["version_id"] = json!("unavailable"),
            "scope" => entry["scope"] = scope(),
            "digest" => entry["sha256"] = json!("0".repeat(64)),
            "media" => entry["media_type"] = json!("image/png"),
            "size" => entry["size_bytes"] = json!(999),
            "not-member" => {
                let unrelated = publish(&mut store, "not-member", "ordinary object");
                entry = collection_file("file.txt", &unrelated);
            }
            _ => (),
        }
        let root = collection(
            &mut store,
            &format!("root-{case}"),
            project.clone(),
            vec![entry],
        );
        let destination = temp.path().join(format!("{case}.tar"));
        let result = execute(
            &mut store,
            json!({"op":"export_bundle","scope":project,
            "refs":[root["ref"]],"destination":destination}),
        );
        assert!(result.is_err(), "{case}");
        assert!(
            !destination.exists(),
            "{case} must not leave an apparently complete bundle"
        );
    }
}

#[test]
fn collection_import_rejects_a_bundle_that_omits_a_declared_member() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let member = execute(
        &mut a,
        json!({"op":"publish","command_id":"member",
        "scope":scope(),"kind":"collection_member","title":"member","text":"retained bytes"}),
    )
    .unwrap();
    let root = collection(
        &mut a,
        "collection",
        scope(),
        vec![collection_file("member.txt", &member)],
    );
    let complete = export(
        &mut a,
        vec![root["ref"].clone()],
        &temp.path().join("complete.tar"),
    );
    let mut data = entries(Path::new(complete["destination"].as_str().unwrap()));
    let mut manifest: Value = serde_json::from_slice(&data[0].1).unwrap();
    manifest["versions"]
        .as_array_mut()
        .unwrap()
        .retain(|version| version["ref"] == root["ref"]);
    data[0].1 = serde_json::to_vec(&manifest).unwrap();
    data.retain(|(path, _)| path != &format!("blobs/{}", member["sha256"].as_str().unwrap()));
    let incomplete = archive(&temp.path().join("incomplete.tar"), &data, false);
    assert!(matches!(
        import(&mut b, "missing-member", &incomplete),
        Err(Error::Integrity(_))
    ));
    assert_eq!(find(&mut b, "")["items"], json!([]));
}

fn transfer(command: &str, mode: &str, reference: &Value, target: Value) -> TransferRequest {
    serde_json::from_value(json!({"command_id":command,"peer_id":"selected-peer",
        "repository_origin":"a","source_scope":scope(),"target_scope":target,
        "ref":reference,"mode":mode}))
    .unwrap()
}

fn receive(
    store: &mut Store,
    request: &TransferRequest,
    bundle: &Value,
) -> aros_universe::Result<Value> {
    store.receive_version(
        request,
        bundle["destination"].as_str().unwrap(),
        bundle["bundle_sha256"].as_str().unwrap(),
    )
}

#[test]
fn peer_collection_import_and_copy_keep_fixed_members_and_retry_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let target = json!({"user_id":"recipient","workspace_id":"other-workspace","project_id":"p"});
    let member = execute(
        &mut a,
        json!({"op":"publish","command_id":"member",
        "object_id":"member","scope":scope(),"kind":"collection_member",
        "title":"pinned member","text":"retained original"}),
    )
    .unwrap();
    let link = json!({"path":"shortcut","kind":"symlink","mode":0o777,"target":"sub/member.txt"});
    let directory = json!({"path":"sub","kind":"directory","mode":0o750});
    let root = collection(
        &mut a,
        "collection",
        scope(),
        vec![
            directory.clone(),
            collection_file("sub/member.txt", &member),
            collection_file("again.txt", &member),
            link.clone(),
        ],
    );
    execute(
        &mut a,
        json!({"op":"publish","command_id":"member-new",
        "object_id":"member","expected_version":member["ref"]["version_id"],
        "scope":scope(),"kind":"collection_member","title":"updated member",
        "text":"later version must not be copied"}),
    )
    .unwrap();
    let bundle = export(
        &mut a,
        vec![root["ref"].clone()],
        &temp.path().join("collection.tar"),
    );

    let imported = receive(
        &mut b,
        &transfer("import", "import", &root["ref"], scope()),
        &bundle,
    )
    .unwrap();
    assert_eq!(imported["imported_count"], 2);
    assert_eq!(
        execute(
            &mut b,
            json!({"op":"read","ref":member["ref"],"scope":scope()})
        )
        .unwrap()["text"],
        "retained original"
    );

    let request = transfer("copy", "copy", &root["ref"], target.clone());
    let copied = receive(&mut b, &request, &bundle).unwrap();
    assert_eq!(copied["copied_count"], 2);
    assert_eq!(copied["ref"]["origin"], "b");
    assert_ne!(copied["ref"], root["ref"]);
    assert_eq!(copied["scope"], target);
    assert_eq!(copied["revision"], 1);
    assert_eq!(copied["metadata"], root["metadata"]);
    let provenance = copied["sources"].as_array().unwrap().last().unwrap();
    assert_eq!(provenance["ref"], root["ref"]);
    assert_eq!(provenance["sha256"], root["sha256"]);
    assert_eq!(provenance["scope"], scope());
    let read = execute(
        &mut b,
        json!({"op":"read","ref":copied["ref"],"scope":target}),
    )
    .unwrap();
    let body: Value = serde_json::from_str(read["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["scope"], target);
    assert_eq!(body["entries"][0], directory);
    assert_eq!(body["entries"][3], link);
    assert_eq!(body["entries"][1]["ref"], body["entries"][2]["ref"]);
    let file = &body["entries"][1];
    let mut expected = collection_file("sub/member.txt", &member);
    expected["ref"] = file["ref"].clone();
    expected["scope"] = target.clone();
    assert_eq!(*file, expected);
    assert_eq!(file["ref"]["origin"], "b");
    assert_ne!(file["ref"], member["ref"]);
    let retained = execute(
        &mut b,
        json!({"op":"read","ref":file["ref"],"scope":file["scope"]}),
    )
    .unwrap();
    assert_eq!(retained["text"], "retained original");
    assert_eq!(
        retained["object"]["sources"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["ref"],
        member["ref"]
    );
    for (copied_ref, source_ref) in [
        (&copied["ref"], &root["ref"]),
        (&file["ref"], &member["ref"]),
    ] {
        let related = execute(
            &mut b,
            json!({"op":"related","ref":copied_ref,"scope":target}),
        )
        .unwrap();
        assert!(related["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["predicate"] == "derived_from" && edge["target"] == *source_ref));
    }
    assert!(matches!(
        execute(
            &mut b,
            json!({"op":"read","ref":member["ref"],"scope":target})
        ),
        Err(Error::NotFound)
    ));
    assert_eq!(
        execute(&mut b, json!({"op":"find","scope":target})).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // The copied collection is independently exchangeable under its new owner.
    let forwarded = execute(
        &mut b,
        json!({"op":"export_bundle","scope":target,
        "refs":[copied["ref"]],"destination":temp.path().join("forwarded.tar")}),
    )
    .unwrap();
    let mut c = Store::open(temp.path().join("c"), Some("c")).unwrap();
    assert_eq!(
        execute(
            &mut c,
            json!({"op":"import_bundle","command_id":"forward",
        "scope":target,"source_path":forwarded["destination"],
        "bundle_sha256":forwarded["bundle_sha256"]})
        )
        .unwrap()["imported_count"],
        2
    );
    assert_eq!(
        execute(
            &mut c,
            json!({"op":"read","ref":file["ref"],"scope":target})
        )
        .unwrap()["text"],
        "retained original"
    );

    fs::remove_file(bundle["destination"].as_str().unwrap()).unwrap();
    drop(b);
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let replayed = receive(&mut b, &request, &bundle).unwrap();
    assert_eq!(replayed["copied_count"], 2);
    assert_eq!(replayed, copied);
    assert_eq!(
        receive(
            &mut b,
            &transfer("import", "import", &root["ref"], scope()),
            &bundle
        )
        .unwrap(),
        imported
    );
    assert_eq!(
        execute(&mut b, json!({"op":"find","scope":target})).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let changed = transfer("copy", "copy", &root["ref"], scope());
    assert!(matches!(
        receive(&mut b, &changed, &bundle),
        Err(Error::Conflict(_))
    ));
}

#[test]
fn peer_transfers_reject_extras_wrong_selection_and_illegal_scopes() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let member = execute(
        &mut a,
        json!({"op":"publish","command_id":"member",
        "scope":scope(),"kind":"collection_member","title":"member","text":"member"}),
    )
    .unwrap();
    let root = collection(
        &mut a,
        "collection",
        scope(),
        vec![collection_file("member", &member)],
    );
    let unrelated = publish(&mut a, "unrelated", "unselected material");
    let extra = export(
        &mut a,
        vec![root["ref"].clone(), unrelated["ref"].clone()],
        &temp.path().join("extra.tar"),
    );
    for mode in ["import", "copy"] {
        for (kind, reference) in [
            ("collection", &root["ref"]),
            ("ordinary", &unrelated["ref"]),
        ] {
            let request = transfer(&format!("{mode}-{kind}"), mode, reference, scope());
            assert!(matches!(
                receive(&mut b, &request, &extra),
                Err(Error::Integrity(_))
            ));
            assert!(b.transfer_receipt(&request).unwrap().is_none());
        }
    }
    let bundle = export(
        &mut a,
        vec![root["ref"].clone()],
        &temp.path().join("selected.tar"),
    );
    for mode in ["import", "copy"] {
        let mut wrong_repository =
            transfer(&format!("{mode}-repository"), mode, &root["ref"], scope());
        wrong_repository.repository_origin = "not-a".into();
        assert!(matches!(
            receive(&mut b, &wrong_repository, &bundle),
            Err(Error::Integrity(_))
        ));
        let wrong_selection = transfer(
            &format!("{mode}-selection"),
            mode,
            &unrelated["ref"],
            scope(),
        );
        assert!(matches!(
            receive(&mut b, &wrong_selection, &bundle),
            Err(Error::Integrity(_))
        ));
    }
    let other = json!({"user_id":"other","workspace_id":"workspace"});
    assert!(matches!(
        receive(
            &mut b,
            &transfer("wrong-owner", "import", &root["ref"], other.clone()),
            &bundle
        ),
        Err(Error::NotFound)
    ));
    let mut wrong_source = transfer("wrong-source", "copy", &root["ref"], scope());
    wrong_source.source_scope = serde_json::from_value(other).unwrap();
    assert!(matches!(
        receive(&mut b, &wrong_source, &bundle),
        Err(Error::NotFound)
    ));
    assert_eq!(find(&mut b, "")["items"], json!([]));

    // Ordinary objects still copy alone, with their bytes and metadata intact.
    let ordinary = export(
        &mut a,
        vec![unrelated["ref"].clone()],
        &temp.path().join("ordinary.tar"),
    );
    let copied = receive(
        &mut b,
        &transfer("ordinary", "copy", &unrelated["ref"], scope()),
        &ordinary,
    )
    .unwrap();
    assert_eq!(copied["sha256"], unrelated["sha256"]);
    assert_eq!(copied["metadata"], unrelated["metadata"]);
    assert_eq!(copied["sources"][0], unrelated["sources"][0]);
    assert_eq!(
        execute(
            &mut b,
            json!({"op":"read","ref":copied["ref"],"scope":scope()})
        )
        .unwrap()["text"],
        "unselected material"
    );
}

#[test]
fn peer_copy_of_empty_collection_rebinds_its_scope() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let directory = json!({"path":"empty","kind":"directory","mode":0o750});
    let root = collection(&mut a, "empty", scope(), vec![directory.clone()]);
    let bundle = export(
        &mut a,
        vec![root["ref"].clone()],
        &temp.path().join("empty.tar"),
    );
    let target = json!({"user_id":"other","workspace_id":"workspace"});
    let copied = receive(
        &mut b,
        &transfer("empty", "copy", &root["ref"], target.clone()),
        &bundle,
    )
    .unwrap();
    let read = execute(
        &mut b,
        json!({"op":"read","ref":copied["ref"],"scope":target}),
    )
    .unwrap();
    let body: Value = serde_json::from_str(read["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["scope"], target);
    assert_eq!(body["entries"], json!([directory]));
    assert_eq!(
        execute(
            &mut b,
            json!({"op":"export_bundle","scope":target,
        "refs":[copied["ref"]],"destination":temp.path().join("copy.tar")})
        )
        .unwrap()["version_count"],
        1
    );
}

#[test]
fn two_origins_roundtrip_exact_versions_relations_owners_and_idempotency() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("node-a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("node-b")).unwrap();
    let source = publish(&mut a, "same-id", "spectral original");
    let local = publish(&mut b, "same-id", "local material");
    let project = json!({"user_id":"owner","workspace_id":"workspace","project_id":"p"});
    let derived = execute(&mut a,json!({"op":"publish","command_id":"derived","scope":project,"kind":"representation","title":"parsed","text":"spectral extracted","relations":[{"predicate":"derived_from","target":source["ref"],"conditions":{"pages":[1,3]},"sources":[{"method":"fixture"}]}]})).unwrap();
    let receipt = export(
        &mut a,
        vec![derived["ref"].clone()],
        &temp.path().join("derived.tar"),
    );
    let accepted = import(&mut b, "accept", &receipt).unwrap();
    assert_eq!(accepted["imported_count"], 1);
    assert!(matches!(
        execute(
            &mut b,
            json!({"op":"read","ref":source["ref"],"scope":scope()})
        ),
        Err(Error::NotFound)
    ));
    let read = execute(
        &mut b,
        json!({"op":"read","ref":derived["ref"],"scope":scope()}),
    )
    .unwrap();
    assert_eq!(read["object"], derived);
    assert_eq!(read["text"], "spectral extracted");
    let related = execute(
        &mut b,
        json!({"op":"related","ref":derived["ref"],"scope":scope()}),
    )
    .unwrap();
    assert_eq!(related["items"][0]["target"], source["ref"]);
    assert_eq!(
        related["items"][0]["sources"],
        json!([{"method":"fixture"}])
    );
    let replay = import(&mut b, "another-command", &receipt).unwrap();
    assert_eq!(replay["imported_count"], 0);
    fs::remove_file(receipt["destination"].as_str().unwrap()).unwrap();
    assert_eq!(import(&mut b, "accept", &receipt).unwrap(), accepted);
    let bundle = export(
        &mut a,
        vec![source["ref"].clone()],
        &temp.path().join("source.tar"),
    );
    import(&mut b, "source", &bundle).unwrap();
    assert_eq!(
        find(&mut b, "spectral")["items"].as_array().unwrap().len(),
        2
    );
    let history = execute(
        &mut b,
        json!({"op":"history","object_id":"same-id","origin":"node-a","scope":scope()}),
    )
    .unwrap();
    assert_eq!(history["items"][0], source);
    assert_eq!(
        execute(
            &mut b,
            json!({"op":"history","object_id":"same-id","scope":scope()})
        )
        .unwrap()["items"][0],
        local
    );
    let reverse = export(
        &mut b,
        vec![
            source["ref"].clone(),
            derived["ref"].clone(),
            local["ref"].clone(),
        ],
        &temp.path().join("reverse.tar"),
    );
    let back = import(&mut a, "reverse", &reverse).unwrap();
    assert_eq!(back["existing_count"], 2);
    assert_eq!(back["imported_count"], 1);
    assert_eq!(
        execute(
            &mut a,
            json!({"op":"read","ref":local["ref"],"scope":scope()})
        )
        .unwrap()["object"],
        local
    );
    assert!(matches!(
        execute(
            &mut a,
            json!({"op":"import_bundle","command_id":"wrong-owner","scope":{"user_id":"other","workspace_id":"workspace"},"source_path":reverse["destination"],"bundle_sha256":reverse["bundle_sha256"]})
        ),
        Err(Error::NotFound)
    ));
}

#[test]
fn old_version_arriving_late_does_not_replace_latest_and_cursors_pin_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let old = publish(&mut a, "topic", "old material");
    let second = execute(&mut a,json!({"op":"publish","command_id":"second","scope":scope(),"kind":"material","object_id":"topic","expected_version":old["ref"]["version_id"],"title":"new","text":"latest material"})).unwrap();
    let other = publish(&mut a, "another", "other material");
    let first_bundle = export(
        &mut a,
        vec![second["ref"].clone(), other["ref"].clone()],
        &temp.path().join("new.tar"),
    );
    import(&mut b, "new", &first_bundle).unwrap();
    let page = execute(&mut b, json!({"op":"find","scope":scope(),"limit":1})).unwrap();
    let old_bundle = export(
        &mut a,
        vec![old["ref"].clone()],
        &temp.path().join("old.tar"),
    );
    import(&mut b, "old", &old_bundle).unwrap();
    assert!(find(&mut b, "old")["items"].as_array().unwrap().is_empty());
    assert_eq!(find(&mut b, "latest")["items"][0]["ref"], second["ref"]);
    let next = execute(
        &mut b,
        json!({"op":"find","scope":scope(),"limit":1,"cursor":page["next_cursor"]}),
    )
    .unwrap();
    assert_eq!(next["items"][0]["ref"], other["ref"]);
    let history = execute(
        &mut b,
        json!({"op":"history","origin":"a","object_id":"topic","scope":scope(),"limit":1}),
    )
    .unwrap();
    assert_eq!(history["items"][0]["ref"], second["ref"]);
    let third = execute(&mut a,json!({"op":"publish","command_id":"third","scope":scope(),"kind":"material","object_id":"topic","expected_version":second["ref"]["version_id"],"title":"third","text":"third"})).unwrap();
    let third_bundle = export(
        &mut a,
        vec![third["ref"].clone()],
        &temp.path().join("third.tar"),
    );
    import(&mut b, "third", &third_bundle).unwrap();
    let older = execute(&mut b,json!({"op":"history","origin":"a","object_id":"topic","scope":scope(),"cursor":history["next_cursor"]})).unwrap();
    assert_eq!(older["items"].as_array().unwrap().len(), 1);
    assert_eq!(older["items"][0]["ref"], old["ref"]);
}

fn entries(path: &Path) -> Vec<(String, Vec<u8>)> {
    tar::Archive::new(fs::File::open(path).unwrap())
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            (path, data)
        })
        .collect()
}
fn archive(path: &Path, entries: &[(String, Vec<u8>)], symlink: bool) -> Value {
    let mut builder = tar::Builder::new(fs::File::create(path).unwrap());
    for (name, data) in entries {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o600);
        if symlink && name != "manifest.json" {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name("/tmp/never-read").unwrap();
        }
        builder
            .append_data(&mut header, name, data.as_slice())
            .unwrap();
    }
    builder.finish().unwrap();
    drop(builder);
    json!({"destination":path,"bundle_sha256":digest(&fs::read(path).unwrap())})
}

#[test]
fn conflicting_versions_never_overwrite_and_batch_registration_is_atomic() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let original = publish(&mut a, "original", "original bytes");
    let first = export(
        &mut a,
        vec![original["ref"].clone()],
        &temp.path().join("first.tar"),
    );
    import(&mut b, "first", &first).unwrap();
    let fresh = publish(&mut a, "fresh", "new unrelated");
    let batch = export(
        &mut a,
        vec![fresh["ref"].clone(), original["ref"].clone()],
        &temp.path().join("batch.tar"),
    );
    let data = entries(Path::new(batch["destination"].as_str().unwrap()));
    for change in ["metadata", "owner", "revision", "bytes"] {
        let mut altered = data.clone();
        let mut manifest: Value = serde_json::from_slice(&altered[0].1).unwrap();
        match change {
            "metadata" => manifest["versions"][1]["metadata"] = json!({"changed":true}),
            "owner" => manifest["versions"][1]["scope"]["project_id"] = json!("other"),
            "revision" => manifest["versions"][1]["revision"] = json!(2),
            _ => {
                let hash = digest(b"altered bytes");
                let old_path = format!("blobs/{}", original["sha256"].as_str().unwrap());
                let blob = altered
                    .iter_mut()
                    .find(|(path, _)| path == &old_path)
                    .unwrap();
                *blob = (format!("blobs/{hash}"), b"altered bytes".to_vec());
                manifest["versions"][1]["sha256"] = json!(hash);
                manifest["versions"][1]["size_bytes"] = json!(13);
            }
        }
        altered[0].1 = serde_json::to_vec(&manifest).unwrap();
        let receipt = archive(&temp.path().join(format!("{change}.tar")), &altered, false);
        assert!(
            matches!(import(&mut b, change, &receipt), Err(Error::Conflict(_))),
            "{change}"
        );
        assert_eq!(find(&mut b, "")["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            execute(
                &mut b,
                json!({"op":"read","ref":original["ref"],"scope":scope()})
            )
            .unwrap()["object"],
            original
        );
    }
}

#[test]
fn tampered_missing_duplicate_special_and_unselected_archive_entries_fail() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let mut b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let original = publish(&mut a, "source", "original");
    let receipt = export(
        &mut a,
        vec![original["ref"].clone()],
        &temp.path().join("valid.tar"),
    );
    let data = entries(Path::new(receipt["destination"].as_str().unwrap()));
    let mut wrong_pin = receipt.clone();
    wrong_pin["bundle_sha256"] = json!("0".repeat(64));
    assert!(matches!(
        import(&mut b, "pin", &wrong_pin),
        Err(Error::Integrity(_))
    ));
    for case in [
        "tamper",
        "missing",
        "duplicate",
        "special",
        "unexpected",
        "truncated",
    ] {
        let mut changed = data.clone();
        match case {
            "tamper" => changed[1].1[0] ^= 1,
            "missing" => {
                changed.pop();
            }
            "duplicate" => changed.push(changed[1].clone()),
            "unexpected" => changed.push(("unselected.txt".into(), b"extra".to_vec())),
            _ => (),
        }
        let mut invalid = archive(
            &temp.path().join(format!("{case}.tar")),
            &changed,
            case == "special",
        );
        if case == "truncated" {
            let path = invalid["destination"].as_str().unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(600)
                .unwrap();
            invalid["bundle_sha256"] = json!(digest(&fs::read(path).unwrap()));
        }
        assert!(import(&mut b, case, &invalid).is_err(), "{case}");
        assert_eq!(find(&mut b, "")["items"], json!([]));
    }
    import(&mut b, "valid", &receipt).unwrap();
    let sha = original["sha256"].as_str().unwrap();
    let path = temp.path().join("b/content").join(&sha[..2]).join(sha);
    fs::write(&path, b"corrupt!").unwrap();
    assert!(matches!(
        import(&mut b, "corruption", &receipt),
        Err(Error::Integrity(_))
    ));
    assert_eq!(fs::read(path).unwrap(), b"corrupt!");
    fs::write(temp.path().join("existing.tar"), b"keep existing").unwrap();
    assert!(matches!(
        execute(
            &mut a,
            json!({"op":"export_bundle","refs":[original["ref"]],"scope":scope(),"destination":temp.path().join("existing.tar")})
        ),
        Err(Error::Conflict(_))
    ));
    assert_eq!(
        fs::read(temp.path().join("existing.tar")).unwrap(),
        b"keep existing"
    );
}

#[test]
fn large_files_transfer_before_catalog_lock_and_deduplicate_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let mut a = Store::open(temp.path().join("a"), Some("a")).unwrap();
    let b = Store::open(temp.path().join("b"), Some("b")).unwrap();
    let path = temp.path().join("dataset.bin");
    let block = vec![0xb7; 65_536];
    let mut file = fs::File::create(&path).unwrap();
    for _ in 0..129 {
        file.write_all(&block).unwrap();
    }
    drop(file);
    let original = execute(&mut a,json!({"op":"publish","command_id":"large","scope":scope(),"kind":"dataset","title":"large","source_path":path})).unwrap();
    let same = execute(&mut a,json!({"op":"publish","command_id":"same","scope":scope(),"kind":"material","title":"same","source_path":path})).unwrap();
    let receipt = export(
        &mut a,
        vec![original["ref"].clone(), same["ref"].clone()],
        &temp.path().join("large.tar"),
    );
    assert_eq!(receipt["blob_count"], 1);
    let lock = rusqlite::Connection::open(temp.path().join("b/universe.sqlite3")).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let worker = thread::spawn(move || {
        let mut b = b;
        import(&mut b, "large", &receipt)
    });
    let sha = original["sha256"].as_str().unwrap();
    let captured = temp.path().join("b/content").join(&sha[..2]).join(sha);
    let start = Instant::now();
    while !captured.exists() && start.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    let copied_without_lock = captured.exists();
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(worker.join().unwrap().unwrap()["imported_count"], 2);
    assert!(
        copied_without_lock,
        "file transfer waited for the catalog lock"
    );
    let mut b = Store::open(temp.path().join("b"), None).unwrap();
    let mut offset = 0;
    let mut hasher = Sha256::new();
    loop {
        let page = execute(&mut b,json!({"op":"read","scope":scope(),"ref":original["ref"],"offset":offset,"limit":65_537})).unwrap();
        hasher.update(
            STANDARD
                .decode(page["data_base64"].as_str().unwrap())
                .unwrap(),
        );
        match page["next_offset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(format!("{:x}", hasher.finalize()), sha);
}

#[test]
fn schema_two_migration_preserves_refs_projection_relations_and_command_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let connection = rusqlite::Connection::open(temp.path().join("universe.sqlite3")).unwrap();
    connection
        .execute_batch(include_str!("fixtures/schema_v2.sql"))
        .unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA user_version=2; INSERT INTO settings VALUES('origin','legacy');").unwrap();
    let sha = digest(b"legacy bytes");
    let content = temp.path().join("content").join(&sha[..2]);
    fs::create_dir_all(&content).unwrap();
    fs::create_dir(temp.path().join("staging")).unwrap();
    fs::write(content.join(&sha), b"legacy bytes").unwrap();
    connection
        .execute("INSERT INTO contents VALUES(?1,12)", [&sha])
        .unwrap();
    connection
        .execute(
            "INSERT INTO objects VALUES('object',?1,'material','version')",
            [scope().to_string()],
        )
        .unwrap();
    connection.execute("INSERT INTO versions VALUES(7,'version','object',1,?1,'legacy','text/plain','{}','[]',123,'complete',12,NULL)",[&sha]).unwrap();
    connection.execute_batch("INSERT INTO search(rowid,title,body) VALUES(7,'legacy','legacy bytes'); INSERT INTO relations VALUES('version',0,'cites','remote','target','target-version','{}','[]');").unwrap();
    let publication: PublishRequest = serde_json::from_value(json!({"command_id":"replay","scope":scope(),"kind":"material","title":"legacy","text":"legacy bytes"})).unwrap();
    let request_hash = digest(&serde_json::to_vec(&publication).unwrap());
    connection
        .execute(
            "INSERT INTO commands VALUES('replay',?1,?2)",
            rusqlite::params![request_hash, json!({"original_receipt":true}).to_string()],
        )
        .unwrap();
    drop(connection);
    let mut store = Store::open(temp.path(), Some("legacy")).unwrap();
    let reference = json!({"origin":"legacy","object_id":"object","version_id":"version"});
    assert_eq!(
        execute(
            &mut store,
            json!({"op":"read","scope":scope(),"ref":reference})
        )
        .unwrap()["text"],
        "legacy bytes"
    );
    assert_eq!(find(&mut store, "legacy")["items"][0]["ref"], reference);
    assert_eq!(
        store.publish(publication.clone()).unwrap(),
        json!({"original_receipt":true})
    );
    assert_eq!(
        execute(
            &mut store,
            json!({"op":"related","scope":scope(),"ref":reference})
        )
        .unwrap()["items"][0]["target"]["origin"],
        "remote"
    );
    let next = execute(&mut store,json!({"op":"publish","command_id":"next","scope":scope(),"kind":"material","title":"next","text":"next","object_id":"object","expected_version":"version"})).unwrap();
    assert_eq!(next["revision"], 2);
    drop(store);
    let mut reopened = Store::open(temp.path(), Some("legacy")).unwrap();
    assert_eq!(
        reopened.publish(publication).unwrap(),
        json!({"original_receipt":true})
    );
    assert_eq!(
        execute(
            &mut reopened,
            json!({"op":"read","scope":scope(),"ref":reference})
        )
        .unwrap()["text"],
        "legacy bytes"
    );
    let connection = rusqlite::Connection::open(temp.path().join("universe.sqlite3")).unwrap();
    assert_eq!(
        connection
            .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
            .unwrap(),
        10
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT seq FROM versions WHERE version_id='version'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        7
    );
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
        0
    );
}
