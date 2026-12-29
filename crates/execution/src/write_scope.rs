//! Owner-selected filesystem write boundaries. File tools retain the whole
//! user read root; process backends enforce the same boundary on descendants.
use crate::{backends::invalid, ExecutionError, Result, Workspace};
use aros_protocol::{ExecutionRequest, WorkspaceWriteScope};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};
#[cfg(not(windows))]
use std::process::{Command, Stdio};

impl Workspace {
    pub fn with_write_scope(&self, scope: Option<&WorkspaceWriteScope>) -> Result<Self> {
        let mut workspace = self.clone();
        if let Some(scope) = scope {
            let roots = scope
                .roots
                .iter()
                .map(|path| {
                    if path.is_empty() || path.contains(['\\', ':', '\0']) {
                        return Err(ExecutionError::InvalidPath(path.clone()));
                    }
                    let relative = crate::filesystem::checked_relative(path)?;
                    let logical = self.root().join(relative);
                    let canonical = self.resolve_existing(path)?;
                    if logical != canonical || !canonical.is_dir() {
                        return Err(invalid(
                            "write_scope roots must be existing directories without symbolic links",
                        ));
                    }
                    self.check_write_path(&canonical)?;
                    Ok(canonical)
                })
                .collect::<Result<Vec<_>>>()?;
            workspace.write_directories = std::sync::Arc::new(
                roots.iter()
                    .map(|root| Ok((root.clone(), std::sync::Arc::new(self.open_directory(root)?))))
                    .collect::<Result<Vec<_>>>()?,
            );
            workspace.write_roots = Some(roots);
        }
        Ok(workspace)
    }

    /// Validate before any directory creation, following existing ancestors so
    /// links cannot turn a lexical child into an out-of-scope mutation.
    pub(crate) fn check_write_path(&self, path: &Path) -> Result<()> {
        let Some(roots) = &self.write_roots else {
            return Ok(());
        };
        let mut ancestor = path;
        let mut suffix = Vec::new();
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    suffix.push(
                        ancestor
                            .file_name()
                            .ok_or_else(|| invalid("invalid write path"))?,
                    );
                    ancestor = ancestor
                        .parent()
                        .ok_or_else(|| invalid("invalid write path"))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let mut canonical = fs::canonicalize(ancestor)?;
        for part in suffix.iter().rev() {
            canonical.push(part);
        }
        if roots.iter().any(|root| canonical.starts_with(root)) {
            Ok(())
        } else {
            Err(ExecutionError::WriteScope(crate::workspace_uri(
                &path
                    .strip_prefix(self.root())
                    .unwrap_or(path)
                    .to_string_lossy(),
            )))
        }
    }

