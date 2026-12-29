use super::*;
use crate::LocalExecutor;
use aros_protocol::{ExecutionLimits, ExecutionStatus};

const GIB: u64 = 1024 * 1024 * 1024;

fn config() -> LocalResourcePoolConfig {
    LocalResourcePoolConfig {
        max_processes: 8,
        cpu_millis: Some(8000),
        memory_bytes: Some(32 * GIB),
        default_cpu_millis: 4000,
        default_memory_bytes: 16 * GIB,
        user_environment: Some(UserEnvironmentResources {
            cpu_millis: 4000,
            memory_bytes: 16 * GIB,
            container_slice_prefix: "research-users".into(),
        }),
        ..Default::default()
    }
}

fn backend() -> BackendConfig {
    BackendConfig::Container {
        network: None,
        backend_id: "research".into(),
        engine: "docker".into(),
        endpoint: "unix:///var/run/docker.sock".into(),
        image: "research".into(),
        max_concurrent: 8,
    }
}

#[test]
fn implicit_cpu_grants_preserve_memory_and_saved_or_explicit_amounts() {
    let settings = LocalResourcePoolConfig {
        max_processes: 4, cpu_millis: Some(1500), memory_bytes: Some(2 * GIB),
        default_memory_bytes: GIB, ..Default::default()
    }.resolve(None, true).unwrap();
    let implicit = Need::for_request(&settings, &ExecutionRequest::default()).unwrap();
    let mut work = scheduler::allocate(&settings, &implicit, &[], "first").unwrap();
    let grant = |need: &Need, active: &ExecutionResourceBinding| scheduler::allocate(&settings, need, &[active], "second");
    assert_eq!(grant(&implicit, &work).unwrap().cpu_millis, 500);

    let mut legacy = serde_json::to_value(&implicit).unwrap();
    legacy.as_object_mut().unwrap().remove("flexible_cpu");
    assert!(grant(&serde_json::from_value(legacy).unwrap(), &work).is_none());
    let limited = Need::for_request(&settings, &ExecutionRequest {
        limits: ExecutionLimits { cpu_cores: Some(1.0), ..Default::default() },
        ..Default::default()
    }).unwrap();
    assert!(grant(&limited, &work).is_none());

    work.memory_bytes += 1;
    assert!(grant(&implicit, &work).is_none());
    work.memory_bytes -= 1;
    work.cpu_millis = settings.capacity.cpu_millis;
    assert!(grant(&implicit, &work).is_none());
}

#[test]
fn explicit_resources_keep_their_reservation_under_larger_policy_limits() {
    let temp = tempfile::tempdir().unwrap();
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), config()).unwrap());
    let executor = LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
    executor.bind_local_resources(pool.clone(), "user").unwrap();
    let policy = crate::ExecutionPolicy {
        limits: ExecutionLimits { cpu_cores: Some(4.0), memory_bytes: Some(16 * GIB), ..Default::default() },
        ..Default::default()
    };
    let original = ExecutionRequest {
        resources: Some(ExecutionResources { cpu_millis: Some(250), memory_bytes: Some(300_000_000), ..Default::default() }),
        ..Default::default()
    };
    let mut request = policy.apply(&original, &backend());
    let need = pool.normalize(&request).unwrap();
    let mut receipt = crate::process::new_receipt(&request);
    receipt.resources = scheduler::allocate(&pool.settings, &need, &[], "user");
    let binding = receipt.resources.as_ref().unwrap();
    assert_eq!((binding.cpu_millis, binding.memory_bytes), (250, 300_000_000));
    executor.apply_resource_environment(&backend(), &mut request, &receipt);
    assert_eq!(request.limits.cpu_cores, Some(0.25));
    assert_eq!(request.limits.memory_bytes, Some(300_000_000));
    assert_eq!(request.env["AROS_RESOURCE_CPU_MILLIS"], "250");
    assert_eq!(request.env["AROS_RESOURCE_MEMORY_BYTES"], "300000000");
    assert!(original.limits.cpu_cores.is_none());
    assert!(original.limits.memory_bytes.is_none());

    let mut smaller_limit = policy.apply(&original, &backend());
    smaller_limit.limits.cpu_cores = Some(0.0005);
    smaller_limit.limits.memory_bytes = Some(100_000_000);
    executor.apply_resource_environment(&backend(), &mut smaller_limit, &receipt);
    assert_eq!(smaller_limit.limits.cpu_cores, Some(0.0005));
    assert_eq!(smaller_limit.limits.memory_bytes, Some(100_000_000));

    let mut local = original.clone();
    executor.apply_resource_environment(&BackendConfig::Local { max_concurrent: 1 }, &mut local, &receipt);
    assert!(local.limits.cpu_cores.is_none());
    assert!(local.limits.memory_bytes.is_none());
}

