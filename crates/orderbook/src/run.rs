use {
    crate::{
        api,
        arguments::Arguments,
        database::Postgres,
        ipfs::Ipfs,
        ipfs_app_data::IpfsAppData,
        orderbook::Orderbook,
        quote_competition::{self, QuoteCompetitions},
        quoter::QuoteHandler,
    },
    account_balances::{self, BalanceSimulator},
    alloy::providers::Provider,
    anyhow::{Context, Result, anyhow},
    app_data::Validator,
    chain::Chain,
    clap::Parser,
    configs::{canonical_batch::CanonicalBatchInterval, orderbook::Configuration},
    contracts::{
        FlashLoanRouter,
        GPv2AllowListAuthentication,
        GPv2Settlement,
        HooksTrampoline,
        WETH9,
        support::Balances,
    },
    gas_price_estimation::gas_price::InstrumentedGasEstimator,
    http_client::HttpClientFactory,
    model::DomainSeparator,
    observe::{
        config::EventBusConfig,
        metrics::{DEFAULT_METRICS_PORT, serve_metrics},
    },
    order_validation,
    price_estimation::{
        CompetitionPriceEstimating,
        config::price_estimation::BalanceOverridesConfigExt,
        factory::{self, PriceEstimatorFactory},
        native::{FallbackNativePriceEstimator, NativePriceEstimating},
    },
    shared::{
        order_quoting::{self, OrderQuoter},
        order_validation::{OrderSimulator, OrderValidPeriodConfiguration, OrderValidator},
    },
    std::{future::Future, net::SocketAddr, sync::Arc, time::Duration},
    token_info::{CachedTokenInfoFetcher, DenyListedTokens, TokenInfoFetcher},
    tokio::{
        sync::watch,
        task::{self, JoinHandle},
    },
};

pub async fn start(args: impl Iterator<Item = String>) {
    let args = Arguments::parse_from(args);
    let config = Configuration::from_path(&args.config)
        .await
        .expect("failed to load configuration file")
        .validate()
        .expect("failed to validate configuration file");
    let chain_name = config
        .shared
        .chain_id
        .and_then(|id| Chain::try_from(id).ok())
        .map(|chain| chain.name())
        .unwrap_or("unknown");
    let tracing_config = config
        .shared
        .tracing
        .collector_endpoint
        .as_ref()
        .map(|endpoint| {
            observe::TracingConfig::new(
                endpoint.clone(),
                format!("orderbook-{chain_name}"),
                config.shared.tracing.exporter_timeout,
                config.shared.tracing.level,
            )
        });
    let obs_config = observe::Config::new(
        config.shared.logging.filter.as_str(),
        config.shared.logging.stderr_threshold,
        config.shared.logging.use_json,
        tracing_config,
    );
    observe::tracing::init::initialize(&obs_config);
    tracing::info!("running order book with validated arguments:\n{}", args);
    observe::panic_hook::install();
    observe::metrics::setup_registry(Some("gp_v2_api".into()), None);
    if let Some(event_bus) = &config.shared.event_bus {
        observe::event_bus::init(EventBusConfig {
            url: event_bus.url.clone(),
            stream_name: event_bus.channel.clone(),
            // Presence of `chain-id` alongside `event_bus` is enforced by
            // `SharedConfig::validate` at startup.
            chain_id: config.shared.chain_id.unwrap(),
        })
        .await;
    }
    #[cfg(unix)]
    observe::heap_dump_handler::spawn_heap_dump_handler();
    tracing::info!("file configuration:\n{:#?}", config);
    let reloaded = match config.dynamic_config.as_slice() {
        [] => None,
        dynamic => Some(
            dynamic_config::spawn(
                dynamic,
                configs::loader::load_toml(&args.config).await,
                Configuration::from_table,
            )
            .await
            .expect("failed to start reloading the configuration"),
        ),
    };
    run(config, reloaded).await;
}

