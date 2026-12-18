use {
    serde::{Deserialize, Serialize},
    std::path::PathBuf,
};

/// Where an override is published.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Source {
    /// An object in an S3 bucket, read with the credentials of the
    /// environment.
    S3 { bucket: String, key: String },
    /// A file on disk.
    File(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, Serialize)]
    struct Config {
        source: Source,
    }

    #[test]
    fn deserializes_an_s3_source() {
        let toml = r#"source = { s3 = { bucket = "some-bucket", key = "overrides/prod.toml" } }"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(
            config.source,
            Source::S3 {
                bucket: "some-bucket".to_string(),
                key: "overrides/prod.toml".to_string(),
            }
        );
        let serialized = toml::to_string(&config).unwrap();
        assert_eq!(
            toml::from_str::<Config>(&serialized).unwrap().source,
            config.source
        );
    }

    #[test]
    fn deserializes_a_file_source() {
        let config: Config = toml::from_str(r#"source = { file = "/etc/override.toml" }"#).unwrap();
        assert_eq!(config.source, Source::File("/etc/override.toml".into()));
    }

    #[test]
    fn rejects_unknown_sources_and_keys() {
        for toml in [
            r#"source = { http = "http://example.com" }"#,
            r#"source = { s3 = { bucket = "some-bucket", key = "a", region = "b" } }"#,
            r#"source = { s3 = { bucket = "some-bucket" } }"#,
        ] {
            assert!(toml::from_str::<Config>(toml).is_err(), "{toml}");
        }
    }
}