#[test]
fn retained_user_allocations_share_the_native_ceiling_without_rewriting_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("pool");
    let pool = Arc::new(LocalResourcePool::open(&root, config()).unwrap());
    let mut leases = Vec::new();
    let mut owners = Vec::new();
    let mut receipts = Vec::new();
    for index in 0..5 {
        let directory = temp.path().join(format!("running-{index}"));
        fs::create_dir(&directory).unwrap();
        let owner = open_lock(&directory.join("owner.lock")).unwrap();
        owner.lock_exclusive().unwrap();
        owners.push(owner);
        let request = ExecutionRequest {
            execution_id: format!("original-{index}"),
            resources: Some(ExecutionResources { cpu_millis: Some(4000), ..Default::default() }),
            ..Default::default()
        };
        storage::write_json(&directory.join("request.json"), &request).unwrap();
        let lease = pool.enqueue("original-user", &request, &directory, &backend()).unwrap();
        let need = pool.normalize(&request).unwrap();
        let mut allocation = scheduler::allocate(&pool.settings, &need, &[], "original-user").unwrap();
        allocation.lease_id = lease.id.clone();
        pool.db.lock().unwrap().execute("UPDATE leases SET allocation=?2,ready=1 WHERE id=?1",
            params![lease.id, serde_json::to_string(&allocation).unwrap()]).unwrap();
        let mut receipt = crate::process::new_receipt(&request);
        receipt.status = ExecutionStatus::Running;
        receipt.backend_execution_id = Some(format!("native-{index}"));
        receipt.resources = Some(allocation);
        storage::write_json(&directory.join("receipt.json"), &receipt).unwrap();
        receipts.push(fs::read(directory.join("receipt.json")).unwrap());
        leases.push(lease);
    }
    let before = rows(&pool.db.lock().unwrap()).unwrap();
    let reopened = LocalResourcePool::reopen(&root).unwrap();
    let usage = reopened.snapshot().unwrap().used;
    assert_eq!((usage.processes, usage.cpu_millis, usage.memory_bytes), (5, 4000, 16 * GIB));
    let after = rows(&reopened.db.lock().unwrap()).unwrap();
    for (index, (old, new)) in before.iter().zip(&after).enumerate() {
        assert_eq!((&old.id, old.seq, old.created_ms, old.ready), (&new.id, new.seq, new.created_ms, new.ready));
        assert_eq!(serde_json::to_value(&old.allocation).unwrap(), serde_json::to_value(&new.allocation).unwrap());
        assert_eq!(serde_json::to_value(&old.need).unwrap(), serde_json::to_value(&new.need).unwrap());
        assert_eq!(fs::read(new.directory.join("receipt.json")).unwrap(), receipts[index]);
    }
    let active: Vec<_> = after.iter().filter_map(|record| record.allocation.as_ref()).collect();
    let small = reopened.normalize(&ExecutionRequest {
        resources: Some(ExecutionResources { cpu_millis: Some(250), memory_bytes: Some(300_000_000), ..Default::default() }),
        ..Default::default()
    }).unwrap();
    assert!(scheduler::allocate(&reopened.settings, &small, &active, "other-user").is_some());
    assert!(scheduler::allocate(&reopened.settings, &small, &active, "original-user").is_none());
    let mut ungrouped = active[0].clone();
    ungrouped.enforcement = "reservations_only".into();
    let mut mixed = active.clone();
    mixed.push(&ungrouped);
    assert_eq!(scheduler::cpu_memory_usage(&reopened.settings, &mixed), (8000, 32 * GIB));
    let mut personal = reopened.settings.clone();
    personal.user_environment = None;
    assert_eq!(scheduler::cpu_memory_usage(&personal, &active), (20000, 80 * GIB));
}

