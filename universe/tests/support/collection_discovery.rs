use aros_universe::{Request, Store};
use serde_json::{json, Value};

fn execute(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}
fn scope() -> Value { json!({"user_id":"collection-reader","workspace_id":"workspace"}) }
fn project() -> Value { json!({"user_id":"collection-reader","workspace_id":"workspace","project_id":"research"}) }
fn search(store: &mut Store, category: Option<&str>, history: bool, cursor: Option<Value>, limit: u64) -> Value {
    execute(store, json!({"op":"discover","scope":project(),"query":"spectralneedle",
        "category":category,"include_history":history,"cursor":cursor,"limit":limit}))
}
fn entry(member: &Value, path: &str) -> Value {
    json!({"kind":"file","path":path,"ref":member["ref"],"scope":scope(),
        "sha256":member["sha256"],"size_bytes":member["size_bytes"],"media_type":member["media_type"],
        "technical_key":"secrethashmarker"})
}
fn collection(store: &mut Store, id: &str, kind: &str, owner: Value, entries: Value, previous: Option<&Value>) -> Value {
    let text = serde_json::to_string(&json!({"schema_version":1,"kind":"material_collection","scope":owner,
        "title":id,"entries":entries})).unwrap();
    let mut request = json!({"op":"publish","command_id":id,"scope":owner,"kind":"material",
        "title":id,"text":text,"media_type":"application/json",
        "metadata":{"material_type":kind,"collection":{"schema_version":1}}});
    if let Some(previous) = previous {
        request["object_id"] = previous["ref"]["object_id"].clone();
        request["expected_version"] = previous["ref"]["version_id"].clone();
    }
    execute(store, request)
}

pub struct State { pub first: Value, pub second: Value, pub parsed: Value, pub code: Value, pub data: Value, pub cut: Value }

