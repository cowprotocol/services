use {
    crate::{
        domain::{eth, solver},
        infra::contracts,
    },
    chain::Chain,
    price_estimation::gas::SETTLEMENT_OVERHEAD,
    reqwest::Url,
    serde::Deserialize,
    std::path::Path,
    tokio::fs,
};

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Config {
    /// Optional chain ID. This is used to automatically determine the address
    /// of the WETH contract.
    chain_id: Option<Chain>,

    /// Optional WETH contract address. This can be used to specify a manual
    /// value **instead** of using the canonical WETH contract for the
    /// configured chain.
    weth: Option<eth::Address>,

    /// List of base tokens to use when path finding. This defines the tokens
    /// that can appear as intermediate "hops" within a trading route. Note that
    /// WETH is always considered as a base token.
    base_tokens: Vec<eth::Address>,

    /// The maximum number of hops to consider when finding the optimal trading
    /// path.
    max_hops: usize,

    /// The maximum number of pieces to divide partially fillable limit orders
    /// when trying to solve it against baseline liquidity.
    max_partial_attempts: usize,

    /// Units of gas that get added to the gas estimate for executing a
    /// computed trade route to arrive at a gas estimate for a whole settlement.
    #[serde(default = "default_gas_offset")]
    solution_gas_offset: i64,

    /// Units of gas that get added to the gas estimate of orders with a
    /// flashloan hint. Covers taking out and repaying the flashloan plus
    /// the hooks the orders usually come with.
    #[serde(default = "default_flashloan_gas_cost")]
    flashloan_gas_cost: u64,

    /// Whether to internalize the solution interactions using the Settlement
    /// contract buffers.
    #[serde(default = "default_internalize_interactions")]
    internalize_interactions: bool,

    /// The amount of the native token to use to estimate native price of a
    /// token
    native_token_price_estimation_amount: eth::U256,

    /// If this is configured the solver will also use the Uniswap V3 liquidity
    /// sources that rely on RPC request.
    uni_v3_node_url: Option<Url>,

    /// Settings for the RPC client that quotes Uniswap V3 pools. A quote
    /// sends one `eth_call` per candidate pool, so these limits cap how many
    /// quotes the solver can serve at the same time.
    #[serde(default)]
    ethrpc: configs::shared::EthRpcConfig,
}

/// Load the driver configuration from a TOML file.
///
/// # Panics
///
/// This method panics if the config is invalid or on I/O errors.
pub async fn load(path: &Path) -> solver::Config {
    let data = fs::read_to_string(path)
        .await
        .unwrap_or_else(|e| panic!("I/O error while reading {path:?}: {e:?}"));
    // Not printing detailed error because it could potentially leak secrets.
    let config = super::unwrap_or_log(toml::de::from_str::<Config>(&data), &path);
    let weth = match (config.chain_id, config.weth) {
        (Some(chain_id), None) => contracts::Contracts::for_chain(chain_id).weth,
        (None, Some(weth)) => eth::WethAddress(weth),
        (Some(_), Some(_)) => panic!(
            "invalid configuration: cannot specify both `chain-id` and `weth` configuration \
             options",
        ),
        (None, None) => panic!(
            "invalid configuration: must specify either `chain-id` or `weth` configuration options",
        ),
    };

    solver::Config {
        weth,
        base_tokens: config
            .base_tokens
            .into_iter()
            .map(eth::TokenAddress)
            .collect(),
        max_hops: config.max_hops,
        max_partial_attempts: config.max_partial_attempts,
        solution_gas_offset: config.solution_gas_offset.into(),
        flashloan_gas_cost: eth::Gas(eth::U256::from(config.flashloan_gas_cost)),
        internalize_interactions: config.internalize_interactions,
        native_token_price_estimation_amount: config.native_token_price_estimation_amount,
        uni_v3_node_url: config.uni_v3_node_url,
        ethrpc: ethrpc::Config {
            ethrpc_max_batch_size: config.ethrpc.max_batch_size,
            ethrpc_max_concurrent_requests: config.ethrpc.max_concurrent_requests,
            ethrpc_batch_delay: config.ethrpc.batch_delay,
            ethrpc_timeout: config.ethrpc.timeout,
        },
    }
}

/// Returns minimum gas used for settling a single order.
/// (not accounting for the cost of additional interactions)
fn default_gas_offset() -> i64 {
    SETTLEMENT_OVERHEAD.try_into().unwrap()
}

/// Gas that flashloan orders (e.g. Aave debt swaps) typically need on top of a
/// regular single order settlement. Besides the flashloan itself this covers
/// the hooks that such orders usually come with.
fn default_flashloan_gas_cost() -> u64 {
    // Estimated by analyzing the cost effectiveness of flashloan orders
    // specifically as those use significantly more gas than standard orders.
    // Adding this offset caused the baseline solver to break even for
    // flashloan orders (with the `solution-gas-offset` configured at the
    // time).
    625_000
}

fn default_internalize_interactions() -> bool {
    true
}
