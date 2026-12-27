use super::config::Settings;
use super::{Need, Record};
use aros_protocol::{ExecutionGpuAllocation, ExecutionResourceBinding};
use std::collections::HashMap;

/// A slow native slot probe must not monopolize the scheduler's first choice.
/// Plan later candidates against the resources of all earlier choices. These
/// allocations are temporary calculations, never additional durable owners.
/// Commit still compares the original pool revision before allocating anything.
pub(super) fn for_request(
    settings: &Settings,
    mut rows: Vec<Record>,
    mut fairness: HashMap<String, i64>,
    now_ms: i64,
    id: &str,
) -> Option<ExecutionResourceBinding> {
    let mut sequence = fairness.values().copied().max().unwrap_or(0);
    loop {
        let (chosen, binding) = choose(settings, &rows, &fairness, now_ms)?;
        if chosen == id {
            return Some(binding);
        }
        sequence += 1;
        fairness.insert(binding.user_id.clone(), sequence);
        rows.iter_mut().find(|r| r.id == chosen)?.allocation = Some(binding);
    }
}

/// Select one feasible request. Current dominant resource share and last grant
/// sequence order users; each user's earliest feasible request is preferred.
/// Backend slots and compute resources are considered together. An aged head
/// reserves what it needs while unrelated spare capacity remains usable.
pub(super) fn choose(
    settings: &Settings,
    rows: &[Record],
    fairness: &HashMap<String, i64>,
    now_ms: i64,
) -> Option<(String, ExecutionResourceBinding)> {
    let active: Vec<_> = rows.iter().filter_map(|r| r.allocation.as_ref()).collect();
    let mut users: HashMap<&str, Vec<&ExecutionResourceBinding>> = HashMap::new();
    for binding in &active {
        users.entry(&binding.user_id).or_default().push(binding);
    }
    let shares: HashMap<_, _> = users
        .iter()
        .map(|(user, bindings)| (*user, share(settings, bindings)))
        .collect();
    let mut backend_usage = HashMap::new();
    for record in rows.iter().filter(|r| r.allocation.is_some()) {
        *backend_usage.entry(backend_key(record)).or_insert(0usize) += 1;
    }
    let mut pending: Vec<_> = rows
        .iter()
        .filter(|r| {
            r.ready
                && r.allocation.is_none()
                && backend_usage.get(&backend_key(r)).copied().unwrap_or(0)
                    < r.backend.max_concurrent()
        })
        .collect();
    pending.sort_by(|a, b| {
        let aged_a = now_ms.saturating_sub(a.created_ms) as u64 >= settings.starvation_guard_ms;
        let aged_b = now_ms.saturating_sub(b.created_ms) as u64 >= settings.starvation_guard_ms;
        aged_b.cmp(&aged_a).then_with(|| {
            if aged_a {
                return a.seq.cmp(&b.seq);
            }
            if a.user_id == b.user_id {
                return a.seq.cmp(&b.seq);
            }
            shares
                .get(a.user_id.as_str())
                .unwrap_or(&0.0)
                .total_cmp(shares.get(b.user_id.as_str()).unwrap_or(&0.0))
            .then_with(|| {
                fairness
                    .get(&a.user_id)
                    .unwrap_or(&0)
                    .cmp(fairness.get(&b.user_id).unwrap_or(&0))
            })
            .then_with(|| a.seq.cmp(&b.seq))
        })
    });
    let head = *pending.first()?;
    let aged = now_ms.saturating_sub(head.created_ms) as u64 >= settings.starvation_guard_ms;
    for record in &pending {
        let protect = aged && record.id != head.id;
        let reserve = (protect && record.need.gpu_count != 0 && head.need.gpu_count != 0)
            .then_some(&head.need);
        if reserve.is_some() && backend_key(head) == backend_key(record) {
            let occupied = backend_usage.get(&backend_key(head)).copied().unwrap_or(0);
            if occupied + 1 >= head.backend.max_concurrent() {
                continue;
            }
        }
        if let Some(mut binding) =
            place(settings, &record.need, &active, &record.user_id, reserve)
        {
            if protect && !preserves_head(settings, &head.need, &head.user_id, &active, &binding) {
                continue;
            }
            binding.lease_id = record.id.clone();
            binding.user_id = record.user_id.clone();
            return Some((record.id.clone(), binding));
        }
    }
    None
}

fn backend_key(record: &Record) -> (&std::path::Path, &str) {
    (
        record.directory.parent().unwrap_or(&record.directory),
        record.backend.id(),
    )
}

