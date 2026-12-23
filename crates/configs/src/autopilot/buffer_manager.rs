use {
    crate::autopilot::solver::{Arn, deserialize_arn},
    alloy_primitives::Address,
    serde::Deserialize,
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
    /// Where the wrapper sends the protocol fees each settlement leaves in
    /// the settlement contract.
    pub fee_recipient: Address,
}
