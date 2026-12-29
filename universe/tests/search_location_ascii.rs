use aros_universe::{Request, Store, CAPTURE_BUFFER_BYTES};
use serde_json::{json, Value};

fn run(store: &mut Store, value: Value) -> Value {
    store.execute(serde_json::from_value::<Request>(value).unwrap()).unwrap()
}

#[test]
fn mixed_text_folding_keeps_cross_window_utf8_locations() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    let scope = json!({"user_id":"scientist","workspace_id":"research"});
    let query = "boundaryfluxcalibration";
    let needle = "BOUNDaRyFluxCalibration";
    let mut text = "前序 𝜙; preboundaryfluxcalibration is a different token.\n".repeat(100);
    text.push_str(&" ".repeat(CAPTURE_BUFFER_BYTES - 1 - text.len()));
    // The scalar crosses 64 KiB. The sought word starts at the end of the
    // first locator window, so its complete occurrence is found next time.
    text.push('中');
    let end = CAPTURE_BUFFER_BYTES + query.len() * 4 + 600;
    text.push_str(&" ".repeat(end - 4 - text.len()));
    let needle_at = text.len();
    text.push_str(needle);
    text.push_str(" measured CAFÉ response; FLUX\u{b} \tBALANCE retained. 研究结束。\n");
    let source = root.path().join("mixed-scientific-text.txt");
    std::fs::write(&source, &text).unwrap();
    let object = run(&mut store, json!({"op":"publish","command_id":"mixed-source","scope":scope,
        "kind":"material","title":"Mixed scientific text","source_path":source,
        "media_type":"text/plain; charset=utf-8"}));
    assert_eq!(object["index_coverage"]["body"], "complete");

    for (query, anchor, original) in [
        (query, needle_at, needle),
        ("cafe", text.find("CAFÉ").unwrap(), "CAFÉ"),
        ("\"flux balance\"", text.find("FLUX\u{b}").unwrap(), "FLUX\u{b} \tBALANCE"),
    ] {
        let page = run(&mut store, json!({"op":"discover","scope":scope,"query":query}));
        let item = &page["items"][0];
        assert_eq!(item["ref"], object["ref"]);
        assert!(item["excerpt"].as_str().unwrap().contains(original));
        let location = &item["excerpt_location"];
        assert!(location.get("pointer").is_none());
        let offset = location["offset"].as_u64().unwrap() as usize;
        let expected = text[..anchor].char_indices().rev().nth(149).map(|(at, _)| at).unwrap_or(0);
        assert_eq!(offset, expected, "{query}");
        assert_eq!(item["excerpt_start"], text[..offset].chars().count());
        let read = run(&mut store, json!({"op":"read","scope":scope,"ref":object["ref"],
            "offset":offset,"limit":4096}));
        assert!(read["text"].as_str().unwrap().starts_with(item["excerpt"].as_str().unwrap()));
    }
}
