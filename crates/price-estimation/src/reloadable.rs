use {
    crate::{
        CompetitionPriceEstimating,
        PriceEstimateResult,
        PriceEstimationError,
        Query,
        RankedEstimates,
        StreamingPriceEstimating,
    },
    arc_swap::ArcSwap,
    futures::{
        future::{BoxFuture, FutureExt},
        stream::{BoxStream, StreamExt},
    },
    std::sync::Arc,
};

/// An estimator that can be replaced while it serves requests. A request that
/// has started is finished by the estimator it started with.
pub struct Reloadable<T>(ArcSwap<T>);

impl<T> Reloadable<T> {
    pub fn new(estimator: Arc<T>) -> Self {
        Self(ArcSwap::new(estimator))
    }

    /// Sends the requests that start from now on to `estimator`.
    pub fn replace(&self, estimator: Arc<T>) {
        self.0.store(estimator);
    }
}

impl<T: CompetitionPriceEstimating> CompetitionPriceEstimating for Reloadable<T> {
    fn estimates(
        &self,
        query: Arc<Query>,
    ) -> BoxFuture<'_, Result<RankedEstimates, PriceEstimationError>> {
        let estimator = self.0.load_full();
        async move { estimator.estimates(query).await }.boxed()
    }
}

impl<T: StreamingPriceEstimating> StreamingPriceEstimating for Reloadable<T> {
    fn estimate_stream(&self, query: Arc<Query>) -> BoxStream<'_, PriceEstimateResult> {
        let estimator = self.0.load_full();
        async_stream::stream! {
            let mut estimates = estimator.estimate_stream(query);
            while let Some(estimate) = estimates.next().await {
                yield estimate;
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{Estimate, MockCompetitionPriceEstimating, MockStreamingPriceEstimating},
        alloy::primitives::U256,
    };

    fn estimate(out_amount: u64) -> Estimate {
        Estimate {
            out_amount: U256::from(out_amount),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn new_requests_go_to_the_replacement() {
        let competition = |out_amount| {
            let mut competition = MockCompetitionPriceEstimating::new();
            competition.expect_estimates().returning(move |_| {
                async move { Ok(RankedEstimates::new(estimate(out_amount), [])) }.boxed()
            });
            Arc::new(competition)
        };
        let reloadable = Reloadable::new(competition(1));
        let best = async || {
            let estimates = reloadable.estimates(Default::default()).await.unwrap();
            estimates.best().clone()
        };
        assert_eq!(best().await, estimate(1));

        reloadable.replace(competition(2));
        assert_eq!(best().await, estimate(2));
    }

    #[tokio::test]
    async fn a_stream_that_has_started_is_finished_by_its_estimator() {
        let estimator = |out_amounts: [u64; 2]| {
            let mut estimator = MockStreamingPriceEstimating::new();
            estimator.expect_estimate_stream().returning(move |_| {
                futures::stream::iter(out_amounts.map(|out_amount| Ok(estimate(out_amount))))
                    .boxed()
            });
            Arc::new(estimator)
        };
        let reloadable = Reloadable::new(estimator([1, 2]));
        let mut started = reloadable.estimate_stream(Default::default());
        assert_eq!(started.next().await, Some(Ok(estimate(1))));

        reloadable.replace(estimator([3, 4]));
        assert_eq!(started.next().await, Some(Ok(estimate(2))));
        assert_eq!(started.next().await, None);

        let estimates: Vec<_> = reloadable
            .estimate_stream(Default::default())
            .collect()
            .await;
        assert_eq!(estimates, [Ok(estimate(3)), Ok(estimate(4))]);
    }
}
