//! The client with its cache of the slippage tolerances of token pairs.
//! A pair enters the cache when the BFF answers a request for it. A
//! background task fetches every cached value again at an interval.

use {
    crate::{
        Config,
        api::{self, Api},
    },
    alloy_primitives::Address,
    chain::Chain,
    futures::{StreamExt, stream},
    moka::{policy::EvictionPolicy, sync::Cache},
    prometheus_client::{
        encoding::{EncodeLabelSet, EncodeLabelValue, LabelValueEncoder},
        metrics::{counter::Counter, family::Family},
    },
    std::{
        collections::HashSet,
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
        sync::{Semaphore, mpsc},
        time::{Instant, MissedTickBehavior},
    },
};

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

/// A client for the BFF endpoints of one chain. It caches the slippage
/// tolerances of token pairs, in basis points. A query takes the two tokens in
/// any order. A pair of one token has no value.
pub struct Client {
    api: Api,
    slots: Slots,
    /// The pairs that a query did not find in the cache and did not wait
    /// for, for the task that fetches their slippage tolerance.
    requested: mpsc::UnboundedSender<TokenPair>,
    /// The pairs in `requested` that the task did not fetch yet. A pair is in
    /// the queue one time at most.
    queued: Mutex<HashSet<TokenPair>>,
    /// One permit for each request that can run at one time.
    request_permits: Semaphore,
}

impl Client {
    /// Starts an empty cache and the tasks that fetch the slippage
    /// tolerances. The tasks stop when the client is dropped.
    pub fn new(config: &Config, chain: Chain) -> Arc<Self> {
        let (pair_request_snd, pair_request_rcv) = mpsc::unbounded_channel();
        let max_concurrent_requests = config.max_concurrent_requests.get();
        let client = Arc::new(Self {
            api: Api::new(config, chain),
            slots: Slots::new(config.cache.max_size.get() as u64),
            requested: pair_request_snd,
            queued: Mutex::default(),
            request_permits: Semaphore::new(max_concurrent_requests),
        });
        tokio::spawn(fetch_requested_pairs(
            Arc::downgrade(&client),
            max_concurrent_requests,
            pair_request_rcv,
        ));
        tokio::spawn(refresh_cached_pairs(
            Arc::downgrade(&client),
            max_concurrent_requests,
            config.cache.refresh_interval,
        ));
        client
    }

    /// The slippage tolerance of the market of the two tokens.
    ///
    /// If the pair isn't cached, the BFF will answer the request and the
    /// response will be cached. Following queries will be answered from cache.
    /// A failed request is not cached, so the next query tries again.
    pub async fn slippage_tolerance_bps(&self, token_a: Address, token_b: Address) -> Option<f64> {
        let pair = TokenPair::new(token_a, token_b)?;
        match self.slots.get(pair) {
            Some(slot) => slot.bps(),
            None => self.fetch_and_cache(pair).await,
        }
    }

    /// The cached slippage tolerance of the market of the two tokens.
    /// A pair that is not in the cache stays out of it.
    pub fn cached_slippage_tolerance_bps(&self, token_a: Address, token_b: Address) -> Option<f64> {
        self.slots.get(TokenPair::new(token_a, token_b)?)?.bps()
    }

    /// The cached slippage tolerance of the market of the two tokens.
    /// It never waits for the BFF: a background task fetches and caches a
    /// pair that is not in the cache.
    pub fn cached_slippage_tolerance_bps_or_request_fetch(
        &self,
        token_a: Address,
        token_b: Address,
    ) -> Option<f64> {
        let pair = TokenPair::new(token_a, token_b)?;
        if let Some(slot) = self.slots.get(pair) {
            return slot.bps();
        }
        if self.queued.lock().unwrap().insert(pair) {
            Metrics::get().slippage_tolerance_requested_pairs.inc();
            // The send only fails when the fetch task is gone.
            let _ = self.requested.send(pair);
        }
        None
    }

    /// Fetches the slippage tolerance of `pair` and adds the pair to the
    /// cache. A pair whose fetch failed stays out of the cache.
    async fn fetch_and_cache(&self, pair: TokenPair) -> Option<f64> {
        let bps = self.fetch(pair).await.ok()?;
        self.slots.insert(pair, bps);
        bps
    }

