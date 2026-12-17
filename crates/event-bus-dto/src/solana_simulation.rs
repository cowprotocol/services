use {
    crate::{Event, query::QueryFields},
    schemars::JsonSchema,
    serde::Serialize,
};

/// A simulation of a solver's Solana quote settlement, with what is needed to
/// replay it. The envelope's `requestId` and `estimator` link it to the
/// quote's [`crate::PriceEstimateEvent`].
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SolanaSimulationEvent {
    pub query: QueryFields,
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
    pub reason: Option<Reason>,
    /// The error of the failed transaction in the RPC's JSON, when one failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Compute units the settlement consumed, when the node reports them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compute_units: Option<u64>,
}

impl Event for SolanaSimulationEvent {
    const SUBJECT: &'static str = "solanaSimulation";
}

/// What the simulation concluded.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    /// The settlement delivers the amounts.
    Verified,
    /// The simulation could not confirm the amounts, which stand as the
    /// driver quoted them.
    Unverified,
    /// The buffers pay at least the inaccuracy limit's share of the quote, so
    /// it is dropped.
    Inaccurate,
}

/// Why a settlement is not verified.
#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    /// The leg that creates and funds the quoted order fails.
    CreationFails,
    /// The simulation answered for fewer transactions than the bundle has.
    SimulationStoppedShort,
    /// The settlement fails.
    SettlementFails,
    /// The simulation reported none of the watched accounts.
    NoAccountsReported,
    /// The settlement delivers less than quoted.
    DeliversLessThanQuoted,
    /// The buffers pay for the order.
    BuffersPayForOrder,
}

#[cfg(test)]
mod tests {
    use {super::*, crate::query::OrderKind, serde_json::json};

    #[test]
    fn matches_wire_format() {
        let event = SolanaSimulationEvent {
            query: QueryFields {
                sell_token: "So11111111111111111111111111111111111111112".into(),
                buy_token: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".into(),
                in_amount: "100".into(),
                kind: OrderKind::Sell,
            },
            estimator: "baseline".into(),
            solver: "11111111111111111111111111111111".into(),
            slot: 7,
            transactions: vec!["AQ==".into()],
            verdict: Verdict::Unverified,
            reason: Some(Reason::SettlementFails),
            error: Some(r#"{"InstructionError":[0,{"Custom":1}]}"#.into()),
            compute_units: Some(5000),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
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
                "reason": "settlementFails",
                "error": r#"{"InstructionError":[0,{"Custom":1}]}"#,
                "computeUnits": 5000,
            }),
        );
    }
}