#[test]
fn a_reused_path_cannot_adopt_or_release_another_queued_owner() {
    let temp = tempfile::tempdir().unwrap();
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), config()).unwrap());
    let directory = temp.path().join("job");
    let retained = temp.path().join("original");
    fs::create_dir(&directory).unwrap();
    let owner = open_lock(&directory.join("owner.lock")).unwrap();
    owner.lock_exclusive().unwrap();
    let request = ExecutionRequest { execution_id: "job".into(), ..Default::default() };
    storage::write_json(&directory.join("receipt.json"), &crate::process::new_receipt(&request)).unwrap();
    let enqueue = || pool.enqueue("user", &request, &directory, &backend());
    let original = enqueue().unwrap();
    fs::rename(&directory, &retained).unwrap();
    fs::create_dir(&directory).unwrap();
    open_lock(&directory.join("owner.lock")).unwrap();
    assert!(enqueue().is_err());
    pool.remove(&original.id, &directory).unwrap();
    assert_eq!(pool.snapshot().unwrap().queued, 1);
    fs::rename(&directory, temp.path().join("replacement")).unwrap();
    fs::rename(&retained, &directory).unwrap();
    drop(original);
    assert_eq!(pool.snapshot().unwrap().queued, 0);
}

#[test]
fn detached_waiter_yields_the_slot_until_its_original_owner_returns() {
    let temp = tempfile::tempdir().unwrap();
    let settings = LocalResourcePoolConfig { max_processes: 1, ..config() };
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), settings).unwrap());
    let waiting = |user: &str| {
        let directory = temp.path().join(user);
        fs::create_dir(&directory).unwrap();
        let owner = open_lock(&directory.join("owner.lock")).unwrap();
        owner.lock_exclusive().unwrap();
        let request = ExecutionRequest { execution_id: user.into(), ..Default::default() };
        storage::write_json(&directory.join("receipt.json"), &crate::process::new_receipt(&request)).unwrap();
        let lease = pool.enqueue(user, &request, &directory, &backend()).unwrap();
        lease.set_ready(true).unwrap();
        (owner, lease)
    };
    let (_a, first) = waiting("first");
    let (_b, second) = waiting("second");
    let away = temp.path().join("away");
    fs::rename(&first.directory, &away).unwrap();
    assert!(pool.lock_orphan(&first.id, &first.directory, Some(&first.owner)).unwrap().is_none());
    let other = pool.plan(&second, &mut None).unwrap().expect("free slot");
    fs::rename(&away, &first.directory).unwrap();
    let mut revision = None;
    assert!(pool.plan(&first, &mut revision).unwrap().is_none());
    assert!(!pool.commit(&other).unwrap());
    let original = pool.plan(&first, &mut revision).unwrap().expect("original queue position");
    assert!(pool.commit(&original).unwrap());
    pool.uncertain(&first.id).unwrap();
    let snapshot = pool.snapshot().unwrap();
    assert_eq!((snapshot.used.processes, snapshot.uncertain), (1, 1));
    assert!(pool.plan(&second, &mut None).unwrap().is_none());
}

