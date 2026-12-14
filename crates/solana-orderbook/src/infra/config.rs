//! Configuration of infrastructural components.

use {
    crate::infra::api::ValidationParameters,
    configs::{
        database::DatabasePoolConfig,
        order_quoting::ExternalSolver,
        orderbook::VolumeFeeConfig,
        price_estimation::QuoteVerificationMode,
        shared::LoggingConfig,
    },
    observe::redact::PartiallyRedactedUrl,
    serde::Deserialize,
    serde_ext::{deserialize_solana_pubkey_b58, deserialize_url_with_trailing_slash},
    solana_sdk::pubkey::Pubkey,
    std::{fmt, net::SocketAddr, num::NonZero, path::Path, time::Duration},
    tokio::fs,
    url::Url,
};

/// Load the orderbook configuration from a TOML file.
///
/// # Panics
///
/// This method panics if the config is invalid or on I/O errors.
pub async fn load(path: &Path) -> Config {
    let data = fs::read_to_string(path)
        .await
        .unwrap_or_else(|e| panic!("I/O error while reading {path:?}: {e:?}"));

    toml::de::from_str(&data).unwrap_or_else(|err| {
        if std::env::var("TOML_TRACE_ERROR").is_ok_and(|v| v == "1") {
            panic!("failed to parse TOML config at {path:?}: {err:#?}")
        } else {
            panic!(
                "failed to parse TOML config at: {path:?}. Set TOML_TRACE_ERROR=1 to print \
                 parsing error but this may leak secrets."
            )
        }
    })
}

/// Configuration of infrastructural components.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    /// Connection configuration for the database the indexer writes to. The
    /// orderbook only reads, so the read URL wins when configured.
    #[serde(default)]
    pub database: DatabasePoolConfig,
    /// HTTP API server configuration.
    pub http: Http,
    /// Quote endpoint configuration.
    pub quoting: Quoting,
    /// The volume protocol fee netted out of quotes, the factor the
    /// autopilot's volume policy charges. Absent, quotes carry no protocol
    /// fee.
    pub volume_fee: Option<VolumeFeeConfig>,
    /// The Solana JSON-RPC node. Required by sponsored order placement.
    pub rpc: Option<Rpc>,
    /// Sponsored order placement. Absent disables `POST /api/v1/orders`.
    pub sponsoring: Option<Sponsoring>,
    /// Quote verification. Absent, every quote is unverified.
    pub quote_verification: Option<QuoteVerification>,
    /// Quotes for orders created on chain. Absent, such an order gets none.
    /// To be set only next to an autopilot whose `quote-link-grace-period`
    /// holds these orders: an order the autopilot cuts first gets no quote.
    pub on_chain_quotes: Option<OnChainQuotes>,
    /// Most bytes an app data document may have.
    #[serde(default = "default_app_data_size_limit")]
    pub app_data_size_limit: usize,
    /// Accounts refused a quote and a sponsored placement.
    #[serde(default)]
    pub banned_users: banned_users::Config<Pubkey>,
    /// Logging configuration.
    #[serde(default)]
    pub logging: LoggingConfig,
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