    /// Fetches the slippage tolerance of `pair` when a request permit is
    /// free. It logs and counts the result.
    async fn fetch(&self, pair: TokenPair) -> Result<Option<f64>, api::Error> {
        let _permit = self.request_permits.acquire().await;
        let TokenPair(token_a, token_b) = pair;
        let response = self.api.slippage_tolerance_bps(token_a, token_b).await;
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
}

/// Fetches and caches each pair that a query did not find in the cache and
/// did not wait for. Only `max_concurrent_requests` pairs wait for a request
/// permit at one time. It ends when the client is dropped.
async fn fetch_requested_pairs(
    client: Weak<Client>,
    max_concurrent_requests: usize,
    mut requests: mpsc::UnboundedReceiver<TokenPair>,
) {
    stream::poll_fn(|context| requests.poll_recv(context))
        .for_each_concurrent(max_concurrent_requests, |pair| {
            let client = client.upgrade();
            async move {
                let Some(client) = client else { return };
                client.fetch_and_cache(pair).await;
                // A pair whose fetch failed can enter the queue again.
                client.queued.lock().unwrap().remove(&pair);
            }
        })
        .await;
}

/// Fetches the slippage tolerance of every cached pair again, once in each
/// `refresh_interval`. The limit of concurrent requests sets the rate of the
/// fetches. A failed fetch keeps the value that the pair has. It ends when
/// the client is dropped.
async fn refresh_cached_pairs(
    client: Weak<Client>,
    max_concurrent_requests: usize,
    refresh_interval: Duration,
) {
    // The first tick is one interval after the start. A tick at the start
    // fetches the pairs of the first queries a second time.
    let first_refresh = Instant::now() + refresh_interval;
    let mut interval = tokio::time::interval_at(first_refresh, refresh_interval);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(cached) = client.upgrade().map(|client| client.slots.all()) else {
            return;
        };
        // Only `max_concurrent_requests` pairs wait for a request permit at
        // one time, so a long list delays a query by one turn at most. The
        // client is held only during a fetch.
        stream::iter(cached)
            .for_each_concurrent(max_concurrent_requests, |(pair, slot)| {
                let client = client.upgrade();
                async move {
                    let Some(client) = client else { return };
                    if let Ok(bps) = client.fetch(pair).await {
                        slot.store(bps);
                    }
                }
            })
            .await;
    }
}

/// The slippage tolerance of one pair as the bits of a double. NaN is no
/// value.
struct Slot(AtomicU64);

impl Slot {
    fn new(bps: Option<f64>) -> Self {
        let slot = Self(AtomicU64::new(0));
        slot.store(bps);
        slot
    }

    fn bps(&self) -> Option<f64> {
        let bps = f64::from_bits(self.0.load(Ordering::Relaxed));
        (!bps.is_nan()).then_some(bps)
    }

    fn store(&self, bps: Option<f64>) {
        let bits = bps.unwrap_or(f64::NAN).to_bits();
        self.0.store(bits, Ordering::Relaxed);
    }
}

/// The slot of each cached pair. A cached pair has the last answer of the
/// BFF, and that answer can be no value. A full cache drops the pair whose
/// last lookup is the oldest.
struct Slots(Cache<TokenPair, Arc<Slot>>);

impl Slots {
    /// The cache is LRU, because the default policy can refuse a new pair
    /// when the cache is full.
    fn new(max_pairs: u64) -> Self {
        Self(
            Cache::builder()
                .eviction_policy(EvictionPolicy::lru())
                .max_capacity(max_pairs)
                .build(),
        )
    }

    fn get(&self, pair: TokenPair) -> Option<Arc<Slot>> {
        self.0.get(&pair)
    }

    fn insert(&self, pair: TokenPair, bps: Option<f64>) {
        self.0.insert(pair, Arc::new(Slot::new(bps)));
    }

    /// Every cached pair with its slot. The refresh writes a new value into
    /// the slot: an `insert` would count as a lookup and keep the pair
    /// cached.
    fn all(&self) -> Vec<(TokenPair, Arc<Slot>)> {
        self.0.iter().map(|(pair, slot)| (*pair, slot)).collect()
    }
}