#[test]
fn only_ready_contenders_load_grants_and_keep_their_turn_after_a_pause() {
    let temp = tempfile::tempdir().unwrap();
    let settings = LocalResourcePoolConfig { max_processes: 1, ..config() };
    let pool = Arc::new(LocalResourcePool::open(temp.path(), settings).unwrap());
    let enqueue = |user| {
        let directory = temp.path().join(user);
        fs::create_dir(&directory).unwrap();
        open_lock(&directory.join("owner.lock")).unwrap();
        pool.enqueue(user, &ExecutionRequest::default(), &directory, &backend()).unwrap()
    };
    let first = enqueue("first");
    let second = enqueue("second");
    first.set_ready(true).unwrap();
    second.set_ready(true).unwrap();
    second.set_ready(false).unwrap();
    pool.db.lock().unwrap().execute(
        "INSERT INTO fairness VALUES('first', 2), ('second', 1), ('idle', 3)", []
    ).unwrap();
    let history = grant_history(&pool.db.lock().unwrap()).unwrap();
    assert_eq!(history, HashMap::from([("first".into(), 2)]));
    second.set_ready(true).unwrap();
    assert!(pool.waiting_for_resources("first", &first.directory).unwrap());
    assert!(!pool.waiting_for_resources("second", &second.directory).unwrap());
}

#[test]
fn unrequested_services_leave_shared_capacity_for_other_accounts_and_explicit_work() {
    let temp = tempfile::tempdir().unwrap();
    let pool = LocalResourcePool::open(temp.path(), config()).unwrap();
    let shared = pool.normalize(&ExecutionRequest::default()).unwrap();
    let explicit = pool.normalize(&ExecutionRequest {
        resources: Some(ExecutionResources::default()),
        ..Default::default()
    }).unwrap();
    let mut active = Vec::new();
    for user in ["first", "second", "third", "fourth", "fifth"] {
        let refs: Vec<_> = active.iter().collect();
        active.push(scheduler::allocate(&pool.settings, &shared, &refs, user).unwrap());
    }
    assert_eq!(scheduler::cpu_memory_usage(&pool.settings, &active.iter().collect::<Vec<_>>()), (0, 0));
    for user in ["first", "second"] {
        let refs: Vec<_> = active.iter().collect();
        active.push(scheduler::allocate(&pool.settings, &explicit, &refs, user).unwrap());
    }
    let refs: Vec<_> = active.iter().collect();
    assert_eq!(scheduler::cpu_memory_usage(&pool.settings, &refs), (8000, 32 * GIB));
    assert!(scheduler::allocate(&pool.settings, &explicit, &refs, "third").is_none());
    assert!(scheduler::allocate(&pool.settings, &explicit, &refs, "first").is_none());
    active.push(scheduler::allocate(&pool.settings, &shared, &refs, "sixth").unwrap());
    assert!(scheduler::allocate(&pool.settings, &shared, &active.iter().collect::<Vec<_>>(), "seventh").is_none());
    let smaller = pool.normalize(&ExecutionRequest {
        resources: Some(ExecutionResources { cpu_millis: Some(1000), memory_bytes: Some(GIB), ..Default::default() }),
        ..Default::default()
    }).unwrap();
    assert!(scheduler::allocate(&pool.settings, &smaller, &[&active[5]], "first").is_none());
    assert!(scheduler::allocate(&pool.settings, &smaller, &[&active[5]], "another").is_some());
}

