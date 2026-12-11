//! The client with its cache of the slippage tolerances of token pairs.
//! Background tasks fetch the values of the pairs that the queries ask for,
//! and fetch every cached value again at an interval.

use {
    crate::{Config, api::Api},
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

/// A pair and the slot that gets its slippage tolerance.
type PairSlot = (TokenPair, Arc<Slot>);

/// A client for the BFF endpoints of one chain. It caches the slippage
/// tolerances of token pairs, in basis points. A query takes the two tokens in
/// any order. A pair of one token has no value.
pub struct Client {
    api: Api,
    slots: Slots,
    /// The pairs that a query added to the cache without a wait, for the task
    /// that fetches their slippage tolerance.
    requested: mpsc::UnboundedSender<PairSlot>,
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
    pub async fn slippage_tolerance_bps(&self, token_a: Address, token_b: Address) -> Option<f64> {
        let pair = TokenPair::new(token_a, token_b)?;
        let (bps, added) = self.slots.bps_or_add_pair(pair);
        let Some(slot) = added else { return bps };
        self.fetch_and_store(pair, &slot).await;
        slot.bps()
    }

    /// The cached slippage tolerance of the market of the two tokens.
    /// A pair that is not in the cache stays out of it.
    pub fn cached_slippage_tolerance_bps(&self, token_a: Address, token_b: Address) -> Option<f64> {
        self.slots.bps(TokenPair::new(token_a, token_b)?)
    }

    /// The cached slippage tolerance of the market of the two tokens.
    /// It never waits for the BFF: a pair that is not in the cache is added to
    /// it without a value, and a background task fetches the value.
    pub fn cached_slippage_tolerance_bps_or_request_fetch(
        &self,
        token_a: Address,
        token_b: Address,
    ) -> Option<f64> {
        let pair = TokenPair::new(token_a, token_b)?;
        let (bps, added) = self.slots.bps_or_add_pair(pair);
        if let Some(slot) = added {
            Metrics::get().slippage_tolerance_requested_pairs.inc();
            // The send only fails when the fetch task is gone.
            let _ = self.requested.send((pair, slot));
        }
        bps
    }

    /// Fetches the slippage tolerance of `pair` and writes it to `slot`, when
    /// a request permit is free. A failed fetch keeps the value that the slot
    /// has.
    async fn fetch_and_store(&self, pair: TokenPair, slot: &Slot) {
        let _permit = self.request_permits.acquire().await;
        let TokenPair(token_a, token_b) = pair;
        let result = match self.api.slippage_tolerance_bps(token_a, token_b).await {
            Ok(bps) => {
                slot.store(bps);
                if bps.is_some() {
                    FetchResult::Value
                } else {
                    FetchResult::NoValue
                }
            }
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
    }
}

/// Fetches the slippage tolerance of each pair that a query added to the
/// cache without a wait. It ends when the client is dropped.
async fn fetch_requested_pairs(
    client: Weak<Client>,
    max_concurrent_requests: usize,
    mut requests: mpsc::UnboundedReceiver<PairSlot>,
) {
    let requested = stream::poll_fn(|context| requests.poll_recv(context));
    fetch_and_store_each(&client, max_concurrent_requests, requested).await;
}

/// Fetches the slippage tolerance of every cached pair again, once in each
/// `refresh_interval`. The limit of concurrent requests sets the rate of the
/// fetches. It ends when the client is dropped.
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
        fetch_and_store_each(&client, max_concurrent_requests, stream::iter(cached)).await;
    }
}

/// Fetches the slippage tolerance of each pair. Only `max_concurrent_requests`
/// pairs wait for a request permit at one time, so a long list delays a query
/// by one turn at most. The client is held only during a fetch, so the list
/// ends soon after the client is dropped.
async fn fetch_and_store_each(
    client: &Weak<Client>,
    max_concurrent_requests: usize,
    pairs: impl futures::Stream<Item = PairSlot>,
) {
    pairs
        .for_each_concurrent(max_concurrent_requests, |(pair, slot)| {
            let client = client.upgrade();
            async move {
                if let Some(client) = client {
                    client.fetch_and_store(pair, &slot).await;
                }
            }
        })
        .await;
}

