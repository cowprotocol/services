use {
    crate::{
        domain::{competition, competition::order},
        infra::Solver,
    },
    eth_domain_types as eth,
    serde::Serialize,
    serde_with::serde_as,
    std::collections::HashMap,
};

impl SolveResponse {
    pub fn new(solved: Vec<competition::Solved>, solver: &Solver) -> Self {
        let solutions = solved
            .into_iter()
            .map(|solved| Solution::new(solved.id.get(), solved, solver))
            .collect();
        Self { solutions }
    }
}

#[serde_as]
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SolveResponse {
    solutions: Vec<Solution>,
}

impl Solution {
    pub fn new(solution_id: u64, solved: competition::Solved, solver: &Solver) -> Self {
        Self {
            solution_id,
            score: solved.score.0,
            submission_address: solver.address(),
            orders: solved
                .trades
                .into_iter()
                .map(|(order_id, amounts)| {
                    (
                        order_id.into(),
                        TradedOrder {
                            side: match amounts.side {
                                order::Side::Buy => Side::Buy,
                                order::Side::Sell => Side::Sell,
                            },
                            sell_token: amounts.sell.token.into(),
                            limit_sell: amounts.sell.amount.into(),
                            buy_token: amounts.buy.token.into(),
                            limit_buy: amounts.buy.amount.into(),
                            executed_sell: amounts.executed_sell.into(),
                            executed_buy: amounts.executed_buy.into(),
                        },
                    )
                })
                .collect(),
            clearing_prices: solved
                .prices
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            buffer_manager_solution: solved.buffer_manager_solution,
            buffer_manager_fees: solved.buffer_manager_fees.map(|fees| {
                fees.into_iter()
                    .map(|(token, amount)| BufferManagerFee { token, amount })
                    .collect()
            }),
        }
    }
}

type OrderId = [u8; order::UID_LEN];

#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Solution {
    /// Unique ID of the solution (per driver competition), used to identify it
    /// in subsequent requests (reveal, settle).
    solution_id: u64,
    submission_address: eth::Address,
    #[serde_as(as = "serde_ext::U256")]
    score: eth::U256,
    #[serde_as(as = "HashMap<serde_ext::Hex, _>")]
    orders: HashMap<OrderId, TradedOrder>,
    /// Deprecated: kept only for backward compatibility with autopilots
    /// running the previous code during a rolling deploy. Will be removed in
    /// a follow-up once the new autopilot is fully rolled out.
    #[serde_as(as = "HashMap<_, serde_ext::U256>")]
    clearing_prices: HashMap<eth::Address, eth::U256>,
    /// With the `BufferManagerWrapper`, `abi.encode(tokens, clearingPrices,
    /// trades)` of the settlement: what the autopilot checks and signs.
    #[serde(skip_serializing_if = "Option::is_none")]
    buffer_manager_solution: Option<alloy::primitives::Bytes>,
    /// With the `BufferManagerWrapper`, the protocol fees the settlement
    /// leaves in the settlement contract, one per token. The autopilot signs
    /// transfers of them to its fee recipient.
    #[serde(skip_serializing_if = "Option::is_none")]
    buffer_manager_fees: Option<Vec<BufferManagerFee>>,
}

#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BufferManagerFee {
    token: eth::Address,
    #[serde_as(as = "serde_ext::U256")]
    amount: eth::U256,
}

#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TradedOrder {
    pub side: Side,
    pub sell_token: eth::Address,
    pub buy_token: eth::Address,
    #[serde_as(as = "serde_ext::U256")]
    /// Sell limit order amount.
    pub limit_sell: eth::U256,
    #[serde_as(as = "serde_ext::U256")]
    /// Buy limit order amount.
    pub limit_buy: eth::U256,
    /// The effective amount that left the user's wallet including all fees.
    #[serde_as(as = "serde_ext::U256")]
    pub executed_sell: eth::U256,
    /// The effective amount the user received after all fees.
    #[serde_as(as = "serde_ext::U256")]
    pub executed_buy: eth::U256,
}

#[serde_as]
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Buy,
    Sell,
}