#[derive(Default)]
struct Metrics {
    slippage_tolerance_fetches: Family<FetchLabels, Counter>,
    slippage_tolerance_requested_pairs: Counter,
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
                registry.register(
                    "slippage_tolerance_requested_pairs",
                    "Pairs that a lookup added to the cache of slippage tolerances",
                    metrics.slippage_tolerance_requested_pairs.clone(),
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

    fn cached_pairs(slots: &Slots) -> HashSet<TokenPair> {
        slots.all().into_iter().map(|(pair, _)| pair).collect()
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
        metrics.slippage_tolerance_requested_pairs.inc();

        let text = observe::client_metrics::encode();
        for line in [
            "bff_slippage_tolerance_fetches_total{result=\"value\"} 1",
            "bff_slippage_tolerance_fetches_total{result=\"no_value\"} 1",
            "bff_slippage_tolerance_fetches_total{result=\"error\"} 1",
            "bff_slippage_tolerance_requested_pairs_total 1",
        ] {
            assert!(text.contains(line), "{line} is not in:\n{text}");
        }
    }

    #[test]
    fn token_pair_has_two_different_tokens_in_one_order() {
        assert_eq!(TokenPair::new(USDC, WETH), TokenPair::new(WETH, USDC));
        assert_eq!(TokenPair::new(USDC, USDC), None);
    }

    #[test]
    fn slot_keeps_the_last_stored_value() {
        let slot = Slot::new(None);
        assert_eq!(slot.bps(), None);
        slot.store(Some(35.));
        assert_eq!(slot.bps(), Some(35.));
        slot.store(None);
        assert_eq!(slot.bps(), None);
    }

    #[test]
    fn lookup_does_not_add_a_pair() {
        let slots = Slots::new(10);
        assert!(slots.get(pair(USDC, WETH)).is_none());
        assert!(slots.all().is_empty());

        slots.insert(pair(USDC, WETH), Some(35.));
        assert_eq!(slots.get(pair(WETH, USDC)).unwrap().bps(), Some(35.));
        // A cached pair can have no value.
        slots.insert(pair(USDC, WETH), None);
        assert_eq!(slots.get(pair(WETH, USDC)).unwrap().bps(), None);
        assert_eq!(slots.all().len(), 1);
    }

    #[test]
    fn pair_that_is_not_cached_enters_the_fetch_queue_one_time() {
        let config = toml::from_str("url = 'https://bff.cow.fi'").unwrap();
        let (requested, mut queue) = mpsc::unbounded_channel();
        let client = Client {
            api: Api::new(&config, Chain::Mainnet),
            slots: Slots::new(10),
            requested,
            queued: Mutex::default(),
            request_permits: Semaphore::new(1),
        };

        assert_eq!(
            client.cached_slippage_tolerance_bps_or_request_fetch(USDC, WETH),
            None
        );
        assert_eq!(
            client.cached_slippage_tolerance_bps_or_request_fetch(WETH, USDC),
            None
        );
        assert_eq!(queue.try_recv(), Ok(pair(USDC, WETH)));
        assert!(queue.try_recv().is_err());
        // The lookups did not add the pair to the cache.
        assert!(client.slots.all().is_empty());

        // A cached pair does not enter the queue.
        client.slots.insert(pair(USDC, Address::ZERO), None);
        assert_eq!(
            client.cached_slippage_tolerance_bps_or_request_fetch(USDC, Address::ZERO),
            None
        );
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn full_cache_drops_the_pair_with_the_oldest_lookup() {
        let slots = Slots::new(2);
        slots.insert(numbered_pair(1), None);
        slots.insert(numbered_pair(2), None);
        slots.0.run_pending_tasks();
        // A lookup of pair 1 makes pair 2 the oldest.
        slots.get(numbered_pair(1));
        slots.0.run_pending_tasks();
        slots.insert(numbered_pair(3), None);
        slots.0.run_pending_tasks();

        assert_eq!(
            cached_pairs(&slots),
            HashSet::from([numbered_pair(1), numbered_pair(3)])
        );
    }

    #[test]
    fn refresh_does_not_count_as_a_lookup() {
        let slots = Slots::new(2);
        slots.insert(numbered_pair(1), None);
        slots.insert(numbered_pair(2), None);
        slots.0.run_pending_tasks();
        // The refresh reads every pair and writes a value to its slot.
        for (_, slot) in slots.all() {
            slot.store(Some(35.));
        }
        slots.0.run_pending_tasks();
        slots.insert(numbered_pair(3), None);
        slots.0.run_pending_tasks();

        // Pair 1 still has the oldest lookup, so the cache drops it. Pair 2
        // keeps the value of the refresh.
        assert_eq!(
            cached_pairs(&slots),
            HashSet::from([numbered_pair(2), numbered_pair(3)])
        );
        assert_eq!(slots.get(numbered_pair(2)).unwrap().bps(), Some(35.));
    }
}
