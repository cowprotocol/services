use {
    super::{QuoteVerificationMode, native::NativePriceEstimating},
    crate::PriceEstimationError,
    futures::{
        future::{BoxFuture, FutureExt},
        stream::{FuturesUnordered, StreamExt},
    },
    gas_price_estimation::GasPriceEstimating,
    model::order::OrderKind,
    std::{
        cmp::Ordering,
        fmt::Debug,
        num::NonZeroUsize,
        sync::{Arc, OnceLock},
        time::Instant,
    },
};

mod native;
mod quote;

/// Stage index and index within stage of an estimator stored in the
/// [`CompetitionEstimator`] used as an identifier.
#[derive(Copy, Debug, Clone, Default, Eq, PartialEq)]
struct EstimatorIndex(usize, usize);

type PriceEstimationStage<T> = Vec<(String, T)>;
type ResultWithIndex<O> = (EstimatorIndex, Result<O, PriceEstimationError>);

/// Price estimator that pulls estimates from various sources
/// and competes on the best price. Sources are provided as a list of lists, the
/// outer list representing the sequential stage of the search, and the inner
/// list representing all source that should be queried in parallel in the given
/// stage Returns a price estimation early if there is a configurable number of
/// successful estimates for every query or if all price sources returned an
/// estimate.
pub struct CompetitionEstimator<T> {
    stages: Vec<PriceEstimationStage<T>>,
    usable_results_for_early_return: NonZeroUsize,
    ranking: PriceRanking,
    verification_mode: QuoteVerificationMode,
}

impl<T: Send + Sync + 'static> CompetitionEstimator<T> {
    pub fn new(stages: Vec<PriceEstimationStage<T>>, ranking: PriceRanking) -> Self {
        assert!(!stages.is_empty());
        assert!(stages.iter().all(|stage| !stage.is_empty()));
        Self {
            stages,
            usable_results_for_early_return: NonZeroUsize::MAX,
            ranking,
            verification_mode: QuoteVerificationMode::Unverified,
        }
    }

    /// Configures if verified price estimates should be ranked higher than
    /// unverified ones even if the price is worse.
    /// Per default verified quotes do not get preferred.
    pub fn with_verification(self, mode: QuoteVerificationMode) -> Self {
        Self {
            verification_mode: mode,
            ..self
        }
    }

    /// Enables the estimator to return after it got the configured number of
    /// successful results instead of having to wait for all estimators to
    /// return a result.
    pub fn with_early_return(self, usable_results_for_early_return: NonZeroUsize) -> Self {
        Self {
            usable_results_for_early_return,
            ..self
        }
    }

    /// Produce results for the given `input` until the caller does not expect
    /// any more results or we produced all the results we can.
    async fn produce_results<Q, R>(
        &self,
        query: Q,
        result_is_usable: impl Fn(&Result<R, PriceEstimationError>) -> bool,
        get_single_result: impl Fn(Context<'_, T, Q>) -> BoxFuture<'_, Result<R, PriceEstimationError>>
        + Send
        + 'static,
    ) -> Vec<ResultWithIndex<R>>
    where
        Q: Clone + Debug + Send + 'static,
        R: Clone + Debug + Send,
    {
        let start = Instant::now();
        let mut results = vec![];
        let mut stage_index = 0;

        let missing_results = |results: &[ResultWithIndex<R>]| {
            let usable = results.iter().filter(|(_, r)| result_is_usable(r)).count();
            self.usable_results_for_early_return
                .get()
                .saturating_sub(usable)
        };

        'outer: while stage_index < self.stages.len() {
            let mut requests = FuturesUnordered::new();

            // Collect requests until it's at least theoretically possible to
            // produce enough results to return early.
            let requests_for_batch = missing_results(&results);
            let remaining_stages = Arc::new(OnceLock::new());

            while stage_index < self.stages.len() && requests.len() < requests_for_batch {
                let stage = &self.stages.get(stage_index).expect("index checked by loop");
                let futures = stage.iter().enumerate().map(|(index, (name, estimator))| {
                    get_single_result(Context {
                        estimator,
                        name,
                        query: query.clone(),
                        remaining_stages: Arc::clone(&remaining_stages),
                    })
                    .map(move |result| (EstimatorIndex(stage_index, index), result))
                    .boxed()
                });
                requests.extend(futures);
                stage_index += 1;
            }
            // Init remaining stages once we know how many stages we had to
            // kick-off and BEFORE we start polling the futures.
            remaining_stages
                .set(self.stages.len() - stage_index)
                .expect("this is the only place where we init the value");

            while let Some((estimator_index, result)) = requests.next().await {
                let (name, _estimator) = &self.stages[estimator_index.0][estimator_index.1];
                tracing::debug!(
                    ?query,
                    ?result,
                    estimator = name,
                    requests = requests.len(),
                    results = results.len(),
                    elapsed = ?start.elapsed(),
                    "new price estimate"
                );
                results.push((estimator_index, result));

                if missing_results(&results) == 0 {
                    break 'outer;
                }
            }
        }

        results
    }

    fn report_winner<Q: Debug, R: Debug>(
        &self,
        query: &Q,
        kind: OrderKind,
        (index, result): &ResultWithIndex<R>,
    ) {
        let EstimatorIndex(stage_index, estimator_index) = index;
        let (name, _estimator) = &self.stages[*stage_index][*estimator_index];
        report_winner_by_name(query, kind, name, result);
    }
}