#[test]
fn legacy_accounting_keeps_queue_identity_order_pause_and_native_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let pool_root = temp.path().join("pool");
    let pool = Arc::new(LocalResourcePool::open(&pool_root, config()).unwrap());
    let mut leases = Vec::new();
    let mut owners = Vec::new();
    let mut receipts = Vec::new();
    for (index, explicit) in [false, true, false].into_iter().enumerate() {
        let directory = temp.path().join(format!("execution-{index}"));
        fs::create_dir(&directory).unwrap();
        let owner = open_lock(&directory.join("owner.lock")).unwrap();
        owner.lock_exclusive().unwrap();
        owners.push(owner);
        let request = ExecutionRequest {
            execution_id: format!("original-{index}"),
            resources: explicit.then(ExecutionResources::default),
            ..Default::default()
        };
        storage::write_json(&directory.join("request.json"), &request).unwrap();
        let mut receipt = crate::process::new_receipt(&request);
        if index == 2 {
            receipt.status = ExecutionStatus::Paused;
            storage::write_json(&directory.join("job-control.json"), &serde_json::json!({"sequence":19,"action":"pause"})).unwrap();
        }
        storage::write_json(&directory.join("receipt.json"), &receipt).unwrap();
        receipts.push(fs::read(directory.join("receipt.json")).unwrap());
        let lease = pool.enqueue(&format!("user-{index}"), &request, &directory, &backend()).unwrap();
        let old_need = serde_json::json!({"cpu_millis":4000,"memory_bytes":16*GIB,"gpu_count":0,"gpu_memory_bytes":null});
        let allocation = if index < 2 {
            let mut binding = scheduler::allocate(&pool.settings, &Need::for_request(&pool.settings, &ExecutionRequest {
                resources: Some(ExecutionResources::default()), ..Default::default()
            }).unwrap(), &[], &format!("user-{index}")).unwrap();
            binding.lease_id = lease.id.clone();
            Some(serde_json::to_string(&binding).unwrap())
        } else { None };
        pool.db.lock().unwrap().execute("UPDATE leases SET need=?2,allocation=?3,ready=?4 WHERE id=?1", params![lease.id, old_need.to_string(), allocation, index != 2]).unwrap();
        leases.push(lease);
    }
    let before = rows(&pool.db.lock().unwrap()).unwrap();
    let reopened = LocalResourcePool::reopen(&pool_root).unwrap();
    let after = rows(&reopened.db.lock().unwrap()).unwrap();
    for (old, new) in before.iter().zip(&after) {
        assert_eq!((&old.id, old.seq, old.created_ms, old.ready, &old.user_id, &old.directory),
            (&new.id, new.seq, new.created_ms, new.ready, &new.user_id, &new.directory));
        assert_eq!(new.need.accounting_version, 1);
    }
    assert_eq!(after[0].allocation.as_ref().unwrap().memory_bytes, 0);
    assert_eq!(after[1].allocation.as_ref().unwrap().memory_bytes, 16 * GIB);
    assert_eq!(after[2].need.memory_bytes, 0);
    assert!(after[2].allocation.is_none() && !after[2].ready);
    let usage = reopened.snapshot().unwrap();
    assert_eq!((usage.used.processes, usage.used.cpu_millis, usage.used.memory_bytes, usage.queued), (2, 4000, 16 * GIB, 1));
    for (index, record) in after.iter().enumerate() {
        assert_eq!(fs::read(record.directory.join("receipt.json")).unwrap(), receipts[index]);
    }
    assert!(crate::job_control::pause_requested(&after[2].directory).unwrap());
    let again = LocalResourcePool::reopen(&pool_root).unwrap();
    assert_eq!(again.snapshot().unwrap().used.memory_bytes, 16 * GIB);
}

#[test]
fn unreserved_work_keeps_effective_native_limits_and_user_thread_settings() {
    let temp = tempfile::tempdir().unwrap();
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), config()).unwrap());
    let executor = LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
    executor.bind_local_resources(pool.clone(), "user").unwrap();
    let mut request = ExecutionRequest {
        limits: ExecutionLimits { cpu_cores: Some(1.0), memory_bytes: Some(2 * GIB), ..Default::default() },
        ..Default::default()
    };
    request.env.insert("MKL_NUM_THREADS".into(), "2".into());
    let mut receipt = crate::process::new_receipt(&request);
    receipt.resources = scheduler::allocate(&pool.settings, &pool.normalize(&request).unwrap(), &[], "user");
    executor.apply_resource_environment(&backend(), &mut request, &receipt);
    assert_eq!(receipt.resources.as_ref().unwrap().cpu_millis, 0);
    assert_eq!(request.env["AROS_RESOURCE_CPU_MILLIS"], "1000");
    assert_eq!(request.env["AROS_RESOURCE_MEMORY_BYTES"], (2 * GIB).to_string());
    assert_eq!(request.env["OPENBLAS_NUM_THREADS"], "1");
    assert_eq!(request.env["MKL_NUM_THREADS"], "2");
    assert_eq!(request.limits.cpu_cores, Some(1.0));
    assert_eq!(request.limits.memory_bytes, Some(2 * GIB));
}

