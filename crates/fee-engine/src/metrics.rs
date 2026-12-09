//! The metrics of the engine: the rules an evaluation skipped and the time an
//! evaluation took.

use {
    crate::{Evaluation, RuleSet},
    std::time::Duration,
};

#[derive(prometheus_metric_storage::MetricStorage)]
#[metric(subsystem = "fee_engine")]
struct Metrics {
    /// Time the fee engine took to evaluate the rules on one order.
    #[metric(buckets(
        0.0000005, 0.000001, 0.000002, 0.000005, 0.00001, 0.00002, 0.00005, 0.0001, 0.001
    ))]
    evaluation_time: prometheus::Histogram,

    /// Rules that failed on an order and were skipped, by rule name.
    #[metric(labels("rule"))]
    skipped_rules: prometheus::IntCounterVec,
}

impl Metrics {
    fn get() -> &'static Self {
        Self::instance(observe::metrics::get_storage_registry())
            .expect("unexpected error getting metrics instance")
    }
}

/// Records the time the evaluation of the rules on one order took.
pub(crate) fn observe_evaluation_time(elapsed: Duration) {
    Metrics::get()
        .evaluation_time
        .observe(elapsed.as_secs_f64());
}

impl RuleSet {
    /// Publishes the skip counter of every rule at zero, so that the first
    /// skip of a rule shows as an increase.
    pub fn reset_skipped_rule_counters(&self) {
        for rule in self.rules() {
            Metrics::get()
                .skipped_rules
                .with_label_values(&[rule.name()])
                .reset();
        }
    }
}

impl Evaluation<'_> {
    /// Counts the rules the evaluation skipped, by rule. The caller logs
    /// them, because only the caller knows how to group them.
    pub fn count_skipped(&self) {
        for skipped in &self.skipped {
            Metrics::get()
                .skipped_rules
                .with_label_values(&[skipped.rule.name()])
                .inc();
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{RuleDefinition, RuleSetDefinition},
        prometheus::core::Collector,
    };

    #[test]
    fn a_rule_that_was_never_skipped_has_a_counter_at_zero() {
        let name = "metrics_test_never_skipped";
        let rules = RuleSet::new(RuleSetDefinition {
            rules: vec![RuleDefinition {
                name: name.to_owned(),
                when: "true".to_owned(),
                fee: "volume(1)".to_owned(),
                specific_to: Vec::new(),
            }],
            ..Default::default()
        })
        .unwrap();
        // The counter of a rule, if it is published.
        let published = || {
            let families = Metrics::get().skipped_rules.collect();
            let metrics = families.iter().flat_map(|family| family.get_metric());
            metrics
                .filter(|metric| metric.get_label().iter().any(|l| l.value() == name))
                .map(|metric| metric.get_counter().value())
                .next()
        };
        assert_eq!(published(), None);
        rules.reset_skipped_rule_counters();
        assert_eq!(published(), Some(0.));
    }

    #[test]
    fn times_every_evaluation() {
        let samples = || Metrics::get().evaluation_time.get_sample_count();
        let before = samples();
        observe_evaluation_time(Duration::from_micros(3));
        observe_evaluation_time(Duration::ZERO);
        assert_eq!(samples(), before + 2);
    }
}
