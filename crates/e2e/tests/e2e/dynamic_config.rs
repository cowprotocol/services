use {
    configs::{
        dynamic::DynamicConfig,
        native_price_estimators::{NativePriceEstimator, NativePriceEstimators},
        order_quoting::{ExternalSolver, OrderQuoting},
        orderbook::native_price::NativePriceConfig,
        test_util::TestDefault,
    },
    e2e::setup::{colocation::SolverEngine, mock::Mock, *},
    model::quote::{OrderQuoteRequest, OrderQuoteSide, SellAmount},
    number::{nonzero::NonZeroU256, units::EthUnit},
    shared::web3::Web3,
    std::sync::atomic::{AtomicU64, Ordering},
};

#[tokio::test]
#[ignore]
async fn local_node_override_suspends_a_quote_driver() {
    run_test(override_suspends_a_quote_driver).await;
}

/// An override that suspends a quote driver takes it out of the quote
/// competitions while the orderbook runs. Without the override, the driver is
/// asked for quotes again.
async fn override_suspends_a_quote_driver(web3: Web3) {
    tracing::info!("Setting up chain state.");
    let mut onchain = OnchainComponents::deploy(web3.clone()).await;
    let [solver] = onchain.make_solvers(10u64.eth()).await;
    let [trader] = onchain.make_accounts(2u64.eth()).await;
    let [token] = onchain
        .deploy_tokens_with_weth_uni_v2_pools(1_000u64.eth(), 1_000u64.eth())
        .await;

    tracing::info!("Starting services.");
    let services = Services::new(&onchain).await;
    // Answers without a solution. It shows which quote requests reach it.
    let mock_solver = Mock::new().await;
    colocation::start_driver(
        onchain.contracts(),
        vec![
            colocation::start_baseline_solver(
                "test_quoter".into(),
                solver.clone(),
                *onchain.contracts().weth.address(),
                vec![],
                1,
                true,
            )
            .await,
            SolverEngine {
                name: "mock_quoter".into(),
                account: solver.clone(),
                endpoint: mock_solver.url.clone(),
                base_tokens: vec![],
                merge_solutions: true,
                solver_fee_bps: 0,
                absolute_slippage: None,
                submission_keys: vec![],
            },
        ],
        colocation::LiquidityProvider::UniswapV2,
    );

    let directory = tempfile::tempdir().unwrap();
    let override_path = directory.path().join("override.toml");
    let dynamic_config: DynamicConfig = toml::from_str(&format!(
        r#"
        name = "test-override"
        source = {{ file = "{}" }}
        poll-interval = "100ms"
        allowed-paths = ["order-quoting.price-estimation-drivers.*.suspended"]
        "#,
        override_path.display()
    ))
    .unwrap();
    services
        .start_api(configs::orderbook::Configuration {
            order_quoting: OrderQuoting::test_with_drivers(vec![
                ExternalSolver::new("test_quoter", "http://localhost:11088/test_quoter"),
                ExternalSolver::new("mock_quoter", "http://localhost:11088/mock_quoter"),
            ]),
            native_price_estimation: NativePriceConfig {
                estimators: NativePriceEstimators::new(vec![vec![NativePriceEstimator::driver(
                    "test_quoter".to_string(),
                    "http://localhost:11088/test_quoter".parse().unwrap(),
                )]]),
                ..NativePriceConfig::test_default()
            },
            dynamic_config: vec![dynamic_config],
            ..configs::orderbook::Configuration::test_default()
        })
        .await;

    // Each request sells another amount, so that no answer comes from a cache.
    let amount = AtomicU64::new(0);
    let asks_mock_quoter = || async {
        let auctions = mock_solver.get_auctions().len();
        let request = OrderQuoteRequest {
            from: trader.address(),
            sell_token: *token.address(),
            buy_token: *onchain.contracts().weth.address(),
            side: OrderQuoteSide::Sell {
                sell_amount: SellAmount::BeforeFee {
                    value: NonZeroU256::try_from(
                        1u64.eth() + amount.fetch_add(1, Ordering::Relaxed).atom(),
                    )
                    .unwrap(),
                },
            },
            ..Default::default()
        };
        // The other driver quotes either way.
        services.submit_quote(&request).await.unwrap();
        mock_solver.get_auctions().len() > auctions
    };

    tracing::info!("Both drivers quote.");
    assert!(asks_mock_quoter().await);

    tracing::info!("Suspending the mock quoter.");
    std::fs::write(
        &override_path,
        r#"
        [[order-quoting.price-estimation-drivers]]
        name = "mock_quoter"
        suspended = true
        "#,
    )
    .unwrap();
    wait_for_condition(TIMEOUT, || async { !asks_mock_quoter().await })
        .await
        .unwrap();
    assert!(!asks_mock_quoter().await);

    tracing::info!("Removing the override.");
    std::fs::remove_file(&override_path).unwrap();
    wait_for_condition(TIMEOUT, asks_mock_quoter).await.unwrap();
}
