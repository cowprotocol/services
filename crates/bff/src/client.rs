//! The client with its cache of the slippage tolerances of token pairs.
//! A pair enters the cache when the BFF answers a request for it. A
//! background task fetches every cached value again at an interval.
//!
//! The client sends one request for a pair at a time, and it limits how many
//! requests run at one time.

use {
    crate::{CacheConfig, Config, api::Api},
    alloy_primitives::Address,
    chain::Chain,
    futures::{FutureExt, StreamExt, stream},
    moka::sync::Cache,
    prometheus_client::{
        encoding::{EncodeLabelSet, EncodeLabelValue, LabelValueEncoder},
        metrics::{counter::Counter, family::Family},
    },
    request_sharing::BoxRequestSharing,
    std::{
        sync::{
            Arc,
            Mutex,
            OnceLock,
            Weak,
            atomic::{AtomicU64, Ordering},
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

/// The part of the refresh interval in which the first refresh of a pair is
/// at a random time. Pairs that enter the cache together are fetched again
/// in a period of this length, not at one time.
const FIRST_REFRESH_JITTER: f64 = 0.1;

/// Two different tokens, the lower address first. The order of the tokens
/// does not change the slippage tolerance of their market.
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
    #[error("no response in the request timeout, which includes the wait for a request permit")]
    Timeout,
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
    /// A failed request is not cached, so the next query tries again.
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
            let bps = client.fetch(pair).await.ok()?;
            client.cache.insert(pair, bps);
            bps
        });
        fetch_and_cache.await.ok().flatten()
    }

    /// Fetches the slippage tolerance of `pair`. It logs and counts the
    /// result. If a request for the pair is in progress, the fetch sends
    /// nothing and gets the response of that request.
    ///
    /// Do not drop this future before it ends if another caller can wait for
    /// the same request: `Shared` can then fail to wake the other caller.
    async fn fetch(self: &Arc<Self>, pair: TokenPair) -> Response {
        let new_request = |&pair: &TokenPair| {
            // A request in progress holds the client until it ends.
            let client = Arc::clone(self);
            async move { client.request(pair).await.map_err(Arc::new) }.boxed()
        };
        let response = self.in_flight.shared_or_else(pair, new_request).await;
        let result = match &response {
            Ok(Some(_)) => FetchResult::Value,
            Ok(None) => FetchResult::NoValue,
            Err(error) => {
                tracing::warn!(
                    ?pair,
                    ?error,
                    "failed to fetch the slippage tolerance of a pair"
                );
                FetchResult::Error
            }
        };
        Metrics::get()
            .slippage_tolerance_fetches
            .get_or_create(&FetchLabels { result })
            .inc();
        response
    }

    /// Sends one request for the slippage tolerance of `pair`. The request
    /// starts when a request permit is free. It fails if it does not end in
    /// the request timeout.
    async fn request(&self, pair: TokenPair) -> Result<Option<f64>, Error> {
        let TokenPair(token_a, token_b) = pair;
        let request = async {
            // The semaphore is never closed, so the result is a permit.
            let _permit = self.request_permits.acquire().await;
            self.api.slippage_tolerance_bps(token_a, token_b).await
        };
        match tokio::time::timeout(self.request_timeout, request).await {
            Ok(response) => Ok(response?),
            Err(_) => Err(Error::Timeout),
        }
    }
}

/// Fetches the slippage tolerance of each cached pair again when the pair is
/// due, one time in each refresh interval. A failed fetch keeps the value
/// that the pair has. It ends when the client is dropped.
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
        // one time, so a long list delays a query by one turn at most. The
        // client is held only during a fetch.
        stream::iter(due)
            .for_each_concurrent(max_concurrent_requests, |(pair, slot)| {
                let client = client.upgrade();
                async move {
                    let Some(client) = client else { return };
                    if let Ok(bps) = client.fetch(pair).await {
                        slot.store(bps);
                    }
                    client.cache.refresh_again_after_one_interval(&slot);
                }
            })
            .await;
    }
}

/// The slippage tolerance of one cached pair and the time of its next
/// refresh.
struct Slot {
    /// The bits of a double. NaN is no value.
    bps: AtomicU64,
    refresh_at: Mutex<Instant>,
}

