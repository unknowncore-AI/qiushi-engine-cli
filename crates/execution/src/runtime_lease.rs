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
