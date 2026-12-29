use std::{io, path::Path};

pub(super) fn matches(root: &Path) -> io::Result<bool> {
    // A user's bin/origo alone does not make every interpreter below it ours.
    if root.join("bin/origo").is_file() && root.join("bin/aros-execution-supervisor").is_file() {
        return Ok(true);
    }
    let receipt = root.join("runtime.json");
    if !receipt.is_file() {
        return Ok(false);
    }
    let Ok(metadata) = serde_json::from_slice::<serde_json::Value>(&std::fs::read(receipt)?) else {
        return Ok(false);
    };
    let has = |key: &str| metadata[key].is_string();
    Ok(metadata["format_version"] == 1
        && has("python")
        && has("universe")
        && ((has("host_binary") && has("web_root")) || (has("id") && has("root"))))
}
