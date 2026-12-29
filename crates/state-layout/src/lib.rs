use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, String>;

pub const RELOCATION_FILE: &str = ".control-state-relocation.json";
pub const CONTROL_DIRECTORIES: [&str; 4] = ["host", "research", "client", "service"];

const PRIVATE_STATE: &str = ".aros/state";
const NESTED_STATE: &str = "Research/System/state";

pub fn research_state_directory(home: &Path) -> PathBuf {
    let private = home.join(PRIVATE_STATE);
    let existing = home.join(NESTED_STATE);
    if private.is_dir() || !existing.is_dir() {
        private
    } else {
        existing
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
pub struct ResearchHome {
    format_version: u32,
    pub home: PathBuf,
    pub data_dir: Option<PathBuf>,
    pub workspace_identity: Option<String>,
}

impl ResearchHome {
    pub fn read(root: &Path) -> Result<Option<Self>> {
        let bytes = match fs::read(root.join("research-home.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let record: Self = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if record.format_version != 1 || !record.home.is_absolute() {
            return Err("Research home must use format version 1 and an absolute directory".into());
        }
        if record.data_dir.as_deref().is_some_and(|path| {
            path != Path::new(PRIVATE_STATE) && path != Path::new(NESTED_STATE)
        }) {
            return Err("Unknown control-state directory in research-home.json".into());
        }
        Ok(Some(record))
    }

    pub fn state_dir(&self) -> PathBuf {
        match &self.data_dir {
            Some(relative) => self.home.join(relative),
            None => research_state_directory(&self.home),
        }
    }

    pub fn resolve(root: &Path, home: Option<&Self>) -> Result<PathBuf> {
        let data_dir = resolve_state_directory(root)?;
        if let Some(expected) = home.and_then(|record| record.workspace_identity.as_deref()) {
            workspace_identity(&data_dir, Some(expected))?;
        }
        Ok(data_dir)
    }

    pub fn relocation_source(root: &Path, home: Option<&Self>) -> Result<PathBuf> {
        if let Some(expected) = home.and_then(|record| record.workspace_identity.as_deref()) {
            let moving = read_relocation(root)?;
            let mut owner = root;
            if let Some(record) = &moving {
                if !root.join("service/config.json").try_exists().map_err(|e| e.to_string())? {
                    owner = if root == record.source { &record.destination } else { &record.source };
                }
            }
            workspace_identity(owner, Some(expected))?;
        }
        Ok(root.to_owned())
    }
}

pub fn workspace_identity(directory: &Path, expected: Option<&str>) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Service {
        workspace_identity: Option<String>,
    }

    let path = directory.join("service/config.json");
    let identity = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Service>(&bytes)
            .map_err(|error| format!("Reading {}: {error}", path.display()))?
            .workspace_identity,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Reading {}: {error}", path.display())),
    };
    if expected.is_some() && identity.as_deref() != expected {
        return Err(format!(
            "Cannot reopen the saved research space with the control state at {}. Reconnect its original storage or choose a different research home.",
            directory.display()
        ));
    }
    Ok(identity)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StateRelocation {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub workspace: PathBuf,
    pub instance_id: String,
    pub complete: bool,
}

impl StateRelocation {
    pub fn same_owner(&self, other: &Self) -> bool {
        self.source == other.source
            && self.destination == other.destination
            && self.workspace == other.workspace
            && self.instance_id == other.instance_id
    }

    pub fn validate(&self) -> Result<()> {
        if !self.source.is_absolute()
            || !self.destination.is_absolute()
            || !self.workspace.is_absolute()
            || self.instance_id.is_empty()
            || self.destination.starts_with(&self.source)
            || self.source.starts_with(&self.destination)
            || self.destination.starts_with(&self.workspace)
            || self.workspace.starts_with(&self.destination)
        {
            return Err("Control state relocation has overlapping or invalid directories".into());
        }
        Ok(())
    }
}

pub fn read_relocation(root: &Path) -> Result<Option<StateRelocation>> {
    match fs::read(root.join(RELOCATION_FILE)) {
        Ok(bytes) => {
            let record: StateRelocation =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            record.validate()?;
            if root != record.source && root != record.destination {
                return Err("Control state relocation belongs to another directory".into());
            }
            Ok(Some(record))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub fn resolve_state_directory(root: &Path) -> Result<PathBuf> {
    let actual = if root.exists() {
        fs::canonicalize(root).map_err(|error| error.to_string())?
    } else {
        root.to_owned()
    };
    let Some(record) = read_relocation(&actual)? else {
        return Ok(root.to_owned());
    };
    let target = read_relocation(&record.destination)?
        .filter(|target| record.same_owner(target))
        .ok_or("Control state relocation is incomplete; repeat the original service relocate-state command")?;
    if !target.complete {
        return Err(format!(
            "Control state relocation is incomplete; run aros --data-dir \"{}\" service relocate-state --destination \"{}\"",
            record.source.display(), record.destination.display()
        ));
    }
    let source =
        fs::canonicalize(record.source.join("service")).map_err(|error| error.to_string())?;
    let destination =
        fs::canonicalize(record.destination.join("service")).map_err(|error| error.to_string())?;
    if source != destination {
        return Err("The old service directory no longer points to its relocated owner".into());
    }
    Ok(record.destination)
}

pub fn ensure_control_state_available(directory: &Path) -> Result<()> {
    let mut existing = directory;
    let mut missing = Vec::new();
    let mut actual = loop {
        match fs::canonicalize(existing) {
            Ok(path) => break path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing.file_name().ok_or("Invalid control-state path")?);
                existing = existing.parent().filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
            }
            Err(error) => return Err(error.to_string()),
        }
    };
    for part in missing.into_iter().rev() {
        actual.push(part);
    }
    for root in actual.ancestors() {
        if read_relocation(root)?.is_some() {
            let destination = resolve_state_directory(root)?;
            if !actual.starts_with(&destination) {
                return Err(format!("Control state moved; use {}", destination.display()));
            }
            break;
        }
    }
    Ok(())
}