/// Runs the orderbook with `config`. `reloaded` holds that configuration with
/// the current overrides applied. Only the parts of the orderbook that read
/// from it follow the overrides while it runs, so far the
/// [`QuoteCompetitions`]. Everything else runs with `config`.
pub async fn run(config: Configuration, reloaded: Option<watch::Receiver<Arc<Configuration>>>) {
    let http_factory = HttpClientFactory::from(config.http_client);

    let ethrpc_args = shared::web3::Arguments::from(&config.shared.ethrpc);
    let web3 = shared::web3::web3(&ethrpc_args, &config.shared.node_url, "base");
    let simulation_web3 = config
        .shared
        .simulation_node_url
        .as_ref()
        .map(|node_url| shared::web3::web3(&ethrpc_args, node_url, "simulation"));

    let chain_id = web3
        .provider
        .get_chain_id()
        .await
        .expect("Could not get chainId");
    if let Some(expected_chain_id) = config.shared.chain_id {
        assert_eq!(
            chain_id, expected_chain_id,
            "connected to node with incorrect chain ID",
        );
    }

    let settlement_contract = match config.shared.contracts.settlement {
        Some(address) => GPv2Settlement::Instance::new(address, web3.provider.clone()),
        None => GPv2Settlement::Instance::deployed(&web3.provider)
            .await
            .expect("load settlement contract"),
    };
    let balances_contract = match config.shared.contracts.balances {
        Some(address) => Balances::Instance::new(address, web3.provider.clone()),
        None => Balances::Instance::deployed(&web3.provider.clone())
            .await
            .expect("load balances contract"),
    };
    let vault_relayer = settlement_contract
        .vaultRelayer()
        .call()
        .await
        .expect("Couldn't get vault relayer address");
    let authenticator = GPv2AllowListAuthentication::Instance::new(
        settlement_contract
            .authenticator()
            .call()
            .await
            .expect("failed to query solver authenticator address"),
        web3.provider.clone(),
    );
    let signatures_contract = match config.shared.contracts.signatures {
        Some(address) => {
            contracts::support::Signatures::Instance::new(address, web3.provider.clone())
        }
        None => contracts::support::Signatures::Instance::deployed(&web3.provider)
            .await
            .expect("load signatures contract"),
    };
    let native_token = match config.shared.contracts.native_token {
        Some(address) => WETH9::Instance::new(address, web3.provider.clone()),
        None => WETH9::Instance::deployed(&web3.provider)
            .await
            .expect("load native token contract"),
    };

    let chain = Chain::try_from(chain_id).expect("incorrect chain ID");

    let balance_overrider = config.price_estimation.balance_overrides.init(web3.clone());
    let signature_validator = signature_validator::validator(
        &web3,
        signature_validator::Contracts {
            settlement: settlement_contract.clone(),
            signatures: signatures_contract,
            vault_relayer,
        },
        balance_overrider.clone(),
    );

    let hooks_contract = match config.shared.contracts.hooks {
        Some(address) => HooksTrampoline::Instance::new(address, web3.provider.clone()),
        None => HooksTrampoline::Instance::deployed(&web3.provider)
            .await
            .expect("load hooks trampoline contract"),
    };
    let hooks_trampoline_address = *hooks_contract.address();

    let flashloan_router_address = config
        .shared
        .contracts
        .flashloan_router
        .or_else(|| FlashLoanRouter::deployment_address(&chain_id))
        .expect("no flashloan router deployment for this chain");

    verify_deployed_contract_constants(&settlement_contract, chain_id)
        .await
        .expect("Deployed contract constants don't match the ones in this binary");
    let domain_separator = DomainSeparator::new(chain_id, *settlement_contract.address());
    let db_config = crate::database::Config {
        max_pool_size: config.database.max_connections.get(),
        statement_timeout: config.database.statement_timeout,
        connection_release_timeout: config.database.connection_release_timeout,
        client_connection_check_interval: config.database.client_connection_check_interval,
    };
    let postgres_write = Postgres::try_new(config.database.write_url.as_str(), db_config.clone())
        .expect("failed to create database");

    let postgres_read = if let Some(db_read_url) = config.database.read_url
        && config.database.write_url != db_read_url
    {
        Postgres::try_new_with_timeout(db_read_url.as_str(), db_config)
            .expect("failed to create read replica database")
    } else {
        postgres_write.clone()
    };

    let balance_fetcher = account_balances::fetcher(
        &web3,
        BalanceSimulator::new(
            settlement_contract.clone(),
            balances_contract.clone(),
            vault_relayer,
            balance_overrider.clone(),
        ),
    );

    let gas_estimators: Vec<gas_price_estimation::GasEstimatorType> = config
        .shared
        .gas_estimators
        .iter()
        .map(shared::arguments::gas_estimator_type_from_config)
        .collect();
    let deny_listed_tokens = DenyListedTokens::new(config.unsupported_tokens);

    let current_block_args = shared::current_block::Arguments::from(&config.shared.current_block);
    let current_block_stream = current_block_args
        .stream(config.shared.node_url.clone(), web3.provider.clone())
        .await
        .unwrap();

    let gas_price_estimator = Arc::new(InstrumentedGasEstimator::new(
        gas_price_estimation::create_priority_estimator(
            http_factory.create(),
            &web3.provider,
            &gas_estimators,
            &current_block_stream,
        )
        .await
        .expect("failed to create gas price estimator"),
    ));

    let token_info_fetcher = Arc::new(CachedTokenInfoFetcher::new(Arc::new(TokenInfoFetcher {
        web3: web3.clone(),
    })));

    let price_estimation = Arc::new(config.price_estimation);
    let mut price_estimator_factory = PriceEstimatorFactory::new(
        price_estimation.clone(),
        config.native_price_estimation.shared.clone(),
        factory::Network {
            web3: web3.clone(),
            simulation_web3,
            chain,
            settlement: *settlement_contract.address(),
            native_token: *native_token.address(),
            authenticator: *authenticator.address(),
            block_stream: current_block_stream.clone(),
            flash_loan_router: flashloan_router_address,
            hooks_trampoline: hooks_trampoline_address,
        },
        factory::Components {
            http_factory: http_client::HttpClientFactory::new(&configs::http_client::HttpClient {
                timeout: http_factory.timeout,
            }),
            deny_listed_tokens: deny_listed_tokens.clone(),
            tokens: token_info_fetcher.clone(),
            quote_id_generator: Arc::new(postgres_write.clone()),
        },
    )
    .await
    .expect("failed to initialize price estimator factory");

    let prices = postgres_write.fetch_latest_prices().await.unwrap();
    let cache = price_estimation::native_price_cache::Cache::new(
        config.native_price_estimation.shared.cache.max_age,
        prices,
    );
    let primary = price_estimator_factory
        .native_price_estimator(
            config.native_price_estimation.estimators.as_slice(),
            config.native_price_estimation.shared.results_required,
            &native_token,
        )
        .await
        .expect("failed to build primary native price estimator");

    let inner: Box<dyn NativePriceEstimating> =
        if let Some(ref fallback_config) = config.native_price_estimation.fallback_estimators {
            let fallback = price_estimator_factory
                .native_price_estimator(
                    fallback_config.as_slice(),
                    config.native_price_estimation.shared.results_required,
                    &native_token,
                )
                .await
                .expect("failed to build fallback native price estimator");
            Box::new(FallbackNativePriceEstimator::new(primary, fallback))
        } else {
            primary
        };

    let native_price_estimator: Arc<dyn NativePriceEstimating> = Arc::new(
        price_estimator_factory
            .caching_native_price_estimator_from_inner(inner, cache)
            .await,
    );

    let order_simulator = price_estimator_factory.settlement_simulator().cloned();
    let quote_competitions = QuoteCompetitions::new(
        quote_competition::Builder {
            factory: price_estimator_factory,
            native: native_price_estimator.clone(),
            gas: gas_price_estimator.clone(),
            fast_results_required: config.native_price_estimation.shared.results_required,
        },
        &config.order_quoting,
        reloaded,
    )
    .expect("failed to build the quote competitions");

    let validity_configuration = OrderValidPeriodConfiguration {
        min: config.order_validation.min_order_validity_period,
        max: config.order_validation.max_order_validity_period,
    };

    let usd_reference_token = shared::fee_engine::UsdReferenceToken::fetch(
        &config.fee_engine,
        token_info_fetcher.as_ref(),
    )
    .await
    .expect("fee engine USD reference token must load");

    let create_quoter = |price_estimator: Arc<dyn CompetitionPriceEstimating>| {
        OrderQuoter::new(
            price_estimator,
            native_price_estimator.clone(),
            gas_price_estimator.clone(),
            Arc::new(postgres_write.clone()),
            order_quoting::Validity {
                eip1271_onchain_quote: chrono::Duration::from_std(
                    config.order_quoting.eip1271_onchain_quote_validity,
                )
                .unwrap(),
                presign_onchain_quote: chrono::Duration::from_std(
                    config.order_quoting.presign_onchain_quote_validity,
                )
                .unwrap(),
                standard_quote: chrono::Duration::from_std(
                    config.order_quoting.standard_offchain_quote_validity,
                )
                .unwrap(),
                fast_path_quote: chrono::Duration::from_std(
                    config.order_quoting.fast_path_quote_validity,
                )
                .unwrap(),
            },
            price_estimation.quote_timeout,
            price_estimation.max_quote_timeout,
            usd_reference_token.address,
        )
    };

    let verified_quoter = Arc::new(
        create_quoter(quote_competitions.verified.clone())
            .with_streaming_estimator(quote_competitions.verified),
    );

    let optimal_quoter = Arc::new(
        create_quoter(quote_competitions.unverified.clone())
            .with_streaming_estimator(quote_competitions.unverified),
    );

    // Fast quoting is able to return early and if none of the produced quotes
    // are verifiable we are left with no quote at all. Since fast estimates
    // don't make any promises on correctness we can just skip quote
    // verification for them.
    let fast_quoter = Arc::new(create_quoter(quote_competitions.fast));

    let app_data_validator = Validator::new(config.app_data_size_limit);

    let validator_simulator = order_simulator.clone().map(|settlement_simulator| {
        let simulator: Arc<dyn shared::order_creation_simulation::OrderSimulating> = Arc::new(
            shared::order_creation_simulation::OrderCreationSimulator::new(settlement_simulator),
        );
        OrderSimulator {
            simulator,
            timeout: config.order_simulation_timeout,
            ignore_legacy_checks_for_lenders: config
                .order_simulation_ignore_legacy_checks_for_lenders
                .clone(),
            enforce_for_flashloans: config.order_simulation_enforce_for_flashloans,
        }
    });
    assert!(
        validator_simulator.is_some()
            || config
                .order_simulation_ignore_legacy_checks_for_lenders
                .is_empty(),
        "order-simulation-ignore-legacy-checks-for-lenders requires simulation-node-url"
    );
    assert!(
        validator_simulator.is_some() || !config.order_simulation_enforce_for_flashloans,
        "order-simulation-enforce-for-flashloans requires simulation-node-url"
    );

    // Shared between the fast-path limit-price check in `OrderValidator` and
    // the quote-time volume fee adjustment in `QuoteHandler` so a single
    // configuration change propagates everywhere.
    let volume_fees = Arc::new(
        shared::fee_engine::FeeEngineVolumeFees::new(
            &config.fee_engine,
            usd_reference_token,
            chain,
            *native_token.address(),
            config.order_validation.canonical_batch_interval.is_some(),
        )
        .expect("fee engine rules must load"),
    );

    let order_validator = OrderValidator::new(
        native_token.clone(),
        Arc::new(order_validation::banned::Users::new(config.banned_users)),
        validity_configuration,
        config.eip1271_skip_creation_validation,
        deny_listed_tokens.clone(),
        hooks_contract,
        verified_quoter.clone(),
        balance_fetcher,
        signature_validator,
        validator_simulator,
        Arc::new(postgres_write.clone()),
        config.order_validation.max_limit_orders_per_user,
        app_data_validator.clone(),
        config.order_validation.max_gas_per_order,
        config.order_validation.same_tokens_policy,
        volume_fees.clone(),
        order_validation::wrappers::Validator::new(authenticator, *settlement_contract.address()),
    )
    .with_canonical_batch_interval(config.order_validation.canonical_batch_interval);
    let order_validator = Arc::new(order_validator);
    let ipfs = config
        .ipfs
        .map(|ipfs| {
            let pinata_query = ipfs
                .auth_token
                .map(|auth| format!("pinataGatewayToken={}", *auth));
            Ipfs::new(http_factory.builder(), ipfs.gateway, pinata_query)
        })
        .map(IpfsAppData::new);
    let app_data = Arc::new(crate::app_data::Registry::new(
        app_data_validator,
        postgres_write.clone(),
        ipfs,
        config.app_data_cache_max_bytes,
    ));

    let orderbook = Arc::new(Orderbook::new(
        domain_separator,
        *settlement_contract.address(),
        postgres_write.clone(),
        postgres_read.clone(),
        order_validator.clone(),
        app_data.clone(),
        config.active_order_competition_threshold,
        order_simulator,
    ));

    check_database_connection(orderbook.as_ref()).await;
    let quotes = QuoteHandler::new(
        order_validator,
        optimal_quoter.clone(),
        app_data.clone(),
        volume_fees,
        token_info_fetcher.clone(),
        *native_token.address(),
    )
    .with_verified_quoter(verified_quoter.clone())
    .with_fast_quoter(fast_quoter)
    .with_streaming_quoters(optimal_quoter, verified_quoter);

    let (shutdown_sender, shutdown_receiver) = tokio::sync::oneshot::channel();
    let serve_api = serve_api(
        postgres_write,
        postgres_read,
        orderbook.clone(),
        quotes,
        app_data,
        config.bind_address,
        async {
            let _ = shutdown_receiver.await;
        },
        native_price_estimator,
        price_estimation.quote_timeout,
        current_block_stream,
        config.hide_competition_before_deadline,
        config.order_validation.canonical_batch_interval,
        config.order_validation.min_order_validity_period,
    );

    let mut metrics_address = config.bind_address;
    metrics_address.set_port(DEFAULT_METRICS_PORT);
    tracing::info!(%metrics_address, "serving metrics");
    let metrics_task = serve_metrics(
        orderbook,
        metrics_address,
        Default::default(),
        Default::default(),
    );

    futures::pin_mut!(serve_api);
    tokio::select! {
        result = &mut serve_api => panic!("API task exited {result:?}"),
        result = metrics_task => panic!("metrics task exited {result:?}"),
        _ = observe::shutdown::shutdown_signal() => {
            tracing::info!("Gracefully shutting down API");
            shutdown_sender.send(()).expect("failed to send shutdown signal");
            match tokio::time::timeout(Duration::from_secs(10), serve_api).await {
                Ok(inner) => inner.expect("API failed during shutdown"),
                Err(_) => panic!("API shutdown exceeded timeout"),
            }
        }
    };
}

