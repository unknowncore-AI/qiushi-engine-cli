use aros_universe::{Error,Request,Store,StoreConfig};
use aros_storage::{Connection,Sql};
use serde_json::{json,Value};
use std::{path::Path,sync::{Arc,Barrier},thread};

fn scope() -> Value { json!({"user_id":"owner","workspace_id":"research"}) }
fn execute(store:&mut Store,request:Value)->Result<Value,Error> { store.execute(serde_json::from_value::<Request>(request).unwrap()) }
fn run(store:&mut Store,request:Value)->Value { execute(store,request.clone()).unwrap_or_else(|error|panic!("{}: {error}",request["op"])) }
fn save(command:&str,base:Option<&Value>,title:&str,parent:Option<&Value>)->Value {
    json!({"op":"library_collection_save","scope":scope(),"command_id":command,"base_ref":base,
        "title":title,"description":format!("Description of {title}"),"parent_ref":parent})
}
fn member(command:&str,collection:&Value,source:&Value,present:bool,revision:u64)->Value {
    json!({"op":"library_member_update","scope":scope(),"command_id":command,
        "collection_ref":collection,"member_ref":source,"present":present,"expected_revision":revision})
}
fn material(store:&mut Store,id:&str)->Value {
    run(store,json!({"op":"publish","scope":scope(),"command_id":id,"object_id":id,
        "title":id,"kind":"material","text":"collectionneedle retained evidence"}))
}
fn read(store:&mut Store,reference:&Value)->Value {
    run(store,json!({"op":"library_collection_read","scope":scope(),"ref":reference}))
}
fn refs(store:&mut Store,collection:&Value,descendants:bool,query:&str,kind:Option<&str>)->Vec<Value> {
    let request=json!({"op":"find","scope":scope(),"kind":kind,"query":query,"limit":1,
        "library_filter":{"collection_ref":collection,"include_descendants":descendants}});
    let mut found=Vec::new(); let mut page=run(store,request.clone());
    loop {
        found.extend(page["items"].as_array().unwrap().iter().map(|item|item["ref"].clone()));
        if page["next_cursor"].is_null() { break; }
        let mut next=request.clone();next["cursor"]=page["next_cursor"].clone();page=run(store,next);
    }
    found
}
fn race(root:&Path,config:&StoreConfig,requests:[Value;2])->Vec<Result<Value,Error>> {
    let barrier=Arc::new(Barrier::new(2));
    requests.into_iter().map(|request|{
        let (root,config,barrier)=(root.to_owned(),config.clone(),barrier.clone());
        thread::spawn(move||{let mut store=Store::open_with_storage(root,None,&config).unwrap();barrier.wait();execute(&mut store,request)})
    }).collect::<Vec<_>>().into_iter().map(|worker|worker.join().unwrap()).collect()
}
fn one_commit(results:&[Result<Value,Error>]) {
    assert_eq!(results.iter().filter(|result|result.is_ok()).count(),1);
    assert_eq!(results.iter().filter(|result|matches!(result,Err(Error::Conflict(_)))).count(),1);
}

