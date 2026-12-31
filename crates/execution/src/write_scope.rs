//! Owner-selected filesystem write boundaries. File tools retain the whole
//! user read root; process backends enforce the same boundary on descendants.
use crate::{backends::invalid, ExecutionError, Result, Workspace};
use aros_protocol::{ExecutionRequest, WorkspaceWriteScope};
use std::{
    fs,
    path::{Path, PathBuf},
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
    return scan_write_roots(roots, file_identity);
    #[cfg(not(any(unix, windows)))]
    Ok(())
}

#[cfg(any(unix, windows))]
fn scan_write_roots(
    roots: &[PathBuf],
    mut identify: impl FnMut(&Path, &fs::Metadata) -> Result<(u64, u64, u64)>,
) -> Result<()> {
    use std::collections::{BTreeSet, HashMap, HashSet};
    let mut retry: Option<(PathBuf, HashSet<std::ffi::OsString>)> = None;
    'scan: loop {
        let mut pending = roots.to_vec();
        let mut seen = BTreeSet::new();
        let mut inodes = HashMap::new();
        while let Some(dir) = pending.pop() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Err(invalid("write_scope directory changed during inspection"));
            }
            // Inspect each file as it is listed. Queuing every name first leaves
            // short-lived files stale while the rest of the directory is read.
            let mut entries = fs::read_dir(&dir)?.fuse();
            let mut visited = Vec::new();
            let mut deferred = Vec::new();
            while let Some(entry) = entries.next().transpose()?.or_else(|| deferred.pop()) {
                if let Some((failed, prior)) = retry.as_mut().filter(|_| cfg!(windows)) {
                    if *failed == dir && prior.remove(&entry.file_name()) {
                        deferred.push(entry);
                        continue;
                    }
                }
                let path = entry.path();
                let identity = (|| {
                    let metadata = if cfg!(windows) {
                        entry.metadata()?
                    } else {
                        fs::symlink_metadata(&path)?
                    };
                    if metadata.is_dir() {
                        pending.push(path.clone());
                    } else if metadata.is_file() {
                        return identify(&path, &metadata).map(Some);
                    }
                    Ok(None)
                })();
                match identity {
                    Ok(Some((device, inode, links))) if links > 1 => {
                        let (count, names) = inodes.entry((device, inode))
                            .or_insert_with(|| (links, BTreeSet::new()));
                        *count = (*count).max(links);
                        names.insert(path);
                    }
                    // A rename can move a hard link to a previously visited
                    // directory. Recount from the roots once, never skip it.
                    Err(ExecutionError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                        if retry.is_none() {
                            // On the recount inspect new names and the missing
                            // name first. Stable names still need fresh handles
                            // because a rename can replace an existing file.
                            if cfg!(windows) {
                                for other in entries {
                                    visited.push(other?.file_name());
                                }
                            }
                            retry = Some((dir, visited.into_iter().collect()));
                            continue 'scan;
                        }
                        if !cfg!(windows) {
                            return Err(e.into());
                        }
                        let name = roots.iter().find_map(|r| path.strip_prefix(r).ok()).unwrap_or(&path);
                        return Err(std::io::Error::new(e.kind(), format!(
                            "write_scope entry changed before launch: {}: {e}", name.display()
                        )).into());
                    }
                    Err(error) => return Err(error),
                    _ => {}
                }
                if cfg!(windows) && retry.is_none() {
                    visited.push(entry.file_name());
                }
            }
        }
        if inodes.values().any(|(links, names)| *links > names.len() as u64) {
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
        let result = scan_write_roots(std::slice::from_ref(&dir), |path, metadata| {
            if path == staging {
                fs::rename(path, dir.join(if shared { "linked" } else { "published" }))?;
                fs::symlink_metadata(path)?;
            }
            file_identity(path, metadata)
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
fn replacing_an_already_visited_name_must_recount_its_links() {
    for separate in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("outside");
        fs::write(&source, b"original").unwrap();
        let mut roots = vec![root.path().join("branch")];
        if separate {
            roots.push(root.path().join("other"));
        }
        for dir in &roots {
            fs::create_dir(dir).unwrap();
        }
        fs::write(roots[0].join("one"), b"one").unwrap();
        fs::write(roots.last().unwrap().join("two"), b"two").unwrap();
        let mut first: Option<PathBuf> = None;
        let result = scan_write_roots(&roots, |path, metadata| {
            if let Some(old) = &first {
                if old != path {
                    fs::remove_file(path)?;
                    fs::hard_link(&source, path)?;
                    fs::rename(path, old)?;
                    fs::symlink_metadata(path)?;
                }
            } else {
                first = Some(path.to_owned());
            }
            file_identity(path, metadata)
        });
        assert!(result.unwrap_err().to_string().contains("hard-linked outside"));
    }
}

#[cfg(unix)]
fn file_identity(_path: &Path, metadata: &fs::Metadata) -> Result<(u64, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino(), metadata.nlink()))
}

