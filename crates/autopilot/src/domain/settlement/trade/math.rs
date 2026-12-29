pub use error::Error;
use {
    super::ExecutedProtocolFee,
    crate::domain::{
        self,
        OrderUid,
        auction::{self, order},
        fee,
        settlement::transaction::{ClearingPrices, Prices},
    },
    error::Math,
    eth_domain_types as eth,
    number::u256_ext::U256Ext,
    std::collections::HashMap,
};

/// A trade containing bare minimum of onchain information required to calculate
/// the surplus, fees and score.
#[derive(Debug, Clone)]
pub struct Trade {
    pub uid: domain::OrderUid,
    pub sell: eth::Asset,
    pub buy: eth::Asset,
    pub side: order::Side,
    pub executed: order::TargetAmount,
    pub prices: Prices,
}

impl Trade {
    /// The fill as `protocol_fees` sees it: the signed limit and the legs
    /// `prices` settle it at. The settlement contract rounds the bought amount
    /// up.
    pub(crate) fn fill_at(&self, prices: &ClearingPrices) -> Result<protocol_fees::Order, Math> {
        let (executed_sell, executed_buy) = match self.side {
            order::Side::Sell => (
                self.executed.0,
                self.executed
                    .0
                    .checked_mul_ratio_ceil(&prices.sell, &prices.buy)?,
            ),
            order::Side::Buy => (
                self.executed
                    .0
                    .checked_mul_ratio(&prices.buy, &prices.sell)?,
                self.executed.0,
            ),
        };
        Ok(protocol_fees::Order {
            uid: chain_types::evm::OrderUid(self.uid.0),
            sell_token: *self.sell.token,
            buy_token: *self.buy.token,
            sell_amount: self.sell.amount.0,
            buy_amount: self.buy.amount.0,
            executed_sell,
            executed_buy,
            side: match self.side {
                order::Side::Buy => protocol_fees::Side::Buy,
                order::Side::Sell => protocol_fees::Side::Sell,
            },
        })
    }

    /// Surplus based on custom clearing prices returns the surplus after all
    /// fees have been applied.
    pub fn surplus_in_ether(&self, prices: &auction::Prices) -> Result<eth::Ether, Error> {
        let surplus_amount = self.surplus_over_limit_price()?;
        let surplus_token = self.surplus_token();
        let price = prices
            .get(&surplus_token)
            .ok_or(Error::MissingPrice(surplus_token))?;

        Ok(price.in_eth(eth::TokenAmount(surplus_amount.0)))
    }

    /// Total fee (protocol fee + network fee). Equal to a surplus difference
    /// before and after applying the fees.
    pub fn fee_in_ether(&self, prices: &auction::Prices) -> Result<eth::Ether, Error> {
        let fee = self.fee()?;
        let fee_token = self.surplus_token();
        let price = prices
            .get(&fee_token)
            .ok_or(Error::MissingPrice(fee_token))?;
        Ok(price.in_eth(eth::TokenAmount(fee.0)))
    }

    /// Converts given surplus fee into sell token fee at the given prices.
    fn fee_into_sell_token(
        &self,
        fee: eth::SurplusTokenAmount,
        prices: &ClearingPrices,
    ) -> Result<eth::SellTokenAmount, Error> {
        let fee_in_sell_token = match self.side {
            order::Side::Buy => fee.0,
            order::Side::Sell => fee
                .0
                .checked_mul_ratio(&prices.buy, &prices.sell)
                .map_err(error::Math::from)?,
        };
        Ok(eth::SellTokenAmount(fee_in_sell_token))
    }

    /// Total fee (protocol fee + network fee). Equal to a surplus difference
    /// before and after applying the fees.
    pub fn fee_in_sell_token(&self) -> Result<eth::SellTokenAmount, Error> {
        let fee = self.fee()?;
        self.fee_into_sell_token(fee, &self.prices.uniform)
    }

    /// Sum of the given protocol fees, converted into sell token at the custom
    /// prices.
    pub fn protocol_fee_in_sell_token(
        &self,
        fees: &[ExecutedProtocolFee],
    ) -> Result<eth::SellTokenAmount, Error> {
        let total = fees
            .iter()
            .try_fold(eth::U256::ZERO, |total, fee| {
                total.checked_add(fee.fee.amount.0)
            })
            .ok_or(Math::Overflow)?;
        self.fee_into_sell_token(eth::SurplusTokenAmount(total), &self.prices.custom)
    }

