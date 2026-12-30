//! Shared admission for native work on one host. This owns queue/lease state,
//! never execution outcomes; receipts and native backends retain that authority.
pub(crate) mod binding;
mod account;
mod config;
pub(crate) mod native;
#[cfg(target_os = "linux")]
mod peers;
mod scheduler;
#[cfg(test)]
mod tests;
use crate::{job_control, process::open_lock, storage, BackendConfig, ExecutionError, Result};
use aros_protocol::{
    ExecutionReceipt, ExecutionRequest, ExecutionResourceBinding, ExecutionResources,
};
use config::Settings;
pub use config::{LocalGpuCapacity, LocalResourceCapacity, LocalResourcePoolConfig, UserEnvironmentResources};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn invalid(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}
fn sql(error: rusqlite::Error) -> ExecutionError {
    io::Error::other(format!("resource pool: {error}")).into()
}
fn lease_id(user_id: &str, directory: &Path) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{user_id}\0{}", directory.display()).as_bytes())
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[derive(Debug)]
pub struct LocalResourcePool {
    root: PathBuf,
    settings: Settings,
    _configuration: fs::File,
    db: Mutex<Connection>,
    signal: (Mutex<u64>, Condvar),
    reconciled: Mutex<Option<Instant>>,
    #[cfg(target_os = "linux")]
    account_samples: Mutex<HashMap<String, account::CpuSample>>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LocalResourceUsage {
    pub processes: u32,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub gpus: Vec<LocalGpuCapacity>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LocalResourceSnapshot {
    pub pool_id: String,
    pub capacity: LocalResourceCapacity,
    pub defaults: ExecutionResources,
    pub used: LocalResourceUsage,
    pub queued: u64,
    /// Lost supervisor/native control uncertainty still consumes capacity.
    pub uncertain: u64,
    pub enforcement: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Need {
    // Retain the admitting owner's identity with the accepted queue entry.
    // Earlier pools stored only the resource amounts.
    #[serde(default, alias = "lock_id", skip_serializing_if = "Option::is_none")]
    owner_lock: Option<String>,
    #[serde(default)]
    accounting_version: u8,
    // Leases saved before fractional admission retain their original request.
    #[serde(default)]
    flexible_cpu: bool,
    cpu_millis: u64,
    memory_bytes: u64,
    gpu_count: u32,
    gpu_memory_bytes: Option<u64>,
}

impl Need {
    fn for_request(settings: &Settings, request: &ExecutionRequest) -> Result<Self> {
        fn reservation(requested: Option<u64>, limit: Option<u64>, default: u64) -> u64 {
            requested.or(limit).unwrap_or(default)
        }
        let explicit = request.resources.clone().unwrap_or_default();
        let shared = settings.user_environment.is_some() && request.resources.is_none();
        let cpu_limit = request.limits.cpu_cores.map(|v| (v * 1000.0).ceil() as u64);
        let need = Self {
            owner_lock: None,
            accounting_version: 1,
            flexible_cpu: settings.user_environment.is_none() && request.resources.is_none() && cpu_limit.is_none(),
            cpu_millis: if shared { 0 } else {
                reservation(explicit.cpu_millis, cpu_limit, settings.default_cpu_millis)
            },
            memory_bytes: if shared { 0 } else {
                reservation(explicit.memory_bytes, request.limits.memory_bytes, settings.default_memory_bytes)
            },
            gpu_count: explicit.gpu_count.unwrap_or(0),
            gpu_memory_bytes: explicit.gpu_memory_bytes,
        };
        if explicit.cpu_millis == Some(0)
            || explicit.memory_bytes == Some(0)
            || (!shared && (need.cpu_millis == 0 || need.memory_bytes == 0))
            || need.gpu_memory_bytes == Some(0)
            || (need.gpu_count == 0 && need.gpu_memory_bytes.is_some())
            || settings.user_environment.as_ref().is_some_and(|user| {
                cpu_limit.is_some_and(|limit| limit > user.cpu_millis)
                    || request.limits.memory_bytes.is_some_and(|limit| limit > user.memory_bytes)
            })
            || scheduler::allocate(settings, &need, &[], "").is_none()
        {
            return Err(invalid("resource request is invalid or exceeds the configured pool capacity"));
        }
        Ok(need)
    }
}
struct GrantPlan {
    revision: i64,
    binding: ExecutionResourceBinding,
}

struct Record {
    seq: i64,
    id: String,
    user_id: String,
    directory: PathBuf,
    backend: BackendConfig,
    need: Need,
    created_ms: i64,
    ready: bool,
    allocation: Option<ExecutionResourceBinding>,
    uncertain: bool,
}
const COLUMNS: &str = "seq,id,user_id,directory,backend,need,created_ms,ready,allocation,uncertain";
fn rows(db: &Connection) -> Result<Vec<Record>> {
    selected_rows(db, "", [])
}

fn grant_history(db: &Connection) -> Result<HashMap<String, i64>> {
    let mut statement = db.prepare(
        "SELECT user_id,last_grant FROM fairness
         WHERE user_id IN (SELECT user_id FROM leases WHERE ready=1 AND allocation IS NULL)",
    ).map_err(sql)?;
    let grants = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(sql)?;
    grants.collect::<std::result::Result<_, _>>().map_err(sql)
}

fn selected_rows(db: &Connection, filter: &str, args: impl rusqlite::Params) -> Result<Vec<Record>> {
    let mut query = db
        .prepare(&format!("SELECT {COLUMNS} FROM leases {filter} ORDER BY seq"))
        .map_err(sql)?;
    let raw = query
        .query_map(args, |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, bool>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, bool>(9)?,
            ))
        })
        .map_err(sql)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sql)?;
    raw.into_iter()
        .map(
            |(
                seq,
                id,
                user_id,
                directory,
                backend,
                need,
                created_ms,
                ready,
                allocation,
                uncertain,
            )| {
                Ok(Record {
                    seq,
                    id,
                    user_id,
                    directory: directory.into(),
                    backend: serde_json::from_str(&backend)?,
                    need: serde_json::from_str(&need)?,
                    created_ms,
                    ready,
                    allocation: allocation.map(|v| serde_json::from_str(&v)).transpose()?,
                    uncertain,
                })
            },
        )
        .collect()
}

