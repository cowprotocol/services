use {
    crate::rate_limit::Strategy,
    alloy_primitives::{Address, U256, map::HashSet},
    bigdecimal::BigDecimal,
    serde::Deserialize,
    serde_ext::Env,
    std::{num::NonZeroU32, str::FromStr, time::Duration},
    url::Url,
};

/// Controls which level of quote verification gets applied.
#[derive(Copy, Clone, Debug, Default, serde::Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case")]
pub enum QuoteVerificationMode {
    /// Quotes do not get verified.
    #[default]
    Unverified,
    /// Quotes get verified whenever possible and verified
    /// quotes are preferred over unverified ones.
    Prefer,
}

const fn default_quote_timeout() -> Duration {
    Duration::from_secs(5)
}

const fn default_max_quote_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_quote_inaccuracy_limit() -> BigDecimal {
    BigDecimal::from(1)
}

const fn default_max_gas_per_tx() -> u64 {
    16777215
}

#[derive(Deserialize, Debug)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct PriceEstimation {
    /// Configures the back off strategy for price estimators when requests take
    /// too long. Requests issued while back off is active get dropped
    /// entirely.
    pub price_estimation_rate_limiter: Option<Strategy>,

    /// The amount in native token atoms to use for price estimation. Should be
    /// reasonably large so that small pools do not influence the prices. If
    /// not set, a reasonable default is used based on network id.
    pub amount_to_estimate_prices_with: Option<U256>,

    /// How inaccurate a quote must be before it gets discarded, provided as a
    /// factor. E.g. a value of `0.01` means at most 1 percent of the sell or
    /// buy tokens can be paid out of the settlement contract buffers.
    #[serde(default = "default_quote_inaccuracy_limit")]
    pub quote_inaccuracy_limit: BigDecimal,

    /// How strict quote verification should be.
    #[serde(default)]
    pub quote_verification: QuoteVerificationMode,

    /// Default timeout for quote requests.
    #[serde(with = "humantime_serde", default = "default_quote_timeout")]
    pub quote_timeout: Duration,

    /// Maximum timeout a user may request for a quote. User-provided timeouts
    /// are clamped to `[0, max_quote_timeout]`.
    #[serde(with = "humantime_serde", default = "default_max_quote_timeout")]
    pub max_quote_timeout: Duration,

    #[serde(default)]
    pub balance_overrides: BalanceOverridesConfig,

    /// Tokens for which quote verification should not be attempted. This is an
    /// escape hatch when there is a very bad but verifiable liquidity source
    /// that would win against a very good but unverifiable liquidity source
    /// (e.g. private liquidity that exists but can't be verified).
    #[serde(default)]
    pub tokens_without_verification: HashSet<Address>,

    /// How much gas a single tx may consume at most. Any quote using more than
    /// this will fail during the verification.
    /// Defaults to the maximum transaction gas limit Ethereum introduced in the
    /// Fusaka hardfork.
    #[serde(default = "default_max_gas_per_tx")]
    pub max_gas_per_tx: u64,

    /// Minimum gas amount for unverified quotes. When an unverified quote
    /// reports less gas than this, the floor is used instead. Verified quotes
    /// are unaffected. Defaults to 0 (disabled).
    ///
    /// Some tokens (e.g. Ondo RWA tokens) have high transfer costs that
    /// solvers underestimate in unverified quotes, leading to fees that don't
    /// cover execution gas and causing small orders to expire unfilled.
    #[serde(default)]
    pub min_gas_amount_for_unverified_quotes: u32,

    /// Maximum gas amount for unverified quotes. When an unverified quote
    /// reports more gas than this, the ceiling is used instead. Verified
    /// quotes are unaffected. Defaults to u32::MAX (disabled).
    ///
    /// This is a hack to alleviate tsolver issues where they report extremely
    /// high gas for RWA tokens.
    #[serde(default = "default_max_gas_amount_for_unverified_quotes")]
    pub max_gas_amount_for_unverified_quotes: u32,

    /// Tenderly configuration (URL, project & API key).
    #[serde(default)]
    pub tenderly: Option<crate::simulator::TenderlyConfig>,

    /// Optional background websocket stream of eth_call-style state override
    /// sets, applied during quote/trade verification simulation. Same wire
    /// format and semantics as the driver's
    /// `[simulator.state-override-stream]`. When absent, no stream task is
    /// spawned and behavior is unchanged.
    #[serde(default)]
    pub state_override_stream: Option<crate::simulator::StateOverrideStream>,

    /// With a `state_override_stream` only 1 in this many quote requests gets
    /// the commands to replay its failed simulations logged, for all solvers
    /// that failed. The streamed overrides make those logs very large. Without
    /// a stream every failed simulation gets logged.
    #[serde(default = "default_quote_replay_log_interval")]
    pub quote_replay_log_interval: NonZeroU32,

    /// The CoinGecko native price configuration.
    pub coin_gecko: Option<CoinGeckoConfig>,

    /// 1-inch API connection settings (URL & key).
    pub one_inch: Option<OneInchApi>,
}

