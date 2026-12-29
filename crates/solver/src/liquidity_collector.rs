use {
    crate::liquidity::Liquidity,
    anyhow::Result,
    liquidity_sources::{base_tokens::BaseTokens, recent_block_cache::Block},
    model::TokenPair,
    std::{collections::HashSet, future::Future, sync::Arc, time::Duration},
    tokio::sync::RwLock,
    tracing::{Instrument, instrument},
};

#[async_trait::async_trait]
pub trait LiquidityCollecting: Send + Sync {
    async fn get_liquidity(
        &self,
        pairs: HashSet<TokenPair>,
        at_block: Block,
    ) -> Result<Vec<Liquidity>>;
}

pub struct LiquidityCollector {
    pub liquidity_sources: Vec<Box<dyn LiquidityCollecting>>,
    pub base_tokens: Arc<BaseTokens>,
}

#[async_trait::async_trait]
impl LiquidityCollecting for LiquidityCollector {
    #[instrument(skip_all, fields(pair_count = pairs.len()))]
    async fn get_liquidity(
        &self,
        pairs: HashSet<TokenPair>,
        at_block: Block,
    ) -> Result<Vec<Liquidity>> {
        let pairs = self.base_tokens.relevant_pairs(pairs.into_iter());
        let futures = self
            .liquidity_sources
            .iter()
            .map(|source| source.get_liquidity(pairs.clone(), at_block));
        let amms: Vec<_> = futures::future::join_all(futures)
            .await
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        tracing::debug!("got {} AMMs", amms.len());
        Ok(amms)
    }
}

/// A liquidity source which might not be initialised on creation. Instead
/// initialisation gets retried in a background task over and over until it
/// succeeds. Until the liquidity source has been initialised no liquidity will
/// be provided.
/// Also allows to periodically re-initialize the liquidity source.
pub struct BackgroundInitLiquiditySource<L> {
    liquidity_source: Arc<RwLock<Option<L>>>,
}

impl<L> BackgroundInitLiquiditySource<L> {
    /// Creates a new liquidity source which might only be initialized at a
    /// later point in time. A failed init is retried after a delay that starts
    /// at 1s and doubles up to `max_retry_delay`. If a `reinit_interval` is
    /// provided the liquidity source will be reinitialized periodically.
    pub fn new<I, F>(
        label: &str,
        init: I,
        max_retry_delay: Duration,
        reinit_interval: Option<Duration>,
    ) -> Self
    where
        I: Fn() -> F + Send + Sync + 'static,
        F: Future<Output = Result<L>> + Send,
        L: LiquidityCollecting + 'static,
    {
        Metrics::get()
            .liquidity_enabled
            .with_label_values(&[label])
            .set(0);
        let liquidity_source = Arc::new(RwLock::new(None));
        let inner = liquidity_source.clone();
        let inner_label = label.to_owned();
        tokio::task::spawn(
            async move {
                let first_retry_delay = Duration::from_secs(1).min(max_retry_delay);
                let mut retry_delay = first_retry_delay;
                loop {
                    match init().await {
                        Err(err) => {
                            tracing::warn!(
                                "failed to initialise liquidity source; next init attempt in \
                                 {retry_delay:?}: {err:?}"
                            );
                            tokio::time::sleep(retry_delay).await;
                            retry_delay = retry_delay.saturating_mul(2).min(max_retry_delay);
                        }
                        Ok(source) => {
                            retry_delay = first_retry_delay;
                            *inner.write().await = Some(source);
                            tracing::debug!("successfully (re)initialized liquidity source");
                            Metrics::get()
                                .liquidity_enabled
                                .with_label_values(&[&inner_label])
                                .inc();

                            match reinit_interval {
                                Some(timeout) => tokio::time::sleep(timeout).await,
                                None => break,
                            }
                        }
                    }
                }
            }
            .instrument(tracing::info_span!("init", source = label)),
        );

        Self { liquidity_source }
    }
}

#[async_trait::async_trait]
impl<L> LiquidityCollecting for BackgroundInitLiquiditySource<L>
where
    L: LiquidityCollecting,
{
    async fn get_liquidity(
        &self,
        pairs: HashSet<TokenPair>,
        at_block: Block,
    ) -> Result<Vec<Liquidity>> {
        match &*self.liquidity_source.read().await {
            Some(source) => source.get_liquidity(pairs, at_block).await,
            None => Ok(vec![]),
        }
    }
}

#[derive(prometheus_metric_storage::MetricStorage)]
struct Metrics {
    /// Tracks whether or not the graph based liquidity is currently enabled.
    #[metric(labels("source"))]
    liquidity_enabled: prometheus::IntGaugeVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Metrics::instance(observe::metrics::get_storage_registry()).unwrap()
    }
}

