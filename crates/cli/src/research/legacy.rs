//! Thin consumer of Research-owned legacy continuation; no source migration logic.
use super::{display, print, ResearchApi, Result};
use serde_json::Value;
use std::{fs::File, path::Path};

pub(super) fn continue_v08(
    api: &ResearchApi,
    request_file: &Path,
    output_json: bool,
) -> Result<()> {
    if api.shared.is_some() {
        return Err("v08 continuation has no shared-project route; connect to the destination account's Host without shared-project flags".into());
    }
    let request: Value = serde_json::from_reader(File::open(request_file)?)?;
    let command_id = request
        .get("command_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or("The continuation JSON request must contain its explicit command_id; retain that identity when retrying")?
        .to_owned();
    let receipt = api.command(
        &["legacy", "v08", "continuation"],
        request,
        Some(command_id),
    )?;
    print(&receipt, output_json, |value| {
        format!(
            "{}\n{}",
            display::record(
                value,
                &[
                    "id",
                    "status",
                    "working_directory",
                    "max_steps",
                    "max_total_tokens"
                ]
            ),
            display::record(
                &value["migration"],
                &["source_identity", "native_activation"]
            ),
        )
    })
}
