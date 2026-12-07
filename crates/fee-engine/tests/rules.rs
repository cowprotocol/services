//! The engine through its public API only.

use {
    alloy_primitives::{Address, U256, address},
    chrono::{TimeZone, Utc},
    fee_engine::{
        AppData,
        Evaluation,
        Fee,
        FeeFactor,
        Match,
        OrderView,
        RuleDefinition,
        RuleSet,
        RuleSetDefinition,
    },
    model::order::{Order, OrderData, OrderMetadata},
    std::collections::BTreeMap,
};

const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const MAKER: Address = address!("0x1111111111111111111111111111111111111111");

fn rule(name: &str, when: &str, fee: &str) -> RuleDefinition {
    RuleDefinition {
        name: name.to_owned(),
        when: when.to_owned(),
        fee: fee.to_owned(),
        specific_to: Vec::new(),
    }
}

fn rules() -> RuleSet {
    let definitions = vec![
        rule("JIT makers", "order.owner in jit_makers", "no_fee()"),
        rule(
            "Stablecoin launch month",
            r#"order.sellToken in stablecoins && order.buyToken in stablecoins && now < timestamp("2026-12-01T00:00:00Z")"#,
            "volume(1)",
        ),
        rule(
            "Stablecoin swaps",
            "order.sellToken in stablecoins && order.buyToken in stablecoins",
            "volume(10)",
        ),
        rule("Default", "true", "surplus(50, 100)"),
    ];
    let lists = BTreeMap::from([
        (
            "stablecoins".to_owned(),
            vec![USDC.to_string(), USDT.to_string()],
        ),
        ("jit_makers".to_owned(), vec![MAKER.to_string()]),
    ]);
    RuleSet::new(RuleSetDefinition {
        lists,
        rules: definitions,
        ..Default::default()
    })
    .unwrap()
}

fn order(owner: Address, sell: Address, buy: Address) -> Order {
    Order {
        metadata: OrderMetadata {
            owner,
            ..Default::default()
        },
        data: OrderData {
            sell_token: sell,
            buy_token: buy,
            sell_amount: U256::from(1_000_000u64),
            buy_amount: U256::from(900_000u64),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The names of the matched rules, and the fees of the first.
fn matched(evaluation: Evaluation<'_>) -> (Vec<String>, Vec<Fee>) {
    let names = evaluation
        .matched
        .iter()
        .map(|Match { rule, .. }| rule.name().to_owned())
        .collect();
    let Match { fees, .. } = evaluation
        .matched
        .into_iter()
        .next()
        .expect("expected a match");
    (names, fees)
}

#[test]
fn reports_the_matching_rules_per_order() {
    let rules = rules();
    let user = address!("0x2222222222222222222222222222222222222222");

    let before_launch = rules.evaluator(Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap());
    let (rule, fees) = matched(before_launch.evaluate(OrderView {
        order: &order(user, USDC, USDT),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
    }));
    assert_eq!(
        rule,
        ["Stablecoin launch month", "Stablecoin swaps", "Default"]
    );
    assert_eq!(
        fees,
        vec![Fee::Volume {
            factor: FeeFactor::try_from(0.0001).unwrap()
        }]
    );

    let after_launch = rules.evaluator(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
    let (rule, fees) = matched(after_launch.evaluate(OrderView {
        order: &order(user, USDC, USDT),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
    }));
    assert_eq!(rule, ["Stablecoin swaps", "Default"]);
    assert_eq!(
        fees,
        vec![Fee::Volume {
            factor: FeeFactor::try_from(0.001).unwrap()
        }]
    );

    let (rule, fees) = matched(after_launch.evaluate(OrderView {
        order: &order(user, WETH, USDT),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
    }));
    assert_eq!(rule, ["Default"]);
    assert_eq!(
        fees,
        vec![Fee::Surplus {
            factor: FeeFactor::try_from(0.5).unwrap(),
            max_volume_factor: FeeFactor::try_from(0.01).unwrap(),
        }]
    );

    let (rule, fees) = matched(after_launch.evaluate(OrderView {
        order: &order(MAKER, USDC, USDT),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
    }));
    assert_eq!(rule, ["JIT makers", "Stablecoin swaps", "Default"]);
    assert_eq!(fees, vec![]);
}

#[test]
fn no_matching_rule_means_no_fee() {
    let rules = RuleSet::new(RuleSetDefinition {
        rules: vec![rule("Sells only", r#"order.kind == "sell""#, "volume(1)")],
        ..Default::default()
    })
    .unwrap();
    let evaluator = rules.evaluator(Utc::now());
    assert!(
        evaluator
            .evaluate(OrderView {
                order: &Order::default(),
                app_data: &AppData::default(),
                partner_fees: &[],
                in_market: false,
                canonical_batches: false,
                native_prices: Default::default(),
            })
            .matched
            .is_empty()
    );
}

#[test]
fn rule_matches_the_integrator_of_the_order() {
    let rules = RuleSet::new(RuleSetDefinition {
        rules: vec![
            rule(
                "Acme",
                r#"has(order.integrator) && order.integrator == "Acme""#,
                "volume(1)",
            ),
            rule("Default", "true", "volume(2)"),
        ],
        ..Default::default()
    })
    .unwrap();
    rules.validate_on_sample_order().unwrap();
    let evaluator = rules.evaluator(Utc::now());
    let evaluate = |integrator: Option<&str>| {
        let mut order = Order::default();
        order.metadata.integrator = integrator.map(str::to_owned);
        let evaluation = evaluator.evaluate(OrderView {
            order: &order,
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
        });
        // An order without an integrator does not make the rule fail.
        assert!(evaluation.skipped.is_empty());
        matched(evaluation).0
    };
    assert_eq!(evaluate(Some("Acme")), ["Acme", "Default"]);
    assert_eq!(evaluate(Some("Other")), ["Default"]);
    assert_eq!(evaluate(None), ["Default"]);
}