#[test]
fn only_idle_automatic_reservations_follow_the_host() {
    let config = LocalResourcePoolConfig::default();
    let current = config.resolve(None, true).unwrap();
    let mut earlier = current.clone();
    earlier.capacity.cpu_millis += config.default_cpu_millis;
    earlier.capacity.max_processes += 1;
    earlier.capacity.memory_bytes += GIB;

    assert_eq!(config.resolve(Some(&earlier), false).unwrap(), earlier);
    assert_eq!(config.resolve(Some(&earlier), true).unwrap(), current);

    let pinned = LocalResourcePoolConfig {
        cpu_millis: Some(earlier.capacity.cpu_millis),
        ..Default::default()
    }.resolve(Some(&earlier), true).unwrap();
    assert_eq!(pinned.capacity.memory_bytes, current.capacity.memory_bytes);
    assert_eq!(config.resolve(Some(&pinned), true).unwrap(), pinned);

    let mut legacy = serde_json::to_value(&earlier).unwrap();
    for field in ["automatic_cpu", "automatic_memory"] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let legacy: Settings = serde_json::from_value(legacy).unwrap();
    assert_eq!(config.resolve(Some(&legacy), true).unwrap(), legacy);
}

#[test]
fn a_replaced_execution_directory_cannot_report_a_lost_supervisor_for_the_original_job() {
    use crate::process::{ExecutionIo, Reservation};

    let temp = tempfile::tempdir().unwrap();
    let capacity = LocalResourcePoolConfig { user_environment: None, ..config() };
    let pool = Arc::new(LocalResourcePool::open(temp.path().join("pool"), capacity).unwrap());
    let executor = LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
    executor.bind_local_resources(pool.clone(), "one").unwrap();
    let request = ExecutionRequest {
        execution_id: "queued".into(),
        command: vec!["unused".into()],
        ..Default::default()
    };
    let Reservation::New(reserved) = executor.reserve(&request, ExecutionIo::Pipes).unwrap() else { panic!() };
    let directory = &reserved.directory;
    let backend = executor.stored_backend(directory).unwrap();
    let _lease = pool.enqueue("one", &request, directory, &backend).unwrap();
    // Older CLI pools wrote the very same identity under lock_id.
    pool.db.lock().unwrap().execute(
        "UPDATE leases SET need=json_remove(json_set(need,'$.lock_id',json_extract(need,'$.owner_lock')),'$.owner_lock')",
        [],
    ).unwrap();
    let original = temp.path().join("offline");
    fs::rename(directory, &original).unwrap();
    assert!(executor.reserve(&request, ExecutionIo::Pipes).is_err());
    assert!(executor.cancel_pending(request.clone()).is_err());
    assert!(!directory.exists());
    fs::create_dir(directory).unwrap();
    for name in ["request.json", "backend.json", "receipt.json", "io.json", "owner.lock"] {
        fs::copy(original.join(name), directory.join(name)).unwrap();
    }
    let read = executor.receipt_snapshot("queued");
    assert!(read.is_err(), "replacement returned {read:?}");
    let observed = executor.receipt_observed("queued").unwrap().unwrap();
    assert_eq!(observed.status, ExecutionStatus::Unknown);
    assert!(observed.backend_id.is_none());
    let control = executor.job_control("queued", Some(&observed)).unwrap();
    assert_eq!(control.state, aros_protocol::JobControlState::Unknown);
    assert!(control.error.is_some());
    let saved: ExecutionReceipt = storage::read_json(&directory.join("receipt.json")).unwrap();
    assert_eq!(saved.status, ExecutionStatus::Queued);
    assert!(executor.request_cancel("queued").is_err());
    assert!(!directory.join("cancel").exists());
    fs::rename(directory, temp.path().join("replacement")).unwrap();
    fs::rename(original, directory).unwrap();
    assert_eq!(executor.receipt_observed("queued").unwrap().unwrap().status, ExecutionStatus::Queued);
}

