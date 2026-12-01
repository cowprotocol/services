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
//! So each fee is taken in atoms of the surplus token, the finest unit the
//! settlement pays the user in, and is kept apart from the solver's network
//! fee in sell token. Converted to whole sell token atoms, a sell order's fees
//! could only move its buy leg in steps of one sell atom's worth: selling a 2
//! decimal token for USDC that is up to ~11,600 USDC atoms left with the
//! user, rebuilt as up to ~116 USDC of fee at 0.9999.
//!
//! Each fee is rounded down as it is taken, as the reconstruction rounds down
//! each policy's fee. Exact arithmetic rounded once at the end is no better:
//! the settled leg is a whole number of atoms either way. What remains is
//! under one surplus token atom per policy, scaled by the ratio above, which
//! is only small while that atom is worth little.

use {
    super::{
        error::Math,
        trade::{ClearingPrices, Fulfillment},
    },
    crate::domain::competition::order::{FeePolicy, Side},
    eth_domain_types as eth,
};

impl Fulfillment {
    /// Applies the protocol fees to the existing fulfillment creating a new
    /// one.
    ///
    /// Each fee is taken in the surplus token from the leg the one before
    /// left. The module docs explain why it has to stay in that token.
    pub fn with_protocol_fees(&self, prices: ClearingPrices) -> Result<Self, Error> {
        // No protocol fees means we don't have to adjust `self`.
        if self.order().protocol_fees.is_empty() {
            return Ok(self.clone());
        }
        let mut fill = self.fill_at(&prices)?;
        let mut total_fees = eth::SurplusTokenAmount::default();
        for policy in &self.order().protocol_fees {
            let fee_in_surplus_token = self.protocol_fee_from(&fill, policy)?;
            // Update surplus token side with newly computed fee amount.
            match self.order().side {
                Side::Sell => {
                    fill.executed_buy = fill
                        .executed_buy
                        .checked_sub(fee_in_surplus_token.0)
                        .ok_or(Math::Negative)?
                }
                Side::Buy => {
                    fill.executed_sell = fill
                        .executed_sell
                        .checked_add(fee_in_surplus_token.0)
                        .ok_or(Math::Overflow)?
                }
            }
            total_fees = eth::SurplusTokenAmount(
                total_fees
                    .0
                    .checked_add(fee_in_surplus_token.0)
                    .ok_or(Math::Overflow)?,
            );
        }
        // After we know the final total fee amount we can simply add that to
        // `self`.
        self.clone()
            .with_additional_protocol_fee(total_fees)
            .map_err(Into::into)
    }

