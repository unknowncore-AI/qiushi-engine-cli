use aros_universe::{Error, Request, Scope, Store};
use serde_json::{json, Value};

fn scope() -> Value {
    json!({"user_id":"owner","workspace_id":"workspace"})
}

fn execute(store: &mut Store, request: Value) -> aros_universe::Result<Value> {
    store.execute(serde_json::from_value::<Request>(request).unwrap())
}

fn publish(store: &mut Store, id: &str, extra: Value) -> Value {
    let mut request = json!({"op":"publish","command_id":id,"object_id":id,"scope":scope(),
        "kind":"material","title":id,"text":"spectral evidence","media_type":"text/plain"});
    request
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    execute(store, request).unwrap()
}

pub fn classification(store: &mut Store) {
    let cases = [
        (
            "derived-knowledge_synthesis",
            json!({"kind":"knowledge_synthesis","metadata":{"material_type":"paper"},"media_type":"text/csv"}),
            "topics",
        ),
        (
            "metadata-precedence",
            json!({"metadata":{"material_type":" BOOK_CHAPTER ","source_type":"dataset","object_type":"paper"},"media_type":"text/csv"}),
            "books",
        ),
        (
            "unknown-declaration",
            json!({"metadata":{"material_type":"unknown","source_type":"journal_article"}}),
            "papers",
        ),
        (
            "explicit-general",
            json!({"metadata":{"category":"materials"},"sources":[{"url":"https://arxiv.org/abs/1234"}]}),
            "materials",
        ),
        ("typed-paper", json!({"kind":"paper"}), "papers"),
        ("typed-dataset", json!({"kind":"dataset"}), "data"),
        ("manual", json!({"metadata":{"material_type":"manual"},"media_type":"application/pdf"}), "documents"),
        ("patent", json!({"kind":"patent"}), "documents"),
        ("slides.pptx", json!({}), "documents"),
        ("recording", json!({"metadata":{"material_type":"recording"}}), "media"),
        ("photograph", json!({"media_type":"image/tiff"}), "media"),
        ("memo", json!({"sources":[{"object_type":"memo"}]}), "notes"),
        ("research-note", json!({"kind":"note"}), "notes"),
        ("dataset-image", json!({"kind":"dataset","media_type":"image/png"}), "data"),
        (
            "source-declaration",
            json!({"sources":[{"object_type":"software","url":"https://arxiv.org/abs/1234"}]}),
            "code",
        ),
        (
            "arxiv",
            json!({"sources":[{"url":"https://arxiv.org/abs/1234"}]}),
            "papers",
        ),
        (
            "biorxiv",
            json!({"metadata":{"retrieval":{"final_url":"https://www.biorxiv.org/content/10.1/123"}}}),
            "papers",
        ),
        (
            "pubmed",
            json!({"sources":[{"url":"http://pubmed.ncbi.nlm.nih.gov/123/?source=search"}]}),
            "papers",
        ),
        (
            "books",
            json!({"sources":[{"url":"https://openlibrary.org/works/OL123"}]}),
            "books",
        ),
        (
            "github",
            json!({"sources":[{"url":"https://github.com/owner/project?tab=readme#files"}]}),
            "code",
        ),
        (
            "github-file",
            json!({"sources":[{"url":"https://github.com/owner/project/blob/main/a.py"}]}),
            "code",
        ),
        (
            "github-issue",
            json!({"sources":[{"url":"https://github.com/owner/project/issues/1"}],"media_type":"text/html"}),
            "web",
        ),
        (
            "hf-data",
            json!({"sources":[{"url":"https://huggingface.co/datasets/owner/sample"}]}),
            "data",
        ),
        (
            "pypi",
            json!({"sources":[{"url":"https://pypi.org/project/example/"}]}),
            "code",
        ),
        (
            "generic-pdf",
            json!({"media_type":"application/pdf"}),
            "materials",
        ),
        (
            "doi",
            json!({"sources":[{"url":"https://doi.org/10.1/123"}],"media_type":"application/pdf"}),
            "materials",
        ),
        (
            "deceptive-url",
            json!({"sources":[{"url":"https://arxiv.org.example.invalid/abs/123"}]}),
            "materials",
        ),
        (
            "ebook",
            json!({"media_type":"application/epub+zip"}),
            "books",
        ),
        ("spreadsheet.xlsx", json!({}), "data"),
        ("analysis.py", json!({}), "code"),
        (
            "csv",
            json!({"media_type":"text/csv; charset=utf-8"}),
            "data",
        ),
        (
            "page",
            json!({"media_type":"text/html; charset=utf-8"}),
            "web",
        ),
        (
            "arbitrary-sources",
            json!({"sources":[true,17,"a note",{"url":"https://arxiv.org/pdf/1234"}]}),
            "papers",
        ),
    ];
    for (id, extra, expected) in &cases {
        let record = publish(store, id, extra.clone());
        assert_eq!(record["category"], *expected, "{id}");
        let page = execute(
            store,
            json!({"op":"read","ref":record["ref"],"scope":scope(),"limit":1}),
        )
        .unwrap();
        assert_eq!(page["object"]["category"], *expected, "{id}");
    }
    let processing = [
        "representation",
        "representation_part",
        "material_overview",
        "overview_view",
        "synthesis_view",
        "memory",
    ];
    for kind in processing {
        let record = publish(
            store,
            &format!("derived-{kind}"),
            json!({"kind":kind,"metadata":{"material_type":"paper"},"media_type":"text/csv"}),
        );
        assert!(record.get("category").is_none(), "{kind}");
    }
    let all = execute(
        store,
        json!({"op":"find","scope":scope(),"category":"all","limit":100}),
    )
    .unwrap();
    assert_eq!(all["items"].as_array().unwrap().len(), cases.len());
    assert_eq!(all["index_coverage"]["objects"], cases.len());
    for category in ["papers", "books", "documents", "media", "notes", "topics", "data", "code", "web", "materials"] {
        let page = execute(
            store,
            json!({"op":"find","scope":scope(),"category":category,"limit":100}),
        )
        .unwrap();
        let expected = cases
            .iter()
            .filter(|(_, _, value)| *value == category)
            .count();
        assert_eq!(
            page["items"].as_array().unwrap().len(),
            expected,
            "{category}"
        );
        assert_eq!(page["index_coverage"]["objects"], expected, "{category}");
        assert!(page["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["category"] == category));
    }
    for category in ["syntheses", "", "unknown", "%"] {
        assert!(matches!(
            execute(
                store,
                json!({"op":"find","scope":scope(),"category":category})
            ),
            Err(Error::Invalid(_))
        ));
    }
    let owner: Scope = serde_json::from_value(scope()).unwrap();
    assert_eq!(
        store.find(&owner, "", None, None, 100).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        cases.len() + processing.len()
    );
}

pub fn paging(store: &mut Store) {
    for index in 0..12 {
        publish(
            store,
            &format!("unrelated-{index}"),
            json!({"metadata":{"category":"data"}}),
        );
    }
    let first = publish(
        store,
        "first-paper",
        json!({"metadata":{"material_type":"paper"}}),
    );
    let second = publish(
        store,
        "second-paper",
        json!({"metadata":{"material_type":"paper"}}),
    );
    let page = execute(
        store,
        json!({"op":"find","scope":scope(),"category":"papers","query":"spectral","limit":1}),
    )
    .unwrap();
    assert_eq!(page["items"][0]["ref"], first["ref"]);
    assert_eq!(page["index_coverage"]["objects"], 2);
    assert!(page["next_cursor"].is_string());
    publish(
        store,
        "updated-second",
        json!({"object_id":"second-paper","expected_version":second["ref"]["version_id"],"metadata":{"material_type":"book"}}),
    );
    publish(
        store,
        "late-paper",
        json!({"metadata":{"category":"papers"}}),
    );
    let next = execute(store,json!({"op":"find","scope":scope(),"category":"papers","query":"spectral","limit":1,"cursor":page["next_cursor"]})).unwrap();
    assert_eq!(next["items"][0]["ref"], second["ref"]);
    assert_eq!(next["items"][0]["category"], "papers");
    assert!(next["next_cursor"].is_null());
    for category in [Value::Null, json!("all"), json!("books")] {
        assert!(matches!(
            execute(
                store,
                json!({"op":"find","scope":scope(),"category":category,"query":"spectral","cursor":page["next_cursor"]})
            ),
            Err(Error::Invalid(_))
        ));
    }
    let fresh = execute(
        store,
        json!({"op":"find","scope":scope(),"category":"papers","limit":100}),
    )
    .unwrap();
    assert_eq!(fresh["items"].as_array().unwrap().len(), 2);
    assert_eq!(fresh["items"][1]["ref"]["object_id"], "late-paper");
}

pub fn parsed_sources_and_scope(store: &mut Store) {
    let p = json!({"user_id":"owner","workspace_id":"workspace","project_id":"project"});
    let other = json!({"user_id":"owner","workspace_id":"workspace","project_id":"other"});
    let shared = publish(
        store,
        "shared-book",
        json!({"metadata":{"category":"books"}}),
    );
    let private = publish(
        store,
        "private-paper",
        json!({"scope":other,"metadata":{"category":"papers"}}),
    );
    let part = publish(
        store,
        "shared-part",
        json!({"kind":"representation_part","metadata":{"material_ref":shared["ref"]}}),
    );
    publish(
        store,
        "hidden-origin-part",
        json!({"kind":"representation_part","metadata":{"material_ref":private["ref"]}}),
    );
    publish(
        store,
        "missing-origin-part",
        json!({"kind":"representation_part","metadata":{"material_ref":{"origin":"missing","object_id":"missing","version_id":"missing"}}}),
    );
    let parsed = publish(
        store,
        "parsed-book",
        json!({"kind":"representation","sources":[{"ref":shared["ref"]}]}),
    );
    publish(
        store,
        "ambiguous-parsed",
        json!({"kind":"representation","sources":[{"ref":shared["ref"]},{"ref":private["ref"]}]}),
    );
    for (kind, expected) in [("representation_part", &part), ("representation", &parsed)] {
        let page = execute(store,json!({"op":"find","scope":p,"kind":kind,"category":"books","query":"spectral","limit":1})).unwrap();
        assert_eq!(page["items"][0]["ref"], expected["ref"]);
        assert!(page["items"][0].get("category").is_none());
        assert!(page["next_cursor"].is_null());
        assert_eq!(page["index_coverage"]["objects"], 1);
    }
    let hidden = execute(
        store,
        json!({"op":"find","scope":p,"kind":"representation_part","category":"papers"}),
    )
    .unwrap();
    assert_eq!(hidden["items"], json!([]));
    assert_eq!(hidden["index_coverage"]["objects"], 0);
    let all = execute(
        store,
        json!({"op":"find","scope":p,"kind":"representation_part","category":"all"}),
    )
    .unwrap();
    assert_eq!(all["items"].as_array().unwrap().len(), 1);
    assert_eq!(all["items"][0]["ref"], part["ref"]);
    let user = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation_part","category":"all"}),
    )
    .unwrap();
    assert_eq!(user["items"].as_array().unwrap().len(), 2);
    let exact = execute(
        store,
        json!({"op":"find","scope":p,"exact_scope":true,"category":"all"}),
    )
    .unwrap();
    assert_eq!(exact["items"], json!([]));
    let outsider = execute(store,json!({"op":"find","scope":{"user_id":"outsider","workspace_id":"workspace"},"category":"all"})).unwrap();
    assert_eq!(outsider["items"], json!([]));

    let revised = publish(store, "replacement", json!({"scope":other,"title":"Same",
        "object_id":"private-paper","expected_version":private["ref"]["version_id"]}));
    publish(store, "reading", json!({"kind":"material_overview","title":"Same",
        "metadata":{"material_ref":private["ref"]},"sources":[{"ref":private["ref"]}]}));
    publish(store, "separate", json!({"kind":"material_overview","title":"Same",
        "metadata":{"material_ref":shared["ref"]}}));
    let mut missing = private["ref"].clone();
    missing["version_id"] = json!("absent");
    publish(store, "unknown", json!({"kind":"material_overview","title":"Same",
        "metadata":{"material_ref":missing}}));
    for reader in [p, other.clone()] {
        let found = execute(store, json!({"op":"find","scope":reader,
            "kind":"material_overview","query":"spectral"})).unwrap();
        assert_eq!(found["items"].as_array().unwrap().len(), 3);
        for item in found["items"].as_array().unwrap() {
            if reader == other && item["ref"]["object_id"] == "reading" {
                assert_eq!(item["metadata"]["material_ref"], private["ref"]);
                assert_eq!(item["current_material_ref"], revised["ref"]);
            } else {
                assert!(item.get("current_material_ref").is_none());
            }
        }
    }
}

pub fn current_source_snapshot(store: &mut Store) {
    let original = publish(store, "source", json!({"metadata":{"category":"papers"}}));
    let mut old_parts = Vec::new();
    for index in 0..3 {
        old_parts.push(publish(
            store,
            &format!("old-part-{index}"),
            json!({"kind":"representation_part","metadata":{"material_ref":original["ref"]}}),
        ));
    }
    publish(
        store,
        "old-parsed",
        json!({"kind":"representation","sources":[{"ref":original["ref"]}]}),
    );
    let request = json!({"op":"find","scope":scope(),"kind":"representation_part","category":"papers",
        "current_sources_only":true,"query":"spectral","limit":1});
    let page = execute(store, request.clone()).unwrap();
    assert_eq!(page["items"][0]["ref"], old_parts[0]["ref"]);
    assert_eq!(page["index_coverage"]["objects"], 3);
    let earlier = execute(store, json!({"op":"find","scope":scope(),
        "kind":"representation_part","limit":1})).unwrap();
    let revised = publish(
        store,
        "source-revision",
        json!({"object_id":"source","expected_version":original["ref"]["version_id"],"metadata":{"category":"papers"}}),
    );
    let mut new_parts = Vec::new();
    for index in 0..2 {
        new_parts.push(publish(
            store,
            &format!("new-part-{index}"),
            json!({"kind":"representation_part","metadata":{"material_ref":revised["ref"]}}),
        ));
    }
    let new_parsed = publish(
        store,
        "new-parsed",
        json!({"kind":"representation","sources":[{"ref":revised["ref"]}]}),
    );
    let late = publish(
        store,
        "late-source",
        json!({"metadata":{"category":"papers"}}),
    );
    new_parts.push(publish(
        store,
        "late-part",
        json!({"kind":"representation_part","metadata":{"material_ref":late["ref"]}}),
    ));
    let mut continuation = request.clone();
    continuation["cursor"] = page["next_cursor"].clone();
    continuation["limit"] = json!(10);
    let retained = execute(store, continuation.clone()).unwrap();
    assert_eq!(
        retained["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["ref"].clone())
            .collect::<Vec<_>>(),
        old_parts[1..]
            .iter()
            .map(|item| item["ref"].clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(retained["index_coverage"]["objects"], 3);
    assert!(retained["next_cursor"].is_null());
    continuation["current_sources_only"] = json!(false);
    assert!(matches!(
        execute(store, continuation),
        Err(Error::Invalid(_))
    ));
    for query in ["", "spectral"] {
        let mut fresh = request.clone();
        fresh["limit"] = json!(100);
        fresh["query"] = json!(query);
        let selected = execute(store, fresh).unwrap();
        assert_eq!(
            selected["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["ref"].clone())
                .collect::<Vec<_>>(),
            new_parts
                .iter()
                .map(|item| item["ref"].clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(selected["index_coverage"]["objects"], 3);
    }
    let parsed = execute(
        store,
        json!({"op":"find","scope":scope(),"kind":"representation","current_sources_only":true}),
    )
    .unwrap();
    assert_eq!(parsed["items"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["items"][0]["ref"], new_parsed["ref"]);
    let history = execute(store,json!({"op":"find","scope":scope(),"kind":"representation_part","current_sources_only":false})).unwrap();
    assert_eq!(history["items"].as_array().unwrap().len(), 6);
    for item in history["items"].as_array().unwrap() {
        if item["metadata"]["material_ref"] == original["ref"] {
            assert_eq!(item["current_material_ref"], revised["ref"]);
        } else {
            assert!(item.get("current_material_ref").is_none());
        }
    }
    let remaining = execute(store, json!({"op":"find","scope":scope(),
        "kind":"representation_part","cursor":earlier["next_cursor"]})).unwrap();
    assert_eq!(remaining["items"].as_array().unwrap().len(), 2);
    assert!(remaining["items"].as_array().unwrap().iter()
        .all(|item| item.get("current_material_ref").is_none()));
    assert!(matches!(
        execute(
            store,
            json!({"op":"find","scope":scope(),"current_sources_only":true})
        ),
        Err(Error::Invalid(_))
    ));
}
