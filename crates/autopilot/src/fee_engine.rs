//! The autopilot's fee policies from the rules of `[fee-engine]`.

use {
    crate::{
        boundary,
        domain::{
            self,
            auction::order::Side,
            fee::{Origin, Policy, PolicyWithOrigin, Quote, reference_quote},
        },
    },
    alloy::primitives::Address,
    chain::Chain,
    chrono::{DateTime, Utc},
    configs::{fee_engine::FeeEngineConfig, fee_factor::FeeFactor},
    fee_engine::{Evaluation, Fee, Match, NativePrices, RuleSet, Skipped},
    shared::fee_engine::{UsdReferenceToken, load_host_rules},
    std::collections::BTreeMap,
};

/// The list the autopilot sets to the configured surplus capturing JIT order
/// owners.
const JIT_OWNERS: &str = "jit_owners";

/// The rules of `[fee-engine]` as a source of fee policies. It evaluates them
/// for each order it is given: the fees of the first rule that matches and the
/// order's capped partner fees.
pub struct FeeEngineFees {
    rules: RuleSet,
    canonical_batches: bool,
    usd_reference_token: UsdReferenceToken,
}

impl FeeEngineFees {
    /// Loads the rules of `[fee-engine]` for `chain`, with the lists
    /// `wrapped_native` and `jit_owners` added, which the section may not set.
    /// `usd_reference_token` is the token of the section. `canonical_batches`
    /// tells whether the autopilot runs canonical batches.
    pub fn new(
        config: &FeeEngineConfig,
        usd_reference_token: UsdReferenceToken,
        chain: Chain,
        native_token: Address,
        surplus_capturing_jit_order_owners: &[Address],
        canonical_batches: bool,
    ) -> anyhow::Result<Self> {
        let rules = load_host_rules(
            config,
            chain,
            native_token,
            &[(JIT_OWNERS, surplus_capturing_jit_order_owners)],
        )?;
        Ok(Self {
            rules,
            canonical_batches,
            usd_reference_token,
        })
    }

    pub fn usd_reference_token(&self) -> UsdReferenceToken {
        self.usd_reference_token
    }

    fn evaluate(
        &self,
        order: &boundary::Order,
        in_market: bool,
        native_prices: NativePrices,
        now: DateTime<Utc>,
    ) -> Evaluation<'_> {
        // TODO: keep the parsed documents by their hash; the parse is about
        // 1 µs per order, a quarter of the evaluation.
        // An order without a document that parses has no partner fee.
        let app_data = order
            .metadata
            .full_app_data
            .as_deref()
            .and_then(|document| {
                let protocol = app_data::parse(document.as_bytes()).ok()?;
                let app_code = app_data::app_code(document.as_bytes());
                Some(shared::fee_engine::app_data(&protocol, app_code))
            })
            .unwrap_or_default();
        self.rules.evaluator(now).evaluate(fee_engine::OrderView {
            order,
            app_data: &app_data,
            partner_fees: &app_data.partner_fees,
            in_market,
            canonical_batches: self.canonical_batches,
            native_prices,
            volatility_bps: None,
        })
    }

    /// The fee policies of an order in an auction, in application order, and
    /// the rules that the evaluation skipped. `native_prices` are the
    /// auction's prices of the order's tokens and of USD.
    pub fn auction_fees(
        &self,
        order: &boundary::Order,
        quote: Option<&domain::Quote>,
        native_prices: NativePrices,
        now: DateTime<Utc>,
    ) -> (Vec<PolicyWithOrigin>, Vec<Skipped<'_>>) {
        let quote = reference_quote(order, quote);
        let in_market = !boundary::is_order_outside_market_price(
            &order.into(),
            &(&quote).into(),
            order.data.kind,
        );
        let mut evaluation = self.evaluate(order, in_market, native_prices, now);
        // The engine charges only the first match.
        let matched = evaluation.next();
        evaluation.count_skipped();
        let policies = policies(
            matched.as_ref(),
            &evaluation.partner_fees,
            &quote,
            order.data.kind.into(),
        );
        (policies, std::mem::take(&mut evaluation.skipped))
    }
}

