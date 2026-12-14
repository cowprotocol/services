//! The client with its cache of the slippage tolerances of token pairs.
//! A pair enters the cache when the BFF answers a request for it. A
//! background task fetches every cached value again at an interval.

use {
    crate::{
        Config,
        api::Api,
        deduplicated::{self, DeduplicatedClient},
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
        sync::{
            Arc,
            OnceLock,
            Weak,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    },
    tokio::time::{Instant, MissedTickBehavior},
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
    bff: DeduplicatedClient,
    cache: SlippageToleranceCache,
}

impl Client {
    /// Starts an empty cache and the task that fetches the cached slippage
    /// tolerances again. The task stops when the client is dropped.
    pub fn new(config: &Config, chain: Chain) -> Arc<Self> {
        let client = Arc::new(Self {
            bff: DeduplicatedClient::new(Api::new(config, chain)),
            cache: SlippageToleranceCache::new(config.cache.max_size.get() as u64),
        });
        tokio::spawn(refresh_cached_pairs(
            Arc::downgrade(&client),
            config.cache.max_concurrent_refreshes.get(),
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
        if let Some(slot) = self.cache.get(pair) {
            return slot.bps();
        }
        let bps = self.fetch(pair).await.ok()?;
        self.cache.insert(pair, bps);
        bps
    }

    /// Fetches the slippage tolerance of `pair`. It logs and counts the
    /// result.
    async fn fetch(&self, pair: TokenPair) -> Result<Option<f64>, deduplicated::Error> {
        let TokenPair(token_a, token_b) = pair;
        let response = self.bff.slippage_tolerance_bps(token_a, token_b).await;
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

/// Fetches the slippage tolerance of every cached pair again, once in each
/// `refresh_interval`. `max_concurrent_refreshes` sets the rate of the
/// fetches. A failed fetch keeps the value that the pair has. It ends when
/// the client is dropped.
async fn refresh_cached_pairs(
    client: Weak<Client>,
    max_concurrent_refreshes: usize,
    refresh_interval: Duration,
) {
    // The first tick is one interval after the start. A tick at the start
    // fetches the pairs of the first queries a second time.
    let first_refresh = Instant::now() + refresh_interval;
    let mut interval = tokio::time::interval_at(first_refresh, refresh_interval);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(cached) = client.upgrade().map(|client| client.cache.all()) else {
            return;
        };
        // The client is held only during a fetch.
        stream::iter(cached)
            .for_each_concurrent(max_concurrent_refreshes, |(pair, slot)| {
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

/// The cache: one slot for each cached pair. A cached pair has the last
/// answer of the BFF, and that answer can be no value. A full cache drops the
/// pair whose last lookup is the oldest.
struct SlippageToleranceCache(Cache<TokenPair, Arc<Slot>>);

impl SlippageToleranceCache {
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
        cache.all().into_iter().map(|(pair, _)| pair).collect()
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
        let cache = SlippageToleranceCache::new(10);
        assert!(cache.get(pair(USDC, WETH)).is_none());
        assert!(cache.all().is_empty());

        cache.insert(pair(USDC, WETH), Some(35.));
        assert_eq!(cache.get(pair(WETH, USDC)).unwrap().bps(), Some(35.));
        // A cached pair can have no value.
        cache.insert(pair(USDC, WETH), None);
        assert_eq!(cache.get(pair(WETH, USDC)).unwrap().bps(), None);
        assert_eq!(cache.all().len(), 1);
    }

    #[test]
    fn full_cache_drops_the_pair_with_the_oldest_lookup() {
        let cache = SlippageToleranceCache::new(2);
        cache.insert(numbered_pair(1), None);
        cache.insert(numbered_pair(2), None);
        cache.0.run_pending_tasks();
        // A lookup of pair 1 makes pair 2 the oldest.
        cache.get(numbered_pair(1));
        cache.0.run_pending_tasks();
        cache.insert(numbered_pair(3), None);
        cache.0.run_pending_tasks();

        assert_eq!(
            cached_pairs(&cache),
            HashSet::from([numbered_pair(1), numbered_pair(3)])
        );
    }

    #[test]
    fn refresh_does_not_count_as_a_lookup() {
        let cache = SlippageToleranceCache::new(2);
        cache.insert(numbered_pair(1), None);
        cache.insert(numbered_pair(2), None);
        cache.0.run_pending_tasks();
        // The refresh reads every pair and writes a value to its slot.
        for (_, slot) in cache.all() {
            slot.store(Some(35.));
        }
        cache.0.run_pending_tasks();
        cache.insert(numbered_pair(3), None);
        cache.0.run_pending_tasks();

        // Pair 1 still has the oldest lookup, so the cache drops it. Pair 2
        // keeps the value of the refresh.
        assert_eq!(
            cached_pairs(&cache),
            HashSet::from([numbered_pair(2), numbered_pair(3)])
        );
        assert_eq!(cache.get(numbered_pair(2)).unwrap().bps(), Some(35.));
    }
}