const CONFIGURATION_LOCK: &str = "configuration.lock";
const POOL_WAIT: Duration = Duration::from_millis(250);

impl LocalResourcePool {
    /// The pool resolves fractional CPU reservations and process capacity together.
    /// Counting logical CPUs again here would make some admitted slots unreachable.
    pub fn local_concurrency(&self) -> usize {
        (self.settings.capacity.max_processes as usize).min(crate::backends::MAX_BACKEND_SLOTS)
    }

    pub fn open(
        default_state_root: impl AsRef<Path>,
        config: LocalResourcePoolConfig,
    ) -> Result<Self> {
        if config.state_root.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(invalid("resource state_root must be absolute"));
        }
        let root = config
            .state_root
            .as_deref()
            .unwrap_or(default_state_root.as_ref());
        let (root, mut db) = open_database(root)?;
        let configuration = open_lock(&root.join(CONFIGURATION_LOCK))?;
        let exclusive = match FileExt::try_lock_exclusive(&configuration) {
            Ok(()) => true,
            Err(error) if crate::platform::lock_is_contended(&error) => {
                FileExt::lock_shared(&configuration)?;
                false
            }
            Err(error) => return Err(error.into()),
        };
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let previous: Option<String> = tx
            .query_row("SELECT settings FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(sql)?;
        let previous: Option<Settings> = previous.map(|v| serde_json::from_str(&v)).transpose()?;
        // An idle owner can refresh detected capacity. An active pool must
        // keep one shared budget, including its process limit.
        let idle = exclusive && !tx
            .query_row("SELECT EXISTS(SELECT 1 FROM leases)", [], |r| r.get::<_, bool>(0))
            .map_err(sql)?;
        let mut settings = config.resolve(previous.as_ref(), idle)?;
        if !idle && config.max_processes == 0 {
            if let Some(previous) = &previous {
                settings.capacity.max_processes = previous.capacity.max_processes;
            }
        }
        if previous.as_ref().is_some_and(|p| p != &settings) {
            if previous
                .as_ref()
                .is_some_and(|p| p.pool_id != settings.pool_id)
            {
                return Err(invalid(
                    "resource pool_id is immutable; existing execution bindings refer to it",
                ));
            }
            if !idle {
                return Err(invalid("resource pool configuration differs while pool handles or unfinished leases remain; stop owners and reconcile workloads before changing capacity"));
            }
            tx.execute(
                "UPDATE pool SET settings=?1,revision=revision+1 WHERE singleton=1",
                [serde_json::to_string(&settings)?],
            )
            .map_err(sql)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO pool(singleton,settings) VALUES(1,?1)",
            [serde_json::to_string(&settings)?],
        )
        .map_err(sql)?;
        migrate_reservations(&tx, &settings)?;
        tx.commit().map_err(sql)?;
        if exclusive {
            // LockFileEx cannot downgrade an overlapping lock on Windows.
            // Re-read under the shared lock if another opener wins this gap.
            FileExt::unlock(&configuration)?;
            FileExt::lock_shared(&configuration)?;
            let actual: String = db
                .query_row("SELECT settings FROM pool WHERE singleton=1", [], |r| {
                    r.get(0)
                })
                .map_err(sql)?;
            if serde_json::from_str::<Settings>(&actual)? != settings {
                return Err(invalid("resource capacity changed during open; reopen with the current deployment configuration"));
            }
        }
        Ok(Self {
            root,
            settings,
            _configuration: configuration,
            db: Mutex::new(db),
            signal: (Mutex::new(0), Condvar::new()),
            reconciled: Mutex::new(None),
            #[cfg(target_os = "linux")]
            account_samples: Mutex::new(HashMap::new()),
        })
    }

