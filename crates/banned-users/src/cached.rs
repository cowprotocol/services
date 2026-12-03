//! Verdict cache in front of the Hermod client. A miss asks Hermod and stores
//! the answer. A background task checks the addresses that are not banned
//! again. A banned address moves to a long lived cache without more checks.

use {
    super::{
        Address,
        hermod::{Client as Hermod, Status},
        metrics::Metrics,
    },
    moka::{policy::EvictionPolicy, sync::Cache},
    std::{
        collections::HashSet,
        sync::{Arc, Weak},
        time::Duration,
    },
};

pub(super) struct Cached<A: Address> {
    hermod: Hermod<A>,
    verdicts: Verdicts<A>,
}

impl<A: Address> Cached<A> {
    /// Checks the cached addresses that are not banned again every
    /// `refresh_interval`. Such an address leaves the cache if nobody
    /// requested it for `max_idle`. A ban stays cached for `ban_ttl`.
    pub(super) fn new(
        hermod: Hermod<A>,
        max_entries: u64,
        refresh_interval: Duration,
        max_idle: Duration,
        ban_ttl: Duration,
    ) -> Arc<Self> {
        assert!(
            !refresh_interval.is_zero(),
            "banned users refresh interval must not be zero"
        );
        let cached = Arc::new(Self {
            hermod,
            verdicts: Verdicts::new(max_entries, max_idle, ban_ttl),
        });
        cached.spawn_refresh_task(refresh_interval);
        cached
    }

    /// Returns the subset of `addresses` that is banned. Only the addresses
    /// without a cached verdict are sent to Hermod.
    pub(super) async fn banned(&self, addresses: &HashSet<A>) -> HashSet<A> {
        let mut banned = HashSet::new();
        let mut missing = Vec::new();
        for address in addresses {
            match self.verdicts.cached_status(address) {
                Status::Banned => {
                    banned.insert(*address);
                }
                Status::NotBanned => {}
                Status::Unknown => missing.push(*address),
            }
        }
        Metrics::cache(addresses.len() - missing.len(), missing.len());
        if missing.is_empty() {
            return banned;
        }

        for (address, status) in self.hermod.fetch_statuses(&missing).await {
            if status == Status::Banned {
                banned.insert(address);
            }
            self.verdicts.store_fetched(address, status);
        }
        banned
    }

    /// Checks the cached addresses that are not banned again.
    async fn refresh(&self) {
        let addresses = self.verdicts.not_banned_addresses();
        let statuses = self.hermod.fetch_statuses(&addresses).await;
        self.verdicts.store_refreshed(statuses);
    }

    /// Holds a [`Weak`] handle so the task exits once the last external
    /// [`Arc`] is dropped.
    fn spawn_refresh_task(self: &Arc<Self>, refresh_interval: Duration) {
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::task::spawn(async move {
            let mut interval = tokio::time::interval(refresh_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Some(this) = weak.upgrade() else { return };
                this.refresh().await;
            }
        });
    }
}

/// The cached verdicts, one cache for each verdict. An address in both
/// caches is banned.
struct Verdicts<A: Address> {
    /// Short lived: the refresh task checks these addresses again.
    not_banned: Cache<A, ()>,
    /// Long lived: these addresses are not checked again until they expire.
    /// A ban expires after `ban_ttl` (24 h by default). Thus an unban needs
    /// no explicit update: the next request after expiry asks Hermod again.
    banned: Cache<A, ()>,
}

impl<A: Address> Verdicts<A> {
    /// Both caches are LRU, because the default policy can refuse a new
    /// address when the cache is full.
    fn new(max_entries: u64, max_idle: Duration, ban_ttl: Duration) -> Self {
        let lru_cache = || Cache::builder().eviction_policy(EvictionPolicy::lru());
        Self {
            not_banned: lru_cache()
                .max_capacity(max_entries)
                .time_to_idle(max_idle)
                .build(),
            banned: lru_cache()
                // The amount of banned users is much smaller than the non-banned ones,
                // so we don't need to keep a cache nearly as big
                .max_capacity((max_entries / 10).max(100))
                .time_to_live(ban_ttl)
                .build(),
        }
    }

    /// Returns the cached verdict of a requested address, or
    /// [`Status::Unknown`] if there is no cached verdict.
    fn cached_status(&self, address: &A) -> Status {
        if self.banned.get(address).is_some() {
            Status::Banned
        } else if self.not_banned.get(address).is_some() {
            Status::NotBanned
        } else {
            Status::Unknown
        }
    }

    /// Returns the addresses that the refresh task checks. Reads them with
    /// `iter`, which does not count as a request.
    fn not_banned_addresses(&self) -> Vec<A> {
        self.not_banned
            .iter()
            .map(|(address, ())| *address)
            .collect()
    }

    /// Stores the status that Hermod gave for a requested address.
    fn store_fetched(&self, address: A, status: Status) {
        match status {
            Status::Banned => self.banned.insert(address, ()),
            // An address with an unknown status passes. It is cached as not
            // banned so that the next requests do not wait for Hermod; the
            // next refresh that succeeds corrects it.
            Status::NotBanned | Status::Unknown => self.not_banned.insert(address, ()),
        }
    }

