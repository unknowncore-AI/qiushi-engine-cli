//! Supervisors share the pool lock for their lifetime. A close only prompts
//! another read of the queue. The lease and execution are still authoritative.
use super::{LOCK_NAME, RECHECK};
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub(super) struct PoolWakeup {
    subscribe: bool,
    events: Option<File>,
    notified_revision: Option<i64>,
}

impl PoolWakeup {
    pub fn new(supervised: bool) -> Self {
        Self {
            subscribe: supervised,
            events: None,
            notified_revision: None,
        }
    }

    /// A false result leaves the wait to the pool's condition variable.
    pub fn wait(&mut self, root: &Path, revision: i64) -> bool {
        if std::mem::take(&mut self.subscribe) {
            self.events = watch(&root.join(LOCK_NAME));
            // Check for a release between reading the queue and subscribing.
            return self.events.is_some();
        }
        let Some(events) = self.events.as_mut() else {
            return false;
        };
        // A writable observer may close without a single change to the pool.
        if self.notified_revision.take() == Some(revision) {
            return false;
        }
        let mut poll = libc::pollfd {
            fd: events.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        match unsafe { libc::poll(&mut poll, 1, RECHECK.as_millis() as i32) } {
            0 => true,
            1 if events.read(&mut [0; 256]).is_ok_and(|n| n > 0) => {
                self.notified_revision = Some(revision);
                true
            }
            _ => {
                self.events = None;
                false
            }
        }
    }
}

fn watch(path: &Path) -> Option<File> {
    let name = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return None;
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_CLOSE_WRITE) };
    (watch >= 0).then_some(file)
}

#[test]
fn an_unavailable_watch_and_repeated_unchanged_events_use_the_pool_wait() {
    let temp = tempfile::tempdir().unwrap();
    let mut unavailable = PoolWakeup::new(true);
    assert!(!unavailable.wait(temp.path(), 1));
    let lock = super::open_lock(&temp.path().join(LOCK_NAME)).unwrap();
    assert!(!unavailable.wait(temp.path(), 1));
    let mut worker = PoolWakeup::new(true);
    assert!(worker.wait(temp.path(), 1));
    drop(lock);
    assert!(worker.wait(temp.path(), 1));
    assert!(!worker.wait(temp.path(), 1));
}