async fn check_database_connection(orderbook: &Orderbook) {
    orderbook
        .get_order(&Default::default())
        .await
        .expect("failed to connect to database");
}

#[expect(clippy::too_many_arguments)]
fn serve_api(
    database: Postgres,
    database_replica: Postgres,
    orderbook: Arc<Orderbook>,
    quotes: QuoteHandler,
    app_data: Arc<crate::app_data::Registry>,
    address: SocketAddr,
    shutdown_receiver: impl Future<Output = ()> + Send + 'static,
    native_price_estimator: Arc<dyn NativePriceEstimating>,
    quote_timeout: Duration,
    current_block_stream: ethrpc::block_stream::CurrentBlockWatcher,
    hide_competition_before_deadline: bool,
    canonical_batch_interval: Option<CanonicalBatchInterval>,
    min_order_validity_period: Duration,
) -> JoinHandle<()> {
    let app = api::handle_all_routes(
        database,
        database_replica,
        orderbook,
        quotes,
        app_data,
        native_price_estimator,
        quote_timeout,
        current_block_stream,
        hide_competition_before_deadline,
        canonical_batch_interval,
        min_order_validity_period,
    );
    tracing::info!(%address, "serving order book");

    task::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(err) => {
                tracing::error!(?err, "failed to bind server");
                return;
            }
        };
        // Build the routes once: serving the `Router` itself deep-clones every
        // route, middleware included, per accepted connection.
        if let Err(err) = axum::serve(listener, app.into_make_service())
            .with_graceful_shutdown(shutdown_receiver)
            .await
        {
            tracing::error!(?err, "server error");
        }
    })
}

/// Check that important constants such as the EIP 712 Domain Separator and
/// Order Type Hash used in this binary match the ones on the deployed
/// contract instance. Signature inconsistencies due to a mismatch of these
/// constants are hard to debug.
async fn verify_deployed_contract_constants(
    contract: &GPv2Settlement::Instance,
    chain_id: u64,
) -> Result<()> {
    let provider = contract.provider();
    let bytecode = const_hex::encode(
        provider
            .get_code_at(*contract.address())
            .await
            .context("Could not load deployed bytecode")?
            .0,
    );

    let domain_separator = DomainSeparator::new(chain_id, *contract.address());
    if !bytecode.contains(&const_hex::encode(domain_separator.0)) {
        return Err(anyhow!("Bytecode did not contain domain separator"));
    }

    if !bytecode.contains(&const_hex::encode(model::order::OrderData::TYPE_HASH)) {
        return Err(anyhow!("Bytecode did not contain order type hash"));
    }
    Ok(())
}
