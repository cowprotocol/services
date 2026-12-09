pub use load::load;
use {
    crate::{infra, infra::mempool::RevertProtection},
    alloy::{eips::BlockNumberOrTag, primitives::Address},
    anyhow::Context,
    configs::gas_price_estimation::{default_past_blocks, default_reward_percentile},
    eth_domain_types as eth,
    number::serialization::HexOrDecimalU256,
    reqwest::Url,
    serde::{Deserialize, Deserializer},
    serde_ext::Env,
    serde_with::serde_as,
    solver::solver::Arn,
    std::{collections::HashMap, num::NonZeroUsize, str::FromStr, time::Duration},
};

mod load;

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Config {
    /// Optionally specify the chain ID that that driver is configured for.
    /// Note that the actual chain ID is fetched from the configured Ethereum
    /// RPC endpoint, and the driver will exit if it does not match this
    /// value.
    chain_id: Option<u64>,

    /// Disable access list simulation, useful for environments that don't
    /// support this, such as less popular blockchains.
    #[serde(default)]
    disable_access_list_simulation: bool,

    /// Disable gas simulation and always use this fixed gas value instead. This
    /// can be useful for testing, but shouldn't be used in production since it
    /// will cause the driver to return invalid scores.
    #[serde_as(as = "Option<serde_ext::U256>")]
    disable_gas_simulation: Option<eth::U256>,

    /// Defines the gas estimator to use.
    #[serde(default)]
    gas_estimator: GasEstimatorType,

    /// Parameters related to settlement submission.
    submission: SubmissionConfig,

    /// Override smart contract addresses.
    #[serde(default)]
    contracts: ContractsConfig,

    /// Liquidity sources notifier configuration.
    liquidity_sources_notifier: Option<LiquiditySourcesNotifier>,

    #[serde(rename = "solver")]
    solvers: Vec<SolverConfig>,

    /// Named groups of tokens that a solver's `token-supported` refers to by
    /// name instead of by address. Shared by all solvers of this driver so
    /// the addresses only have to be listed once.
    #[serde(default)]
    token_groups: HashMap<String, Vec<eth::Address>>,

    #[serde(default)]
    liquidity: LiquidityConfig,

    /// Defines order prioritization strategies that will be applied in the
    /// specified order.
    #[serde(
        rename = "order-priority",
        default = "default_order_priority_strategies"
    )]
    order_priority_strategies: Vec<OrderPriorityStrategy>,

    /// Configuration for the app-data fetching.
    #[serde(default, flatten)]
    app_data_fetching: AppDataFetching,

    /// Whether the flashloans feature is enabled.
    #[serde(default)]
    flashloans_enabled: bool,

    #[serde_as(as = "HexOrDecimalU256")]
    tx_gas_limit: eth::U256,

    #[serde(default)]
    simulator: configs::simulator::Config,

    /// Http client factory config
    #[serde(default)]
    http: configs::http_client::HttpClient,

    /// Settings for the on-chain balance cache.
    #[serde(default)]
    balance_cache: configs::balance_cache::BalanceCacheConfig,

    /// Settings for the Ethereum RPC client.
    #[serde(default)]
    ethrpc: EthRpcConfig,
}

/// Settings for the Ethereum RPC client. The driver uses only `timeout`. It
/// accepts the other keys but does not use them yet. The CLI arguments set
/// the batch size and the concurrency limit.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct EthRpcConfig {
    /// Maximum number of RPC calls in one batch request. Not used yet.
    #[serde(default = "default_ethrpc_max_batch_size")]
    pub max_batch_size: usize,

    /// Maximum number of concurrent batch requests to the node. Not used yet.
    #[serde(default = "default_ethrpc_max_concurrent_requests")]
    pub max_concurrent_requests: usize,

    /// Time to wait for more calls before the driver sends an incomplete
    /// batch. Not used yet.
    #[serde(with = "humantime_serde", default)]
    pub batch_delay: Duration,

    /// Maximum time for one HTTP request to the node. A batch is one request.
    #[serde(with = "humantime_serde", default = "default_ethrpc_timeout")]
    pub timeout: Duration,
}

impl Default for EthRpcConfig {
    fn default() -> Self {
        Self {
            max_batch_size: default_ethrpc_max_batch_size(),
            max_concurrent_requests: default_ethrpc_max_concurrent_requests(),
            batch_delay: Duration::ZERO,
            timeout: default_ethrpc_timeout(),
        }
    }
}

fn default_ethrpc_max_batch_size() -> usize {
    20
}

fn default_ethrpc_max_concurrent_requests() -> usize {
    10
}