    /// Total fee (protocol fee + network fee). Equal to a surplus difference
    /// before and after applying the fees.
    fn fee(&self) -> Result<eth::SurplusTokenAmount, Error> {
        let fee = self
            .surplus_over_limit_price_before_fee()?
            .0
            .checked_sub(self.surplus_over_limit_price()?.0)
            .ok_or(error::Math::Negative)?;
        Ok(eth::SurplusTokenAmount(fee))
    }

    /// Protocol fees are defined by fee policies attached to the order.
    ///
    /// Denominated in SURPLUS token
    pub fn protocol_fees(
        &self,
        fee_policies: &HashMap<OrderUid, impl AsRef<[fee::Policy]>>,
    ) -> Result<Vec<ExecutedProtocolFee>, Error> {
        let policies = fee_policies
            .get(&self.uid)
            .map(|value| value.as_ref())
            .unwrap_or_default();
        let generic_policies: Vec<protocol_fees::FeePolicy> =
            policies.iter().copied().map(Into::into).collect();
        let fees = protocol_fees::protocol_fees_by_policy(
            &self.fill_at(&self.prices.custom)?,
            &generic_policies,
        )
        .map_err(Math::from)?;
        Ok(policies
            .iter()
            .zip(fees)
            .map(|(policy, fee)| ExecutedProtocolFee {
                policy: *policy,
                fee: eth::Asset {
                    token: self.surplus_token(),
                    amount: eth::TokenAmount(fee),
                },
            })
            .collect())
    }

    /// Uses custom prices to calculate the surplus after the protocol fee and
    /// network fee are applied.
    fn surplus_over_limit_price(&self) -> Result<eth::SurplusTokenAmount, error::Math> {
        let surplus = protocol_fees::surplus_over_limit(&self.fill_at(&self.prices.custom)?)?;
        Ok(eth::SurplusTokenAmount(surplus))
    }

    /// Uses uniform prices to calculate the surplus as if the protocol fee and
    /// network fee are not applied.
    fn surplus_over_limit_price_before_fee(&self) -> Result<eth::SurplusTokenAmount, error::Math> {
        let surplus = protocol_fees::surplus_over_limit(&self.fill_at(&self.prices.uniform)?)?;
        Ok(eth::SurplusTokenAmount(surplus))
    }

    fn surplus_token(&self) -> eth::TokenAddress {
        match self.side {
            order::Side::Buy => self.sell.token,
            order::Side::Sell => self.buy.token,
        }
    }
}

impl From<&super::Fulfillment> for Trade {
    fn from(fulfillment: &super::Fulfillment) -> Self {
        Self {
            uid: fulfillment.uid,
            sell: fulfillment.sell,
            buy: fulfillment.buy,
            side: fulfillment.side,
            executed: fulfillment.executed,
            prices: fulfillment.prices,
        }
    }
}

impl From<&super::Jit> for Trade {
    fn from(jit: &super::Jit) -> Self {
        Self {
            uid: jit.uid,
            sell: jit.sell,
            buy: jit.buy,
            side: jit.side,
            executed: jit.executed,
            prices: jit.prices,
        }
    }
}

impl From<&super::Trade> for Trade {
    fn from(trade: &super::Trade) -> Self {
        match trade {
            super::Trade::Fulfillment(fulfillment) => fulfillment.into(),
            super::Trade::Jit(jit) => jit.into(),
        }
    }
}
pub mod error {
    use eth_domain_types as eth;

    #[derive(Debug, thiserror::Error)]
    pub enum Error {
        #[error("missing native price for token {0:?}")]
        MissingPrice(eth::TokenAddress),
        #[error(transparent)]
        Math(#[from] Math),
    }

    #[derive(Debug, thiserror::Error)]
    pub enum Math {
        #[error("overflow")]
        Overflow,
        #[error("division by zero")]
        DivisionByZero,
        #[error("negative")]
        Negative,
    }

    impl From<number::MathError> for Math {
        fn from(err: number::MathError) -> Self {
            match err {
                number::MathError::DivisionByZero => Self::DivisionByZero,
                number::MathError::Overflow => Self::Overflow,
            }
        }
    }

