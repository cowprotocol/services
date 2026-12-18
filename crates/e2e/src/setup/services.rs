use {
    super::TestAccount,
    crate::{
        nodes::NODE_WS_HOST,
        setup::{
            Contracts,
            OnchainComponents,
            TIMEOUT,
            colocation::{self, SolverEngine},
            wait_for_condition,
        },
    },
    alloy::{
        primitives::{Address, B256, U256},
        providers::ext::AnvilApi,
    },
    app_data::{AppDataDocument, AppDataHash},
    autopilot::infra::persistence::dto,
    configs::{
        autopilot::{
            Configuration,
            ethflow::EthflowConfig,
            native_price::NativePriceConfig,
            run_loop::RunLoopConfig,
        },
        fee_engine::FeeEngineConfig,
        native_price_estimators::{NativePriceEstimator, NativePriceEstimators},
        order_quoting::{ExternalSolver, OrderQuoting},
        shared::{GasEstimatorType, SharedConfig},
        test_util::TestDefault,
    },
    ethrpc::Web3,
    model::{
        AuctionId,
        order::{CancellationPayload, Order, OrderCreation, OrderUid},
        quote::{NativeTokenPrice, OrderQuoteRequest, OrderQuoteResponse},
        solver_competition_v2,
        trade::Trade,
    },
    reqwest::{Client, StatusCode, Url},
    sqlx::{Connection, Executor, Row},
    std::{ops::DerefMut, str::FromStr, time::Duration},
    tokio::task::JoinHandle,
};

pub const API_HOST: &str = "http://127.0.0.1:8080";
pub const ORDERS_ENDPOINT: &str = "/api/v1/orders";
pub const QUOTING_ENDPOINT: &str = "/api/v1/quote";
pub const ACCOUNT_ENDPOINT: &str = "/api/v1/account";
pub const AUCTION_ENDPOINT: &str = "/api/v1/auction";
pub const TRADES_ENDPOINT: &str = "/api/v2/trades";
pub const VERSION_ENDPOINT: &str = "/api/v1/version";
pub const READY_ENDPOINT: &str = "/api/v1/ready";
pub const SOLVER_COMPETITION_ENDPOINT: &str = "/api/v2/solver_competition";
const LOCAL_DB_URL: &str = "postgresql://";

fn order_status_endpoint(uid: &OrderUid) -> String {
    format!("/api/v1/orders/{uid}/status")
}

fn orders_for_tx_endpoint(tx_hash: &B256) -> String {
    format!("/api/v1/transactions/{tx_hash:?}/orders")
}

fn orders_for_owner(owner: &Address, offset: u64, limit: u64) -> String {
    format!("{ACCOUNT_ENDPOINT}/{owner:?}/orders?offset={offset}&limit={limit}")
}

/// Default per-auction solve deadline used by [`Services`] when a test does
/// not override [`Services::min_solve_deadline`].
pub const DEFAULT_MIN_SOLVE_TIME: Duration = Duration::from_millis(200);

pub struct ServicesBuilder {
    timeout: Duration,
}

impl Default for ServicesBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl ServicesBuilder {
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_secs(10),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub async fn build(self, onchain_components: &OnchainComponents) -> Services<'_> {
        Services {
            contracts: onchain_components.contracts(),
            http: Client::builder().timeout(self.timeout).build().unwrap(),
            db: sqlx::PgPool::connect(LOCAL_DB_URL).await.unwrap(),
            web3: onchain_components.web3(),
            min_solve_deadline: DEFAULT_MIN_SOLVE_TIME,
        }
    }
}

#[derive(Default)]
pub struct ExtraServiceArgs {
    pub api: Vec<String>,
    pub autopilot: Vec<String>,
}

/// Wrapper over offchain services.
/// Exposes various utility methods for tests.
pub struct Services<'a> {
    contracts: &'a Contracts,
    http: Client,
    db: Db,
    web3: &'a Web3,
    /// Per-auction `/solve` deadline enforced by the autopilot. Defaults to
    /// [`DEFAULT_MIN_SOLVE_TIME`] (200 ms) but latency-sensitive tests (notably
    /// forked tests whose RPC round trips dominate on CI, or anything crossing
    /// an extra mocked HTTP service) can bump this before starting the
    /// protocol.
    pub min_solve_deadline: Duration,
}

