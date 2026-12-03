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
//! This response is adjusted by the protocol fee of 100 USDC, taken in the
//! buy token:
//! Fee = 0.05 WETH
//! Executed = 0.95 WETH
//! Bought = 0.95 WETH at the clearing price - 100 USDC
//!
//! BUY ORDER
//! Buying 1 WETH for at most `x` amount of USDC. Solvers respond with
//! Fee = 10 USDC (always expressed in sell token)
//! Executed = 1 WETH (always expressed in target token)
//!
//! This response is adjusted by the protocol fee of 5 USDC, taken in the sell
//! token:
//! Fee = 10 USDC
//! Executed = 1 WETH
//! Sold = 1 WETH at the clearing price + 10 USDC + 5 USDC
//!
//! ROUNDING
//! The protocol does not learn the fees the driver took. It rebuilds them
//! from the executed amounts and the order's fee policies, see
//! [`protocol_fees::protocol_fees_by_policy`]. A surplus or price improvement
//! fee taking `factor` of the improvement leaves `1 - factor` of it with the
//! user, so the rebuilt fee is whatever the user kept times
//! `factor / (1 - factor)`. Any rounding in the user's favour is booked as fee
//! scaled by that ratio: 1 at a factor of 0.5, 9,999 at 0.9999.
//!
//! Since the autopilot thinks about fees in terms of the surplus token, it's
//! important that the driver's fee computations also happen in the surplus
//! token unit. Due to limited precision onchain there is a rounding error of
//! up to 1 atom. If we were to do the math in a different token and then
//! convert to the surplus token at the end (using the solution's clearing
//! prices), the rounding error could only ever be amplified but never reduced.
//! In other words, doing the math fully in the surplus token limits the
//! rounding error to 1 atom (per fee policy) while only converting at the end
//! results in rounding errors that cost up to the value of 1 atom of the other
//! token. This problem scales with how much more 1 atom of the other token is
//! worth than 1 atom of the surplus token.
//!
//! For example, the mainnet order replayed in the test
//! `a_coarse_sell_token_keeps_the_fees_recoverable` sells WMC, a 2 decimal
//! token, for USDC. At its clearing prices 1 WMC atom is worth ~11,620 USDC
//! atoms. Converted to whole WMC atoms, its 9,682 USDC atom (~0.01 USDC) price
//! improvement fee rounds down to 0, and every WMC atom's worth left with the
//! user is rebuilt by the 99.99% fee as ~116 USDC (11,620 * 9,999 USDC atoms).

use {
    super::{
        error::Math,
        trade::{ClearingPrices, Fulfillment},
    },
    eth_domain_types as eth,
};