fn preserves_head(
    settings: &Settings,
    need: &Need,
    user_id: &str,
    active: &[&ExecutionResourceBinding],
    candidate: &ExecutionResourceBinding,
) -> bool {
    let mut after = active.to_vec();
    after.push(candidate);
    if after.len() < settings.capacity.max_processes as usize
        && cpu_memory_usage(settings, &after) == cpu_memory_usage(settings, active)
    {
        return true;
    }
    // A different account can consume common capacity but cannot delay
    // the release of the head account's own allowance.
    fits_capacity(settings, need, &after, (candidate.user_id == user_id).then_some(user_id))
}

fn share(settings: &Settings, bindings: &[&ExecutionResourceBinding]) -> f64 {
    let c = &settings.capacity;
    let (cpu, memory) = cpu_memory_usage(settings, bindings);
    let mut value = (bindings.len() as f64 / c.max_processes as f64)
        .max(cpu as f64 / c.cpu_millis as f64)
        .max(memory as f64 / c.memory_bytes as f64);
    for gpu in &c.gpus {
        let used: u64 = bindings
            .iter()
            .flat_map(|b| &b.gpus)
            .filter(|b| b.device_id == gpu.device_id)
            .map(|b| b.memory_bytes)
            .sum();
        value = value.max(used as f64 / gpu.memory_bytes as f64);
    }
    value
}

pub(super) fn cpu_memory_usage(settings: &Settings, active: &[&ExecutionResourceBinding]) -> (u64, u64) {
    let mut users = HashMap::<&str, (u64, u64)>::new();
    let (mut cpu, mut memory) = (0u64, 0u64);
    for binding in active {
        if let Some(environment) = &settings.user_environment {
            if binding.enforcement == "container_user_cgroup" {
                let used = users.entry(&binding.user_id).or_default();
                used.0 = used.0.saturating_add(binding.cpu_millis).min(environment.cpu_millis);
                used.1 = used.1.saturating_add(binding.memory_bytes).min(environment.memory_bytes);
                continue;
            }
        }
        cpu = cpu.saturating_add(binding.cpu_millis);
        memory = memory.saturating_add(binding.memory_bytes);
    }
    for (user_cpu, user_memory) in users.into_values() {
        cpu = cpu.saturating_add(user_cpu);
        memory = memory.saturating_add(user_memory);
    }
    (cpu, memory)
}

fn fits_capacity(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: Option<&str>,
) -> bool {
    let capacity = &settings.capacity;
    let (used_cpu, used_memory) = cpu_memory_usage(settings, active);
    if active.len() >= capacity.max_processes as usize
        || need.cpu_millis > capacity.cpu_millis.saturating_sub(used_cpu)
        || need.memory_bytes > capacity.memory_bytes.saturating_sub(used_memory)
    {
        return false;
    }
    if let (Some(user), Some(id)) = (&settings.user_environment, user_id) {
        let own: Vec<_> = active.iter().copied().filter(|binding| binding.user_id == id).collect();
        let (own_cpu, own_memory) = cpu_memory_usage(settings, &own);
        return need.cpu_millis <= user.cpu_millis.saturating_sub(own_cpu)
            && need.memory_bytes <= user.memory_bytes.saturating_sub(own_memory);
    }
    true
}

pub(super) fn allocate(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: &str,
) -> Option<ExecutionResourceBinding> {
    place(settings, need, active, user_id, None)
}