impl<'a> Services<'a> {
    pub async fn new(onchain_components: &'a OnchainComponents) -> Services<'a> {
        Self {
            contracts: onchain_components.contracts(),
            http: Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            db: sqlx::PgPool::connect(LOCAL_DB_URL).await.unwrap(),
            web3: onchain_components.web3(),
            min_solve_deadline: DEFAULT_MIN_SOLVE_TIME,
        }
    }

    pub fn builder() -> ServicesBuilder {
        ServicesBuilder::new()
    }

    fn shared_config(&self) -> configs::shared::SharedConfig {
        configs::shared::SharedConfig {
            current_block: configs::shared::CurrentBlockConfig {
                poll_interval: Some(Duration::from_secs(1)),
                ws_url: Some(NODE_WS_HOST.parse().unwrap()),
            },
            simulation_node_url: Some("http://localhost:8545".parse().unwrap()),
            contracts: configs::shared::ContractAddresses {
                settlement: Some(*self.contracts.gp_settlement.address()),
                balances: Some(*self.contracts.balances.address()),
                signatures: Some(*self.contracts.signatures.address()),
                native_token: Some(*self.contracts.weth.address()),
                hooks: Some(*self.contracts.hooks.address()),
                balancer_v2_vault: Some(*self.contracts.balancer_vault.address()),
                flashloan_router: self
                    .contracts
                    .flashloan_router
                    .as_ref()
                    .map(|c| *c.address()),
            },
            ..Default::default()
        }
    }

    /// `fee_engine` with the USDC of the test chain as the USD reference
    /// token if it names the zero address of `FeeEngineConfig::test_default`.
    fn fee_engine_config(&self, mut fee_engine: FeeEngineConfig) -> FeeEngineConfig {
        if fee_engine.usd_reference_token.is_zero() {
            fee_engine.usd_reference_token = self.contracts.usdc;
        }
        fee_engine
    }

    /// Start the autopilot service in a background task.
    /// Uses [`Self::min_solve_deadline`] as the per-auction solve deadline.
    /// Allows to externally control the shutdown of autopilot.
    pub async fn start_autopilot_with_shutdown_controller(
        &self,
        config: configs::autopilot::Configuration,
        control: autopilot::shutdown_controller::ShutdownController,
    ) -> JoinHandle<()> {
        let ethflow_contracts = self
            .contracts
            .ethflows
            .iter()
            .map(|c| *c.address())
            .collect::<Vec<_>>();

        let config = configs::autopilot::Configuration {
            shared: self.shared_config(),
            fee_engine: self.fee_engine_config(config.fee_engine),
            ethflow: EthflowConfig {
                contracts: ethflow_contracts,
                ..config.ethflow
            },
            run_loop: RunLoopConfig {
                min_solve_time: self.min_solve_deadline,
                ..config.run_loop
            },
            ..config
        };

        let join_handle = tokio::task::spawn(autopilot::run(config, control));
        self.wait_until_autopilot_ready().await;

        join_handle
    }

    /// Start the autopilot service in a background task.
    /// Uses [`Self::min_solve_deadline`] as the per-auction solve deadline.
    pub async fn start_autopilot(
        &self,
        config: configs::autopilot::Configuration,
    ) -> JoinHandle<()> {
        self.start_autopilot_with_shutdown_controller(
            config,
            autopilot::shutdown_controller::ShutdownController::default(),
        )
        .await
    }

    /// Start the api service in a background tasks.
    /// Wait until the service is responsive.
    pub async fn start_api(&self, config: configs::orderbook::Configuration) {
        let config = configs::orderbook::Configuration {
            shared: self.shared_config(),
            fee_engine: self.fee_engine_config(config.fee_engine),
            ..config
        };

        // With `[[dynamic-config]]` sections, the orderbook follows the
        // overrides as it does when it is started from a configuration file.
        let reloaded = match config.dynamic_config.as_slice() {
            [] => None,
            dynamic => Some(
                dynamic_config::spawn(
                    dynamic,
                    toml::Table::try_from(&config).expect("the configuration is TOML"),
                    configs::orderbook::Configuration::from_table,
                )
                .await
                .expect("failed to start reloading the configuration"),
            ),
        };
        tokio::task::spawn(orderbook::run(config, reloaded));

        Self::wait_for_api_to_come_up().await;
    }

    /// Starts a basic version of the protocol with a single baseline solver.
    pub async fn start_protocol(&self, solver: TestAccount) {
        self.start_protocol_with_args(
            configs::autopilot::Configuration::test("test_solver", solver.address()),
            configs::orderbook::Configuration::test_default(),
            solver,
        )
        .await;
    }

    pub async fn start_protocol_with_args(
        &self,
        autopilot_config: configs::autopilot::Configuration,
        orderbook_config: configs::orderbook::Configuration,
        solver: TestAccount,
    ) {
        self.start_protocol_with_args_and_solver_fee(autopilot_config, orderbook_config, solver, 0)
            .await;
    }

    pub async fn start_protocol_with_args_and_solver_fee(
        &self,
        autopilot_config: configs::autopilot::Configuration,
        orderbook_config: configs::orderbook::Configuration,
        solver: TestAccount,
        solver_fee_bps: u32,
    ) {
        colocation::start_driver(
            self.contracts,
            vec![
                colocation::start_baseline_solver_with_solver_fee(
                    "test_solver".into(),
                    solver.clone(),
                    *self.contracts.weth.address(),
                    vec![],
                    1,
                    true,
                    solver_fee_bps,
                )
                .await,
            ],
            colocation::LiquidityProvider::UniswapV2,
        );

        let test_quoter = ExternalSolver::new("test_quoter", "http://localhost:11088/test_solver");

        let autopilot_config = Configuration {
            order_quoting: OrderQuoting {
                price_estimation_drivers: vec![test_quoter.clone()],
                ..autopilot_config.order_quoting
            },
            shared: SharedConfig {
                gas_estimators: vec![GasEstimatorType::Driver {
                    url: Url::from_str("http://localhost:11088/gasprice").unwrap(),
                }],
                ..autopilot_config.shared
            },
            ..autopilot_config
        };
        let orderbook_config = configs::orderbook::Configuration {
            order_quoting: OrderQuoting {
                price_estimation_drivers: vec![test_quoter],
                ..orderbook_config.order_quoting
            },
            shared: SharedConfig {
                gas_estimators: vec![GasEstimatorType::Driver {
                    url: Url::from_str("http://localhost:11088/gasprice").unwrap(),
                }],
                ..orderbook_config.shared
            },
            ..orderbook_config
        };

        tokio::join!(
            self.start_autopilot(autopilot_config),
            self.start_api(orderbook_config),
        );
    }

    /// Starts a basic version of the protocol with a single external solver.
    /// Optionally starts a baseline solver and uses it for price estimation.
    pub async fn start_protocol_external_solver(
        &mut self,
        solver: TestAccount,
        solver_endpoint: Option<Url>,
        run_baseline: bool,
    ) {
        // configure mainnet's actual solve deadline
        self.min_solve_deadline = Duration::from_secs(7);
        let external_solver_endpoint =
            solver_endpoint.unwrap_or("http://localhost:8000/".parse().unwrap());

        let mut solvers = vec![SolverEngine {
            name: "test_solver".into(),
            account: solver.clone(),
            endpoint: external_solver_endpoint,
            base_tokens: vec![],
            merge_solutions: true,
            solver_fee_bps: 0,
            absolute_slippage: None,
            submission_keys: vec![],
        }];

        let shared_native_price_config = configs::native_price::NativePriceConfig {
            cache: configs::native_price::CacheConfig {
                max_age: Duration::from_secs(2),
                ..Default::default()
            },
            ..Default::default()
        };

        // Create TOML config files
        let autopilot_config = Configuration {
            native_price_estimation: {
                if run_baseline {
                    NativePriceConfig {
                        estimators: NativePriceEstimators::new(vec![vec![
                            NativePriceEstimator::driver(
                                "test_quoter".to_string(),
                                Url::from_str("http://localhost:11088/baseline_solver").unwrap(),
                            ),
                            NativePriceEstimator::driver(
                                "test_solver".to_string(),
                                Url::from_str("http://localhost:11088/test_solver").unwrap(),
                            ),
                        ]]),
                        shared: shared_native_price_config.clone(),
                        ..NativePriceConfig::test_default()
                    }
                } else {
                    NativePriceConfig {
                        estimators: NativePriceEstimators::new(vec![vec![
                            NativePriceEstimator::driver(
                                "test_quoter".to_string(),
                                Url::from_str("http://localhost:11088/test_solver").unwrap(),
                            ),
                        ]]),
                        shared: shared_native_price_config,
                        ..NativePriceConfig::test_default()
                    }
                }
            },
            ..Configuration::test("test_solver", solver.address())
        };

        let drivers = if run_baseline {
            solvers.push(
                colocation::start_baseline_solver(
                    "baseline_solver".into(),
                    solver.clone(),
                    *self.contracts.weth.address(),
                    vec![],
                    1,
                    true,
                )
                .await,
            );

            // Here we call the baseline_solver "test_quoter" to make the native
            // price estimation use the baseline_solver instead of
            // the test_quoter
            vec![
                ExternalSolver::new("test_quoter", "http://localhost:11088/baseline_solver"),
                ExternalSolver::new("test_solver", "http://localhost:11088/test_solver"),
            ]
        } else {
            vec![ExternalSolver::new(
                "test_quoter",
                "http://localhost:11088/test_solver",
            )]
        };

        let autopilot_config = Configuration {
            order_quoting: OrderQuoting::test_with_drivers(drivers.clone()),
            ..autopilot_config
        };
        let orderbook_config = configs::orderbook::Configuration {
            order_quoting: OrderQuoting::test_with_drivers(drivers),
            ..configs::orderbook::Configuration::test_default()
        };

        colocation::start_driver(
            self.contracts,
            solvers,
            colocation::LiquidityProvider::UniswapV2,
        );

        tokio::join!(
            self.start_autopilot(autopilot_config),
            self.start_api(orderbook_config),
        );
    }

    async fn wait_for_api_to_come_up() {
        let is_up = || async {
            reqwest::get(format!("{API_HOST}{READY_ENDPOINT}"))
                .await
                .is_ok()
        };

        tracing::info!("Waiting for API to come up.");
        wait_for_condition(TIMEOUT, is_up)
            .await
            .expect("waiting for API timed out");
    }

    async fn wait_until_autopilot_ready(&self) {
        let is_up = || async {
            let mut db = self.db.acquire().await.unwrap();
            const QUERY: &str = "SELECT COUNT(*) FROM auctions";
            let count: i64 = sqlx::query_scalar(QUERY)
                .fetch_one(db.deref_mut())
                .await
                .unwrap();
            self.mint_block().await;
            count > 0
        };
        wait_for_condition(TIMEOUT, is_up)
            .await
            .expect("waiting for autopilot timed out");
    }

    /// Fetches the current auction. Don't use this as a synchronization
    /// mechanism in tests because that is prone to race conditions
    /// which would make tests flaky.
    pub async fn get_auction(&self) -> dto::Auction {
        let response = self
            .http
            .get(format!("{API_HOST}{AUCTION_ENDPOINT}"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        assert_eq!(status, StatusCode::OK, "{body}");

        serde_json::from_str(&body).unwrap()
    }

    pub async fn get_solver_competition(
        &self,
        hash: B256,
    ) -> Result<solver_competition_v2::Response, StatusCode> {
        let response = self
            .http
            .get(format!(
                "{API_HOST}{SOLVER_COMPETITION_ENDPOINT}/by_tx_hash/{hash:?}"
            ))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err(code),
        }
    }

    pub async fn get_latest_solver_competition(
        &self,
    ) -> Result<solver_competition_v2::Response, StatusCode> {
        let response = self
            .http
            .get(format!("{API_HOST}{SOLVER_COMPETITION_ENDPOINT}/latest"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();
        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err(code),
        }
    }

    pub async fn get_solver_competition_unfiltered(
        &self,
        auction_id: AuctionId,
    ) -> Result<solver_competition_v2::Response, StatusCode> {
        let response = self
            .http
            .get(format!(
                "{API_HOST}/restricted/api/v2/solver_competition/{auction_id}"
            ))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err(code),
        }
    }

    pub async fn get_trades(&self, order: &OrderUid) -> Result<Vec<Trade>, StatusCode> {
        let url = format!("{API_HOST}/api/v2/trades?orderUid={order}");
        let response = self.http.get(url).send().await.unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err(code),
        }
    }

    /// Create an [`Order`].
    /// If the response status code is not `201`, return the status and the
    /// body.
    pub async fn create_order(
        &self,
        order: &OrderCreation,
    ) -> Result<OrderUid, (StatusCode, String)> {
        tracing::info!("Creating order: {order:?}");
        let placement = self
            .http
            .post(format!("{API_HOST}{ORDERS_ENDPOINT}"))
            .json(order)
            .send()
            .await
            .unwrap();

        let status = placement.status();
        let body = placement.text().await.unwrap();

        match status {
            StatusCode::CREATED => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    /// Submit an [`model::quote::OrderQuote`].
    /// If the response status is not `200`, return the status and the body.
    pub async fn submit_quote(
        &self,
        quote: &OrderQuoteRequest,
    ) -> Result<OrderQuoteResponse, (StatusCode, String)> {
        let quoting = self
            .http
            .post(format!("{API_HOST}{QUOTING_ENDPOINT}"))
            .json(&quote)
            .send()
            .await
            .unwrap();

        let status = quoting.status();
        let body = quoting.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    pub async fn get_native_price(
        &self,
        token: &Address,
    ) -> Result<NativeTokenPrice, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}/api/v1/token/{token:?}/native_price"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    /// Retrieve an [`Order`]. If the respons status is not `200`, return the
    /// status and the body.
    pub async fn get_order(&self, uid: &OrderUid) -> Result<Order, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}{ORDERS_ENDPOINT}/{uid}"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    pub async fn get_order_status(
        &self,
        uid: &OrderUid,
    ) -> Result<orderbook::dto::order::Status, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}{}", order_status_endpoint(uid)))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => {
                Ok(serde_json::from_str::<orderbook::dto::order::Status>(&body).unwrap())
            }
            code => Err((code, body)),
        }
    }

    pub async fn get_orders_for_tx(
        &self,
        tx_hash: &B256,
    ) -> Result<Vec<Order>, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}{}", orders_for_tx_endpoint(tx_hash)))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    pub async fn get_orders_for_owner(
        &self,
        owner: &Address,
        offset: u64,
        limit: u64,
    ) -> Result<Vec<Order>, (StatusCode, String)> {
        let response = self
            .http
            .get(format!(
                "{API_HOST}{}",
                orders_for_owner(owner, offset, limit)
            ))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    pub async fn get_app_data_document(
        &self,
        app_data: AppDataHash,
    ) -> Result<AppDataDocument, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}/api/v1/app_data/{app_data:?}"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    pub async fn get_app_data(
        &self,
        app_data: AppDataHash,
    ) -> Result<String, (StatusCode, String)> {
        Ok(self.get_app_data_document(app_data).await?.full_app_data)
    }

    pub async fn put_app_data_document(
        &self,
        app_data: Option<AppDataHash>,
        document: AppDataDocument,
    ) -> Result<String, (StatusCode, String)> {
        let url = match app_data {
            Some(app_data) => format!("{API_HOST}/api/v1/app_data/{app_data:?}"),
            None => format!("{API_HOST}/api/v1/app_data"),
        };
        let response = self.http.put(url).json(&document).send().await.unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        if status.is_success() {
            let body = serde_json::from_str::<String>(&body).unwrap();
            Ok(body)
        } else {
            Err((status, body))
        }
    }

    pub async fn put_app_data(
        &self,
        app_data: Option<AppDataHash>,
        full_app_data: &str,
    ) -> Result<String, (StatusCode, String)> {
        self.put_app_data_document(
            app_data,
            AppDataDocument {
                full_app_data: full_app_data.to_owned(),
            },
        )
        .await
    }

    /// Get trades with pagination (v2 endpoint)
    pub async fn get_trades_v2(
        &self,
        order_uid: Option<&OrderUid>,
        owner: Option<&Address>,
        offset: u64,
        limit: u64,
    ) -> Result<Vec<Trade>, (StatusCode, String)> {
        let mut query_params = vec![("offset", offset.to_string()), ("limit", limit.to_string())];
        if let Some(uid) = order_uid {
            query_params.push(("orderUid", uid.to_string()));
        }
        if let Some(owner_addr) = owner {
            query_params.push(("owner", owner_addr.to_string()));
        }

        let url = Url::from_str(format!("{API_HOST}/api/v2/trades").as_str())
            .expect("string should be a valid URL");

        let response = self
            .http
            .get(url)
            .query(&query_params)
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    /// Get token metadata
    pub async fn get_token_metadata(
        &self,
        token: &Address,
    ) -> Result<orderbook::dto::TokenMetadata, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}/api/v1/token/{token:?}/metadata"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    /// Get API version
    pub async fn get_api_version(&self) -> Result<String, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}{VERSION_ENDPOINT}"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(body),
            code => Err((code, body)),
        }
    }

    /// Get when the next canonical batch starts.
    pub async fn get_canonical_batch_schedule(
        &self,
    ) -> Result<serde_json::Value, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}/api/v1/canonical_batch_schedule"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    /// Cancel a single order (deprecated endpoint)
    pub async fn cancel_order_single(
        &self,
        uid: &OrderUid,
        payload: &CancellationPayload,
    ) -> Result<String, (StatusCode, String)> {
        let response = self
            .http
            .delete(format!("{API_HOST}{ORDERS_ENDPOINT}/{uid}"))
            .json(payload)
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => Ok(serde_json::from_str(&body).unwrap()),
            code => Err((code, body)),
        }
    }

    /// Get total surplus for a user (unstable endpoint)
    pub async fn get_user_total_surplus(
        &self,
        user: &Address,
    ) -> Result<U256, (StatusCode, String)> {
        let response = self
            .http
            .get(format!("{API_HOST}/api/v1/users/{user:?}/total_surplus"))
            .send()
            .await
            .unwrap();

        let status = response.status();
        let body = response.text().await.unwrap();

        match status {
            StatusCode::OK => {
                // Parse JSON response manually to extract totalSurplus
                let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                let total_surplus_str = json["totalSurplus"].as_str().unwrap();
                Ok(U256::from_str_radix(total_surplus_str, 10).unwrap())
            }
            code => Err((code, body)),
        }
    }

    pub fn client(&self) -> &Client {
        &self.http
    }

    /// Returns the underlying postgres connection pool that can be used do
    /// execute raw SQL queries.
    pub fn db(&self) -> &Db {
        &self.db
    }

    async fn mint_block(&self) {
        tracing::info!("mining block");
        self.web3.provider.evm_mine(None).await.unwrap();
    }
}