/// Logs one warning for each rule and error, with the number of skips.
pub fn warn_skipped_rules<'r>(skipped: impl IntoIterator<Item = Skipped<'r>>) {
    for (skipped, count) in group_skipped(skipped) {
        tracing::warn!(count, skipped, "fee engine skipped a rule");
    }
}

/// The number of skips for each rule and error.
fn group_skipped<'r>(skipped: impl IntoIterator<Item = Skipped<'r>>) -> BTreeMap<String, u64> {
    let mut groups = BTreeMap::new();
    for skipped in skipped {
        *groups.entry(skipped.to_string()).or_default() += 1;
    }
    groups
}

/// The fees of the rule that matched and the partner fees, in application
/// order: the volume fees, then the surplus and price improvement fees, each
/// group with the protocol's fees first. All price improvement fees then share
/// one reference, `quote` after the volume fees.
fn policies(
    matched: Option<&Match>,
    partner_fees: &[Fee],
    quote: &domain::Quote,
    side: Side,
) -> Vec<PolicyWithOrigin> {
    let protocol_fees = matched
        .map(|matched| matched.fees.as_slice())
        .unwrap_or_default();
    let mut fees: Vec<_> = protocol_fees
        .iter()
        .map(|fee| (*fee, Origin::Protocol))
        .chain(partner_fees.iter().map(|fee| (*fee, Origin::Partner)))
        .collect();
    // The accounting finds the recipient of a partner fee by its position among
    // the partner fees of its kind, so the sort has to be stable.
    fees.sort_by_key(|(fee, _)| volume_factor(fee).is_none());
    let reference = Quote::from_domain(quote)
        .after_volume_fees(side, fees.iter().map(|(fee, _)| volume_factor(fee)));
    fees.into_iter()
        .map(|(fee, origin)| PolicyWithOrigin {
            policy: policy(fee, reference),
            origin,
        })
        .collect()
}

fn volume_factor(fee: &Fee) -> Option<f64> {
    match fee {
        Fee::Volume { factor } => Some(factor.to_f64()),
        Fee::Surplus { .. } | Fee::PriceImprovement { .. } => None,
    }
}