/// Quote endpoint configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Quoting {
    /// The drivers asked to quote orders. An entry is a `name` and a `url`,
    /// like the EVM orderbook's `price-estimation-drivers`, and the name
    /// labels the driver's quotes in logs and metrics. A bare URL is named
    /// after the last segment of its path. A missing trailing slash is added
    /// to each URL: routes resolve relative to it, so without it the last
    /// path segment would be replaced rather than extended.
    #[serde(deserialize_with = "deserialize_drivers")]
    pub drivers: Vec<ExternalSolver>,
    /// Base URL of the autopilot, whose native price cache gates quotes: a
    /// pair with a token no estimator prices answers `NoLiquidity`.
    #[serde(deserialize_with = "deserialize_url_with_trailing_slash")]
    pub autopilot: Url,
    /// How long the driver has to answer before the quote fails.
    #[serde(with = "humantime_serde", default = "default_quote_timeout")]
    pub timeout: Duration,
    /// Least far in the future an order's `validTo` may lie, for quotes and
    /// sponsored placement alike.
    #[serde(with = "humantime_serde", default = "default_min_validity")]
    pub min_validity: Duration,
    /// Furthest in the future an order's `validTo` may lie, for quotes and
    /// sponsored placement alike.
    #[serde(with = "humantime_serde", default = "default_max_validity")]
    pub max_validity: Duration,
    /// How long the quoted amounts are honored.
    #[serde(with = "humantime_serde", default = "default_quote_expiry")]
    pub quote_expiry: Duration,
    /// How many drivers a `priceQuality: fast` quote waits for before it
    /// answers with the best of them. As this grows, a fast quote approaches
    /// an `optimal` one. More than the configured drivers waits for all.
    #[serde(default = "default_fast_results_required")]
    pub fast_results_required: NonZero<usize>,
}

impl Quoting {
    /// The `validTo` bounds as the API consumes them.
    pub fn validation(&self) -> ValidationParameters {
        ValidationParameters {
            min_validity: self.min_validity,
            max_validity: self.max_validity,
        }
    }
}

/// Solana JSON-RPC node configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Rpc {
    /// HTTP endpoint of the Solana JSON-RPC node.
    pub endpoint: Url,
    /// Ceiling on one RPC request.
    #[serde(with = "humantime_serde", default = "default_rpc_timeout")]
    pub request_timeout: Duration,
}

/// Sponsored order placement configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Sponsoring {
    /// The funding account a sponsored creation transaction must name as its
    /// fee payer and rent payer. The autopilot countersigns with its key.
    #[serde(deserialize_with = "deserialize_solana_pubkey_b58")]
    pub funder: Pubkey,
    /// The settlement program a creation transaction must target. Defaults
    /// to the official deployment the interface crate exports.
    #[serde(
        default = "default_settlement_program_id",
        deserialize_with = "deserialize_solana_pubkey_b58"
    )]
    pub settlement_program: Pubkey,
    /// The most the funder will pay in priority fee for one creation, in
    /// lamports. The client sets the compute unit price and limit whose
    /// product this bounds, so it caps what a placement can spend.
    #[serde(default = "default_max_priority_fee_lamports")]
    pub max_priority_fee_lamports: u64,
}

/// Configuration of the task that decides the quote of each order created
/// on chain, as placement decides a sponsored order's. Of the orderbooks
/// sharing a database, one runs the task and the others stand by.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct OnChainQuotes {
    /// How often the task looks for orders waiting for their decision. Must
    /// be above zero.
    #[serde(
        deserialize_with = "deserialize_nonzero_duration",
        default = "default_on_chain_quote_poll_interval"
    )]
    pub poll_interval: Duration,
}

fn default_on_chain_quote_poll_interval() -> Duration {
    Duration::from_millis(500)
}

/// Parses a human-readable duration and rejects zero.
fn deserialize_nonzero_duration<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let duration: Duration = humantime_serde::deserialize(deserializer)?;
    if duration.is_zero() {
        return Err(serde::de::Error::custom("the duration must be above zero"));
    }
    Ok(duration)
}