fn default_ethrpc_timeout() -> Duration {
    ethrpc::DEFAULT_TIMEOUT
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct SubmissionConfig {
    /// The minimum priority fee in Gwei the solver is ensuring to pay in a
    /// settlement.
    #[serde(default)]
    #[serde_as(as = "serde_ext::U256")]
    min_priority_fee: eth::U256,

    /// The maximum gas price in Gwei the solver is willing to pay in a
    /// settlement.
    #[serde(default = "default_gas_price_cap")]
    #[serde_as(as = "serde_ext::U256")]
    gas_price_cap: eth::U256,

    /// The target confirmation time for settlement transactions used
    /// to estimate gas price.
    #[serde(with = "humantime_serde", default = "default_target_confirm_time")]
    target_confirm_time: Duration,

    /// Amount of time to wait before retrying to submit the tx to
    /// the ethereum network.
    #[serde(with = "humantime_serde", default = "default_retry_interval")]
    retry_interval: Duration,

    /// Block number to use when fetching nonces. Options: "pending",
    /// "latest", "earliest". If not specified, uses the web3 lib's default
    /// behavior.
    #[serde(default)]
    nonce_block_number: Option<BlockNumber>,

    /// Maximum additional tip in Gwei that we are willing to give to
    /// the validator above regular gas price estimation.
    #[serde(default = "default_max_additional_tip")]
    #[serde_as(as = "serde_ext::U256")]
    max_additional_tip: eth::U256,

    /// Additional tip in percentage of max_fee_per_gas we are giving to
    /// validator above regular gas price estimation. Expects a
    /// floating point value between 0 and 1.
    #[serde(default = "default_additional_tip_percentage")]
    additional_tip_percentage: f64,

    /// Where to send settlement transactions to.
    #[serde(flatten)]
    receiver: Receiver,
}

impl SubmissionConfig {
    /// One receiver for each URL, named after the URL host.
    fn to_domain(&self) -> infra::config::Receiver {
        let mempool = |name, url: Url, revert_protection| infra::mempool::Config {
            target_confirm_time: self.target_confirm_time,
            retry_interval: self.retry_interval,
            nonce_block_number: self.nonce_block_number.map(Into::into),
            name,
            url: observe::redact::PartiallyRedactedUrl(url),
            revert_protection,
        };
        match &self.receiver {
            Receiver::PublicMempool { urls } => infra::config::Receiver::Mempools(
                urls.iter()
                    .map(|Env(url)| mempool(host(url), url.clone(), RevertProtection::Disabled))
                    .collect(),
            ),
            Receiver::PrivateRelay {
                url,
                mines_reverting_txs,
            } => {
                let revert_protection = match mines_reverting_txs {
                    true => RevertProtection::Disabled,
                    false => RevertProtection::Enabled,
                };
                infra::config::Receiver::Mempools(vec![mempool(
                    host(url),
                    url.clone(),
                    revert_protection,
                )])
            }
            Receiver::Builders { urls } => infra::config::Receiver::Builders(
                urls.iter()
                    .map(|url| infra::builders::Config {
                        name: host(url),
                        url: url.clone(),
                    })
                    .collect(),
            ),
        }
    }
}

/// Name of a receiver in logs and metrics.
fn host(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BlockNumber {
    Pending,
    Latest,
    Earliest,
}

impl From<BlockNumber> for BlockNumberOrTag {
    fn from(value: BlockNumber) -> Self {
        match value {
            BlockNumber::Pending => Self::Pending,
            BlockNumber::Latest => Self::Latest,
            BlockNumber::Earliest => Self::Earliest,
        }
    }
}

/// Set as `[submission.public-mempool]`, `[submission.private-relay]` or
/// `[submission.builders]`.
#[derive(Debug, Deserialize)]
#[serde(
    rename_all = "kebab-case",
    rename_all_fields = "kebab-case",
    deny_unknown_fields
)]
enum Receiver {
    /// Nodes that forward settlement transactions to the public mempool.
    PublicMempool {
        /// The RPC URLs of the nodes. The driver submits to all of them.
        /// A value like `%NODE_URL` reads the URL from that environment
        /// variable.
        #[serde(deserialize_with = "serde_ext::deserialize_nonempty_vec")]
        urls: Vec<Env<Url, true>>,
    },
    /// A private relay like MEV Blocker.
    PrivateRelay {
        /// The RPC URL of the relay.
        ///
        /// Forwarding the information to more than one private relay does not
        /// offer better protection, rather the opposite — different relays
        /// forward different information to searchers, as such, searchers will
        /// usually be connected to multiple private relays, allowing them to
        /// piece together more information than each individual private relay
        /// originally intented, resulting in reduced MEV protection.
        ///
        /// Additionally, we run a relay proxy that handles the failover between
        /// them; the driver also fetches nonces through this URL.
        url: Url,
        /// Informs the submission logic whether a reverting transaction will
        /// actually be mined or just ignored. Set this to `false` only if the
        /// relay is known to drop reverting transactions.
        #[serde(default = "default_mines_reverting_txs")]
        mines_reverting_txs: bool,
    },
    /// Block builders that take the settlement as `eth_sendBundle` bundles,
    /// one for every block until the submission deadline. The driver signs
    /// the settlement and the `X-Flashbots-Signature` header with the
    /// settlement account.
    Builders {
        /// The RPC URLs of the builders. A builder only confirms that it
        /// received a bundle. The driver keeps waiting for the settlement as
        /// long as one builder did, and reports success once it is mined.
        #[serde(deserialize_with = "serde_ext::deserialize_nonempty_vec")]
        urls: Vec<Url>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct ManageNativeToken {
    /// If true wraps ETH address
    wrap_address: bool,
    /// If true inserts unwrap interactions
    insert_unwraps: bool,
}

impl Default for ManageNativeToken {
    fn default() -> Self {
        Self {
            wrap_address: true,
            insert_unwraps: true,
        }
    }
}

impl ManageNativeToken {
    pub fn to_domain(&self) -> infra::solver::ManageNativeToken {
        infra::solver::ManageNativeToken {
            wrap_address: self.wrap_address,
            insert_unwraps: self.insert_unwraps,
        }
    }
}

fn default_additional_tip_percentage() -> f64 {
    0.05
}

/// 1000 gwei
fn default_gas_price_cap() -> eth::U256 {
    eth::U256::from(1000) * eth::U256::from(10).pow(eth::U256::from(9))
}

fn default_target_confirm_time() -> Duration {
    Duration::from_secs(30)
}

fn default_retry_interval() -> Duration {
    Duration::from_secs(2)
}

/// 3 gwei
fn default_max_additional_tip() -> eth::U256 {
    eth::U256::from(3) * eth::U256::from(10).pow(eth::U256::from(9))
}

fn default_mines_reverting_txs() -> bool {
    true
}

pub fn default_http_time_buffer() -> Duration {
    Duration::from_millis(500)
}

pub fn default_solving_share_of_deadline() -> f64 {
    0.8
}

fn default_max_solutions_to_propose() -> NonZeroUsize {
    NonZeroUsize::new(1).unwrap()
}

fn default_post_processing_concurrency_limit() -> NonZeroUsize {
    NonZeroUsize::MAX
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct SolverConfig {
    /// The endpoint of this solver. `POST`ing an auction to this endpoint
    /// should prompt the solver to calculate and return a solution.
    endpoint: url::Url,

    /// The unique name for this solver. Used to disambiguate multiple solvers
    /// running behind a single driver.
    name: String,

    #[serde(flatten)]
    slippage: Slippage,

    /// Whether or not to skip fetching liquidity for this solver.
    #[serde(default)]
    skip_liquidity: bool,

    /// The account which should be used to sign settlements for this solver.
    account: Account,

    /// Timeout configuration for the solver.
    #[serde(default, flatten)]
    timeouts: Timeouts,

    #[serde(default)]
    request_headers: HashMap<String, String>,

    /// Whether this solver supports fast-path (out-of-competition) execution.
    #[serde(default)]
    fast_path_enabled: bool,

    /// If enabled driver tries to merge multiple solutions for the same
    /// auction together.
    #[serde(default)]
    merge_solutions: bool,

    /// Maximum number of orders allowed to be contained in a merged solution.
    #[serde(default = "default_number_of_orders_per_merged_solution")]
    max_orders_per_merged_solution: usize,

    /// S3 configuration for storing the auctions in the form they are sent to
    /// the solver engine
    #[serde(default)]
    s3: Option<S3>,

    /// Whether the native token is wrapped or not when sent to the solvers
    #[serde(default)]
    manage_native_token: ManageNativeToken,

    /// Which `tx.origin` is required to make a quote simulation pass.
    #[serde(default)]
    quote_tx_origin: Option<eth::Address>,

    /// Maximum HTTP response size the driver will accept in bytes.
    #[serde(default = "default_response_size_limit_max_bytes")]
    response_size_limit_max_bytes: usize,

    /// Configuration for bad order detection.
    #[serde(default, flatten)]
    bad_order_detection: BadOrderDetectionConfig,

    /// The maximum number of `/settle` requests that can be queued up
    /// before the driver starts dropping new `/solve` requests.
    #[serde(default = "default_settle_queue_size")]
    settle_queue_size: usize,

    /// Volume-based solver fee in basis points (0-10000, exclusive). Injected
    /// as an additional volume fee policy on every auction order, reusing the
    /// protocol fee machinery to make bids and delivered prices more
    /// conservative. Useful for solvers prone to negative slippage.
    /// Default: 0 (no fee).
    #[serde(default, alias = "haircut-bps")]
    solver_fee_bps: u32,

    /// Additional EOAs that submit settlement txs on behalf of the solver
    /// via EIP-7702 delegation. When non-empty, enables parallel submission
    /// with one lane per account.
    #[serde(default)]
    submission_accounts: SubmissionAccounts,

    /// Maximum number of solutions the driver proposes to the autopilot per
    /// auction. Defaults to 1 (only the best-scoring solution). Values > 1
    /// require `submission-accounts` to be configured; the driver will refuse
    /// to start otherwise.
    #[serde(default = "default_max_solutions_to_propose")]
    max_solutions_to_propose: NonZeroUsize,

    /// How many solutions the driver may post-process (i.e. validate)
    /// concurrently. When the RPC node is experiencing very high latency
    /// this number can be lowered if the usual throughput can not be
    /// sustained anymore.
    #[serde(default = "default_post_processing_concurrency_limit")]
    post_processing_concurrency_limit: NonZeroUsize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct S3 {
    /// Name of the AWS S3 bucket in which the auctions will be stored
    pub bucket: String,

    /// Prepended to the auction id to form the final instance filename on AWS
    /// S3 bucket. Something like "staging/mainnet/"
    pub prefix: String,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Account {
    /// A private key is used to sign transactions. Expects a 32-byte hex
    /// encoded string.
    PrivateKey(eth::B256),
    /// AWS KMS is used to sign transactions. Expects the key identifier.
    Kms(#[serde_as(as = "serde_with::DisplayFromStr")] Arn),
    /// Used to start the driver in the dry-run mode. This account type is
    /// *unable* to sign transactions as alloy does not support *implicit*
    /// node-side signing.
    Address(eth::Address),
}

/// Accounts used for parallel EIP-7702 settlement submission. Every account is
/// guaranteed to be a signer (never [`Account::Address`]), because address-only
/// accounts cannot sign the delegated settlement transactions.
#[derive(Debug, Default)]
struct SubmissionAccounts(Vec<Account>);

impl SubmissionAccounts {
    /// Constructs a new [`SubmissionAccounts`], rejecting any address-only
    /// account ([`Account::Address`]) since such accounts cannot sign EIP-7702
    /// delegated settlement transactions.
    fn new(accounts: Vec<Account>) -> Result<Self, InvalidSubmissionAccounts> {
        if accounts
            .iter()
            .any(|account| matches!(account, Account::Address(_)))
        {
            return Err(InvalidSubmissionAccounts);
        }
        Ok(Self(accounts))
    }

    fn into_inner(self) -> Vec<Account> {
        self.0
    }
}

#[derive(Debug)]
struct InvalidSubmissionAccounts;

impl std::fmt::Display for InvalidSubmissionAccounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "EIP-7702 submission accounts must be signers; address-only accounts cannot sign \
             delegated settlement transactions",
        )
    }
}

impl<'de> Deserialize<'de> for SubmissionAccounts {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let accounts = Vec::<Account>::deserialize(deserializer)?;
        Self::new(accounts).map_err(serde::de::Error::custom)
    }
}

#[serde_as]
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Timeouts {
    /// Absolute time allocated from the total auction deadline for
    /// request/response roundtrip between autopilot and driver.
    #[serde(with = "humantime_serde", default = "default_http_time_buffer")]
    http_time_buffer: Duration,

    /// Maximum time allocated for solver engines to return the solutions back
    /// to the driver, in percentage of total driver deadline (after network
    /// buffer). Remaining time is spent on encoding and postprocessing the
    /// returned solutions. Expected value [0, 1]
    #[serde(default = "default_solving_share_of_deadline")]
    solving_share_of_deadline: f64,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Slippage {
    /// The relative slippage factor allowed by the solver.
    #[serde(rename = "relative-slippage")]
    #[serde_as(as = "serde_with::DisplayFromStr")]
    relative: bigdecimal::BigDecimal,

    /// The absolute slippage allowed by the solver.
    #[serde(rename = "absolute-slippage")]
    #[serde_as(as = "Option<serde_ext::U256>")]
    absolute: Option<eth::U256>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct ContractsConfig {
    /// Override the default address of the GPv2Settlement contract.
    gp_v2_settlement: Option<eth::Address>,

    /// Override the default address of the WETH contract.
    weth: Option<eth::Address>,

    /// Override the default address of the Balances contract.
    balances: Option<eth::Address>,

    /// Override the default address of the Signatures contract.
    signatures: Option<eth::Address>,

    /// Flashloan router to support taking out multiple flashloans
    /// in the same settlement.
    flashloan_router: Option<eth::Address>,

    /// Override the default address of the DeadlineCheck contract. A
    /// call to this contract is injected as a pre-interaction at
    /// `/settle` time so that the settlement reverts on-chain if it is
    /// mined past its submission deadline.
    deadline_check: Option<eth::Address>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct LiquidityConfig {
    /// Additional tokens for which liquidity is always fetched, regardless of
    /// whether or not the token appears in the auction.
    #[serde(default)]
    base_tokens: Vec<eth::Address>,

    /// Liquidity provided by a Uniswap V2 compatible contract.
    #[serde(default)]
    uniswap_v2: Vec<UniswapV2Config>,

    /// Liquidity provided by a Swapr compatible contract.
    #[serde(default)]
    swapr: Vec<SwaprConfig>,

    /// Liquidity provided by a Uniswap V3 compatible contract.
    #[serde(default)]
    uniswap_v3: Vec<UniswapV3Config>,

    /// Liquidity provided by a Balancer V2 compatible contract.
    #[serde(default)]
    balancer_v2: Vec<BalancerV2Config>,

    /// Liquidity provided by 0x API.
    #[serde(default)]
    zeroex: Option<ZeroExConfig>,

    /// Defines at which block the liquidity needs to be fetched on /solve
    /// requests.
    #[serde(default)]
    fetch_at_block: AtBlock,

    /// Minimum time between two background refreshes of the cached pools.
    /// Blocks arriving inside the window share one refresh, so a chain with
    /// sub-second blocks does not refetch every cached pool once per block.
    #[serde(
        with = "humantime_serde",
        default = "default_liquidity_refresh_cooldown"
    )]
    refresh_cooldown: Duration,

    /// How many blocks older than the last background refresh cached pools
    /// may be to still be used by requests for recent liquidity, i.e. quotes
    /// and /solve with `fetch-at-block = "recent"`. Older pools get evicted.
    /// Pools kept up to date in the background never get that old, so this
    /// mainly bounds how long pools that are only used for quoting stay
    /// cached.
    #[serde(default = "default_liquidity_max_recent_block_age")]
    max_recent_block_age: u64,

    /// How many of the most recently used token pairs get kept up to date in
    /// the background. Should cover the number of pairs an auction requests;
    /// pairs beyond that get refetched on every /solve request.
    #[serde(default = "default_liquidity_max_auto_updated_pairs")]
    max_auto_updated_pairs: NonZeroUsize,
}

impl Default for LiquidityConfig {
    fn default() -> Self {
        Self {
            base_tokens: Default::default(),
            uniswap_v2: Default::default(),
            swapr: Default::default(),
            uniswap_v3: Default::default(),
            balancer_v2: Default::default(),
            zeroex: Default::default(),
            fetch_at_block: Default::default(),
            refresh_cooldown: default_liquidity_refresh_cooldown(),
            max_recent_block_age: default_liquidity_max_recent_block_age(),
            max_auto_updated_pairs: default_liquidity_max_auto_updated_pairs(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum UniswapV2Config {
    #[serde(rename_all = "kebab-case")]
    Preset { preset: UniswapV2Preset },

    #[serde(rename_all = "kebab-case")]
    Manual {
        /// The address of the Uniswap V2 compatible router contract.
        router: eth::Address,

        /// The digest of the pool initialization code.
        pool_code: eth::B256,

        /// How long liquidity should not be fetched for a token pair that
        /// didn't return useful liquidity before allowing to fetch it
        /// again.
        #[serde(with = "humantime_serde")]
        missing_pool_cache_time: Duration,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum UniswapV2Preset {
    UniswapV2,
    SushiSwap,
    Honeyswap,
    Baoswap,
    PancakeSwap,
    TestnetUniswapV2,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum SwaprConfig {
    #[serde(rename_all = "kebab-case")]
    Preset { preset: SwaprPreset },

    #[serde(rename_all = "kebab-case")]
    Manual {
        /// The address of the Swapr compatible router contract.
        router: eth::Address,

        /// The digest of the pool initialization code.
        pool_code: eth::B256,

        /// How long liquidity should not be fetched for a token pair that
        /// didn't return useful liquidity before allowing to fetch it
        /// again.
        #[serde(with = "humantime_serde")]
        missing_pool_cache_time: Duration,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum SwaprPreset {
    Swapr,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum UniswapV3Config {
    #[serde(rename_all = "kebab-case")]
    Preset {
        preset: UniswapV3Preset,

        /// How many pools to initialize during start up.
        #[serde(default = "uniswap_v3::default_max_pools_to_initialize")]
        max_pools_to_initialize: usize,

        /// Source of pool definitions and tick data.
        indexer_url: Url,

        /// How often the liquidity source should be reinitialized to get
        /// access to new pools.
        #[serde(with = "humantime_serde", default = "default_reinit_interval")]
        reinit_interval: Option<Duration>,
    },

    #[serde(rename_all = "kebab-case")]
    Manual {
        /// Addresses of Uniswap V3 compatible router contracts.
        router: eth::Address,

        /// How many pools to initialize during start up.
        #[serde(default = "uniswap_v3::default_max_pools_to_initialize")]
        max_pools_to_initialize: usize,

        /// Source of pool definitions and tick data.
        indexer_url: Url,

        /// How often the liquidity source should be reinitialized to get
        /// access to new pools.
        #[serde(with = "humantime_serde", default = "default_reinit_interval")]
        reinit_interval: Option<Duration>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum UniswapV3Preset {
    UniswapV3,
}

mod uniswap_v3 {
    pub fn default_max_pools_to_initialize() -> usize {
        100
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum BalancerV2Config {
    #[serde(rename_all = "kebab-case")]
    Preset {
        preset: BalancerV2Preset,

        /// Deny listed Balancer V2 pools.
        #[serde(default)]
        pool_deny_list: Vec<eth::B256>,

        /// The URL used to connect to balancer v2 subgraph client.
        graph_url: Url,

        /// How often the liquidity source should be reinitialized to get
        /// access to new pools.
        #[serde(with = "humantime_serde", default = "default_reinit_interval")]
        reinit_interval: Option<Duration>,
    },

    #[serde(rename_all = "kebab-case")]
    Manual {
        /// Addresses of Balancer V2 compatible vault contract.
        vault: eth::Address,

        /// The weighted pool factory contract addresses.
        #[serde(default)]
        weighted: Vec<Address>,

        /// The weighted pool factory v3+ contract addresses.
        #[serde(default)]
        weighted_v3plus: Vec<Address>,

        /// The stable pool factory contract addresses.
        #[serde(default)]
        stable: Vec<Address>,

        /// The liquidity bootstrapping pool factory contract addresses.
        ///
        /// These are weighted pools with dynamic weights for initial token
        /// offerings.
        #[serde(default)]
        liquidity_bootstrapping: Vec<Address>,

        /// The composable stable pool factory contract addresses.
        #[serde(default)]
        composable_stable: Vec<Address>,

        /// Deny listed Balancer V2 pools.
        #[serde(default)]
        pool_deny_list: Vec<eth::B256>,

        /// The URL used to connect to balancer v2 subgraph client.
        graph_url: Url,

        /// How often the liquidity source should be reinitialized to get
        /// access to new pools.
        #[serde(with = "humantime_serde", default = "default_reinit_interval")]
        reinit_interval: Option<Duration>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum BalancerV2Preset {
    BalancerV2,
}

fn default_reinit_interval() -> Option<Duration> {
    Some(Duration::from_secs(12 * 60 * 60))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct ZeroExConfig {
    #[serde(default = "default_zeroex_base_url")]
    pub base_url: String,
    pub api_key: Option<String>,
    #[serde(with = "humantime_serde", default = "default_http_timeout")]
    pub http_timeout: Duration,
}

fn default_zeroex_base_url() -> String {
    "https://api.0x.org/".to_string()
}

fn default_http_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_response_size_limit_max_bytes() -> usize {
    30_000_000
}

fn default_number_of_orders_per_merged_solution() -> usize {
    3
}

/// A configuration for sending notifications to liquidity sources.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct LiquiditySourcesNotifier {
    /// Configuration for Liquorice liquidity
    pub liquorice: Option<LiquoriceConfig>,
}

/// Liquorice API configuration
/// <https://liquorice.gitbook.io/liquorice-docs>
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct LiquoriceConfig {
    /// Liquorice API base URL
    pub base_url: String,
    /// API key for the Liquorice API
    pub api_key: String,
    /// The HTTP timeout for requests to the Liquorice API
    #[serde(with = "humantime_serde", default = "default_http_timeout")]
    pub http_timeout: Duration,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields, tag = "estimator")]
pub enum GasEstimatorType {
    Web3,
    /// EIP-1559 gas estimator using alloy's algorithm.
    /// Optionally configure the fee history query parameters.
    #[serde(rename_all = "kebab-case")]
    Alloy {
        /// Number of blocks to look back for fee history (default: 10)
        #[serde(default = "default_past_blocks")]
        past_blocks: u64,
        /// Percentile of rewards to use for priority fee estimation (default:
        /// 20.0). This is what Metamask uses as medium priority:
        /// https://github.com/MetaMask/core/blob/0fd4b397e7237f104d1c81579a0c4321624d076b/packages/gas-fee-controller/src/fetchGasEstimatesViaEthFeeHistory/calculateGasFeeEstimatesForPriorityLevels.ts#L14-L45
        #[serde(default = "default_reward_percentile")]
        reward_percentile: f64,
    },
}

impl Default for GasEstimatorType {
    fn default() -> Self {
        Self::Alloy {
            past_blocks: default_past_blocks(),
            reward_percentile: default_reward_percentile(),
        }
    }
}

/// Defines various strategies to prioritize orders.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "strategy")]
pub enum OrderPriorityStrategy {
    /// Strategy to prioritize orders based on external price.
    /// This strategy uses the likelihood that an order will be fulfilled,
    /// based on token prices. A larger value means that the order is more
    /// likely to be fulfilled.
    ExternalPrice,
    /// Strategy to prioritize orders based on their creation timestamp. The
    /// most recently created orders are given the highest priority.
    #[serde(rename_all = "kebab-case")]
    CreationTimestamp {
        /// When specified, only orders created within this threshold will be
        /// taken into account for this specific strategy.
        #[serde(with = "humantime_serde", default = "default_max_order_age")]
        max_order_age: Option<Duration>,
    },
    /// Strategy to prioritize orders based on whether the current solver
    /// provided the winning quote for the order.
    #[serde(rename_all = "kebab-case")]
    OwnQuotes {
        /// When specified, only orders created within this threshold will be
        /// taken into account for this specific strategy.
        #[serde(with = "humantime_serde", default = "default_max_order_age")]
        max_order_age: Option<Duration>,
    },
}

/// The default prioritization process first considers
/// the order timestamp(2 minutes threshold by default), then checks if the
/// solver is working with its own quotes, and finally considers the likelihood
/// of order fulfillment based on external price data.
fn default_order_priority_strategies() -> Vec<OrderPriorityStrategy> {
    vec![
        OrderPriorityStrategy::OwnQuotes {
            max_order_age: default_max_order_age(),
        },
        OrderPriorityStrategy::CreationTimestamp {
            max_order_age: default_max_order_age(),
        },
        OrderPriorityStrategy::ExternalPrice,
    ]
}

fn default_max_order_age() -> Option<Duration> {
    Some(Duration::from_secs(300))
}

#[serde_as]
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BadOrderDetectionConfig {
    /// Which tokens are explicitly supported or unsupported by the solver.
    /// A key is either a token address or the name of a `[token-groups]`
    /// entry, which applies to all tokens of that group. An address overrides
    /// the groups that contain it.
    #[serde(default)]
    pub token_supported: HashMap<String, bool>,

    /// Whether the solver opted into detecting unsupported
    /// orders with metrics-based detection. Orders that continue to result
    /// in reverting solutions will be ignored temporarily.
    #[serde(default, rename = "enable-metrics-bad-order-detection")]
    pub enable_metrics_strategy: bool,

    /// The ratio of failures to attempts that qualifies an order as
    /// unsupported.
    #[serde(
        default = "default_metrics_bad_order_detector_failure_ratio",
        rename = "metrics-bad-order-detection-failure-ratio"
    )]
    pub metrics_strategy_failure_ratio: f64,

    /// The minimum number of attempts required before evaluating an order’s
    /// quality.
    #[serde(
        default = "default_metrics_bad_order_detector_required_measurements",
        rename = "metrics-bad-order-detection-required-measurements"
    )]
    pub metrics_strategy_required_measurements: u32,

    /// Controls whether the metrics based detection strategy should only log
    /// unsupported orders or actually filter them out.
    #[serde(
        default = "default_metrics_bad_order_detector_log_only",
        rename = "metrics-bad-order-detection-log-only"
    )]
    pub metrics_strategy_log_only: bool,

    /// How long the metrics based bad order detection should flag an order as
    /// unsupported before it allows to solve for that token again.
    #[serde(
        default = "default_metrics_bad_order_detector_freeze_time",
        rename = "metrics-bad-order-detection-order-freeze-time",
        with = "humantime_serde"
    )]
    pub metrics_strategy_freeze_time: Duration,

    /// How frequently we try to collect garbage on the metrics cache.
    #[serde(
        default = "default_metrics_bad_order_detector_gc_interval",
        rename = "metrics-bad-order-detection-gc-interval",
        with = "humantime_serde"
    )]
    pub metrics_strategy_gc_interval: Duration,

    /// How long we must not have seen an order in a solution before
    /// the associated metrics get evicted from the cache.
    #[serde(
        default = "default_metrics_bad_order_detector_gc_max_age",
        rename = "metrics-bad-order-detection-gc-max-age",
        with = "humantime_serde"
    )]
    pub metrics_strategy_gc_max_age: Duration,
}

impl BadOrderDetectionConfig {
    /// Resolves the configured token support into addresses, expanding every
    /// key that names a `[token-groups]` entry. Errors on a key that is
    /// neither an address nor a configured group.
    pub fn canonicalize_token_support(
        &self,
        token_groups: &HashMap<String, Vec<eth::Address>>,
    ) -> anyhow::Result<HashMap<eth::Address, bool>> {
        let mut canonical_token_supported = HashMap::new();
        let mut addresses = Vec::new();

        for (token, supported) in &self.token_supported {
            match eth::Address::from_str(token) {
                Ok(address) => addresses.push((address, *supported)),
                Err(_) => {
                    let group = token_groups.get(token).with_context(|| {
                        format!("{token} is neither a token address nor a token group")
                    })?;
                    canonical_token_supported
                        .extend(group.iter().map(|address| (*address, *supported)));
                }
            }
        }

        // Applied last so that an address wins over the group containing it,
        // independent of the iteration order.
        canonical_token_supported.extend(addresses);
        Ok(canonical_token_supported)
    }
}

impl Default for BadOrderDetectionConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("MetricsBadOrderDetectorConfig uses default values")
    }
}

#[derive(Clone, Debug)]
pub enum AppDataFetching {
    /// App-data fetching is disabled
    Disabled,

    /// App-data fetching is enabled
    Enabled {
        /// The base URL of the orderbook to fetch app-data from
        orderbook_url: Url,

        /// The maximum number of app-data entries in the cache
        cache_size: u64,
    },
}

impl<'de> Deserialize<'de> for AppDataFetching {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[serde_as]
        #[derive(Deserialize)]
        #[serde(rename_all = "kebab-case", deny_unknown_fields)]
        struct Helper {
            #[serde(default)]
            app_data_fetching_enabled: bool,
            orderbook_url: Option<Url>,
            #[serde(default = "default_app_data_cache_size")]
            cache_size: u64,
        }

        let helper = Helper::deserialize(deserializer)?;
        match helper.app_data_fetching_enabled {
            false => Ok(AppDataFetching::Disabled),
            true => {
                let orderbook_url = helper
                    .orderbook_url
                    .ok_or_else(|| serde::de::Error::custom("Missing `orderbook-url` field"))?;
                Ok(AppDataFetching::Enabled {
                    orderbook_url,
                    cache_size: helper.cache_size,
                })
            }
        }
    }
}

fn default_metrics_bad_order_detector_failure_ratio() -> f64 {
    0.9
}

fn default_metrics_bad_order_detector_required_measurements() -> u32 {
    20
}

/// Keeps 2 requests in the queue plus 1 ongoing request making a total of 3
/// pending settlements, which is considered big enough to avoid potential price
/// moves or any other conflicts due to the extended settlement idle time.
fn default_settle_queue_size() -> usize {
    2
}

fn default_metrics_bad_order_detector_log_only() -> bool {
    true
}

fn default_metrics_bad_order_detector_freeze_time() -> Duration {
    Duration::from_secs(60 * 10)
}

fn default_metrics_bad_order_detector_gc_interval() -> Duration {
    Duration::from_mins(1)
}

fn default_metrics_bad_order_detector_gc_max_age() -> Duration {
    Duration::from_hours(1)
}

/// According to statistics, the average size of the app-data is ~800 bytes.
/// With this default, the approximate size of the cache will be ~1.6 MB.
fn default_app_data_cache_size() -> u64 {
    2000
}

fn default_liquidity_refresh_cooldown() -> Duration {
    Duration::from_secs(2)
}

fn default_liquidity_max_recent_block_age() -> u64 {
    4
}

fn default_liquidity_max_auto_updated_pairs() -> NonZeroUsize {
    NonZeroUsize::new(2000).unwrap()
}

/// Which block should be used to fetch the liquidity.
#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
enum AtBlock {
    /// Use the latest block received by the `CurrentBlockWatcher`.
    #[default]
    Latest,
    /// Use the state of the last background refresh of the liquidity caches,
    /// which is at most `refresh-cooldown`. Avoids refetching all pools on
    /// every /solve request on chains that produce several blocks between
    /// two refreshes.
    Recent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquidity_cache_defaults() {
        for config in [
            LiquidityConfig::default(),
            toml::from_str::<LiquidityConfig>("").unwrap(),
        ] {
            assert!(matches!(config.fetch_at_block, AtBlock::Latest));
            assert_eq!(config.refresh_cooldown, Duration::from_secs(2));
            assert_eq!(config.max_recent_block_age, 4);
            assert_eq!(config.max_auto_updated_pairs.get(), 2000);
        }

        let config: LiquidityConfig = toml::from_str(
            r#"
            fetch-at-block = "recent"
            refresh-cooldown = "500ms"
            max-recent-block-age = 10
            max-auto-updated-pairs = 2000
        "#,
        )
        .unwrap();
        assert!(matches!(config.fetch_at_block, AtBlock::Recent));
        assert_eq!(config.refresh_cooldown, Duration::from_millis(500));
        assert_eq!(config.max_recent_block_age, 10);
        assert_eq!(config.max_auto_updated_pairs.get(), 2000);
    }

    #[test]
    fn ethrpc_config() {
        for config in [
            EthRpcConfig::default(),
            toml::from_str::<EthRpcConfig>("").unwrap(),
        ] {
            assert_eq!(config.max_batch_size, 20);
            assert_eq!(config.max_concurrent_requests, 10);
            assert_eq!(config.batch_delay, Duration::ZERO);
            assert_eq!(config.timeout, Duration::from_secs(10));
        }

        let config: EthRpcConfig = toml::from_str(
            r#"
            max-batch-size = 100
            max-concurrent-requests = 5
            batch-delay = "5ms"
            timeout = "5s"
            "#,
        )
        .unwrap();
        assert_eq!(config.max_batch_size, 100);
        assert_eq!(config.max_concurrent_requests, 5);
        assert_eq!(config.batch_delay, Duration::from_millis(5));
        assert_eq!(config.timeout, Duration::from_secs(5));

        assert!(toml::from_str::<EthRpcConfig>("unknown = 1").is_err());
    }

    #[test]
    fn rejects_zero_max_auto_updated_pairs() {
        assert!(toml::from_str::<LiquidityConfig>("max-auto-updated-pairs = 0").is_err());
    }

    #[test]
    fn gas_estimator_alloy_defaults() {
        let config: GasEstimatorType = toml::from_str(
            r#"
            estimator = "alloy"
        "#,
        )
        .unwrap();

        match config {
            GasEstimatorType::Alloy {
                past_blocks,
                reward_percentile,
            } => {
                assert_eq!(past_blocks, 10);
                assert_eq!(reward_percentile, 20.0);
            }
            _ => panic!("expected Alloy variant"),
        }
    }

    #[test]
    fn gas_estimator_alloy_custom_past_blocks() {
        let config: GasEstimatorType = toml::from_str(
            r#"
            estimator = "alloy"
            past-blocks = 5
        "#,
        )
        .unwrap();

        match config {
            GasEstimatorType::Alloy {
                past_blocks,
                reward_percentile,
            } => {
                assert_eq!(past_blocks, 5);
                assert_eq!(reward_percentile, 20.0);
            }
            _ => panic!("expected Alloy variant"),
        }
    }

    #[test]
    fn gas_estimator_alloy_custom_percentile() {
        let config: GasEstimatorType = toml::from_str(
            r#"
            estimator = "alloy"
            reward-percentile = 50.0
        "#,
        )
        .unwrap();

        match config {
            GasEstimatorType::Alloy {
                past_blocks,
                reward_percentile,
            } => {
                assert_eq!(past_blocks, 10);
                assert_eq!(reward_percentile, 50.0);
            }
            _ => panic!("expected Alloy variant"),
        }
    }

    #[test]
    fn gas_estimator_alloy_all_custom() {
        let config: GasEstimatorType = toml::from_str(
            r#"
            estimator = "alloy"
            past-blocks = 20
            reward-percentile = 75.0
        "#,
        )
        .unwrap();

        match config {
            GasEstimatorType::Alloy {
                past_blocks,
                reward_percentile,
            } => {
                assert_eq!(past_blocks, 20);
                assert_eq!(reward_percentile, 75.0);
            }
            _ => panic!("expected Alloy variant"),
        }
    }

    #[test]
    fn gas_estimator_web3() {
        let config: GasEstimatorType = toml::from_str(
            r#"
            estimator = "web3"
        "#,
        )
        .unwrap();

        assert!(matches!(config, GasEstimatorType::Web3));
    }

    #[test]
    fn gas_estimator_default() {
        let config = GasEstimatorType::default();

        match config {
            GasEstimatorType::Alloy {
                past_blocks,
                reward_percentile,
            } => {
                assert_eq!(past_blocks, 10);
                assert_eq!(reward_percentile, 20.0);
            }
            _ => panic!("expected Alloy variant as default"),
        }
    }

    /// Mirrors how `submission-accounts` is declared on `SolverConfig` so the
    /// tests exercise the real TOML deserialization path.
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct SubmissionAccountsConfig {
        #[serde(default)]
        submission_accounts: SubmissionAccounts,
    }

    #[test]
    fn submission_accounts_default_when_omitted() {
        let config: SubmissionAccountsConfig = toml::from_str("").unwrap();

        assert!(config.submission_accounts.into_inner().is_empty());
    }

    #[test]
    fn submission_accounts_accepts_signers() {
        let config: SubmissionAccountsConfig = toml::from_str(
            r#"
            submission-accounts = [
                "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
            ]
            "#,
        )
        .unwrap();

        assert_eq!(config.submission_accounts.into_inner().len(), 1);
    }

    #[test]
    fn submission_accounts_rejects_address_only_on_deserialization() {
        let err = toml::from_str::<SubmissionAccountsConfig>(
            r#"
            submission-accounts = ["0x0000000000000000000000000000000000000002"]
            "#,
        )
        .unwrap_err();

        assert!(err.to_string().contains("must be signers"));
    }

    #[test]
    fn submission_accounts_new_accepts_signers() {
        let signer = Account::PrivateKey(
            "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d"
                .parse()
                .unwrap(),
        );

        let accounts = SubmissionAccounts::new(vec![signer]).unwrap();

        assert_eq!(accounts.into_inner().len(), 1);
    }

    /// Two token groups shared by all solvers, of which each solver supports
    /// a different subset.
    const TOKEN_GROUPS_CONFIG: &str = r#"
        tx-gas-limit = "45000000"

        [submission.public-mempool]
        urls = ["http://localhost:8545"]

        [token-groups]
        ondo = [
            "0x0000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000002",
        ]
        xstocks = ["0x0000000000000000000000000000000000000003"]

        [[solver]]
        name = "ondo-solver"
        endpoint = "http://localhost:1234"
        relative-slippage = "0.1"
        account = "0x0000000000000000000000000000000000000000000000000000000000000001"

        [solver.token-supported]
        ondo = true
        xstocks = false

        [[solver]]
        name = "xstocks-solver"
        endpoint = "http://localhost:1235"
        relative-slippage = "0.1"
        account = "0x0000000000000000000000000000000000000000000000000000000000000002"

        [solver.token-supported]
        xstocks = true
    "#;

    fn address(last_byte: u8) -> eth::Address {
        let mut bytes = [0u8; 20];
        bytes[19] = last_byte;
        eth::Address::from(bytes)
    }

    fn token_support(config: &Config, solver: usize) -> HashMap<eth::Address, bool> {
        config.solvers[solver]
            .bad_order_detection
            .canonicalize_token_support(&config.token_groups)
            .unwrap()
    }

    #[test]
    fn token_groups_are_resolved_per_solver() {
        let config: Config = toml::from_str(TOKEN_GROUPS_CONFIG).unwrap();

        assert_eq!(
            token_support(&config, 0),
            HashMap::from([(address(1), true), (address(2), true), (address(3), false),])
        );
        // Groups the solver does not name stay unknown rather than unsupported.
        assert_eq!(
            token_support(&config, 1),
            HashMap::from([(address(3), true)])
        );
    }

    #[test]
    fn address_overrides_the_token_group_containing_it() {
        let config: BadOrderDetectionConfig = toml::from_str(
            r#"
            [token-supported]
            ondo = false
            "0x0000000000000000000000000000000000000002" = true
            "#,
        )
        .unwrap();

        let support = config
            .canonicalize_token_support(&HashMap::from([(
                "ondo".to_owned(),
                vec![address(1), address(2)],
            )]))
            .unwrap();

        assert_eq!(
            support,
            HashMap::from([(address(1), false), (address(2), true)])
        );
    }

    #[test]
    fn unknown_token_support_key_is_rejected() {
        let config: BadOrderDetectionConfig = toml::from_str(
            r#"
            [token-supported]
            ondu = true
            "#,
        )
        .unwrap();

        let err = config
            .canonicalize_token_support(&HashMap::from([("ondo".to_owned(), vec![address(1)])]))
            .unwrap_err();

        assert!(err.to_string().contains("neither a token address"));
    }

    #[test]
    fn without_token_groups_addresses_are_kept() {
        let config: BadOrderDetectionConfig = toml::from_str(
            r#"
            [token-supported]
            "0x0000000000000000000000000000000000000001" = true
            "0x0000000000000000000000000000000000000002" = false
            "#,
        )
        .unwrap();

        let support = config.canonicalize_token_support(&HashMap::new()).unwrap();

        assert_eq!(
            support,
            HashMap::from([(address(1), true), (address(2), false)])
        );
    }

    #[test]
    fn address_keys_are_parsed_regardless_of_casing() {
        // Existing configs write checksummed addresses, so they must not be
        // mistaken for a group name.
        let config: BadOrderDetectionConfig = toml::from_str(
            r#"
            [token-supported]
            "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2" = true
            "0x6b175474e89094c44da98b954eedeac495271d0f" = false
            "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc3" = true
            "#,
        )
        .unwrap();

        let support = config.canonicalize_token_support(&HashMap::new()).unwrap();

        assert_eq!(support.len(), 3);
    }

    #[test]
    fn submission_accounts_new_rejects_address_only() {
        let address = "0x0000000000000000000000000000000000000002"
            .parse()
            .unwrap();

        let err = SubmissionAccounts::new(vec![Account::Address(address)]).unwrap_err();

        assert!(err.to_string().contains("must be signers"));
    }

    #[test]
    fn submission_public_mempool() {
        let config: SubmissionConfig = toml::from_str(
            r#"
            gas-price-cap = "1"
            [public-mempool]
            urls = ["http://node-1", "http://node-2"]
        "#,
        )
        .unwrap();

        assert!(matches!(
            config.receiver,
            Receiver::PublicMempool { urls } if urls.len() == 2
        ));
    }

    #[test]
    fn submission_private_relay() {
        let config: SubmissionConfig = toml::from_str(
            r#"
            [private-relay]
            url = "http://relay"
            mines-reverting-txs = false
        "#,
        )
        .unwrap();

        assert!(matches!(
            config.receiver,
            Receiver::PrivateRelay {
                mines_reverting_txs: false,
                ..
            }
        ));
    }

    #[test]
    fn submission_builders() {
        let config: SubmissionConfig = toml::from_str(
            r#"
            [builders]
            urls = ["https://rpc.titanbuilder.xyz", "https://rpc.buildernet.org"]
        "#,
        )
        .unwrap();

        let infra::config::Receiver::Builders(builders) = config.to_domain() else {
            panic!("expected builders");
        };
        let hosts: Vec<_> = builders.iter().map(|builder| &builder.name).collect();
        assert_eq!(hosts, ["rpc.titanbuilder.xyz", "rpc.buildernet.org"]);
    }

    #[test]
    fn submission_rejects_invalid_config() {
        for config in [
            // no receiver
            r#"gas-price-cap = "1""#,
            // more than one receiver
            r#"
            [public-mempool]
            urls = ["http://node"]
            [private-relay]
            url = "http://relay"
            "#,
            // a public mempool needs at least one URL
            r#"
            [public-mempool]
            urls = []
            "#,
            // a private relay takes a single URL
            r#"
            [private-relay]
            urls = ["http://relay"]
            "#,
            // builders need at least one URL
            r#"
            [builders]
            urls = []
            "#,
            // unknown receiver field
            r#"
            [public-mempool]
            urls = ["http://node"]
            name = "node"
            "#,
            // unknown submission field, still rejected next to the flattened
            // receiver
            r#"
            gas-price-caps = "1"
            [public-mempool]
            urls = ["http://node"]
            "#,
        ] {
            assert!(
                toml::from_str::<SubmissionConfig>(config).is_err(),
                "{config}"
            );
        }
    }
}
