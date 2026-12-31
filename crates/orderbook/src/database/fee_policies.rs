use {
    alloy::primitives::Address,
    anyhow::Context,
    bigdecimal::{
        FromPrimitive,
        num_traits::{CheckedDiv, CheckedMul},
    },
    database::{OrderUid, auction::AuctionId, orders::OrderKind},
    model::fee_policy::{ExecutedProtocolFee, FeePolicy, Quote},
    num::BigRational,
    number::conversions::{big_decimal_to_u256, big_rational_to_u256},
    sqlx::PgConnection,
    std::collections::HashMap,
};

type Execution = (AuctionId, OrderUid);

impl super::Postgres {
    /// `order_kinds` needs the kind of every order in `keys_filter` that has a
    /// price improvement fee.
    pub async fn executed_protocol_fees(
        &self,
        ex: &mut PgConnection,
        keys_filter: &[Execution],
        order_kinds: &HashMap<OrderUid, OrderKind>,
    ) -> anyhow::Result<HashMap<Execution, Vec<ExecutedProtocolFee>>> {
        let timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["fee_policies"])
            .start_timer();
        let fee_policies = database::fee_policies::fetch_all(ex, keys_filter).await?;
        timer.stop_and_record();

        let timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["executed_protocol_fees"])
            .start_timer();
        let executed_protocol_fees =
            database::order_execution::executed_protocol_fees(ex, keys_filter).await?;
        timer.stop_and_record();

        let quote_order_uids = fee_policies
            .iter()
            .filter_map(|((_, order_uid), policies)| {
                policies
                    .iter()
                    .any(|policy| {
                        matches!(
                            policy.kind,
                            database::fee_policies::FeePolicyKind::PriceImprovement
                        )
                    })
                    .then_some(*order_uid)
            })
            .collect::<Vec<_>>();

        let timer = super::Metrics::get()
            .database_queries
            .with_label_values(&["order_quotes"])
            .start_timer();
        let quotes = database::orders::read_quotes(ex, quote_order_uids.as_slice())
            .await?
            .into_iter()
            .map(|quote| (quote.order_uid, quote))
            .collect::<HashMap<_, _>>();
        timer.stop_and_record();

        let mut result = HashMap::new();
        for (key, executed_fees) in executed_protocol_fees {
            if let Some(policies) = fee_policies.get(&key) {
                let reference = match (quotes.get(&key.1), order_kinds.get(&key.1)) {
                    (Some(quote), Some(kind)) => {
                        Some(price_improvement_reference(policies, quote, *kind)?)
                    }
                    _ => None,
                };
                for (policy, executed_fee) in policies.iter().zip(executed_fees) {
                    let executed_protocol_fee = ExecutedProtocolFee {
                        amount: big_decimal_to_u256(&executed_fee.amount)
                            .context("executed fee amount")?,
                        token: Address::from_slice(&executed_fee.token.0),
                        policy: fee_policy_from(policy.clone(), reference.as_ref(), key.1)?,
                    };
                    result
                        .entry(key)
                        .or_insert_with(Vec::new)
                        .push(executed_protocol_fee);
                }
            } else {
                tracing::warn!(
                    auction_id = ?key.0,
                    order = ?model::order::OrderUid(key.1.0),
                    "missing fee policies for executed protocol fee, possibly a JIT order?",
                );
            }
        }
        Ok(result)
    }
}