impl Slot {
    fn new(bps: Option<f64>, refresh_at: Instant) -> Self {
        let slot = Self {
            bps: AtomicU64::new(0),
            refresh_at: Mutex::new(refresh_at),
        };
        slot.store(bps);
        slot
    }

    fn bps(&self) -> Option<f64> {
        let bps = f64::from_bits(self.bps.load(Ordering::Relaxed));
        (!bps.is_nan()).then_some(bps)
    }

    fn store(&self, bps: Option<f64>) {
        let bits = bps.unwrap_or(f64::NAN).to_bits();
        self.bps.store(bits, Ordering::Relaxed);
    }
}

/// The cache: one slot for each cached pair. A cached pair has the last
/// answer of the BFF, and that answer can be no value. A full cache keeps the
/// pairs with the most lookups (LFU), so it can refuse a new pair.
struct SlippageToleranceCache {
    slots: Cache<TokenPair, Arc<Slot>>,
    refresh_interval: Duration,
}

impl SlippageToleranceCache {
    fn new(config: &CacheConfig) -> Self {
        Self {
            // The default eviction policy of the cache is LFU.
            slots: Cache::builder()
                .max_capacity(config.max_size.get() as u64)
                .build(),
            refresh_interval: config.refresh_interval,
        }
    }

    fn get(&self, pair: TokenPair) -> Option<Arc<Slot>> {
        self.slots.get(&pair)
    }

    fn insert(&self, pair: TokenPair, bps: Option<f64>) {
        let jitter = FIRST_REFRESH_JITTER * rand::random::<f64>();
        let first_refresh = self.refresh_interval.mul_f64(1. - jitter);
        let slot = Slot::new(bps, Instant::now() + first_refresh);
        self.slots.insert(pair, Arc::new(slot));
    }

    /// Every cached pair whose refresh time came, with its slot. The refresh
    /// writes a new value into the slot: an `insert` would count as a lookup
    /// and keep the pair cached.
    fn due_for_refresh(&self) -> Vec<(TokenPair, Arc<Slot>)> {
        let now = Instant::now();
        self.slots
            .iter()
            .filter(|(_, slot)| *slot.refresh_at.lock().unwrap() <= now)
            .map(|(pair, slot)| (*pair, slot))
            .collect()
    }

    fn refresh_again_after_one_interval(&self, slot: &Slot) {
        *slot.refresh_at.lock().unwrap() = Instant::now() + self.refresh_interval;
    }
}

#[derive(Default)]
struct Metrics {
    slippage_tolerance_fetches: Family<FetchLabels, Counter>,
}