impl Default for PriceEstimation {
    fn default() -> Self {
        Self {
            tenderly: Default::default(),
            state_override_stream: Default::default(),
            quote_replay_log_interval: default_quote_replay_log_interval(),
            price_estimation_rate_limiter: None,
            amount_to_estimate_prices_with: None,
            one_inch: Default::default(),
            coin_gecko: Default::default(),
            quote_inaccuracy_limit: default_quote_inaccuracy_limit(),
            quote_verification: Default::default(),
            quote_timeout: default_quote_timeout(),
            max_quote_timeout: default_max_quote_timeout(),
            balance_overrides: Default::default(),
            tokens_without_verification: Default::default(),
            max_gas_per_tx: default_max_gas_per_tx(),
            min_gas_amount_for_unverified_quotes: 0,
            max_gas_amount_for_unverified_quotes: u32::MAX,
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl crate::test_util::TestDefault for PriceEstimation {
    fn test_default() -> Self {
        Self {
            amount_to_estimate_prices_with: Some(alloy_primitives::U256::from(
                1_000_000_000_000_000_000u64,
            )),
            quote_timeout: Duration::from_secs(10),
            quote_verification: QuoteVerificationMode::Prefer,
            ..Default::default()
        }
    }
}

const fn default_quote_replay_log_interval() -> NonZeroU32 {
    NonZeroU32::new(10).unwrap()
}

fn default_coin_gecko_url() -> Url {
    Url::from_str("https://api.coingecko.com/api/v3/simple/token_price")
        .expect("url should be valid")
}

const fn default_coin_gecko_max_price_age() -> Duration {
    Duration::from_hours(1)
}

#[derive(Debug, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CoinGeckoConfig {
    /// The API key for the CoinGecko API.
    #[serde(default)]
    pub api_key: Env<String, true>,

    /// The base URL for the CoinGecko API.
    #[serde(default = "default_coin_gecko_url")]
    pub url: Url,

    /// Age past which a price is stale and its token counts as unpriced by
    /// CoinGecko, which keeps answering with the last price of a token whose
    /// market data stopped updating.
    #[serde(with = "humantime_serde", default = "default_coin_gecko_max_price_age")]
    pub max_price_age: Duration,

    pub buffered: Option<CoinGeckoBufferedConfig>,
}

#[cfg(any(test, feature = "test-util"))]
impl crate::test_util::TestDefault for CoinGeckoConfig {
    fn test_default() -> Self {
        Self {
            api_key: Env("test-api-key".to_string()),
            url: default_coin_gecko_url(),
            max_price_age: default_coin_gecko_max_price_age(),
            buffered: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CoinGeckoBufferedConfig {
    /// An additional minimum delay to wait for collecting CoinGecko requests.
    ///
    /// The delay to start counting after receiving the first request.
    #[serde(with = "humantime_serde")]
    pub debouncing_time: Duration,

    /// Maximum capacity of the broadcast channel to store the CoinGecko native
    /// prices results
    pub broadcast_channel_capacity: usize,
}

const fn default_probing_depth() -> u8 {
    60
}

const fn default_cache_size() -> u64 {
    1000
}

fn default_detection_timeout() -> Duration {
    Duration::from_secs(1)
}

#[derive(Debug, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BalanceOverridesConfig {
    /// Controls how many storage slots get probed per storage entry point
    /// for automatically detecting how to override the balances of a token.
    #[serde(default = "default_probing_depth")]
    pub probing_depth: u8,

    /// Controls for how many tokens we store the result of the automatic
    /// balance override detection before evicting less used entries.
    #[serde(default = "default_cache_size")]
    pub cache_size: u64,

    /// Maximum time to wait for each balance override strategy verification
    /// before giving up. Some tokens (e.g. reflection tokens) can cause the
    /// node to loop during verification, so this prevents stalling the quote
    /// pipeline.
    #[serde(default = "default_detection_timeout", with = "humantime_serde")]
    pub detection_timeout: Duration,
}

impl Default for BalanceOverridesConfig {
    fn default() -> Self {
        Self {
            probing_depth: default_probing_depth(),
            cache_size: default_cache_size(),
            detection_timeout: default_detection_timeout(),
        }
    }
}

fn default_one_inch_url() -> Url {
    Url::from_str("https://api.1inch.dev/").expect("url should be valid")
}

fn default_max_gas_amount_for_unverified_quotes() -> u32 {
    u32::MAX
}

#[derive(Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case")]
pub struct OneInchApi {
    /// The base URL for the 1Inch API.
    #[serde(default = "default_one_inch_url")]
    pub url: Url,

    /// The API key for the 1Inch API.
    #[serde(default)]
    pub api_key: String,
}

impl std::fmt::Debug for OneInchApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneInchApi")
            .field("url", &self.url)
            .field("api_key", &"<REDACTED>")
            .finish()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl crate::test_util::TestDefault for OneInchApi {
    fn test_default() -> Self {
        Self {
            url: default_one_inch_url(),
            api_key: "test-api-key".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::test_util::TestDefault};

    #[test]
    fn deserialize_defaults() {
        let toml = "";
        let config: PriceEstimation = toml::from_str(toml).unwrap();
        assert!(config.tenderly.is_none());
        assert!(config.price_estimation_rate_limiter.is_none());
        assert!(config.amount_to_estimate_prices_with.is_none());
        assert!(config.one_inch.is_none());
        assert!(config.coin_gecko.is_none());
        assert_eq!(config.quote_inaccuracy_limit, BigDecimal::from(1));
        assert!(matches!(
            config.quote_verification,
            QuoteVerificationMode::Unverified
        ));
        assert_eq!(config.quote_timeout, Duration::from_secs(5));
        assert_eq!(config.balance_overrides.probing_depth, 60);
        assert_eq!(config.balance_overrides.cache_size, 1000);
        assert!(config.tokens_without_verification.is_empty());
        assert_eq!(config.min_gas_amount_for_unverified_quotes, 0);
        assert_eq!(config.max_gas_amount_for_unverified_quotes, u32::MAX);
        assert_eq!(config.quote_replay_log_interval.get(), 10);
    }

    #[test]
    fn deserialize_quote_replay_log_interval() {
        let config: PriceEstimation = toml::from_str("quote-replay-log-interval = 1").unwrap();
        assert_eq!(config.quote_replay_log_interval.get(), 1);
        assert!(toml::from_str::<PriceEstimation>("quote-replay-log-interval = 0").is_err());
    }

    #[test]
    fn deserialize_full() {
        let toml = r#"
        quote-inaccuracy-limit = "0.01"
        quote-verification = "prefer"
        quote-timeout = "10s"
        max-quote-timeout = "20s"
        tokens-without-verification = ["0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"]
        amount-to-estimate-prices-with = "1000000000000000000"
        min-gas-amount-for-unverified-quotes = 400000
        max-gas-amount-for-unverified-quotes = 800000

        [price-estimation-rate-limiter]
        back-off-growth-factor = 2.0
        min-back-off = "1s"
        max-back-off = "30s"

        [tenderly]
        user = "my-user"
        project = "my-project"
        api-key = "my-tenderly-key"

        [one-inch]
        api-key = "my-1inch-key"
        url = "https://custom.1inch.dev/"

        [coin-gecko]
        api-key = "my-cg-key"
        url = "https://pro-api.coingecko.com/api/v3/simple/token_price"
        max-price-age = "30m"

        [coin-gecko.buffered]
        debouncing-time = "500ms"
        broadcast-channel-capacity = 100

        [balance-overrides]
        probing-depth = 30
        cache-size = 500
        "#;
        let config: PriceEstimation = toml::from_str(toml).unwrap();

        let tenderly = config.tenderly.as_ref().unwrap();
        assert_eq!(tenderly.user, "my-user");
        assert_eq!(tenderly.project, "my-project");
        assert_eq!(*tenderly.api_key, "my-tenderly-key");
        assert!(config.price_estimation_rate_limiter.is_some());
        assert_eq!(
            config.amount_to_estimate_prices_with,
            Some(alloy_primitives::U256::from(1_000_000_000_000_000_000u64))
        );
        let one_inch = config.one_inch.as_ref().unwrap();
        assert_eq!(one_inch.api_key, "my-1inch-key");
        assert_eq!(one_inch.url.as_str(), "https://custom.1inch.dev/");
        let coin_gecko = config.coin_gecko.as_ref().unwrap();
        assert_eq!(*coin_gecko.api_key, "my-cg-key");
        assert_eq!(
            coin_gecko.url.as_str(),
            "https://pro-api.coingecko.com/api/v3/simple/token_price"
        );
        assert_eq!(coin_gecko.max_price_age, Duration::from_mins(30));
        let buffered = coin_gecko.buffered.as_ref().unwrap();
        assert_eq!(buffered.debouncing_time, Duration::from_millis(500));
        assert_eq!(buffered.broadcast_channel_capacity, 100);
        assert_eq!(config.quote_inaccuracy_limit.to_string(), "0.01");
        assert!(matches!(
            config.quote_verification,
            QuoteVerificationMode::Prefer
        ));
        assert_eq!(config.quote_timeout, Duration::from_secs(10));
        assert_eq!(config.max_quote_timeout, Duration::from_secs(20));
        assert_eq!(config.balance_overrides.probing_depth, 30);
        assert_eq!(config.balance_overrides.cache_size, 500);
        assert_eq!(config.tokens_without_verification.len(), 1);
        assert_eq!(config.min_gas_amount_for_unverified_quotes, 400_000);
        assert_eq!(config.max_gas_amount_for_unverified_quotes, 800_000);
    }

    #[test]
    fn roundtrip_serialization() {
        let config = PriceEstimation {
            quote_timeout: Duration::from_secs(10),
            quote_verification: QuoteVerificationMode::Prefer,
            ..Default::default()
        };
        let serialized = toml::to_string_pretty(&config).unwrap();
        let deserialized: PriceEstimation = toml::from_str(&serialized).unwrap();
        assert_eq!(config.quote_timeout, deserialized.quote_timeout);
        assert!(matches!(
            deserialized.quote_verification,
            QuoteVerificationMode::Prefer
        ));
    }

    #[test]
    fn debug_redacts_secrets() {
        let config = PriceEstimation {
            one_inch: Some(OneInchApi {
                api_key: "secret".to_string(),
                ..TestDefault::test_default()
            }),
            coin_gecko: Some(CoinGeckoConfig {
                api_key: Env("secret".to_string()),
                ..TestDefault::test_default()
            }),
            tenderly: Some(crate::simulator::TenderlyConfig {
                api_key: Env("secret".to_string()),
                ..TestDefault::test_default()
            }),
            ..Default::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("secret"));
        assert!(debug.contains("<REDACTED>"));
    }
}
