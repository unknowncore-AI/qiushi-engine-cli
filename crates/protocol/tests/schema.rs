use serde_json::Value;
use std::{fs, io::ErrorKind, path::Path};

#[test]
fn embedded_schema_matches_the_definitions_in_this_distribution() {
    let protocol = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol");
    let mut expected: Value =
        serde_json::from_slice(&fs::read(protocol.join("schema.json")).unwrap()).unwrap();
    match fs::read(protocol.join("product.json")) {
        Ok(bytes) => {
            let product: Value = serde_json::from_slice(&bytes).unwrap();
            let definitions = expected["$defs"].as_object_mut().unwrap();
            for (name, schema) in product["$defs"].as_object().unwrap() {
                assert!(
                    definitions.insert(name.clone(), schema.clone()).is_none(),
                    "duplicate type {name}"
                );
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("cannot load product definitions: {error}"),
    }
    let actual: Value = serde_json::from_str(aros_protocol::SCHEMA_JSON).unwrap();
    assert_eq!(
        actual["$defs"].as_object().unwrap().len(),
        expected["$defs"].as_object().unwrap().len()
    );
    assert_eq!(actual, expected);
}