/// Logs the winning estimate and, if it is a quote, counts the win for its
/// estimator.
fn report_winner_by_name<Q: Debug, R: Debug>(
    query: &Q,
    kind: OrderKind,
    name: &str,
    result: &Result<R, PriceEstimationError>,
) {
    tracing::debug!(?query, ?result, estimator = name, "winning price estimate");
    if result.is_ok() {
        metrics()
            .queries_won
            .with_label_values(&[name, kind.label()])
            .inc();
    }
}

struct Context<'a, ESTIMATOR, QUERY> {
    /// the estimator that is supposed to compute a price
    estimator: &'a ESTIMATOR,
    /// which query to compute a price for
    query: QUERY,
    /// the number of stages that are left after the queries
    /// produced by this Context's stages.
    remaining_stages: Arc<OnceLock<usize>>,
    /// Name of the estimator
    name: &'a str,
}

impl<'a, E, Q> Context<'a, E, Q> {
    fn remaining_stages(&self) -> usize {
        *self
            .remaining_stages
            .get()
            .expect("initialization happens before the first use")
    }
}

fn compare_error(a: &PriceEstimationError, b: &PriceEstimationError) -> Ordering {
    // Errors are sorted by recoverability. E.g. a rate-limited estimation may
    // succeed if tried again, whereas unsupported order types can never recover
    // unless code changes. This can be used to decide which errors we want to
    // cache
    fn error_to_integer_priority(err: &PriceEstimationError) -> u8 {
        match err {
            // highest priority (prefer)
            PriceEstimationError::TradingOutsideAllowedWindow { .. }
            | PriceEstimationError::TokenTemporarilySuspended { .. }
            | PriceEstimationError::InsufficientLiquidity { .. }
            | PriceEstimationError::CustomSolverError { .. } => 6,
            PriceEstimationError::RateLimited => 5,
            PriceEstimationError::ProtocolInternal(_) => 4,
            PriceEstimationError::EstimatorInternal(_) => 3,
            PriceEstimationError::UnsupportedToken { .. } => 2,
            PriceEstimationError::NoLiquidity | PriceEstimationError::StalePrice => 1,
            PriceEstimationError::UnsupportedOrderType(_) => 0,
            // lowest priority
        }
    }
    error_to_integer_priority(a).cmp(&error_to_integer_priority(b))
}

#[derive(prometheus_metric_storage::MetricStorage, Clone, Debug)]
#[metric(subsystem = "competition_price_estimator")]
struct Metrics {
    /// Number of wins for a particular price estimator and order kind.
    ///
    /// Note that the order kind is included in the metric. This is because some
    /// estimators only support sell orders (e.g. 1Inch) which would skew the
    /// total metrics. Additionally, this allows us to see how different
    /// estimators behave for buy vs sell orders.
    #[metric(labels("estimator_type", "order_kind"))]
    queries_won: prometheus::IntCounterVec,
}

fn metrics() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry())
        .expect("unexpected error getting metrics instance")
}

