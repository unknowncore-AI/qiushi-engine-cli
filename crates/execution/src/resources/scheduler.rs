use super::config::Settings;
use super::{Need, Record};
use aros_protocol::{ExecutionGpuAllocation, ExecutionResourceBinding};
use std::collections::HashMap;

struct Pending<'a> {
    record: &'a Record,
    aged: bool,
    share: f64,
    last_grant: i64,
}

pub(super) fn plan(
    settings: &Settings,
    rows: &[Record],
    fairness: &HashMap<String, i64>,
    now_ms: i64,
    target: Option<&str>,
) -> Option<ExecutionResourceBinding> {
    let active: Vec<_> = rows.iter().filter_map(|r| r.allocation.as_ref()).collect();
    if active.len() >= settings.capacity.max_processes as usize {
        return None;
    }
    let mut users: HashMap<&str, Vec<&ExecutionResourceBinding>> = HashMap::new();
    for binding in &active {
        users.entry(&binding.user_id).or_default().push(binding);
    }
    let shares: HashMap<_, _> = users
        .into_iter()
        .map(|(user, bindings)| (user, share(settings, &bindings)))
        .collect();
    let mut backend_usage = HashMap::new();
    for record in rows.iter().filter(|r| r.allocation.is_some()) {
        *backend_usage.entry(backend_key(record)).or_insert(0usize) += 1;
    }
    let mut pending: Vec<_> = rows
        .iter()
        .filter(|r| r.ready && r.allocation.is_none())
        .map(|record| Pending {
            record,
            aged: now_ms.saturating_sub(record.created_ms).max(0) as u64
                >= settings.starvation_guard_ms,
            share: shares.get(record.user_id.as_str()).copied().unwrap_or_default(),
            last_grant: fairness.get(&record.user_id).copied().unwrap_or_default(),
        })
        .collect();
    let mut sequence = fairness.values().copied().max().unwrap_or(0);
    let mut planned = Vec::new();
    while active.len() + planned.len() < settings.capacity.max_processes as usize {
        pending.sort_by(|a, b| {
            b.aged.cmp(&a.aged).then_with(|| {
                if a.aged {
                    return a.record.seq.cmp(&b.record.seq);
                }
                a.share.total_cmp(&b.share)
                    .then_with(|| a.last_grant.cmp(&b.last_grant))
                    .then_with(|| a.record.seq.cmp(&b.record.seq))
            })
        });
        let projected: Vec<_> = active.iter().copied().chain(&planned).collect();
        let (index, binding) = next_grant(settings, &projected, active.len(), &pending, &backend_usage)?;
        if target.is_none_or(|id| id == binding.lease_id) {
            return Some(binding);
        }
        let record = pending.remove(index).record;
        *backend_usage.entry(backend_key(record)).or_default() += 1;
        let user_id = &record.user_id;
        let own: Vec<_> = projected
            .into_iter()
            .filter(|b| b.user_id == *user_id)
            .chain([&binding])
            .collect();
        let current = share(settings, &own);
        sequence += 1;
        for other in &mut pending {
            if other.record.user_id == *user_id {
                other.share = current;
                other.last_grant = sequence;
            }
        }
        planned.push(binding);
    }
    None
}

