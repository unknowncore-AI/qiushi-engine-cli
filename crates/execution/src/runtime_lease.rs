//! The installer takes the exclusive side of this same file lock. Service and
//! independent execution owners retain shared leases for their installed code.
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

pub(crate) fn installed_root(path: &Path) -> io::Result<Option<PathBuf>> {
    let path = std::path::absolute(path)?;
    if let Some(root) = installation_in_ancestors(&path)? {
        return Ok(Some(root));
    }
    for candidate in path.parent().into_iter().chain([path.as_path()]) {
        let resolved = match candidate.canonicalize() {
            Ok(resolved) if resolved != candidate => resolved,
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(root) = installation_in_ancestors(&resolved)? {
            return Ok(Some(root));
        }
    }
    Ok(None)
}

mod installation;

fn installation_in_ancestors(path: &Path) -> io::Result<Option<PathBuf>> {
    for root in path.ancestors() {
        if installation::matches(root)? {
            return root.canonicalize().map(Some);
        }
    }
    Ok(None)
}

pub fn lease_installed_runtimes<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> io::Result<Vec<File>> {
    let mut roots = BTreeSet::new();
    for path in paths {
        if let Some(root) = installed_root(path)? {
            roots.insert(root);
        }
    }
    roots.iter().map(|root| lease_runtime(root)).collect()
}

// A supervisor can outlive the Host and run from a different installation.
// Hand off both roots so it can lock the same installations before acknowledging.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SupervisorRuntimes {
    #[serde(default)]
    runtime_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supervisor_runtime_root: Option<PathBuf>,
}

impl SupervisorRuntimes {
    pub(crate) fn for_program(program: &Path) -> io::Result<Self> {
        let root = std::env::var_os("AROS_RUNTIME_ROOT")
            .map(std::fs::canonicalize)
            .transpose()?;
        Self::resolve(root, program)
    }

    fn resolve(root: Option<PathBuf>, program: &Path) -> io::Result<Self> {
        let (runtime_root, supervisor_runtime_root) = match root {
            None => (installed_root(program)?, None),
            Some(root) if program.parent() == Some(root.join("bin").as_path()) => {
                (Some(root), None)
            }
            Some(root) => {
                let other = installed_root(program)?.filter(|other| *other != root);
                (Some(root), other)
            }
        };
        Ok(Self {
            runtime_root,
            supervisor_runtime_root,
        })
    }

    pub(crate) fn lease(&self) -> io::Result<Vec<File>> {
        let mut roots = [
            self.runtime_root.as_deref(),
            self.supervisor_runtime_root.as_deref(),
        ];
        roots.sort_unstable();
        roots.into_iter().flatten().map(lease_runtime).collect()
    }
}

pub fn lease_runtime(root: &Path) -> io::Result<File> {
    let path = root.join(".use.lock");
    // Installed code can be mounted read-only in a research process. Both flock
    // and Windows LockFileEx accept a read handle for this shared lease; only
    // the installation owner needs write access when creating the lock file.
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?,
        Err(error) => return Err(error),
    };
    fs2::FileExt::try_lock_shared(&file).map_err(|error| {
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "This Runtime is being removed or updated",
            )
        } else {
            error
        }
    })?;
    if !installation::matches(root)? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The selected Runtime is no longer installed",
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECEIPT: &str =
        r#"{"format_version":1,"python":"python","universe":"universe","id":"demo","root":"."}"#;

    #[test]
    fn only_complete_installations_own_leases() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path();
        let cli = outer.join("share/origo-cli");
        for root in [outer, cli.as_path()] {
            std::fs::create_dir_all(root.join("bin")).unwrap();
            std::fs::write(root.join("bin/origo"), []).unwrap();
        }
        let foreign = outer.join("share/python/bin/python");
        assert_eq!(installed_root(&foreign).unwrap(), None);
        let supervisor = cli.join("bin/aros-execution-supervisor");
        std::fs::write(&supervisor, []).unwrap();
        let python = cli.join("venv/bin/python");
        assert_eq!(
            installed_root(&python).unwrap(),
            Some(cli.canonicalize().unwrap())
        );
        assert_eq!(
            lease_installed_runtimes([&supervisor, &python])
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_file(&supervisor).unwrap();
        assert_eq!(
            lease_runtime(&cli).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let receipt = outer.join("runtime.json");
        std::fs::write(&receipt, RECEIPT).unwrap();
        assert_eq!(
            installed_root(&foreign).unwrap(),
            Some(outer.canonicalize().unwrap())
        );
        std::fs::write(receipt, "{}").unwrap();
        assert_eq!(installed_root(&foreign).unwrap(), None);
        assert_eq!(
            lease_runtime(outer).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn supervisor_handoff_preserves_both_installations_and_single_root_records() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let app = base.join("z-app");
        let cli = base.join("a-cli");
        let program = cli.join("bin/aros-execution-supervisor");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("runtime.json"), RECEIPT).unwrap();
        std::fs::create_dir_all(cli.join("bin")).unwrap();
        std::fs::write(cli.join("bin/origo"), []).unwrap();
        std::fs::write(&program, []).unwrap();

        let resolve =
            |program: &Path| SupervisorRuntimes::resolve(Some(app.clone()), program).unwrap();
        let single = serde_json::json!({"runtime_root": app});
        let legacy: SupervisorRuntimes = serde_json::from_value(single.clone()).unwrap();
        assert_eq!(legacy.lease().unwrap().len(), 1);
        for path in [app.join("bin/supervisor"), base.join("dev/supervisor")] {
            assert_eq!(serde_json::to_value(resolve(&path)).unwrap(), single);
        }
        let uninstalled = SupervisorRuntimes::resolve(None, &base.join("dev/supervisor")).unwrap();
        assert!(uninstalled.lease().unwrap().is_empty());

        let record = serde_json::to_value(resolve(&program)).unwrap();
        let detached: SupervisorRuntimes = serde_json::from_value(record).unwrap();
        let app_lock = File::open(app.join(".use.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&app_lock).unwrap();
        assert_eq!(
            detached.lease().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        // The earlier root must be released if the second installer is busy.
        let cli_lock = File::open(cli.join(".use.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&cli_lock).unwrap();
        fs2::FileExt::unlock(&cli_lock).unwrap();
        fs2::FileExt::unlock(&app_lock).unwrap();
        let leases = detached.lease().unwrap();
        assert_eq!(leases.len(), 2);
        for lock in [&app_lock, &cli_lock] {
            assert!(fs2::FileExt::try_lock_exclusive(lock).is_err());
        }
        drop(leases);
        std::fs::remove_file(program).unwrap();
        assert_eq!(
            detached.lease().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn existing_readonly_lock_keeps_the_same_installer_exclusion() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("runtime.json"), RECEIPT).unwrap();
        // Writable installation owners can still create an absent lock.
        drop(lease_runtime(root.path()).unwrap());
        let path = root.path().join(".use.lock");
        let installer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let original = std::fs::metadata(&path).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        let lease = lease_runtime(root.path());
        std::fs::set_permissions(&path, original).unwrap();
        let lease = lease.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(
            fs2::FileExt::try_lock_exclusive(&installer)
                .unwrap_err()
                .raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        drop(lease);
        fs2::FileExt::try_lock_exclusive(&installer).unwrap();
        assert_eq!(
            lease_runtime(root.path()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
