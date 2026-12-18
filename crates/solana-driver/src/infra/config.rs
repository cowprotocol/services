//! Configuration of infrastructural components.

use {
    crate::domain::{
        priority_fee::{MAX_COMPUTE_UNIT_LIMIT, MAX_RECENT_SLOTS, PriorityFeePolicy},
        settlement::MaxNativeShortfall,
        solver_fee::SolverFee,
    },
    configs::shared::LoggingConfig,
    serde::Deserialize,
    serde_ext::{
        Env,
        deserialize_nonempty_vec,
        deserialize_solana_pubkey_b58,
        deserialize_url_with_trailing_slash,
    },
    serde_with::{DisplayFromStr, serde_as},
    solana_sdk::pubkey::Pubkey,
    std::{net::SocketAddr, num::NonZero, path::Path, time::Duration},
    tokio::fs,
};

/// Load the driver configuration from a TOML file.
///
/// # Panics
///
/// This method panics if the config is invalid or on I/O errors.
pub async fn load(path: &Path) -> Config {
    let data = fs::read_to_string(path)
        .await
        .unwrap_or_else(|e| panic!("I/O error while reading {path:?}: {e:?}"));

    let config: Config = toml::de::from_str(&data).unwrap_or_else(|err| {
        if std::env::var("TOML_TRACE_ERROR").is_ok_and(|v| v == "1") {
            panic!("failed to parse TOML config at {path:?}: {err:#?}")
        } else {
            panic!(
                "failed to parse TOML config at: {path:?}. Set TOML_TRACE_ERROR=1 to print \
                 parsing error but this may leak secrets."
            )
        }
    });
    let priority_fee = &config.priority_fee;
    assert!(
        priority_fee.percentile <= 100,
        "priority-fee: percentile is above 100"
    );
    assert!(
        (1..=MAX_RECENT_SLOTS).contains(&priority_fee.recent_slots),
        "priority-fee: recent-slots is outside 1..={MAX_RECENT_SLOTS}"
    );
    assert!(
        (1..=MAX_COMPUTE_UNIT_LIMIT).contains(&priority_fee.default_compute_unit_limit),
        "priority-fee: default-compute-unit-limit is outside 1..={MAX_COMPUTE_UNIT_LIMIT}"
    );
    if let Some(bundles) = &config.bundles {
        assert!(
            !bundles.tip_accounts.is_empty(),
            "bundles: tip-accounts is empty"
        );
        assert!(bundles.tip_lamports > 0, "bundles: tip-lamports is 0");
        assert!(bundles.landing_slots > 0, "bundles: landing-slots is 0");
    }
    config
}

/// Configuration of infrastructural components.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    /// Chain and deployment-specific configuration.
    pub chain: Chain,
    /// RPC client configuration.
    pub rpc: Rpc,
    /// The priority fee policy for transactions.
    #[serde(default)]
    pub priority_fee: PriorityFeePolicy,
    /// Bundle endpoint settings. Without them, the driver sends no bundles.
    #[serde(default)]
    pub bundles: Option<Bundles>,
    /// HTTP API server configuration.
    pub http: Http,
    /// Logging configuration.
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Configured solver engines to query for solutions.
    #[serde(deserialize_with = "deserialize_nonempty_vec")]
    pub solvers: Vec<Solver>,
}

impl Config {
    /// Build the `observe::Config` for the tracing framework from the logging
    /// configuration.
    pub fn observe_config(&self) -> observe::Config {
        observe::Config::new(
            &self.logging.filter,
            self.logging.stderr_threshold,
            self.logging.use_json,
            None,
        )
    }
}

fn default_settlement_program_id() -> Pubkey {
    cow_settlement_interface::ID
}

/// Solana chain configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Chain {
    /// On-chain program id of the settlement contract. Defaults to the
    /// official deployment the interface crate exports.
    #[serde(
        default = "default_settlement_program_id",
        deserialize_with = "deserialize_solana_pubkey_b58"
    )]
    pub settlement_program_id: Pubkey,
}

/// RPC client configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Rpc {
    /// RPC endpoint to connect to.
    pub endpoint: url::Url,
    /// Timeout for individual RPC requests.
    #[serde(with = "humantime_serde")]
    pub request_timeout: Duration,
}