pub fn exercise(store: &mut Store) -> State {
    let first = execute(store, json!({"op":"publish","command_id":"member-a","scope":scope(),
        "kind":"collection_member","title":"Retained collection member","text":"spectralneedle alpha","media_type":"text/plain"}));
    let second = execute(store, json!({"op":"publish","command_id":"member-b","scope":scope(),
        "kind":"collection_member","title":"Retained collection member","text":"spectralneedle beta0","media_type":"text/plain"}));
    assert!(search(store, None, false, None, 20)["items"].as_array().unwrap().is_empty());
    assert!(search(store, None, true, None, 20)["items"].as_array().unwrap().is_empty());
    let related = execute(store, json!({"op":"related","ref":first["ref"],"scope":scope()}));
    assert!(related["items"].as_array().unwrap().is_empty(), "exact member reads are independent of search eligibility");
    let changes = execute(store, json!({"op":"changes","scope":scope(),"after":0,"limit":20,"searchable_only":true}));
    assert_eq!(changes["items"].as_array().unwrap().len(), 2, "orphan candidates remain indexable until their manifest is published");
    let data = collection(store, "data", "data", scope(), json!([entry(&first,"tables/parameters.dat")]), None);
    let code = collection(store, "code", "code", scope(), json!([entry(&first,"src/optics.rs"),entry(&second,"src/波谱.py")]), None);
    let denied = store.execute(serde_json::from_value::<Request>(json!({"op":"collection_members",
        "ref":code["ref"],"scope":project(),"exact_scope":true})).unwrap());
    assert!(matches!(denied, Err(aros_universe::Error::NotFound)));
    let member_page = execute(store, json!({"op":"collection_members","ref":code["ref"],"scope":project(),"limit":1}));
    assert_eq!(member_page["items"][0]["ref"], first["ref"]);
    assert_eq!(member_page["items"][0]["path"], "src/optics.rs");
    let parsed = execute(store, json!({"op":"publish","command_id":"parsed-b","scope":scope(),
        "kind":"representation_part","title":"Parsed section","text":"spectralneedle beta0","media_type":"text/plain",
        "metadata":{"material_ref":second["ref"],"start":0,"end":19}}));
    // The manifest pins a version, even if this retained object's head advances.
    execute(store, json!({"op":"publish","command_id":"member-b-next","scope":scope(),
        "object_id":second["ref"]["object_id"],"expected_version":second["ref"]["version_id"],
        "kind":"collection_member","title":"Retained collection member","text":"laterneedle","media_type":"text/plain"}));
    let page = search(store, Some("code"), false, None, 1);
    assert_eq!(page["items"][0]["object"]["ref"], first["ref"]);
    assert_eq!(page["items"][0]["object"]["collection_location"]["path"], "src/optics.rs");
    assert_eq!(page["items"][0]["object"]["collection_location"]["collection_ref"], code["ref"]);
    assert_eq!(page["items"][0]["object"]["category"], "code");
    let both = search(store, None, false, None, 20);
    assert_eq!(both["items"].as_array().unwrap().len(), 2, "raw and parsed matches share their member identity");
    assert_eq!(both["items"][0]["object"]["collection_location_count"], 2);
    assert_eq!(both["items"][0]["object"]["title"], first["title"]);
    let other = search(store, Some("data"), false, None, 20);
    assert_eq!(other["items"][0]["object"]["collection_location"]["path"], "tables/parameters.dat");
    assert_eq!(other["items"].as_array().unwrap().len(), 1);
    let hidden = json!({"user_id":"collection-reader","workspace_id":"workspace","project_id":"hidden"});
    collection(store, "hidden-code", "code", hidden, json!([entry(&second,"private/secret.py")]), None);
    let new_code = collection(store, "code-empty", "code", scope(), json!([]), Some(&code));
    let continued = execute(store, json!({"op":"collection_members","ref":code["ref"],"scope":project(),"limit":1,
        "through":member_page["source_cut"],"cursor":member_page["next_cursor"]}));
    assert_eq!(continued["items"][0]["ref"], second["ref"]);
    assert!(continued["next_cursor"].is_null());
    let previous = execute(store, json!({"op":"collection_members","ref":new_code["ref"],"scope":project(),"previous_version":true}));
    assert_eq!(previous["ref"], code["ref"]);
    assert_eq!(previous["items"].as_array().unwrap().len(), 2);
    let initial = execute(store, json!({"op":"collection_members","ref":data["ref"],"scope":project(),"previous_version":true}));
    assert!(initial["ref"].is_null());
    assert!(initial["items"].as_array().unwrap().is_empty());
    assert_eq!(new_code["index_coverage"]["body"], "not_indexed");
    assert_eq!(new_code["index_coverage"]["reason"], "collection_paths_only");
    let tail = search(store, Some("code"), false, Some(page["next_cursor"].clone()), 1);
    assert_eq!(tail["source_cut"], page["source_cut"]);
    assert_eq!(tail["items"][0]["object"]["ref"], second["ref"]);
    assert_eq!(tail["items"][0]["object"]["collection_location"]["path"], "src/波谱.py");
    let state = State { first, second, parsed, code, data, cut:page["source_cut"].clone() };
    verify(store, &state);
    state
}

pub fn verify(store: &mut Store, state: &State) {
    assert!(search(store, Some("code"), false, None, 20)["items"].as_array().unwrap().is_empty());
    let current = search(store, None, false, None, 20);
    assert_eq!(current["items"].as_array().unwrap().len(), 1);
    assert_eq!(current["items"][0]["object"]["ref"], state.first["ref"]);
    assert_eq!(current["items"][0]["object"]["collection_location"]["collection_ref"], state.data["ref"]);
    let history = search(store, Some("code"), true, None, 20);
    assert_eq!(history["items"].as_array().unwrap().len(), 2);
    assert_eq!(history["items"][1]["object"]["collection_location"]["collection_ref"], state.code["ref"]);
    let refs = json!([state.second["ref"],state.parsed["ref"]]);
    let old = execute(store, json!({"op":"select","scope":project(),"refs":refs,"through":state.cut,"category":"code"}));
    assert_eq!(old["items"].as_array().unwrap().len(), 2);
    assert_eq!(old["items"][0]["collection_location"]["path"], "src/波谱.py");
    let new = execute(store, json!({"op":"select","scope":project(),"refs":refs,"category":"code"}));
    assert!(new["items"].as_array().unwrap().is_empty());
    let paths = execute(store, json!({"op":"discover","scope":project(),"query":"parameters","category":"data"}));
    assert_eq!(paths["items"][0]["object"]["ref"], state.data["ref"]);
    let noise = execute(store, json!({"op":"discover","scope":project(),"query":"secrethashmarker"}));
    assert!(noise["items"].as_array().unwrap().is_empty(), "manifest implementation metadata is not research text");
}


