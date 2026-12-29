pub(super) const MARKER: &str = "bin/origo";

pub(super) fn matches(receipt: &std::path::Path) -> std::io::Result<bool> {
    Ok(receipt.is_file())
}