/// `reference` is what a price improvement fee measures against.
fn policy(fee: Fee, reference: Quote) -> Policy {
    let convert = |factor: fee_engine::FeeFactor| FeeFactor::new(factor.to_f64());
    match fee {
        Fee::Volume { factor } => Policy::Volume {
            factor: convert(factor),
        },
        Fee::Surplus {
            factor,
            max_volume_factor,
        } => Policy::Surplus {
            factor: convert(factor),
            max_volume_factor: convert(max_volume_factor),
        },
        Fee::PriceImprovement {
            factor,
            max_volume_factor,
        } => Policy::PriceImprovement {
            factor: convert(factor),
            max_volume_factor: convert(max_volume_factor),
            quote: reference,
        },
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        alloy::primitives::{U256, address},
        model::order::{BUY_ETH_ADDRESS, OrderData, OrderKind, OrderMetadata},
    };

    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    const STETH: Address = address!("ae7ab96520de3a18e5e111b5eaab095312d7fe84");
    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");
    const JIT_OWNER: Address = address!("1111111111111111111111111111111111111111");

    /// The rules the way prod configures them: a list and a rule per bucket.
    const RULES: &str = r#"
usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"

[partner-fees]
max-volume-bps = 500

[lists]
stablecoins = ["0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "0xdac17f958d2ee523a2206206994597c13d831ec7"]
eth_correlated = ["0xae7ab96520de3a18e5e111b5eaab095312d7fe84", "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"]

[[rule]]
name = "JIT owners: no protocol fee"
when = "order.owner in jit_owners"
fee = "no_fee()"

[[rule]]
name = "Same token (incl. wrapped native -> native): no volume fee"
when = 'order.sellToken == order.buyToken || (order.sellToken in wrapped_native && order.buyToken == "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")'
fee = "order.inMarket ? price_improvement(50, 98) : surplus(50, 98)"

[[rule]]
name = "Wait for CoW: no volume fee"
when = "order.waitForCow"
fee = "order.inMarket ? price_improvement(50, 98) : surplus(50, 98)"

[[rule]]
name = "Stablecoins: 0.3 bps"
when = "order.sellToken in stablecoins && order.buyToken in stablecoins"
fee = "[order.inMarket ? price_improvement(50, 98) : surplus(50, 98), volume(0.3)]"

[[rule]]
name = "ETH-correlated: 0.3 bps"
when = "order.sellToken in eth_correlated && order.buyToken in eth_correlated"
fee = "[order.inMarket ? price_improvement(50, 98) : surplus(50, 98), volume(0.3)]"

[[rule]]
name = "Default: 2 bps"
when = "true"
fee = "[order.inMarket ? price_improvement(50, 98) : surplus(50, 98), volume(2)]"
"#;

    fn factor(value: f64) -> FeeFactor {
        FeeFactor::try_from(value).unwrap()
    }

    const USDC_REFERENCE: UsdReferenceToken = UsdReferenceToken {
        address: USDC,
        decimals: 6,
    };

    fn engine() -> FeeEngineFees {
        FeeEngineFees::new(
            &toml::from_str(RULES).unwrap(),
            USDC_REFERENCE,
            Chain::Mainnet,
            WETH,
            &[JIT_OWNER],
            false,
        )
        .unwrap()
    }

    /// Sells 1000 `sell_token` for 900 `buy_token` or more.
    fn order(sell_token: Address, buy_token: Address, document: Option<&str>) -> boundary::Order {
        boundary::Order {
            data: OrderData {
                sell_token,
                buy_token,
                sell_amount: U256::from(1000),
                buy_amount: U256::from(900),
                kind: OrderKind::Sell,
                ..Default::default()
            },
            metadata: OrderMetadata {
                full_app_data: document.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A quote that buys `buy_amount` for the 1000 sold of `order`.
    fn quote(buy_amount: u64) -> domain::Quote {
        domain::Quote {
            sell_amount: U256::from(1000).into(),
            buy_amount: U256::from(buy_amount).into(),
            ..Default::default()
        }
    }

    fn volume(value: f64, origin: Origin) -> PolicyWithOrigin {
        PolicyWithOrigin {
            policy: Policy::Volume {
                factor: factor(value),
            },
            origin,
        }
    }

    fn surplus() -> PolicyWithOrigin {
        PolicyWithOrigin {
            policy: Policy::Surplus {
                factor: factor(0.5),
                max_volume_factor: factor(0.0098),
            },
            origin: Origin::Protocol,
        }
    }

    fn price_improvement(quote: &domain::Quote) -> PolicyWithOrigin {
        PolicyWithOrigin {
            policy: Policy::PriceImprovement {
                factor: factor(0.5),
                max_volume_factor: factor(0.0098),
                quote: Quote::from_domain(quote),
            },
            origin: Origin::Protocol,
        }
    }

    const VOLUME_PARTNER_FEES: &str = r#"{"appCode": "CoW Swap", "metadata": {"partnerFee": [
        {"recipient": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "volumeBps": 400},
        {"recipient": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "volumeBps": 300}
    ]}}"#;

    #[test]
    fn the_quote_decides_between_price_improvement_and_surplus() {
        let engine = engine();
        let order = order(USDC, WETH, None);
        let fees = |quote: Option<&domain::Quote>| {
            engine
                .auction_fees(&order, quote, Default::default(), Utc::now())
                .0
        };
        // The order is inside the market price of the first quote only.
        let (inside, outside) = (quote(2000), quote(500));
        assert_eq!(
            fees(Some(&inside)),
            [volume(0.0002, Origin::Protocol), price_improvement(&inside)]
        );
        assert_eq!(
            fees(Some(&outside)),
            [volume(0.0002, Origin::Protocol), surplus()]
        );
        assert_eq!(fees(None), [volume(0.0002, Origin::Protocol), surplus()]);
    }

    #[test]
    fn the_first_rule_that_matches_decides_the_volume_fee() {
        let engine = engine();
        let fees = |sell, buy| {
            engine
                .auction_fees(
                    &order(sell, buy, None),
                    None,
                    Default::default(),
                    Utc::now(),
                )
                .0
        };
        let bucket = [volume(0.00003, Origin::Protocol), surplus()];
        assert_eq!(fees(USDC, USDT), bucket);
        assert_eq!(fees(WETH, STETH), bucket);
        assert_eq!(fees(STETH, BUY_ETH_ADDRESS), bucket);
        assert_eq!(fees(USDC, USDC), [surplus()]);
        assert_eq!(fees(WETH, BUY_ETH_ADDRESS), [surplus()]);
        assert_eq!(
            fees(USDC, WETH),
            [volume(0.0002, Origin::Protocol), surplus()]
        );
    }

    #[test]
    fn partner_volume_fees_share_the_cap() {
        let order = order(USDC, WETH, Some(VOLUME_PARTNER_FEES));
        assert_eq!(
            engine()
                .auction_fees(&order, Some(&quote(2000)), Default::default(), Utc::now())
                .0,
            [
                volume(0.0002, Origin::Protocol),
                volume(0.04, Origin::Partner),
                // What the 5% cap leaves after the 4%.
                volume(0.009615384615384616, Origin::Partner),
                // 2000 less 4% is 1920, less 0.96% is 1902.
                price_improvement(&quote(1902)),
            ]
        );
    }

    /// Whatever the order in the rule and in the app data, and with one
    /// reference for both price improvement fees: 2000 less the 1% volume fee.
    #[test]
    fn volume_fees_apply_before_price_improvement_fees() {
        let document = r#"{"appCode": "CoW Swap", "metadata": {"partnerFee": [
            {"recipient": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "priceImprovementBps": 9900, "maxVolumeBps": 100},
            {"recipient": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "volumeBps": 100}
        ]}}"#;
        let fees = engine()
            .auction_fees(
                &order(USDC, WETH, Some(document)),
                Some(&quote(2000)),
                Default::default(),
                Utc::now(),
            )
            .0;
        assert_eq!(
            fees,
            [
                volume(0.0002, Origin::Protocol),
                volume(0.01, Origin::Partner),
                price_improvement(&quote(1980)),
                PolicyWithOrigin {
                    policy: Policy::PriceImprovement {
                        factor: factor(0.99),
                        max_volume_factor: factor(0.01),
                        quote: Quote::from_domain(&quote(1980)),
                    },
                    origin: Origin::Partner,
                },
            ]
        );
    }

    #[test]
    fn an_order_without_a_document_that_parses_has_no_partner_fee() {
        let engine = engine();
        for document in [None, Some("{}"), Some("not a document")] {
            assert_eq!(
                engine
                    .auction_fees(
                        &order(USDC, WETH, document),
                        None,
                        Default::default(),
                        Utc::now()
                    )
                    .0,
                [volume(0.0002, Origin::Protocol), surplus()],
                "{document:?}"
            );
        }
    }

    #[test]
    fn a_skipped_rule_leaves_the_fees_to_the_next_match() {
        // The first rule fails on the order (sell amount 1000) only.
        let config = toml::from_str(
            r#"
usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"

[[rule]]
name = "x"
when = "order.sellAmount == 1000.0 ? order.missing == 1 : false"
fee = "volume(1)"

[[rule]]
name = "y"
when = "true"
fee = "volume(2)"
"#,
        )
        .unwrap();
        let engine =
            FeeEngineFees::new(&config, USDC_REFERENCE, Chain::Mainnet, WETH, &[], false).unwrap();
        let mut skipped = Vec::new();
        for _ in 0..2 {
            let (fees, skips) = engine.auction_fees(
                &order(USDC, WETH, None),
                None,
                Default::default(),
                Utc::now(),
            );
            assert_eq!(fees, [volume(0.0002, Origin::Protocol)]);
            skipped.extend(skips);
        }
        // The two skips of the same rule and error are one group.
        let groups: Vec<_> = group_skipped(skipped).into_iter().collect();
        assert!(matches!(&groups[..], [(rule, 2)] if rule.starts_with("rule `x`")));
    }

    #[test]
    fn rules_measure_auction_orders_by_their_volume() {
        let config = toml::from_str(
            r#"
usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"

[[rule]]
name = "Large: 1 bps"
when = "order.?volume.hasValue() && order.volume >= 100000.0"
fee = "volume(1)"
"#,
        )
        .unwrap();
        let engine =
            FeeEngineFees::new(&config, USDC_REFERENCE, Chain::Mainnet, WETH, &[], false).unwrap();
        // With ETH at 2,500 USD, one USD is 4e14 wei and one USDC atom
        // (1e-6 USD) is 4e8 wei.
        let native_prices = NativePrices {
            sell_token: Some(4e8),
            buy_token: None,
            usd: Some(4e14),
        };
        let fees = |usdc: u64| {
            let mut order = order(USDC, WETH, None);
            order.data.sell_amount = U256::from(usdc * 1_000_000);
            engine
                .auction_fees(&order, None, native_prices, Utc::now())
                .0
        };

        assert_eq!(fees(120_000), [volume(0.0001, Origin::Protocol)]);
        assert_eq!(fees(80_000), []);
    }

    #[test]
    fn no_rules_charge_no_fee() {
        let config =
            toml::from_str(r#"usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48""#)
                .unwrap();
        let engine =
            FeeEngineFees::new(&config, USDC_REFERENCE, Chain::Mainnet, WETH, &[], false).unwrap();
        let order = order(USDC, WETH, Some(VOLUME_PARTNER_FEES));
        assert_eq!(
            engine
                .auction_fees(&order, None, Default::default(), Utc::now())
                .0,
            []
        );
    }

    #[test]
    fn rules_must_load() {
        let broken = toml::from_str(
            r#"
usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"

[[rule]]
name = "x"
when = "true"
fee = "volume("
"#,
        )
        .unwrap();
        assert!(
            FeeEngineFees::new(&broken, USDC_REFERENCE, Chain::Mainnet, WETH, &[], false).is_err()
        );
    }

    #[test]
    fn jit_owners_pay_only_partner_fees() {
        let mut order = order(USDC, WETH, Some(VOLUME_PARTNER_FEES));
        order.metadata.owner = JIT_OWNER;
        assert_eq!(
            engine()
                .auction_fees(&order, None, Default::default(), Utc::now())
                .0,
            [
                volume(0.04, Origin::Partner),
                volume(0.009615384615384616, Origin::Partner),
            ]
        );
    }

    #[test]
    fn wait_for_cow_orders_skip_the_volume_fee_only_with_canonical_batches() {
        let mut order = order(USDC, WETH, Some(VOLUME_PARTNER_FEES));
        order.metadata.wait_for_cow = true;
        let fees = |canonical_batches| {
            FeeEngineFees::new(
                &toml::from_str(RULES).unwrap(),
                USDC_REFERENCE,
                Chain::Mainnet,
                WETH,
                &[JIT_OWNER],
                canonical_batches,
            )
            .unwrap()
            .auction_fees(&order, None, Default::default(), Utc::now())
            .0
        };
        assert_eq!(
            fees(true),
            [
                volume(0.04, Origin::Partner),
                volume(0.009615384615384616, Origin::Partner),
                surplus(),
            ]
        );
        assert_eq!(
            fees(false),
            [
                volume(0.0002, Origin::Protocol),
                volume(0.04, Origin::Partner),
                volume(0.009615384615384616, Origin::Partner),
                surplus(),
            ]
        );
    }
}
