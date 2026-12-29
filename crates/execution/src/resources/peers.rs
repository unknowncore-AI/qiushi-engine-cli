//! A detached supervisor holds the pool configuration lock for its lifetime.
//! A peer closing that handle is a reason to recheck the queue, never proof
//! of completion. The usual timeout covers older owners and in-process work.
use std::{
    ffi::CString,
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    time::Duration,
};

pub(super) enum PeerWake {
    Unarmed,
    Listening(File, Option<i64>),
    Unavailable,
}

impl PeerWake {
    /// Return false to use the ordinary pool wait.
    pub(super) fn wait(&mut self, root: &Path, revision: Option<i64>, timeout: Duration) -> bool {
        match self {
            Self::Unarmed => {
                *self = listen(root)
                    .map(|file| Self::Listening(file, None))
                    .unwrap_or(Self::Unavailable);
                // Recheck after subscribing in case the last owner already exited.
                matches!(self, Self::Listening(..))
            }
            Self::Listening(events, notified) => {
                // Opening and closing an observer may leave the queue unchanged.
                // After an unproductive wake, use one normal wait before rearming.
                if notified.take().is_some_and(|last| Some(last) == revision) {
                    return false;
                }
                let mut fd = libc::pollfd {
                    fd: events.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut fd, 1, timeout.as_millis() as i32) };
                if ready == 0 {
                    return true;
                }
                if ready > 0 && events.read(&mut [0u8; 256]).is_ok_and(|n| n != 0) {
                    *notified = revision;
                    return true;
                }
                *self = Self::Unavailable;
                false
            }
            Self::Unavailable => false,
        }
    }
}

fn listen(root: &Path) -> Option<File> {
    let path = CString::new(root.join(super::CONFIGURATION_LOCK).as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let events = unsafe { File::from_raw_fd(fd) };
    let wd = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CLOSE_WRITE) };
    (wd >= 0).then_some(events)
}

#[test]
fn repeated_closes_without_a_new_revision_use_the_existing_pool_wait() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(super::CONFIGURATION_LOCK);
    let owner = super::open_lock(&path).unwrap();
    let mut peer = PeerWake::Unarmed;
    let mut check = |version| peer.wait(root.path(), Some(version), Duration::ZERO);
    assert!(check(1));
    drop(owner);
    assert!(check(1));
    drop(super::open_lock(&path).unwrap());
    assert!(!check(1));
    assert!(check(1));
    assert!(check(2));
}

#[test]
fn an_unavailable_watch_uses_the_existing_pool_wait() {
    let root = tempfile::tempdir().unwrap();
    let mut peer = PeerWake::Unarmed;
    assert!(!peer.wait(root.path(), Some(1), Duration::ZERO));
    assert!(matches!(peer, PeerWake::Unavailable));
}
