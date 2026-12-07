use {
    ::alloy::{
        primitives::{Address, U256},
        providers::Provider,
    },
    configs::{
        autopilot::{Configuration, solver::Solver},
        orderbook::order_validation::OrderValidationConfig,
        test_util::TestDefault,
    },
    database::fee_policies::FeePolicyOrigin,
    e2e::{assert_approximately_eq, setup::*},
    eth_domain_types::NonZeroU256,
    ethrpc::alloy::CallBuilderExt,
    model::{
        fee_policy::FeePolicy,
        order::{BUY_ETH_ADDRESS, Order, OrderCreation, OrderCreationAppData, OrderKind, OrderUid},
        quote::{
            OrderQuote,
            OrderQuoteRequest,
            OrderQuoteResponse,
            OrderQuoteSide,
            SellAmount,
            Validity,
        },
        signature::EcdsaSigningScheme,
    },
    number::units::EthUnit,
    reqwest::StatusCode,
    serde_json::json,
    shared::web3::Web3,
};

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_buy_order() {
    run_test(volume_fee_buy_order_test).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_buy_upcoming_future_order() {
    run_test(volume_fee_buy_order_upcoming_future_test).await;
}

#[tokio::test]
#[ignore]
async fn local_node_combined_protocol_fees() {
    run_test(combined_protocol_fees).await;
}

#[tokio::test]
#[ignore]
async fn local_node_surplus_partner_fee() {
    run_test(surplus_partner_fee).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_overrides() {
    run_test(volume_fee_overrides).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_dropped_on_same_token() {
    run_test(volume_fee_dropped_on_same_token).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_charged_on_same_token_when_enabled() {
    run_test(volume_fee_charged_on_same_token_when_enabled).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_by_order_volume() {
    run_test(volume_fee_by_order_volume).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_by_integrator() {
    run_test(volume_fee_by_integrator).await;
}

#[tokio::test]
#[ignore]
async fn local_node_volume_fee_dropped_on_wrapped_to_native_token() {
    run_test(volume_fee_dropped_on_wrapped_to_native_token).await;
}

async fn combined_protocol_fees(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;
    // In-market orders pay 30% of the price improvement, the others 30% of
    // the surplus, at most 90% of the volume. Partner fees take 2% at most.
    let fee_engine = fee_engine_config(
        onchain.contracts().usdc,
        r#"
[partner-fees]
max-volume-bps = 200

[[rule]]
name = "Default"
when = "true"
fee = "order.inMarket ? price_improvement(30, 9000) : surplus(30, 9000)"
"#,
    );
    let partner_fee_app_data = OrderCreationAppData::Full {
        full: json!({
            "version": "1.1.0",
            "metadata": {
                "partnerFee": {
                    "bps":1000,
                    "recipient": "0xb6BAd41ae76A11D10f7b0E664C5007b908bC77C9",
                }
            }
        })
        .to_string(),
    };

    let [solver] = onchain.make_solvers(200u64.eth()).await;
    let [trader] = onchain.make_accounts(200u64.eth()).await;
    let [
        limit_order_token,
        market_order_token,
        partner_fee_order_token,
    ] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(20u64.eth(), 20u64.eth())
        .await;

    for token in &[
        &limit_order_token,
        &market_order_token,
        &partner_fee_order_token,
    ] {
        token.mint(solver.address(), 1000u64.eth()).await;

        token
            .approve(
                *onchain.contracts().uniswap_v2_router.address(),
                1000u64.eth(),
            )
            .from(solver.address())
            .send_and_watch()
            .await
            .unwrap();

        token
            .approve(
                *onchain.contracts().uniswap_v2_router.address(),
                100u64.eth(),
            )
            .from(trader.address())
            .send_and_watch()
            .await
            .unwrap();
    }

    onchain
        .contracts()
        .weth
        .approve(onchain.contracts().allowance, 100u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(100u64.eth())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            200u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            Configuration {
                drivers: vec![Solver::test("test_solver", solver.address())],
                fee_engine,
                ..Configuration::test_no_drivers()
            },
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    tracing::info!("Acquiring quotes.");
    let quote_valid_to = model::time::now_in_epoch_seconds() + 300;
    let sell_amount = 10u64.eth();
    let [limit_quote_before, market_quote_before, partner_fee_quote] =
        futures::future::try_join_all(
            [
                &limit_order_token,
                &market_order_token,
                &partner_fee_order_token,
            ]
            .map(|token| {
                get_quote(
                    &services,
                    *onchain.contracts().weth.address(),
                    *token.address(),
                    OrderKind::Sell,
                    sell_amount,
                    quote_valid_to,
                )
            }),
        )
        .await
        .unwrap()
        .try_into()
        .expect("Expected exactly four elements");

    let market_price_improvement_order = OrderCreation {
        sell_amount,
        // to make sure the order is in-market
        buy_amount: market_quote_before.quote.buy_amount * U256::from(2) / U256::from(3),
        ..sell_order_from_quote(&market_quote_before)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let limit_surplus_order = OrderCreation {
        sell_amount,
        // to make sure the order is out-of-market
        buy_amount: limit_quote_before.quote.buy_amount * U256::from(3) / U256::from(2),
        ..sell_order_from_quote(&limit_quote_before)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let partner_fee_order = OrderCreation {
        sell_amount,
        // to make sure the order is out-of-market
        buy_amount: (partner_fee_quote.quote.buy_amount * U256::from(3) / U256::from(2)),
        app_data: partner_fee_app_data.clone(),
        ..sell_order_from_quote(&partner_fee_quote)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    tracing::info!("Rebalancing AMM pools for market & limit order.");
    onchain
        .mint_token_to_weth_uni_v2_pool(&market_order_token, 1000u64.eth())
        .await;
    onchain
        .mint_token_to_weth_uni_v2_pool(&limit_order_token, 1000u64.eth())
        .await;
    onchain
        .mint_token_to_weth_uni_v2_pool(&partner_fee_order_token, 1000u64.eth())
        .await;

    tracing::info!("Waiting for liquidity state to update");
    wait_for_condition(TIMEOUT, || async {
        // Mint blocks until we evict the cached liquidity and fetch the new
        // state.
        onchain.mint_block().await;
        let new_market_order_quote = get_quote(
            &services,
            *onchain.contracts().weth.address(),
            *market_order_token.address(),
            OrderKind::Sell,
            sell_amount,
            model::time::now_in_epoch_seconds() + 300,
        )
        .await
        .unwrap();
        // Only proceed with test once the quote changes significantly (2x) to
        // avoid progressing due to tiny fluctuations in gas price which
        // would lead to errors down the line.
        new_market_order_quote.quote.buy_amount
            > market_quote_before.quote.buy_amount * U256::from(2)
    })
    .await
    .expect("Timeout waiting for eviction of the cached liquidity");

    let [
        market_quote_after,
        limit_quote_after,
        partner_fee_quote_after,
    ] = futures::future::try_join_all(
        [
            &market_order_token,
            &limit_order_token,
            &partner_fee_order_token,
        ]
        .map(|token| {
            get_quote(
                &services,
                *onchain.contracts().weth.address(),
                *token.address(),
                OrderKind::Sell,
                sell_amount,
                quote_valid_to,
            )
        }),
    )
    .await
    .unwrap()
    .try_into()
    .expect("Expected exactly two elements");

    let [
        market_price_improvement_uid,
        limit_surplus_order_uid,
        partner_fee_order_uid,
    ] = futures::future::try_join_all(
        [
            &market_price_improvement_order,
            &limit_surplus_order,
            &partner_fee_order,
        ]
        .map(|order| services.create_order(order)),
    )
    .await
    .unwrap()
    .try_into()
    .expect("Expected exactly four elements");

    onchain.mint_block().await;

    tracing::info!("Waiting for orders to trade.");
    let metadata_updated = || async {
        onchain.mint_block().await;
        futures::future::join_all(
            [
                &market_price_improvement_uid,
                &limit_surplus_order_uid,
                &partner_fee_order_uid,
            ]
            .map(|uid| async {
                services
                    .get_order(uid)
                    .await
                    .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
            }),
        )
        .await
        .into_iter()
        .all(std::convert::identity)
    };
    wait_for_condition(TIMEOUT, metadata_updated)
        .await
        .expect("Timeout waiting for the orders to trade");

    tracing::info!("Checking executions...");
    let market_price_improvement_order = services
        .get_order(&market_price_improvement_uid)
        .await
        .unwrap();
    let market_executed_fee_in_buy_token =
        fee_in_buy_token(&market_price_improvement_order, &market_quote_after.quote);
    let market_quote_diff = market_quote_after
        .quote
        .buy_amount
        .saturating_sub(market_quote_before.quote.buy_amount);
    // see `market_price_improvement_policy.factor`, which is 0.3
    assert!(
        market_executed_fee_in_buy_token >= (market_quote_diff * U256::from(3) / U256::from(10))
    );

    let partner_fee_order = services.get_order(&partner_fee_order_uid).await.unwrap();
    let partner_fee_executed_fee_in_buy_token =
        fee_in_buy_token(&partner_fee_order, &partner_fee_quote_after.quote);
    assert!(
        // see `max-volume-bps` in the `[partner-fees]` table of the autopilot's
        // rules, which is 2%
        partner_fee_executed_fee_in_buy_token
            >= (partner_fee_quote.quote.buy_amount * U256::from(2) / U256::from(100))
    );
    let limit_quote_diff = partner_fee_quote_after
        .quote
        .buy_amount
        .saturating_sub(partner_fee_order.data.buy_amount);
    // see `limit_surplus_policy.factor`, which is 0.3
    assert!(
        partner_fee_executed_fee_in_buy_token
            >= (limit_quote_diff * U256::from(3) / U256::from(10))
    );

    let limit_surplus_order = services.get_order(&limit_surplus_order_uid).await.unwrap();
    let limit_executed_fee_in_buy_token =
        fee_in_buy_token(&limit_surplus_order, &limit_quote_after.quote);
    let limit_quote_diff = limit_quote_after
        .quote
        .buy_amount
        .saturating_sub(limit_surplus_order.data.buy_amount);
    // see `limit_surplus_policy.factor`, which is 0.3
    assert!(limit_executed_fee_in_buy_token >= (limit_quote_diff * U256::from(3) / U256::from(10)));

    let [
        market_order_token_balance,
        limit_order_token_balance,
        partner_fee_order_token_balance,
    ] = futures::future::try_join_all(
        [
            &market_order_token,
            &limit_order_token,
            &partner_fee_order_token,
        ]
        .map(|token| async {
            token
                .balanceOf(*onchain.contracts().gp_settlement.address())
                .call()
                .await
        }),
    )
    .await
    .unwrap()
    .try_into()
    .expect("Expected exactly four elements");
    assert_approximately_eq!(market_executed_fee_in_buy_token, market_order_token_balance);
    assert_approximately_eq!(limit_executed_fee_in_buy_token, limit_order_token_balance);
    assert_approximately_eq!(
        partner_fee_executed_fee_in_buy_token,
        partner_fee_order_token_balance
    );

    tracing::info!("Checking stored fee policy origins...");
    for (uid, expected) in [
        (
            &market_price_improvement_uid,
            vec![FeePolicyOrigin::Protocol],
        ),
        (&limit_surplus_order_uid, vec![FeePolicyOrigin::Protocol]),
        (
            &partner_fee_order_uid,
            vec![FeePolicyOrigin::Protocol, FeePolicyOrigin::Partner],
        ),
    ] {
        let origins: Vec<_> = crate::database::latest_fee_policies_of_order(services.db(), uid)
            .await
            .into_iter()
            .map(|policy| policy.origin)
            .collect();
        assert_eq!(origins, expected.into_iter().map(Some).collect::<Vec<_>>());
    }
}

/// Tests that a partner can provide multiple partner fees and also use
/// the `Surplus` and `PriceImprovement` fee policies. Also checks that
/// the partner fees can not exceed `max-volume-bps` of `[partner-fees]`,
/// which defines how much of an order's volume may be captured in total by
/// partner fees.
async fn surplus_partner_fee(web3: Web3) {
    // All these values are unreasonably high but result in easier math
    // when it comes to limiting partner fees to the global volume cap.
    const MAX_PARTNER_VOLUME_FEE: f64 = 0.375;
    let partner_fee_app_data = OrderCreationAppData::Full {
        full: json!({
            "version": "1.1.0",
            "metadata": {
                "partnerFee": [
                    // this will use the entire `maxVolumeBps`
                    {
                        "surplusBps": 3_000, // 30%
                        "maxVolumeBps": 2_500, // 25%
                        "recipient": "0xb6BAd41ae76A11D10f7b0E664C5007b908bC77C9",
                    },
                    // this will have the `maxVolumeBps` reduced (to stay below the cap)
                    {
                        "priceImprovementBps": 3_000, // 30%
                        "maxVolumeBps": 1_500, // 15%
                        "recipient": "0xb6BAd41ae76A11D10f7b0E664C5007b908bC77C9",
                    },
                    // this will have the `maxVolumeBps` set to 0 (prev policies already reach the
                    // global cap)
                    {
                        "priceImprovementBps": 3_000, // 30%
                        "maxVolumeBps": 1_500, // 15%
                        "recipient": "0xb6BAd41ae76A11D10f7b0E664C5007b908bC77C9",
                    },
                ]
            }
        })
        .to_string(),
    };

    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(200u64.eth()).await;
    let [trader] = onchain.make_accounts(200u64.eth()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(20u64.eth(), 20u64.eth())
        .await;

    token.mint(solver.address(), 1000u64.eth()).await;

    token
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            1000u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    token
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            100u64.eth(),
        )
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .approve(onchain.contracts().allowance, 100u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(100u64.eth())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            200u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            Configuration {
                drivers: vec![Solver::test("test_solver", solver.address())],
                fee_engine: fee_engine_config(
                    onchain.contracts().usdc,
                    &format!(
                        "[partner-fees]\nmax-volume-bps = {}\n",
                        MAX_PARTNER_VOLUME_FEE * 10_000.
                    ),
                ),
                ..Configuration::test_no_drivers()
            },
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    let order = OrderCreation {
        sell_amount: 10u64.eth(),
        sell_token: *onchain.contracts().weth.address(),
        // just set any low amount since it doesn't matter for this test
        buy_amount: 1u64.eth(),
        buy_token: *token.address(),
        app_data: partner_fee_app_data.clone(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    let order_uid = services.create_order(&order).await.unwrap();

    onchain.mint_block().await;

    tracing::info!("Waiting for orders to trade.");
    let metadata_updated = || async {
        onchain.mint_block().await;
        services
            .get_order(&order_uid)
            .await
            .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
    };
    wait_for_condition(TIMEOUT, metadata_updated)
        .await
        .expect("Timeout waiting for the orders to trade");

    tracing::info!("Checking executions...");
    let trades = services.get_trades(&order_uid).await.unwrap();
    assert_eq!(trades.len(), 1);
    let trade = &trades[0];

    assert_eq!(trade.executed_protocol_fees.len(), 3);

    // Fee policies defined by the partner got applied for the
    // executed trades.
    assert_eq!(
        trade.executed_protocol_fees[0].policy,
        model::fee_policy::FeePolicy::Surplus {
            factor: 0.3,
            max_volume_factor: 0.25,
        }
    );

    // Fee policies exceeding the global partner fee cap have been
    // capped to the maximum allowed value.
    assert!(matches!(
        trade.executed_protocol_fees[1].policy,
        model::fee_policy::FeePolicy::PriceImprovement {
            factor: 0.3,
            // Note that the partner fee policy actually specified
            // 0.15 here but that would exceed the total partner fee
            // so it was capped to 0.1.
            max_volume_factor: 0.1,
            .. // we don't care about the quote here
        }
    ));

    // Fee policies exceeding the global partner fee cap have been
    // capped to the maximum allowed value.
    assert!(matches!(
        trade.executed_protocol_fees[2].policy,
        model::fee_policy::FeePolicy::PriceImprovement {
            factor: 0.3,
            // Note that the partner fee policy actually specified
            // 0.15 here but since we already reached the cap the final
            // fee policy is not allowed to capture any more fees.
            max_volume_factor: 0.,
            .. // we don't care about the quote here
        }
    ));

    // The volume caps of all partner fees combined (applied after each other)
    // are capped to the total volume cap for all partners. Note that we use
    // "1. + factor" here because the factors start from 0 (e.g. 20% == 0.2)
    // but the math only works with factors starting from 1 (e.g. 20% == 1.2).
    assert_eq!(
        trade.executed_protocol_fees.iter().fold(1., |acc, fee| {
            acc * (1. + fee.policy.max_volume_factor())
        }),
        1. + MAX_PARTNER_VOLUME_FEE
    );

    // No rule charges a protocol fee, so every stored policy is the partner's.
    let origins: Vec<_> = crate::database::latest_fee_policies_of_order(services.db(), &order_uid)
        .await
        .into_iter()
        .map(|policy| policy.origin)
        .collect();
    assert_eq!(origins, [Some(FeePolicyOrigin::Partner); 3]);
}

async fn get_quote(
    services: &Services<'_>,
    sell_token: Address,
    buy_token: Address,
    kind: OrderKind,
    amount: U256,
    valid_to: u32,
) -> Result<OrderQuoteResponse, (StatusCode, String)> {
    let side = match kind {
        OrderKind::Sell => OrderQuoteSide::Sell {
            sell_amount: SellAmount::BeforeFee {
                value: NonZeroU256::try_from(amount.to::<u128>()).unwrap(),
            },
        },
        OrderKind::Buy => OrderQuoteSide::Buy {
            buy_amount_after_fee: NonZeroU256::try_from(amount.to::<u128>()).unwrap(),
        },
    };
    let quote_request = OrderQuoteRequest {
        sell_token,
        buy_token,
        side,
        validity: Validity::To(valid_to),
        ..Default::default()
    };
    services.submit_quote(&quote_request).await
}

fn fee_in_buy_token(order: &Order, quote: &OrderQuote) -> U256 {
    order.metadata.executed_fee * quote.buy_amount / quote.sell_amount
}

fn sell_order_from_quote(quote: &OrderQuoteResponse) -> OrderCreation {
    OrderCreation {
        sell_token: quote.quote.sell_token,
        sell_amount: quote.quote.sell_amount,
        buy_token: quote.quote.buy_token,
        buy_amount: quote.quote.buy_amount,
        valid_to: quote.quote.valid_to,
        kind: OrderKind::Sell,
        quote_id: quote.id,
        ..Default::default()
    }
}

/// Rules that charge a volume fee of `upcoming_bps` twice from `effective_from`
/// on, and of `current_bps` twice before that.
fn time_switched_volume_fees(
    usd_reference_token: Address,
    effective_from: chrono::DateTime<chrono::Utc>,
    upcoming_bps: u32,
    current_bps: u32,
) -> configs::fee_engine::FeeEngineConfig {
    fee_engine_config(
        usd_reference_token,
        &format!(
            r#"
[[rule]]
name = "Upcoming"
when = 'now >= timestamp("{}")'
fee = "[volume({upcoming_bps}), volume({upcoming_bps})]"

[[rule]]
name = "Current"
when = "true"
fee = "[volume({current_bps}), volume({current_bps})]"
"#,
            effective_from.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
    )
}

async fn volume_fee_buy_order_test(web3: Web3) {
    // The 10% volume fee is charged twice from 10 minutes ago on, so it
    // applies; the outdated 2 bps one before that.
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;
    let fee_engine = time_switched_volume_fees(
        onchain.contracts().usdc,
        chrono::Utc::now() - chrono::Duration::minutes(10),
        1000,
        2,
    );

    let [solver] = onchain.make_solvers(1u64.eth()).await;
    let [trader] = onchain.make_accounts(1u64.eth()).await;
    let [token_gno, token_dai] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1000u64.eth())
        .await;

    // Fund trader accounts
    token_gno.mint(trader.address(), 100u64.eth()).await;

    // Create and fund Uniswap pool
    token_gno.mint(solver.address(), 1000u64.eth()).await;
    token_dai.mint(solver.address(), 1000u64.eth()).await;
    onchain
        .contracts()
        .uniswap_v2_factory
        .createPair(*token_gno.address(), *token_dai.address())
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    token_gno
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            1000u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    token_dai
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            1000u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .uniswap_v2_router
        .addLiquidity(
            *token_gno.address(),
            *token_dai.address(),
            1000u64.eth(),
            1000u64.eth(),
            U256::ZERO,
            U256::ZERO,
            solver.address(),
            U256::MAX,
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    // Approve GPv2 for trading

    token_gno
        .approve(onchain.contracts().allowance, 100u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    // Place Orders
    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            Configuration {
                drivers: vec![Solver::test("test_solver", solver.address())],
                fee_engine,
                ..Configuration::test_no_drivers()
            },
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    let quote = get_quote(
        &services,
        *token_gno.address(),
        *token_dai.address(),
        OrderKind::Buy,
        5u64.eth(),
        model::time::now_in_epoch_seconds() + 300,
    )
    .await
    .unwrap()
    .quote;

    let order = OrderCreation {
        sell_token: *token_gno.address(),
        sell_amount: (quote.sell_amount * U256::from(3) / U256::from(2)),
        buy_token: *token_dai.address(),
        buy_amount: 5u64.eth(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        kind: OrderKind::Buy,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let uid = services.create_order(&order).await.unwrap();

    // Drive solution
    tracing::info!("Waiting for trade.");
    let metadata_updated = || async {
        onchain.mint_block().await;
        let order = services.get_order(&uid).await.unwrap();
        !order.metadata.executed_fee.is_zero()
    };
    wait_for_condition(TIMEOUT, metadata_updated).await.unwrap();

    let order = services.get_order(&uid).await.unwrap();
    let fee_in_buy_token = quote.fee_amount * quote.buy_amount / quote.sell_amount;
    assert!(order.metadata.executed_fee >= fee_in_buy_token + (quote.sell_amount / U256::from(10)));

    // Check settlement contract balance
    let balance_after = token_gno
        .balanceOf(*onchain.contracts().gp_settlement.address())
        .call()
        .await
        .unwrap();
    assert_eq!(order.metadata.executed_fee, balance_after);
}

async fn volume_fee_buy_order_upcoming_future_test(web3: Web3) {
    // The 2 bps volume fee starts in a day, so it does not apply; the 10%
    // one, charged twice, does.
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;
    let fee_engine = time_switched_volume_fees(
        onchain.contracts().usdc,
        chrono::Utc::now() + chrono::Duration::days(1),
        2,
        1000,
    );

    let [solver] = onchain.make_solvers(1u64.eth()).await;
    let [trader] = onchain.make_accounts(1u64.eth()).await;
    let [token_gno, token_dai] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1000u64.eth())
        .await;

    // Fund trader accounts
    token_gno.mint(trader.address(), 100u64.eth()).await;

    // Create and fund Uniswap pool
    token_gno.mint(solver.address(), 1000u64.eth()).await;
    token_dai.mint(solver.address(), 1000u64.eth()).await;
    onchain
        .contracts()
        .uniswap_v2_factory
        .createPair(*token_gno.address(), *token_dai.address())
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    token_gno
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            1000u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    token_dai
        .approve(
            *onchain.contracts().uniswap_v2_router.address(),
            1000u64.eth(),
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .uniswap_v2_router
        .addLiquidity(
            *token_gno.address(),
            *token_dai.address(),
            1000u64.eth(),
            1000u64.eth(),
            U256::ZERO,
            U256::ZERO,
            solver.address(),
            U256::MAX,
        )
        .from(solver.address())
        .send_and_watch()
        .await
        .unwrap();

    // Approve GPv2 for trading

    token_gno
        .approve(onchain.contracts().allowance, 100u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    // Place Orders
    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            Configuration {
                drivers: vec![Solver::test("test_solver", solver.address())],
                fee_engine,
                ..Configuration::test_no_drivers()
            },
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;

    let quote = get_quote(
        &services,
        *token_gno.address(),
        *token_dai.address(),
        OrderKind::Buy,
        5u64.eth(),
        model::time::now_in_epoch_seconds() + 300,
    )
    .await
    .unwrap()
    .quote;

    let order = OrderCreation {
        sell_token: *token_gno.address(),
        sell_amount: (quote.sell_amount * U256::from(3) / U256::from(2)),
        buy_token: *token_dai.address(),
        buy_amount: 5u64.eth(),
        valid_to: model::time::now_in_epoch_seconds() + 300,
        kind: OrderKind::Buy,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let uid = services.create_order(&order).await.unwrap();

    // Drive solution
    tracing::info!("Waiting for trade.");
    let metadata_updated = || async {
        onchain.mint_block().await;
        let order = services.get_order(&uid).await.unwrap();
        !order.metadata.executed_fee.is_zero()
    };
    wait_for_condition(TIMEOUT, metadata_updated).await.unwrap();

    let order = services.get_order(&uid).await.unwrap();
    let fee_in_buy_token = quote.fee_amount * quote.buy_amount / quote.sell_amount;
    assert!(order.metadata.executed_fee >= fee_in_buy_token + (quote.sell_amount / U256::from(10)));

    // Check settlement contract balance
    let balance_after = token_gno
        .balanceOf(*onchain.contracts().gp_settlement.address())
        .call()
        .await
        .unwrap();

    assert_eq!(order.metadata.executed_fee, balance_after);
}

/// Volume fees can be overriden by defining "buckets" of tokens that have
/// different vol fees than the default. If an order has both the buy and sell
/// token in a bucket its vol fees are used. We test that:
/// - Earlier buckets take precedence
/// - Token bucket overrides apply when both tokens are in the bucket
async fn volume_fee_overrides(web3: Web3) {
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;

    let [solver] = onchain.make_solvers(200u64.eth()).await;
    let [trader] = onchain.make_accounts(200u64.eth()).await;

    // Deploy tokens: USDC, DAI, USDT (stablecoins), and WETH (non-stablecoin)
    let [token_usdc, token_dai, token_usdt, token_weth] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1000u64.eth(), 1000u64.eth())
        .await;

    // Fund solver and trader
    for token in &[&token_usdc, &token_dai, &token_usdt, &token_weth] {
        token.mint(solver.address(), 10000u64.eth()).await;
        token.mint(trader.address(), 1000u64.eth()).await;

        token
            .approve(
                *onchain.contracts().uniswap_v2_router.address(),
                10000u64.eth(),
            )
            .from(solver.address())
            .send_and_watch()
            .await
            .unwrap();

        token
            .approve(onchain.contracts().allowance, 1000u64.eth())
            .from(trader.address())
            .send_and_watch()
            .await
            .unwrap();
    }

    // Create liquidity pools for all token pairs
    for (token_a, token_b) in [
        (&token_usdc, &token_dai),
        (&token_dai, &token_usdt),
        (&token_usdc, &token_weth),
    ] {
        onchain
            .contracts()
            .uniswap_v2_factory
            .createPair(*token_a.address(), *token_b.address())
            .from(solver.address())
            .send_and_watch()
            .await
            .unwrap();

        onchain
            .contracts()
            .uniswap_v2_router
            .addLiquidity(
                *token_a.address(),
                *token_b.address(),
                1000u64.eth(),
                1000u64.eth(),
                U256::ZERO,
                U256::ZERO,
                solver.address(),
                U256::MAX,
            )
            .from(solver.address())
            .send_and_watch()
            .await
            .unwrap();
    }

    // The first rule that matches decides the volume fee:
    // - 2-token pair: USDC-DAI has 0.05% fee (checked first, has precedence)
    // - Stablecoins: USDC, DAI, USDT have 0% fee (checked second)
    // - Default volume fee: 1%
    let fee_engine = fee_engine_config(
        onchain.contracts().usdc,
        &format!(
            r#"
[lists]
usdc_dai = ["{usdc:?}", "{dai:?}"]
stablecoins = ["{usdc:?}", "{dai:?}", "{usdt:?}"]

[[rule]]
name = "USDC-DAI"
when = "order.sellToken in usdc_dai && order.buyToken in usdc_dai"
fee = "volume(5)"

[[rule]]
name = "Stablecoins"
when = "order.sellToken in stablecoins && order.buyToken in stablecoins"
fee = "volume(0)"

[[rule]]
name = "Default"
when = "true"
fee = "volume(100)"
"#,
            usdc = token_usdc.address(),
            dai = token_dai.address(),
            usdt = token_usdt.address(),
        ),
    );

    let services = Services::new(&onchain).await;
    services
        .start_protocol_with_args(
            Configuration {
                drivers: vec![Solver::test("test_solver", solver.address())],
                fee_engine: fee_engine.clone(),
                ..Configuration::test_no_drivers()
            },
            configs::orderbook::Configuration {
                fee_engine,
                ..configs::orderbook::Configuration::test_default()
            },
            solver,
        )
        .await;

    let sell_amount = 10u64.eth();
    let quote_valid_to = model::time::now_in_epoch_seconds() + 300;

    // Test Case 1: USDC-DAI uses first bucket (2-token bucket, 0.05%)
    let usdc_dai_quote = get_quote(
        &services,
        *token_usdc.address(),
        *token_dai.address(),
        OrderKind::Sell,
        sell_amount,
        quote_valid_to,
    )
    .await
    .unwrap();

    let usdc_dai_order = OrderCreation {
        sell_amount,
        buy_amount: usdc_dai_quote.quote.buy_amount * U256::from(9) / U256::from(10),
        ..sell_order_from_quote(&usdc_dai_quote)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    let usdc_dai_uid = services.create_order(&usdc_dai_order).await.unwrap();

    // Test Case 2: DAI-USDT uses stablecoin bucket (0%)
    let dai_usdt_quote = get_quote(
        &services,
        *token_dai.address(),
        *token_usdt.address(),
        OrderKind::Sell,
        sell_amount,
        quote_valid_to,
    )
    .await
    .unwrap();

    let dai_usdt_order = OrderCreation {
        sell_amount,
        buy_amount: dai_usdt_quote.quote.buy_amount * U256::from(9) / U256::from(10),
        ..sell_order_from_quote(&dai_usdt_quote)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    let dai_usdt_uid = services.create_order(&dai_usdt_order).await.unwrap();

    // Test Case 3: USDC-WETH uses default fee (1%)
    let usdc_weth_quote = get_quote(
        &services,
        *token_usdc.address(),
        *token_weth.address(),
        OrderKind::Sell,
        sell_amount,
        quote_valid_to,
    )
    .await
    .unwrap();

    let usdc_weth_order = OrderCreation {
        sell_amount,
        buy_amount: usdc_weth_quote.quote.buy_amount * U256::from(9) / U256::from(10),
        ..sell_order_from_quote(&usdc_weth_quote)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );

    let usdc_weth_uid = services.create_order(&usdc_weth_order).await.unwrap();

    onchain.mint_block().await;

    // Wait for all orders to trade
    let metadata_updated = || async {
        onchain.mint_block().await;
        futures::future::join_all(
            [&usdc_dai_uid, &dai_usdt_uid, &usdc_weth_uid].map(|uid| async {
                services
                    .get_order(uid)
                    .await
                    .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
            }),
        )
        .await
        .into_iter()
        .all(std::convert::identity)
    };
    wait_for_condition(TIMEOUT, metadata_updated)
        .await
        .expect("Timeout waiting for the orders to trade");

    // Verify trades endpoint returns correct executedProtocolFees
    let usdc_dai_trade = &services.get_trades(&usdc_dai_uid).await.unwrap()[0];
    let dai_usdt_trade = &services.get_trades(&dai_usdt_uid).await.unwrap()[0];
    let usdc_weth_trade = &services.get_trades(&usdc_weth_uid).await.unwrap()[0];

    assert_volume_fee(usdc_dai_trade, *token_dai.address(), 0.0005, sell_amount);
    assert_volume_fee(dai_usdt_trade, *token_usdt.address(), 0.0, sell_amount);
    assert_volume_fee(usdc_weth_trade, *token_weth.address(), 0.01, sell_amount);
}

/// Deploys onchain components with a solver and a trader, each funded with 100
/// ETH.
async fn deploy_with_solver_and_trader(
    web3: Web3,
) -> (OnchainComponents, TestAccount, TestAccount) {
    let mut onchain = OnchainComponents::deploy(web3).await;
    let [solver] = onchain.make_solvers(100u64.eth()).await;
    let [trader] = onchain.make_accounts(100u64.eth()).await;
    (onchain, solver, trader)
}

/// Starts the protocol with a 1% volume fee and `SameTokensPolicy::Allow`, as
/// [`start_protocol_with_rules`] does. Without `enable_sell_equals_buy` the
/// rules of both services exempt same-token trades from the volume fee, as the
/// rules of prod do.
async fn start_volume_fee_protocol<'a>(
    onchain: &'a OnchainComponents,
    solver: TestAccount,
    trader: &TestAccount,
    enable_sell_equals_buy: bool,
) -> Services<'a> {
    let same_token_rule = r#"
[[rule]]
name = "Same token"
when = 'order.sellToken == order.buyToken || (order.sellToken in wrapped_native && order.buyToken == "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")'
fee = "no_fee()"
"#;
    // 1% volume fee (100 bps).
    let default_rule = r#"
[[rule]]
name = "Default"
when = "true"
fee = "volume(100)"
"#;
    let rules = if enable_sell_equals_buy {
        default_rule.to_owned()
    } else {
        format!("{same_token_rule}{default_rule}")
    };
    start_protocol_with_rules(onchain, solver, trader, &rules).await
}

/// Wraps 50 ETH for `trader` (approved to the vault relayer) and starts the
/// protocol with `rules` in both services and `SameTokensPolicy::Allow`.
async fn start_protocol_with_rules<'a>(
    onchain: &'a OnchainComponents,
    solver: TestAccount,
    trader: &TestAccount,
    rules: &str,
) -> Services<'a> {
    onchain
        .contracts()
        .weth
        .deposit()
        .from(trader.address())
        .value(50u64.eth())
        .send_and_watch()
        .await
        .unwrap();
    onchain
        .contracts()
        .weth
        .approve(onchain.contracts().allowance, 50u64.eth())
        .from(trader.address())
        .send_and_watch()
        .await
        .unwrap();

    let fee_engine = fee_engine_config(onchain.contracts().usdc, rules);

    let autopilot = Configuration {
        drivers: vec![Solver::test("test_solver", solver.address())],
        fee_engine: fee_engine.clone(),
        ..Configuration::test_no_drivers()
    };

    let orderbook = configs::orderbook::Configuration {
        order_validation: OrderValidationConfig {
            same_tokens_policy: shared::order_validation::SameTokensPolicy::Allow,
            ..Default::default()
        },
        fee_engine,
        ..configs::orderbook::Configuration::test_default()
    };

    let services = Services::new(onchain).await;
    services
        .start_protocol_with_args(autopilot, orderbook, solver)
        .await;
    services
}

/// Same-token trades (`sell_token == buy_token`) must not be charged the volume
/// fee when a rule exempts them, on both the quote (`protocol_fee_bps`) and the
/// settled trade (`executedProtocolFees`). A different-token order is the
/// contrast proving the fee is actually configured.
async fn volume_fee_dropped_on_same_token(web3: Web3) {
    let (onchain, solver, trader) = deploy_with_solver_and_trader(web3).await;
    // `token` (with a 1:1 WETH pool) is the different-token contrast.
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;
    let services = start_volume_fee_protocol(&onchain, solver, &trader, false).await;

    let weth = *onchain.contracts().weth.address();
    let valid_to = model::time::now_in_epoch_seconds() + 300;

    tracing::info!("Quoting same-token (WETH->WETH) and different-token (WETH->token) orders");
    let same_token_quote = get_quote(&services, weth, weth, OrderKind::Sell, 1u64.eth(), valid_to)
        .await
        .unwrap();
    assert!(
        same_token_quote.protocol_fee_bps.is_none(),
        "same-token quote must not carry a volume fee, got {:?}",
        same_token_quote.protocol_fee_bps
    );

    let sell_amount = 10u64.eth();
    let different_token_quote = get_quote(
        &services,
        weth,
        *token.address(),
        OrderKind::Sell,
        sell_amount,
        valid_to,
    )
    .await
    .unwrap();
    assert_eq!(
        different_token_quote.protocol_fee_bps.as_deref(),
        Some("100"),
        "different-token quote must carry the configured 1% (100 bps) volume fee"
    );

    // Trade surface. Same-token buy order; the 10% spread covers the solver's
    // gas.
    let buy_amount = 1u64.eth();
    let same_token_order = OrderCreation {
        kind: OrderKind::Buy,
        sell_token: weth,
        sell_amount: buy_amount + buy_amount / U256::from(10),
        buy_token: weth,
        buy_amount,
        valid_to,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let same_token_uid = services.create_order(&same_token_order).await.unwrap();

    // Different-token sell order (charged the fee).
    let different_token_order = OrderCreation {
        sell_amount,
        buy_amount: different_token_quote.quote.buy_amount * U256::from(9) / U256::from(10),
        ..sell_order_from_quote(&different_token_quote)
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let different_token_uid = services.create_order(&different_token_order).await.unwrap();

    // `executed_fee` is the network fee (non-zero), not the volume fee; waiting
    // on it ensures the order_execution row with the protocol fees we
    // assert on is written.
    tracing::info!("Waiting for both orders to settle.");
    wait_for_condition(TIMEOUT, || async {
        onchain.mint_block().await;
        let same_token_settled = services
            .get_order(&same_token_uid)
            .await
            .is_ok_and(|order| !order.metadata.executed_fee.is_zero());
        let different_token_settled = services
            .get_order(&different_token_uid)
            .await
            .is_ok_and(|order| !order.metadata.executed_fee.is_zero());
        same_token_settled && different_token_settled
    })
    .await
    .expect("Timeout waiting for the orders to settle");

    let same_token_trade = &services.get_trades(&same_token_uid).await.unwrap()[0];
    assert!(
        same_token_trade.executed_protocol_fees.is_empty(),
        "same-token trade must not be charged a volume fee, got {:?}",
        same_token_trade.executed_protocol_fees
    );

    let different_token_trade = &services.get_trades(&different_token_uid).await.unwrap()[0];
    assert_volume_fee(different_token_trade, *token.address(), 0.01, sell_amount);
}

/// A rule reads the volume of an order in USD. A large order pays 0.1%, a
/// small one 1%, on the quote and on the settled trade. USDC trades at
/// `USD_PER_WETH` (2000) and the bought token at 100 per WETH, so a
/// service that reads the price of another token computes another volume.
/// The orders are 200 USD and 2,000 USD. The threshold of 1,000 USD is far
/// from both, so the price estimates do not change the result. The orders are
/// small against the pool of 1000 WETH, so the fee of each order is within
/// the tolerance of `assert_volume_fee`, whichever order settles first.
async fn volume_fee_by_order_volume(web3: Web3) {
    let (onchain, solver, trader) = deploy_with_solver_and_trader(web3).await;
    let tokens_per_weth = U256::from(100);
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(100_000u64.eth(), 1_000u64.eth())
        .await;
    let weth = *onchain.contracts().weth.address();
    let rules = r#"
[[rule]]
name = "Large"
when = "order.?volume.hasValue() && order.volume >= 1000.0"
fee = "volume(10)"

[[rule]]
name = "Default"
when = "true"
fee = "volume(100)"
"#;
    let services = start_protocol_with_rules(&onchain, solver, &trader, rules).await;

    let valid_to = model::time::now_in_epoch_seconds() + 300;
    let (small, large) = (0.1.eth(), 1u64.eth());

    let mut uids = Vec::new();
    for (sell_amount, expected_bps) in [(small, "100"), (large, "10")] {
        let quote = get_quote(
            &services,
            weth,
            *token.address(),
            OrderKind::Sell,
            sell_amount,
            valid_to,
        )
        .await
        .unwrap();
        assert_eq!(
            quote.protocol_fee_bps.as_deref(),
            Some(expected_bps),
            "quote of {sell_amount} WETH"
        );
        let order = OrderCreation {
            sell_amount,
            buy_amount: quote.quote.buy_amount * U256::from(9) / U256::from(10),
            ..sell_order_from_quote(&quote)
        }
        .sign(
            EcdsaSigningScheme::Eip712,
            &onchain.contracts().domain_separator,
            &trader.signer,
        );
        uids.push(services.create_order(&order).await.unwrap());
    }

    // `executed_fee` is the network fee (non-zero), not the volume fee; waiting
    // on it ensures the order_execution row with the protocol fees we
    // assert on is written.
    tracing::info!("Waiting for both orders to settle.");
    wait_for_condition(TIMEOUT, || async {
        onchain.mint_block().await;
        futures::future::join_all(uids.iter().map(|uid| async {
            services
                .get_order(uid)
                .await
                .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
        }))
        .await
        .into_iter()
        .all(std::convert::identity)
    })
    .await
    .expect("Timeout waiting for the orders to settle");

    // The fee is in the buy token: about 100 tokens for each WETH sold.
    let small_trade = &services.get_trades(&uids[0]).await.unwrap()[0];
    assert_volume_fee(small_trade, *token.address(), 0.01, small * tokens_per_weth);
    let large_trade = &services.get_trades(&uids[1]).await.unwrap()[0];
    assert_volume_fee(
        large_trade,
        *token.address(),
        0.001,
        large * tokens_per_weth,
    );
}

/// A rule reads the integrator of an order. An order that was created with the
/// `X-Integrator` header that the rule names pays 0.1% on the settled trade.
/// An order without the header pays 1%. A quote request has no integrator, so
/// each quote shows 1%. The orders are small against the pool of 1000 WETH, so
/// the fee of each order is within the tolerance of `assert_volume_fee`,
/// whichever order settles first.
async fn volume_fee_by_integrator(web3: Web3) {
    let (onchain, solver, trader) = deploy_with_solver_and_trader(web3).await;
    let tokens_per_weth = U256::from(100);
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(100_000u64.eth(), 1_000u64.eth())
        .await;
    let weth = *onchain.contracts().weth.address();
    let rules = r#"
[[rule]]
name = "Acme"
when = 'has(order.integrator) && order.integrator == "Acme"'
fee = "volume(10)"

[[rule]]
name = "Default"
when = "true"
fee = "volume(100)"
"#;
    let services = start_protocol_with_rules(&onchain, solver, &trader, rules).await;

    let valid_to = model::time::now_in_epoch_seconds() + 300;
    let (without, with) = (0.1.eth(), 1u64.eth());

    let mut uids = Vec::new();
    for (sell_amount, integrator) in [(without, None), (with, Some("Acme"))] {
        let quote = get_quote(
            &services,
            weth,
            *token.address(),
            OrderKind::Sell,
            sell_amount,
            valid_to,
        )
        .await
        .unwrap();
        assert_eq!(quote.protocol_fee_bps.as_deref(), Some("100"));
        let order = OrderCreation {
            sell_amount,
            buy_amount: quote.quote.buy_amount * U256::from(9) / U256::from(10),
            ..sell_order_from_quote(&quote)
        }
        .sign(
            EcdsaSigningScheme::Eip712,
            &onchain.contracts().domain_separator,
            &trader.signer,
        );
        let mut request = services
            .client()
            .post(format!("{API_HOST}{ORDERS_ENDPOINT}"))
            .json(&order);
        if let Some(integrator) = integrator {
            request = request.header("X-Integrator", integrator);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        uids.push(response.json::<OrderUid>().await.unwrap());
    }

    // `executed_fee` is the network fee (non-zero), not the volume fee; waiting
    // on it ensures the order_execution row with the protocol fees we
    // assert on is written.
    tracing::info!("Waiting for both orders to settle.");
    wait_for_condition(TIMEOUT, || async {
        onchain.mint_block().await;
        futures::future::join_all(uids.iter().map(|uid| async {
            services
                .get_order(uid)
                .await
                .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
        }))
        .await
        .into_iter()
        .all(std::convert::identity)
    })
    .await
    .expect("Timeout waiting for the orders to settle");

    // The fee is in the buy token: about 100 tokens for each WETH sold.
    let trade_without = &services.get_trades(&uids[0]).await.unwrap()[0];
    assert_volume_fee(
        trade_without,
        *token.address(),
        0.01,
        without * tokens_per_weth,
    );
    let trade_with = &services.get_trades(&uids[1]).await.unwrap()[0];
    assert_volume_fee(trade_with, *token.address(), 0.001, with * tokens_per_weth);

    // An integrator that the API cannot store refuses the order.
    let response = services
        .client()
        .post(format!("{API_HOST}{ORDERS_ENDPOINT}"))
        .header("X-Integrator", "a".repeat(65))
        .json(&OrderCreation::default())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["errorType"], "InvalidIntegrator");
}

/// Counterpart to [`volume_fee_dropped_on_same_token`]: without the rule that
/// exempts them (on both the orderbook and the autopilot, which load their
/// rules independently) the volume fee *is* charged on a same-token trade,
/// proving the drop is rule-controlled.
async fn volume_fee_charged_on_same_token_when_enabled(web3: Web3) {
    let (onchain, solver, trader) = deploy_with_solver_and_trader(web3).await;
    let services = start_volume_fee_protocol(&onchain, solver, &trader, true).await;

    let weth = *onchain.contracts().weth.address();
    let valid_to = model::time::now_in_epoch_seconds() + 300;

    // Quote: same-token now carries the 100 bps fee.
    let same_token_quote = get_quote(&services, weth, weth, OrderKind::Sell, 1u64.eth(), valid_to)
        .await
        .unwrap();
    assert_eq!(
        same_token_quote.protocol_fee_bps.as_deref(),
        Some("100"),
        "without the exempting rule, the same-token quote must carry the 1% (100 bps) volume fee"
    );

    // Trade: settled same-token order is charged the fee (10% spread covers
    // gas).
    let buy_amount = 1u64.eth();
    let order = OrderCreation {
        kind: OrderKind::Buy,
        sell_token: weth,
        sell_amount: buy_amount + buy_amount / U256::from(10),
        buy_token: weth,
        buy_amount,
        valid_to,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let uid = services.create_order(&order).await.unwrap();

    tracing::info!("Waiting for the same-token order to settle.");
    wait_for_condition(TIMEOUT, || async {
        onchain.mint_block().await;
        services
            .get_order(&uid)
            .await
            .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
    })
    .await
    .expect("Timeout waiting for the order to settle");

    let trade = &services.get_trades(&uid).await.unwrap()[0];
    assert_eq!(
        trade.executed_protocol_fees.len(),
        1,
        "same-token order must be charged exactly one (volume) protocol fee, got {:?}",
        trade.executed_protocol_fees
    );
    let fee = &trade.executed_protocol_fees[0];
    assert_eq!(
        fee.token, weth,
        "same-token volume fee must be denominated in WETH"
    );
    assert!(
        matches!(fee.policy, FeePolicy::Volume { factor } if factor == 0.01),
        "expected a 1% volume fee policy, got {:?}",
        fee.policy
    );
    assert!(
        !U256::from(fee.amount).is_zero(),
        "the charged volume fee amount must be non-zero"
    );
}

/// WETH -> native ETH (`BUY_ETH_ADDRESS`) is an unwrap no-op, so the volume fee
/// must be dropped like any same-token trade. This is the flow the frontend
/// produces (native is quoted as `wrapped -> BUY_ETH_ADDRESS`, never
/// `WETH -> WETH`). Asserts no fee on the quote and the settlement, and that
/// the trader actually receives native ETH.
async fn volume_fee_dropped_on_wrapped_to_native_token(web3: Web3) {
    let (onchain, solver, trader) = deploy_with_solver_and_trader(web3.clone()).await;
    let services = start_volume_fee_protocol(&onchain, solver, &trader, false).await;

    let weth = *onchain.contracts().weth.address();
    let sell_amount = 1u64.eth();
    let valid_to = model::time::now_in_epoch_seconds() + 300;

    // Quote: the WETH -> ETH quote must not carry a fee.
    let quote = services
        .submit_quote(&OrderQuoteRequest {
            from: trader.address(),
            sell_token: weth,
            buy_token: BUY_ETH_ADDRESS,
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::BeforeFee {
                    value: NonZeroU256::try_from(sell_amount).unwrap(),
                },
            },
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        quote.protocol_fee_bps.is_none(),
        "WETH->ETH quote must not carry a volume fee, got {:?}",
        quote.protocol_fee_bps
    );

    // Trade: no fee, and the trader actually receives native ETH.
    let weth_before = onchain
        .contracts()
        .weth
        .balanceOf(trader.address())
        .call()
        .await
        .unwrap();
    let eth_before = web3.provider.get_balance(trader.address()).await.unwrap();

    let order = OrderCreation {
        kind: OrderKind::Sell,
        sell_token: weth,
        sell_amount,
        buy_token: BUY_ETH_ADDRESS,
        buy_amount: quote.quote.buy_amount * U256::from(9) / U256::from(10),
        valid_to,
        quote_id: quote.id,
        ..Default::default()
    }
    .sign(
        EcdsaSigningScheme::Eip712,
        &onchain.contracts().domain_separator,
        &trader.signer,
    );
    let uid = services.create_order(&order).await.unwrap();

    tracing::info!("Waiting for the WETH->ETH order to settle.");
    wait_for_condition(TIMEOUT, || async {
        onchain.mint_block().await;
        services
            .get_order(&uid)
            .await
            .is_ok_and(|order| !order.metadata.executed_fee.is_zero())
    })
    .await
    .expect("Timeout waiting for the order to settle");

    let trade = &services.get_trades(&uid).await.unwrap()[0];
    assert!(
        trade.executed_protocol_fees.is_empty(),
        "WETH->ETH trade must not be charged a volume fee, got {:?}",
        trade.executed_protocol_fees
    );

    // Trader sold exactly the WETH and received native ETH. It pays no
    // settlement gas (signs off-chain), so its native balance only grows.
    let weth_after = onchain
        .contracts()
        .weth
        .balanceOf(trader.address())
        .call()
        .await
        .unwrap();
    let eth_after = web3.provider.get_balance(trader.address()).await.unwrap();
    assert_eq!(
        weth_before - weth_after,
        sell_amount,
        "trader should have sold exactly the WETH sell amount"
    );
    assert!(
        eth_after > eth_before,
        "trader should have received native ETH from the unwrap (before: {eth_before}, after: \
         {eth_after})"
    );
}

fn assert_volume_fee(
    trade: &model::trade::Trade,
    expected_fee_token: ::alloy::primitives::Address,
    expected_factor: f64,
    sell_amount: U256,
) {
    assert_eq!(
        trade.executed_protocol_fees.len(),
        1,
        "Trade should have exactly one protocol fee"
    );
    let executed_fee = &trade.executed_protocol_fees[0];
    assert_eq!(executed_fee.token, expected_fee_token, "Fee token mismatch");
    match executed_fee.policy {
        FeePolicy::Volume { factor } => {
            assert_eq!(factor, expected_factor, "Volume fee factor mismatch");
        }
        _ => panic!("Expected Volume fee policy, got {:?}", executed_fee.policy),
    }

    let fee_amount = U256::from(executed_fee.amount);
    if expected_factor == 0.0 {
        assert!(fee_amount.is_zero(), "Fee should be zero for 0% factor");
    } else {
        // Integer math for: expected_fee = sell_amount * factor
        let factor_scaled = (expected_factor * 10_000.0) as u64;
        let expected_fee = sell_amount * U256::from(factor_scaled) / U256::from(10_000);

        let lower = expected_fee * U256::from(98) / U256::from(100);
        let upper = expected_fee * U256::from(102) / U256::from(100);
        assert!(
            fee_amount >= lower && fee_amount <= upper,
            "Fee should be ~{expected_fee} (±2%), got {fee_amount}"
        );
    }
}
