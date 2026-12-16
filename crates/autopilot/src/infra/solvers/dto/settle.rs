use {serde::Serialize, serde_with::serde_as};

#[serde_as]
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// Unique ID of the solution (per driver competition), to settle.
    pub solution_id: u64,
    /// The last block number in which the solution TX can be included
    pub submission_deadline_latest_block: u64,
    /// Auction ID in which the specified solution ID is competing.
    #[serde_as(as = "serde_with::DisplayFromStr")]
    pub auction_id: i64,
    /// The signed wrapper data the driver settles with through the
    /// `BufferManagerWrapper`: `abi.encode(authorization, signature)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buffer_manager_authorization: Option<alloy::primitives::Bytes>,
}