/// Bundle submission settings. Each settlement goes to the `sendBundle`
/// endpoints in one bundle with the order creations it needs. A bundle's
/// transactions land in order in one slot, or none of them land. If no endpoint
/// accepts the bundle, or it doesn't land in time, the driver sends the same
/// transactions one by one instead: the creations through the RPC endpoint,
/// then the settlement to the same endpoints through `sendTransaction`. The
/// settlement goes through the RPC endpoint only if none of them takes it. A
/// settlement that locks a vote account goes one by one from the start, since
/// block engines drop such a bundle.
#[serde_as]
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Bundles {
    /// The `sendBundle` endpoints, which also take `sendTransaction`. Every
    /// bundle goes to all of them at once.
    #[serde(deserialize_with = "deserialize_nonempty_vec")]
    pub endpoints: Vec<url::Url>,
    /// API key sent in the `X-Api-Key` header: the key itself, or `%NAME` to
    /// read it from the `NAME` environment variable. Absent means no key.
    #[serde(default)]
    pub api_key: Option<Env<String, true>>,
    /// The endpoints' tip accounts. Each settlement tips one picked at random,
    /// so settlements in flight don't all write-lock the same account.
    #[serde_as(as = "Vec<DisplayFromStr>")]
    pub tip_accounts: Vec<Pubkey>,
    /// Tip per settlement, in lamports. The tip is an instruction inside the
    /// settlement, so the solver pays it whichever way the settlement lands.
    /// When the driver handles fees, it cuts the tip from the fills like the
    /// network fee.
    pub tip_lamports: u64,
    /// How many slots a bundle gets to land before the driver sends its
    /// transactions one by one.
    #[serde(default = "default_bundle_landing_slots")]
    pub landing_slots: u64,
}

const fn default_bundle_landing_slots() -> u64 {
    8
}

/// HTTP API server configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Http {
    /// Address the HTTP API server binds to and listens on.
    pub bind_address: SocketAddr,
    /// Port the metrics and probes server binds to, on every interface.
    #[serde(default = "default_metrics_port")]
    pub metrics_port: u16,
}

const fn default_metrics_port() -> u16 {
    observe::metrics::DEFAULT_METRICS_PORT
}

/// A configured solver engine.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Solver {
    /// Human-readable name identifying this solver, used for logging and
    /// metrics.
    pub name: String,
    /// HTTP endpoint of the solver engine API.
    #[serde(deserialize_with = "deserialize_url_with_trailing_slash")]
    pub endpoint: url::Url,
    /// The solver's settlement signer. The driver's on-chain identity for
    /// this solver derives from it.
    pub signer: cow_solana_signer::Config,
    /// Temporary staging knob: solve only auctions whose id is a multiple of
    /// this value and sit the rest out, so other solvers win settlements to
    /// test against. Absent means every auction.
    #[serde(default)]
    pub solve_every_nth_auction: Option<NonZero<u64>>,
    /// Who prices the execution costs into the fills, see [`FeeHandler`].
    /// Absent means the driver.
    #[serde(default)]
    pub fee_handler: FeeHandler,
    /// Volume-based solver fee in basis points, `0..10_000`. Sell orders
    /// deliver `(1 − fee)` of the fill's buy leg; buy orders pull `(1 + fee)`
    /// of its sell leg. The difference stays in the buy-mint buffer PDA (sell
    /// orders) or the solver's sell ATA (buy orders). Bids and quotes shrink
    /// accordingly. Absent means no fee.
    #[serde(default)]
    pub solver_fee_bps: Option<SolverFee>,
    /// The largest share of a settlement's native SOL payouts, in basis points
    /// `0..10_000`, that the solver's own SOL covers when the swap delivers
    /// less SOL than the payouts. A larger shortfall reverts the settlement.
    /// Absent means none.
    #[serde(default)]
    pub max_native_shortfall_bps: Option<MaxNativeShortfall>,
}

/// Who prices a settlement's execution costs, its network fee and the rent
/// of the buy token accounts it creates, into the fills: the driver cuts
/// them from every fill the engine reports, or the solver engine prices them
/// in itself.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum FeeHandler {
    #[default]
    Driver,
    Solver,
}

#[cfg(test)]
mod tests {
    use {super::*, std::path::Path};

    #[tokio::test]
    async fn load_example_toml() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("example.toml");
        let config = load(&path).await;

