//! Configuration of the BFF client and of its cache.

use {
    crate::client::{FIRST_REFRESH_JITTER, MAX_VALUE_AGE},
    serde::{Deserialize, Deserializer, Serialize, de::Error},
    std::{num::NonZeroUsize, time::Duration},
    url::Url,
};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Config {
    /// Base URL of the BFF. Use the address of its service in the cluster:
    /// the public address limits the request rate of a client.
    pub url: Url,

    /// Maximum number of requests to the BFF that run at one time, for the
    /// queries and the refresh together. A request above the limit waits for
    /// its turn.
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: NonZeroUsize,

    /// Maximum time for one request to the BFF, from the wait for its turn
    /// to the end of the response. It is not zero.
    #[serde(
        serialize_with = "humantime_serde::serialize",
        deserialize_with = "deserialize_non_zero_duration",
        default = "default_request_timeout"
    )]
    pub request_timeout: Duration,

    #[serde(default)]
    pub cache: CacheConfig,
}

/// The cache of the slippage tolerances of token pairs.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct CacheConfig {
    /// Maximum number of token pairs in the cache. A new pair in a full
    /// cache replaces the pair with the oldest lookup.
    #[serde(default = "default_max_size")]
    pub max_size: NonZeroUsize,

    /// How often the value of a cached pair is fetched again. The first time
    /// is up to 20% earlier or later, at a random time. It is not zero. A value
    /// that is one hour old is not used, so the interval plus 20% is below one
    /// hour.
    ///
    /// After a failed fetch the next one is sooner: after 30 s, then two times
    /// longer for each failed fetch in a row, up to this interval.
    #[serde(
        serialize_with = "humantime_serde::serialize",
        deserialize_with = "deserialize_refresh_interval",
        default = "default_refresh_interval"
    )]
    pub refresh_interval: Duration,

    /// A pair that no query asked for in this time leaves the cache. A
    /// refresh is not a query. Keep it above the refresh interval, or a pair
    /// leaves before its first refresh. It is not zero.
    #[serde(
        serialize_with = "humantime_serde::serialize",
        deserialize_with = "deserialize_non_zero_duration",
        default = "default_max_idle"
    )]
    pub max_idle: Duration,
}

/// Reads a duration in the humantime format, e.g. `15m`, that is not zero.
fn deserialize_non_zero_duration<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Duration, D::Error> {
    let duration: Duration = humantime_serde::deserialize(deserializer)?;
    if duration.is_zero() {
        return Err(D::Error::custom("the duration must not be zero"));
    }
    Ok(duration)
}

/// Reads a refresh interval in the humantime format. It is not zero, and the
/// first refresh, which is up to 20% late, comes before the value is too old.
fn deserialize_refresh_interval<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Duration, D::Error> {
    let interval = deserialize_non_zero_duration(deserializer)?;
    if interval >= MAX_VALUE_AGE.div_f64(1. + FIRST_REFRESH_JITTER) {
        return Err(D::Error::custom(
            "the refresh interval plus 20% must be below one hour",
        ));
    }
    Ok(interval)
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            max_size: default_max_size(),
            refresh_interval: default_refresh_interval(),
            max_idle: default_max_idle(),
        }
    }
}

fn default_max_concurrent_requests() -> NonZeroUsize {
    NonZeroUsize::new(10).unwrap()
}

fn default_request_timeout() -> Duration {
    Duration::from_secs(1)
}

fn default_max_size() -> NonZeroUsize {
    NonZeroUsize::new(5000).unwrap()
}

fn default_refresh_interval() -> Duration {
    Duration::from_mins(15)
}

fn default_max_idle() -> Duration {
    Duration::from_hours(6)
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
                max_concurrent_requests: NonZeroUsize::new(10).unwrap(),
                request_timeout: Duration::from_secs(1),
                cache: CacheConfig {
                    max_size: NonZeroUsize::new(5000).unwrap(),
                    refresh_interval: Duration::from_mins(15),
                    max_idle: Duration::from_hours(6),
                },
            }
        );

        // The serialized config reads back as the same config.
        let serialized = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&serialized).unwrap(), config);
    }

    #[test]
    fn refuses_a_refresh_interval_that_makes_a_value_too_old_before_its_refresh() {
        let config = |interval: &str| {
            let config = format!("url = 'http://bff'\n[cache]\nrefresh-interval = '{interval}'");
            toml::from_str::<Config>(&config)
        };
        // 49 min plus 20% is 58 min 48 s, and 50 min plus 20% is 60 min.
        assert!(config("49m").is_ok());
        let error = config("50m").unwrap_err().to_string();
        assert!(
            error.contains("the refresh interval plus 20% must be below one hour"),
            "{error}"
        );
    }

    #[test]
    fn refuses_a_zero_duration() {
        let error = |config: &str| toml::from_str::<Config>(config).unwrap_err().to_string();
        for zero_duration in [
            "url = 'http://bff'\nrequest-timeout = '0s'",
            "url = 'http://bff'\n[cache]\nrefresh-interval = '0s'",
            "url = 'http://bff'\n[cache]\nmax-idle = '0s'",
        ] {
            let error = error(zero_duration);
            assert!(error.contains("the duration must not be zero"), "{error}");
        }
    }
}
