use prometheus::HistogramTimer;

/// Metrics for the driver.
#[derive(Debug, Clone, prometheus_metric_storage::MetricStorage)]
pub struct Metrics {
    /// Reasons for dropped solutions.
    #[metric(labels("solver", "reason"))]
    pub dropped_solutions: prometheus::IntCounterVec,
    /// The results of the solving process.
    #[metric(labels("solver", "result"))]
    pub solutions: prometheus::IntCounterVec,
    /// The results of the reveal process.
    #[metric(labels("solver", "result"))]
    pub reveals: prometheus::IntCounterVec,
    /// The results of the settlement process.
    #[metric(labels("solver", "result"))]
    pub settlements: prometheus::IntCounterVec,
    /// The results of the quoting process.
    #[metric(labels("solver", "result"))]
    pub quotes: prometheus::IntCounterVec,
    /// The results of the mempool submission.
    #[metric(labels("mempool", "result"))]
    pub mempool_submission: prometheus::IntCounterVec,
    /// The number of blocks passed between the first time submission was
    /// atempted and the error detection.
    #[metric(labels("mempool", "result"))]
    pub mempool_submission_results_blocks_passed: prometheus::IntCounterVec,
    /// The results of sending a settlement bundle to a single block builder.
    #[metric(labels("builder", "result"))]
    pub builder_submission: prometheus::IntCounterVec,
    /// Time it took a single block builder to answer a settlement bundle.
    #[metric(
        labels("builder"),
        buckets(0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 3.0)
    )]
    pub builder_submission_time: prometheus::HistogramVec,
    /// How many orders detected by specific solver and strategy.
    #[metric(labels("solver"))]
    pub bad_orders_detected: prometheus::IntCounterVec,
    /// Time spent in the auction preprocessing stage.
    #[metric(
        labels("stage"),
        buckets(
            0.01, 0.05, 0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 3.5, 4.0, 5.0
        )
    )]
    pub auction_preprocessing: prometheus::HistogramVec,

    /// Remaining time the solver has to compute a solution.
    #[metric(
        labels("solver", "kind"),
        buckets(
            0.5, 1., 1.5, 2., 2.5, 3., 3.5, 4., 4.5, 5., 5.5, 6., 6.5, 7., 7.5, 8., 8.5, 9., 9.5,
            10, 10.5, 11.
        )
    )]
    pub remaining_solve_time: prometheus::HistogramVec,

    /// How much time it took to receive a response from the solver.
    #[metric(
        labels("solver", "kind"),
        buckets(
            0.5, 1, 1.5, 2, 2.5, 3., 3.5, 4., 4.5, 5., 5.5, 6., 6.5, 7., 7.5, 8., 8.5, 9., 9.5, 10,
            10.5, 11.
        )
    )]
    pub used_solve_time: prometheus::HistogramVec,

    /// Count of solver responses that arrived after the solver deadline.
    #[metric(labels("solver", "kind"))]
    pub solver_deadline_overruns: prometheus::IntCounterVec,

    /// Time spent serializing and streaming the solve request body to each
    /// solver, split by `phase`: `serialization` (isolated CPU cost) and
    /// `total` (serialization plus solver transfer + optional gzip archival).
    #[metric(
        labels("solver", "phase"),
        buckets(0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5)
    )]
    pub solve_request_body_time: prometheus::HistogramVec,

    /// Quote requests currently in the handler. Nothing bounds this, so it is
    /// also the queue depth.
    #[metric(labels("solver"))]
    pub quote_in_flight: prometheus::IntGaugeVec,

    /// Time left against the quote deadline when the request reached the
    /// handler. Callers set different deadlines, so this does not show the
    /// time spent upstream; `quote_pre_solve_time` measures the driver part.
    #[metric(
        labels("solver"),
        buckets(
            0., 0.25, 0.5, 0.75, 1., 1.5, 2., 2.5, 3., 3.5, 4., 4.5, 5., 5.5, 6., 7., 8., 9., 10.,
            11.
        )
    )]
    pub quote_deadline_remaining_on_arrival: prometheus::HistogramVec,

    /// Time a quote spends in the driver before `Solver::solve`: the liquidity
    /// fetch, the auction setup and the risk detector. The solver DTO build is
    /// not included. `result` is `success`, `error` or `cancelled`.
    #[metric(
        labels("solver", "result"),
        buckets(
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 0.75, 1., 1.5, 2., 2.5, 3., 4., 5.
        )
    )]
    pub quote_pre_solve_time: prometheus::HistogramVec,
}

impl Metrics {
    pub fn processing_stage_timer(&self, stage: &str) -> HistogramTimer {
        self.auction_preprocessing
            .with_label_values(&[stage])
            .start_timer()
    }
}

/// Setup the metrics registry.
pub fn init() {
    observe::metrics::setup_registry_reentrant(Some("driver".to_owned()), None);
}

/// Get the metrics instance.
pub fn get() -> &'static Metrics {
    Metrics::instance(observe::metrics::get_storage_registry())
        .expect("unexpected error getting metrics instance")
}
