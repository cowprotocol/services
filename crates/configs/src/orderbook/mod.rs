use {
    crate::{
        database::DatabasePoolConfig,
        dynamic::DynamicConfig,
        fee_engine::FeeEngineConfig,
        fee_factor::FeeFactor,
        http_client::HttpClient,
        order_quoting::OrderQuoting,
        orderbook::{
            ipfs::IpfsConfig,
            native_price::NativePriceConfig,
            order_validation::OrderValidationConfig,
        },
        price_estimation::PriceEstimation,
        shared::SharedConfig,
    },
    alloy_primitives::Address,
    anyhow::anyhow,
    chrono::{DateTime, Utc},
    serde::{Deserialize, Serialize},
    std::{
        collections::HashSet,
        net::{Ipv4Addr, SocketAddr, SocketAddrV4},
        path::Path,
        time::Duration,
    },
};

pub mod ipfs;
pub mod native_price;
pub mod order_validation;

const fn default_bind_address() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 8080))
}

const fn default_app_data_size_limit() -> usize {
    8192
}

const fn default_app_data_cache_max_bytes() -> u64 {
    32 * 1024 * 1024 // 32 MiB
}

const fn default_active_order_competition_threshold() -> u32 {
    5
}

const fn default_simulation_timeout() -> Duration {
    Duration::from_secs(2)
}

/// Volume-based protocol fee applied to orders.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct VolumeFeeConfig {
    /// Fee as a fraction of the order volume (e.g. 0.0002 = 0.02%).
    pub factor: Option<FeeFactor>,
    /// Timestamp from which this fee configuration becomes effective.
    pub effective_from_timestamp: Option<DateTime<Utc>>,
}

/// Top-level orderbook service configuration.
// NOTE: cannot add deny_unknown_fields during the config migration
#[derive(Debug, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Configuration {
    /// Shared settings (node URL, gas estimators, logging, etc.).
    #[serde(default)]
    pub shared: SharedConfig,

    /// Bind address for the Orderbook.
    #[serde(default = "default_bind_address")]
    pub bind_address: SocketAddr,

    /// Configuration for the order validation system.
    #[serde(default)]
    pub order_validation: OrderValidationConfig,

    /// Configuration for the banned users mechanism,
    /// such as their addresses and the size of the banned user's cache.
    #[serde(default)]
    pub banned_users: banned_users::Config<Address>,

    /// Configuration for the IPFS gateway, supports token authentication.
    pub ipfs: Option<IpfsConfig>,

    /// Protocol fee rules, the partner fee cap and the USD reference token.
    pub fee_engine: FeeEngineConfig,

    /// Maximum allowed size (in bytes) for order app-data.
    #[serde(default = "default_app_data_size_limit")]
    pub app_data_size_limit: usize,

    /// Approximate maximum memory (in bytes) of the in-memory app-data cache,
    /// per-entry overhead included.
    #[serde(default = "default_app_data_cache_max_bytes")]
    pub app_data_cache_max_bytes: u64,

    /// Missed auctions threshold after which an order is no longer "active".
    #[serde(default = "default_active_order_competition_threshold")]
    pub active_order_competition_threshold: u32,

    /// Denylist of tokens (due to lack of support, or other reason).
    #[serde(default)]
    pub unsupported_tokens: Vec<Address>,

    /// Whether to skip EIP-1271 signature validation.
    #[serde(default)]
    pub eip1271_skip_creation_validation: bool,

    /// Configuration for the native price estimation mechanism.
    pub native_price_estimation: NativePriceConfig,

    /// Database connection pool settings.
    #[serde(default)]
    pub database: DatabasePoolConfig,

    /// Configurations for the HTTP client (e.g. HTTP timeout).
    #[serde(default)]
    pub http_client: HttpClient,

    /// Configurations for the order creation process.
    pub order_quoting: OrderQuoting,

    /// Configurations for price estimation (tenderly, rate limiting, CoinGecko,
    /// 1inch, quote verification, balance overrides, etc.).
    #[serde(default)]
    pub price_estimation: PriceEstimation,

    /// Per-call timeout for order-creation simulation.
    #[serde(default = "default_simulation_timeout", with = "humantime_serde")]
    pub order_simulation_timeout: Duration,

    /// Flashloan lenders whose orders a passing order-creation simulation
    /// accepts even when the EIP-1271 signature or transfer check fails.
    #[serde(default)]
    pub order_simulation_ignore_legacy_checks_for_lenders: HashSet<Address>,

    /// Reject fill-or-kill EIP-1271 flashloan orders whose order-creation
    /// simulation reverts. Simulations that time out or fail to run never
    /// reject.
    #[serde(default)]
    pub order_simulation_enforce_for_flashloans: bool,

    /// When enabled, solver competition endpoints return 404 until the
    /// auction's submission deadline block has been reached.
    #[serde(default)]
    pub hide_competition_before_deadline: bool,

    /// Where to read overrides of this configuration while the service runs,
    /// and what each may change. They are applied in this order. Without one
    /// only this configuration applies.
    #[serde(default)]
    pub dynamic_config: Vec<DynamicConfig>,
}