#[cfg(test)]
mod test {
    use {
        super::*,
        futures::FutureExt,
        liquidity_sources::recent_block_cache::Block,
        std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    struct FakeSource;
    #[async_trait::async_trait]
    impl LiquidityCollecting for FakeSource {
        async fn get_liquidity(
            &self,
            _pairs: HashSet<TokenPair>,
            _at_block: Block,
        ) -> Result<Vec<Liquidity>> {
            // Yield here to verify that fetching liquidity in uninitialised
            // state will never yield.
            tokio::task::yield_now().await;
            // Use specific error message to verify initialisation
            Err(anyhow::anyhow!("I am initialised"))
        }
    }

    #[tokio::test]
    async fn delayed_init() {
        const ATTEMPTS: usize = 3;
        let counter = Arc::new(AtomicUsize::new(0));

        let closure_counter = counter.clone();
        let init = move || {
            let closure_counter = closure_counter.clone();
            async move {
                let attempt = closure_counter.fetch_add(1, Ordering::SeqCst);
                if attempt + 1 >= ATTEMPTS {
                    Ok(FakeSource)
                } else {
                    Err(anyhow::anyhow!("init failed"))
                }
            }
        };

        let source = BackgroundInitLiquiditySource::new(
            "fake_delayed_init",
            init,
            Duration::from_millis(10),
            None,
        );
        let gauge = Metrics::get()
            .liquidity_enabled
            .with_label_values(&["fake_delayed_init"]);
        assert_eq!(gauge.get(), 0);

        let liquidity = source
            .get_liquidity(
                Default::default(),
                Block::Recent {
                    schedule_update: false,
                },
            )
            .now_or_never();
        // As long as the liquidity source is not initialised `get_liquidity`
        // returns immediately with 0 liquidity.
        assert!(liquidity.unwrap().unwrap().is_empty());

        // wait until initialisation is finished
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // init loop ran expected number of times
        assert_eq!(counter.load(Ordering::SeqCst), ATTEMPTS);
        let liquidity = source
            .get_liquidity(
                Default::default(),
                Block::Recent {
                    schedule_update: false,
                },
            )
            .await;
        assert_eq!(liquidity.unwrap_err().to_string(), "I am initialised");
        assert_eq!(gauge.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_delay_doubles_up_to_max() {
        let start = tokio::time::Instant::now();
        let attempts = Arc::new(Mutex::new(Vec::new()));

        let closure_attempts = attempts.clone();
        let init = move || {
            let closure_attempts = closure_attempts.clone();
            async move {
                let mut attempts = closure_attempts.lock().unwrap();
                attempts.push(start.elapsed());
                if attempts.len() < 5 {
                    Err(anyhow::anyhow!("init failed"))
                } else {
                    Ok(FakeSource)
                }
            }
        };

        let _source = BackgroundInitLiquiditySource::new(
            "fake_retry_backoff",
            init,
            Duration::from_secs(3),
            None,
        );
        tokio::time::sleep(Duration::from_secs(60)).await;

        // Retries wait 1s, 2s, then the 3s cap.
        assert_eq!(
            *attempts.lock().unwrap(),
            [0, 1, 3, 6, 9].map(Duration::from_secs)
        );
    }

    #[tokio::test]
    async fn reinit() {
        let counter = Arc::new(AtomicUsize::new(0));

        let closure_counter = counter.clone();
        let init = move || {
            let closure_counter = closure_counter.clone();
            async move {
                closure_counter.fetch_add(1, Ordering::SeqCst);
                // Never return errors so every time this closure
                // runs means 1 full initialization of the source.
                Ok(FakeSource)
            }
        };

        let source = BackgroundInitLiquiditySource::new(
            "fake_reinit",
            init,
            Duration::from_millis(10),
            Some(Duration::from_millis(10)),
        );

        // wait for 5 full re-init cycles
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        // init loop ran expected number of times (note that we allow for slight
        // variance due to our very short timeouts here).
        assert!((5..=6).contains(&counter.load(Ordering::SeqCst)));
        let liquidity = source
            .get_liquidity(
                Default::default(),
                Block::Recent {
                    schedule_update: false,
                },
            )
            .await;
        assert_eq!(liquidity.unwrap_err().to_string(), "I am initialised");

        let gauge = Metrics::get()
            .liquidity_enabled
            .with_label_values(&["fake_reinit"]);
        assert!((5..=6).contains(&gauge.get()));
    }
}
