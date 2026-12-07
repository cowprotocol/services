use {crate::LeaderLock, observe::metrics};

/// Tracks the autopilot leader lock status.
pub enum LeaderLockTracker {
    /// Leader lock mechanism is disabled.
    /// Only one autopilot instance should be running at all times.
    Disabled,
    /// Leader lock mechanism is enabled.
    /// This allows for multiple autopilots to run simultaneously with only one
    /// driving the auctions forward.
    /// The autopilot followers (not holding the lock) will keep their caches
    /// warm. It facilitates zero downtime deployments.
    Enabled {
        /// The term in which the instance led at the last call to
        /// `update()`, or `None` if it did not lead.
        last_term: Option<u64>,
        leader_lock: Box<dyn LeaderLock>,
    },
}

impl LeaderLockTracker {
    pub fn new(leader_lock: Option<impl LeaderLock + 'static>) -> Self {
        match leader_lock {
            Some(leader_lock) => {
                // followers export 0, so a missing leader shows up
                Metrics::leader_step_down();
                Self::Enabled {
                    last_term: None,
                    leader_lock: Box::new(leader_lock),
                }
            }
            None => Self::Disabled,
        }
    }

    /// Logs and records leadership changes since the last call, and returns
    /// whether this instance leads. If the lock was lost and taken back since
    /// the last call, returns false once, so the caller drops its old state.
    pub fn update(&mut self) -> bool {
        let Self::Enabled {
            last_term,
            leader_lock,
        } = self
        else {
            return true;
        };

        Metrics::leader_lock_errors(leader_lock.take_errors());
        let term = leader_lock.leader_term();
        match (*last_term, term) {
            (None, Some(_)) => {
                tracing::info!("Stepped up as a leader");
                Metrics::leader_step_up();
            }
            (Some(_), None) => {
                tracing::warn!("Lost the leader lock, stepping down");
                Metrics::leader_step_down();
            }
            (Some(last), Some(current)) if last != current => {
                // Another instance can have led between the two calls, so
                // this call ends the old term and the next call starts the
                // new one.
                tracing::warn!("Lost the leader lock and took it back, stepping down");
                Metrics::leader_step_down();
                *last_term = None;
                return false;
            }
            _ => {}
        }
        *last_term = term;
        term.is_some()
    }

    /// Releases the leader lock
    /// Should be called after breaking out of run loop (for example: due to
    /// shutdown)
    pub async fn release(self) {
        if let Self::Enabled {
            last_term,
            leader_lock,
        } = self
        {
            if last_term.is_some() || leader_lock.is_leader() {
                tracing::info!("Shutdown received, stepping down as the leader");
                Metrics::leader_step_down();
            }
            leader_lock.release().await;
        }
    }

    /// Returns true while the leader lock is held. Check it right before
    /// every leader-only action, the lock can be lost at any time
    /// If the feature is disabled, always returns true
    pub fn is_leader(&self) -> bool {
        match self {
            Self::Enabled { leader_lock, .. } => leader_lock.is_leader(),
            Self::Disabled => true,
        }
    }
}
#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "leader_lock_tracker")]
struct Metrics {
    /// Tracks the current leader status
    /// 1 - is currently autopilot leader
    /// 0 - is currently autopilot follower
    is_leader: prometheus::IntGauge,

    /// Tracks the count of errors taking or keeping the leader lock
    leader_lock_error: prometheus::IntCounter,
}

impl Metrics {
    fn get() -> &'static Self {
        Metrics::instance(metrics::get_storage_registry()).unwrap()
    }

    fn leader_step_up() {
        Self::get().is_leader.set(1)
    }

    fn leader_step_down() {
        Self::get().is_leader.set(0)
    }

    fn leader_lock_errors(count: u64) {
        Self::get().leader_lock_error.inc_by(count)
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        std::sync::{Arc, Mutex},
    };

    struct TermLock(Arc<Mutex<Option<u64>>>);

    #[async_trait::async_trait]
    impl LeaderLock for TermLock {
        fn leader_term(&self) -> Option<u64> {
            *self.0.lock().unwrap()
        }

        fn take_errors(&self) -> u64 {
            0
        }

        async fn release(self: Box<Self>) {}
    }

    /// A lock lost and taken back between two calls ends the old term,
    /// although both calls see this instance lead.
    #[test]
    fn retaken_lock_ends_the_old_term() {
        let term = Arc::new(Mutex::new(Some(1)));
        let mut tracker = LeaderLockTracker::new(Some(TermLock(term.clone())));
        assert!(tracker.update());
        assert!(tracker.update());

        *term.lock().unwrap() = Some(2);
        assert!(!tracker.update());
        assert!(tracker.update());

        *term.lock().unwrap() = None;
        assert!(!tracker.update());
    }
}