pub fn import_collection(store: &mut Store) {
    let root = tempfile::tempdir().unwrap();
    let mut source = Store::open(root.path(), Some("collection-import-source")).unwrap();
    let member = execute(&mut source, json!({"op":"publish","command_id":"import-member","scope":scope(),
        "kind":"collection_member","title":"Retained collection member","text":"importneedle","media_type":"text/plain"}));
    let original = collection(&mut source, "import-code", "code", scope(), json!([entry(&member,"src/import.rs")]), None);
    let selected = collection(&mut source, "import-code-empty", "code", scope(), json!([]), Some(&original));
    for (index, parent) in [&original, &selected].iter().enumerate() {
        let bundle = root.path().join(format!("collection-{index}.tar"));
        let exported = execute(&mut source, json!({"op":"export_bundle","scope":scope(),"refs":[parent["ref"]],"destination":bundle}));
        let receipt = execute(store, json!({"op":"import_bundle","command_id":format!("receive-{index}"),"scope":scope(),
            "source_path":bundle,"bundle_sha256":exported["bundle_sha256"]}));
        assert_eq!(receipt["imported_count"], if index == 0 { 2 } else { 1 });
        let current = execute(store, json!({"op":"discover","scope":project(),"query":"importneedle","category":"code"}));
        if index == 0 {
            assert_eq!(current["items"][0]["object"]["ref"], member["ref"]);
            assert_eq!(current["items"][0]["object"]["collection_location"]["collection_ref"], original["ref"]);
            assert_eq!(current["items"][0]["object"]["collection_location"]["path"], "src/import.rs");
        } else {
            assert!(current["items"].as_array().unwrap().is_empty());
            let history = execute(store, json!({"op":"discover","scope":project(),"query":"importneedle","include_history":true,"category":"code"}));
            assert_eq!(history["items"][0]["object"]["collection_location"]["collection_ref"], original["ref"]);
        }
    }
}


fn archive_manifest(store: &mut Store, command: &str, owner: Value, archive: &Value, files: Value, previous: Option<&Value>) -> Value {
    let text = json!({"schema_version":1,"kind":"material_collection","scope":owner,"entries":files}).to_string();
    let mut request = json!({"op":"publish","command_id":command,"scope":owner,"kind":"material",
        "object_id":format!("archive-{}-{}", archive["ref"]["version_id"].as_str().unwrap(), owner["project_id"].as_str().unwrap_or("user")),
        "title":"Package expansion","text":text,"media_type":"application/json",
        "metadata":{"material_type":"code","collection":{"schema_version":1},"archive_ref":archive["ref"]},
        "relations":[{"predicate":"derived_from","target":archive["ref"]}]});
    if let Some(previous) = previous { request["expected_version"] = previous["ref"]["version_id"].clone(); }
    execute(store, request)
}