fn hierarchy_membership_and_queries(store:&mut Store,root:&Path,config:&StoreConfig) {
    let a=run(store,save("a",None,"A",None));let ar=&a["object"]["ref"];
    let b=run(store,save("b",None,"B",Some(ar)));let br=&b["object"]["ref"];
    let c=run(store,save("c",None,"C",Some(br)));let cr=&c["object"]["ref"];
    let d=run(store,save("d",None,"D",None));let dr=&d["object"]["ref"];
    assert_eq!(a["object"]["metadata"]["description"],"Description of A");
    assert!(run(store,json!({"op":"find","scope":scope()}))["items"].as_array().unwrap().is_empty(),"virtual collection nodes have their own tree, not the default material list");
    assert_eq!(run(store,json!({"op":"find","scope":scope(),"kind":"library_collection"}))["items"].as_array().unwrap().len(),4);
    assert_eq!(b["parent_ref"],*ar);
    assert_eq!(read(store,ar)["child_count"],1);
    let roots=run(store,json!({"op":"library_collection_list","scope":scope(),"limit":1}));
    serde_json::from_value::<aros_protocol::KnowledgeLibraryCollectionPage>(roots.clone()).unwrap();
    serde_json::from_value::<aros_protocol::KnowledgeLibraryCollection>(a.clone()).unwrap();
    assert_eq!(roots["items"][0]["object"]["ref"],*ar);
    assert!(!roots["next_cursor"].is_null());
    let next=run(store,json!({"op":"library_collection_list","scope":scope(),"limit":1,"cursor":roots["next_cursor"]}));
    assert_eq!(next["items"][0]["object"]["ref"],*dr);
    let children=run(store,json!({"op":"library_collection_list","scope":scope(),"parent_ref":ar}));
    assert_eq!(children["items"][0]["object"]["ref"],*br);
    let _outsider=material(store,"outside");
    let first=material(store,"first");let second=material(store,"second");
    let parsed=run(store,json!({"op":"publish","scope":scope(),"command_id":"parsed","kind":"representation_part",
        "title":"Parsed passage","text":"collectionneedle located evidence","metadata":{"material_ref":first["ref"]}}));
    let citation=run(store,json!({"op":"publish","scope":scope(),"command_id":"citation","kind":"note","title":"Exact source",
        "text":"Scientific citation","relations":[{"predicate":"cites","target":first["ref"]}]}));
    let db=Connection::open(root.join("universe.sqlite3"),&config.domain("universe")).unwrap();
    let versions=||db.query_row(Sql::new("Count retained versions","SELECT COUNT(*) FROM versions","SELECT COUNT(*) FROM versions"),[],|row|row.get::<_,u64>(0)).unwrap();
    let before=versions();
    let add=member("add-b",br,&parsed["ref"],true,0);let membership=run(store,add.clone());
    serde_json::from_value::<aros_protocol::KnowledgeLibraryMembership>(membership.clone()).unwrap();
    assert_eq!(membership["member_ref"],first["ref"],"parsed membership belongs to its original");
    assert_eq!(run(store,add),membership);
    run(store,member("also-d",dr,&first["ref"],true,0));
    run(store,member("add-c",cr,&second["ref"],true,0));
    assert_eq!(versions(),before,"single-member changes do not republish a collection or a member array");
    assert_eq!(read(store,br)["member_count"],1);
    assert!(refs(store,ar,false,"",Some("material")).is_empty());
    for query in ["","collectionneedle"] {
        assert_eq!(refs(store,ar,true,query,Some("material")),vec![first["ref"].clone(),second["ref"].clone()]);
        assert_eq!(refs(store,br,false,query,Some("material")),vec![first["ref"].clone()]);
    }
    let candidates=run(store,json!({"op":"select","scope":scope(),"refs":[parsed["ref"],second["ref"]],
        "library_filter":{"collection_ref":br}}));
    assert_eq!(candidates["items"].as_array().unwrap().len(),1);
    assert_eq!(candidates["items"][0]["ref"],parsed["ref"]);
    let request=json!({"op":"discover","scope":scope(),"query":"collectionneedle","limit":1,
        "library_filter":{"collection_ref":ar,"include_descendants":true}});
    let mut page=run(store,request.clone());let mut discovered=Vec::new();
    loop {
        discovered.extend(page["items"].as_array().unwrap().iter().map(|item|item["object"]["ref"].clone()));
        if page["next_cursor"].is_null(){break;}let mut next=request.clone();next["cursor"]=page["next_cursor"].clone();page=run(store,next);
    }
    assert_eq!(discovered.len(),2);assert!(discovered.contains(&first["ref"])&&discovered.contains(&second["ref"]));
    let locations=run(store,json!({"op":"library_collection_list","scope":scope(),"member_ref":parsed["ref"]}));
    assert_eq!(locations["items"].as_array().unwrap().len(),2,"one original can belong to multiple virtual collections");
    assert_eq!(locations["items"][0]["membership"]["revision"],1);

    let outcomes=race(root,config,[member("remove-1",br,&first["ref"],false,1),member("remove-2",br,&first["ref"],false,1)]);one_commit(&outcomes);
    assert_eq!(versions(),before);
    assert!(refs(store,br,false,"",Some("material")).is_empty());
    assert_eq!(refs(store,dr,false,"",Some("material")),vec![first["ref"].clone()]);
    assert!(matches!(execute(store,member("stale-add",br,&first["ref"],true,1)),Err(Error::Conflict(_))));
    assert_eq!(run(store,member("restore-add",br,&first["ref"],true,2))["revision"],3);
    let moved=run(store,save("move-c",Some(cr),"C",Some(dr)));
    assert_eq!(moved["object"]["ref"]["object_id"],cr["object_id"]);
    assert_ne!(moved["object"]["ref"]["version_id"],cr["version_id"]);
    assert_eq!(refs(store,ar,true,"",Some("material")),vec![first["ref"].clone()]);
    assert_eq!(refs(store,dr,true,"",Some("material")),vec![first["ref"].clone(),second["ref"].clone()]);
    assert!(matches!(execute(store,save("cycle",Some(dr),"D",Some(&moved["object"]["ref"]))),Err(Error::Conflict(_))));
    assert_eq!(read(store,dr)["object"]["ref"],*dr,"cycle rejection rolls the publication back");
    let old_parent=run(store,json!({"op":"related","scope":scope(),"ref":cr,"predicate":"collection_parent"}));
    assert_eq!(old_parent["items"][0]["target"],*br,"historical relation refs remain exact");
    let e=run(store,save("e",None,"E",None));let f=run(store,save("f",None,"F",None));
    one_commit(&race(root,config,[save("move-e",Some(&e["object"]["ref"]),"E",Some(&f["object"]["ref"])),save("move-f",Some(&f["object"]["ref"]),"F",Some(&e["object"]["ref"]))]));

    run(store,json!({"op":"library_update","scope":scope(),"ref":br,"command_id":"trash-b","state":"trashed"}));
    assert!(refs(store,ar,true,"",Some("material")).is_empty(),"default descendant traversal skips a trashed branch");
    assert_eq!(read(store,br)["member_count"],1,"trash retains membership rows");
    run(store,json!({"op":"library_update","scope":scope(),"ref":br,"command_id":"restore-b","state":"active"}));
    assert_eq!(refs(store,ar,true,"",Some("material")),vec![first["ref"].clone()]);
    let latest=run(store,json!({"op":"publish","scope":scope(),"command_id":"new-first","object_id":first["ref"]["object_id"],
        "expected_version":first["ref"]["version_id"],"title":"First revised","kind":"material","text":"collectionneedle revised evidence"}));
    assert_eq!(refs(store,br,false,"",Some("material")),vec![latest["ref"].clone()]);
    let scientific=run(store,json!({"op":"related","scope":scope(),"ref":citation["ref"]}));
    assert_eq!(scientific["items"][0]["target"],first["ref"]);
    let project=json!({"user_id":"owner","workspace_id":"research","project_id":"project"});
    let mut wrong=member("wrong-owner",br,&latest["ref"],false,3);wrong["scope"]=project.clone();
    assert!(matches!(execute(store,wrong),Err(Error::NotFound)));
    let mut cross=save("cross-parent",None,"Project child",Some(ar));cross["scope"]=project;
    assert!(matches!(execute(store,cross),Err(Error::NotFound)));
    let foreign=json!({"user_id":"stranger","workspace_id":"research"});
    let hidden=run(store,json!({"op":"find","scope":foreign,"library_filter":{"collection_ref":ar,"include_descendants":true}}));
    assert!(hidden["items"].as_array().unwrap().is_empty());
    assert!(matches!(execute(store,member("node-as-member",ar,br,true,0)),Err(Error::Invalid(_))));
}