/// Opens a single transaction that first ensures the e2e read-only role
/// exists and then clears the database. Runs the tx under an exclusive
/// lock to avoid concurrent calls to this function causing deadlocks.
pub async fn prepare_database_for_test() {
    tracing::info!("Preparing database for test.");
    let mut db = sqlx::PgConnection::connect(LOCAL_DB_URL)
        .await
        .expect("Database connection error");
    let mut db: sqlx::Transaction<'_, sqlx::Postgres> = db
        .begin()
        .await
        .expect("Database transaction creation error");

    // Serialize concurrent setup attempts across processes to avoid deadlocks.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('e2e_test_setup')::bigint)")
        .execute(db.deref_mut())
        .await
        .expect("failed to acquire advisory lock for readonly user setup");

    ensure_readonly_role(&mut db).await;

    database::clear_DANGER_(&mut db)
        .await
        .expect("failed to clear database");

    db.commit().await.expect("Transaction commit error");
}

/// Ensures the `readonly` role exists in the database, creating it with the
/// expected privileges if missing.
async fn ensure_readonly_role(db: &mut sqlx::Transaction<'_, sqlx::Postgres>) {
    let readonly_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'readonly')")
            .fetch_one(&mut **db)
            .await
            .expect("failed to check for readonly role");
    if readonly_exists {
        tracing::info!("Read-only user exists");
        return;
    }

    let current_db: String = db
        .fetch_one("SELECT current_database();")
        .await
        .expect("Current database name fetching error")
        .get(0);
    db.execute(
        format!(
            r#"
    CREATE ROLE readonly WITH LOGIN PASSWORD 'password';
    GRANT CONNECT ON DATABASE "{current_db}" TO readonly;
    GRANT USAGE ON SCHEMA public TO readonly;
    GRANT SELECT ON ALL TABLES IN SCHEMA public TO readonly;
    GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO readonly;
    ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO readonly;
    ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON SEQUENCES TO readonly;
    "#
        )
        .as_str(),
    )
    .await
    .expect("Read-only user creation failed");
    tracing::info!("Read-only user created");
}

pub type Db = sqlx::Pool<sqlx::Postgres>;