/// The metric which decides the winning price estimate.
#[derive(Clone)]
pub enum PriceRanking {
    /// The highest quoted `out_amount` gets picked regardless of trade
    /// complexity.
    MaxOutAmount,
    /// Returns the estimate where `out_amount - fees` is highest.
    BestBangForBuck {
        native: Arc<dyn NativePriceEstimating>,
        gas: Arc<dyn GasPriceEstimating>,
    },
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            CompetitionPriceEstimating,
            Estimate,
            HEALTHY_PRICE_ESTIMATION_TIME,
            MockPriceEstimating,
            PriceEstimating,
            PriceEstimationError,
            Query,
            StreamingPriceEstimating,
        },
        alloy::primitives::{Address, U256},
        anyhow::anyhow,
        futures::{StreamExt, channel::oneshot::channel},
        model::order::OrderKind,
        number::nonzero::NonZeroU256,
        std::time::Duration,
        tokio::time::sleep,
    };

    #[tokio::test]
    async fn works() {
        let queries = [
            Arc::new(Query {
                verification: Default::default(),
                sell_token: Address::with_last_byte(0),
                buy_token: Address::with_last_byte(1),
                in_amount: NonZeroU256::try_from(1).unwrap(),
                kind: OrderKind::Buy,
                block_dependent: false,
                fast_path: false,
                quote_expires_at: None,
                price_quality: model::quote::PriceQuality::Verified,
                timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            }),
            Arc::new(Query {
                verification: Default::default(),
                sell_token: Address::with_last_byte(2),
                buy_token: Address::with_last_byte(3),
                in_amount: NonZeroU256::try_from(1).unwrap(),
                kind: OrderKind::Sell,
                block_dependent: false,
                fast_path: false,
                quote_expires_at: None,
                price_quality: model::quote::PriceQuality::Verified,
                timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            }),
            Arc::new(Query {
                verification: Default::default(),
                sell_token: Address::with_last_byte(2),
                buy_token: Address::with_last_byte(3),
                in_amount: NonZeroU256::try_from(1).unwrap(),
                kind: OrderKind::Buy,
                block_dependent: false,
                fast_path: false,
                quote_expires_at: None,
                price_quality: model::quote::PriceQuality::Verified,
                timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            }),
            Arc::new(Query {
                verification: Default::default(),
                sell_token: Address::with_last_byte(3),
                buy_token: Address::with_last_byte(4),
                in_amount: NonZeroU256::try_from(1).unwrap(),
                kind: OrderKind::Buy,
                block_dependent: false,
                fast_path: false,
                quote_expires_at: None,
                price_quality: model::quote::PriceQuality::Verified,
                timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            }),
            Arc::new(Query {
                verification: Default::default(),
                sell_token: Address::with_last_byte(5),
                buy_token: Address::with_last_byte(6),
                in_amount: NonZeroU256::try_from(1).unwrap(),
                kind: OrderKind::Buy,
                block_dependent: false,
                fast_path: false,
                quote_expires_at: None,
                price_quality: model::quote::PriceQuality::Verified,
                timeout: HEALTHY_PRICE_ESTIMATION_TIME,
            }),
        ];
        let estimates = [
            Estimate {
                out_amount: U256::ONE,
                gas: 1,
                ..Default::default()
            },
            Estimate {
                out_amount: U256::from(2),
                gas: 1,
                ..Default::default()
            },
        ];

        let setup_estimator = |responses: Vec<Result<Estimate, PriceEstimationError>>| {
            let mut estimator = MockPriceEstimating::new();
            for response in responses {
                estimator.expect_estimate().times(1).returning(move |_| {
                    let response = response.clone();
                    async move { response }.boxed()
                });
            }
            estimator
        };

        let first = setup_estimator(vec![
            Ok(estimates[0].clone()),
            Ok(estimates[0].clone()),
            Ok(estimates[0].clone()),
            Err(PriceEstimationError::ProtocolInternal(anyhow!("a"))),
            Err(PriceEstimationError::NoLiquidity),
        ]);

        let second = setup_estimator(vec![
            Err(PriceEstimationError::ProtocolInternal(anyhow!(""))),
            Ok(estimates[1].clone()),
            Ok(estimates[1].clone()),
            Err(PriceEstimationError::ProtocolInternal(anyhow!("b"))),
            Err(PriceEstimationError::UnsupportedToken {
                token: Address::new([0; 20]),
                reason: "".to_string(),
            }),
        ]);

        let priority: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![vec![
                ("first".to_owned(), Arc::new(first)),
                ("second".to_owned(), Arc::new(second)),
            ]],
            PriceRanking::MaxOutAmount,
        );

        let result = priority
            .estimates(queries[0].clone())
            .await
            .map(|r| r.into_vec());
        assert_eq!(result.unwrap(), vec![estimates[0].clone()]);

        let result = priority
            .estimates(queries[1].clone())
            .await
            .map(|r| r.into_vec());
        // sell order: higher out_amount wins; both quotes appear in ranked
        // order
        assert_eq!(result.as_ref().unwrap()[0], estimates[1]);
        assert_eq!(result.as_ref().unwrap()[1], estimates[0]);

        let result = priority
            .estimates(queries[2].clone())
            .await
            .map(|r| r.into_vec());
        // buy order: lower sell cost wins; both quotes appear in ranked order
        assert_eq!(result.as_ref().unwrap()[0], estimates[0]);
        assert_eq!(result.as_ref().unwrap()[1], estimates[1]);

        // arbitrarily returns one of equal priority errors
        let err = priority.estimates(queries[3].clone()).await.unwrap_err();
        assert!(matches!(
            err,
            PriceEstimationError::ProtocolInternal(err)
                if err.to_string() == "a" || err.to_string() == "b",
        ));

        // unsupported token has higher priority than no liquidity
        let err = priority.estimates(queries[4].clone()).await.unwrap_err();
        assert!(matches!(err, PriceEstimationError::UnsupportedToken { .. }));
    }

    #[tokio::test]
    async fn racing_estimator_returns_early() {
        let query = Arc::new(Query {
            verification: Default::default(),
            sell_token: Address::with_last_byte(0),
            buy_token: Address::with_last_byte(1),
            in_amount: NonZeroU256::try_from(1).unwrap(),
            kind: OrderKind::Buy,
            block_dependent: false,
            fast_path: false,
            quote_expires_at: None,
            price_quality: model::quote::PriceQuality::Verified,
            timeout: HEALTHY_PRICE_ESTIMATION_TIME,
        });

        fn estimate(amount: u64) -> Estimate {
            Estimate {
                out_amount: U256::from(amount),
                gas: 1,
                ..Default::default()
            }
        }

        let mut first = MockPriceEstimating::new();
        first.expect_estimate().times(1).returning(move |_| {
            // immediately return an error (not enough to terminate price
            // competition early)
            async { Err(PriceEstimationError::NoLiquidity) }.boxed()
        });

        let mut second = MockPriceEstimating::new();
        second.expect_estimate().times(1).returning(|_| {
            async {
                sleep(Duration::from_millis(10)).await;
                // return good result after some time; now we can terminate
                // early
                Ok(estimate(1))
            }
            .boxed()
        });

        let mut third = MockPriceEstimating::new();
        third.expect_estimate().times(1).returning(move |_| {
            async {
                sleep(Duration::from_millis(20)).await;
                unreachable!(
                    "This estimation gets canceled because the racing estimator already got \
                     enough estimates to return early."
                )
            }
            .boxed()
        });
        let racing: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![vec![
                ("first".to_owned(), Arc::new(first)),
                ("second".to_owned(), Arc::new(second)),
                ("third".to_owned(), Arc::new(third)),
            ]],
            PriceRanking::MaxOutAmount,
        );
        let racing = racing.with_early_return(1.try_into().unwrap());

        // third was cancelled, so only the one good result (second) is returned
        let result = racing.estimates(query).await.unwrap().into_vec();
        assert_eq!(result, vec![estimate(1)]);
    }

    #[tokio::test]
    async fn queries_stages_sequentially() {
        let query = Arc::new(Query {
            verification: Default::default(),
            sell_token: Address::with_last_byte(0),
            buy_token: Address::with_last_byte(1),
            in_amount: NonZeroU256::try_from(1).unwrap(),
            kind: OrderKind::Sell,
            block_dependent: false,
            fast_path: false,
            quote_expires_at: None,
            price_quality: model::quote::PriceQuality::Verified,
            timeout: HEALTHY_PRICE_ESTIMATION_TIME,
        });

        fn estimate(amount: u64) -> Estimate {
            Estimate {
                out_amount: U256::from(amount),
                gas: 1,
                ..Default::default()
            }
        }

        let mut first = MockPriceEstimating::new();
        first.expect_estimate().times(1).returning(move |_| {
            async {
                // First stage takes longer than second to test they are not
                // executed in parallel
                sleep(Duration::from_millis(20)).await;
                Ok(estimate(1))
            }
            .boxed()
        });

        let mut second = MockPriceEstimating::new();
        second.expect_estimate().times(1).returning(move |_| {
            async {
                sleep(Duration::from_millis(20)).await;
                Err(PriceEstimationError::NoLiquidity)
            }
            .boxed()
        });

        let mut third = MockPriceEstimating::new();
        third
            .expect_estimate()
            .times(1)
            .returning(move |_| async { Ok(estimate(3)) }.boxed());

        let mut fourth = MockPriceEstimating::new();
        fourth.expect_estimate().times(1).returning(move |_| {
            async {
                sleep(Duration::from_millis(10)).await;
                unreachable!(
                    "This estimation gets canceled because the racing estimator already got \
                     enough estimates to return early."
                )
            }
            .boxed()
        });

        let racing: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![
                vec![
                    ("first".to_owned(), Arc::new(first)),
                    ("second".to_owned(), Arc::new(second)),
                ],
                vec![
                    ("third".to_owned(), Arc::new(third)),
                    ("fourth".to_owned(), Arc::new(fourth)),
                ],
            ],
            PriceRanking::MaxOutAmount,
        );
        let racing = racing.with_early_return(2.try_into().unwrap());

        // sell order: estimate(3) beats estimate(1); second returned Err so
        // only 2 Ok quotes
        let result = racing.estimates(query).await.unwrap().into_vec();
        assert_eq!(result[0], estimate(3));
        assert_eq!(result[1], estimate(1));
    }

    #[tokio::test]
    async fn combines_stages_if_threshold_bigger_than_next_stage_length() {
        let query = Arc::new(Query {
            verification: Default::default(),
            sell_token: Address::with_last_byte(0),
            buy_token: Address::with_last_byte(1),
            in_amount: NonZeroU256::try_from(1).unwrap(),
            kind: OrderKind::Sell,
            block_dependent: false,
            fast_path: false,
            quote_expires_at: None,
            price_quality: model::quote::PriceQuality::Verified,
            timeout: HEALTHY_PRICE_ESTIMATION_TIME,
        });

        fn estimate(amount: u64) -> Estimate {
            Estimate {
                out_amount: U256::from(amount),
                gas: 1,
                ..Default::default()
            }
        }

        let (sender, mut receiver) = channel();

        let mut first = MockPriceEstimating::new();

        first.expect_estimate().times(1).return_once(move |_| {
            async {
                sleep(Duration::from_millis(20)).await;
                let _ = sender.send(());
                Ok(estimate(1))
            }
            .boxed()
        });

        let mut second = MockPriceEstimating::new();
        second.expect_estimate().times(1).return_once(move |_| {
            async move {
                // First stage hasn't finished yet
                assert!(receiver.try_recv().unwrap().is_none());
                Err(PriceEstimationError::NoLiquidity)
            }
            .boxed()
        });

        // After the first combined stage is done, we are only missing one
        // positive result, thus we query third but not fourth
        let mut third = MockPriceEstimating::new();
        third
            .expect_estimate()
            .times(1)
            .return_once(move |_| async move { Ok(estimate(1)) }.boxed());

        let mut fourth = MockPriceEstimating::new();
        fourth.expect_estimate().never();

        let racing: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator {
            stages: vec![
                vec![("first".to_owned(), Arc::new(first))],
                vec![("second".to_owned(), Arc::new(second))],
                vec![("third".to_owned(), Arc::new(third))],
                vec![("fourth".to_owned(), Arc::new(fourth))],
            ],
            usable_results_for_early_return: NonZeroUsize::new(2).unwrap(),
            ranking: PriceRanking::MaxOutAmount,
            verification_mode: QuoteVerificationMode::Unverified,
        };

        let result = racing.estimates(query).await.unwrap().into_vec();
        assert_eq!(result, vec![estimate(1), estimate(1)]);
    }

    fn make_query() -> Arc<Query> {
        Arc::new(Query {
            verification: Default::default(),
            sell_token: Address::with_last_byte(0),
            buy_token: Address::with_last_byte(1),
            in_amount: NonZeroU256::try_from(1).unwrap(),
            kind: OrderKind::Sell,
            block_dependent: false,
            fast_path: false,
            quote_expires_at: None,
            price_quality: model::quote::PriceQuality::Verified,
            timeout: HEALTHY_PRICE_ESTIMATION_TIME,
        })
    }

    /// The stream reports the competition like the one-shot path: the final
    /// best estimate wins, no matter how many improvements were forwarded
    /// before it.
    #[tokio::test]
    async fn estimate_stream_counts_the_final_best_as_the_winner() {
        let wins = |name: &str| {
            metrics()
                .queries_won
                .with_label_values(&[name, OrderKind::Sell.label()])
                .get()
        };
        let (fast_before, slow_before) = (wins("stream-fast"), wins("stream-slow"));

        let fast = {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(|_| {
                async {
                    Ok(Estimate {
                        out_amount: U256::from(1u64),
                        gas: 1,
                        ..Default::default()
                    })
                }
                .boxed()
            });
            m
        };
        let slow = {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(|_| {
                async {
                    sleep(Duration::from_millis(10)).await;
                    Ok(Estimate {
                        out_amount: U256::from(2u64),
                        gas: 1,
                        ..Default::default()
                    })
                }
                .boxed()
            });
            m
        };
        let estimator: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![vec![
                ("stream-fast".to_owned(), Arc::new(fast)),
                ("stream-slow".to_owned(), Arc::new(slow)),
            ]],
            PriceRanking::MaxOutAmount,
        );

        let results: Vec<_> = estimator.estimate_stream(make_query()).collect().await;

        // Both quotes were forwarded, the slow one improved on the fast one.
        assert_eq!(results.len(), 2);
        assert_eq!(wins("stream-slow") - slow_before, 1);
        assert_eq!(wins("stream-fast"), fast_before);
    }

    #[tokio::test]
    async fn estimate_stream_yields_all_results() {
        let fast = {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(|_| {
                async {
                    Ok(Estimate {
                        out_amount: U256::from(1u64),
                        gas: 1,
                        ..Default::default()
                    })
                }
                .boxed()
            });
            m
        };
        let slow = {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(|_| {
                async {
                    sleep(Duration::from_millis(10)).await;
                    Ok(Estimate {
                        out_amount: U256::from(2u64),
                        gas: 1,
                        ..Default::default()
                    })
                }
                .boxed()
            });
            m
        };

        let estimator: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![vec![
                ("fast".to_owned(), Arc::new(fast)),
                ("slow".to_owned(), Arc::new(slow)),
            ]],
            PriceRanking::MaxOutAmount,
        );

        let results: Vec<_> = estimator.estimate_stream(make_query()).collect().await;

        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.is_ok()));
        // `fast` (out_amount 1) resolves immediately while `slow` sleeps, so a
        // stream that yields as results arrive must emit `fast` first. A serial
        // collect-then-yield implementation would fail this.
        let amounts: Vec<_> = results
            .iter()
            .map(|r| r.as_ref().unwrap().out_amount)
            .collect();
        assert_eq!(amounts, vec![U256::from(1u64), U256::from(2u64)]);
    }

    /// A transient error is held back, not forwarded: once a later solver
    /// returns a usable quote, the client sees only the quote, never the error.
    #[tokio::test]
    async fn estimate_stream_suppresses_errors_when_a_quote_arrives() {
        let ok = {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(|_| {
                async {
                    // Resolve after the error to prove the earlier error is
                    // dropped rather than forwarded ahead of the quote.
                    sleep(Duration::from_millis(10)).await;
                    Ok(Estimate {
                        out_amount: U256::from(1u64),
                        gas: 1,
                        ..Default::default()
                    })
                }
                .boxed()
            });
            m
        };
        let err = {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate()
                .times(1)
                .returning(|_| async { Err(PriceEstimationError::NoLiquidity) }.boxed());
            m
        };

        let estimator: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![vec![
                ("ok".to_owned(), Arc::new(ok)),
                ("err".to_owned(), Arc::new(err)),
            ]],
            PriceRanking::MaxOutAmount,
        );

        let results: Vec<_> = estimator.estimate_stream(make_query()).collect().await;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].as_ref().unwrap().out_amount, U256::from(1u64));
    }

    /// When every estimator fails, nothing is forwarded until the stream ends,
    /// then it emits the single highest-priority error — exactly what the
    /// one-shot `estimate` returns for the same query.
    #[tokio::test]
    async fn estimate_stream_ends_with_highest_priority_error_when_all_fail() {
        fn failing(err: PriceEstimationError) -> Arc<dyn PriceEstimating> {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate()
                .times(1)
                .return_once(move |_| async move { Err(err) }.boxed());
            Arc::new(m)
        }

        let estimator: CompetitionEstimator<Arc<dyn PriceEstimating>> = CompetitionEstimator::new(
            vec![vec![
                (
                    "low".to_owned(),
                    failing(PriceEstimationError::ProtocolInternal(anyhow!("boom"))),
                ),
                (
                    "high".to_owned(),
                    failing(PriceEstimationError::RateLimited),
                ),
            ]],
            PriceRanking::MaxOutAmount,
        );

        let results: Vec<_> = estimator.estimate_stream(make_query()).collect().await;

        assert_eq!(results.len(), 1);
        assert!(matches!(results[0], Err(PriceEstimationError::RateLimited)));
    }

    /// Best-so-far under `QuoteVerificationMode::Prefer`: a quote is forwarded
    /// only when it ranks better than the best already sent. Errors are dropped
    /// mid-stream, and because a verified quote outranks an unverified one
    /// regardless of `out_amount` (same as the one-shot competition), a later
    /// verified quote supersedes an earlier, higher unverified one.
    #[tokio::test]
    async fn estimate_stream_only_forwards_improving_quotes() {
        // Staggered delays make the arrival order deterministic.
        fn quote(delay_ms: u64, out_amount: u64, verified: bool) -> Arc<dyn PriceEstimating> {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(move |_| {
                async move {
                    sleep(Duration::from_millis(delay_ms)).await;
                    Ok(Estimate {
                        out_amount: U256::from(out_amount),
                        gas: 1,
                        verified,
                        ..Default::default()
                    })
                }
                .boxed()
            });
            Arc::new(m)
        }

        fn failing(delay_ms: u64) -> Arc<dyn PriceEstimating> {
            let mut m = MockPriceEstimating::new();
            m.expect_estimate().times(1).returning(move |_| {
                async move {
                    sleep(Duration::from_millis(delay_ms)).await;
                    Err(PriceEstimationError::NoLiquidity)
                }
                .boxed()
            });
            Arc::new(m)
        }

        // Arrival order: fast unverified 100, better unverified 200, an error,
        // then a worse (lower) verified 150.
        let estimator = CompetitionEstimator::new(
            vec![vec![
                ("unverified-fast".to_owned(), quote(0, 100, false)),
                ("unverified-better".to_owned(), quote(10, 200, false)),
                ("err".to_owned(), failing(20)),
                ("verified-worse".to_owned(), quote(30, 150, true)),
            ]],
            PriceRanking::MaxOutAmount,
        )
        .with_verification(QuoteVerificationMode::Prefer);

        let results: Vec<_> = estimator.estimate_stream(make_query()).collect().await;

        assert!(
            results.iter().all(|r| r.is_ok()),
            "no error should be yielded"
        );
        let amounts: Vec<_> = results
            .iter()
            .map(|r| r.as_ref().unwrap().out_amount)
            .collect();
        // 100 (best) -> 200 (improves) -> error (dropped) -> 150 (verified,
        // supersedes).
        assert_eq!(
            amounts,
            vec![U256::from(100u64), U256::from(200u64), U256::from(150u64)]
        );
        assert!(results.last().unwrap().as_ref().unwrap().verified);
    }

    #[test]
    fn custom_solver_errors_have_higher_priority_than_generic_errors() {
        let custom_errors = [
            PriceEstimationError::TradingOutsideAllowedWindow {
                message: "window".to_string(),
            },
            PriceEstimationError::TokenTemporarilySuspended {
                message: "suspended".to_string(),
            },
            PriceEstimationError::InsufficientLiquidity {
                message: "insufficient".to_string(),
            },
            PriceEstimationError::CustomSolverError {
                message: "custom".to_string(),
            },
        ];

        let generic_errors = [
            PriceEstimationError::RateLimited,
            PriceEstimationError::ProtocolInternal(anyhow!("protocol")),
            PriceEstimationError::EstimatorInternal(anyhow!("estimator")),
            PriceEstimationError::UnsupportedToken {
                token: Address::new([0; 20]),
                reason: "unsupported".to_string(),
            },
            PriceEstimationError::NoLiquidity,
            PriceEstimationError::UnsupportedOrderType("buy".to_string()),
        ];

        for custom in &custom_errors {
            for generic in &generic_errors {
                assert_eq!(compare_error(custom, generic), Ordering::Greater);
                assert_eq!(compare_error(generic, custom), Ordering::Less);
            }
        }
    }
}
