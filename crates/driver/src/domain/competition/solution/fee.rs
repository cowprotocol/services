//! Applies the protocol fee to the solution received from the solver.
//!
//! Solvers respond differently for the sell and buy orders.
//!
//! EXAMPLES:
//!
//! SELL ORDER
//! Selling 1 WETH for at least `x` amount of USDC. Solvers respond with
//! Fee = 0.05 WETH (always expressed in sell token)
//! Executed = 0.95 WETH (always expressed in target token)
//!
//! This response is adjusted by the protocol fee of 0.1 WETH:
//! Fee = 0.05 WETH + 0.1 WETH = 0.15 WETH
//! Executed = 0.95 WETH - 0.1 WETH = 0.85 WETH
//!
//! BUY ORDER
//! Buying 1 WETH for at most `x` amount of USDC. Solvers respond with
//! Fee = 10 USDC (always expressed in sell token)
//! Executed = 1 WETH (always expressed in target token)
//!
//! This response is adjusted by the protocol fee of 5 USDC:
//! Fee = 10 USDC + 5 USDC = 15 USDC
//! Executed = 1 WETH

use {
    super::{
        error::Math,
        trade::{ClearingPrices, Fulfillment},
    },
    crate::domain::competition::{
        order::{self, FeePolicy, Side},
        solution::error::Trade,
    },
    eth_domain_types as eth,
    number::u256_ext::U256Ext,
};

impl Fulfillment {
    /// Applies the protocol fees to the existing fulfillment creating a new
    /// one.
    pub fn with_protocol_fees(&self, prices: ClearingPrices) -> Result<Self, Error> {
        let mut current_fulfillment = self.clone();
        for protocol_fee in &self.order().protocol_fees {
            current_fulfillment = current_fulfillment.with_protocol_fee(prices, protocol_fee)?;
        }
        Ok(current_fulfillment)
    }

    /// Applies the protocol fee to the existing fulfillment creating a new one.
    fn with_protocol_fee(
        &self,
        prices: ClearingPrices,
        protocol_fee: &FeePolicy,
    ) -> Result<Self, Error> {
        let fill = self.fill_at(&prices)?;
        let policy = protocol_fees::FeePolicy::from(protocol_fee);
        let shares = match (
            protocol_fees::fee_shares_before_settlement(&fill, &policy),
            policy,
        ) {
            (Ok(shares), _) => shares,
            // A fill under its limit price has no surplus. The settlement
            // simulation rejects such fills.
            (
                Err(chain_types::MathError::Negative),
                protocol_fees::FeePolicy::Surplus {
                    max_volume_factor, ..
                },
            ) => protocol_fees::FeeShares {
                surplus: Some(eth::U256::ZERO),
                volume: protocol_fees::volume_share_before_settlement(&fill, max_volume_factor)
                    .map_err(Math::from)?,
            },
            (Err(err), _) => return Err(Math::from(err).into()),
        };
        let protocol_fee = eth::TokenAmount(shares.fee());
        match shares.surplus {
            Some(fee_from_surplus) => tracing::debug!(
                uid = ?self.order().uid,
                fee_from_surplus = ?eth::TokenAmount(fee_from_surplus),
                fee_from_volume = ?eth::TokenAmount(shares.volume),
                ?protocol_fee,
                executed = ?self.executed(),
                fee = ?self.fee(),
                "calculated protocol fee"
            ),
            None => tracing::debug!(
                uid = ?self.order().uid,
                fee_from_volume = ?eth::TokenAmount(shares.volume),
                executed = ?self.executed(),
                fee = ?self.fee(),
                "calculated protocol fee"
            ),
        }
        let protocol_fee = self.fee_in_sell_token(prices, protocol_fee)?;

        // Increase the fee by the protocol fee
        let fee = order::SellAmount(
            self.fee()
                .0
                .checked_add(protocol_fee.0)
                .ok_or(Math::Overflow)?,
        );

        // Reduce the executed amount by the protocol fee. This is because
        // solvers are unaware of the protocol fee that driver
        // introduces and they only account for their own fee.
        let order = self.order().clone();
        let executed = match order.side {
            order::Side::Buy => self.executed(),
            order::Side::Sell => order::TargetAmount(
                self.executed()
                    .0
                    .checked_sub(protocol_fee.0)
                    .ok_or(Math::Overflow)?,
            ),
        };

        Fulfillment::new(order, executed, fee).map_err(Into::into)
    }

    /// The fill as `protocol_fees` sees it: the signed limit and the legs
    /// the fulfillment settles at `prices`, the fee inside the sell leg.
    fn fill_at(&self, prices: &ClearingPrices) -> Result<protocol_fees::Order, Math> {
        let order = self.order();
        Ok(protocol_fees::Order {
            uid: chain_types::evm::OrderUid(order.uid.0.0),
            sell_token: order.sell.token.into(),
            buy_token: order.buy.token.into(),
            sell_amount: order.sell.amount.0,
            buy_amount: order.buy.amount.0,
            executed_sell: self.sell_amount(prices)?.0,
            executed_buy: self.buy_amount(prices)?.0,
            side: order.side.into(),
        })
    }

