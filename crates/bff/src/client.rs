//! The client with its cache of the slippage tolerances of token pairs.
//! A pair enters the cache at the first request for it. A background task
//! fetches every cached value again at an interval, and sooner after a fetch
//! that failed. A value that is one hour old is not used: the pair then has
//! no value until a fetch is successful. A pair that no query asks for leaves
//! the cache.
//!
//! The client sends one request for a pair at a time, and it limits how many
//! requests run at one time.

use {
    crate::{CacheConfig, Config, api::Api},
    alloy_primitives::Address,
    chain::Chain,
    futures::{FutureExt, StreamExt, stream},
    moka::{policy::EvictionPolicy, sync::Cache},
    prometheus::IntCounterVec,
    request_sharing::BoxRequestSharing,
    std::{
        sync::{
            Arc,
            Weak,
            atomic::{AtomicU32, AtomicU64, Ordering},
        },
        time::Duration,
    },
    tokio::{
        sync::Semaphore,
        time::{Instant, MissedTickBehavior},
    },
};

/// How often the refresh task looks for the cached pairs that are due.
const DUE_PAIRS_CHECK_PERIOD: Duration = Duration::from_secs(1);

/// The part of the refresh interval by which the first refresh of a pair is
/// earlier or later, at a random time. Pairs that enter the cache together are
/// then fetched again over a period, not at one time. An early refresh can
/// also get a new value: the BFF caches its values for 5 minutes, and that
/// time does not start at the fetch of this client.
pub(crate) const FIRST_REFRESH_JITTER: f64 = 0.2;

/// The time before the next fetch of a pair after one failed fetch. Each
/// failed fetch in a row makes the time two times longer, up to the refresh
/// interval.
const FIRST_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// The age at which the value of a cached pair is no longer used. The age
/// starts again at each successful fetch.
pub(crate) const MAX_VALUE_AGE: Duration = Duration::from_hours(1);

/// Two different tokens, the lower address first. The client always asks the
/// BFF with this order, so a market has one value: the BFF value for the
/// other order can be about 1 bps different.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TokenPair(Address, Address);

impl TokenPair {
    /// `None` when the two tokens are the same.
    fn new(token_a: Address, token_b: Address) -> Option<Self> {
        match token_a.cmp(&token_b) {
            std::cmp::Ordering::Less => Some(Self(token_a, token_b)),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(Self(token_b, token_a)),
        }
    }
}

/// A request to the BFF that failed.
#[derive(Debug, thiserror::Error)]
enum Error {
    /// No response, an error status or a body that is not the expected JSON.
    #[error(transparent)]
    Request(#[from] reqwest::Error),
    /// No request permit was free in the request timeout, so the request was
    /// not sent.
    #[error("no request permit in the request timeout")]
    PermitTimeout,
    /// The request was sent, but the response did not come in the rest of
    /// the request timeout.
    #[error("no response in the request timeout")]
    ResponseTimeout,
}

/// The slippage tolerance in basis points, `None` when the BFF has no value.
/// Each caller that waits for a request gets a copy, so the error is shared.
type Response = Result<Option<f64>, Arc<Error>>;

/// A client for the BFF endpoints of one chain. It caches the slippage
/// tolerances of token pairs, in basis points. A query takes the two tokens in
/// any order. A pair of one token has no value.
pub struct Client {
    api: Api,
    /// One permit for each request that can run at one time. A fetch that
    /// waits for a request in progress takes no permit.
    request_permits: Semaphore,
    /// Maximum time for one request, from the wait for a permit to the end
    /// of the response.
    request_timeout: Duration,
    /// The requests in progress. A request is in progress from its start
    /// until all its callers have the response or stop the wait.
    in_flight: BoxRequestSharing<TokenPair, Response>,
    cache: SlippageToleranceCache,
}

impl Client {
    /// Starts an empty cache and the task that fetches the cached slippage
    /// tolerances again. The task stops when the client is dropped.
    pub fn new(config: &Config, chain: Chain) -> Arc<Self> {
        let client = Arc::new(Self {
            api: Api::new(config, chain),
            request_permits: Semaphore::new(config.max_concurrent_requests.get()),
            request_timeout: config.request_timeout,
            in_flight: BoxRequestSharing::labelled("bff_slippage_tolerance".into()),
            cache: SlippageToleranceCache::new(&config.cache),
        });
        tokio::spawn(refresh_cached_pairs(
            Arc::downgrade(&client),
            config.max_concurrent_requests.get(),
        ));
        client
    }

