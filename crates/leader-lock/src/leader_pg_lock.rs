//! Leader election between autopilot instances through a Postgres
//! session-level advisory lock.
//!
//! The leader pings its lock session every 2 s. Postgres closes a session
//! that runs no query for 10 s, which frees the lock, so a frozen leader
//! loses it. The leader stops acting 8 s after its last ping, before Postgres
//! can free the lock, and at once when a ping fails.
//! A failed connection stays open one more heartbeat, because its close frees
//! the lock at once. Thus another instance leads no earlier than 2 s after
//! this one stopped, unless Postgres ends the session on its own.

use {
    crate::LeaderLock,
    sqlx::{
        Connection,
        PgConnection,
        postgres::{PgConnectOptions, PgPool},
    },
    std::{
        io,
        sync::{
            Arc,
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    },
    tokio::task::JoinHandle,
};

/// How long Postgres keeps a silent lock session open. The other timings are
/// shares of it, so tests can shrink them all at once.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Holds the leader lock, or competes for it, from a background task until
/// released.
pub struct LeaderPgLock {
    state: Arc<State>,
    heartbeat: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    /// Until when, and in which term, this instance may act as the leader.
    lease: Mutex<Option<Lease>>,
    /// Errors not yet returned by [`LeaderPgLock::take_errors`].
    errors: AtomicU64,
}

#[derive(Clone, Copy)]
struct Lease {
    until: Instant,
    term: u64,
}

impl LeaderPgLock {
    pub fn spawn(pool: &PgPool, key: String) -> Self {
        Self::spawn_with_idle_timeout(pool, key, IDLE_TIMEOUT)
    }

    fn spawn_with_idle_timeout(pool: &PgPool, key: String, idle_timeout: Duration) -> Self {
        let state = Arc::new(State::default());
        let mut session = Session::new(pool, key, idle_timeout);
        let heartbeat = tokio::spawn({
            let state = state.clone();
            async move {
                loop {
                    let held_lock = session.holds_lock;
                    let (lease, wait) = match session.beat().await {
                        Ok(Some(lease)) => (Some(lease), session.heartbeat()),
                        Ok(None) => (None, session.follower_poll()),
                        Err(err) => {
                            tracing::error!(?err, held_lock, "leader lock heartbeat failed");
                            state.errors.fetch_add(1, Ordering::Relaxed);
                            (None, session.heartbeat())
                        }
                    };
                    *state.lease.lock().unwrap() = lease;
                    tokio::time::sleep(wait).await;
                }
            }
        });
        Self { state, heartbeat }
    }

    /// The term in which this instance may act as the leader right now, or
    /// `None`. A new term starts each time this instance takes the lock.
    pub fn leader_term(&self) -> Option<u64> {
        self.state
            .lease
            .lock()
            .unwrap()
            .filter(|lease| Instant::now() < lease.until)
            .map(|lease| lease.term)
    }

    /// Whether this instance may act as the leader right now. The lock can
    /// be lost at any time, so check it right before every leader-only action.
    pub fn is_leader(&self) -> bool {
        self.leader_term().is_some()
    }

    /// Returns how many heartbeats failed since the last call, and resets the
    /// count.
    pub fn take_errors(&self) -> u64 {
        self.state.errors.swap(0, Ordering::Relaxed)
    }

    /// Stops the heartbeat and closes its session, which frees the lock.
    pub async fn release(mut self) {
        self.heartbeat.abort();
        let _ = (&mut self.heartbeat).await;
    }
}

#[async_trait::async_trait]
impl LeaderLock for LeaderPgLock {
    fn leader_term(&self) -> Option<u64> {
        LeaderPgLock::leader_term(self)
    }

    fn take_errors(&self) -> u64 {
        LeaderPgLock::take_errors(self)
    }

    async fn release(self: Box<Self>) {
        LeaderPgLock::release(*self).await
    }
}

impl Drop for LeaderPgLock {
    fn drop(&mut self) {
        // after `release` the task has finished, and `abort` on a finished
        // task does nothing
        self.heartbeat.abort();
    }
}

/// The connection that holds the lock, or tries to take it.
struct Session {
    options: PgConnectOptions,
    key: String,
    idle_timeout: Duration,
    conn: Option<PgConnection>,
    /// The connection of the last failed query. Its close frees the lock at
    /// once, so it stays open until the next beat, one heartbeat later.
    failed: Option<PgConnection>,
    holds_lock: bool,
    /// How many times this session took the lock.
    term: u64,
}

impl Session {
    fn new(pool: &PgPool, key: String, idle_timeout: Duration) -> Self {
        Self {
            // Postgres closes a session that stays silent for the timeout,
            // which frees the lock even while the leader's TCP connection
            // stays up.
            options: (*pool.connect_options())
                .clone()
                .options([("idle_session_timeout", idle_timeout.as_millis())]),
            key,
            idle_timeout,
            conn: None,
            failed: None,
            holds_lock: false,
            term: 0,
        }
    }

    /// How often the leader pings, and how long anyone waits after a failed
    /// query: 2 s.
    fn heartbeat(&self) -> Duration {
        self.idle_timeout / 5
    }

    /// How often a follower tries to take the lock: 200 ms, so it takes over
    /// right after the lock is freed.
    fn follower_poll(&self) -> Duration {
        self.idle_timeout / 50
    }

    /// How long a query may take before it fails: 5 s. 2 s between pings plus
    /// 5 s stays under the leader's 8 s, so a stuck ping fails first.
    fn query_timeout(&self) -> Duration {
        self.idle_timeout / 2
    }

    /// How long the leader acts after sending a ping: 8 s. Postgres closes the
    /// session 10 s after it answered, which is later, so the leader stops
    /// first.
    fn leader_for(&self) -> Duration {
        self.idle_timeout - self.heartbeat()
    }

    /// Pings the session while it holds the lock, and tries to take the lock
    /// otherwise. Returns until when, and in which term, this instance may
    /// act as the leader.
    async fn beat(&mut self) -> Result<Option<Lease>, sqlx::Error> {
        self.failed = None;
        let sent = Instant::now();
        let result = tokio::time::timeout(self.query_timeout(), self.query())
            .await
            .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::TimedOut).into()));
        if let Err(err) = result {
            // the session can be broken, so this instance does not use it again
            self.failed = self.conn.take();
            self.holds_lock = false;
            return Err(err);
        }
        Ok(self.holds_lock.then(|| Lease {
            until: sent + self.leader_for(),
            term: self.term,
        }))
    }

    async fn query(&mut self) -> Result<(), sqlx::Error> {
        let conn = match self.conn.take() {
            Some(conn) => conn,
            None => PgConnection::connect_with(&self.options).await?,
        };
        // The connection stays in `self`, so a timeout does not close it.
        let conn = self.conn.insert(conn);
        if self.holds_lock {
            sqlx::query("SELECT 1").execute(conn).await?;
        } else {
            self.holds_lock =
                sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
                    .bind(&self.key)
                    .fetch_one(conn)
                    .await?;
            if self.holds_lock {
                self.term += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE_TIMEOUT: Duration = Duration::from_secs(2);

    /// A leader that goes silent, like one on a frozen node, loses the lock
    /// once Postgres closes its session, and stops acting before another
    /// instance can take over.
    #[tokio::test]
    #[ignore]
    async fn postgres_silent_leader_loses_the_lock() {
        let pool = PgPool::connect("postgresql://").await.unwrap();
        let key = "postgres_silent_leader_loses_the_lock".to_string();
        let mut leader = Session::new(&pool, key.clone(), IDLE_TIMEOUT);
        let mut follower = Session::new(&pool, key, IDLE_TIMEOUT);

        // Heartbeats keep the lock with the leader for longer than the timeout.
        let mut lease = None;
        for _ in 0..10 {
            lease = leader.beat().await.unwrap();
            assert!(lease.is_some());
            assert!(follower.beat().await.unwrap().is_none());
            tokio::time::sleep(leader.heartbeat()).await;
        }

        let silent_since = Instant::now();
        let took_over = loop {
            if follower.beat().await.unwrap().is_some() {
                break Instant::now();
            }
            assert!(
                silent_since.elapsed() < 2 * IDLE_TIMEOUT,
                "the follower never took over"
            );
            tokio::time::sleep(follower.follower_poll()).await;
        };
        assert!(lease.unwrap().until < took_over);

        // The old leader finds its session closed.
        assert!(leader.beat().await.is_err());
    }

    /// A session that takes the lock again starts a new term. The connection
    /// of the failed ping stays open until the next beat.
    #[tokio::test]
    #[ignore]
    async fn postgres_retaken_lock_starts_a_new_term() {
        let pool = PgPool::connect("postgresql://").await.unwrap();
        let key = "postgres_retaken_lock_starts_a_new_term".to_string();
        let mut leader = Session::new(&pool, key, IDLE_TIMEOUT);
        let first = leader.beat().await.unwrap().unwrap();

        // Postgres ends the session, so the next ping fails.
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(leader.conn.as_mut().unwrap())
            .await
            .unwrap();
        sqlx::query("SELECT pg_terminate_backend($1, 5000)")
            .bind(pid)
            .execute(&pool)
            .await
            .unwrap();
        assert!(leader.beat().await.is_err());
        assert!(leader.failed.is_some());

        let second = leader.beat().await.unwrap().unwrap();
        assert!(leader.failed.is_none());
        assert_eq!(second.term, first.term + 1);
    }

    /// A released lock passes to the follower at its next heartbeat.
    #[tokio::test]
    #[ignore]
    async fn postgres_released_lock_passes_to_the_follower() {
        let pool = PgPool::connect("postgresql://").await.unwrap();
        let key = "postgres_released_lock_passes_to_the_follower".to_string();
        let leader = LeaderPgLock::spawn_with_idle_timeout(&pool, key.clone(), IDLE_TIMEOUT);
        wait_until(|| leader.is_leader()).await;

        let follower = LeaderPgLock::spawn_with_idle_timeout(&pool, key, IDLE_TIMEOUT);
        tokio::time::sleep(IDLE_TIMEOUT).await;
        assert!(!follower.is_leader());

        leader.release().await;
        wait_until(|| follower.is_leader()).await;
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        let wait = async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(IDLE_TIMEOUT, wait)
            .await
            .expect("condition not met within the timeout");
    }
}