impl Metrics {
    fn get() -> &'static Self {
        static METRICS: OnceLock<Metrics> = OnceLock::new();
        METRICS.get_or_init(|| {
            let metrics = Self::default();
            observe::client_metrics::register(|registry| {
                let registry = registry.sub_registry_with_prefix("bff");
                registry.register(
                    "slippage_tolerance_fetches",
                    "Fetches of the slippage tolerance of a pair by result",
                    metrics.slippage_tolerance_fetches.clone(),
                );
            });
            metrics
        })
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct FetchLabels {
    result: FetchResult,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum FetchResult {
    Value,
    /// The BFF has no price history for a token.
    NoValue,
    /// The request failed.
    Error,
}

impl EncodeLabelValue for FetchResult {
    fn encode(&self, encoder: &mut LabelValueEncoder) -> std::fmt::Result {
        let value = match self {
            Self::Value => "value",
            Self::NoValue => "no_value",
            Self::Error => "error",
        };
        EncodeLabelValue::encode(&value, encoder)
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

    #[test]
    fn metrics_have_the_bff_prefix_and_a_result_label() {
        let metrics = Metrics::get();
        for result in [FetchResult::Value, FetchResult::NoValue, FetchResult::Error] {
            metrics
                .slippage_tolerance_fetches
                .get_or_create(&FetchLabels { result })
                .inc();
        }

        let text = observe::client_metrics::encode();
        for line in [
            "bff_slippage_tolerance_fetches_total{result=\"value\"} 1",
            "bff_slippage_tolerance_fetches_total{result=\"no_value\"} 1",
            "bff_slippage_tolerance_fetches_total{result=\"error\"} 1",
        ] {
            assert!(text.contains(line), "{line} is not in:\n{text}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_that_gets_no_permit_fails_at_the_request_timeout() {
        let config = toml::from_str("url = 'http://bff'\nmax-concurrent-requests = 1").unwrap();
        let client = Client::new(&config, Chain::Mainnet);
        // The only permit is taken, so the request waits and sends nothing.
        let _permit = client.request_permits.acquire().await.unwrap();

        let start = Instant::now();
        let response = client.request(pair(USDC, WETH)).await;
        assert!(matches!(response, Err(Error::Timeout)), "{response:?}");
        assert_eq!(start.elapsed(), Duration::from_secs(10));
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

    #[test]
    fn lookup_does_not_add_a_pair() {
        let cache = SlippageToleranceCache::new(&CacheConfig::default());
        assert!(cache.get(pair(USDC, WETH)).is_none());
        assert!(cached_pairs(&cache).is_empty());

        cache.insert(pair(USDC, WETH), Some(35.));
        assert_eq!(cache.get(pair(WETH, USDC)).unwrap().bps(), Some(35.));
        // A cached pair can have no value.
        cache.insert(pair(USDC, WETH), None);
        assert_eq!(cache.get(pair(WETH, USDC)).unwrap().bps(), None);
        assert_eq!(cached_pairs(&cache).len(), 1);
    }

    #[test]
    fn full_cache_refuses_a_pair_with_fewer_lookups_than_the_cached_pairs() {
        let cache = SlippageToleranceCache::new(&toml::from_str("max-size = 100").unwrap());
        for byte in 1..=100 {
            cache.insert(numbered_pair(byte), None);
        }
        for _ in 0..5 {
            for byte in 1..=100 {
                cache.get(numbered_pair(byte));
            }
            cache.slots.run_pending_tasks();
        }

        cache.insert(numbered_pair(101), None);
        cache.slots.run_pending_tasks();
        assert!(cache.get(numbered_pair(101)).is_none());
        assert_eq!(cached_pairs(&cache).len(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn pairs_that_enter_the_cache_together_are_due_at_different_times() {
        let config = toml::from_str("refresh-interval = '1000s'").unwrap();
        let cache = SlippageToleranceCache::new(&config);
        for byte in 1..=100 {
            cache.insert(numbered_pair(byte), None);
        }

        // The first refresh of each pair is in the last 10% of the interval.
        tokio::time::advance(Duration::from_secs(899)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(51)).await;
        let due = cache.due_for_refresh().len();
        assert!(0 < due && due < 100, "{due} pairs are due");
        tokio::time::advance(Duration::from_secs(50)).await;
        assert_eq!(cache.due_for_refresh().len(), 100);
    }

    #[tokio::test(start_paused = true)]
    async fn refreshed_pair_is_due_again_after_one_interval() {
        let config = toml::from_str("refresh-interval = '15m'").unwrap();
        let cache = SlippageToleranceCache::new(&config);
        cache.insert(pair(USDC, WETH), None);
        tokio::time::advance(Duration::from_mins(15)).await;
        let (_, slot) = cache.due_for_refresh().pop().unwrap();
        cache.refresh_again_after_one_interval(&slot);

        tokio::time::advance(Duration::from_secs(899)).await;
        assert!(cache.due_for_refresh().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(cache.due_for_refresh().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_does_not_count_as_a_lookup() {
        let cache = SlippageToleranceCache::new(&toml::from_str("max-size = 100").unwrap());
        for byte in 1..=100 {
            cache.insert(numbered_pair(byte), None);
        }
        cache.slots.run_pending_tasks();
        // Ten refreshes: each one reads every pair that is due and writes a
        // value to its slot.
        for _ in 0..10 {
            tokio::time::advance(cache.refresh_interval).await;
            for (_, slot) in cache.due_for_refresh() {
                slot.store(Some(35.));
                cache.refresh_again_after_one_interval(&slot);
            }
            cache.slots.run_pending_tasks();
        }

        // The cached pairs have no lookups. A new pair with three lookups
        // has more, so the full cache takes it.
        for _ in 0..3 {
            cache.get(numbered_pair(101));
        }
        cache.insert(numbered_pair(101), None);
        cache.slots.run_pending_tasks();
        assert!(cache.get(numbered_pair(101)).is_some());
        assert_eq!(cached_pairs(&cache).len(), 100);
    }
}