    impl From<chain_types::MathError> for Math {
        fn from(err: chain_types::MathError) -> Self {
            match err {
                chain_types::MathError::Overflow => Self::Overflow,
                chain_types::MathError::DivisionByZero => Self::DivisionByZero,
                chain_types::MathError::Negative => Self::Negative,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, configs::fee_factor::FeeFactor, std::str::FromStr};

    /// The trade from prod xdai settlement
    /// 0xb02d542de9a45dfad68d152cfede1fa0c322b988ecc6be4b398c0f9c6b1048c1
    /// (auction 16489395), whose solver-encoded uniform clearing prices of
    /// magnitude 1e60 made `amount * price` exceed 256 bits. The old math
    /// overflowed, the whole fee calculation bailed, and the execution was
    /// persisted with zeroed fees.
    fn incident_trade(side: order::Side) -> Trade {
        let prices = ClearingPrices {
            sell: eth::U256::from_str(
                "1457533905173705573868216339202397616043789250000000000000000",
            )
            .unwrap(),
            buy: eth::U256::from_str(
                "1457533885739920430673304276561480416152609058094152638608893",
            )
            .unwrap(),
        };
        Trade {
            uid: domain::OrderUid([0; 56]),
            sell: eth::Asset {
                amount: eth::U256::from(80502414430363770111_u128).into(),
                token: eth::Address::default().into(),
            },
            buy: eth::Asset {
                amount: eth::U256::from(80500000000000000000_u128).into(),
                token: eth::Address::default().into(),
            },
            side,
            executed: order::TargetAmount(eth::U256::from(80500000000000000000_u128)),
            prices: Prices {
                uniform: prices,
                custom: prices,
            },
        }
    }

    #[test]
    fn surplus_survives_hugely_scaled_clearing_prices() {
        let trade = incident_trade(order::Side::Buy);
        let surplus = trade.surplus_over_limit_price_before_fee().unwrap();
        assert_eq!(surplus.0, eth::U256::from(2415503697089133_u64));
    }

    /// Sell side hits the fee-to-sell-token conversion, which multiplies the
    /// fee by the uniform buy price and overflowed the same way.
    #[test]
    fn fee_conversion_survives_hugely_scaled_clearing_prices() {
        let trade = incident_trade(order::Side::Sell);
        let fee = trade
            .fee_into_sell_token(
                eth::SurplusTokenAmount(eth::U256::from(1_000_000_000_000_000_000_u128)),
                &trade.prices.uniform,
            )
            .unwrap();
        assert_eq!(fee.0, eth::U256::from(999999986666666844_u64));
    }

    fn asset(amount: u64) -> eth::Asset {
        eth::Asset {
            amount: eth::TokenAmount(eth::U256::from(amount)),
            token: eth::Address::default().into(),
        }
    }

    /// A sell order's quote whose fee is worth more than the quote buys cannot
    /// be scaled to the order's limits, so the fee breakdown is an error
    /// rather than a zero price improvement fee.
    #[test]
    fn unscalable_quote_fails_the_fee_breakdown() {
        let prices = ClearingPrices {
            sell: eth::U256::from(950_000),
            buy: eth::U256::from(1_000_000),
        };
        let trade = Trade {
            uid: domain::OrderUid([0; 56]),
            sell: asset(1_000_000),
            buy: asset(900_000),
            side: order::Side::Sell,
            executed: order::TargetAmount(eth::U256::from(1_000_000)),
            prices: Prices {
                uniform: prices,
                custom: prices,
            },
        };
        let policy = fee::Policy::PriceImprovement {
            factor: FeeFactor::try_from(0.5).unwrap(),
            max_volume_factor: FeeFactor::try_from(0.01).unwrap(),
            quote: fee::Quote {
                sell_amount: eth::U256::from(1_000_000),
                buy_amount: eth::U256::from(950_000),
                fee: eth::U256::from(2_000_000),
                solver: eth::Address::ZERO,
            },
        };
        let fee_policies = HashMap::from([(trade.uid, vec![policy])]);
        assert!(matches!(
            trade.protocol_fees(&fee_policies),
            Err(Error::Math(Math::Negative))
        ));
    }

    /// A trade settled with a zero executed amount has no legs to derive its
    /// prices from, so its surplus is an error rather than zero.
    #[test]
    fn zero_executed_amount_has_no_surplus() {
        let prices = ClearingPrices {
            sell: eth::U256::from(1),
            buy: eth::U256::from(1),
        };
        let trade = Trade {
            uid: domain::OrderUid([0; 56]),
            sell: asset(1_000),
            buy: asset(1_000),
            side: order::Side::Sell,
            executed: order::TargetAmount(eth::U256::ZERO),
            prices: Prices {
                uniform: prices,
                custom: prices,
            },
        };
        assert!(matches!(
            trade.surplus_over_limit_price(),
            Err(Math::DivisionByZero)
        ));
    }
}