impl Configuration {
    pub async fn from_path<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        match toml::from_str(&tokio::fs::read_to_string(&path).await?) {
            Ok(self_) => Ok(self_),
            Err(err) if std::env::var("TOML_TRACE_ERROR").is_ok_and(|v| v == "1") => Err(anyhow!(
                "failed to parse TOML config at {}: {err:#?}",
                path.as_ref().display()
            )),
            Err(_) => Err(anyhow!(
                "failed to parse TOML config at: {}. Set TOML_TRACE_ERROR=1 to print parsing \
                 error but this may leak secrets.",
                path.as_ref().display()
            )),
        }
    }

    /// Renders the configuration from parsed TOML, for example a static
    /// configuration that an override was merged into.
    pub fn from_table(table: toml::Table) -> anyhow::Result<Self> {
        table.try_into::<Self>()?.validate()
    }

    pub fn validate(self) -> anyhow::Result<Self> {
        self.shared.validate()?;
        // Also when an override replaces the list of drivers.
        anyhow::ensure!(
            !self.order_quoting.price_estimation_drivers.is_empty(),
            "the orderbook needs a price-estimation-driver that is not suspended"
        );
        Ok(self)
    }
}

#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use {
        crate::{
            orderbook::{
                Configuration,
                default_active_order_competition_threshold,
                default_app_data_cache_max_bytes,
                default_app_data_size_limit,
                default_bind_address,
                native_price::NativePriceConfig,
            },
            price_estimation::PriceEstimation,
            test_util::TestDefault,
        },
        std::{path::Path, time::Duration},
    };

    impl Configuration {
        pub async fn to_path<P: AsRef<Path>>(&self, path: P) -> anyhow::Result<()> {
            Ok(tokio::fs::write(path, toml::to_string_pretty(self)?).await?)
        }

        pub fn to_temp_path(&self) -> tempfile::NamedTempFile {
            use std::io::Write;
            let mut file =
                tempfile::NamedTempFile::new().expect("temp file creation should not fail");
            file.write_all(
                toml::to_string_pretty(self)
                    .expect("serialization should not fail")
                    .as_bytes(),
            )
            .expect("writing to temp file should not fail");
            file
        }

        pub fn to_cli_args(&self) -> (tempfile::NamedTempFile, String) {
            let named_temp_file = self.to_temp_path();
            let cli_arg = format!("--config={}", named_temp_file.path().display());
            (named_temp_file, cli_arg)
        }
    }

    impl TestDefault for Configuration {
        fn test_default() -> Self {
            use crate::test_util::TestDefault;

            Self {
                shared: Default::default(),
                bind_address: default_bind_address(),
                order_validation: Default::default(),
                banned_users: Default::default(),
                ipfs: Default::default(),
                fee_engine: super::FeeEngineConfig::test_default(),
                app_data_size_limit: default_app_data_size_limit(),
                app_data_cache_max_bytes: default_app_data_cache_max_bytes(),
                active_order_competition_threshold: default_active_order_competition_threshold(),
                unsupported_tokens: Default::default(),
                eip1271_skip_creation_validation: Default::default(),
                // NOTE: NativePriceConfig needs to be moved to the config crate
                // and then it can have the test_default trait impl
                native_price_estimation: NativePriceConfig::test_default(),
                database: TestDefault::test_default(),
                http_client: Default::default(),
                order_quoting: TestDefault::test_default(),
                price_estimation: PriceEstimation::test_default(),
                order_simulation_timeout: Duration::from_secs(2),
                order_simulation_ignore_legacy_checks_for_lenders: Default::default(),
                order_simulation_enforce_for_flashloans: false,
                hide_competition_before_deadline: false,
                dynamic_config: vec![],
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            native_price_estimators::{NativePriceEstimator, NativePriceEstimators},
            orderbook::order_validation::SameTokensPolicy,
            test_util::TestDefault,
        },
        alloy_primitives::address,
        std::time::Duration,
    };

    #[test]
    fn deserialize_full_configuration() {
        let toml = r#"
        app-data-size-limit = 4096
        app-data-cache-max-bytes = 1048576
        active-order-competition-threshold = 10
        unsupported-tokens = ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"]
        eip1271-skip-creation-validation = true
        hide-competition-before-deadline = true
        order-simulation-timeout = "3s"
        order-simulation-ignore-legacy-checks-for-lenders = ["0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"]
        order-simulation-enforce-for-flashloans = true

        [banned-users]
        addresses = ["0xdead000000000000000000000000000000000000"]

        [order-validation]
        min-order-validity-period = "2m"
        max-order-validity-period = "30d"
        max-limit-orders-per-user = 5
        max-gas-per-order = 5000000
        same-tokens-policy = "allow-sell"

        [ipfs]
        gateway = "https://gateway.pinata.cloud/ipfs/"
        auth-token = "my-secret-key"

        [native-price-estimation]
        estimators = [[{type = "CoinGecko"}]]

        [order-quoting]
        price-estimation-drivers = []

        [fee-engine]
        usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"

        [fee-engine.partner-fees]
        max-volume-bps = 500

        [[fee-engine.rule]]
        name = "Default"
        when = "true"
        fee = "volume(2)"
        "#;

        let config: Configuration = toml::from_str(toml).unwrap();

        let fee_engine = config.fee_engine;
        assert_eq!(
            fee_engine.usd_reference_token,
            alloy_primitives::address!("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48")
        );
        assert_eq!(fee_engine.rules.unwrap().as_array().unwrap().len(), 1);
        assert_eq!(
            fee_engine.partner_fees.unwrap()["max-volume-bps"].as_integer(),
            Some(500)
        );

        assert_eq!(config.app_data_size_limit, 4096);
        assert_eq!(config.app_data_cache_max_bytes, 1_048_576);
        assert_eq!(config.active_order_competition_threshold, 10);
        assert_eq!(config.unsupported_tokens.len(), 1);
        assert_eq!(config.banned_users.addresses.len(), 1);
        assert!(config.eip1271_skip_creation_validation);
        assert!(config.hide_competition_before_deadline);
        assert_eq!(config.order_simulation_timeout, Duration::from_secs(3));
        assert_eq!(
            config.order_simulation_ignore_legacy_checks_for_lenders,
            HashSet::from([address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2")])
        );
        assert!(config.order_simulation_enforce_for_flashloans);

        assert!(matches!(
            config.order_validation.same_tokens_policy,
            SameTokensPolicy::AllowSell
        ));
        assert_eq!(config.order_validation.max_limit_orders_per_user, 5);

        assert_eq!(
            config.order_validation.min_order_validity_period,
            Duration::from_secs(120)
        );
        assert_eq!(
            config.order_validation.max_order_validity_period,
            Duration::from_secs(2_592_000)
        );

        let ipfs = config.ipfs.unwrap();
        assert_eq!(ipfs.gateway.as_str(), "https://gateway.pinata.cloud/ipfs/");
        assert_eq!(ipfs.auth_token.unwrap().into_inner(), "my-secret-key");
    }

    #[test]
    fn deserialize_configuration_defaults() {
        let toml = r#"
        [native-price-estimation]
        estimators = [[{type = "CoinGecko"}]]

        [order-quoting]
        price-estimation-drivers = []

        [fee-engine]
        usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
        "#;
        let config: Configuration = toml::from_str(toml).unwrap();

        assert_eq!(config.app_data_size_limit, 8192);
        assert_eq!(config.app_data_cache_max_bytes, 32 * 1024 * 1024);
        assert_eq!(config.active_order_competition_threshold, 5);

        assert_eq!(
            config.order_validation.min_order_validity_period,
            Duration::from_secs(60)
        );
        assert_eq!(
            config.order_validation.max_order_validity_period,
            Duration::from_secs(31_536_000)
        );

        assert!(config.ipfs.is_none());
        assert!(config.unsupported_tokens.is_empty());
        assert!(config.banned_users.addresses.is_empty());
        assert!(!config.eip1271_skip_creation_validation);
        assert!(!config.hide_competition_before_deadline);
        assert!(
            config
                .order_simulation_ignore_legacy_checks_for_lenders
                .is_empty()
        );
        assert!(!config.order_simulation_enforce_for_flashloans);
    }

    #[test]
    fn deserialize_dynamic_config() {
        let toml = r#"
        unsupported-tokens = ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"]
        order-simulation-timeout = "3s"

        [order-validation]
        max-order-validity-period = "30d"
        same-tokens-policy = "allow-sell"

        [ipfs]
        gateway = "https://gateway.pinata.cloud/ipfs/"
        auth-token = "my-secret-key"

        [native-price-estimation]
        estimators = [[{type = "CoinGecko"}]]

        [order-quoting]
        price-estimation-drivers = [{ name = "a", url = "http://a:8080" }]

        [fee-engine]
        usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"

        [[dynamic-config]]
        name = "quoter-suspensions"
        source = { s3 = { bucket = "some-bucket", key = "overrides/prod_mainnet.toml" } }
        poll-interval = "30s"
        allowed-paths = ["order-quoting.price-estimation-drivers.*.suspended"]
        "#;
        let config: Configuration = toml::from_str(toml).unwrap();

        let [dynamic_config] = config.dynamic_config.as_slice() else {
            panic!("one dynamic config");
        };
        assert_eq!(
            dynamic_config.source,
            crate::dynamic::Source::S3 {
                bucket: "some-bucket".to_string(),
                key: "overrides/prod_mainnet.toml".to_string(),
            }
        );
        assert_eq!(dynamic_config.poll_interval, Duration::from_secs(30));

        // An override is merged into the parsed file, so the configuration
        // has to come out of that the way it comes out of the file.
        let rendered = Configuration::from_table(toml::from_str(toml).unwrap()).unwrap();
        assert_eq!(format!("{rendered:?}"), format!("{config:?}"));
    }

    #[test]
    fn an_override_takes_drivers_out_of_the_configuration() {
        use crate::dynamic::{AllowList, merge};

        let base: toml::Table = toml::from_str(
            r#"
            [native-price-estimation]
            estimators = [[{type = "CoinGecko"}]]

            [order-quoting]
            price-estimation-drivers = [
                { name = "a", url = "http://a:8080" },
                { name = "b", url = "http://b:8080" },
                { name = "c", url = "http://c:8080" },
            ]

            [fee-engine]
            usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
            "#,
        )
        .unwrap();
        let allowed = AllowList::from(["order-quoting.price-estimation-drivers.*.suspended"]);
        let drivers = |overrides: &str| {
            let overrides: toml::Table = toml::from_str(overrides).unwrap();
            let merged = merge(&base, &overrides, &allowed).unwrap();
            Configuration::from_table(merged.config).map(|config| {
                let drivers = config.order_quoting.price_estimation_drivers;
                let names: Vec<_> = drivers.into_iter().map(|driver| driver.name).collect();
                names.join(",")
            })
        };

        assert_eq!(drivers("").unwrap(), "a,b,c");
        assert_eq!(
            drivers(
                r#"
                [[order-quoting.price-estimation-drivers]]
                name = "b"
                suspended = true
                "#
            )
            .unwrap(),
            "a,c"
        );
        assert_eq!(
            drivers(
                r#"
                [[order-quoting.price-estimation-drivers]]
                name = "b"
                suspended = true

                [[order-quoting.price-estimation-drivers]]
                name = "c"
                suspended = true
                "#
            )
            .unwrap(),
            "a"
        );
        assert!(
            drivers(
                r#"
                [[order-quoting.price-estimation-drivers]]
                name = "a"
                suspended = true

                [[order-quoting.price-estimation-drivers]]
                name = "b"
                suspended = true

                [[order-quoting.price-estimation-drivers]]
                name = "c"
                suspended = true
                "#
            )
            .is_err()
        );
    }

    #[test]
    fn needs_a_quote_driver() {
        let config = r#"
            [native-price-estimation]
            estimators = [[{type = "CoinGecko"}]]

            [order-quoting]
            price-estimation-drivers = []

            [fee-engine]
            usd-reference-token = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
        "#;
        let err = Configuration::from_table(toml::from_str(config).unwrap()).unwrap_err();
        assert!(err.to_string().contains("price-estimation-driver"), "{err}");
    }

    #[test]
    fn roundtrip_serialization() {
        let config = Configuration {
            shared: Default::default(),
            bind_address: default_bind_address(),
            order_validation: OrderValidationConfig {
                min_order_validity_period: Duration::from_secs(120),
                max_order_validity_period: Duration::from_secs(86400),
                max_limit_orders_per_user: 5,
                max_gas_per_order: 6_000_000,
                same_tokens_policy: SameTokensPolicy::AllowSell,
                canonical_batch_interval: None,
            },
            ipfs: Some(IpfsConfig {
                gateway: "https://gateway.pinata.cloud/ipfs/".parse().unwrap(),
                auth_token: Some(serde_ext::Env("secret".to_string())),
            }),
            app_data_size_limit: 4096,
            app_data_cache_max_bytes: 1_048_576,
            active_order_competition_threshold: 10,
            fee_engine: FeeEngineConfig::test_default(),
            unsupported_tokens: vec![
                "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
                    .parse()
                    .unwrap(),
            ],
            banned_users: Default::default(),
            eip1271_skip_creation_validation: true,
            hide_competition_before_deadline: true,
            native_price_estimation: NativePriceConfig {
                estimators: NativePriceEstimators::new(vec![vec![NativePriceEstimator::CoinGecko]]),
                fallback_estimators: None,
                ..NativePriceConfig::test_default()
            },
            order_quoting: TestDefault::test_default(),
            database: TestDefault::test_default(),
            http_client: Default::default(),
            price_estimation: Default::default(),
            order_simulation_timeout: default_simulation_timeout(),
            order_simulation_ignore_legacy_checks_for_lenders: HashSet::from([address!(
                "87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2"
            )]),
            order_simulation_enforce_for_flashloans: true,
            dynamic_config: vec![],
        };

        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: Configuration = toml::from_str(&serialized).unwrap();

        assert_eq!(config.app_data_size_limit, deserialized.app_data_size_limit);
        assert_eq!(
            config.active_order_competition_threshold,
            deserialized.active_order_competition_threshold
        );
        assert_eq!(config.unsupported_tokens, deserialized.unsupported_tokens);
        assert_eq!(
            config.banned_users.addresses,
            deserialized.banned_users.addresses
        );
        assert_eq!(
            config.eip1271_skip_creation_validation,
            deserialized.eip1271_skip_creation_validation
        );
        assert_eq!(
            config.hide_competition_before_deadline,
            deserialized.hide_competition_before_deadline
        );
        assert_eq!(
            config.order_simulation_ignore_legacy_checks_for_lenders,
            deserialized.order_simulation_ignore_legacy_checks_for_lenders
        );
        assert_eq!(
            config.order_simulation_enforce_for_flashloans,
            deserialized.order_simulation_enforce_for_flashloans
        );
        assert_eq!(config.http_client.timeout, deserialized.http_client.timeout)
    }
}