    /// The slippage tolerance of the market of the two tokens.
    ///
    /// If the pair isn't cached, the BFF will answer the request and the
    /// response will be cached. Following queries will be answered from cache.
    /// A failed request is cached with no value, so the next queries do not
    /// wait: the refresh task tries the pair again after a backoff.
    pub async fn slippage_tolerance_bps(
        self: &Arc<Self>,
        token_a: Address,
        token_b: Address,
    ) -> Option<f64> {
        let pair = TokenPair::new(token_a, token_b)?;
        if let Some(slot) = self.cache.get(pair) {
            return slot.bps();
        }
        // The fetch runs in its own task. If the caller stops the wait, the
        // request continues and its response enters the cache.
        let client = Arc::clone(self);
        let fetch_and_cache = tokio::spawn(async move {
            match client.fetch(pair).await {
                Ok(bps) => {
                    client.cache.insert(pair, bps);
                    bps
                }
                Err(_) => {
                    client.cache.insert_failed(pair);
                    None
                }
            }
        });
        fetch_and_cache.await.ok().flatten()
    }

    /// Fetches the slippage tolerance of `pair`. If a request for the pair
    /// is in progress, the fetch sends nothing and gets the response of that
    /// request.
    ///
    /// Do not drop this future before it ends if another caller can wait for
    /// the same request: `Shared` can then fail to wake the other caller.
    async fn fetch(self: &Arc<Self>, pair: TokenPair) -> Response {
        let new_request = |&pair: &TokenPair| {
            // A request in progress holds the client until it ends.
            let client = Arc::clone(self);
            async move { client.request(pair).await.map_err(Arc::new) }.boxed()
        };
        self.in_flight.shared_or_else(pair, new_request).await
    }

    /// Sends one request for the slippage tolerance of `pair`, and logs and
    /// counts its result. The request starts when a request permit is free.
    /// It fails if it does not end in the request timeout.
    async fn request(&self, pair: TokenPair) -> Result<Option<f64>, Error> {
        let TokenPair(token_a, token_b) = pair;
        let deadline = Instant::now() + self.request_timeout;
        let response = match tokio::time::timeout_at(deadline, self.request_permits.acquire()).await
        {
            Err(_) => Err(Error::PermitTimeout),
            // The semaphore is never closed, so the result is a permit.
            Ok(_permit) => {
                let request = self.api.slippage_tolerance_bps(token_a, token_b);
                match tokio::time::timeout_at(deadline, request).await {
                    Ok(response) => response.map_err(Error::from),
                    Err(_) => Err(Error::ResponseTimeout),
                }
            }
        };
        log_and_count_fetch(pair, &response);
        response
    }
}

/// Logs a failed fetch, and counts each fetch by its result.
fn log_and_count_fetch(pair: TokenPair, response: &Result<Option<f64>, Error>) {
    let result = match response {
        Ok(Some(_)) => "value",
        Ok(None) => "no_value",
        Err(error) => {
            tracing::debug!(
                ?pair,
                ?error,
                "failed to fetch the slippage tolerance of a pair"
            );
            "error"
        }
    };
    Metrics::get()
        .slippage_tolerance_fetches
        .with_label_values(&[result])
        .inc();
}

/// Fetches the slippage tolerance of each cached pair again when the pair is
/// due: one refresh interval after a successful fetch, and a backoff after a
/// failed one. A failed fetch or an answer of no value keeps the value that
/// the pair has, until the value is [`MAX_VALUE_AGE`] old. It ends when the
/// client is dropped.
async fn refresh_cached_pairs(client: Weak<Client>, max_concurrent_requests: usize) {
    let mut check = tokio::time::interval(DUE_PAIRS_CHECK_PERIOD);
    check.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        check.tick().await;
        let Some(due) = client
            .upgrade()
            .map(|client| client.cache.due_for_refresh())
        else {
            return;
        };
        // Only `max_concurrent_requests` pairs wait for a request permit at
        // one time, so a long list delays a query by one turn at most.
        stream::iter(due)
            .for_each_concurrent(max_concurrent_requests, |(pair, slot)| {
                refresh_due_pair(&client, pair, slot)
            })
            .await;
    }
}

