//! OS mechanisms used by the common supervisor, without another job state machine.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::exited as process_exited;
#[cfg(unix)]
pub(crate) use unix::{atomic_replace, lock_directory, signal_group, suspend_group, ChildProcess};
#[cfg(windows)]
pub(crate) use windows::{atomic_replace, lock_directory, ChildProcess, DirectoryLock};
#[cfg(windows)]
pub(crate) use windows::protect_current_process;
#[cfg(windows)]
pub use windows::ControlProcessJob;
#[cfg(target_os = "linux")]
pub use unix::spawn_control_process;
#[cfg(windows)]
pub(crate) use windows::{launch_psec_write_scoped, launch_write_scoped, psec_read_roots, windows_pause};

pub(crate) fn lock_is_contended(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

pub(crate) fn exit_error(status: impl std::fmt::Display, _code: Option<i32>) -> String {
    #[cfg(windows)]
    if let Some(code @ windows_sys::Win32::Foundation::STATUS_DLL_NOT_FOUND) = _code {
        return format!(
            "exit code: {code:#x} (STATUS_DLL_NOT_FOUND). Check that the required DLLs \
             are installed and readable in this execution environment."
        );
    }
    status.to_string()
}

/// Convert internal filesystem identity to the platform spelling accepted by
/// ordinary programs. This does not change stored workspace or request paths.
pub(crate) fn command_path(path: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        windows::command_path(path)
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}
