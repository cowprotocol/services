use {
    alloy::primitives::Address,
    app_data::AppDataHash,
    eth_domain_types::Receiver,
    model::{
        interaction::InteractionData,
        order::{
            BuyTokenDestination,
            OrderKind,
            OrderUid,
            SellTokenSource,
            serialize_legacy_order_class,
        },
        signature::Signature,
    },
    number::serialization::HexOrDecimalU256,
    serde::{Deserialize, Serialize},
    serde_with::serde_as,
};

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub uid: OrderUid,
    pub sell_token: Address,
    pub buy_token: Address,
    #[serde_as(as = "HexOrDecimalU256")]
    pub sell_amount: alloy::primitives::U256,
    #[serde_as(as = "HexOrDecimalU256")]
    pub buy_amount: alloy::primitives::U256,
    pub protocol_fees: Vec<FeePolicy>,
    pub created: u32,
    pub valid_to: u32,
    pub kind: OrderKind,
    pub receiver: Receiver,
    pub owner: Address,
    pub partially_fillable: bool,
    #[serde_as(as = "HexOrDecimalU256")]
    pub executed: alloy::primitives::U256,
    pub pre_interactions: Vec<InteractionData>,
    pub post_interactions: Vec<InteractionData>,
    pub sell_token_balance: SellTokenSource,
    pub buy_token_balance: BuyTokenDestination,
    /// Deprecated: always `"limit"`, kept so the JSON shape stays stable.
    #[serde(skip_deserializing, serialize_with = "serialize_legacy_order_class")]
    pub class: (),
    pub app_data: AppDataHash,
    #[serde(flatten)]
    pub signature: Signature,
    pub quote: Option<Quote>,
    #[serde_as(as = "Option<HexOrDecimalU256>")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub penalty_cap_native: Option<alloy::primitives::U256>,
}

/// Who benefits from a protocol fee. Missing means `protocol`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeeOrigin {
    #[default]
    Protocol,
    Partner,
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    #[serde_as(as = "HexOrDecimalU256")]
    pub sell_amount: alloy::primitives::U256,
    #[serde_as(as = "HexOrDecimalU256")]
    pub buy_amount: alloy::primitives::U256,
    #[serde_as(as = "HexOrDecimalU256")]
    pub fee: alloy::primitives::U256,
    pub solver: Address,
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeePolicy {
    #[serde(rename_all = "camelCase")]
    Surplus {
        factor: f64,
        max_volume_factor: f64,
        #[serde(default)]
        origin: FeeOrigin,
    },
    #[serde(rename_all = "camelCase")]
    Volume {
        factor: f64,
        #[serde(default)]
        origin: FeeOrigin,
    },
    #[serde(rename_all = "camelCase")]
    PriceImprovement {
        factor: f64,
        max_volume_factor: f64,
        quote: Quote,
        #[serde(default)]
        origin: FeeOrigin,
    },
}

#[serde_as]
#[derive(Serialize, PartialEq, Debug, Clone)]
#[cfg_attr(any(test, feature = "e2e"), derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct ExecutedAmounts {
    #[serde_as(as = "HexOrDecimalU256")]
    pub sell: alloy::primitives::U256,
    #[serde_as(as = "HexOrDecimalU256")]
    pub buy: alloy::primitives::U256,
}

/// Indicates that a solver has provided a solution, with `executed_amounts`
/// determining whether the solution was provided for the desired order.
#[derive(Serialize, PartialEq, Debug, Clone)]
#[cfg_attr(any(test, feature = "e2e"), derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
pub struct SolutionInclusion {
    /// The name or identifier of the solver.
    pub solver: Address,
    /// The executed amounts for the order as proposed by the solver, included
    /// if the solution was for the desired order, or omitted otherwise.
    pub executed_amounts: Option<ExecutedAmounts>,
}

#[derive(Serialize, PartialEq, Debug, Clone)]
#[cfg_attr(any(test, feature = "e2e"), derive(serde::Deserialize))]
#[serde(tag = "type", rename_all = "camelCase", content = "value")]
pub enum Status {
    /// Order is part of the orderbook but not actively being worked on. This
    /// can for example happen if the necessary balances are missing or if
    /// the order's signature check fails.
    Open,
    /// Order awaits being put into the current auction.
    Scheduled,
    /// Order is part of the current and solvers are computing solutions for it.
    Active,
    /// Some solvers proposed solutions for the orders but did not win the
    /// competition.
    Solved(Vec<SolutionInclusion>),
    /// The order was contained in the winning solution which the solver
    /// currently tries to submit onchain.
    Executing(Vec<SolutionInclusion>),
    /// The order was successfully executed onchain.
    Traded(Vec<SolutionInclusion>),
    /// The user cancelled the order. It will no longer show up in any auctions.
    Cancelled,
}