    /// The fee `policy` takes from `fill`. Unlike
    /// [`protocol_fees::fee_shares_before_settlement`], a surplus policy takes
    /// no surplus share from a fill under its limit price instead of failing.
    fn protocol_fee_from(
        &self,
        fill: &protocol_fees::Order,
        policy: &FeePolicy,
    ) -> Result<eth::SurplusTokenAmount, Math> {
        let generic = protocol_fees::FeePolicy::from(policy);
        let shares = match (
            protocol_fees::fee_shares_before_settlement(fill, &generic),
            generic,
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
                volume: protocol_fees::volume_share_before_settlement(fill, max_volume_factor)
                    .map_err(Math::from)?,
            },
            (Err(err), _) => return Err(Math::from(err)),
        };
        let protocol_fee = eth::SurplusTokenAmount(shares.fee());
        match shares.surplus {
            Some(fee_from_surplus) => tracing::debug!(
                uid = ?self.order().uid,
                fee_from_surplus = ?eth::SurplusTokenAmount(fee_from_surplus),
                fee_from_volume = ?eth::SurplusTokenAmount(shares.volume),
                ?protocol_fee,
                executed_sell = ?fill.executed_sell,
                executed_buy = ?fill.executed_buy,
                "calculated protocol fee"
            ),
            None => tracing::debug!(
                uid = ?self.order().uid,
                fee_from_volume = ?eth::SurplusTokenAmount(shares.volume),
                executed_sell = ?fill.executed_sell,
                executed_buy = ?fill.executed_buy,
                "calculated protocol fee"
            ),
        }
        Ok(protocol_fee)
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

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Math(#[from] Math),
}

// todo: should be removed once integration tests are implemented
#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            domain::competition::{
                self,
                order::{self, signature},
            },
            util,
        },
        rand::{Rng, SeedableRng, rngs::StdRng},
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

    fn random_policy(rng: &mut StdRng) -> FeePolicy {
        let factor = rng.random_range(0.0..=0.5);
        let max_volume_factor = rng.random_range(0.0..=0.5);
        match rng.random_range(0..3) {
            0 => FeePolicy::Volume {
                factor,
                contributes_to_score: rng.random_bool(0.5),
            },
            1 => FeePolicy::Surplus {
                factor,
                max_volume_factor,
            },
            _ => {
                let sell_amount = rng.random_range(1..=1u64 << 48);
                FeePolicy::PriceImprovement {
                    factor,
                    max_volume_factor,
                    quote: order::Quote {
                        sell: sell(sell_amount),
                        buy: buy(rng.random_range(1..=1u64 << 48)),
                        fee: sell(rng.random_range(0..=sell_amount / 2)),
                        solver: eth::Address::repeat_byte(9),
                    },
                }
            }
        }
    }

    /// A partially filled fulfillment on either side with a fee already in it,
    /// at uniform prices that mostly put it over its limit and sometimes
    /// under, the legs scaled by a random factor plus a jitter below that
    /// factor, so deriving the legs back has to round. A few buy fills
    /// execute nothing.
    fn random_fulfillment(rng: &mut StdRng) -> (Fulfillment, ClearingPrices) {
        let side = if rng.random_bool(0.5) {
            Side::Sell
        } else {
            Side::Buy
        };
        let sell_amount = rng.random_range(1..=1u64 << 48);
        let buy_amount = rng.random_range(1..=1u64 << 48);
        let policies = (0..rng.random_range(0..=3))
            .map(|_| random_policy(rng))
            .collect();
        let order = order(sell_amount, buy_amount, side, policies);
        let (executed, fee) = match side {
            Side::Sell => {
                let total = rng.random_range(1..=sell_amount);
                let fee = rng.random_range(0..total);
                (total - fee, fee)
            }
            Side::Buy => (
                if rng.random_bool(0.02) {
                    0
                } else {
                    rng.random_range(1..=buy_amount)
                },
                rng.random_range(0..=sell_amount / 10),
            ),
        };
        let scale = rng.random_range(1..=1_000u64);
        let jitter = rng.random_range(0..scale);
        let surplus = rng.random_range(0..=1u64 << 47);
        let wide = |amount: u64| u128::from(amount);
        let prices = match side {
            Side::Sell => {
                let at_limit =
                    (wide(buy_amount) * wide(executed + fee)).div_ceil(wide(sell_amount));
                let bought = at_limit - rng.random_range(0..=at_limit / 50) + wide(surplus);
                ClearingPrices {
                    sell: eth::U256::from(bought * wide(scale) + wide(jitter)),
                    buy: eth::U256::from(wide(executed) * wide(scale)),
                }
            }
            Side::Buy => {
                let limit = wide(sell_amount) * wide(executed) / wide(buy_amount);
                let sold = limit
                    .saturating_sub(wide(fee))
                    .saturating_sub(wide(surplus))
                    .max(1);
                ClearingPrices {
                    sell: eth::U256::from(wide(executed.max(1)) * wide(scale)),
                    buy: eth::U256::from(sold * wide(scale) + wide(jitter)),
                }
            }
        };
        let fulfillment = Fulfillment::new(
            order,
            order::TargetAmount(eth::U256::from(executed)),
            order::SellAmount(eth::U256::from(fee)),
        )
        .unwrap();
        (fulfillment, prices)
    }

    /// The fees are the ones the generic forward math takes in the surplus
    /// token, and the fulfillment settles at the legs it leaves.
    #[test]
    fn fees_match_the_generic_forward_math() {
        let mut rng = StdRng::seed_from_u64(0xfee5);
        let mut compared = Vec::new();
        for _ in 0..5_000 {
            let (fulfillment, prices) = random_fulfillment(&mut rng);
            let policies: Vec<_> = fulfillment
                .order()
                .protocol_fees
                .iter()
                .map(protocol_fees::FeePolicy::from)
                .collect();
            let mut fill = fulfillment.fill_at(&prices).unwrap();
            // The generic math refuses a surplus policy on a fill under its
            // limit, which the driver leaves to the settlement simulation.
            let Ok(expected) = protocol_fees::apply_protocol_fees(&mut fill, &policies) else {
                continue;
            };
            let actual = fulfillment.with_protocol_fees(prices).unwrap();
            assert_eq!(actual.protocol_fee().0, expected, "{fulfillment:?}");
            assert_eq!(
                actual.sell_amount(&prices).unwrap().0,
                fill.executed_sell,
                "{fulfillment:?}"
            );
            assert_eq!(
                actual.buy_amount(&prices).unwrap().0,
                fill.executed_buy,
                "{fulfillment:?}"
            );
            compared.push((fulfillment.order().side, policies.is_empty()));
        }
        for side in [Side::Sell, Side::Buy] {
            let count = compared
                .iter()
                .filter(|(s, no_policies)| *s == side && !no_policies)
                .count();
            assert!(
                count > 200,
                "{side:?}: {count} fulfillments with policies compared"
            );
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
            .map(protocol_fees::FeePolicy::from)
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
        assert_eq!(applied.protocol_fee().0, eth::U256::ZERO);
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
        assert_eq!(applied.protocol_fee().0, eth::U256::ZERO);
    }
}