#[cfg(windows)]
fn file_identity(path: &Path, metadata: &fs::Metadata) -> Result<(u64, u64, u64)> {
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
    // Reparse attributes also occur on regular cloud files. A newly
    // substituted link must not redirect a previously ordinary file.
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
        || (info.dwFileAttributes ^ metadata.file_attributes()) & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && !file.metadata()?.is_file())
    {
        return Err(invalid("write_scope file changed type during inspection"));
    }
    Ok((
        info.dwVolumeSerialNumber as u64,
        ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        info.nNumberOfLinks as u64,
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn local_support(refresh: bool) -> std::result::Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex, OnceLock};

    struct Probe {
        files: Vec<(u64, u64, i64, i64)>,
        result: Arc<OnceLock<std::result::Result<(), String>>>,
    }

    static LAST: Mutex<Option<Probe>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
    let (binary, loader) = bubblewrap_paths().map_err(|error| {
        *last = None;
        match error {
            ExecutionError::Unsupported(reason) => reason.to_owned(),
            _ => error.to_string(),
        }
    })?;
    let files = std::iter::once(binary)
        .chain(loader)
        .map(|path| {
            let info = fs::metadata(path).map_err(|error| error.to_string())?;
            Ok::<_, String>((info.dev(), info.ino(), info.ctime(), info.ctime_nsec()))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let result = match last.as_ref() {
        Some(probe) if probe.files == files && (!refresh || probe.result.get().is_none()) => {
            probe.result.clone()
        }
        _ => last.insert(Probe { files, result: Arc::default() }).result.clone(),
    };
    drop(last);
    result.get_or_init(probe_local).clone()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn local_support(_refresh: bool) -> std::result::Result<(), String> {
    use std::sync::OnceLock;
    static SUPPORTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    SUPPORTED.get_or_init(probe_local).clone()
}

#[cfg(windows)]
fn probe_local() -> std::result::Result<(), String> {
    crate::ensure_filesystem_access(crate::ExternalAccess::Read)
        .map_err(|error| error.to_string())
}

#[cfg(not(windows))]
fn probe_local() -> std::result::Result<(), String> {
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

#[cfg(target_os = "linux")]
fn bubblewrap_paths() -> Result<(PathBuf, Option<PathBuf>)> {
    let current = std::env::current_exe()?;
    let directory = current.parent().and_then(Path::parent)
        .ok_or_else(|| invalid("missing installation directory"))?
        .join("libexec/bubblewrap");
    if directory.is_dir() {
        let loader = directory.join("ld.so");
        let binary = directory.join("bwrap");
        return (loader.is_file() && binary.is_file())
            .then_some((binary, Some(loader)))
            .ok_or(ExecutionError::Unsupported(
                "packaged Bubblewrap requires both ld.so and bwrap",
            ));
    }
    let binary = std::env::var_os("PATH")
        .and_then(|paths| std::env::split_paths(&paths)
            .map(|path| path.join("bwrap"))
            .find(|path| path.is_file()))
        .ok_or(ExecutionError::Unsupported("Bubblewrap not found on PATH"))?;
    Ok((fs::canonicalize(binary)?, None))
}

#[cfg(target_os = "linux")]
pub(crate) fn bubblewrap() -> Result<Vec<String>> {
    let (binary, loader) = bubblewrap_paths()?;
    let mut argv = Vec::new();
    if let Some(loader) = loader {
        argv.extend([
            loader.to_string_lossy().into_owned(),
            "--library-path".into(),
            loader.with_file_name("lib").to_string_lossy().into_owned(),
        ]);
    }
    argv.push(binary.to_string_lossy().into_owned());
    Ok(argv)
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
    windows_argv(None, &crate::platform::psec_read_roots(read_root)?, roots, &[], command, terminal)
}

#[cfg(windows)]
pub(crate) fn windows_argv(
    supervisor: Option<&Path>,
    read_roots: &[PathBuf],
    roots: &[PathBuf],
    denied_roots: &[PathBuf],
    command: &[String],
    terminal: bool,
) -> Result<Vec<String>> {
    let read_roots: Vec<_> = read_roots.iter().filter(|path| !roots.contains(path)).collect();
    let current = std::env::current_exe()?;
    let program = supervisor
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("AROS_EXECUTION_SUPERVISOR").map(PathBuf::from))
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
        crate::BackendConfig::Local { .. } => local_support(false)
            .map_err(|error| invalid(format!("filesystem write_scope unavailable: {error}")))?,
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
