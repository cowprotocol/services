use {
    crate::canonical_batch::CanonicalBatchInterval,
    serde::{Deserialize, Serialize},
    std::time::Duration,
};

/// Policy controlling whether orders with identical buy and sell tokens are
/// accepted.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SameTokensPolicy {
    /// Reject orders where buy token equals sell token.
    #[default]
    Disallow,
    /// Allow sell orders where buy token equals sell token.
    AllowSell,
    /// Allow both sell and buy orders where buy token equals sell token.
    Allow,
}

const fn default_min_order_validity_period() -> Duration {
    Duration::from_secs(60) // 1m
}

const fn default_max_order_validity_period() -> Duration {
    Duration::from_secs(31_536_000) // 1y
}

const fn default_canonical_batch_valid_to_margin() -> Duration {
    Duration::from_secs(30)
}

const fn default_max_limit_orders_per_user() -> u64 {
    10
}

const fn default_max_gas_per_order() -> u64 {
    8_000_000
}

/// Rules governing order validity periods, gas limits, and token policies.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct OrderValidationConfig {
    /// The minimum amount of time an order has to be valid for.
    #[serde(
        with = "humantime_serde",
        default = "default_min_order_validity_period"
    )]
    pub min_order_validity_period: Duration,

    /// The maximum amount of time an order can be valid for. Does not apply
    /// to presign orders.
    #[serde(
        with = "humantime_serde",
        default = "default_max_order_validity_period"
    )]
    pub max_order_validity_period: Duration,

    /// The maximum number of limit orders a user can have open.
    #[serde(default = "default_max_limit_orders_per_user")]
    pub max_limit_orders_per_user: u64,

    /// Maximum gas value that can be spent per order.
    #[serde(default = "default_max_gas_per_order")]
    pub max_gas_per_order: u64,

    /// Policy for orders where the buy and sell tokens are equal.
    #[serde(default)]
    pub same_tokens_policy: SameTokensPolicy,

    /// Time between two canonical batches. Orders with `enableWaitForCow`
    /// wait for the next canonical batch before they trade. When unset, such
    /// orders are rejected. Must match the autopilot's
    /// `run-loop.canonical-batch-interval`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_batch_interval: Option<CanonicalBatchInterval>,

    /// Extra time added to the `validTo` suggested for wait-for-CoW orders.
    /// The suggestion already covers an order that misses the next canonical
    /// batch and joins the one after it, but only by the minimum validity
    /// period, so any delay in the autopilot picking the order up would let
    /// it expire before it can trade.
    #[serde(
        with = "humantime_serde",
        default = "default_canonical_batch_valid_to_margin"
    )]
    pub canonical_batch_valid_to_margin: Duration,
}

impl Default for OrderValidationConfig {
    fn default() -> Self {
        Self {
            min_order_validity_period: default_min_order_validity_period(),
            max_order_validity_period: default_max_order_validity_period(),
            max_limit_orders_per_user: default_max_limit_orders_per_user(),
            max_gas_per_order: default_max_gas_per_order(),
            same_tokens_policy: Default::default(),
            canonical_batch_interval: None,
            canonical_batch_valid_to_margin: default_canonical_batch_valid_to_margin(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_defaults() {
        let config: OrderValidationConfig = toml::from_str("").unwrap();
        assert_eq!(config.min_order_validity_period, Duration::from_secs(60));
        assert_eq!(
            config.max_order_validity_period,
            Duration::from_secs(31_536_000)
        );
        assert_eq!(config.canonical_batch_interval, None);
        assert_eq!(
            config.canonical_batch_valid_to_margin,
            Duration::from_secs(30)
        );
    }

    #[test]
    fn deserialize_full() {
        let toml = r#"
        min-order-validity-period = "2m"
        max-order-validity-period = "30d"
        max-limit-orders-per-user = 10
        max-gas-per-order = 5000000
        same-tokens-policy = "allow-sell"
        canonical-batch-interval = "5m"
        canonical-batch-valid-to-margin = "45s"
        "#;
        let config: OrderValidationConfig = toml::from_str(toml).unwrap();
        assert_eq!(config.min_order_validity_period, Duration::from_secs(120));
        assert_eq!(
            config.max_order_validity_period,
            Duration::from_secs(2_592_000)
        );
        assert_eq!(config.max_limit_orders_per_user, 10);
        assert_eq!(config.max_gas_per_order, 5_000_000);
        assert_eq!(config.same_tokens_policy, SameTokensPolicy::AllowSell);
        assert_eq!(
            config
                .canonical_batch_interval
                .map(|interval| interval.seconds()),
            Some(300)
        );
        assert_eq!(
            config.canonical_batch_valid_to_margin,
            Duration::from_secs(45)
        );
    }

    #[test]
    fn roundtrip_serialization() {
        let config = OrderValidationConfig {
            min_order_validity_period: Duration::from_secs(120),
            max_order_validity_period: Duration::from_secs(86400),
            max_limit_orders_per_user: 5,
            max_gas_per_order: 5_000_000,
            same_tokens_policy: SameTokensPolicy::AllowSell,
            canonical_batch_interval: Some(Duration::from_secs(300).try_into().unwrap()),
            canonical_batch_valid_to_margin: Duration::from_secs(45),
        };

        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: OrderValidationConfig = toml::from_str(&serialized).unwrap();

        assert_eq!(
            config.min_order_validity_period,
            deserialized.min_order_validity_period
        );
        assert_eq!(
            config.max_order_validity_period,
            deserialized.max_order_validity_period
        );
        assert_eq!(
            config.max_limit_orders_per_user,
            deserialized.max_limit_orders_per_user
        );
        assert_eq!(config.max_gas_per_order, deserialized.max_gas_per_order);
        assert_eq!(config.same_tokens_policy, deserialized.same_tokens_policy);
        assert_eq!(
            config.canonical_batch_interval,
            deserialized.canonical_batch_interval
        );
        assert_eq!(
            config.canonical_batch_valid_to_margin,
            deserialized.canonical_batch_valid_to_margin
        );
    }
}
