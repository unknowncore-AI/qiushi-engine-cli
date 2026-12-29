//! A returned response can outlive its model slot while storage retries.
//! Wait for those writes only. Calls still at the provider may run in parallel.
use super::{group_configuration, Harness, Result};
use crate::store::queries::RUN_BUDGET;
use aros_storage::{Connection, OptionalExtension};
use std::{collections::HashSet, future::Future, sync::Mutex};
use tokio::sync::watch;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) enum Owner {
    Run(String),
    Group(String),
}

#[derive(Default)]
pub(crate) struct Settlements {
    pending: Mutex<Vec<(Owner, watch::Receiver<()>)>>,
    pub(super) budget_changed: watch::Sender<()>,
}

impl Settlements {
    pub(crate) fn budget_changes(&self) -> watch::Receiver<()> {
        self.budget_changed.subscribe()
    }

    fn active(&self) -> std::sync::MutexGuard<'_, Vec<(Owner, watch::Receiver<()>)>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|(_, done)| done.has_changed().is_ok());
        pending
    }

    // Dropping the sender releases all waiters, including on errors and cancellation.
    pub(crate) fn begin(&self, owner: Owner) -> watch::Sender<()> {
        let (sender, done) = watch::channel(());
        self.active().push((owner, done));
        sender
    }
}

enum Check {
    Uncapped,
    Unrelated(HashSet<Owner>),
    Waiting(watch::Receiver<()>),
}

impl Owner {
    fn group(&self, db: &Connection) -> Result<Option<String>> {
        match self {
            Self::Group(id) => Ok(Some(id.clone())),
            Self::Run(id) => Ok(db.query_row(RUN_BUDGET, [id], |r| r.get(0)).optional()?),
        }
    }

    fn check(&self, db: &Connection, pending: Vec<(Owner, watch::Receiver<()>)>) -> Result<Check> {
        let Some(group) = self.group(db)? else {
            return Ok(Check::Uncapped);
        };
        if group_configuration(db, &group)?.max_total_tokens.is_none() {
            return Ok(Check::Uncapped);
        }
        let mut unrelated = HashSet::new();
        for (other, done) in pending {
            if other.group(db)?.as_ref() == Some(&group) {
                return Ok(Check::Waiting(done));
            }
            unrelated.insert(other);
        }
        Ok(Check::Unrelated(unrelated))
    }
}

impl Harness {
    pub(crate) async fn acquire_run_model<T, F: Future<Output = Result<T>>>(
        &self,
        id: &str,
        uncapped: Option<watch::Receiver<()>>,
        acquire: impl Fn() -> F,
    ) -> Result<T> {
        if let Some(changes) = uncapped.filter(|v| matches!(v.has_changed(), Ok(false))) {
            let permit = acquire().await?;
            if matches!(changes.has_changed(), Ok(false)) || self.inner.settlements.active().is_empty() {
                return Ok(permit);
            }
        }
        self.acquire_model(Owner::Run(id.to_owned()), acquire).await
    }

    pub(crate) async fn acquire_model<T, F: Future<Output = Result<T>>>(
        &self,
        owner: Owner,
        acquire: impl Fn() -> F,
    ) -> Result<T> {
        let settlements = &self.inner.settlements;
        loop {
            let pending = settlements.active().clone();
            let mut changed = settlements.budget_changes();
            let check = if pending.is_empty() {
                Check::Unrelated(HashSet::new())
            } else {
                let current = owner.clone();
                self.blocking(move |h| {
                    let db = h.inner.store.reader()?;
                    current.check(&db, pending)
                })
                .await?
            };
            let unrelated = match check {
                Check::Waiting(mut done) => {
                    tokio::select! {
                        _ = done.changed() => {}
                        _ = changed.changed() => {}
                    }
                    continue;
                }
                Check::Uncapped => None,
                Check::Unrelated(owners) => Some(owners),
            };

            // The previous holder registers its reply before releasing the slot.
            // Repeat the database check off the slot if a new owner, binding or
            // limit could change the result while we were in the scheduler.
            let permit = acquire().await?;
            let active = settlements.active();
            if active.is_empty() {
                return Ok(permit);
            }
            if changed.has_changed().unwrap_or(true) {
                continue;
            }
            if unrelated.is_none_or(|owners| active.iter().all(|(other, _)| owners.contains(other)))
            {
                return Ok(permit);
            }
        }
    }
}
