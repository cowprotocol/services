//! Changing parts of the configuration while a service runs.
//!
//! A service starts with its static configuration, a TOML file. An *override*
//! is a second TOML document that sets some of the same keys and is published
//! by an automated process. [`merge`] applies it to the static configuration.
//!
//! The static configuration decides how far an override reaches: it lists the
//! settings an override may change ([`AllowList`]). An override that sets
//! anything else is rejected as a whole.
//!
//! [`DynamicConfig`] says where a service reads its override and how often. The
//! crate `dynamic-config` does the reading.

mod merge;
mod path;
mod source;

pub use {
    merge::{Merged, merge},
    path::{AllowList, Path, Pattern},
    source::Source,
};
use {
    serde::{Deserialize, Serialize},
    std::time::Duration,
};

const fn default_poll_interval() -> Duration {
    Duration::from_mins(1)
}

/// How the configuration is changed while the service runs.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct DynamicConfig {
    /// Names the override in logs and metrics, for example
    /// `quoter-suspensions`.
    pub name: String,

    /// Where the override is published.
    pub source: Source,

    /// How often the override is read.
    #[serde(with = "humantime_serde", default = "default_poll_interval")]
    pub poll_interval: Duration,

    /// The settings the override may change, for example
    /// `order-quoting.price-estimation-drivers.*.suspended`. `*` stands for any
    /// one key or entry name. Without a pattern every override that sets
    /// something is rejected.
    #[serde(default)]
    pub allowed_paths: AllowList,
}

/// Why an override is not applied.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Error {
    #[error("`{0}` is not a setting an override may change")]
    NotAllowed(Path),
    #[error(
        "`{0}` is a table or a list of named tables in only one of the static configuration and \
         the override"
    )]
    Mismatch(Path),
    #[error("the static configuration has several entries named `{0}`")]
    Ambiguous(Path),
    #[error("the override has several entries named `{0}`")]
    Duplicate(Path),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_the_config() {
        let config: DynamicConfig = toml::from_str(
            r#"
            name = "some-override"
            source = { file = "override.toml" }
            "#,
        )
        .unwrap();
        assert_eq!(config.name, "some-override");
        assert_eq!(config.poll_interval, Duration::from_mins(1));
        assert_eq!(config.allowed_paths, AllowList::default());

        let config: DynamicConfig = toml::from_str(
            r#"
            name = "some-override"
            source = { s3 = { bucket = "some-bucket", key = "overrides/prod.toml" } }
            poll-interval = "30s"
            allowed-paths = ["order-quoting.price-estimation-drivers.*.suspended"]
            "#,
        )
        .unwrap();
        assert_eq!(config.poll_interval, Duration::from_secs(30));
        assert_eq!(
            config.allowed_paths,
            AllowList::from(["order-quoting.price-estimation-drivers.*.suspended"])
        );
    }
}