    /// Stores the statuses of a refresh. The refresh only checks addresses
    /// that are cached as not banned, so only a ban changes a verdict. Do not
    /// insert them again: an `insert` counts as a request and keeps them
    /// cached.
    fn store_refreshed(&self, statuses: impl IntoIterator<Item = (A, Status)>) {
        for (address, status) in statuses {
            if status == Status::Banned {
                self.banned.insert(address, ());
                self.not_banned.invalidate(&address);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::Address as EvmAddress};

    const LONG: Duration = Duration::from_secs(3600);

    fn address(byte: u8) -> EvmAddress {
        EvmAddress::repeat_byte(byte)
    }

    #[test]
    fn fetched_status_gives_the_cached_verdict() {
        let verdicts = Verdicts::new(10, LONG, LONG);

        verdicts.store_fetched(address(1), Status::Banned);
        verdicts.store_fetched(address(2), Status::NotBanned);
        verdicts.store_fetched(address(3), Status::Unknown);

        assert_eq!(verdicts.cached_status(&address(1)), Status::Banned);
        assert_eq!(verdicts.cached_status(&address(2)), Status::NotBanned);
        assert_eq!(verdicts.cached_status(&address(3)), Status::NotBanned);
        assert_eq!(verdicts.cached_status(&address(4)), Status::Unknown);
    }

    #[test]
    fn only_addresses_that_are_not_banned_are_refreshed() {
        let verdicts = Verdicts::new(10, LONG, LONG);

        verdicts.store_fetched(address(1), Status::Banned);
        verdicts.store_fetched(address(2), Status::NotBanned);

        assert_eq!(verdicts.not_banned_addresses(), vec![address(2)]);
    }

    #[test]
    fn refresh_moves_a_new_ban_to_the_long_lived_cache() {
        let verdicts = Verdicts::new(10, LONG, LONG);
        for byte in 1..=3 {
            verdicts.store_fetched(address(byte), Status::NotBanned);
        }

        // Hermod banned 1, kept 2 and gave no verdict for 3.
        verdicts.store_refreshed([
            (address(1), Status::Banned),
            (address(2), Status::NotBanned),
            (address(3), Status::Unknown),
        ]);

        assert_eq!(verdicts.cached_status(&address(1)), Status::Banned);
        assert_eq!(verdicts.cached_status(&address(2)), Status::NotBanned);
        assert_eq!(verdicts.cached_status(&address(3)), Status::NotBanned);
        let mut not_banned = verdicts.not_banned_addresses();
        not_banned.sort();
        assert_eq!(not_banned, vec![address(2), address(3)]);
    }

    #[test]
    fn ban_stays_cached_after_max_idle() {
        let max_idle = Duration::from_millis(50);
        let verdicts = Verdicts::new(10, max_idle, LONG);
        verdicts.store_fetched(address(1), Status::Banned);
        verdicts.store_fetched(address(2), Status::NotBanned);

        std::thread::sleep(max_idle * 2);

        assert_eq!(verdicts.cached_status(&address(1)), Status::Banned);
        assert_eq!(verdicts.cached_status(&address(2)), Status::Unknown);
    }

    #[test]
    fn ban_expires_after_its_ttl_even_if_requested() {
        let ban_ttl = Duration::from_millis(50);
        let verdicts = Verdicts::new(10, LONG, ban_ttl);
        verdicts.store_fetched(address(1), Status::Banned);

        // No pause is longer than `ban_ttl`, so a request that extended the
        // lifetime would keep the ban cached.
        for _ in 0..3 {
            std::thread::sleep(ban_ttl * 3 / 5);
            verdicts.cached_status(&address(1));
        }

        assert_eq!(verdicts.cached_status(&address(1)), Status::Unknown);
    }

    #[test]
    fn full_cache_evicts_the_oldest_address() {
        let verdicts = Verdicts::new(1, LONG, LONG);

        verdicts.store_fetched(address(1), Status::NotBanned);
        verdicts.store_fetched(address(2), Status::NotBanned);
        verdicts.not_banned.run_pending_tasks();

        assert_eq!(verdicts.cached_status(&address(1)), Status::Unknown);
        assert_eq!(verdicts.cached_status(&address(2)), Status::NotBanned);
    }

    #[test]
    fn refresh_does_not_keep_an_address_cached() {
        let max_idle = Duration::from_millis(50);
        let verdicts = Verdicts::new(10, max_idle, LONG);
        verdicts.store_fetched(address(1), Status::NotBanned);

        // No pause is longer than `max_idle`, so a refresh that counted as a
        // request would keep the address cached.
        for _ in 0..3 {
            std::thread::sleep(max_idle * 3 / 5);
            let statuses = verdicts
                .not_banned_addresses()
                .into_iter()
                .map(|address| (address, Status::NotBanned));
            verdicts.store_refreshed(statuses);
        }

        assert_eq!(verdicts.cached_status(&address(1)), Status::Unknown);
    }
}