/// Quote verification configuration: each driver's quoted settlement is
/// simulated behind the quoted order's creation. Requires the `[rpc]`
/// section, which reads the mints and their holders.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct QuoteVerification {
    /// Whether a verified quote outranks an unverified one. Every quote is
    /// verified and reported either way.
    #[serde(default)]
    pub mode: QuoteVerificationMode,
    /// HTTP endpoint of a node with the Jito `simulateBundle` extension.
    pub bundle_endpoint: Url,
    /// HTTP endpoint of a node serving `getTokenLargestAccounts`, which needs
    /// the `spl-token-mint` account index. Absent, quotes selling a mint
    /// without a mint authority stay unverified.
    pub holders_endpoint: Option<Url>,
    /// How inaccurate a quote must be before it is dropped, as the share of
    /// the sell or buy amount the settlement program's buffers may pay.
    /// Defaults to 1.
    #[serde(default = "default_quote_inaccuracy_limit")]
    pub quote_inaccuracy_limit: f64,
    /// The settlement program the quoted settlements target. Defaults to the
    /// official deployment the interface crate exports.
    #[serde(
        default = "default_settlement_program_id",
        deserialize_with = "deserialize_solana_pubkey_b58"
    )]
    pub settlement_program: Pubkey,
}

impl fmt::Debug for QuoteVerification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuoteVerification")
            .field("mode", &self.mode)
            .field("bundle_endpoint", &self.bundle_endpoint)
            // Providers like Alchemy put the API key in the path.
            .field(
                "holders_endpoint",
                &self.holders_endpoint.as_ref().map(|_| "<REDACTED>"),
            )
            .field("quote_inaccuracy_limit", &self.quote_inaccuracy_limit)
            .field("settlement_program", &self.settlement_program)
            .finish()
    }
}

/// The EVM orderbook's default.
fn default_quote_inaccuracy_limit() -> f64 {
    1.0
}

/// Wallets commonly ask 75,000 to 100,000 lamports for a creation, so a
/// deployment raises this in config. The fallback errs towards refusing a
/// placement over burning funder lamports.
fn default_max_priority_fee_lamports() -> u64 {
    100_000
}

fn default_settlement_program_id() -> Pubkey {
    cow_settlement_interface::ID
}

fn default_rpc_timeout() -> Duration {
    Duration::from_secs(5)
}

/// The EVM orderbook's default.
fn default_app_data_size_limit() -> usize {
    8192
}

/// A `[quoting]` driver entry.
#[derive(Deserialize)]
#[serde(untagged)]
enum DriverEntry {
    Named(ExternalSolver),
    Url(Url),
}

/// Names each bare URL after its path and appends the trailing slash
/// `Url::join` needs to every URL.
fn deserialize_drivers<'de, D>(deserializer: D) -> Result<Vec<ExternalSolver>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let entries = Vec::<DriverEntry>::deserialize(deserializer)?;
    Ok(entries
        .into_iter()
        .map(|entry| {
            let (name, mut url) = match entry {
                DriverEntry::Named(ExternalSolver { name, url }) => (name, url.0),
                DriverEntry::Url(url) => (path_name(&url), url),
            };
            if !url.path().ends_with('/') {
                url.set_path(&format!("{}/", url.path()));
            }
            ExternalSolver {
                name,
                url: PartiallyRedactedUrl(url),
            }
        })
        .collect())
}

/// The last non-empty segment of a URL's path, or its host for a URL without
/// a path.
fn path_name(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .or(url.host_str())
        .unwrap_or_default()
        .to_owned()
}

fn default_quote_timeout() -> Duration {
    Duration::from_secs(5)
}

fn default_min_validity() -> Duration {
    ValidationParameters::default().min_validity
}

fn default_max_validity() -> Duration {
    ValidationParameters::default().max_validity
}

fn default_quote_expiry() -> Duration {
    Duration::from_secs(60)
}

/// The EVM orderbook's default.
fn default_fast_results_required() -> NonZero<usize> {
    NonZero::new(2).expect("two is not zero")
}

