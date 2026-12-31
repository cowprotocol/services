use {
    crate::{boundary, domain},
    anyhow::Context,
    database::fee_policies::{FeePolicy, FeePolicyKind, FeePolicyOrigin},
};

pub fn from_domain(
    auction_id: domain::auction::Id,
    order_uid: domain::OrderUid,
    fee: domain::fee::PolicyWithOrigin,
) -> FeePolicy {
    let origin = Some(match fee.origin {
        domain::fee::Origin::Protocol => FeePolicyOrigin::Protocol,
        domain::fee::Origin::Partner => FeePolicyOrigin::Partner,
    });
    match fee.policy {
        domain::fee::Policy::Surplus {
            factor,
            max_volume_factor,
        } => FeePolicy {
            auction_id,
            order_uid: boundary::database::byte_array::ByteArray(order_uid.0),
            kind: FeePolicyKind::Surplus,
            surplus_factor: Some(factor.get()),
            surplus_max_volume_factor: Some(max_volume_factor.get()),
            volume_factor: None,
            price_improvement_factor: None,
            price_improvement_max_volume_factor: None,
            origin,
        },
        domain::fee::Policy::Volume { factor } => FeePolicy {
            auction_id,
            order_uid: boundary::database::byte_array::ByteArray(order_uid.0),
            kind: FeePolicyKind::Volume,
            surplus_factor: None,
            surplus_max_volume_factor: None,
            volume_factor: Some(factor.get()),
            price_improvement_factor: None,
            price_improvement_max_volume_factor: None,
            origin,
        },
        domain::fee::Policy::PriceImprovement {
            factor,
            max_volume_factor,
            quote: _,
        } => FeePolicy {
            auction_id,
            order_uid: boundary::database::byte_array::ByteArray(order_uid.0),
            kind: FeePolicyKind::PriceImprovement,
            surplus_factor: None,
            surplus_max_volume_factor: None,
            volume_factor: None,
            price_improvement_factor: Some(factor.get()),
            price_improvement_max_volume_factor: Some(max_volume_factor.get()),
            origin,
        },
    }
}

/// The policies of an order, given in application order.
pub fn try_into_domain(
    policies: &[FeePolicy],
    quote: Option<&domain::Quote>,
    side: domain::auction::order::Side,
) -> Result<Vec<domain::fee::Policy>, Error> {
    let reference = quote.map(|quote| {
        domain::fee::Quote::from_domain(quote)
            .after_volume_fees(side, policies.iter().map(|policy| policy.volume_factor))
    });
    policies
        .iter()
        .map(|policy| policy_into_domain(policy, reference))
        .collect()
}

/// `reference` is what a price improvement fee measures against.
fn policy_into_domain(
    policy: &FeePolicy,
    reference: Option<domain::fee::Quote>,
) -> Result<domain::fee::Policy, Error> {
    let policy = match policy.kind {
        FeePolicyKind::Surplus => domain::fee::Policy::Surplus {
            factor: policy
                .surplus_factor
                .context("missing surplus_factor")?
                .try_into()?,
            max_volume_factor: policy
                .surplus_max_volume_factor
                .context("missing surplus_max_volume_factor")?
                .try_into()?,
        },
        FeePolicyKind::Volume => domain::fee::Policy::Volume {
            factor: policy
                .volume_factor
                .context("missing volume_factor")?
                .try_into()?,
        },
        FeePolicyKind::PriceImprovement => domain::fee::Policy::PriceImprovement {
            factor: policy
                .price_improvement_factor
                .context("missing price_improvement_factor")?
                .try_into()?,
            max_volume_factor: policy
                .price_improvement_max_volume_factor
                .context("missing price_improvement_max_volume_factor")?
                .try_into()?,
            quote: reference.ok_or(Error::MissingQuote)?,
        },
    };
    Ok(policy)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to convert database data to domain data {0}")]
    Inconsistency(#[from] anyhow::Error),
    #[error("missing quote for price improvement fee policy")]
    MissingQuote,
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy::primitives::U256,
        configs::fee_factor::FeeFactor,
        domain::{
            auction::order::Side,
            fee::{Origin, Policy, PolicyWithOrigin, Quote},
        },
    };

    fn quote() -> domain::Quote {
        domain::Quote {
            sell_amount: U256::from(1_000).into(),
            buy_amount: U256::from(2_000).into(),
            fee: U256::from(10).into(),
            ..Default::default()
        }
    }

    fn volume() -> Policy {
        Policy::Volume {
            factor: FeeFactor::new(0.1),
        }
    }

    fn price_improvement(sell_amount: u64, buy_amount: u64, fee: u64) -> Policy {
        Policy::PriceImprovement {
            factor: FeeFactor::new(0.5),
            max_volume_factor: FeeFactor::new(0.01),
            quote: Quote {
                sell_amount: U256::from(sell_amount),
                buy_amount: U256::from(buy_amount),
                fee: U256::from(fee),
                solver: Default::default(),
            },
        }
    }

    /// `policies` after a round trip through their rows.
    fn reloaded(policies: &[Policy], side: Side) -> Vec<Policy> {
        let rows: Vec<_> = policies
            .iter()
            .map(|policy| PolicyWithOrigin {
                policy: *policy,
                origin: Origin::Protocol,
            })
            .map(|policy| from_domain(1, domain::OrderUid([1; 56]), policy))
            .collect();
        try_into_domain(&rows, Some(&quote()), side).unwrap()
    }

    /// The rows hold no quote, so reading them has to rebuild the one the
    /// auction charged against.
    #[test]
    fn stored_policies_reload_as_the_auction_charged_them() {
        for (side, policies) in [
            (Side::Sell, [volume(), price_improvement(1_000, 1_782, 0)]),
            (Side::Buy, [volume(), price_improvement(1_111, 2_000, 0)]),
            // The order of older auctions, which used the plain quote.
            (Side::Sell, [price_improvement(1_000, 2_000, 10), volume()]),
            (Side::Buy, [price_improvement(1_000, 2_000, 10), volume()]),
        ] {
            assert_eq!(reloaded(&policies, side), policies);
        }
    }
}
