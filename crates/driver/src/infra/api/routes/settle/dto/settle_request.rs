use {serde::Deserialize, serde_with::serde_as};

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettleRequest {
    /// Unique ID of the solution (per driver competition), to settle.
    pub solution_id: u64,
    /// The last block number in which the solution TX can be included
    pub submission_deadline_latest_block: u64,
    /// Auction ID in which this solution is competing.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub auction_id: i64,
    /// The autopilot-signed wrapper data for the `BufferManagerWrapper`:
    /// `abi.encode(authorization, signature)`. Required when the driver
    /// wraps settlements in it.
    #[serde(default)]
    pub buffer_manager_authorization: Option<alloy::primitives::Bytes>,
}
