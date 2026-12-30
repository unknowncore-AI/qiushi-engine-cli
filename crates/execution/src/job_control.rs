//! Persist control intent beside the original execution. Only its supervisor
//! publishes an actual paused/terminal receipt; callers never signal stale PIDs.
use crate::{process::open_lock, storage, BackendConfig, ExecutionError, LocalExecutor, Result};
use aros_protocol::{
    ExecutionControl, ExecutionReceipt, ExecutionStatus, JobControlAction, JobControlState,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Intent {
    pub sequence: u64,
    action: JobControlAction,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    force: bool,
}

impl Intent {
    fn new(action: JobControlAction, sequence: u64) -> Self {
        let force = action == JobControlAction::ForceCancel;
        Self {
            sequence,
            action: if force { JobControlAction::Cancel } else { action },
            force,
        }
    }

    pub(crate) fn action(self) -> JobControlAction {
        if self.force { JobControlAction::ForceCancel } else { self.action }
    }
}

#[derive(Serialize, Deserialize)]
struct Control {
    #[serde(flatten)]
    effective: Intent,
    #[serde(skip_serializing_if = "Option::is_none")]
    admission: Option<Admission>,
}

#[derive(Serialize, Deserialize)]
struct Admission {
    session: Intent,
    job: Option<Intent>,
}

impl Control {
    fn job(&self) -> Option<Intent> {
        match &self.admission {
            Some(hold) => hold.job,
            None => Some(self.effective),
        }
    }
}

fn awaiting_start(receipt: &ExecutionReceipt) -> bool {
    let registered = receipt.backend_execution_id.is_some();
    (matches!(receipt.status, ExecutionStatus::Queued | ExecutionStatus::Paused)
        || (registered && receipt.status == ExecutionStatus::Unknown))
        && receipt.pid.is_none()
        && receipt.started_at.is_none()
}

#[derive(Serialize, Deserialize)]
struct ControlFailure {
    intent: Option<Intent>,
    error: String,
    #[serde(default)]
    unsupported: bool,
}

fn failure(directory: &Path) -> Result<Option<ControlFailure>> {
    match storage::read_json(&directory.join("control-error.json")) {
        Ok(value) => Ok(Some(value)),
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn control(directory: &Path) -> Result<Option<Control>> {
    read_control(storage::read_json(&directory.join("job-control.json")))
}

fn read_control(result: Result<Control>) -> Result<Option<Control>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

// A remote queue outlives the start RPC. Replay both controls from the
// same record, including after a lost response with no confirmed start.
pub(crate) fn remote_intents(
    directory: &Path,
    receipt: &ExecutionReceipt,
) -> Result<(Option<Intent>, Option<Intent>)> {
    let Some(current) = control(directory)? else {
        return Ok((None, None));
    };
    let admission = current
        .admission
        .as_ref()
        .filter(|_| awaiting_start(receipt))
        .map(|hold| hold.session);
    Ok((current.job(), admission))
}

pub(crate) fn intent(directory: &Path) -> Result<Option<Intent>> {
    Ok(control(directory)?.and_then(|current| current.job()))
}

pub(crate) fn enable_force_cancel(directory: &Path) -> Result<()> {
    std::fs::File::create(directory.join("force-cancel-supported"))?;
    Ok(())
}

fn force_cancel_supported(directory: &Path, receipt: Option<&ExecutionReceipt>) -> bool {
    receipt.is_some_and(|r| matches!(r.status, ExecutionStatus::Running | ExecutionStatus::Paused)
        && r.started_at.is_some()) && directory.join("force-cancel-supported").is_file()
}

pub(crate) fn cancellation(directory: &Path) -> Result<JobControlAction> {
    Ok(if intent(directory)?.is_some_and(|i| i.force) {
        JobControlAction::ForceCancel
    } else {
        JobControlAction::Cancel
    })
}

pub(crate) fn pause_requested(directory: &Path) -> Result<bool> {
    Ok(control(directory)?
        .is_some_and(|current| current.effective.action == JobControlAction::Pause))
}

impl LocalExecutor {
    /// The Harness reserves ordered commands in its existing command table.
    /// Replaying an older incomplete command cannot overwrite a later intent.
    /// A watch can exist before registration: retain its control here so launch
    /// observes it before starting the command, without inventing a receipt.
    pub fn control_job(&self, id: &str, action: JobControlAction, sequence: u64) -> Result<()> {
        self.apply_control(id, Intent::new(action, sequence), false)
    }

    pub fn control_admission(&self, id: &str, paused: bool, sequence: u64) -> Result<()> {
        if self
            .receipt_snapshot(id)?
            .is_some_and(|r| !awaiting_start(&r))
        {
            return Ok(());
        }
        let action = if paused {
            JobControlAction::Pause
        } else {
            JobControlAction::Resume
        };
        self.apply_control(id, Intent::new(action, sequence), true)
    }

    fn apply_control(&self, id: &str, command: Intent, admission_only: bool) -> Result<()> {
        let directory = self.execution_dir(id)?;
        // Only a watch awaiting its first dispatch can create the control directory.
        self.require_resource_owner(&directory, id)?;
        std::fs::create_dir_all(&directory)?;
        let lock = open_lock(&directory.join("control.lock"))?;
        FileExt::lock_exclusive(&lock)?;
        let receipt = self.receipt_snapshot(id)?;
        let queued = receipt.as_ref().is_none_or(awaiting_start);
        if receipt.as_ref().is_some_and(|receipt| receipt.status.is_terminal())
            || (admission_only && !queued)
        {
            return Ok(());
        }
        let current = control(&directory)?;
        let mut job = current.as_ref().and_then(Control::job);
        let mut session = current.and_then(|c| c.admission).map(|a| a.session);
        let selected = if admission_only {
            &mut session
        } else {
            &mut job
        };
        if selected.is_some_and(|prior| prior.sequence > command.sequence || (prior.force && !command.force)) {
            return Ok(());
        }
        if command.force && !force_cancel_supported(&directory, receipt.as_ref()) {
            return Err(ExecutionError::Unsupported("immediate termination requires a running job with a supporting supervisor"));
        }
        *selected = Some(command);
        let admission = session
            .filter(|_| queued)
            .map(|session| Admission { session, job });
        let effective = match &admission {
            Some(hold)
                if hold.session.action == JobControlAction::Pause
                    && !job.is_some_and(|intent| intent.action == JobControlAction::Cancel) =>
            {
                hold.session
            }
            _ => job.unwrap_or(command),
        };
        storage::write_json(
            &directory.join("job-control.json"),
            &Control {
                effective,
                admission,
            },
        )?;
        self.resource_notify();
        if admission_only {
            if receipt.as_ref().is_some_and(|r| r.backend_execution_id.is_some())
                && matches!(self.stored_backend(&directory)?, BackendConfig::Ssh { .. })
            {
                crate::observations::control(self, id, command.sequence)?;
            }
            return Ok(());
        }
        let Intent { action, sequence, .. } = command;
        if action == JobControlAction::Cancel {
            if directory.join("request.json").exists() {
                match self.request_cancel(id) {
                    // Missing local supervision means no safe PID authority.
                    // Retain requested intent and Unknown; keep controlling
                    // the Session's other executions without claiming exit.
                    Err(ExecutionError::Unsupervised(_)) => (),
                    other => {
                        other?;
                    }
                }
            } else {
                // The accepted watch owns this identity even before dispatch.
                storage::atomic_write(&directory.join("cancel"), b"cancelled before dispatch")?;
            }
        } else if directory.join("request.json").exists() {
            crate::observations::control(self, id, sequence)?;
        }
        Ok(())
    }

    pub fn job_control(
        &self,
        id: &str,
        receipt: Option<&ExecutionReceipt>,
    ) -> Result<ExecutionControl> {
        let directory = self.execution_dir(id)?;
        if receipt.is_some_and(|r| r.status == ExecutionStatus::Unknown)
            && !self.resource_owner_matches(&directory)?
        {
            return Ok(ExecutionControl {
                state: JobControlState::Unknown,
                error: Some(ExecutionError::Disconnected(id.to_owned()).to_string()),
                ..Default::default()
            });
        }
        let current = control(&directory)?.and_then(|control| {
            if receipt.is_none_or(awaiting_start) {
                Some(control.effective)
            } else {
                control.job()
            }
        });
        let requested_action = if current.is_some_and(|i| i.force) {
            Some(JobControlAction::ForceCancel)
        } else if directory.join("cancel").exists() {
            Some(JobControlAction::Cancel)
        } else {
            current.as_ref().map(|value| value.action)
        };
        let failure = failure(&directory)?.filter(|failure| failure.intent == current);
        let unsupported = failure.as_ref().is_some_and(|failure| failure.unsupported);
        let error = failure.map(|failure| failure.error);
        // Suspension is implemented by the retained process group/JobObject,
        // SSH worker or container owner. A failed operation keeps its real
        // receipt and exposes the failure instead of terminating the work.
        let pause_supported = !unsupported && match self.stored_backend(&directory)? {
            BackendConfig::Local { .. } => true,
            BackendConfig::Ssh { .. } => true,
            BackendConfig::Container { .. } => true,
        };
        let status = receipt.map(|receipt| receipt.status);
        let state = match (status, requested_action) {
            (Some(status), _) if status.is_terminal() => JobControlState::Terminal,
            (Some(ExecutionStatus::Unknown), _) => JobControlState::Unknown,
            (_, Some(JobControlAction::Cancel | JobControlAction::ForceCancel)) => JobControlState::Cancelling,
            _ if unsupported => JobControlState::Unsupported,
            _ if error.is_some() => JobControlState::Unknown,
            (_, Some(JobControlAction::Pause | JobControlAction::Resume)) if !pause_supported => {
                JobControlState::Unsupported
            }
            (Some(ExecutionStatus::Paused), Some(JobControlAction::Resume)) => {
                JobControlState::Resuming
            }
            (Some(ExecutionStatus::Paused), _) => JobControlState::Paused,
            (_, Some(JobControlAction::Pause)) => JobControlState::Pausing,
            _ => JobControlState::Running,
        };
        Ok(ExecutionControl {
            requested_action,
            state,
            pause_supported,
            force_cancel_supported: force_cancel_supported(&directory, receipt),
            error: if state == JobControlState::Terminal {
                None
            } else {
                error
            },
        })
    }
}

pub(crate) fn cancel_before_start(directory: &Path, receipt: &mut ExecutionReceipt) -> Result<()> {
    receipt.status = ExecutionStatus::Cancelled;
    receipt.completed_at = Some(crate::process::now());
    storage::write_json(&directory.join("receipt.json"), receipt)
}

/// The supervisor holds this file open across the wait. A matching path
/// alone cannot identify its controls after a disconnect or directory move.
pub(crate) fn admission_target(directory: &Path) -> Result<storage::FileTarget> {
    storage::FileTarget::ambient(&directory.join("owner.lock"))
}

pub(crate) fn admission_owner(directory: &Path) -> Result<String> {
    admission_target(directory)?.identity()
}

pub(crate) fn owner_attached(directory: &Path, owner: &str) -> Result<bool> {
    match admission_owner(directory) {
        Ok(current) => Ok(current == owner),
        Err(ExecutionError::Io(error))
            if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// A queued job can pause before crossing its backend's native launch boundary.
pub(crate) fn await_admission(directory: &Path, receipt: &mut ExecutionReceipt) -> Result<()> {
    await_queued(directory, receipt, || Ok(()))
}

pub(crate) fn await_queued(
    directory: &Path,
    receipt: &mut ExecutionReceipt,
    check_queue_dir: impl Fn() -> Result<()>,
) -> Result<()> {
    let paused = || -> Result<bool> {
        Ok(!directory.join("cancel").exists() && pause_requested(directory)?)
    };
    if paused()? {
        let owner = admission_owner(directory)?;
        if receipt.status != ExecutionStatus::Paused {
            receipt.status = ExecutionStatus::Paused;
            storage::write_json(&directory.join("receipt.json"), receipt)?;
        }
        loop {
            std::thread::sleep(Duration::from_millis(10));
            check_queue_dir()?;
            if !paused()? {
                if owner_attached(directory, &owner)? {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    if receipt.status == ExecutionStatus::Paused {
        receipt.status = ExecutionStatus::Queued;
        storage::write_json(&directory.join("receipt.json"), receipt)?;
    }
    Ok(())
}

/// Running time excludes confirmed suspension. Deadlines and resource leases
/// keep their original owner, and cancellation resumes before normal shutdown.
pub(crate) struct Suspension {
    command: storage::FileTarget,
    pub cancel: storage::FileTarget,
    pub force_cancel: bool,
    since: Option<Instant>,
    elapsed: Duration,
    pending_pause: bool,
    last_failure: Option<(Option<Intent>, Option<Instant>)>,
}

impl Suspension {
    // Retain the directory that owns the process. A later execution at the
    // same path cannot supply its controls or receive its exit receipt.
    pub fn open(directory: &Path, launch: &Path) -> Result<Self> {
        let command = storage::FileTarget::ambient(&directory.join("job-control.json"))?;
        let cancel = if launch == directory {
            command.sibling("cancel")
        } else {
            // Python probes keep their own output but share the caller's cancellation.
            storage::FileTarget::ambient(&launch.join("cancel"))?
        };
        Ok(Self {
            command, cancel, force_cancel: false, since: None, elapsed: Duration::ZERO,
            pending_pause: false, last_failure: None,
        })
    }

    pub fn file(&self, name: &str) -> storage::FileTarget {
        self.command.sibling(name)
    }

    pub fn publish(&self, receipt: &ExecutionReceipt) -> Result<()> {
        self.file("receipt.json").write_json(receipt)
    }

    pub fn update(
        &mut self,
        receipt: &mut ExecutionReceipt,
        mut suspend: impl FnMut(bool) -> Result<bool>,
        stopping: bool,
    ) -> Result<()> {
        let current = read_control(self.command.read_json())?.and_then(|control| control.job());
        if current.is_some_and(|i| i.force) {
            self.force_cancel = true;
            return Ok(());
        }
        let pause = !stopping
            && current
                .as_ref()
                .is_some_and(|value| value.action == JobControlAction::Pause);
        if (pause && self.since.is_some())
            || (!pause && self.since.is_none() && !self.pending_pause)
        {
            return Ok(());
        }
        if !stopping
            && self.last_failure.as_ref().is_some_and(|(previous, at)| {
                previous == &current && at.is_none_or(|at| at.elapsed() < Duration::from_millis(250))
            })
        {
            return Ok(());
        }
        self.pending_pause |= pause;
        // Paused means the native owner observed a stopped child, not merely
        // that a signal was accepted (uninterruptible kernel work may remain).
        match suspend(pause) {
            Ok(false) => return Ok(()),
            Err(error) => {
                self.file("control-error.json").write_json(
                    &ControlFailure {
                        intent: current,
                        error: error.to_string(),
                        unsupported: matches!(error, ExecutionError::Unsupported(_)),
                    },
                )?;
                self.last_failure = Some((current, (!matches!(error, ExecutionError::Unsupported(_))).then(Instant::now)));
                return Ok(());
            }
            Ok(true) => (),
        }
        self.last_failure = None;
        match self.command.directory.remove_file("control-error.json") {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        if pause {
            self.since = Some(Instant::now());
            receipt.status = ExecutionStatus::Paused;
        } else {
            if let Some(since) = self.since.take() {
                self.elapsed += since.elapsed();
            }
            self.pending_pause = false;
            receipt.status = ExecutionStatus::Running;
        }
        self.file("suspension.json").write_json(
            &serde_json::json!({
                "elapsed_ms": self.elapsed.as_millis().min(u64::MAX as u128) as u64,
                "paused_at": self.since.map(|_| crate::process::now()),
            }),
        )?;
        self.publish(receipt)
    }
    pub fn running_elapsed(&self, elapsed: Duration) -> Duration {
        elapsed.saturating_sub(
            self.elapsed + self.since.map_or(Duration::ZERO, |since| since.elapsed()),
        )
    }
}

pub(crate) fn suspended_duration(directory: &Path) -> Result<Duration> {
    let value: serde_json::Value = match storage::read_json(&directory.join("suspension.json")) {
        Ok(value) => value,
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Duration::ZERO)
        }
        Err(error) => return Err(error),
    };
    let mut duration = Duration::from_millis(value["elapsed_ms"].as_u64().unwrap_or(0));
    if let Some(start) = value["paused_at"].as_str() {
        let start =
            time::OffsetDateTime::parse(start, &time::format_description::well_known::Rfc3339)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
        duration += Duration::from_millis(
            (time::OffsetDateTime::now_utc() - start)
                .whole_milliseconds()
                .max(0)
                .min(u64::MAX as i128) as u64,
        );
    }
    Ok(duration)
}

pub(crate) fn record_suspension(directory: &Path, paused: bool) -> Result<()> {
    let path = directory.join("suspension.json");
    let current: serde_json::Value = match storage::read_json(&path) {
        Ok(value) => value,
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound =>
            serde_json::json!({"elapsed_ms":0, "paused_at":null}),
        Err(error) => return Err(error),
    };
    if current["paused_at"].is_string() == paused {
        return Ok(());
    }
    storage::write_json(&path, &serde_json::json!({
        "elapsed_ms":suspended_duration(directory)?.as_millis().min(u64::MAX as u128) as u64,
        "paused_at":paused.then(crate::process::now),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediate_stop_requires_a_live_owner_that_advertised_it() {
        let root = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open(root.path().join("workspace"), root.path().join("state")).unwrap();
        let id = "previous";
        let request = aros_protocol::ExecutionRequest {
            execution_id: id.into(),
            command: vec!["never-launched".into()],
            ..Default::default()
        };
        let crate::process::Reservation::New(reserved) =
            executor.reserve(&request, crate::process::ExecutionIo::Pipes).unwrap()
        else {
            panic!("expected a fresh execution");
        };
        let dir = executor.execution_dir(id).unwrap();
        let mut receipt = crate::process::new_receipt(&request);
        receipt.started_at = Some(crate::process::now());
        receipt.status = ExecutionStatus::Running;
        storage::write_json(&dir.join("receipt.json"), &receipt).unwrap();
        let rejected = || {
            let current = executor.receipt_snapshot(id).unwrap().unwrap();
            assert!(!executor.job_control(id, Some(&current)).unwrap().force_cancel_supported);
            assert!(matches!(executor.control_job(id, JobControlAction::ForceCancel, 1),
                             Err(ExecutionError::Unsupported(_))));
            assert!(!dir.join("cancel").exists());
            assert!(intent(&dir).unwrap().is_none());
        };
        rejected();
        enable_force_cancel(&dir).unwrap();
        // A concurrent fork can retain a duplicate descriptor until exec.
        FileExt::unlock(&reserved.owner).unwrap();
        drop(reserved);
        rejected();
        assert_eq!(executor.receipt_snapshot(id).unwrap().unwrap().status, ExecutionStatus::Unknown);
    }

    #[test]
    fn queued_session_and_job_controls_recover_in_their_own_order() {
        let root = tempfile::tempdir().unwrap();
        let open = || {
            LocalExecutor::open(root.path().join("workspace"), root.path().join("state")).unwrap()
        };
        let executor = open();
        let id = "prelaunch";
        let directory = executor.execution_dir(id).unwrap();
        executor
            .control_job(id, JobControlAction::Pause, 1)
            .unwrap();
        executor.control_admission(id, true, 2).unwrap();
        executor.control_admission(id, false, 4).unwrap();
        drop(executor);
        let executor = open();
        executor.control_admission(id, true, 2).unwrap();
        assert!(pause_requested(&directory).unwrap());
        executor
            .control_job(id, JobControlAction::Resume, 3)
            .unwrap();
        assert!(!pause_requested(&directory).unwrap());
        executor.control_admission(id, true, 5).unwrap();
        executor
            .control_job(id, JobControlAction::Resume, 6)
            .unwrap();
        assert!(pause_requested(&directory).unwrap());
        assert_eq!(
            intent(&directory).unwrap().unwrap().action,
            JobControlAction::Resume
        );
        executor
            .control_job(id, JobControlAction::Cancel, 7)
            .unwrap();
        executor.control_admission(id, false, 8).unwrap();
        executor
            .control_job(id, JobControlAction::Resume, 6)
            .unwrap();
        assert!(directory.join("cancel").exists());
        assert_eq!(
            intent(&directory).unwrap().unwrap().action,
            JobControlAction::Cancel
        );
    }

    #[test]
    fn failed_partial_pause_preserves_work_and_resume_releases_partial_suspension() {
        let root = tempfile::tempdir().unwrap();
        let executor =
            LocalExecutor::open(root.path().join("workspace"), root.path().join("state")).unwrap();
        let id = "partial-pause";
        executor
            .control_job(id, JobControlAction::Pause, 1)
            .unwrap();
        let directory = executor.execution_dir(id).unwrap();
        let mut receipt = ExecutionReceipt {
            execution_id: id.into(),
            status: ExecutionStatus::Running,
            ..Default::default()
        };
        let mut suspension = Suspension::open(&directory, &directory).unwrap();
        suspension
            .update(
                &mut receipt,
                |pause| {
                    assert!(pause);
                    Err(std::io::Error::other("some native threads could not be suspended").into())
                },
                false,
            )
            .unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Running);
        let control = executor.job_control(id, Some(&receipt)).unwrap();
        assert_eq!(control.state, JobControlState::Unknown);
        assert!(control.error.unwrap().contains("native threads"));
        executor
            .control_job(id, JobControlAction::Resume, 2)
            .unwrap();
        let mut resumed = false;
        suspension
            .update(
                &mut receipt,
                |pause| {
                    assert!(!pause);
                    resumed = true;
                    Ok(true)
                },
                false,
            )
            .unwrap();
        assert!(
            resumed,
            "a partial pause still owns threads that need resuming"
        );
        let control = executor.job_control(id, Some(&receipt)).unwrap();
        assert_eq!(control.state, JobControlState::Running);
        assert!(control.error.is_none());
    }
}