        assert_eq!(
            config.rpc.endpoint.as_str(),
            "https://api.mainnet-beta.solana.com/"
        );
        assert_eq!(config.http.metrics_port, 9586);
        assert_eq!(config.solvers.len(), 1);
        assert_eq!(config.solvers[0].name, "baseline");
        assert!(matches!(
            &config.solvers[0].signer,
            cow_solana_signer::Config::Keypair(path) if path == Path::new("/path/to/keypair.json")
        ));
        assert_eq!(config.logging.filter, "info,solana_driver=debug");
        assert_eq!(config.logging.stderr_threshold, None);
        assert!(!config.logging.use_json);
        assert_eq!(config.priority_fee, PriorityFeePolicy::default());
        assert!(config.bundles.is_none());
    }

    #[test]
    fn bundles_parse_with_the_key_redacted() {
        let bundles: Bundles = toml::de::from_str(
            r#"
            endpoints = ["https://bundles.example.com"]
            api-key = "secret"
            tip-accounts = ["11111111111111111111111111111111"]
            tip-lamports = 10000
            "#,
        )
        .unwrap();
        assert_eq!(
            bundles.api_key.as_deref().map(String::as_str),
            Some("secret")
        );
        assert_eq!(bundles.tip_accounts, [Pubkey::default()]);
        assert_eq!(bundles.landing_slots, 8);
        assert!(!format!("{bundles:?}").contains("secret"));
    }

    #[test]
    fn solver_config_parses() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
        "#;
        let solver: Solver = toml::de::from_str(solver_config).unwrap();
        assert_eq!(solver.name, "baseline");
        assert!(matches!(
            &solver.signer,
            cow_solana_signer::Config::Keypair(path) if path == Path::new("/path/to/keypair.json")
        ));
    }

    #[test]
    fn chain_defaults_to_interface_program_id() {
        let chain: Chain = toml::de::from_str("").unwrap();
        assert_eq!(chain.settlement_program_id, cow_settlement_interface::ID);
    }

    #[test]
    fn fee_handler_parses_and_defaults_to_the_driver() {
        let solver = |fee_handler: &str| {
            toml::de::from_str::<Solver>(&format!(
                r#"
                name = "baseline"
                endpoint = "http://localhost:8001"
                signer = {{ keypair = "/path/to/keypair.json" }}
                {fee_handler}
                "#
            ))
        };
        assert_eq!(solver("").unwrap().fee_handler, FeeHandler::Driver);
        assert_eq!(
            solver(r#"fee-handler = "solver""#).unwrap().fee_handler,
            FeeHandler::Solver
        );
        assert!(solver(r#"fee-handler = "autopilot""#).is_err());
    }

    #[test]
    fn solver_fee_bps_defaults_to_none() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
        "#;
        let solver: Solver = toml::de::from_str(solver_config).unwrap();
        assert!(solver.solver_fee_bps.is_none());
    }

    #[test]
    fn solver_fee_bps_parses() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
            solver-fee-bps = 500
        "#;
        let solver: Solver = toml::de::from_str(solver_config).unwrap();
        assert_eq!(
            solver.solver_fee_bps,
            Some(SolverFee::try_from(500).unwrap())
        );
    }

    #[test]
    fn solver_fee_bps_at_max_is_rejected() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
            solver-fee-bps = 10000
        "#;
        assert!(toml::de::from_str::<Solver>(solver_config).is_err());
    }

    #[test]
    fn solver_fee_bps_out_of_u16_range_is_rejected() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
            solver-fee-bps = 65536
        "#;
        assert!(toml::de::from_str::<Solver>(solver_config).is_err());
    }

    #[test]
    fn max_native_shortfall_bps_parses() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
            max-native-shortfall-bps = 40
        "#;
        let solver: Solver = toml::de::from_str(solver_config).unwrap();
        assert_eq!(
            solver.max_native_shortfall_bps,
            Some(MaxNativeShortfall::try_from(40).unwrap())
        );
    }

    #[test]
    fn max_native_shortfall_bps_at_max_is_rejected() {
        let solver_config = r#"
            name = "baseline"
            endpoint = "http://localhost:8001"
            signer = { keypair = "/path/to/keypair.json" }
            max-native-shortfall-bps = 10000
        "#;
        assert!(toml::de::from_str::<Solver>(solver_config).is_err());
    }
}