    /// Converts a fee in the surplus token into the sell token at `prices`.
    fn fee_in_sell_token(
        &self,
        prices: ClearingPrices,
        fee: eth::TokenAmount,
    ) -> Result<eth::TokenAmount, Error> {
        Ok(match self.order().side {
            Side::Buy => fee,
            Side::Sell => fee
                .0
                .checked_mul_ratio(&prices.buy, &prices.sell)
                .map_err(Math::from)?
                .into(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Math(#[from] Math),
    #[error(transparent)]
    Fulfillment(#[from] Trade),
}

// todo: should be removed once integration tests are implemented
#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            domain::competition::{self, order::signature},
            util,
        },
        std::sync::Arc,
    };

    fn sell(amount: u64) -> eth::Asset {
        eth::Asset {
            token: eth::Address::left_padding_from(0x5e11_u64.to_be_bytes().as_slice()).into(),
            amount: eth::U256::from(amount).into(),
        }
    }

    fn buy(amount: u64) -> eth::Asset {
        eth::Asset {
            token: eth::Address::left_padding_from(0xbbbb_u64.to_be_bytes().as_slice()).into(),
            amount: eth::U256::from(amount).into(),
        }
    }

    /// A partially fillable order with its whole target available.
    fn order(
        sell_amount: u64,
        buy_amount: u64,
        side: Side,
        protocol_fees: Vec<FeePolicy>,
    ) -> competition::Order {
        competition::Order {
            data: Arc::new(order::OrderData {
                uid: Default::default(),
                receiver: Default::default(),
                created: util::Timestamp(100),
                valid_to: util::Timestamp(u32::MAX),
                buy: buy(buy_amount),
                sell: sell(sell_amount),
                side,
                pre_interactions: Default::default(),
                post_interactions: Default::default(),
                sell_token_balance: order::SellTokenBalance::Erc20,
                buy_token_balance: order::BuyTokenBalance::Erc20,
                signature: order::Signature {
                    scheme: signature::Scheme::PreSign,
                    data: Default::default(),
                    signer: Default::default(),
                },
                protocol_fees,
                quote: Default::default(),
                penalty_cap_native: Default::default(),
            }),
            app_data: Default::default(),
            partial: order::Partial::Yes {
                available: order::TargetAmount(eth::U256::from(match side {
                    Side::Sell => sell_amount,
                    Side::Buy => buy_amount,
                })),
            },
        }
    }

    /// A fill of 2^150 sell atoms for 2^120 buy atoms, whose legs multiply
    /// past `U256`, still takes its fee: the 1% volume cap of the buy leg,
    /// which is below half the surplus.
    #[test]
    fn huge_legs_still_take_the_fee() {
        let base = order(
            1,
            1,
            Side::Sell,
            vec![FeePolicy::Surplus {
                factor: 0.5,
                max_volume_factor: 0.01,
            }],
        );
        let sold: eth::U256 = eth::U256::ONE << 150;
        let data = order::OrderData {
            sell: eth::Asset {
                token: base.sell.token,
                amount: sold.into(),
            },
            ..(*base.data).clone()
        };
        let order = competition::Order {
            data: Arc::new(data),
            partial: order::Partial::Yes {
                available: order::TargetAmount(sold),
            },
            ..base
        };
        let fulfillment = Fulfillment::new(
            order,
            order::TargetAmount(sold),
            order::SellAmount(eth::U256::ZERO),
        )
        .unwrap();
        let prices = ClearingPrices {
            sell: eth::U256::ONE,
            buy: eth::U256::ONE << 30,
        };
        let settled = fulfillment.with_protocol_fees(prices).unwrap();
        let bought = eth::U256::ONE << 120;
        let fee = bought / eth::U256::from(100);
        assert_eq!(settled.sell_amount(&prices).unwrap().0, sold);
        assert_eq!(settled.buy_amount(&prices).unwrap().0, bought - fee);
    }

    /// A surplus policy takes nothing from a fill under its limit price. The
    /// settlement simulation rejects the fill.
    #[test]
    fn a_fill_under_its_limit_takes_no_surplus_fee() {
        let order = order(
            1_000,
            2_000,
            Side::Sell,
            vec![FeePolicy::Surplus {
                factor: 0.5,
                max_volume_factor: 0.1,
            }],
        );
        let fulfillment = Fulfillment::new(
            order,
            order::TargetAmount(eth::U256::from(1_000)),
            order::SellAmount(eth::U256::ZERO),
        )
        .unwrap();
        let prices = ClearingPrices {
            sell: eth::U256::from(1_900),
            buy: eth::U256::from(1_000),
        };
        let applied = fulfillment.with_protocol_fees(prices).unwrap();
        assert_eq!(applied.executed(), fulfillment.executed());
        assert_eq!(applied.fee(), fulfillment.fee());
    }

    /// A fill with nothing executed has no surplus, so a surplus policy takes
    /// nothing. The settlement simulation rejects the fill.
    #[test]
    fn a_fill_with_nothing_executed_takes_no_surplus_fee() {
        let order = order(
            1_000,
            2_000,
            Side::Buy,
            vec![FeePolicy::Surplus {
                factor: 0.5,
                max_volume_factor: 0.1,
            }],
        );
        let fulfillment = Fulfillment::new(
            order,
            order::TargetAmount(eth::U256::ZERO),
            order::SellAmount(eth::U256::from(7)),
        )
        .unwrap();
        let prices = ClearingPrices {
            sell: eth::U256::from(2),
            buy: eth::U256::from(1),
        };
        let applied = fulfillment.with_protocol_fees(prices).unwrap();
        assert_eq!(applied.executed(), fulfillment.executed());
        assert_eq!(applied.fee(), fulfillment.fee());
    }
}
