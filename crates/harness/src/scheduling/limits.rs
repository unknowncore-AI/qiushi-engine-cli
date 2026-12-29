//! Per-route feedback only. Each Run retains its own retry and fallback policy.
use super::ModelPool;
use aros_protocol::RecoveryPolicy;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Once},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

#[derive(Default)]
pub(crate) struct Limits(Mutex<HashMap<ModelPool, Window>>);

struct Window {
    until: Instant,
    delay_ms: u64,
    trial: Option<watch::Receiver<bool>>,
}

pub(crate) enum Wait {
    Deadline(Instant),
    Response(watch::Receiver<bool>),
}

impl Wait {
    pub async fn ready(self) {
        match self {
            Self::Deadline(until) => tokio::time::sleep_until(until).await,
            Self::Response(mut receiver) => {
                // Cancellation drops the last sender, so another Run can try.
                let _ = receiver.wait_for(|accepted| *accepted).await;
            }
        }
    }
}

pub(crate) struct Probe {
    accepted: Once,
    signal: watch::Sender<bool>,
}

impl Probe {
    pub fn accept(&self) {
        self.accepted.call_once(|| {
            self.signal.send_replace(true);
        });
    }
}

impl Limits {
    // Only the provider's explicit window survives a restart. The attempt
    // retains the route that was rejected even if the Run has since switched.
    pub fn restore(&self, db: &aros_storage::Connection) -> crate::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let started = Instant::now();
        let mut rows = db.prepare(crate::store::queries::ACTIVE_RETRY_AFTER)?.query([now])?;
        let mut windows = self.0.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(row) = rows.next()? {
            let remaining = row.get::<_, i64>(0)? - now;
            let model: aros_protocol::ModelConfig = serde_json::from_str(&row.get::<_, String>(1)?)?;
            if let Some(until) = started.checked_add(Duration::from_millis(remaining as u64)) {
                let window = windows.entry((&model).into()).or_insert(Window {
                    until,
                    delay_ms: 0,
                    trial: None,
                });
                window.until = window.until.max(until);
            }
        }
        Ok(())
    }

    pub fn rejected(&self, pool: ModelPool, policy: &RecoveryPolicy, retry_after_ms: Option<u64>) {
        let max_ms = policy.max_delay_ms;
        let now = Instant::now();
        let mut windows = self.0.lock().unwrap_or_else(|e| e.into_inner());
        windows.retain(|key, w| {
            key == &pool
                || w.until > now
                || w.trial.as_ref().is_some_and(|rx| rx.has_changed().is_ok())
                || now.duration_since(w.until) < Duration::from_millis(w.delay_ms)
        });
        let previous = windows.get(&pool);
        // Overlapping rejections describe the same window. Back off once per
        // failed trial, regardless of which Run happened to get the next turn.
        let mut delay_ms = policy.initial_delay_ms.min(max_ms);
        if let Some(w) = previous {
            if let Some(rx) = &w.trial {
                if !*rx.borrow() {
                    delay_ms = delay_ms.max(w.delay_ms.saturating_mul(2).min(max_ms));
                }
            } else if w.until > now {
                delay_ms = delay_ms.max(w.delay_ms);
            }
        }
        let delay = Duration::from_millis(retry_after_ms.filter(|ms| *ms > 0).unwrap_or(delay_ms));
        let Some(until) = now.checked_add(delay) else {
            return;
        };
        let until = previous.map_or(until, |w| w.until.max(until));
        windows.insert(
            pool,
            Window {
                until,
                delay_ms,
                trial: None,
            },
        );
    }

    // Check before joining the model queue. Claim only when the Run has
    // acquired its permits and confirmed which route it will actually use.
    pub fn admission(&self, pool: &ModelPool, claim: bool) -> Result<Option<Arc<Probe>>, Wait> {
        let mut windows = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(window) = windows.get_mut(pool) else {
            return Ok(None);
        };
        if window.until > Instant::now() {
            return Err(Wait::Deadline(window.until));
        }
        if let Some(rx) = &window.trial {
            let active = rx.has_changed().is_ok();
            if *rx.borrow() {
                windows.remove(pool);
                return Ok(None);
            }
            if active {
                return Err(Wait::Response(rx.clone()));
            }
        }
        if !claim {
            return Ok(None);
        }
        let (signal, receiver) = watch::channel(false);
        window.trial = Some(receiver);
        Ok(Some(Arc::new(Probe {
            accepted: Once::new(),
            signal,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_trial_after_expiry_can_be_replaced_or_reopen_the_pool() {
        let limits = Limits::default();
        let pool = ModelPool::from(&aros_protocol::ModelConfig::default());
        let policy = RecoveryPolicy {
            initial_delay_ms: 0,
            ..Default::default()
        };
        limits.rejected(pool.clone(), &policy, None);
        let Ok(Some(first)) = limits.admission(&pool, true) else {
            panic!()
        };
        let Err(wait) = limits.admission(&pool, true) else {
            panic!()
        };
        drop(first);
        wait.ready().await;
        let Ok(Some(next)) = limits.admission(&pool, true) else {
            panic!()
        };
        let Err(wait) = limits.admission(&pool, false) else {
            panic!()
        };
        next.accept();
        wait.ready().await;
        assert!(matches!(limits.admission(&pool, true), Ok(None)));
    }

    #[test]
    fn overlapping_limits_back_off_once_per_window_and_a_stale_reply_cannot_reopen_it() {
        let limits = Limits::default();
        let pool = ModelPool::from(&aros_protocol::ModelConfig::default());
        let policy = RecoveryPolicy {
            initial_delay_ms: 2000,
            max_delay_ms: 3000,
            ..Default::default()
        };
        limits.rejected(pool.clone(), &policy, None);
        limits.rejected(pool.clone(), &policy, None);
        {
            let mut windows = limits.0.lock().unwrap();
            let window = windows.get_mut(&pool).unwrap();
            assert_eq!(window.delay_ms, 2000);
            window.until = Instant::now();
        }
        let Ok(Some(trial)) = limits.admission(&pool, true) else {
            panic!()
        };
        limits.rejected(pool.clone(), &policy, None);
        trial.accept();
        assert_eq!(limits.0.lock().unwrap()[&pool].delay_ms, 3000);
        assert!(matches!(
            limits.admission(&pool, true),
            Err(Wait::Deadline(_))
        ));
    }
}
