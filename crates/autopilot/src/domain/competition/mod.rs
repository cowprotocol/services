use {
    super::auction::order,
    crate::domain,
    alloy::primitives::Address,
    derive_more::Display,
    eth_domain_types as eth,
    num::Saturating,
    std::collections::HashMap,
};

mod bid;
pub mod winner_selection;

pub use bid::{Bid, RankType, Ranked, Scored, Unscored};

type SolutionId = u64;

#[derive(Debug, Clone)]
pub struct Solution {
    /// A solution ID provided by the solver.
    id: SolutionId,
    solver: Address,
    orders: HashMap<domain::OrderUid, TradedOrder>,
    /// With the `BufferManagerWrapper`, what the driver sent to sign.
    buffer_manager: Option<BufferManagerBid>,
}

/// What a driver sends with its bid for the autopilot to sign, when
/// settlements go through the `BufferManagerWrapper`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BufferManagerBid {
    /// The settlement's tokens, clearing prices and trades, as the driver
    /// encodes them: `abi.encode(tokens, clearingPrices, trades)`.
    pub solution: alloy::primitives::Bytes,
    /// The protocol fees the settlement leaves in the settlement contract, as
    /// (token, amount), which the autopilot signs transfers of.
    pub fees: Vec<(Address, alloy::primitives::U256)>,
}

impl Solution {
    pub fn new(
        id: SolutionId,
        solver: Address,
        orders: HashMap<domain::OrderUid, TradedOrder>,
        buffer_manager: Option<BufferManagerBid>,
    ) -> Self {
        Self {
            id,
            solver,
            orders,
            buffer_manager,
        }
    }
}

impl Solution {
    pub fn id(&self) -> SolutionId {
        self.id
    }

    pub fn solver(&self) -> Address {
        self.solver
    }

    pub fn order_ids(&self) -> impl Iterator<Item = &domain::OrderUid> + std::fmt::Debug {
        self.orders.keys()
    }

    pub fn orders(&self) -> &HashMap<domain::OrderUid, TradedOrder> {
        &self.orders
    }

    /// What the driver sent to sign for the `BufferManagerWrapper`.
    pub fn buffer_manager(&self) -> Option<&BufferManagerBid> {
        self.buffer_manager.as_ref()
    }
}

#[derive(Debug, Copy, Clone)]
pub struct TradedOrder {
    pub side: order::Side,
    /// The sell token and limit sell amount of sell token.
    pub sell: eth::Asset,
    /// The buy token and limit buy amount of buy token.
    pub buy: eth::Asset,
    /// The effective amount that left the user's wallet including all fees.
    pub executed_sell: eth::TokenAmount,
    /// The effective amount the user received after all fees.
    pub executed_buy: eth::TokenAmount,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    PartialOrd,
    Display,
    Default,
    derive_more::Add,
    derive_more::Sub,
    Eq,
    Ord,
)]
pub struct Score(eth::Ether);

impl Score {
    pub fn get(&self) -> &eth::Ether {
        &self.0
    }

    pub fn saturating_add_assign(&mut self, other: Self) {
        self.0 = self.0.saturating_add(other.0);
    }
}

impl num::Saturating for Score {
    fn saturating_add(self, v: Self) -> Self {
        Self(self.0.saturating_add(v.0))
    }

    fn saturating_sub(self, v: Self) -> Self {
        Self(self.0.saturating_sub(v.0))
    }
}

impl num::CheckedSub for Score {
    fn checked_sub(&self, v: &Self) -> Option<Self> {
        self.0.checked_sub(&v.0).map(Score)
    }
}