#[test]
fn virtual_collection_hierarchy_sqlite() {
    let root=tempfile::tempdir().unwrap();let mut store=Store::open(root.path(),Some("collections")).unwrap();
    drop(store);let db=rusqlite::Connection::open(root.path().join("universe.sqlite3")).unwrap();
    db.execute_batch("DROP TABLE library_memberships;DROP TABLE library_collection_nodes;PRAGMA user_version=9").unwrap();drop(db);
    store=Store::open(root.path(),None).unwrap();hierarchy_membership_and_queries(&mut store,root.path(),&StoreConfig::default());
}

#[cfg(unix)]
#[path="../../crates/storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[test]
#[ignore="requires the existing isolated PostgreSQL toolchain"]
fn virtual_collection_hierarchy_postgres() {
    use aros_storage::{BackendConfig,PostgresConfig,TlsMode};
    let pg=postgres::Pg::launch();let connection_ref=format!("AROS_COLLECTION_TEST_{}",uuid::Uuid::new_v4().simple());
    std::env::set_var(&connection_ref,format!("host=localhost port={} user=aros_fixture dbname=postgres",pg.port));
    let config=StoreConfig{namespace:"collection_test".into(),backend:BackendConfig::Postgres(PostgresConfig{connection_ref,tls_mode:TlsMode::VerifyFull,
        tls_ca_file:Some(pg.directory.path().join("server.crt")),connect_timeout_ms:5000,operation_timeout_ms:10000})};
    let root=tempfile::tempdir().unwrap();let mut store=Store::open_with_storage(root.path(),Some("collections"),&config).unwrap();
    hierarchy_membership_and_queries(&mut store,root.path(),&config);
    let source=tempfile::tempdir().unwrap();let mut sqlite=Store::open(source.path(),Some("migrated")).unwrap();
    let parent=run(&mut sqlite,save("parent",None,"Parent",None));let child=run(&mut sqlite,save("child",None,"Child",Some(&parent["object"]["ref"])));
    let raw=material(&mut sqlite,"migrated-member");let command=member("membership",&child["object"]["ref"],&raw["ref"],true,0);let expected=run(&mut sqlite,command.clone());
    let mut destination=config.clone();destination.namespace="collection_migration".into();
    let receipt=Store::migrate_sqlite_to_postgres(source.path(),&destination).unwrap();assert_eq!(receipt.catalog_schema,10);assert_eq!(receipt.rows["library_memberships"],1);
    let mut migrated=Store::open_with_storage(source.path(),None,&destination).unwrap();assert_eq!(run(&mut migrated,command),expected);
    assert_eq!(refs(&mut migrated,&parent["object"]["ref"],true,"",Some("material")),vec![raw["ref"].clone()]);
    assert_eq!(read(&mut migrated,&child["object"]["ref"])["member_count"],1);
}