    pub(crate) fn scoped_argv_with_env(
        &self,
        command: &[String],
        environment: &mut std::collections::BTreeMap<String, String>,
        terminal: bool,
    ) -> Result<Vec<String>> {
        prepare_environment(self, environment)?;
        #[allow(unused_mut)]
        let mut argv = self.scoped_argv(command, terminal)?;
        #[cfg(target_os = "linux")]
        if self.write_roots.is_some() || self.has_process_boundary() {
            let end = argv
                .iter()
                .position(|arg| arg == "--")
                .expect("sandbox command boundary");
            let values = std::mem::take(environment)
                .into_iter()
                .flat_map(|(name, value)| ["--setenv".into(), name, value]);
            argv.splice(end..end, values);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = environment;
        Ok(argv)
    }

    pub(crate) fn scoped_argv(&self, command: &[String], terminal: bool) -> Result<Vec<String>> {
        if self.has_process_boundary() {
            if let Some(roots) = &self.write_roots {
                validate_write_tree(roots)?;
            }
            return crate::process_boundary::argv(self, command, terminal);
        }
        match &self.write_roots {
            None => Ok(command.to_vec()),
            Some(roots) => {
                validate_write_tree(roots)?;
                local_argv(self.root(), roots, command, terminal)
            }
        }
    }
}

/// A writable hard link aliases the same inode even through a read-only mount.
/// Reject already shared inodes before exposing the tree to a process. Links
/// whose entire set of names is inside the allowed roots remain valid.
pub(crate) fn validate_write_tree(roots: &[PathBuf]) -> Result<()> {
    #[cfg(any(unix, windows))]
    return scan_write_roots(roots, inspect_entry);
    #[cfg(not(any(unix, windows)))]
    Ok(())
}

#[cfg(any(unix, windows))]
fn inspect_entry(child: &fs::DirEntry, pending: &mut Vec<PathBuf>) -> Result<Option<(u64, u64, u64)>> {
    let path = child.path();
    #[cfg(unix)]
    let metadata = fs::symlink_metadata(&path)?;
    #[cfg(windows)]
    let metadata = child.metadata()?;
    if metadata.is_dir() {
        pending.push(path);
    } else if metadata.is_file() {
        return file_identity(&path, &metadata).map(Some);
    }
    Ok(None)
}

#[cfg(any(unix, windows))]
fn scan_write_roots(
    roots: &[PathBuf],
    mut inspect: impl FnMut(&fs::DirEntry, &mut Vec<PathBuf>) -> Result<Option<(u64, u64, u64)>>,
) -> Result<()> {
    use std::collections::{BTreeSet, HashMap, HashSet};
    let mut recount: Option<(PathBuf, HashSet<std::ffi::OsString>)> = None;
    'scan: loop {
        let mut pending = roots.to_vec();
        let mut seen = BTreeSet::new();
        let mut links = HashMap::new();
        while let Some(directory) = pending.pop() {
            if !seen.insert(directory.clone()) {
                continue;
            }
            if !fs::symlink_metadata(&directory)?.is_dir() {
                return Err(invalid("write_scope directory changed during inspection"));
            }
            // Only queue subdirectories. A temporary file may be gone by the
            // time the last entry of a large directory has been read.
            let mut listing = fs::read_dir(&directory)?.fuse();
            let mut scanned = Vec::new();
            let mut later = Vec::new();
            while let Some(child) = listing.next().transpose()?.or_else(|| later.pop()) {
                // Windows buffers a batch of directory entries. On a recount,
                // open new names before probing the rest of that batch.
                if let Some((dir, known)) = &mut recount {
                    if cfg!(windows) && directory == *dir && known.remove(&child.file_name()) {
                        later.push(child);
                        continue;
                    }
                }
                match inspect(&child, &mut pending) {
                    Ok(Some((device, inode, count))) if count > 1 => {
                        let (total, names) = links.entry((device, inode))
                            .or_insert_with(|| (count, BTreeSet::new()));
                        *total = (*total).max(count);
                        names.insert(child.path());
                    }
                    Ok(_) => {}
                    // Recount a renamed entry at its new location, even if
                    // the destination directory was already visited.
                    Err(ExecutionError::Io(e)) if recount.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
                        if cfg!(windows) {
                            for rest in listing {
                                scanned.push(rest?.file_name());
                            }
                        }
                        recount = Some((directory, scanned.into_iter().collect()));
                        continue 'scan;
                    }
                    Err(error) => return Err(error),
                }
                if cfg!(windows) && recount.is_none() {
                    scanned.push(child.file_name());
                }
            }
        }
        if links.values().any(|(count, names)| *count > names.len() as u64) {
            return Err(invalid("write_scope contains a file hard-linked outside its roots; copy the file into the writable tree before process execution"));
        }
        return Ok(());
    }
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn a_renamed_entry_is_checked_at_its_new_location_before_launch() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("branch");
    let source = temp.path().join("input");
    fs::create_dir(&dir).unwrap();
    fs::write(&source, b"data").unwrap();
    let staging = dir.join("pending");
    for shared in [false, true] {
        if shared {
            fs::hard_link(&source, &staging).unwrap();
        } else {
            fs::write(&staging, b"one").unwrap();
        }
        let result = scan_write_roots(std::slice::from_ref(&dir), |entry, pending| {
            if entry.path() == staging {
                fs::rename(&staging, dir.join(if shared { "linked" } else { "published" }))?;
            }
            inspect_entry(entry, pending)
        });
        if shared {
            assert!(result.unwrap_err().to_string().contains("hard-linked outside"));
        } else {
            result.unwrap();
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn recount_inspects_replacements_even_when_the_name_was_already_seen() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("original");
    let folder = temp.path().join("output");
    fs::create_dir(&folder).unwrap();
    fs::write(&source, b"original").unwrap();
    for name in ["left", "right"] {
        fs::write(folder.join(name), b"local").unwrap();
    }
    let mut checked = None;
    let result = scan_write_roots(&[folder], |entry, pending| {
        let current = entry.path();
        match &checked {
            None => checked = Some(current),
            Some(previous) if previous != &current => {
                fs::remove_file(&current)?;
                fs::hard_link(&source, &current)?;
                fs::rename(&current, previous)?;
            }
            _ => {}
        }
        inspect_entry(entry, pending)
    });
    assert!(result.unwrap_err().to_string().contains("hard-linked outside"));
}

#[cfg(unix)]
fn file_identity(_path: &Path, metadata: &fs::Metadata) -> Result<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino(), metadata.nlink()))
}

