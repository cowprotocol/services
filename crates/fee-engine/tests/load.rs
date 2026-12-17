//! The rules file loader through its public API only.

use {
    alloy_primitives::{Address, U256, address},
    chain::Chain,
    chrono::Utc,
    fee_engine::{
        AppData,
        CompileError,
        Fee,
        FeeFactor,
        Field,
        LoadError,
        Match,
        OrderView,
        PartnerFee,
        RuleSet,
        RulesToml,
        load_rules_from_str,
        load_rules_toml,
    },
    model::order::{Order, OrderData},
};

/// The mainnet policy as rules, with short token lists.
const RULES: &str = include_str!("mainnet.toml");

const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("0xdAC17F958D2ee523a2206206994597C13D831ec7");
const WETH: Address = address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const STETH: Address = address!("0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84");

fn order(sell: Address, buy: Address) -> Order {
    Order {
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

/// One `[[rule]]` table.
fn rule(name: &str, when: &str, fee: &str) -> String {
    format!("[[rule]]\nname = '{name}'\nwhen = '{when}'\nfee = '{fee}'\n")
}

#[test]
fn mainnet_sample_loads_in_file_order() {
    let rules = load_rules_from_str(RULES).unwrap();
    let names: Vec<_> = rules.rules().iter().map(|rule| rule.name()).collect();
    assert_eq!(
        names,
        [
            "JIT makers pay no protocol fee",
            "Same token (incl. WETH -> ETH): no volume fee",
            "Wait for CoW: no volume fee",
            "Stablecoin bucket: 0.3 bps",
            "ETH-correlated bucket: 0.3 bps",
            "Default: 2 bps",
        ]
    );
}

#[test]
fn mainnet_sample_lists_reach_the_rules() {
    let rules = load_rules_from_str(RULES).unwrap();
    let evaluator = rules.evaluator(Utc::now());

    let mut evaluation = evaluator.evaluate(OrderView {
        order: &order(USDC, USDT),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
        volatility_bps: None,
    });
    let Match { rule, fees } = evaluation.next().unwrap();
    assert!(evaluation.skipped.is_empty());
    assert_eq!(rule.name(), "Stablecoin bucket: 0.3 bps");
    assert!(matches!(
        fees[..],
        [Fee::Surplus { .. }, Fee::Volume { factor }] if factor == FeeFactor::try_from(0.00003).unwrap()
    ));

    let mut quoted = order(USDC, USDT);
    quoted.metadata.quote = Some(Default::default());
    let mut evaluation = evaluator.evaluate(OrderView {
        order: &quoted,
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: true,
        canonical_batches: false,
        native_prices: Default::default(),
        volatility_bps: None,
    });
    let Match { fees, .. } = evaluation.next().unwrap();
    assert!(matches!(
        fees[..],
        [Fee::PriceImprovement { .. }, Fee::Volume { .. }]
    ));

    let mut evaluation = evaluator.evaluate(OrderView {
        order: &order(WETH, USDC),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
        volatility_bps: None,
    });
    let Match { rule, .. } = evaluation.next().unwrap();
    assert_eq!(rule.name(), "Default: 2 bps");
}

#[test]
fn mainnet_sample_waives_only_the_volume_fee_of_wait_for_cow_orders_in_canonical_batches() {
    let rules = load_rules_from_str(RULES).unwrap();
    let evaluator = rules.evaluator(Utc::now());
    let fees = |sell, buy, wait_for_cow, canonical_batches| {
        let mut order = order(sell, buy);
        order.metadata.wait_for_cow = wait_for_cow;
        let mut evaluation = evaluator.evaluate(OrderView {
            order: &order,
            app_data: &AppData::default(),
            partner_fees: &[],
            in_market: false,
            canonical_batches,
            native_prices: Default::default(),
            volatility_bps: None,
        });
        let fees = evaluation.next().unwrap().fees;
        assert!(evaluation.skipped.is_empty());
        fees
    };
    let factor = |value: f64| FeeFactor::try_from(value).unwrap();
    let surplus = Fee::Surplus {
        factor: factor(0.5),
        max_volume_factor: factor(0.0098),
    };
    let volume = |value| Fee::Volume {
        factor: factor(value),
    };

    for (sell, buy, regular) in [
        (USDC, USDT, vec![surplus, volume(0.00003)]),
        (WETH, STETH, vec![surplus, volume(0.00003)]),
        (WETH, USDC, vec![surplus, volume(0.0002)]),
        (WETH, WETH, vec![surplus]),
    ] {
        for canonical_batches in [false, true] {
            assert_eq!(
                fees(sell, buy, false, canonical_batches),
                regular,
                "{sell} -> {buy}"
            );
        }
        assert_eq!(fees(sell, buy, true, false), regular, "{sell} -> {buy}");
        assert_eq!(fees(sell, buy, true, true), [surplus], "{sell} -> {buy}");
    }
}

/// The partner fees of an order asking for one 2% volume fee, under `source`.
fn partner_fee_under(source: &str) -> Vec<Fee> {
    load_rules_from_str(source)
        .unwrap()
        .evaluator(Utc::now())
        .evaluate(OrderView {
            order: &order(WETH, USDC),
            app_data: &AppData::default(),
            partner_fees: &[PartnerFee::Volume { bps: 200 }],
            in_market: false,
            canonical_batches: false,
            native_prices: Default::default(),
            volatility_bps: None,
        })
        .partner_fees
        .clone()
}

#[test]
fn partner_fee_cap_is_in_bps_and_none_without_the_table() {
    let volume = |bps: f64| Fee::Volume {
        factor: (bps / 10_000.).try_into().unwrap(),
    };
    assert_eq!(partner_fee_under(""), []);
    assert_eq!(
        partner_fee_under("[partner-fees]\nmax-volume-bps = 50"),
        [volume(50.)]
    );
}

#[test]
fn empty_file_has_no_rules() {
    assert!(load_rules_from_str("").unwrap().rules().is_empty());
}

#[test]
fn loads_the_tables_of_a_host_config() {
    let mut config: toml::Table = toml::from_str(RULES).unwrap();
    let tables = RulesToml {
        lists: config.remove("lists"),
        rules: config.remove("rule"),
        partner_fees: config.remove("partner-fees"),
    };
    let names = |rules: RuleSet| -> Vec<String> {
        rules
            .rules()
            .iter()
            .map(|rule| rule.name().to_owned())
            .collect()
    };
    let (rules, dropped) = load_rules_toml(tables.clone(), Chain::Mainnet).unwrap();
    assert!(dropped.is_empty());
    assert_eq!(
        rules.max_partner_fee(),
        Some(FeeFactor::try_from(0.05).unwrap())
    );
    assert_eq!(names(rules), names(load_rules_from_str(RULES).unwrap()));

    assert!(
        load_rules_toml(RulesToml::default(), Chain::Mainnet)
            .unwrap()
            .0
            .rules()
            .is_empty()
    );
    let lists_only = RulesToml {
        rules: None,
        ..tables
    };
    assert!(
        load_rules_toml(lists_only, Chain::Mainnet)
            .unwrap()
            .0
            .rules()
            .is_empty()
    );
}

#[test]
fn a_host_list_reaches_the_rules_and_may_not_be_defined() {
    let rule = "[[rule]]\nname = 'x'\nwhen = 'order.sellToken in host_tokens'\nfee = 'volume(1)'";
    let mut tables = RulesToml {
        rules: toml::from_str::<toml::Table>(rule).unwrap().remove("rule"),
        ..Default::default()
    };
    assert!(load_rules_toml(tables.clone(), Chain::Mainnet).is_err());
    tables.add_host_list("host_tokens", [USDC]).unwrap();
    let (rules, _) = load_rules_toml(tables.clone(), Chain::Mainnet).unwrap();
    let mut evaluation = rules.evaluator(Utc::now()).evaluate(OrderView {
        order: &order(USDC, USDT),
        app_data: &AppData::default(),
        partner_fees: &[],
        in_market: false,
        canonical_batches: false,
        native_prices: Default::default(),
        volatility_bps: None,
    });
    assert!(evaluation.next().is_some());
    assert!(matches!(
        tables.add_host_list("host_tokens", [USDC]),
        Err(LoadError::Rules(CompileError::ReservedList { name })) if name == "host_tokens"
    ));
}

#[test]
fn the_host_chain_drops_the_rules_for_other_chains_before_they_compile() {
    // The rule for Base does not compile, so only a host on Base refuses it.
    let source = "[[rule]]\nname = 'Base'\nwhen = 'true'\nfee = 'volume('\nspecific-to = \
                  ['base']\n[[rule]]\nname = 'Default'\nwhen = 'true'\nfee = 'volume(2)'";
    let load = |chain| {
        let tables = RulesToml {
            rules: toml::from_str::<toml::Table>(source)
                .unwrap()
                .remove("rule"),
            ..Default::default()
        };
        load_rules_toml(tables, chain)
    };
    let (rules, dropped) = load(Chain::Mainnet).unwrap();
    let names: Vec<_> = rules.rules().iter().map(|rule| rule.name()).collect();
    assert_eq!(names, ["Default"]);
    let dropped: Vec<_> = dropped.iter().map(|rule| rule.name.as_str()).collect();
    assert_eq!(dropped, ["Base"]);
    assert!(matches!(
        load(Chain::Base),
        Err(LoadError::Rules(CompileError::Expression { .. }))
    ));

    let empty = "[[rule]]\nname = 'x'\nwhen = 'true'\nfee = 'volume(1)'\nspecific-to = []";
    assert!(matches!(
        load_rules_from_str(empty),
        Err(LoadError::Toml(_))
    ));
    let tables = RulesToml {
        rules: toml::from_str::<toml::Table>(empty).unwrap().remove("rule"),
        ..Default::default()
    };
    assert!(matches!(
        load_rules_toml(tables, Chain::Mainnet),
        Err(LoadError::MalformedRule { number: 1, .. })
    ));
}

#[test]
fn refuses_bad_host_config_tables() {
    let error = |source: &str| {
        let mut config: toml::Table = toml::from_str(source).unwrap();
        load_rules_toml(
            RulesToml {
                lists: config.remove("lists"),
                rules: config.remove("rule"),
                partner_fees: config.remove("partner-fees"),
            },
            Chain::Mainnet,
        )
        .unwrap_err()
    };
    let fine = rule("x", "true", "no_fee()");

    assert!(matches!(error("lists = []"), LoadError::Toml(_)));
    assert!(matches!(error("rule = 1"), LoadError::Toml(_)));
    assert!(matches!(
        error("[partner-fees]\nmax-volume-bps = 10000"),
        LoadError::Toml(_)
    ));
    assert!(matches!(
        error(&(fine.clone() + "[[rule]]\nname = 'y'\nwhen = 'true'\n")),
        LoadError::MalformedRule { number: 2, .. }
    ));
    assert!(matches!(
        error(&(fine.clone() + &rule("y", "true", "no_fee()") + "extra = 1\n")),
        LoadError::MalformedRule { number: 2, .. }
    ));
    for empty in ["", " "] {
        for definition in [
            rule(empty, "true", "no_fee()"),
            rule("y", empty, "no_fee()"),
            rule("y", "true", empty),
        ] {
            assert!(matches!(
                error(&(fine.clone() + &definition)),
                LoadError::MalformedRule { number: 2, .. }
            ));
        }
    }
    assert!(matches!(
        error(&rule("x", "order.sellToken in", "no_fee()")),
        LoadError::Rules(CompileError::Expression {
            field: Field::When,
            ..
        })
    ));
    assert!(matches!(
        error(&(fine.clone() + &fine)),
        LoadError::Rules(CompileError::DuplicateRule { .. })
    ));
    assert!(matches!(
        error(&rule("x", "false", "volume(0.001)")),
        LoadError::SampleOrder(_)
    ));
    assert_eq!(
        error(&(fine.clone() + "[[rule]]\nname = 'y'\nwhen = 'true'\n"))
            .to_string()
            .trim_end(),
        "rule number 2 is malformed: missing field `fee`"
    );
}

#[test]
fn refuses_bad_files() {
    let error = |source: &str| load_rules_from_str(source).unwrap_err();

    assert!(matches!(error("[lists"), LoadError::Toml(_)));
    assert!(matches!(error("[caps]\nvolume = 1"), LoadError::Toml(_)));
    for partner_fees in [
        "[partner-fees]",
        "[partner-fees]\nmax = 1",
        "[partner-fees]\nmax-volume-bps = 10000",
        "[partner-fees]\nmax-volume-bps = -1",
        "[partner-fees]\nmax-volume-bps = 0.001",
    ] {
        assert!(
            matches!(error(partner_fees), LoadError::Toml(_)),
            "{partner_fees}"
        );
    }
    assert!(matches!(
        error(&(rule("x", "true", "no_fee()") + "extra = 1\n")),
        LoadError::Toml(_)
    ));
    assert!(matches!(
        error("[[rule]]\nname = 'x'\nwhen = 'true'\n"),
        LoadError::Toml(_)
    ));
    assert!(matches!(
        error(&rule("x", "order.sellToken in", "no_fee()")),
        LoadError::Rules(CompileError::Expression {
            field: Field::When,
            ..
        })
    ));
    assert!(matches!(
        error(&(rule("x", "true", "no_fee()") + &rule("x", "true", "no_fee()"))),
        LoadError::Rules(CompileError::DuplicateRule { .. })
    ));
    for empty in ["", " "] {
        for definition in [
            rule(empty, "true", "no_fee()"),
            rule("x", empty, "no_fee()"),
            rule("x", "true", empty),
        ] {
            assert!(matches!(error(&definition), LoadError::Toml(_)));
        }
    }
    assert!(matches!(
        error("[lists]\norder = []"),
        LoadError::Rules(CompileError::ReservedList { .. })
    ));
    let sample_order_error =
        error(&(rule("x", "false", "volume(0.001)") + &rule("y", "order.sellAmount", "no_fee()")));
    assert_eq!(
        sample_order_error.to_string(),
        "rule `x`: `fee` `volume` argument `bps` = 0.001 is finer than the fee precision (1e-6 of \
         the volume) on a sample order; rule `y`: `when` returned float, not a bool on a sample \
         order"
    );
    let LoadError::SampleOrder(errors) = sample_order_error else {
        panic!("expected a sample order error");
    };
    let failed: Vec<_> = errors
        .iter()
        .map(|error| (error.rule.as_str(), error.field))
        .collect();
    assert_eq!(failed, [("x", Field::Fee), ("y", Field::When)]);
}
