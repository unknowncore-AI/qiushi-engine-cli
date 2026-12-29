use std::{io, path::Path};

pub(super) const MARKER: &str = "bin/origo";

pub(super) fn matches(binary: &Path) -> io::Result<bool> {
    // An entry point in a user's bin directory can also be an ancestor
    // of an unrelated interpreter. Only the bundled runtime owns a lease.
    Ok(binary.is_file() && binary.with_file_name("aros-execution-supervisor").is_file())
}

#[test]
fn an_entry_point_does_not_claim_unrelated_interpreters() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path();
    let runtime = prefix.join("share/origo-cli");
    for root in [prefix, runtime.as_path()] {
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join(MARKER), []).unwrap();
    }
    std::fs::write(runtime.join("bin/aros-execution-supervisor"), []).unwrap();
    let foreign = prefix.join("share/python/bin/python");
    assert!(super::installed_root(&foreign).unwrap().is_none());
    assert_eq!(
        super::installed_root(&runtime.join("venv/bin/python")).unwrap(),
        Some(runtime.canonicalize().unwrap()),
    );
}