#[test]
fn a_missing_execution_does_not_free_its_slot_or_block_other_users() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("pool");
    let pool = Arc::new(LocalResourcePool::open(&root, config()).unwrap());
    let directory = temp.path().join("active");
    let original = temp.path().join("unmounted");
    let backend = BackendConfig::Local { max_concurrent: 2 };
    let request = ExecutionRequest::default();
    fs::create_dir(&directory).unwrap();
    let owner = open_lock(&directory.join("owner.lock")).unwrap();
    owner.lock_exclusive().unwrap();
    let lease = pool.enqueue("one", &request, &directory, &backend).unwrap();
    let mut receipt = crate::process::new_receipt(&request);
    lease.acquire(&mut receipt, false, || Ok(Some(()))).unwrap().unwrap();

    fs::rename(&directory, &original).unwrap();
    let observer = LocalResourcePool::reopen(&root).unwrap();
    let snapshot = observer.snapshot().unwrap();
    assert_eq!((snapshot.used.processes, snapshot.uncertain), (1, 1));
    assert!(!directory.exists());
    fs::create_dir(&directory).unwrap();
    LocalResourcePool::observe_lease(&root, &lease.id).unwrap();
    assert!(!directory.join("owner.lock").exists());
    let replacement = open_lock(&directory.join("owner.lock")).unwrap();
    let executor = LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
    executor.bind_local_resources(pool.clone(), "one").unwrap();
    assert!(executor.release_unstarted_allocation(&directory).is_err());
    assert!(executor.release_resources_for_purge(&directory).is_err());

    let other = temp.path().join("other");
    fs::create_dir(&other).unwrap();
    let second = open_lock(&other.join("owner.lock")).unwrap();
    second.lock_exclusive().unwrap();
    let next = pool.enqueue("two", &request, &other, &backend).unwrap();
    next.set_ready(true).unwrap();
    assert!(pool.plan(&next, &mut None).unwrap().is_some());
    assert_eq!(observer.snapshot().unwrap().used.processes, 1);

    drop(replacement);
    fs::rename(&directory, temp.path().join("replacement")).unwrap();
    fs::rename(&original, &directory).unwrap();
    drop(lease);
    let snapshot = observer.snapshot().unwrap();
    assert_eq!((snapshot.used.processes, snapshot.uncertain), (0, 0));
}

#[test]
fn a_detached_waiter_keeps_its_place_until_the_original_lock_returns() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("pool");
    let pool = Arc::new(LocalResourcePool::open(&root, config()).unwrap());
    let directory = temp.path().join("queued");
    let original = temp.path().join("offline");
    let backend = BackendConfig::Local { max_concurrent: 1 };
    let request = ExecutionRequest::default();
    fs::create_dir(&directory).unwrap();
    let owner = open_lock(&directory.join("owner.lock")).unwrap();
    owner.lock_exclusive().unwrap();
    let lease = pool.enqueue("first", &request, &directory, &backend).unwrap();
    lease.set_ready(true).unwrap();
    let first = || rows(&pool.db.lock().unwrap()).unwrap().remove(0);
    let before = first();
    let grant = pool.plan(&lease, &mut None).unwrap().unwrap();

    fs::rename(&directory, &original).unwrap();
    fs::create_dir(&directory).unwrap();
    let replacement = open_lock(&directory.join("owner.lock")).unwrap();
    let snapshot = LocalResourcePool::reopen(&root).unwrap().snapshot().unwrap();
    assert_eq!((snapshot.queued, snapshot.used.processes), (1, 0));
    assert!(!first().ready);
    assert!(!pool.commit(&grant).unwrap());
    assert!(pool.enqueue("first", &request, &directory, &backend).is_err());
    assert!(!job_control::owner_attached(&directory, &lease.owner).unwrap());
    assert!(!first().ready);
    let mut revision = None;

    drop(replacement);
    fs::rename(&directory, temp.path().join("replacement")).unwrap();
    fs::rename(&original, &directory).unwrap();
    assert!(pool.plan(&lease, &mut revision).unwrap().is_none());
    assert!(pool.plan(&lease, &mut revision).unwrap().is_some());
    let after = first();
    assert!(after.ready);
    assert_eq!((after.id, after.seq, after.created_ms), (before.id, before.seq, before.created_ms));
}
