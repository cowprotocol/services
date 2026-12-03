use {
    crate::domain::competition::{
        self,
        order::{self, FeePolicy, SellAmount, Side, TargetAmount, Uid},
        solution::error::{self, Math},
    },
    eth_domain_types::{self as eth, Asset},
    number::u256_ext::U256Ext,
};

/// A trade which executes an order as part of this solution.
#[derive(Debug, Clone)]
pub enum Trade {
    Fulfillment(Fulfillment),
    Jit(Jit),
}

impl Trade {
    pub fn uid(&self) -> Uid {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.order().uid,
            Trade::Jit(jit) => jit.order().uid,
        }
    }

    pub fn side(&self) -> Side {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.order().side,
            Trade::Jit(jit) => jit.order().side,
        }
    }

    pub fn protocol_fees(&self) -> Vec<FeePolicy> {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment
                .order()
                .protocol_fees
                .iter()
                .map(|fee| fee.policy.clone())
                .collect(),
            Trade::Jit(_) => vec![],
        }
    }

    pub fn executed(&self) -> TargetAmount {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.executed(),
            Trade::Jit(jit) => jit.executed(),
        }
    }

    pub fn network_fee(&self) -> SellAmount {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.network_fee(),
            Trade::Jit(jit) => jit.fee,
        }
    }

    pub fn buy(&self) -> Asset {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.order().buy,
            Trade::Jit(jit) => jit.order().buy,
        }
    }

    pub fn sell(&self) -> Asset {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.order().sell,
            Trade::Jit(jit) => jit.order().sell,
        }
    }

    /// The effective amount that left the user's wallet including all fees.
    pub(crate) fn sell_amount(
        &self,
        prices: &ClearingPrices,
    ) -> Result<eth::TokenAmount, error::Math> {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.sell_amount(prices),
            Trade::Jit(jit) => jit.sell_amount(prices),
        }
    }

    /// The effective amount the user received after all fees.
    ///
    /// Settlement contract uses `ceil` division for buy amount calculation.
    pub(crate) fn buy_amount(
        &self,
        prices: &ClearingPrices,
    ) -> Result<eth::TokenAmount, error::Math> {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.buy_amount(prices),
            Trade::Jit(jit) => jit.buy_amount(prices),
        }
    }

    pub fn custom_prices(
        &self,
        prices: &ClearingPrices,
    ) -> Result<CustomClearingPrices, error::Math> {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.custom_prices(prices),
            Trade::Jit(jit) => jit.custom_prices(prices),
        }
    }

    pub fn receiver(&self) -> eth::Address {
        match self {
            Trade::Fulfillment(fulfillment) => fulfillment.order().receiver(),
            Trade::Jit(jit) => jit.order().receiver.resolve(jit.order().signature.signer),
        }
    }
}

/// A trade which fulfills an order from the auction.
#[derive(Debug, Clone)]
pub struct Fulfillment {
    order: competition::Order,
    /// The amount executed by this fulfillment. See [`order::Partial`]. If the
    /// order is not partial, the executed amount must equal the amount from the
    /// order.
    executed: order::TargetAmount,
    /// The network fee the solver charges the user for executing the order,
    /// in sell token. Taken from the solver's response and never changed.
    network_fee: order::SellAmount,
    /// The protocol fees taken from the user, in the surplus token: the buy
    /// token of a sell order, the sell token of a buy order. Kept apart from
    /// `network_fee` because a sell token amount would round a sell order's
    /// protocol fees to whole sell token atoms, see the rounding notes in
    /// [`super::fee`].
    protocol_fee: eth::SurplusTokenAmount,
}

impl Fulfillment {
    pub fn new(
        order: competition::Order,
        executed: order::TargetAmount,
        network_fee: order::SellAmount,
    ) -> Result<Self, error::Trade> {
        // If the order is partial, the total executed amount can be smaller
        // than the target amount. Otherwise, the executed amount must
        // be equal to the target amount.
        let valid_execution = {
            let fee = match order.side {
                order::Side::Buy => order::TargetAmount::default(),
                order::Side::Sell => order::TargetAmount(network_fee.0),
            };

            let executed_with_fee = order::TargetAmount(
                executed
                    .0
                    .checked_add(fee.0)
                    .ok_or(error::Trade::InvalidExecutedAmount)?,
            );
            match order.partial {
                order::Partial::Yes { available } => executed_with_fee <= available,
                order::Partial::No => executed_with_fee == order.target(),
            }
        };

        if valid_execution {
            Ok(Self {
                order,
                executed,
                network_fee,
                protocol_fee: Default::default(),
            })
        } else {
            Err(error::Trade::InvalidExecutedAmount)
        }
    }

