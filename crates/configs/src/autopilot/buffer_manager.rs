use {
    crate::autopilot::solver::{Arn, deserialize_arn},
    alloy_primitives::{Address, U256},
    serde::Deserialize,
    std::collections::BTreeMap,
};

/// Settling every auction through the `BufferManagerWrapper`.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BufferManagerConfig {
    /// The wrapper's address.
    pub wrapper: Address,
    /// The AWS KMS key that signs settlement authorizations. Its address
    /// must be the wrapper's `autopilotSigner`.
    #[serde(deserialize_with = "deserialize_arn")]
    pub signer: Arn,
    /// The settlement contract's balance, in atoms, above which a settlement
    /// that raises it sweeps a share of a token to the bank. Signed for each
    /// settled token listed here; other tokens are never swept.
    #[serde(default)]
    pub sweep_thresholds: BTreeMap<Address, U256>,
}