#[cfg(windows)]
fn file_identity(path: &Path, listed: &fs::Metadata) -> Result<(u64, u64, u64)> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = fs::File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // Use the opened object to check for a type change. Some regular
    // files also carry a reparse tag.
    let attributes = info.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0
        || (attributes ^ listed.file_attributes()) & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && !file.metadata()?.is_file())
    {
        return Err(invalid("write_scope entry changed type before launch"));
    }
    Ok((
        info.dwVolumeSerialNumber as u64,
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        info.nNumberOfLinks as u64,
    ))
}

/// Probe the actual launcher, not just the presence of its executable. The
/// request still fails closed if namespace/sandbox setup later becomes invalid.
pub(crate) fn local_supported() -> bool {
    local_support().is_ok()
}

pub(crate) fn local_support() -> &'static std::result::Result<(), String> {
    static SUPPORTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    SUPPORTED.get_or_init(|| {
        #[cfg(windows)]
        {
            crate::ensure_filesystem_access(crate::ExternalAccess::Read)
                .map_err(|error| error.to_string())
        }
        #[cfg(not(windows))]
        {
            let probe = vec!["/usr/bin/true".into()];
            let argv = local_argv(Path::new("."), &[], &probe, false)
                .map_err(|error| error.to_string())?;
            let output = Command::new(&argv[0])
                .args(&argv[1..])
                .env_clear()
                .envs(crate::process::base_environment(Path::new(".")))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .map_err(|error| format!("{}: {error}", argv[0]))?;
            if output.status.success() {
                Ok(())
            } else {
                let detail: String = String::from_utf8_lossy(&output.stderr)
                    .chars().take(2000).collect();
                Err(format!("{}: {} {}", argv[0], output.status, detail.trim()))
            }
        }
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn bubblewrap() -> Result<Vec<String>> {
    static LAUNCHER: OnceLock<Option<Vec<String>>> = OnceLock::new();
    let launcher = LAUNCHER
        .get_or_init(|| {
            let current = std::env::current_exe().ok()?;
            let directory = current.parent()?.parent()?.join("libexec/bubblewrap");
            if directory.is_dir() {
                let loader = directory.join("ld.so");
                let binary = directory.join("bwrap");
                return (loader.is_file() && binary.is_file()).then(|| {
                    vec![
                        loader.to_string_lossy().into_owned(),
                        "--library-path".into(),
                        directory.join("lib").to_string_lossy().into_owned(),
                        binary.to_string_lossy().into_owned(),
                    ]
                });
            }
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|path| path.join("bwrap"))
                    .find(|path| path.is_file())
                    .and_then(|path| fs::canonicalize(path).ok())
                    .map(|path| vec![path.to_string_lossy().into_owned()])
            })
        })
        .as_ref()
        .ok_or(ExecutionError::Unsupported(
            "filesystem write_scope requires the packaged Bubblewrap component",
        ))?;
    Ok(launcher.clone())
}

#[cfg(target_os = "linux")]
fn local_argv(_read_root: &Path, roots: &[PathBuf], command: &[String], _terminal: bool) -> Result<Vec<String>> {
    let mut argv = bubblewrap()?;
    argv.extend([
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--unshare-pid".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--die-with-parent".into(),
        "--cap-drop".into(),
        "ALL".into(),
    ]);
    for entry in fs::read_dir("/dev")? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("nvidia") || name == "dri" || name == "kfd" {
            let path = entry.path().to_string_lossy().into_owned();
            argv.extend(["--dev-bind".into(), path.clone(), path]);
        }
    }
    for root in roots {
        argv.extend([
            "--bind".into(),
            root.to_string_lossy().into_owned(),
            root.to_string_lossy().into_owned(),
        ]);
    }
    argv.push("--".into());
    argv.extend_from_slice(command);
    Ok(argv)
}

#[cfg(target_os = "macos")]
fn local_argv(_read_root: &Path, roots: &[PathBuf], command: &[String], _terminal: bool) -> Result<Vec<String>> {
    // Seatbelt restrictions are inherited across fork/exec. Network and reads
    // keep their previous semantics; only filesystem writes are narrowed.
    let mut profile = "(version 1) (allow default) (deny file-write*) (allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\"))".to_owned();
    for root in roots {
        let value = root
            .to_str()
            .ok_or_else(|| invalid("sandbox paths must be UTF-8"))?;
        profile.push_str(&format!(
            " (allow file-write* (subpath {}))",
            serde_json::to_string(value)?
        ));
    }
    let mut argv = vec!["/usr/bin/sandbox-exec".into(), "-p".into(), profile];
    argv.extend_from_slice(command);
    Ok(argv)
}

#[cfg(windows)]
fn local_argv(read_root: &Path, roots: &[PathBuf], command: &[String], terminal: bool) -> Result<Vec<String>> {
    windows_argv(&crate::platform::psec_read_roots(read_root)?, roots, &[], command, terminal)
}