/// HTTP API server configuration.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Http {
    /// Address the HTTP API server binds to and listens on.
    pub bind_address: SocketAddr,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loads_the_example_config() {
        let config = load(Path::new("example.toml")).await;
        assert_eq!(config.database.write_url.as_str(), "postgresql://");
        assert!(config.database.read_url.is_none());
        assert_eq!(config.http.bind_address, "0.0.0.0:8080".parse().unwrap());
        assert_eq!(config.logging.filter, "info,solana_orderbook=debug");
        assert_eq!(config.quoting.drivers[0].name, "baseline");
        assert_eq!(
            config.quoting.drivers[0].url.as_str(),
            "http://localhost:8000/"
        );
        assert_eq!(config.quoting.autopilot.as_str(), "http://localhost:12088/");
        assert_eq!(config.quoting.timeout, Duration::from_secs(5));
        assert_eq!(config.quoting.min_validity, Duration::from_secs(60));
        assert_eq!(config.quoting.max_validity, Duration::from_secs(31_536_000));
        assert_eq!(config.quoting.quote_expiry, Duration::from_secs(60));
        assert_eq!(config.quoting.fast_results_required.get(), 2);
        assert_eq!(config.app_data_size_limit, 8192);
        assert!(config.banned_users.addresses.is_empty());
        assert!(config.banned_users.hermod.is_none());
        assert!(config.on_chain_quotes.is_none());
    }

    #[test]
    fn banned_users_addresses_are_base58() {
        let config: banned_users::Config<Pubkey> =
            toml::from_str(r#"addresses = ["9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB"]"#)
                .unwrap();
        assert_eq!(
            config.addresses,
            [Pubkey::from_str_const(
                "9VXC6LH9eXMBpXLQnxMYAGkjs59Zon2ACciJwQ6iMzNB"
            )]
        );
    }

    #[test]
    fn on_chain_quotes_poll_twice_a_second_by_default() {
        let section: OnChainQuotes = toml::from_str("").unwrap();
        assert_eq!(section.poll_interval, Duration::from_millis(500));
        let section: OnChainQuotes = toml::from_str(r#"poll-interval = "2s""#).unwrap();
        assert_eq!(section.poll_interval, Duration::from_secs(2));
    }

    #[test]
    fn on_chain_quotes_reject_a_zero_poll_interval() {
        assert!(toml::from_str::<OnChainQuotes>(r#"poll-interval = "0s""#).is_err());
    }

    #[test]
    fn debug_redacts_the_holders_endpoint() {
        let config: QuoteVerification = toml::from_str(
            r#"
            bundle-endpoint = "https://bundles.example.com"
            holders-endpoint = "https://solana-mainnet.g.alchemy.com/v2/secret"
            "#,
        )
        .unwrap();
        assert!(!format!("{config:?}").contains("secret"));
    }

    /// Routes resolve relative to the driver and autopilot URLs, so a base
    /// URL with a path keeps it instead of having its last segment replaced.
    #[test]
    fn urls_get_a_trailing_slash() {
        #[derive(Debug, Deserialize)]
        struct Wrapper {
            quoting: Quoting,
        }
        let wrapper: Wrapper = toml::de::from_str(
            r#"
            [quoting]
            drivers = [{ name = "rizzolver", url = "http://driver/reqn" }]
            autopilot = "http://autopilot/base"
            "#,
        )
        .unwrap();
        let driver = &wrapper.quoting.drivers[0];
        assert_eq!(driver.name, "rizzolver");
        assert_eq!(driver.url.as_str(), "http://driver/reqn/");
        assert_eq!(
            driver.url.join("quote").unwrap().as_str(),
            "http://driver/reqn/quote"
        );
        assert_eq!(wrapper.quoting.autopilot.as_str(), "http://autopilot/base/");
    }

    #[test]
    fn names_bare_driver_urls_by_their_last_path_segment() {
        let quoting: Quoting = toml::de::from_str(
            r#"
            drivers = [
                "http://driver.svc/jupiter-quote-native",
                "http://quoter.example:15090/SolverName/",
                "http://quoter.example:15090",
            ]
            autopilot = "http://autopilot"
            "#,
        )
        .unwrap();
        let names: Vec<_> = quoting
            .drivers
            .iter()
            .map(|driver| driver.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["jupiter-quote-native", "SolverName", "quoter.example"]
        );
    }
}