impl Fulfillment {
    /// Applies the protocol fees to the existing fulfillment creating a new
    /// one.
    ///
    /// Each fee is taken in the surplus token from the leg the one before
    /// left, see [`protocol_fees::apply_protocol_fees`]. The module docs
    /// explain why it has to stay in that token.
    ///
    /// Fails with [`Math::Negative`] when a surplus policy meets a fill under
    /// its limit price. The settlement contract's limit check rejects such a
    /// fill, and every later fee only pushes it further under.
    pub fn with_protocol_fees(&self, prices: ClearingPrices) -> Result<Self, Math> {
        let policies: Vec<_> = self
            .order()
            .protocol_fees
            .iter()
            .map(|fee| protocol_fees::FeePolicy::from(&fee.policy))
            .collect();
        if policies.is_empty() {
            return Ok(self.clone());
        }
        let fee = protocol_fees::apply_protocol_fees(&mut self.fill_at(&prices)?, &policies)?;
        self.clone()
            .with_additional_protocol_fee(eth::SurplusTokenAmount(fee))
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
}

// todo: should be removed once integration tests are implemented
#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            domain::competition::{
                self,
                order::{self, FeePolicy, Side, signature},
            },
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
                protocol_fees: protocol_fees
                    .into_iter()
                    .map(|policy| order::ProtocolFee {
                        origin: order::Origin::Protocol,
                        policy,
                    })
                    .collect(),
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

    /// Mainnet order
    /// `0x06fc243680f4985e7f7b5b6e397bb808971f51fedfdf4c1812fb4f393aa24b6a3743dd46b82d1a631da89b852245599a031ee3546b0dc65d`.
    ///
    /// The order sells 3 WMC for USDC. WMC has 2 decimals, so at the clearing
    /// prices a single WMC atom is worth about 11,620 USDC atoms. The order
    /// pays a price improvement fee of 99.99% and two volume fees. The solution
    /// beats the quote by 9,683 USDC atoms, so the price improvement fee is
    /// 9,682 USDC atoms, which is less than one WMC atom.
    ///
    /// The protocol rebuilds the fees from the settled amounts. For a 99.99%
    /// fee it assumes the user kept the remaining 0.01% of the price
    /// improvement, so it multiplies whatever the user kept by 9,999.
    ///
    /// Taking the fees in USDC atoms, the user keeps 1 USDC atom of the price
    /// improvement instead of the exact 0.97. The rebuilt fee is 9,999 USDC
    /// atoms, close to the 9,682 actually taken.
    #[test]
    fn a_coarse_sell_token_keeps_the_fees_recoverable() {
        let order = order(
            300,
            3_358_149,
            Side::Sell,
            vec![
                FeePolicy::PriceImprovement {
                    factor: 0.9999,
                    max_volume_factor: 0.99,
                    quote: order::Quote {
                        sell: sell(300),
                        buy: buy(3_597_830),
                        fee: sell(14),
                        solver: eth::Address::repeat_byte(9),
                    },
                },
                FeePolicy::Volume {
                    factor: 0.0002,
                    contributes_to_score: true,
                },
                FeePolicy::Volume {
                    factor: 0.007,
                    contributes_to_score: true,
                },
            ],
        );
        let policies: Vec<_> = order
            .protocol_fees
            .iter()
            .map(|fee| protocol_fees::FeePolicy::from(&fee.policy))
            .collect();
        let fulfillment = Fulfillment::new(
            order,
            order::TargetAmount(eth::U256::from(296)),
            order::SellAmount(eth::U256::from(4)),
        )
        .unwrap();
        let prices = ClearingPrices {
            sell: eth::U256::from(3_486_096),
            buy: eth::U256::from(300),
        };
        let rebuilt = |settled: &Fulfillment| {
            protocol_fees::protocol_fees_by_policy(&settled.fill_at(&prices).unwrap(), &policies)
                .unwrap()
        };

        let settled = fulfillment.with_protocol_fees(prices).unwrap();
        assert_eq!(
            settled.buy_amount(&prices).unwrap().0,
            eth::U256::from(3_405_244)
        );
        assert_eq!(
            settled.protocol_fee().0,
            eth::U256::from(9_682 + 685 + 24_004)
        );
        assert_eq!(rebuilt(&settled), [9_999, 685, 24_004].map(eth::U256::from));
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
        assert_eq!(settled.protocol_fee().0, fee);
        assert_eq!(settled.sell_amount(&prices).unwrap().0, sold);
        assert_eq!(settled.buy_amount(&prices).unwrap().0, bought - fee);
    }

    /// A surplus policy fails on a fill under its limit price, which the
    /// settlement contract would reject.
    #[test]
    fn a_surplus_fee_on_a_fill_under_its_limit_fails() {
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
        assert!(matches!(
            fulfillment.with_protocol_fees(prices),
            Err(Math::Negative)
        ));
    }

    /// A buy fill with nothing executed still pays the network fee, so it is
    /// under its limit price and a surplus policy fails on it.
    #[test]
    fn a_surplus_fee_on_a_fill_with_nothing_executed_fails() {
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
        assert!(matches!(
            fulfillment.with_protocol_fees(prices),
            Err(Math::Negative)
        ));
    }
}