    fn reopen(root: &Path) -> Result<Self> {
        let (root, mut db) = open_database(root)?;
        let configuration = open_lock(&root.join(CONFIGURATION_LOCK))?;
        FileExt::lock_shared(&configuration)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let settings: String = tx
            .query_row("SELECT settings FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        let settings = serde_json::from_str(&settings)?;
        migrate_reservations(&tx, &settings)?;
        tx.commit().map_err(sql)?;
        Ok(Self {
            root,
            settings,
            _configuration: configuration,
            db: Mutex::new(db),
            signal: (Mutex::new(0), Condvar::new()),
            reconciled: Mutex::new(None),
            #[cfg(target_os = "linux")]
            account_samples: Mutex::new(HashMap::new()),
        })
    }

    pub fn snapshot(&self) -> Result<LocalResourceSnapshot> {
        self.reconcile()?;
        let records = rows(&self.db.lock().unwrap())?;
        let mut used = LocalResourceUsage::default();
        let mut gpu_used = HashMap::<String, u64>::new();
        let active: Vec<_> = records.iter().filter_map(|r| r.allocation.as_ref()).collect();
        (used.cpu_millis, used.memory_bytes) = scheduler::cpu_memory_usage(&self.settings, &active);
        for binding in active {
            used.processes += 1;
            for gpu in &binding.gpus {
                *gpu_used.entry(gpu.device_id.clone()).or_default() += gpu.memory_bytes;
            }
        }
        used.gpus = self
            .settings
            .capacity
            .gpus
            .iter()
            .map(|gpu| LocalGpuCapacity {
                device_id: gpu.device_id.clone(),
                memory_bytes: gpu_used.get(&gpu.device_id).copied().unwrap_or(0),
            })
            .collect();
        Ok(LocalResourceSnapshot {
            pool_id: self.settings.pool_id.clone(),
            capacity: self.settings.capacity.clone(),
            defaults: ExecutionResources {
                cpu_millis: Some(self.settings.default_cpu_millis),
                memory_bytes: Some(self.settings.default_memory_bytes),
                gpu_count: Some(0),
                gpu_memory_bytes: None,
            },
            used,
            queued: records.iter().filter(|r| r.allocation.is_none()).count() as u64,
            uncertain: records.iter().filter(|r| r.uncertain).count() as u64,
            enforcement: if self.settings.user_environment.is_some() {
                "container_user_cgroup"
            } else {
                "reservations_only"
            }.into(),
        })
    }

    fn normalize(&self, request: &ExecutionRequest) -> Result<Need> {
        let need = Need::for_request(&self.settings, request)?;
        if request.env.keys().any(|k| {
            matches!(
                k.as_str(),
                "CUDA_VISIBLE_DEVICES"
                    | "NVIDIA_VISIBLE_DEVICES"
                    | "AROS_RESOURCE_CPU_MILLIS"
                    | "AROS_RESOURCE_MEMORY_BYTES"
            )
        }) {
            return Err(invalid("resource-owned environment cannot be overridden; select GPUs using resources.gpu_count"));
        }
        Ok(need)
    }

    fn enqueue(
        self: &Arc<Self>,
        user_id: &str,
        request: &ExecutionRequest,
        directory: &Path,
        backend: &BackendConfig,
    ) -> Result<ResourceLease> {
        let mut need = self.normalize(request)?;
        let target = job_control::admission_target(directory)?;
        let owner = target.identity()?;
        let id = lease_id(user_id, directory);
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let existing: Option<(String, String, String, bool)> = tx.query_row(
            "SELECT user_id,directory,backend,allocation IS NOT NULL OR COALESCE(json_extract(need,'$.owner_lock'),json_extract(need,'$.lock_id'),?2)<>?2
             FROM leases WHERE id=?1", params![id, owner],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional().map_err(sql)?;
        // A successor inherits the accepted reservation, including older
        // fixed CPU defaults. Only a new queue entry uses the current defaults.
        if let Some((user, path, stored_backend, conflict)) = existing {
            if user != user_id || Path::new(&path) != directory
                || serde_json::from_str::<serde_json::Value>(&stored_backend)? != serde_json::to_value(backend)?
                || conflict
            {
                return Err(invalid("resource request already has a different owner or allocation"));
            }
        } else {
            need.owner_lock = Some(owner.clone());
            tx.execute(
                "INSERT INTO leases(id,user_id,directory,backend,need,created_ms) VALUES(?1,?2,?3,?4,?5,?6)",
                params![id,user_id,directory.to_string_lossy(),serde_json::to_string(backend)?,serde_json::to_string(&need)?,now_ms()],
            ).map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        drop(db);
        self.notify();
        Ok(ResourceLease {
            pool: self.clone(),
            id,
            owner,
            #[cfg(target_os = "linux")]
            queue_dir: Some(target.directory),
            directory: directory.into(),
            check_on_drop: Some(backend.clone()),
        })
    }

    fn plan(&self, lease: &ResourceLease, seen_revision: &mut Option<i64>) -> Result<Option<GrantPlan>> {
        let id = lease.id.as_str();
        self.reconcile()?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction().map_err(sql)?;
        let revision: i64 = tx
            .query_row("SELECT revision FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        // Unchanged waiters read one scalar; no queue/receipt rescans.
        if *seen_revision == Some(revision) {
            return Ok(None);
        }
        *seen_revision = Some(revision);
        let records = rows(&tx)?;
        let own = records
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| invalid("resource request lost its queue identity"))?;
        if let Some(binding) = &own.allocation {
            return Ok(Some(GrantPlan {
                revision,
                binding: binding.clone(),
            }));
        }
        if !own.ready {
            // Reconciliation may have withdrawn a detached waiter. Only its
            // live supervisor can restore readiness, outside the pool lock.
            drop(tx);
            drop(db);
            *seen_revision = None;
            lease.wait_for_owner()?;
            return Ok(None);
        }
        let fairness = grant_history(&tx)?;
        tx.commit().map_err(sql)?;
        drop(db);
        // Candidate ranking only uses this snapshot. Queue insertion, release
        // and cancellation must not wait for it; commit checks its revision.
        Ok(
            scheduler::plan(&self.settings, &records, &fairness, now_ms(), Some(id))
                .map(|binding| GrantPlan { revision, binding }),
        )
    }

    fn release_unstarted_allocation(&self, user_id: &str, directory: &Path) -> Result<()> {
        self.db.lock().unwrap().execute(
            "UPDATE leases SET allocation=NULL,ready=0,uncertain=0 WHERE user_id=?1 AND directory=?2",
            params![user_id, directory.to_string_lossy()],
        ).map_err(sql)?;
        self.notify();
        Ok(())
    }

    fn waiting_for_resources(&self, user_id: &str, directory: &Path) -> Result<bool> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction().map_err(sql)?;
        let id: Option<String> = tx.query_row(
            "SELECT id FROM leases WHERE user_id=?1 AND directory=?2 AND ready=1 AND allocation IS NULL",
            params![user_id, directory.to_string_lossy()],
            |row| row.get(0),
        ).optional().map_err(sql)?;
        let Some(id) = id else { return Ok(false); };
        let mut records = selected_rows(&tx, "WHERE allocation IS NOT NULL OR id=?1", [&id])?;
        if scheduler::plan(&self.settings, &records, &HashMap::new(), now_ms(), None).is_none() {
            return Ok(true);
        }
        let queued = selected_rows(&tx, "WHERE allocation IS NULL AND ready=1 AND id<>?1", [&id])?;
        if queued.is_empty() {
            return Ok(false);
        }
        records.extend(queued);
        let fairness = grant_history(&tx)?;
        tx.commit().map_err(sql)?;
        drop(db);
        Ok(scheduler::plan(&self.settings, &records, &fairness, now_ms(), Some(&id)).is_none())
    }

    /// Native backend-slot acquisition happens outside SQLite. Publish the
    /// computed allocation only while its complete scheduling snapshot matches.
    fn commit(&self, plan: &GrantPlan) -> Result<bool> {
        let mut db = self.db.lock().unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let revision: i64 = tx
            .query_row("SELECT revision FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        if revision != plan.revision {
            return Ok(false);
        }
        let updated = tx
            .execute(
                "UPDATE leases SET allocation=?2 WHERE id=?1 AND allocation IS NULL",
                params![plan.binding.lease_id, serde_json::to_string(&plan.binding)?],
            )
            .map_err(sql)?;
        if updated != 0 {
            tx.execute(
                "UPDATE pool SET grant_seq=grant_seq+1 WHERE singleton=1",
                [],
            )
            .map_err(sql)?;
            tx.execute("INSERT INTO fairness(user_id,last_grant) SELECT ?1,grant_seq FROM pool WHERE singleton=1 ON CONFLICT(user_id) DO UPDATE SET last_grant=excluded.last_grant", [&plan.binding.user_id]).map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(true)
    }

    pub(crate) fn remove(&self, id: &str, directory: &Path) -> Result<()> {
        self.remove_owned(id, directory, &job_control::admission_owner(directory)?)
    }

    fn remove_owned(&self, id: &str, directory: &Path, owner: &str) -> Result<()> {
        let removed = self.db
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM leases WHERE id=?1 AND directory=?2
                 AND COALESCE(json_extract(need,'$.owner_lock'),json_extract(need,'$.lock_id'),?3)=?3",
                params![id, directory.to_string_lossy(), owner],
            )
            .map_err(sql)?;
        if removed != 0 {
            self.notify();
        }
        Ok(())
    }
    fn uncertain(&self, id: &str) -> Result<()> {
        // A missing owner cannot accept a grant. Keep its queue identity for
        // reattachment, and keep charging any allocation that already exists.
        let changed = self.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE leases SET ready=CASE WHEN allocation IS NULL THEN 0 ELSE ready END,
                 uncertain=allocation IS NOT NULL
                 WHERE id=?1 AND ((allocation IS NULL AND ready=1) OR (allocation IS NOT NULL AND uncertain=0))",
                [id],
            )
            .map_err(sql)?;
        if changed != 0 {
            self.notify();
        }
        Ok(())
    }

    fn lock_orphan(&self, id: &str, directory: &Path, expected: Option<&str>) -> Result<Option<fs::File>> {
        // Dispatch publishes both files before admission. Never create a new lock
        // in place of an inaccessible owner's lock and infer that its job exited.
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.join("owner.lock"))
            .and_then(|owner| {
                FileExt::try_lock_exclusive(&owner)?;
                fs::metadata(directory.join("receipt.json"))?;
                Ok(owner)
            });
        match lock {
            Ok(owner) => {
                if let Some(expected) = expected {
                    if !job_control::owner_attached(directory, expected)? {
                        self.uncertain(id)?;
                        return Ok(None);
                    }
                }
                Ok(Some(owner))
            }
            Err(error) if crate::platform::lock_is_contended(&error) => Ok(None),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                self.uncertain(id)?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Observe only outstanding leases, never completed execution history.
    /// Remote native IO uses the shared observer queue; owner locks exclude dispatch.
    fn reconcile(&self) -> Result<()> {
        let Ok(mut last) = self.reconciled.try_lock() else {
            return Ok(());
        };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return Ok(());
        }
        *last = Some(Instant::now());
        let records = rows(&self.db.lock().unwrap())?;
        for record in records {
            let Some(owner) = self.lock_orphan(&record.id, &record.directory, record.need.owner_lock.as_deref())? else {
                continue;
            };
            if record.allocation.is_some()
                && matches!(record.backend, BackendConfig::Container { .. })
            {
                self.uncertain(&record.id)?;
                drop(owner);
                crate::observations::refresh_resource(&self.root, &record.id, &record.backend)?;
            } else if record.allocation.is_none()
                || native::finished(&record.directory, &record.backend).unwrap_or(false)
            {
                self.remove(&record.id, &record.directory)?;
            } else {
                self.uncertain(&record.id)?;
            }
        }
        Ok(())
    }

    pub(crate) fn observe_lease(root: &Path, id: &str) -> Result<()> {
        let pool = Self::reopen(root)?;
        let stored: Option<(String, String, Option<String>)> = pool
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT directory,backend,COALESCE(json_extract(need,'$.owner_lock'),json_extract(need,'$.lock_id')) FROM leases WHERE id=?1 AND allocation IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((directory, backend, owner)) = stored else {
            return Ok(());
        };
        let directory = PathBuf::from(directory);
        let backend: BackendConfig = serde_json::from_str(&backend)?;
        if let Some(_owner) = pool.lock_orphan(id, &directory, owner.as_deref())? {
            if native::finished(&directory, &backend).unwrap_or(false) {
                pool.remove(id, &directory)?;
            } else {
                pool.uncertain(id)?;
            }
        }
        Ok(())
    }
    pub(crate) fn notify(&self) {
        let mut epoch = self.signal.0.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        self.signal.1.notify_all();
    }
    fn wait(&self, previous: u64) {
        let epoch = self.signal.0.lock().unwrap();
        if *epoch == previous {
            let _ = self
                .signal
                .1
                .wait_timeout(epoch, POOL_WAIT)
                .unwrap();
        }
    }
}

fn migrate_reservations(db: &Connection, settings: &Settings) -> Result<()> {
    if settings.user_environment.is_none() {
        return Ok(());
    }
    let mut changed = false;
    for record in selected_rows(db, "WHERE coalesce(json_extract(need,'$.accounting_version'),0)=0", [])? {
        let Ok(request) = storage::read_json::<ExecutionRequest>(&record.directory.join("request.json")) else {
            continue;
        };
        let mut need = record.need;
        need.accounting_version = 1;
        if request.resources.is_none() {
            need.cpu_millis = 0;
            need.memory_bytes = 0;
        }
        let allocation = record.allocation.map(|mut binding| {
            binding.cpu_millis = need.cpu_millis;
            binding.memory_bytes = need.memory_bytes;
            binding
        });
        db.execute(
            "UPDATE leases SET need=?2,allocation=?3 WHERE id=?1",
            params![record.id, serde_json::to_string(&need)?, allocation.as_ref().map(serde_json::to_string).transpose()?],
        ).map_err(sql)?;
        changed = true;
    }
    if changed {
        db.execute("UPDATE pool SET revision=revision+1 WHERE singleton=1", []).map_err(sql)?;
    }
    Ok(())
}

fn open_database(root: &Path) -> Result<(PathBuf, Connection)> {
    fs::create_dir_all(root)?;
    let root = fs::canonicalize(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    }
    let db = Connection::open(root.join("resources.sqlite3")).map_err(sql)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(sql)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS pool(singleton INTEGER PRIMARY KEY CHECK(singleton=1),settings TEXT NOT NULL,grant_seq INTEGER NOT NULL DEFAULT 0,revision INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS leases(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT UNIQUE NOT NULL,user_id TEXT NOT NULL,directory TEXT NOT NULL,backend TEXT NOT NULL,need TEXT NOT NULL,created_ms INTEGER NOT NULL,ready INTEGER NOT NULL DEFAULT 0,allocation TEXT,uncertain INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS fairness(user_id TEXT PRIMARY KEY,last_grant INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS leases_legacy_accounting ON leases(seq) WHERE coalesce(json_extract(need,'$.accounting_version'),0)=0;
        CREATE TRIGGER IF NOT EXISTS leases_insert_revision AFTER INSERT ON leases BEGIN UPDATE pool SET revision=revision+1 WHERE singleton=1; END;
        CREATE TRIGGER IF NOT EXISTS leases_delete_revision AFTER DELETE ON leases BEGIN UPDATE pool SET revision=revision+1 WHERE singleton=1; END;
        CREATE TRIGGER IF NOT EXISTS leases_update_revision AFTER UPDATE OF ready,allocation ON leases WHEN old.ready != new.ready OR old.allocation IS NOT new.allocation BEGIN UPDATE pool SET revision=revision+1 WHERE singleton=1; END;
        PRAGMA user_version=1;").map_err(sql)?;
    Ok((root, db))
}

pub(crate) struct ResourceLease {
    pool: Arc<LocalResourcePool>,
    id: String,
    owner: String,
    #[cfg(target_os = "linux")]
    queue_dir: Option<Arc<cap_std::fs::Dir>>,
    directory: PathBuf,
    check_on_drop: Option<BackendConfig>,
}
impl ResourceLease {
    pub(crate) fn release_after_exit(mut self) {
        self.check_on_drop = None;
    }

    fn set_ready(&self, ready: bool) -> Result<()> {
        self.pool
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE leases SET ready=?2 WHERE id=?1 AND ready<>?2",
                params![self.id, ready],
            )
            .map_err(sql)?;
        self.pool.notify();
        Ok(())
    }

    pub(crate) fn while_blocked(&self, wait: impl FnOnce() -> Result<()>) -> Result<()> {
        self.set_ready(false)?;
        wait()?;
        self.set_ready(true)
    }

    // The original directory can return after a move or an outage. Only a
    // successful stat of the open directory itself can establish its removal.
    fn check_queue_dir(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(dir) = &self.queue_dir {
            use cap_std::fs::MetadataExt;
            if dir.dir_metadata().is_ok_and(|meta| meta.nlink() == 0)
                && !job_control::owner_attached(&self.directory, &self.owner)?
            {
                let id = self.directory.file_name().unwrap_or_default().to_string_lossy();
                return Err(ExecutionError::Disconnected(id.into_owned()));
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn admitted(mut self) -> Self {
        self.queue_dir = None;
        self
    }

    fn wait_for_owner(&self) -> Result<()> {
        self.while_blocked(|| loop {
            let epoch = *self.pool.signal.0.lock().unwrap();
            if job_control::owner_attached(&self.directory, &self.owner)? {
                return Ok(());
            }
            self.check_queue_dir()?;
            self.pool.wait(epoch);
        })
    }

    pub(crate) fn acquire<T>(
        &self,
        receipt: &mut ExecutionReceipt,
        detached: bool,
        mut acquire_slot: impl FnMut() -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let attached = || job_control::owner_attached(&self.directory, &self.owner);
        self.set_ready(true)?;
        let mut seen_revision = None;
        #[cfg(target_os = "linux")]
        let mut peers = peers::PeerWake::Unarmed;
        loop {
            let epoch = *self.pool.signal.0.lock().unwrap();
            self.check_queue_dir()?;
            let paused = crate::job_control::pause_requested(&self.directory)?;
            let cancelled = self.directory.join("cancel").exists();
            let plan = if paused || cancelled {
                None
            } else {
                self.pool.plan(self, &mut seen_revision)?
            };
            if !paused && !cancelled && plan.is_none() {
                #[cfg(target_os = "linux")]
                if detached && peers.wait(&self.pool.root, seen_revision, POOL_WAIT) {
                    continue;
                }
                self.pool.wait(epoch);
                continue;
            }
            // The supervisor still holds the original lock. A replacement path
            // cannot accept its receipt or supply control for the queued job.
            if !attached()? {
                self.wait_for_owner()?;
                seen_revision = None;
                continue;
            }
            if cancelled {
                return Ok(None);
            }
            let Some(plan) = plan else {
                self.while_blocked(|| {
                    job_control::await_queued(&self.directory, receipt, || self.check_queue_dir())
                })?;
                seen_revision = None;
                continue;
            };
            // Legacy owners may release a file slot without a pool revision.
            // A competing allocation can also invalidate the initial plan.
            seen_revision = None;
            // A GPU/memory wait owns neither a native execution slot nor
            // an allocation. Native IO never holds the pool database lock.
            if let Some(slot) = acquire_slot()? {
                if !attached()? {
                    continue;
                }
                if self.directory.join("cancel").exists() {
                    return Ok(None);
                }
                if crate::job_control::pause_requested(&self.directory)? {
                    continue;
                }
                if self.pool.commit(&plan)? {
                    receipt.resources = Some(plan.binding);
                    storage::write_json(&self.directory.join("receipt.json"), receipt)?;
                    self.pool.notify();
                    return Ok(Some(slot));
                }
                // Peers can wake together. If the pool revision changed while
                // taking a slot, release it and rank the current queue again.
                if cfg!(target_os = "linux") && detached {
                    continue;
                }
            }
            self.pool.wait(epoch);
        }
    }
}
impl Drop for ResourceLease {
    fn drop(&mut self) {
        if self.check_on_drop.as_ref().is_none_or(|backend| {
            job_control::owner_attached(&self.directory, &self.owner).unwrap_or(false)
                && native::finished(&self.directory, backend).unwrap_or(false)
        }) {
            let _ = self.pool.remove_owned(&self.id, &self.directory, &self.owner);
        } else {
            let _ = self.pool.uncertain(&self.id);
        }
    }
}