fn next_grant(
    settings: &Settings,
    active: &[&ExecutionResourceBinding],
    running: usize,
    pending: &[Pending<'_>],
    backend_usage: &HashMap<(&std::path::Path, &str), usize>,
) -> Option<(usize, ExecutionResourceBinding)> {
    let mut available = pending
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            backend_usage.get(&backend_key(p.record)).copied().unwrap_or(0)
                < p.record.backend.max_concurrent()
        })
        .peekable();
    let first = available.peek()?.1;
    let head = first.record;
    // Any single allocation that rules out the head must have left by its
    // first opportunity. Keep all other allocations and all planned grants.
    let backfill = std::cell::LazyCell::new(|| {
        let (held, planned) = active.split_at(running);
        let cpu = settings.capacity.cpu_millis.saturating_sub(head.need.cpu_millis);
        let memory = settings.capacity.memory_bytes.saturating_sub(head.need.memory_bytes);
        let mut survivors = Vec::with_capacity(active.len());
        let mut reserve_cpu = head.need.cpu_millis;
        for &binding in held {
            if binding.cpu_millis <= cpu && binding.memory_bytes <= memory {
                survivors.push(binding);
            } else {
                // These CPUs will be free before the head can run.
                reserve_cpu = reserve_cpu.saturating_sub(binding.cpu_millis);
            }
        }
        survivors.extend_from_slice(planned);
        (survivors, reserve_cpu)
    });
    for (index, candidate) in available {
        let record = candidate.record;
        let reserve = first.aged && record.id != head.id;
        let last_slot = reserve
            && backend_key(record) == backend_key(head)
            && backend_usage.get(&backend_key(head)).copied().unwrap_or(0) + 1
                >= head.backend.max_concurrent();
        if last_slot && head.need.gpu_count > 0 && record.need.gpu_count > 0 {
            continue;
        }
        let (remaining, reserve_cpu) = if reserve && !last_slot && settings.user_environment.is_none()
            && !head.need.flexible_cpu && head.need.gpu_count == 0 && record.need.gpu_count == 0
        {
            (backfill.0.as_slice(), backfill.1)
        } else {
            (active, if reserve { head.need.cpu_millis } else { 0 })
        };
        let gpu_head = (reserve && head.need.gpu_count > 0).then_some(&head.need);
        if let Some(mut binding) =
            allocate_around(settings, &record.need, active, &record.user_id, reserve_cpu, gpu_head)
        {
            if reserve && !preserves_head(settings, &head.need, &head.user_id, remaining, &binding) {
                continue;
            }
            binding.lease_id = record.id.clone();
            return Some((index, binding));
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
    // Another user's work cannot consume the head user's personal allowance.
    // The shared pool must still have room when that allowance becomes available.
    (candidate.user_id != user_id || within_user_limit(settings, need, &after, user_id))
        && pool_cpu_grant(settings, need, &after, 0).is_some()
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

pub(super) fn allocate(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: &str,
) -> Option<ExecutionResourceBinding> {
    allocate_around(settings, need, active, user_id, 0, None)
}

fn within_user_limit(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: &str,
) -> bool {
    let Some(user) = &settings.user_environment else { return true };
    let own: Vec<_> = active.iter().copied().filter(|binding| binding.user_id == user_id).collect();
    let (cpu, memory) = cpu_memory_usage(settings, &own);
    need.cpu_millis <= user.cpu_millis.saturating_sub(cpu)
        && need.memory_bytes <= user.memory_bytes.saturating_sub(memory)
}

fn pool_cpu_grant(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    reserve_cpu: u64,
) -> Option<u64> {
    let capacity = &settings.capacity;
    let (used_cpu, used_memory) = cpu_memory_usage(settings, active);
    let remaining = capacity.cpu_millis.saturating_sub(used_cpu);
    let cpu_millis = if need.flexible_cpu {
        need.cpu_millis.min(remaining.saturating_sub(reserve_cpu))
    } else {
        need.cpu_millis
    };
    if active.len() >= capacity.max_processes as usize
        || cpu_millis > remaining
        || (need.cpu_millis > 0 && cpu_millis == 0)
        || need.memory_bytes > capacity.memory_bytes.saturating_sub(used_memory)
    {
        return None;
    }
    Some(cpu_millis)
}

fn allocate_around(
    settings: &Settings,
    need: &Need,
    active: &[&ExecutionResourceBinding],
    user_id: &str,
    reserve_cpu: u64,
    head: Option<&Need>,
) -> Option<ExecutionResourceBinding> {
    if !within_user_limit(settings, need, active, user_id) {
        return None;
    }
    let cpu_millis = pool_cpu_grant(settings, need, active, reserve_cpu)?;
    let capacity = &settings.capacity;
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Impact {
        Unchanged,
        Draining,
        TakesReadyCard,
    }

    let mut ready = 0usize;
    let mut devices = Vec::new();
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
        let required = head
            .map(|h| h.gpu_memory_bytes.unwrap_or(gpu.memory_bytes))
            .filter(|&bytes| bytes <= gpu.memory_bytes);
        let fits_head = required.is_some_and(|bytes| free >= bytes);
        ready += usize::from(fits_head);
        let amount = match need.gpu_memory_bytes {
            None if !allocations.is_empty() => continue,
            None => gpu.memory_bytes,
            Some(amount) => amount,
        };
        let Some(remaining) = free.checked_sub(amount) else {
            continue;
        };
        let impact = match required {
            Some(bytes) if free < bytes => Impact::Draining,
            Some(bytes) if remaining < bytes => Impact::TakesReadyCard,
            _ => Impact::Unchanged,
        };
        devices.push((
            (impact, remaining),
            ExecutionGpuAllocation {
                device_id: gpu.device_id.clone(),
                memory_bytes: amount,
                exclusive: need.gpu_memory_bytes.is_none(),
            },
        ));
    }
    // When short of cards, let eligible busy devices drain. Otherwise keep
    // enough ready cards for the head, preferring space it cannot use.
    let wanted = head.map_or(0, |h| h.gpu_count as usize);
    if ready < wanted {
        devices.retain(|((impact, _), _)| *impact == Impact::Unchanged);
    }
    devices.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.device_id.cmp(&b.1.device_id))
    });
    let count = need.gpu_count as usize;
    devices.truncate(count);
    let taken = devices
        .iter()
        .filter(|((impact, _), _)| *impact == Impact::TakesReadyCard)
        .count();
    if devices.len() < count || taken > ready.saturating_sub(wanted) {
        return None;
    }
    Some(ExecutionResourceBinding {
        pool_id: settings.pool_id.clone(),
        lease_id: String::new(),
        user_id: user_id.into(),
        cpu_millis,
        memory_bytes: need.memory_bytes,
        gpus: devices.into_iter().map(|(_, b)| b).collect(),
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
                owner_lock: None,
                accounting_version: 1,
                flexible_cpu: false,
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
    fn backfill_preserves_the_first_opportunity_for_an_aged_head() {
        const GIB: u64 = 1 << 30;
        let mut settings = settings();
        settings.user_environment = None;
        settings.capacity.cpu_millis = 2000;
        settings.capacity.memory_bytes = 8 * GIB;
        let row = |seq, cpu, memory, running| {
            let mut job = request(&format!("job-{seq}"), "a", seq);
            job.backend = BackendConfig::Local { max_concurrent: 8 };
            job.need.cpu_millis = cpu;
            job.need.memory_bytes = memory;
            if running {
                job.allocation = allocate(&settings, &job.need, &[], &job.user_id);
            }
            job
        };
        let cpu = |rows: &[Record], target| {
            plan(&settings, rows, &HashMap::new(), i64::MAX, Some(target)).map(|b| b.cpu_millis)
        };
        let grant = |rows: &[Record], target| cpu(rows, target).is_some();
        // The 1000 must leave. The other 200 may stay, as may newly planned work.
        let mut rows = [
            row(1, 1000, GIB, true), row(2, 200, GIB, true),
            row(3, 1600, GIB, false), row(4, 200, GIB, false), row(5, 1, GIB, false),
        ];
        assert!(grant(&rows, "job-4"));
        assert!(!grant(&rows, "job-5"));
        rows[3].need.cpu_millis += 1;
        assert!(!grant(&rows, "job-4"));
        rows[3].need.flexible_cpu = true;
        assert_eq!(cpu(&rows, "job-4"), Some(200));
        assert!(!grant(&rows, "job-5"));
        rows[1] = row(2, 399, GIB, true);
        assert_eq!(cpu(&rows, "job-4"), Some(1));
        rows[1] = row(2, 400, GIB, true);
        assert!(!grant(&rows, "job-4"));
        rows[1] = row(2, 200, GIB, true);
        rows[3].need.flexible_cpu = false;
        rows[3].need.cpu_millis -= 1;
        rows[0].allocation = None;
        assert!(!grant(&rows, "job-4"));
        rows[0] = row(1, 1000, GIB, true);
        for record in &mut rows {
            record.backend = BackendConfig::Local { max_concurrent: 3 };
        }
        assert!(!grant(&rows, "job-4"));

        // Either 800 could leave first. An extra 400 would delay the 1200 in both cases.
        let pair = [
            row(1, 800, GIB, true), row(2, 800, GIB, true),
            row(3, 1200, GIB, false), row(4, 400, GIB, false),
        ];
        assert!(!grant(&pair, "job-4"));
        let mut memory = [
            row(1, 300, 3 * GIB, true), row(2, 1000, 6 * GIB, false),
            row(3, 300, 2 * GIB, false),
        ];
        assert!(grant(&memory, "job-3"));
        memory[2].need.flexible_cpu = true;
        assert_eq!(cpu(&memory, "job-3"), Some(300));
        memory[0] = row(1, 1900, 3 * GIB, true);
        assert_eq!(cpu(&memory, "job-3"), Some(100));
        memory[2].need.memory_bytes += 1;
        assert!(!grant(&memory, "job-3"));
    }

    #[test]
    fn simulated_grants_update_user_share_without_reordering_aged_requests() {
        let mut settings = settings();
        settings.capacity.max_processes = 2;
        let mut rows = [
            request("a2", "a", 2),
            request("b1", "b", 3),
            request("a1", "a", 1),
        ];
        for row in &mut rows {
            row.need.cpu_millis = 500;
            row.need.memory_bytes = 1 << 20;
        }
        let fairness = HashMap::new();
        let admitted = |id, now| plan(&settings, &rows, &fairness, now, Some(id)).is_some();
        let aged = settings.starvation_guard_ms as i64 + 4;
        // A clock adjustment must not grant priority to requests dated in the future.
        assert!(!admitted("a2", 0));
        assert!(admitted("b1", 0));
        assert!(admitted("a1", 4));
        assert!(!admitted("a2", 4));
        assert!(admitted("b1", 4));
        assert!(admitted("a1", aged));
        assert!(admitted("a2", aged));
        assert!(!admitted("b1", aged));
    }

    #[test]
    fn an_aged_users_personal_limit_does_not_block_another_users_spare_capacity() {
        let mut settings = settings();
        let mut running = request("active", "a", 1);
        running.allocation = allocate(&settings, &running.need, &[], "a");
        let mut rows = vec![running, request("head", "a", 2), request("other", "b", 3)];
        for row in &mut rows[1..] {
            row.need.cpu_millis = 1000;
            row.need.memory_bytes = 1 << 30;
        }
        let now = settings.starvation_guard_ms as i64 + 10;
        let next = |s: &Settings, rows: &[Record]| plan(s, rows, &HashMap::new(), now, None);
        let grant = next(&settings, &rows).expect("user b has independent capacity");
        assert_eq!(grant.lease_id, "other");
        settings.capacity.cpu_millis = 5000;
        assert!(next(&settings, &rows).is_none());
        settings.capacity.cpu_millis = 8000;
        settings.capacity.memory_bytes = 17 << 30;
        assert!(next(&settings, &rows).is_none());
        settings.capacity.memory_bytes = 32 << 30;
        settings.capacity.max_processes = 2;
        assert!(next(&settings, &rows).is_none());
        rows[2].allocation = Some(grant);
        rows.remove(0);
        assert_eq!(next(&settings, &rows).unwrap().lease_id, "head");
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
            plan(&settings, &rows, &fairness, now, None).unwrap().lease_id,
            "existing-user-work"
        );
        assert!(plan(
            &settings,
            &rows,
            &fairness,
            now,
            Some("existing-user-work"),
        )
        .is_some());

        rows[3].user_id = "fourth".into();
        assert_eq!(plan(&settings, &rows, &fairness, now, None).unwrap().lease_id, "existing-user-work");
        rows[3].user_id = "first".into();
        if let BackendConfig::Container { max_concurrent, .. } = &mut rows[3].backend {
            *max_concurrent = 1;
        }
        assert!(plan(&settings, &rows, &fairness, now, None).is_none());
        if let BackendConfig::Container { max_concurrent, .. } = &mut rows[3].backend {
            *max_concurrent = 8;
        }
        settings.capacity.max_processes = 3;
        assert!(plan(&settings, &rows, &fairness, now, None).is_none());
        settings.capacity.max_processes = 8;
        rows.remove(1);
        assert_eq!(
            plan(&settings, &rows, &fairness, now, None).unwrap().lease_id,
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
        assert!(plan(&settings, &rows, &HashMap::new(), now, None).is_none());
        rows[3].need.gpu_count = 0;
        assert_eq!(
            plan(&settings, &rows, &HashMap::new(), now, None).unwrap().lease_id,
            "existing-user-work"
        );
    }

    fn gpu_queue(busy_gib: u64) -> (Settings, Vec<Record>) {
        const GIB: u64 = 1 << 30;
        let mut settings = settings();
        for size in [80, 24] {
            settings.capacity.gpus.push(LocalGpuCapacity {
                device_id: format!("GPU-{size}"),
                memory_bytes: size * GIB,
            });
        }
        let gpu = |id, seq, gib| {
            let mut job = request(id, id, seq);
            job.need.cpu_millis = 1000;
            job.need.memory_bytes = GIB;
            job.need.gpu_count = 1;
            job.need.gpu_memory_bytes = Some(gib * GIB);
            job
        };
        let mut busy = gpu("busy", 1, busy_gib);
        busy.allocation = Some(allocate(&settings, &busy.need, &[], &busy.user_id).unwrap());
        (settings, vec![busy, gpu("large", 2, 60), gpu("small", 3, 8)])
    }

    #[test]
    fn implicit_cpu_can_use_only_the_excess_above_an_aged_gpu_reservation() {
        let (mut settings, mut rows) = gpu_queue(72);
        settings.user_environment = None;
        settings.capacity.cpu_millis = 2250;
        let implicit = Need::for_request(&settings, &Default::default()).unwrap();
        let now = settings.starvation_guard_ms as i64 + 10;
        let fairness = HashMap::new();
        let next = |rows: &[Record]| plan(&settings, rows, &fairness, now, None);
        // A fixed request, including a lease saved before fractional grants,
        // cannot consume the 1000m needed once the large card becomes free.
        rows[2].need = Need { flexible_cpu: false, ..implicit.clone() };
        assert!(next(&rows).is_none());
        rows[2].need = implicit;
        let small = next(&rows).expect("250m remains available while the large job waits");
        assert_eq!(small.lease_id, "small");
        assert_eq!(small.cpu_millis, 250);
        rows[2].allocation = Some(small);
        rows.remove(0);
        let large = next(&rows).unwrap();
        assert_eq!(large.lease_id, "large");
        assert_eq!(large.cpu_millis, 1000);
        assert_eq!(large.gpus[0].device_id, "GPU-80");
    }

    #[test]
    fn aged_head_drains_only_cards_that_can_meet_its_memory_request() {
        for used in [80, 72] {
            let (settings, mut rows) = gpu_queue(used);
            let now = settings.starvation_guard_ms as i64 + 10;
            let fairness = HashMap::new();
            let binding = plan(&settings, &rows, &fairness, now, None).unwrap();
            assert_eq!(binding.lease_id, "small");
            assert_eq!(binding.gpus[0].device_id, "GPU-24");
            rows[2].allocation = Some(binding);
            rows.remove(0);
            let binding = plan(&settings, &rows, &fairness, now, None).unwrap();
            assert_eq!(binding.lease_id, "large");
            assert_eq!(binding.gpus[0].device_id, "GPU-80");
        }
    }

    #[test]
    fn waiting_for_two_cards_leaves_the_unused_memory_on_the_free_card_available() {
        const GIB: u64 = 1 << 30;
        let (mut settings, mut rows) = gpu_queue(72);
        settings.capacity.gpus[1].device_id = "GPU-second".into();
        settings.capacity.gpus[1].memory_bytes = 80 * GIB;
        rows[1].need.gpu_count = 2;
        let now = settings.starvation_guard_ms as i64 + 10;
        let fairness = HashMap::new();
        rows[2].need.gpu_memory_bytes = Some(20 * GIB + 1);
        assert!(plan(&settings, &rows, &fairness, now, None).is_none());
        rows[2].need.gpu_memory_bytes = Some(20 * GIB);
        let binding = plan(&settings, &rows, &fairness, now, None).unwrap();
        assert_eq!(binding.lease_id, "small");
        assert_eq!(binding.gpus[0].device_id, "GPU-second");
        rows[2].allocation = Some(binding);
        rows.remove(0);
        let binding = plan(&settings, &rows, &fairness, now, None).unwrap();
        assert_eq!(binding.lease_id, "large");
        assert_eq!(binding.gpus.len(), 2);
    }

    #[test]
    fn best_fit_gap_on_the_only_eligible_card_is_left_to_drain() {
        let (mut settings, rows) = gpu_queue(72);
        settings.capacity.gpus.pop();
        let now = settings.starvation_guard_ms as i64 + 10;
        let fairness = HashMap::new();
        let early = plan(&settings, &rows, &fairness, 4, None).unwrap();
        assert_eq!(early.gpus[0].device_id, "GPU-80");
        assert!(plan(&settings, &rows, &fairness, now, None).is_none());
    }

    #[test]
    fn spare_gpu_cannot_take_the_aged_heads_last_backend_slot() {
        let (settings, mut rows) = gpu_queue(72);
        for job in &mut rows[1..] {
            job.directory = std::path::PathBuf::from("shared").join(&job.id);
            if let BackendConfig::Container { max_concurrent, .. } = &mut job.backend {
                *max_concurrent = 1;
            }
        }
        let now = settings.starvation_guard_ms as i64 + 10;
        assert!(plan(&settings, &rows, &HashMap::new(), now, None).is_none());
        rows[2].need.gpu_count = 0;
        rows[2].need.gpu_memory_bytes = None;
        assert_eq!(plan(&settings, &rows, &HashMap::new(), now, None).unwrap().lease_id, "small");
    }

    #[test]
    fn a_cpu_limited_head_does_not_reserve_every_suitable_card() {
        let mut pool = settings();
        let mut jobs = [
            request("active", "a", 1),
            request("head", "a", 2),
            request("other", "b", 3),
        ];
        jobs[0].allocation = allocate(&pool, &jobs[0].need, &[], "a");
        for job in &mut jobs[1..] {
            job.need.cpu_millis = 1000;
            job.need.memory_bytes = 1 << 30;
            job.need.gpu_count = 1;
        }
        let now = pool.starvation_guard_ms as i64 + 10;
        let next = |pool: &Settings, jobs: &[Record]| plan(pool, jobs, &HashMap::new(), now, None);
        for count in 1..=2 {
            jobs[1].need.gpu_count = count;
            pool.capacity.gpus = (0..count)
                .map(|i| LocalGpuCapacity {
                    device_id: format!("GPU-{i}"),
                    memory_bytes: 80 << 30,
                })
                .collect();
            assert!(next(&pool, &jobs).is_none());
            pool.capacity.gpus.push(LocalGpuCapacity {
                device_id: "GPU-extra".into(),
                memory_bytes: 80 << 30,
            });
            let grant = next(&pool, &jobs).unwrap();
            assert_eq!(grant.lease_id, "other");
            jobs[2].allocation = Some(grant);
            assert_eq!(next(&pool, &jobs[1..]).unwrap().gpus.len(), count as usize);
            jobs[2].allocation = None;
        }
    }

    #[test]
    fn a_shared_job_can_use_the_devices_left_over_after_reserving_for_the_head() {
        let mut pool = settings();
        let mut tasks = full_pool(&pool);
        tasks[2].need.gpu_count = 2;
        tasks[3].need.gpu_count = 1;
        let now = pool.starvation_guard_ms as i64 + 10;
        let first = |pool: &Settings| plan(pool, &tasks, &HashMap::new(), now, None);
        for (id, can_start) in [("a", false), ("b", false), ("c", true)] {
            pool.capacity.gpus.push(LocalGpuCapacity {
                device_id: id.into(),
                memory_bytes: 40 << 30,
            });
            assert_eq!(first(&pool).is_some(), can_start);
        }
        tasks[3].allocation = Some(first(&pool).unwrap());
        tasks.remove(1);
        let grant = plan(&pool, &tasks, &HashMap::new(), now, None).unwrap();
        assert_eq!(grant.lease_id, "aged-new-user");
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
        assert!(plan(&pool, &batch, &HashMap::new(), now, None).is_none());
        pool.capacity.gpus.push(LocalGpuCapacity {
            device_id: "small".into(),
            memory_bytes: 24 << 30,
        });
        let allocation = plan(&pool, &batch, &HashMap::new(), now, None).unwrap();
        assert_eq!(allocation.lease_id, "last");
        assert_eq!(allocation.gpus[0].device_id, "small");
        batch[2].directory = batch[1].directory.with_file_name("last");
        if let BackendConfig::Container { max_concurrent, .. } = &mut batch[1].backend {
            *max_concurrent = 1;
        }
        assert!(plan(&pool, &batch, &HashMap::new(), now, None).is_none());
    }
}