/// Fetches the slippage tolerance of one due pair again and sets the time of
/// the next fetch of the pair. It holds the client only during the fetch. It
/// does nothing if the client was dropped.
async fn refresh_due_pair(client: &Weak<Client>, pair: TokenPair, slot: Arc<Slot>) {
    let Some(client) = client.upgrade() else {
        return;
    };
    let response = client.fetch(pair).await;
    slot.store_refresh_response(response, client.cache.refresh_interval);
}

/// The slippage tolerance of one cached pair and the time of its next
/// refresh. The cache, the refresh task and the queries share the slot, so
/// its fields are atomics and its methods take `&self`.
struct Slot {
    /// The time when the slot was made.
    created_at: Instant,
    /// The bits of the `f64` value. NaN is no value. The BFF never answers
    /// NaN, because JSON has no NaN.
    bps: AtomicU64,
    /// The time of the last stored answer, in milliseconds after
    /// `created_at`. It is not a Unix timestamp: the wall clock can go back.
    fetched_at_ms: AtomicU64,
    /// The number of fetches in a row that stored no answer.
    failed_fetches: AtomicU32,
    /// The time of the next fetch, in milliseconds after `created_at`. It is
    /// not a Unix timestamp: the wall clock can go back.
    refresh_at_ms: AtomicU64,
}

impl Slot {
    fn new(bps: Option<f64>, refresh_at: Instant) -> Self {
        let slot = Self {
            created_at: Instant::now(),
            bps: AtomicU64::new(f64::NAN.to_bits()),
            fetched_at_ms: AtomicU64::new(0),
            failed_fetches: AtomicU32::new(0),
            refresh_at_ms: AtomicU64::new(0),
        };
        slot.store(bps);
        slot.set_refresh_at(refresh_at);
        slot
    }

    /// The milliseconds from the creation of the slot to `instant`.
    fn ms_since_creation(&self, instant: Instant) -> u64 {
        let elapsed = instant.saturating_duration_since(self.created_at);
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }

    /// The value of the pair. A value that is [`MAX_VALUE_AGE`] old is not
    /// used, so the result is then `None`.
    fn bps(&self) -> Option<f64> {
        let now_ms = self.ms_since_creation(Instant::now());
        let age = now_ms.saturating_sub(self.fetched_at_ms.load(Ordering::Relaxed));
        if Duration::from_millis(age) >= MAX_VALUE_AGE {
            return None;
        }
        let bps = f64::from_bits(self.bps.load(Ordering::Relaxed));
        (!bps.is_nan()).then_some(bps)
    }

    /// Stores the answer of the BFF. The age of the value and the backoff
    /// start again.
    fn store(&self, bps: Option<f64>) {
        self.bps
            .store(bps.unwrap_or(f64::NAN).to_bits(), Ordering::Relaxed);
        let now_ms = self.ms_since_creation(Instant::now());
        self.fetched_at_ms.store(now_ms, Ordering::Relaxed);
        self.failed_fetches.store(0, Ordering::Relaxed);
    }