    pub fn order(&self) -> &competition::Order {
        &self.order
    }

    pub fn executed(&self) -> order::TargetAmount {
        self.executed
    }

    /// The network fee the solver charges, in sell token. Protocol fees are
    /// kept apart in the `protocol_fee` field.
    pub fn network_fee(&self) -> order::SellAmount {
        self.network_fee
    }

    /// The protocol fees taken from the user.
    #[cfg(test)]
    pub(super) fn protocol_fee(&self) -> eth::SurplusTokenAmount {
        self.protocol_fee
    }

    /// The fulfillment with `amount` added to the protocol fees it already
    /// pays.
    pub(super) fn with_additional_protocol_fee(
        self,
        amount: eth::SurplusTokenAmount,
    ) -> Result<Self, error::Math> {
        Ok(Self {
            protocol_fee: eth::SurplusTokenAmount(
                self.protocol_fee
                    .0
                    .checked_add(amount.0)
                    .ok_or(Math::Overflow)?,
            ),
            ..self
        })
    }

    /// The effective amount that left the user's wallet including all fees.
    pub fn sell_amount(&self, prices: &ClearingPrices) -> Result<eth::TokenAmount, error::Math> {
        let (before_fee, protocol_fee) = match self.order.side {
            order::Side::Sell => (self.executed.0, eth::U256::ZERO),
            order::Side::Buy => (
                self.executed
                    .0
                    .checked_mul(prices.buy)
                    .ok_or(Math::Overflow)?
                    .checked_div(prices.sell)
                    .ok_or(Math::DivisionByZero)?,
                self.protocol_fee.0,
            ),
        };

        Ok(eth::TokenAmount(
            before_fee
                .checked_add(self.network_fee().0)
                .ok_or(Math::Overflow)?
                .checked_add(protocol_fee)
                .ok_or(Math::Overflow)?,
        ))
    }

    /// The effective amount the user received after all fees.
    ///
    /// Settlement contract uses `ceil` division for buy amount calculation.
    pub fn buy_amount(&self, prices: &ClearingPrices) -> Result<eth::TokenAmount, error::Math> {
        let amount = match self.order.side {
            order::Side::Buy => self.executed.0,
            order::Side::Sell => self
                .executed
                .0
                .checked_mul(prices.sell)
                .ok_or(Math::Overflow)?
                .checked_ceil_div(&prices.buy)
                .ok_or(Math::DivisionByZero)?
                .checked_sub(self.protocol_fee.0)
                .ok_or(Math::Negative)?,
        };
        Ok(eth::TokenAmount(amount))
    }

    /// Computes custom clearing prices for this trade.
    ///
    /// Note: This function relies on `sell_amount()` and `buy_amount()` to
    /// correctly incorporate all adjustments (fees). No additional
    /// modifications are applied here.
    pub fn custom_prices(
        &self,
        prices: &ClearingPrices,
    ) -> Result<CustomClearingPrices, error::Math> {
        Ok(CustomClearingPrices {
            sell: self.buy_amount(prices)?.into(),
            buy: self.sell_amount(prices)?.into(),
        })
    }
}

/// Uniform clearing prices at which the trade was executed.
#[derive(Debug, Clone, Copy)]
pub struct ClearingPrices {
    pub sell: eth::U256,
    pub buy: eth::U256,
}

/// Custom clearing prices at which the trade was executed.
///
/// These prices differ from uniform clearing prices, in that they are adjusted
/// to account for all fees (gas cost and protocol fees).
///
/// These prices determine the actual traded amounts from the user perspective.
#[derive(Debug, Clone)]
pub struct CustomClearingPrices {
    pub sell: eth::U256,
    pub buy: eth::U256,
}

/// A trade which adds a JIT order. See [`order::Jit`].
#[derive(Debug, Clone)]
pub struct Jit {
    order: order::Jit,
    /// The amount executed by this JIT trade. See
    /// [`order::Jit::partially_fillable`]. If the order is not
    /// partially fillable, the executed amount must equal the amount from the
    /// order.
    executed: order::TargetAmount,
    fee: order::SellAmount,
}

