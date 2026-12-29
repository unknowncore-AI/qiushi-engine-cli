use super::{
    config::{self, Config},
    observe, runtime, Result,
};
use aros_protocol::ServiceReceipt;
use std::{
    env,
    path::{Path, PathBuf},
};

pub(super) const HOST: &str = "ORIGO_HOST";
pub(super) const PERSONAL_USER_ID: &str = "ORIGO_PERSONAL_USER_ID";
pub(super) const HOST_BINARY: &str = "ORIGO_HOST_BINARY";
pub(super) const EXECUTION_SUPERVISOR: &str = "ORIGO_EXECUTION_SUPERVISOR";
pub(super) const PYTHON: &str = "ORIGO_PYTHON";
pub(super) const RESEARCH_ROOT: &str = "ORIGO_RESEARCH_ROOT";
pub(super) const UNIVERSE_BINARY: &str = "ORIGO_UNIVERSE_BINARY";
pub(super) const WORKSPACE_UNAVAILABLE: &str =
    "Cannot access the saved workspace. Check the mount and permissions before starting.";

#[derive(clap::Args, Default)]
pub(super) struct Installation {
    /// Qiushi Engine CLI installation directory.
    #[arg(long)]
    pub runtime: Option<PathBuf>,
    #[arg(skip)]
    automatic: bool,
}

impl Installation {
    pub fn requested_web_root(&self) -> Option<&PathBuf> {
        None
    }

    pub fn assets(
        &self,
        _: Option<&runtime::Runtime>,
        old: Option<&Config>,
    ) -> Result<Option<PathBuf>> {
        if self.automatic && old.is_some_and(Config::requires_origo) {
            return Err("This workspace uses an Origo service. Start it with Origo Desktop or aros service up before connecting.".into());
        }
        Ok(old.and_then(|c| c.web_root.clone()))
    }

    pub fn on_ready(&self, _: &ServiceReceipt) {}
}

impl Config {
    fn requires_origo(&self) -> bool {
        self.web_root.is_some()
            || self
                .runtime_root
                .as_ref()
                .is_some_and(|root| root.join("runtime.json").is_file())
    }

    pub(super) fn served_web_root(&self) -> Option<&Path> {
        None
    }
}

pub(super) fn research_home() -> Result<Option<PathBuf>> {
    Ok(None)
}

pub(super) fn associated_workspace(_: &Path) -> Result<Option<PathBuf>> {
    Ok(None)
}

pub(super) fn selected_data_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(std::path::absolute(path)?);
    }
    let xdg = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    if let Some(root) = xdg.as_ref().filter(|path| path.is_absolute()) {
        return Ok(root.join("origo-cli"));
    }
    let default = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|home| home.join(".local/state/origo-cli"));
    if let Some(relative) = xdg {
        let old = std::path::absolute(relative.join("origo-cli"))?;
        if old.join("service/config.json").try_exists()?
            || old.join(aros_state_layout::RELOCATION_FILE).try_exists()?
        {
            if default.as_deref().map(directory).transpose()? != Some(directory(&old)?) {
                return Err(format!(
                    "Found earlier research data at {}. Use --data-dir with this path or set XDG_STATE_HOME to an absolute directory.",
                    old.display()
                ).into());
            }
        } else {
            super::Binding::selected(&old, &[])?.verify(&old, None)?;
        }
    }
    default.ok_or_else(|| "Set --data-dir to store research state.".into())
}

pub(super) fn directory(path: &Path) -> Result<PathBuf> {
    config::directory_location(path)?
        .ok_or_else(|| format!("Could not open the parent directory of {}", path.display()).into())
}

pub(crate) fn local_host(data_dir: Option<&Path>) -> Result<(String, PathBuf)> {
    let selected = selected_data_dir(data_dir)?;
    let (root, binding) = super::local_data(&selected)?;
    let current = observe(&root)?;
    let ready = if current.state == "ready" {
        current
    } else {
        super::up(
            &root,
            binding,
            &super::UpArgs {
                installation: Installation {
                    automatic: true,
                    ..Default::default()
                },
                startup_timeout: 60,
                ..Default::default()
            },
        )?
    };
    if ready.state != "ready" {
        return Err(ready
            .error
            .map(|err| err.message)
            .unwrap_or_else(|| format!("Research service is {}", ready.state))
            .into());
    }
    ready
        .host_url
        .map(|url| (url, selected))
        .ok_or_else(|| "Local research address is missing".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_start_does_not_replace_a_desktop_installation() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "instance_id":"one", "data_dir":"data", "workspace":"home",
            "host_binary":"host", "python":"python", "python_paths":[],
            "host_port":0, "research_port":0, "startup_timeout_secs":60
        }))
        .unwrap();
        let local = Installation {
            automatic: true,
            ..Default::default()
        };
        assert!(local.assets(None, Some(&config)).unwrap().is_none());
        config.web_root = Some("web".into());
        assert!(local.assets(None, Some(&config)).is_err());
        assert_eq!(
            Installation::default().assets(None, Some(&config)).unwrap(),
            config.web_root
        );
    }
}