    fn set_refresh_at(&self, refresh_at: Instant) {
        let refresh_at_ms = self.ms_since_creation(refresh_at);
        self.refresh_at_ms.store(refresh_at_ms, Ordering::Relaxed);
    }

    fn is_due_for_refresh(&self, now: Instant) -> bool {
        self.refresh_at_ms.load(Ordering::Relaxed) <= self.ms_since_creation(now)
    }

    /// Sets the next fetch of a pair whose fetch failed: after
    /// [`FIRST_RETRY_BACKOFF`], or two times longer for each failed fetch in
    /// a row before this one, up to the refresh interval.
    fn retry_after_backoff(&self, refresh_interval: Duration) {
        let failed_before = self.failed_fetches.fetch_add(1, Ordering::Relaxed);
        let backoff = FIRST_RETRY_BACKOFF
            .saturating_mul(2u32.saturating_pow(failed_before))
            .min(refresh_interval);
        self.set_refresh_at(Instant::now() + backoff);
    }

    fn refresh_again_after_one_interval(&self, refresh_interval: Duration) {
        self.set_refresh_at(Instant::now() + refresh_interval);
    }

    /// Stores the response of the refresh of the pair and sets the time of
    /// its next fetch: one refresh interval after a stored answer, and the
    /// backoff after a response that is not stored.
    fn store_refresh_response(&self, response: Response, refresh_interval: Duration) {
        match response {
            // The BFF can also answer no value when its price source fails.
            // A pair that has a value keeps it, as after a failed fetch.
            Ok(None) if self.bps().is_some() => self.retry_after_backoff(refresh_interval),
            Ok(bps) => {
                self.store(bps);
                self.refresh_again_after_one_interval(refresh_interval);
            }
            Err(_) => self.retry_after_backoff(refresh_interval),
        }
    }
}

/// The cache: one slot for each cached pair. A cached pair has the last
/// answer of the BFF, and that answer can be no value. A pair whose first
/// fetch failed or whose value is one hour old also has no value. A new pair
/// in a full cache replaces the pair with the oldest lookup (LRU). A pair that
/// no query asked for in `max-idle` leaves the cache.
struct SlippageToleranceCache {
    slots: Cache<TokenPair, Arc<Slot>>,
    refresh_interval: Duration,
}

impl SlippageToleranceCache {
    fn new(config: &CacheConfig) -> Self {
        Self {
            // The LRU policy always takes a new pair. The default policy
            // (LFU) can refuse one, and each query then fetches that pair
            // again. Only `get` counts as a lookup: the refresh reads the
            // pairs with `iter`, which does not.
            slots: Cache::builder()
                .max_capacity(config.max_size.get() as u64)
                .eviction_policy(EvictionPolicy::lru())
                .time_to_idle(config.max_idle)
                .build(),
            refresh_interval: config.refresh_interval,
        }
    }

    fn get(&self, pair: TokenPair) -> Option<Arc<Slot>> {
        self.slots.get(&pair)
    }

    fn insert(&self, pair: TokenPair, bps: Option<f64>) {
        let jitter = rand::random_range(-FIRST_REFRESH_JITTER..=FIRST_REFRESH_JITTER);
        let first_refresh = self.refresh_interval.mul_f64(1. + jitter);
        let slot = Slot::new(bps, Instant::now() + first_refresh);
        self.slots.insert(pair, Arc::new(slot));
    }

    /// Adds a pair whose first fetch failed. It has no value, and its next
    /// fetch is after the backoff.
    fn insert_failed(&self, pair: TokenPair) {
        let slot = Arc::new(Slot::new(None, Instant::now()));
        slot.retry_after_backoff(self.refresh_interval);
        self.slots.insert(pair, slot);
    }