/// What the price improvement fees among `policies` measure against. The
/// policies are all those of the order, in application order.
fn price_improvement_reference(
    policies: &[database::fee_policies::FeePolicy],
    quote: &database::orders::Quote,
    order_kind: OrderKind,
) -> anyhow::Result<Quote> {
    let gas_amount = BigRational::from_f64(quote.gas_amount).context("invalid quote gas amount")?;
    let gas_price = BigRational::from_f64(quote.gas_price).context("invalid quote gas price")?;
    let sell_token_price =
        BigRational::from_f64(quote.sell_token_price).context("invalid quote sell token price")?;
    let fee = big_rational_to_u256(
        &gas_amount
            .checked_mul(&gas_price)
            .context("gas amount and gas price multiplication overflow")?
            .checked_div(&sell_token_price)
            .context("invalid price improvement quote fee value")?,
    )?;
    let quote: protocol_fees::Quote = protocol_fees::Quote {
        sell_amount: big_decimal_to_u256(&quote.sell_amount)
            .context("invalid price improvement quote sell amount value")?,
        buy_amount: big_decimal_to_u256(&quote.buy_amount)
            .context("invalid price improvement quote buy amount value")?,
        fee,
        solver: Address::from_slice(&quote.solver.0),
    };
    let side = match order_kind {
        OrderKind::Buy => protocol_fees::Side::Buy,
        OrderKind::Sell => protocol_fees::Side::Sell,
    };
    let reference =
        quote.after_volume_fees(side, policies.iter().map(|policy| policy.volume_factor));
    Ok(Quote {
        sell_amount: reference.sell_amount,
        buy_amount: reference.buy_amount,
        fee: reference.fee,
    })
}

fn fee_policy_from(
    db_fee_policy: database::fee_policies::FeePolicy,
    reference: Option<&Quote>,
    order_uid: OrderUid,
) -> anyhow::Result<FeePolicy> {
    Ok(match db_fee_policy.kind {
        database::fee_policies::FeePolicyKind::Surplus => FeePolicy::Surplus {
            factor: db_fee_policy
                .surplus_factor
                .context("missing surplus factor")?,
            max_volume_factor: db_fee_policy
                .surplus_max_volume_factor
                .context("missing surplus max volume factor")?,
        },
        database::fee_policies::FeePolicyKind::Volume => FeePolicy::Volume {
            factor: db_fee_policy
                .volume_factor
                .context("missing volume factor")?,
        },
        database::fee_policies::FeePolicyKind::PriceImprovement => {
            let reference = reference.context(format!(
                "missing price improvement quote for order '{order_uid:?}'"
            ))?;
            FeePolicy::PriceImprovement {
                factor: db_fee_policy
                    .price_improvement_factor
                    .context("missing price improvement factor")?,
                max_volume_factor: db_fee_policy
                    .price_improvement_max_volume_factor
                    .context("missing price improvement max volume factor")?,
                quote: reference.clone(),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        database::fee_policies::{FeePolicy, FeePolicyKind},
    };

    #[test]
    fn price_improvement_fees_measure_against_the_quote_after_volume_fees() {
        // The network fee is 10 sell atoms, 20 buy atoms at the quote's price.
        let quote = database::orders::Quote {
            sell_amount: 1_000.into(),
            buy_amount: 2_000.into(),
            gas_amount: 5.,
            gas_price: 2.,
            sell_token_price: 1.,
            ..Default::default()
        };
        let row = |kind, volume_factor| FeePolicy {
            auction_id: 1,
            order_uid: Default::default(),
            kind,
            surplus_factor: None,
            surplus_max_volume_factor: None,
            volume_factor,
            price_improvement_factor: None,
            price_improvement_max_volume_factor: None,
            origin: None,
        };
        let volume = row(FeePolicyKind::Volume, Some(0.1));
        let price_improvement = row(FeePolicyKind::PriceImprovement, None);
        let amounts = |policies: &[FeePolicy], kind| {
            let reference = price_improvement_reference(policies, &quote, kind).unwrap();
            [reference.sell_amount, reference.buy_amount, reference.fee].map(|a| a.to::<u64>())
        };

        let policies = [volume.clone(), price_improvement.clone()];
        assert_eq!(amounts(&policies, OrderKind::Sell), [1_000, 1_782, 0]);
        assert_eq!(amounts(&policies, OrderKind::Buy), [1_111, 2_000, 0]);
        // The order of older auctions, which used the plain quote.
        let policies = [price_improvement, volume];
        assert_eq!(amounts(&policies, OrderKind::Sell), [1_000, 2_000, 10]);
    }
}
