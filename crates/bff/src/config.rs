//! Configuration of the BFF client and of its cache.

use {
    serde::{Deserialize, Serialize},
    std::{num::NonZeroUsize, time::Duration},
    url::Url,
};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    /// Base URL of the BFF. Use the address of its service in the cluster:
    /// the public address limits the request rate of a client.
    pub url: Url,

    /// Maximum time for one request to the BFF, from the connection to the
    /// end of the response. It is not zero.
    #[serde(with = "non_zero_duration", default = "default_request_timeout")]
    pub request_timeout: Duration,

    #[serde(default)]
    pub cache: CacheConfig,
}

/// The cache of the slippage tolerances of token pairs.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CacheConfig {
    /// Maximum number of token pairs in the cache. A full cache drops the
    /// pair whose last lookup is the oldest.
    #[serde(default = "default_max_size")]
    pub max_size: NonZeroUsize,

    /// How often the value of every cached pair is fetched again. It is not
    /// zero.
    #[serde(with = "non_zero_duration", default = "default_refresh_interval")]
    pub refresh_interval: Duration,

    /// Maximum number of cached pairs that a refresh fetches at one time.
    #[serde(default = "default_max_concurrent_refreshes")]
    pub max_concurrent_refreshes: NonZeroUsize,
}

/// A duration in the humantime format, e.g. `15m`, that is not zero.
mod non_zero_duration {
    pub use humantime_serde::serialize;
    use {
        serde::{Deserializer, de::Error},
        std::time::Duration,
    };

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let duration: Duration = humantime_serde::deserialize(deserializer)?;
        if duration.is_zero() {
            return Err(D::Error::custom("the duration must not be zero"));
        }
        Ok(duration)
    }
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_size: default_max_size(),
            refresh_interval: default_refresh_interval(),
            max_concurrent_refreshes: default_max_concurrent_refreshes(),
        }
    }
}

fn default_request_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_max_size() -> NonZeroUsize {
    NonZeroUsize::new(2000).unwrap()
}

fn default_refresh_interval() -> Duration {
    Duration::from_mins(15)
}

fn default_max_concurrent_refreshes() -> NonZeroUsize {
    NonZeroUsize::new(10).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_url_is_required() {
        let config: Config = toml::from_str(r#"url = "http://bff""#).unwrap();
        assert_eq!(
            config,
            Config {
                url: "http://bff".parse().unwrap(),
                request_timeout: Duration::from_secs(10),
                cache: CacheConfig {
                    max_size: NonZeroUsize::new(2000).unwrap(),
                    refresh_interval: Duration::from_mins(15),
                    max_concurrent_refreshes: NonZeroUsize::new(10).unwrap(),
                },
            }
        );
    }

    #[test]
    fn reads_every_key() {
        let config: Config = toml::from_str(
            r#"
url = "http://bff:3010"
request-timeout = "2s"

[cache]
max-size = 500
refresh-interval = "5m"
max-concurrent-refreshes = 4
"#,
        )
        .unwrap();
        assert_eq!(
            config,
            Config {
                url: "http://bff:3010".parse().unwrap(),
                request_timeout: Duration::from_secs(2),
                cache: CacheConfig {
                    max_size: NonZeroUsize::new(500).unwrap(),
                    refresh_interval: Duration::from_mins(5),
                    max_concurrent_refreshes: NonZeroUsize::new(4).unwrap(),
                },
            }
        );
    }

    #[test]
    fn refuses_a_zero_duration_and_a_zero_limit() {
        let error = |config: &str| toml::from_str::<Config>(config).unwrap_err().to_string();
        for zero_duration in [
            "url = 'http://bff'\nrequest-timeout = '0s'",
            "url = 'http://bff'\n[cache]\nrefresh-interval = '0s'",
        ] {
            let error = error(zero_duration);
            assert!(error.contains("the duration must not be zero"), "{error}");
        }
        error("url = 'http://bff'\n[cache]\nmax-size = 0");
        error("url = 'http://bff'\n[cache]\nmax-concurrent-refreshes = 0");
    }

    #[test]
    fn serialized_config_reads_back() {
        let config: Config = toml::from_str(r#"url = "http://bff""#).unwrap();
        let serialized = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&serialized).unwrap(), config);
    }
}