    /// Every cached pair whose refresh time came, with its slot. The refresh
    /// writes a new value into the slot: an `insert` would count as a lookup
    /// and keep the pair cached.
    fn due_for_refresh(&self) -> Vec<(TokenPair, Arc<Slot>)> {
        let now = Instant::now();
        self.slots
            .iter()
            .filter(|(_, slot)| slot.is_due_for_refresh(now))
            .map(|(pair, slot)| (*pair, slot))
            .collect()
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "bff")]
struct Metrics {
    /// Requests for the slippage tolerance of a pair by result: value,
    /// no_value (the BFF has no price history for a token) or error.
    #[metric(labels("result"))]
    slippage_tolerance_fetches: IntCounterVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Self::instance(observe::metrics::get_storage_registry()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::address, std::collections::HashSet};

    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    fn pair(token_a: Address, token_b: Address) -> TokenPair {
        TokenPair::new(token_a, token_b).unwrap()
    }

    /// The pair of the token with last byte `byte` and the zero address.
    fn numbered_pair(byte: u8) -> TokenPair {
        pair(Address::ZERO, Address::with_last_byte(byte))
    }

    fn cached_pairs(cache: &SlippageToleranceCache) -> HashSet<TokenPair> {
        cache.slots.iter().map(|(pair, _)| *pair).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn request_that_gets_no_permit_fails_at_the_request_timeout() {
        let config = toml::from_str("url = 'http://bff'\nmax-concurrent-requests = 1").unwrap();
        let client = Client::new(&config, Chain::Mainnet);
        // The only permit is taken, so the request waits and sends nothing.
        let _permit = client.request_permits.acquire().await.unwrap();

        let start = Instant::now();
        let response = client.request(pair(USDC, WETH)).await;
        assert!(
            matches!(response, Err(Error::PermitTimeout)),
            "{response:?}"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[test]
    fn token_pair_has_two_different_tokens_in_one_order() {
        assert_eq!(TokenPair::new(USDC, WETH), TokenPair::new(WETH, USDC));
        assert_eq!(TokenPair::new(USDC, USDC), None);
    }

    #[test]
    fn slot_keeps_the_last_stored_value() {
        let slot = Slot::new(None, Instant::now());
        assert_eq!(slot.bps(), None);
        slot.store(Some(35.));
        assert_eq!(slot.bps(), Some(35.));
        slot.store(None);
        assert_eq!(slot.bps(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn slot_has_no_value_one_hour_after_the_last_successful_fetch() {
        let slot = Slot::new(Some(35.), Instant::now());
        tokio::time::advance(Duration::from_secs(3599)).await;
        assert_eq!(slot.bps(), Some(35.));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(slot.bps(), None);

        // A successful fetch gives the slot a value again.
        slot.store(Some(40.));
        tokio::time::advance(Duration::from_secs(3599)).await;
        assert_eq!(slot.bps(), Some(40.));
    }

    #[test]
    fn full_cache_takes_a_new_pair_and_removes_the_pair_with_the_oldest_lookup() {
        let cache = SlippageToleranceCache::new(&toml::from_str("max-size = 100").unwrap());
        for byte in 1..=100 {
            cache.insert(numbered_pair(byte), None);
        }
        cache.slots.run_pending_tasks();
        // After this lookup the second pair has the oldest lookup.
        cache.get(numbered_pair(1));

        // The new pair is one whose first fetch failed.
        cache.insert_failed(numbered_pair(101));
        cache.slots.run_pending_tasks();
        let mut expected: HashSet<_> = (1..=101).map(numbered_pair).collect();
        expected.remove(&numbered_pair(2));
        assert_eq!(cached_pairs(&cache), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn pairs_that_enter_the_cache_together_are_due_at_different_times() {
        let config = toml::from_str("refresh-interval = '1000s'").unwrap();
        let cache = SlippageToleranceCache::new(&config);
        for byte in 1..=100 {
            cache.insert(numbered_pair(byte), None);
        }

        // The first refresh of each pair is up to 20% of the interval before
        // or after the interval.
        tokio::time::advance(Duration::from_secs(799)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(201)).await;
        let due = cache.due_for_refresh().len();
        assert!(0 < due && due < 100, "{due} pairs are due");
        tokio::time::advance(Duration::from_secs(200)).await;
        assert_eq!(cache.due_for_refresh().len(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn refreshed_pair_is_due_again_after_one_interval() {
        let config = toml::from_str("refresh-interval = '15m'").unwrap();
        let cache = SlippageToleranceCache::new(&config);
        cache.insert(pair(USDC, WETH), None);
        // The first refresh is up to 20% of the interval late.
        tokio::time::advance(Duration::from_secs(1080)).await;
        let (_, slot) = cache.due_for_refresh().pop().unwrap();
        slot.refresh_again_after_one_interval(cache.refresh_interval);

        tokio::time::advance(Duration::from_secs(899)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(cache.due_for_refresh().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_fetch_is_tried_again_after_a_backoff_up_to_the_refresh_interval() {
        let config = toml::from_str("refresh-interval = '100s'").unwrap();
        let cache = SlippageToleranceCache::new(&config);
        cache.insert_failed(pair(USDC, WETH));
        let slot = cache.get(pair(USDC, WETH)).unwrap();
        assert_eq!(slot.bps(), None);

        // The backoff is 30 s, then 60 s, then the refresh interval.
        for backoff in [30, 60, 100, 100] {
            tokio::time::advance(Duration::from_secs(backoff - 1)).await;
            assert!(cache.due_for_refresh().is_empty());
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(cache.due_for_refresh().len(), 1);
            slot.retry_after_backoff(cache.refresh_interval);
        }

        // A successful fetch starts the backoff again.
        slot.store(Some(35.));
        slot.retry_after_backoff(cache.refresh_interval);
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(cache.due_for_refresh().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_with_no_value_keeps_the_value_of_the_pair_until_it_is_too_old() {
        let config = toml::from_str("refresh-interval = '15m'").unwrap();
        let cache = SlippageToleranceCache::new(&config);
        cache.insert(pair(USDC, WETH), Some(35.));
        let slot = cache.get(pair(USDC, WETH)).unwrap();

        // The pair keeps its value, and its next fetch is after the backoff.
        slot.store_refresh_response(Ok(None), cache.refresh_interval);
        assert_eq!(slot.bps(), Some(35.));
        tokio::time::advance(Duration::from_secs(29)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(cache.due_for_refresh().len(), 1);

        // The value is now too old, so the answer of no value is stored and
        // the next fetch is one interval later.
        tokio::time::advance(MAX_VALUE_AGE).await;
        assert_eq!(slot.bps(), None);
        slot.store_refresh_response(Ok(None), cache.refresh_interval);
        tokio::time::advance(Duration::from_secs(899)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(cache.due_for_refresh().len(), 1);

        // An answer with a value is stored at once.
        slot.store_refresh_response(Ok(Some(40.)), cache.refresh_interval);
        assert_eq!(slot.bps(), Some(40.));
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_does_not_count_as_a_lookup() {
        let cache = SlippageToleranceCache::new(&toml::from_str("max-size = 100").unwrap());
        for byte in 1..=100 {
            cache.insert(numbered_pair(byte), None);
        }
        cache.slots.run_pending_tasks();
        // Ten refreshes: each one reads every pair that is due and writes a
        // value to its slot. Two intervals make every pair due.
        for _ in 0..10 {
            tokio::time::advance(cache.refresh_interval * 2).await;
            for (_, slot) in cache.due_for_refresh() {
                slot.store(Some(35.));
                slot.refresh_again_after_one_interval(cache.refresh_interval);
            }
            cache.slots.run_pending_tasks();
        }

        // The refreshes read the pairs in a different order, and they did
        // not change which pair has the oldest lookup: the first pair.
        cache.insert(numbered_pair(101), None);
        cache.slots.run_pending_tasks();
        let expected: HashSet<_> = (2..=101).map(numbered_pair).collect();
        assert_eq!(cached_pairs(&cache), expected);
    }
}
