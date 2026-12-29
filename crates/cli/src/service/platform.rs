use super::Result;
use std::{
    io,
    process::{Child, Command},
    sync::atomic::{AtomicBool, Ordering},
};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
pub(super) fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

#[cfg(unix)]
pub(super) fn detach(command: &mut Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    Ok(())
}
#[cfg(not(windows))]
pub(crate) fn prepare_cli_stdio() -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
pub(crate) fn prepare_cli_stdio() -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let handle = GetStdHandle(stream);
            if !handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn detach(command: &mut Command) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::{
        JobObjects::IsProcessInJob,
        Threading::{GetCurrentProcess, CREATE_BREAKAWAY_FROM_JOB},
    };
    let mut in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    // A detached console still belongs to the caller's Job. The independent
    // service must leave that Job or an SSH/terminal exit can kill its processes.
    let breakaway = if in_job != 0 {
        CREATE_BREAKAWAY_FROM_JOB
    } else {
        0
    };
    command.creation_flags(
        windows_sys::Win32::System::Threading::CREATE_NO_WINDOW
            | windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP
            | breakaway,
    );
    Ok(())
}

#[cfg(unix)]
pub(super) fn prepare_supervisor() -> Result<()> {
    extern "C" fn stop(_: libc::c_int) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }
    unsafe {
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
    }
    Ok(())
}
#[cfg(windows)]
pub(super) fn prepare_supervisor() -> Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    aros_execution::protect_control_process()?;
    unsafe extern "system" fn stop(_: u32) -> i32 {
        INTERRUPTED.store(true, Ordering::Relaxed);
        1
    }
    unsafe {
        // CREATE_NO_WINDOW supplies a private console without a terminal window.
        // Children inherit it and keep targeted CTRL_BREAK handling. AllocConsole
        // would instead ask the user's terminal host to open a visible window;
        // GetConsoleWindow/ShowWindow cannot hide a Windows Terminal window.
        if SetConsoleCtrlHandler(Some(stop), 1) == 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub(super) fn service_child(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }
}

pub(super) fn quiet_probe(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub(super) fn interrupt(child: &mut Child) -> Result<()> {
    // Child is still owned and has not been reaped: an exited Unix child remains
    // a zombie, so its PID cannot be recycled between this check and the signal.
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(-(child.id() as i32), libc::SIGINT) != 0
            && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
        if GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) == 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn force(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    unsafe {
        if libc::kill(-(child.id() as i32), libc::SIGKILL) != 0
            && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};

    #[test]
    #[ignore = "requires a native launch outside Cargo's process Job"]
    fn background_console_has_no_window_and_preserves_child_interrupts() {
        const ROLE: &str = "AROS_TEST_CONSOLE_ROLE";
        const READY: &str = "AROS_TEST_CONSOLE_READY";
        let role = std::env::var(ROLE).ok();
        if role.is_some() {
            prepare_supervisor().unwrap();
            assert!(unsafe { GetConsoleWindow() }.is_null());
            let mut members = [0; 8];
            assert!(unsafe { GetConsoleProcessList(members.as_mut_ptr(), 8) } > 0);
        }
        if role.as_deref() == Some("child") {
            fs::write(std::env::var_os(READY).unwrap(), b"ready").unwrap();
            let started = Instant::now();
            while !interrupted() && started.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(interrupted(), "The child did not receive CTRL_BREAK");
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let ready: PathBuf = directory.path().join("ready");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "service::platform::tests::background_console_has_no_window_and_preserves_child_interrupts",
            "--nocapture",
        ]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if role.as_deref() == Some("supervisor") {
            command.env(ROLE, "child").env(READY, &ready);
            service_child(&mut command);
            let mut child = command.spawn().unwrap();
            let started = Instant::now();
            while !ready.exists() && started.elapsed() < Duration::from_secs(5) {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if !ready.exists() {
                let _ = child.kill();
            }
            assert!(ready.exists(), "The background child did not become ready");
            interrupt(&mut child).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "Child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!interrupted(), "Child interruption reached its supervisor");
        } else {
            command.env(ROLE, "supervisor");
            detach(&mut command).unwrap();
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "Supervisor failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