/// The slippage tolerance of one pair as the bits of a double. NaN is no
/// value.
struct Slot(AtomicU64);

impl Default for Slot {
    fn default() -> Self {
        Self(AtomicU64::new(f64::NAN.to_bits()))
    }
}

impl Slot {
    fn bps(&self) -> Option<f64> {
        let bps = f64::from_bits(self.0.load(Ordering::Relaxed));
        (!bps.is_nan()).then_some(bps)
    }

    fn store(&self, bps: Option<f64>) {
        let bits = bps.unwrap_or(f64::NAN).to_bits();
        self.0.store(bits, Ordering::Relaxed);
    }
}

/// The slot of each cached pair. A full cache drops the pair whose last
/// lookup is the oldest.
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

    fn bps(&self, pair: TokenPair) -> Option<f64> {
        self.0.get(&pair)?.bps()
    }

    /// The slippage tolerance of `pair` and, if this call added the pair, its
    /// new slot.
    fn bps_or_add_pair(&self, pair: TokenPair) -> (Option<f64>, Option<Arc<Slot>>) {
        // A lookup by reference copies the pair only when it adds it.
        let entry = self.0.entry_by_ref(&pair).or_default();
        let added = entry.is_fresh();
        let slot = entry.into_value();
        (slot.bps(), added.then_some(slot))
    }

    /// Every cached pair with its slot. The refresh writes a new value into
    /// the slot: an `insert` would count as a lookup and keep the pair
    /// cached.
    fn all(&self) -> Vec<PairSlot> {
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
    fn slot_has_no_value_until_one_is_stored() {
        let slot = Slot::default();
        assert_eq!(slot.bps(), None);
        slot.store(Some(35.));
        assert_eq!(slot.bps(), Some(35.));
        slot.store(None);
        assert_eq!(slot.bps(), None);
    }

    #[test]
    fn only_the_first_lookup_of_a_pair_adds_it() {
        let slots = Slots::new(10);

        // A lookup that does not add the pair leaves the cache as it is.
        assert_eq!(slots.bps(pair(USDC, WETH)), None);
        assert!(slots.all().is_empty());

        let (bps, added) = slots.bps_or_add_pair(pair(USDC, WETH));
        assert_eq!(bps, None);
        // The fetch writes its result to the slot of the pair.
        added.unwrap().store(Some(35.));
        let (bps, added) = slots.bps_or_add_pair(pair(WETH, USDC));
        assert_eq!(bps, Some(35.));
        assert!(added.is_none());
        assert_eq!(slots.all().len(), 1);
    }

    #[test]
    fn full_cache_drops_the_pair_with_the_oldest_lookup() {
        let slots = Slots::new(2);
        slots.bps_or_add_pair(numbered_pair(1));
        slots.bps_or_add_pair(numbered_pair(2));
        slots.0.run_pending_tasks();
        // A lookup of pair 1 makes pair 2 the oldest.
        slots.bps(numbered_pair(1));
        slots.0.run_pending_tasks();
        slots.bps_or_add_pair(numbered_pair(3));
        slots.0.run_pending_tasks();

        assert_eq!(
            cached_pairs(&slots),
            HashSet::from([numbered_pair(1), numbered_pair(3)])
        );
    }

    #[test]
    fn refresh_does_not_count_as_a_lookup() {
        let slots = Slots::new(2);
        slots.bps_or_add_pair(numbered_pair(1));
        slots.bps_or_add_pair(numbered_pair(2));
        slots.0.run_pending_tasks();
        // The refresh reads every pair and writes a value to its slot.
        for (_, slot) in slots.all() {
            slot.store(Some(35.));
        }
        slots.0.run_pending_tasks();
        slots.bps_or_add_pair(numbered_pair(3));
        slots.0.run_pending_tasks();

        // Pair 1 still has the oldest lookup, so the cache drops it. Pair 2
        // keeps the value of the refresh.
        assert_eq!(
            cached_pairs(&slots),
            HashSet::from([numbered_pair(2), numbered_pair(3)])
        );
        assert_eq!(slots.bps(numbered_pair(2)), Some(35.));
    }
}