fn place(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: &str,
    reserve: Option<&Need>,
) -> Option<ExecutionResourceBinding> {
    if !fits_capacity(settings, need, active, Some(user_id)) {
        return None;
    }
    let capacity = &settings.capacity;
    let mut devices = Vec::new();
    let mut contested = Vec::new();
    let mut available = 0usize;
    for gpu in &capacity.gpus {
        let allocations: Vec<_> = active
            .iter()
            .flat_map(|b| &b.gpus)
            .filter(|b| b.device_id == gpu.device_id)
            .collect();
        let used: u64 = allocations.iter().map(|b| b.memory_bytes).sum();
        if allocations.iter().any(|b| b.exclusive) {
            continue;
        }
        let free = gpu.memory_bytes.saturating_sub(used);
        let demand = reserve
            .map(|job| job.gpu_memory_bytes.unwrap_or(gpu.memory_bytes))
            .filter(|&size| size <= gpu.memory_bytes);
        let ready = demand.is_some_and(|size| size <= free);
        if ready {
            available += 1;
        }
        let amount = match need.gpu_memory_bytes {
            None if !allocations.is_empty() => continue,
            None => gpu.memory_bytes,
            Some(amount) => amount,
        };
        if amount > free {
            continue;
        }
        let left = free - amount;
        let device = ExecutionGpuAllocation {
            device_id: gpu.device_id.clone(),
            memory_bytes: amount,
            exclusive: need.gpu_memory_bytes.is_none(),
        };
        if demand.is_some_and(|size| size > left) {
            contested.push((ready, left, device));
        } else {
            devices.push((left, device));
        }
    }
    // Prefer best fits that leave the queue head unaffected. Until it has
    // enough devices, give every busy card it could use a chance to drain.
    devices.sort_by(|a, b| (a.0, &a.1.device_id).cmp(&(b.0, &b.1.device_id)));
    let reserved = reserve.map_or(0, |job| job.gpu_count as usize);
    if available >= reserved && devices.len() < need.gpu_count as usize {
        contested.sort_by(|a, b| (a.0, a.1, &a.2.device_id).cmp(&(b.0, b.1, &b.2.device_id)));
        let busy = contested.partition_point(|(ready, _, _)| !ready);
        contested.truncate(busy + (available - reserved));
        devices.extend(contested.into_iter().map(|(_, left, gpu)| (left, gpu)));
    }
    if devices.len() < need.gpu_count as usize {
        return None;
    }
    Some(ExecutionResourceBinding {
        pool_id: settings.pool_id.clone(),
        lease_id: String::new(),
        user_id: user_id.into(),
        cpu_millis: need.cpu_millis,
        memory_bytes: need.memory_bytes,
        gpus: devices
            .into_iter()
            .take(need.gpu_count as usize)
            .map(|(_, b)| b)
            .collect(),
        enforcement: if settings.user_environment.is_some() {
            "container_user_cgroup"
        } else {
            "reservations_only"
        }.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::{LocalGpuCapacity, LocalResourcePoolConfig, UserEnvironmentResources};
    use crate::BackendConfig;

    fn settings() -> Settings {
        LocalResourcePoolConfig {
            max_processes: 8,
            cpu_millis: Some(8000),
            memory_bytes: Some(32 * 1024 * 1024 * 1024),
            user_environment: Some(UserEnvironmentResources {
                cpu_millis: 4000,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                container_slice_prefix: "research-users".into(),
            }),
            ..Default::default()
        }
        .resolve(None, true)
        .unwrap()
    }

    fn request(id: &str, user: &str, seq: i64) -> Record {
        Record {
            seq,
            id: id.into(),
            user_id: user.into(),
            directory: std::path::PathBuf::from(user).join(id),
            backend: BackendConfig::Container {
                network: None,
                backend_id: "container".into(),
                engine: "docker".into(),
                endpoint: "unix:///var/run/docker.sock".into(),
                image: "existing".into(),
                max_concurrent: 8,
            },
            need: Need {
                accounting_version: 1,
                lock_id: None,
                cpu_millis: 4000,
                memory_bytes: 16 * 1024 * 1024 * 1024,
                gpu_count: 0,
                gpu_memory_bytes: None,
            },
            created_ms: seq,
            ready: true,
            allocation: None,
            uncertain: false,
        }
    }

    #[test]
    fn an_account_at_its_limit_only_holds_the_needed_pool_capacity() {
        let mut pool = settings();
        let mut running = request("full", "alpha", 1);
        running.allocation = allocate(&pool, &running.need, &[], "alpha");
        let mut head = request("waiting", "alpha", 2);
        head.need.cpu_millis = 1000;
        head.need.memory_bytes = 1 << 30;
        let mut other = request("free", "beta", 3);
        other.need = head.need.clone();
        let rows = [running, head, other];
        let next = |pool: &Settings| {
            choose(pool, &rows, &HashMap::new(), 100_000).map(|(id, _)| id)
        };
        assert_eq!(next(&pool).as_deref(), Some("free"));
        pool.capacity.max_processes = 2;
        assert!(next(&pool).is_none());
        pool.capacity.max_processes = 3;
        pool.capacity.cpu_millis = 5999;
        assert!(next(&pool).is_none());
        pool.capacity.cpu_millis = 6000;
        pool.capacity.memory_bytes = (18 << 30) - 1;
        assert!(next(&pool).is_none());
        assert_eq!(choose(&pool, &rows[1..], &HashMap::new(), 100_000).unwrap().0, "waiting");
    }

    fn full_pool(settings: &Settings) -> Vec<Record> {
        let mut first = request("first-running", "first", 1);
        first.allocation = allocate(settings, &first.need, &[], &first.user_id);
        let mut second = request("second-running", "second", 2);
        second.allocation = allocate(
            settings,
            &second.need,
            &[first.allocation.as_ref().unwrap()],
            &second.user_id,
        );
        assert!(second.allocation.is_some());
        let mut shared = request("existing-user-work", "first", 4);
        shared.need.cpu_millis = 0;
        shared.need.memory_bytes = 0;
        vec![
            first,
            second,
            request("aged-new-user", "third", 3),
            shared,
        ]
    }

    #[test]
    fn aged_new_user_allows_shared_capacity_work_then_receives_released_capacity() {
        let mut settings = settings();
        let mut rows = full_pool(&settings);
        let now = settings.starvation_guard_ms as i64 + 10;
        let fairness = HashMap::new();
        assert_eq!(
            choose(&settings, &rows, &fairness, now).unwrap().0,
            "existing-user-work"
        );
        assert!(for_request(
            &settings,
            full_pool(&settings),
            HashMap::new(),
            now,
            "existing-user-work",
        )
        .is_some());

        rows[3].user_id = "fourth".into();
        assert_eq!(choose(&settings, &rows, &fairness, now).unwrap().0, "existing-user-work");
        rows[3].user_id = "first".into();
        if let BackendConfig::Container { max_concurrent, .. } = &mut rows[3].backend {
            *max_concurrent = 1;
        }
        assert!(choose(&settings, &rows, &fairness, now).is_none());
        if let BackendConfig::Container { max_concurrent, .. } = &mut rows[3].backend {
            *max_concurrent = 8;
        }
        settings.capacity.max_processes = 3;
        assert!(choose(&settings, &rows, &fairness, now).is_none());
        settings.capacity.max_processes = 8;
        rows.remove(1);
        assert_eq!(
            choose(&settings, &rows, &fairness, now).unwrap().0,
            "aged-new-user"
        );
    }

    #[test]
    fn shared_capacity_work_preserves_an_aged_heads_gpu_reservation() {
        let mut settings = settings();
        settings.capacity.gpus.push(LocalGpuCapacity {
            device_id: "GPU-one".into(),
            memory_bytes: 32 * 1024 * 1024 * 1024,
        });
        let mut rows = full_pool(&settings);
        rows[2].need.gpu_count = 1;
        rows[3].need.gpu_count = 1;
        let now = settings.starvation_guard_ms as i64 + 10;
        assert!(choose(&settings, &rows, &HashMap::new(), now).is_none());
        rows[3].need.gpu_count = 0;
        assert_eq!(
            choose(&settings, &rows, &HashMap::new(), now).unwrap().0,
            "existing-user-work"
        );
    }

    #[test]
    fn a_shared_job_can_use_the_devices_left_over_after_reserving_for_the_head() {
        let mut pool = settings();
        let mut tasks = full_pool(&pool);
        tasks[2].need.gpu_count = 2;
        tasks[3].need.gpu_count = 1;
        let now = pool.starvation_guard_ms as i64 + 10;
        let first = |pool: &Settings| choose(pool, &tasks, &HashMap::new(), now);
        for (id, can_start) in [("a", false), ("b", false), ("c", true)] {
            pool.capacity.gpus.push(LocalGpuCapacity {
                device_id: id.into(),
                memory_bytes: 40 << 30,
            });
            assert_eq!(first(&pool).is_some(), can_start);
        }
        tasks[3].allocation = Some(first(&pool).unwrap().1);
        tasks.remove(1);
        let (name, grant) = choose(&pool, &tasks, &HashMap::new(), now).unwrap();
        assert_eq!(name, "aged-new-user");
        assert_eq!(grant.gpus.len(), 2);
    }

    #[test]
    fn backfill_uses_a_smaller_device_instead_of_delaying_the_large_job() {
        let mut pool = settings();
        let mut batch = [
            request("in-use", "x", 1),
            request("next", "y", 2),
            request("last", "z", 3),
        ];
        pool.capacity.gpus.push(LocalGpuCapacity {
            device_id: "large".into(),
            memory_bytes: 80 << 30,
        });
        for (item, gib) in batch.iter_mut().zip([72u64, 60, 8]) {
            item.need.gpu_count = 1;
            item.need.gpu_memory_bytes = Some(gib << 30);
            item.need.cpu_millis = 500;
            item.need.memory_bytes = 1 << 30;
        }
        batch[0].allocation = allocate(&pool, &batch[0].need, &[], "x");
        let now = pool.starvation_guard_ms as i64 + 10;
        assert!(choose(&pool, &batch, &HashMap::new(), now).is_none());
        pool.capacity.gpus.push(LocalGpuCapacity {
            device_id: "small".into(),
            memory_bytes: 24 << 30,
        });
        let (name, allocation) = choose(&pool, &batch, &HashMap::new(), now).unwrap();
        assert_eq!(name, "last");
        assert_eq!(allocation.gpus[0].device_id, "small");
        batch[2].directory = batch[1].directory.with_file_name("last");
        if let BackendConfig::Container { max_concurrent, .. } = &mut batch[1].backend {
            *max_concurrent = 1;
        }
        assert!(choose(&pool, &batch, &HashMap::new(), now).is_none());
    }
}
