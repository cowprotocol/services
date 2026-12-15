use {
    crate::{Event, query::QueryFields},
    schemars::JsonSchema,
    serde::Serialize,
};

/// A simulation of a solver's Solana settlement, with what is needed to replay
/// it. The envelope's `requestId` and `estimator` link a quote's simulation to
/// its [`crate::PriceEstimateEvent`].
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SolanaSimulationEvent {
    pub kind: SimulationKind,
    /// The quoted order. Only for quotes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<QueryFields>,
    /// The driver that answered.
    pub estimator: String,
    /// The solver behind the settlement (base58).
    pub solver: String,
    /// The slot the bundle was simulated at.
    pub slot: u64,
    /// The bundle's transactions in order, base64-encoded in the wire format.
    pub transactions: Vec<String>,
    pub verdict: Verdict,
    /// Why the settlement is not verified. Absent when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The error of the failed transaction, when one failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Compute units the settlement consumed, when the node reports them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compute_units: Option<u64>,
}

impl Event for SolanaSimulationEvent {
    const SUBJECT: &'static str = "solanaSimulation";
}

/// What was simulated.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SimulationKind {
    Quote,
    Bid,
}

/// What the simulation concluded.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    /// The settlement delivers the amounts.
    Verified,
    /// The simulation proves nothing, so the amounts stand unverified.
    Unverified,
    /// The settlement takes from the buffers, so it is dropped.
    Inaccurate,
}

#[cfg(test)]
mod tests {
    use {super::*, crate::query::OrderKind, serde_json::json};

    #[test]
    fn matches_wire_format() {
        let event = SolanaSimulationEvent {
            kind: SimulationKind::Quote,
            query: Some(QueryFields {
                sell_token: "So11111111111111111111111111111111111111112".into(),
                buy_token: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".into(),
                in_amount: "100".into(),
                kind: OrderKind::Sell,
            }),
            estimator: "baseline".into(),
            solver: "11111111111111111111111111111111".into(),
            slot: 7,
            transactions: vec!["AQ==".into()],
            verdict: Verdict::Unverified,
            reason: Some("settlement fails".into()),
            error: Some("InstructionError(0, Custom(1))".into()),
            compute_units: Some(5000),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "kind": "quote",
                "query": {
                    "sellToken": "So11111111111111111111111111111111111111112",
                    "buyToken": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                    "inAmount": "100",
                    "kind": "sell",
                },
                "estimator": "baseline",
                "solver": "11111111111111111111111111111111",
                "slot": 7,
                "transactions": ["AQ=="],
                "verdict": "unverified",
                "reason": "settlement fails",
                "error": "InstructionError(0, Custom(1))",
                "computeUnits": 5000,
            }),
        );
    }
}