impl Jit {
    pub fn new(
        order: order::Jit,
        executed: order::TargetAmount,
        fee: order::SellAmount,
    ) -> Result<Self, error::Trade> {
        // If the order is partial, the total executed amount can be smaller
        // than the target amount. Otherwise, the executed amount must
        // be equal to the target amount.
        let fee_target_amount = match order.side {
            order::Side::Buy => order::TargetAmount::default(),
            order::Side::Sell => fee.0.into(),
        };

        let executed_with_fee = order::TargetAmount(
            executed
                .0
                .checked_add(fee_target_amount.into())
                .ok_or(error::Trade::InvalidExecutedAmount)?,
        );

        // If the order is partially fillable, the executed amount can be
        // smaller than the target amount. Otherwise, the executed
        // amount must be equal to the target amount.
        let is_valid = match order.partially_fillable() {
            order::Partial::Yes { available } => executed_with_fee <= available,
            order::Partial::No => executed_with_fee == order.target(),
        };

        if is_valid {
            Ok(Self {
                order,
                executed,
                fee,
            })
        } else {
            Err(error::Trade::InvalidExecutedAmount)
        }
    }

    pub fn order(&self) -> &order::Jit {
        &self.order
    }

    pub fn executed(&self) -> order::TargetAmount {
        self.executed
    }

    pub fn executed_buy(&self) -> Result<eth::TokenAmount, Math> {
        Ok(match self.order().side {
            Side::Buy => self.executed().into(),
            Side::Sell => (self
                .executed()
                .0
                .checked_add(self.fee().0)
                .ok_or(Math::Overflow)?)
            .checked_mul(self.order.buy.amount.0)
            .ok_or(Math::Overflow)?
            .checked_ceil_div(&self.order.sell.amount.0)
            .ok_or(Math::DivisionByZero)?
            .into(),
        })
    }

    pub fn executed_sell(&self) -> Result<eth::TokenAmount, Math> {
        Ok(match self.order().side {
            Side::Buy => self
                .executed()
                .0
                .checked_mul(self.order.sell.amount.0)
                .ok_or(Math::Overflow)?
                .checked_div(self.order.buy.amount.0)
                .ok_or(Math::DivisionByZero)?
                .into(),
            Side::Sell => self
                .executed()
                .0
                .checked_add(self.fee().0)
                .ok_or(Math::Overflow)?
                .into(),
        })
    }

    pub fn fee(&self) -> order::SellAmount {
        self.fee
    }

    /// The effective amount that left the user's wallet including all fees.
    pub fn sell_amount(&self, prices: &ClearingPrices) -> Result<eth::TokenAmount, Math> {
        let before_fee = match self.order.side {
            Side::Sell => self.executed.0,
            Side::Buy => self
                .executed
                .0
                .checked_mul(prices.buy)
                .ok_or(Math::Overflow)?
                .checked_div(prices.sell)
                .ok_or(Math::DivisionByZero)?,
        };
        Ok(eth::TokenAmount(
            before_fee.checked_add(self.fee.0).ok_or(Math::Overflow)?,
        ))
    }

    /// The effective amount the user received after all fees.
    pub fn buy_amount(&self, prices: &ClearingPrices) -> Result<eth::TokenAmount, Math> {
        let amount = match self.order.side {
            Side::Buy => self.executed.0,
            Side::Sell => self
                .executed
                .0
                .checked_mul(prices.sell)
                .ok_or(Math::Overflow)?
                .checked_ceil_div(&prices.buy)
                .ok_or(Math::DivisionByZero)?,
        };
        Ok(eth::TokenAmount(amount))
    }

    pub fn custom_prices(
        &self,
        prices: &ClearingPrices,
    ) -> Result<CustomClearingPrices, error::Math> {
        Ok(CustomClearingPrices {
            sell: self.buy_amount(prices)?.into(),
            buy: self.sell_amount(prices)?.into(),
        })
    }
}

/// The amounts executed by a trade.
#[derive(Debug, Clone, Copy)]
pub struct Execution {
    /// The total amount being sold.
    pub sell: eth::Asset,
    /// The total amount being bought.
    pub buy: eth::Asset,
}
