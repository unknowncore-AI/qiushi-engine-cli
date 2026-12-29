use aros_universe::{Request, Store};
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

fn execute(store: &mut Store, request: Value) -> Value {
    store
        .execute(serde_json::from_value::<Request>(request).unwrap())
        .unwrap()
}

pub fn scope() -> Value {
    json!({"user_id":"cjk-reader","workspace_id":"shared"})
}

pub fn selected(store: &mut Store, query: &str) -> Vec<String> {
    execute(
        store,
        json!({"op":"find","scope":scope(),"query":query,"limit":100}),
    )["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["ref"]["object_id"].as_str().unwrap().to_owned())
        .collect()
}

pub fn discovery_reads_unspaced_source_bodies(store: &mut Store) {
    for (id, text) in [
        ("chinese", "研究光子晶体腔的损耗与耦合机制"),
        ("chinese-separated", "研究光子的晶体腔及其损耗"),
        ("chinese-reversed", "研究体晶子光及其损耗"),
        ("japanese-source", "フォトニック結晶共振器の損失と結合"),
    ] {
        execute(store, json!({"op":"publish","scope":scope(),"kind":"material",
            "command_id":id,"object_id":id,"title":id,"text":text}));
    }
    for (query, id) in [
        ("光子晶体", "chinese"),
        ("\"光子晶体\"", "chinese"),
        ("光子晶体 AND 耦合", "chinese"),
        ("フォトニック結晶", "japanese-source"),
        ("\"フォトニック結晶\"", "japanese-source"),
    ] {
        let result = execute(store, json!({"op":"discover","scope":scope(),"query":query}));
        let items = result["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{query}");
        assert_eq!(items[0]["object"]["ref"]["object_id"], id);
        let read = execute(store, json!({"op":"read","scope":scope(),"ref":items[0]["ref"]}));
        if id == "chinese" {
            assert_eq!(read["text"], "研究光子晶体腔的损耗与耦合机制");
        }
    }
}

pub fn contract(store: &mut Store) {
    let repeated = format!("{}原材料", "材料 ".repeat(400));
    let long = format!("{}边界末尾", "填".repeat(18_000));
    for (id, title, text) in [
        ("title", "光谱界的独立条件", "spectral proof"),
        ("body", "Body evidence", "连续光谱提供证据 spectral method"),
        ("mixed", "alpha光谱 beta", "mixed exact phrase"),
        ("prefix", "alpha光谱 betamax", "last token prefix"),
        (
            "decoy",
            "alphamax光谱 betamax",
            "prefix must not apply to alpha",
        ),
        ("reverse", "谱光", "reversed characters"),
        ("separated", "光的谱", "nonadjacent characters"),
        ("japanese", "線形スペクトル解析の条件", "日本語 e\u{0301}"),
        ("korean", "독립스펙트럼조건", "한국어"),
        ("repeated", "Repeated lexeme positions", repeated.as_str()),
        ("long", "Long position sequence", long.as_str()),
    ] {
        let receipt = execute(
            store,
            json!({"op":"publish","command_id":id,"object_id":id,
            "scope":scope(),"kind":"material","title":title,"text":text}),
        );
        assert_eq!(receipt["title"], title);
        assert_eq!(receipt["index_coverage"]["indexed_bytes"], text.len());
        if id == "long" || id == "repeated" {
            let read = execute(
                store,
                json!({"op":"read","scope":scope(),"ref":receipt["ref"]}),
            );
            assert_eq!(read["text"], text);
        }
    }
    execute(
        store,
        json!({"op":"publish","command_id":"private","scope":{
        "user_id":"other","workspace_id":"shared"},"kind":"material","title":"光谱","text":"光谱"}),
    );
    for (query, expected) in [
        ("光谱", vec!["title", "body", "mixed", "prefix", "decoy"]),
        ("谱界", vec!["title"]),
        ("\"alpha光谱 beta\"", vec!["mixed"]),
        ("alpha光谱beta*", vec!["mixed", "prefix"]),
        ("\"alpha\" + \"光谱\" + beta*", vec!["mixed", "prefix"]),
        ("\"alpha光谱 betamax\"", vec!["prefix"]),
        ("光谱 NOT (beta OR betamax)", vec!["title", "body"]),
        ("(光谱 AND proof) OR 原材料", vec!["title", "repeated"]),
        ("(proof OR 原材料) NOT 光谱", vec!["repeated"]),
        (
            "光谱 NOT (proof NOT 不存在)",
            vec!["body", "mixed", "prefix", "decoy"],
        ),
        ("谱光", vec!["reverse"]),
        ("characters NOT 光谱", vec!["reverse", "separated"]),
        ("スペクトル", vec!["japanese"]),
        ("クトル", vec!["japanese"]),
        ("e\u{0301}", vec!["japanese"]),
        ("\"日本語 e\u{0301}\"", vec!["japanese"]),
        ("스펙트럼", vec!["korean"]),
        ("펙트럼", vec!["korean"]),
        ("原材料", vec!["repeated"]),
        ("边界末尾", vec!["long"]),
        ("不存在 OR 边界末尾", vec!["long"]),
        ("spect* AND method", vec!["body"]),
    ] {
        // Relevance ordering has its own contract. Retain every match here,
        // including duplicate detection, independently of title/body weighting.
        let mut found = selected(store, query);
        let mut expected = expected;
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "{query}");
    }
    assert_eq!(
        selected(store, &"스펙트럼".nfd().collect::<String>()),
        vec!["korean"]
    );
}
