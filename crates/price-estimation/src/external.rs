use {
    crate::{
        PriceEstimateResult,
        PriceEstimating,
        Query,
        quote_id::QuoteIdAllocator,
        trade_finding::{external::ExternalTradeFinder, trade_estimator::TradeEstimator},
        trade_verifier::TradeVerifying,
    },
    ethrpc::block_stream::CurrentBlockWatcher,
    observe::redact::PartiallyRedactedUrl,
    rate_limit::RateLimiter,
    reqwest::Client,
    std::sync::Arc,
};

pub struct ExternalPriceEstimator(TradeEstimator);

impl ExternalPriceEstimator {
    pub fn new(
        driver: PartiallyRedactedUrl,
        client: Client,
        rate_limiter: Arc<RateLimiter>,
        block_stream: CurrentBlockWatcher,
        quote_ids: Arc<QuoteIdAllocator>,
    ) -> Self {
        Self(TradeEstimator::new(
            Arc::new(ExternalTradeFinder::new(
                driver.clone(),
                client,
                block_stream,
                quote_ids,
            )),
            rate_limiter,
        ))
    }

    pub fn verified(&self, verifier: Arc<dyn TradeVerifying>) -> Self {
        Self(self.0.clone().with_verifier(verifier))
    }
}

impl PriceEstimating for ExternalPriceEstimator {
    fn estimate(&self, query: Arc<Query>) -> futures::future::BoxFuture<'_, PriceEstimateResult> {
        self.0.estimate(query)
    }
}
