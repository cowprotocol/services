use {
    alloy_primitives::Address,
    serde::{Deserialize, Serialize},
};

/// The `[fee-engine]` tables as raw TOML. A host loads them with
/// `fee_engine::load_rules_toml`, which names a malformed rule by its number;
/// a typed section would fail the whole config parse, whose error is hidden.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct FeeEngineConfig {
    /// The token whose native price is the price of USD (e.g. USDC), for
    /// `order.volume`.
    pub usd_reference_token: Address,
    pub lists: Option<toml::Value>,
    #[serde(rename = "rule")]
    pub rules: Option<toml::Value>,
    pub partner_fees: Option<toml::Value>,
}

#[cfg(any(test, feature = "test-util"))]
impl crate::test_util::TestDefault for FeeEngineConfig {
    /// No rules and the zero address as the USD reference token. The e2e
    /// setup puts the WETH of the test chain in place of the zero address.
    fn test_default() -> Self {
        Self {
            usd_reference_token: Address::ZERO,
            lists: None,
            rules: None,
            partner_fees: None,
        }
    }
}