#[cfg(windows)]
pub(crate) fn windows_argv(read_roots: &[PathBuf], roots: &[PathBuf], denied_roots: &[PathBuf], command: &[String], terminal: bool) -> Result<Vec<String>> {
    let read_roots: Vec<_> = read_roots.iter().filter(|path| !roots.contains(path)).collect();
    let current = std::env::current_exe()?;
    let program = std::env::var_os("AROS_EXECUTION_SUPERVISOR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let sibling = current.with_file_name("aros-execution-supervisor.exe");
            if sibling.is_file() {
                sibling
            } else if current.parent().is_some_and(|path| path.ends_with("deps")) {
                current
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("aros-execution-supervisor.exe")
            } else {
                sibling
            }
        });
    if !program.is_file() {
        return Err(ExecutionError::Unsupported(
            "Windows write_scope requires the installed aros-execution-supervisor launcher",
        ));
    }
    let mut argv = vec![
        fs::canonicalize(program)?.to_string_lossy().into_owned(),
        "--psec-write-scope".into(),
        serde_json::json!({
            "read_roots": read_roots,
            "write_roots": roots,
            "denied_roots": denied_roots,
            "terminal": terminal,
        }).to_string(),
        "--".into(),
    ];
    argv.extend_from_slice(command);
    Ok(argv)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn local_argv(_read_root: &Path, _roots: &[PathBuf], _command: &[String], _terminal: bool) -> Result<Vec<String>> {
    Err(ExecutionError::Unsupported(
        "filesystem write_scope on this local platform",
    ))
}

pub(crate) fn validate_request(
    executor: &crate::LocalExecutor,
    request: &ExecutionRequest,
    backend: &crate::BackendConfig,
) -> Result<()> {
    let Some(scope) = &request.write_scope else {
        return Ok(());
    };
    match backend {
        crate::BackendConfig::Local { .. } if !local_supported() => {
            return Err(invalid(&format!(
                "filesystem write_scope native sandbox unavailable: {}",
                local_support().as_ref().unwrap_err(),
            )))
        }
        crate::BackendConfig::Ssh { .. } => {
            return Err(ExecutionError::Unsupported(
                "SSH filesystem write_scope; select a backend advertising write_scope support",
            ))
        }
        _ => {}
    }
    let scoped = executor.workspace().with_write_scope(Some(scope))?;
    if let Some(environment_scope) = &request.environment_scope {
        scoped.check_write_path(&executor.execution_directory_path(backend, environment_scope)?)?;
    }
    Ok(())
}

pub(crate) fn prepare_request(
    workspace: &Workspace,
    request: &ExecutionRequest,
) -> Result<ExecutionRequest> {
    let scoped = workspace.with_write_scope(request.write_scope.as_ref())?;
    let mut request = request.clone();
    prepare_environment(&scoped, &mut request.env)?;
    Ok(request)
}

fn prepare_environment(
    workspace: &Workspace,
    environment: &mut std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let state = match &workspace.write_roots {
        Some(roots) => {
            let Some(root) = roots.first() else {
                return Ok(());
            };
            let relative = root
                .strip_prefix(workspace.root())
                .map_err(|_| invalid("process state is outside its workspace"))?;
            relative
                .join(".aros/process-state")
                .to_string_lossy()
                .replace('\\', "/")
        }
        None if workspace.process_policy.filesystem != crate::FilesystemPolicy::Unrestricted => {
            "System/cache/process".into()
        }
        None => return Ok(()),
    };
    for (name, child) in [
        ("HOME", "home"),
        ("USERPROFILE", "home"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_STATE_HOME", "state"),
        ("TMPDIR", "tmp"),
        ("TMP", "tmp"),
        ("TEMP", "tmp"),
    ] {
        set_process_directory(workspace, environment, &state, name, child)?;
    }
    #[cfg(windows)]
    for (name, child) in [("LOCALAPPDATA", "data"), ("APPDATA", "config")] {
        set_process_directory(workspace, environment, &state, name, child)?;
    }
    Ok(())
}

fn set_process_directory(
    workspace: &Workspace,
    environment: &mut std::collections::BTreeMap<String, String>,
    state: &str,
    name: &str,
    child: &str,
) -> Result<()> {
    if environment.keys().any(|key| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case(name)
        } else {
            key == name
        }
    }) {
        return Ok(());
    }
    let path = if workspace.write_roots.is_none() && matches!(name, "HOME" | "USERPROFILE") {
        workspace.root().to_owned()
    } else {
        workspace.ensure_directory(&format!("{state}/{child}"))?
    };
    environment.insert(
        name.into(),
        crate::platform::command_path(&path)
            .to_string_lossy()
            .into_owned(),
    );
    Ok(())
}