pub fn archive_currentness(store: &mut Store) {
    let first = execute(store, json!({"op":"publish","command_id":"archive-v1","object_id":"archive-source",
        "scope":scope(),"kind":"material","title":"package.zip","text":"first retained archive","media_type":"application/zip"}));
    let mut files = Vec::new();
    for index in 0..4 {
        files.push(execute(store, json!({"op":"publish","command_id":format!("archive-member-{index}"),
            "scope":scope(),"kind":"collection_member","title":"Retained collection member",
            "text":format!("archiveneedle {index}"),"media_type":"text/plain"})));
    }
    let part = execute(store, json!({"op":"publish","command_id":"archive-part","scope":scope(),
        "kind":"representation_part","title":"Parsed source","text":"archiveneedle 0","media_type":"text/plain",
        "metadata":{"material_ref":files[0]["ref"],"start":0,"end":15}}));
    let old = archive_manifest(store, "archive-expanded-first", scope(), &first,
        json!([entry(&files[0],"old/first.rs"),entry(&files[1],"old/second.rs")]), None);
    let old_page = execute(store, json!({"op":"discover","scope":scope(),"query":"archiveneedle","category":"code","limit":1}));
    let second = execute(store, json!({"op":"publish","command_id":"archive-v2","object_id":"archive-source",
        "expected_version":first["ref"]["version_id"],"scope":scope(),"kind":"material","title":"package.zip",
        "text":"second retained archive","media_type":"application/zip"}));
    let expanded = archive_manifest(store, "archive-expanded-new", scope(), &second,
        json!([entry(&files[3],"new/current.rs")]), None);
    assert_ne!(old["ref"]["object_id"], expanded["ref"]["object_id"]);
    let before_late = execute(store, json!({"op":"collection_members","scope":scope(),"ref":expanded["ref"],
        "previous_version":true,"limit":1}));
    assert_eq!(before_late["ref"], old["ref"]);
    assert_eq!(before_late["items"][0]["ref"], files[0]["ref"]);
    let late = archive_manifest(store, "archive-old-completes-late", scope(), &first,
        json!([entry(&files[1],"old/second.rs"),entry(&files[2],"old/third.rs")]), Some(&old));
    // Other projects can describe the same source but are not this owner's previous expansion.
    let hidden_owner = json!({"user_id":"collection-reader","workspace_id":"workspace","project_id":"other"});
    archive_manifest(store, "archive-other-project", hidden_owner, &first, json!([]), None);
    let current = execute(store, json!({"op":"discover","scope":scope(),"query":"archiveneedle","category":"code"}));
    assert_eq!(current["items"].as_array().unwrap().len(), 1);
    assert_eq!(current["items"][0]["object"]["ref"], files[3]["ref"]);
    let manifests = execute(store, json!({"op":"find","scope":scope(),"category":"code","kind":"material"}));
    assert_eq!(manifests["items"].as_array().unwrap().len(), 1);
    assert_eq!(manifests["items"][0]["ref"], expanded["ref"]);
    let old_refs = json!([old["ref"],files[0]["ref"],part["ref"]]);
    let filtered = execute(store, json!({"op":"select","scope":scope(),"refs":old_refs}));
    assert!(filtered["items"].as_array().unwrap().is_empty());
    let historic = execute(store, json!({"op":"select","scope":scope(),"refs":old_refs,"include_history":true}));
    assert_eq!(historic["items"].as_array().unwrap().len(), 3);
    let pinned = execute(store, json!({"op":"select","scope":scope(),"refs":old_refs,"through":old_page["source_cut"]}));
    assert_eq!(pinned["items"].as_array().unwrap().len(), 3);
    let old_tail = execute(store, json!({"op":"discover","scope":scope(),"query":"archiveneedle","category":"code", "limit":1,
        "cursor":old_page["next_cursor"]}));
    assert_eq!(old_tail["items"][0]["object"]["ref"], files[1]["ref"]);
    let previous = execute(store, json!({"op":"collection_members","scope":scope(),"ref":expanded["ref"],"previous_version":true}));
    assert_eq!(previous["ref"], late["ref"], "choose by archive revision, not manifest publication order");
    assert_eq!(previous["items"][1]["ref"], files[2]["ref"]);
    let pinned_previous = execute(store, json!({"op":"collection_members","scope":scope(),"ref":expanded["ref"],
        "previous_version":true,"limit":1,"cursor":before_late["next_cursor"]}));
    assert_eq!(pinned_previous["ref"], old["ref"]);
    assert_eq!(pinned_previous["items"][0]["ref"], files[1]["ref"]);
    let original_previous = execute(store, json!({"op":"collection_members","scope":scope(),"ref":old["ref"],"previous_version":true}));
    assert!(original_previous["ref"].is_null(), "a later archive source is never the predecessor of an older one");
    let same_source_previous = execute(store, json!({"op":"collection_members","scope":scope(),"ref":late["ref"],"previous_version":true}));
    assert_eq!(same_source_previous["ref"], old["ref"]);
    let read = execute(store, json!({"op":"read","scope":scope(),"ref":old["ref"]}));
    let body: Value = serde_json::from_str(read["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["entries"][0]["ref"], files[0]["ref"]);
}


pub fn nested_archive_currentness(store: &mut Store) {
    let outer = execute(store, json!({"op":"publish","command_id":"outer-first","object_id":"outer-source",
        "scope":scope(),"kind":"material","title":"outer.zip","text":"outer archive one","media_type":"application/zip"}));
    let mut files = Vec::new();
    for (index, text) in ["inner archive", "deeper archive", "nestedneedle alpha", "nestedneedle beta0"].iter().enumerate() {
        files.push(execute(store, json!({"op":"publish","command_id":format!("nested-file-{index}"),
            "scope":scope(),"kind":"collection_member","title":"Retained collection member","text":text,"media_type":"text/plain"})));
    }
    let outer_view = archive_manifest(store, "outer-first-view", scope(), &outer,
        json!([entry(&files[0],"inner.zip")]), None);
    let inner = archive_manifest(store, "inner-view", scope(), &files[0],
        json!([entry(&files[1],"deeper.zip"),entry(&files[2],"src/alpha.rs")]), None);
    let deeper = archive_manifest(store, "deeper-view", scope(), &files[1],
        json!([entry(&files[3],"src/beta.rs")]), None);
    let initial = execute(store, json!({"op":"discover","scope":project(),"query":"nestedneedle","category":"code"}));
    assert_eq!(initial["items"].as_array().unwrap().len(), 2);
    let selected = json!([inner["ref"],deeper["ref"],files[2]["ref"],files[3]["ref"]]);
    let newer = execute(store, json!({"op":"publish","command_id":"outer-second","object_id":"outer-source",
        "expected_version":outer["ref"]["version_id"],"scope":scope(),"kind":"material","title":"outer.zip",
        "text":"outer archive two","media_type":"application/zip"}));
    let stale = execute(store, json!({"op":"select","scope":project(),"refs":selected}));
    assert!(stale["items"].as_array().unwrap().is_empty(), "nested currentness follows the outer original immediately");
    let historic = execute(store, json!({"op":"select","scope":project(),"refs":selected,"include_history":true}));
    assert_eq!(historic["items"].as_array().unwrap().len(), 4);
    let pinned = execute(store, json!({"op":"select","scope":project(),"refs":selected,"through":initial["source_cut"]}));
    assert_eq!(pinned["items"].as_array().unwrap().len(), 4);
    let current_outer = archive_manifest(store, "outer-second-view", scope(), &newer,
        json!([entry(&files[0],"inner.zip")]), None);
    let restored = execute(store, json!({"op":"discover","scope":project(),"query":"nestedneedle","category":"code"}));
    assert_eq!(restored["items"].as_array().unwrap().len(), 2, "unchanged retained inner archives reuse their existing expansions");
    archive_manifest(store, "outer-second-without-inner", scope(), &newer, json!([]), Some(&current_outer));
    let other = json!({"user_id":"collection-reader","workspace_id":"workspace","project_id":"other"});
    collection(store, "private-parent", "code", other, json!([entry(&files[0],"inner.zip")]), None);
    let hidden = execute(store, json!({"op":"discover","scope":project(),"query":"nestedneedle"}));
    assert!(hidden["items"].as_array().unwrap().is_empty());
    collection(store, "ordinary-parent", "code", scope(), json!([entry(&files[0],"inner.zip")]), None);
    execute(store, json!({"op":"publish","command_id":"inner-member-new-head","scope":scope(),
        "kind":"collection_member","object_id":files[0]["ref"]["object_id"],"expected_version":files[0]["ref"]["version_id"],
        "title":"Retained collection member","text":"a different captured version","media_type":"text/plain"}));
    let retained = execute(store, json!({"op":"discover","scope":project(),"query":"nestedneedle"}));
    assert_eq!(retained["items"].as_array().unwrap().len(), 2, "a current directory pins the exact inner archive version");
    let read = execute(store, json!({"op":"read","scope":project(),"ref":outer_view["ref"]}));
    assert!(read["text"].as_str().unwrap().contains("inner.zip"));

    let cycle = execute(store, json!({"op":"publish","command_id":"cycle-archive","scope":scope(),
        "kind":"collection_member","title":"Retained collection member","text":"cycle archive","media_type":"text/plain"}));
    let cycle_file = execute(store, json!({"op":"publish","command_id":"cycle-file","scope":scope(),
        "kind":"collection_member","title":"Retained collection member","text":"cycleneedle","media_type":"text/plain"}));
    archive_manifest(store, "cycle-view", scope(), &cycle,
        json!([entry(&cycle,"self.zip"),entry(&cycle_file,"source.rs")]), None);
    let unrooted = execute(store, json!({"op":"discover","scope":project(),"query":"cycleneedle"}));
    assert!(unrooted["items"].as_array().unwrap().is_empty(), "a closed lineage cycle is not a current original");
}
