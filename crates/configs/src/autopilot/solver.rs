use {
    alloy_primitives::Address,
    core::fmt,
    serde::{Deserialize, Deserializer, Serialize},
    std::fmt::{Display, Formatter},
    url::Url,
};

/// External solver driver configuration
#[derive(Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Solver {
    /// Human-readable solver name (used in logs and metrics).
    pub name: String,
    /// Base URL of the solver's driver API.
    pub url: Url,
    /// Account used to submit settlement transactions on-chain.
    #[serde(flatten)]
    pub submission_account: Account,
    /// Whether the driver understands incremental auctions: `/solve` request
    /// bodies that only contain the difference to the previously sent
    /// auction, with a full auction sent every
    /// `auction-delta-checkpoint-interval`.
    #[serde(default)]
    pub supports_auction_deltas: bool,
    /// Whether the driver accepts compressed `/solve` request bodies
    /// (currently brotli, `content-encoding: br`). Drivers that don't opt in
    /// receive plain JSON.
    #[serde(default)]
    pub supports_compression: bool,
}

impl Solver {
    pub fn new(name: String, url: Url, account: Account) -> Self {
        Self {
            name,
            url,
            submission_account: account,
            supports_auction_deltas: false,
            supports_compression: false,
        }
    }
}

/// Prints only the host of `url`, because the rest of the URL can hold
/// credentials.
impl fmt::Debug for Solver {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("Solver")
            .field("name", &self.name)
            .field("url", &self.url.host_str().unwrap_or_default())
            .field("submission_account", &self.submission_account)
            .field("supports_auction_deltas", &self.supports_auction_deltas)
            .field("supports_compression", &self.supports_compression)
            .finish()
    }
}

impl Display for Solver {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let host = self.url.host_str().unwrap_or_default();
        write!(f, "{}({host})", self.name)
    }
}

/// How the solver's on-chain submission key is specified.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Account {
    /// AWS KMS is used to retrieve the solver public key.
    #[serde(deserialize_with = "deserialize_arn")]
    Kms(Arn),
    /// Solver public key specified directly.
    Address(Address),
}

/// Wrapper type for AWS KMS ARN identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct Arn(pub String);

fn deserialize_arn<'de, D>(deserializer: D) -> Result<Arn, D::Error>
where
    D: Deserializer<'de>,
{
    let raw_arn = String::deserialize(deserializer)?;
    if raw_arn.starts_with("arn:aws:kms:") {
        Ok(Arn(raw_arn))
    } else {
        Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Str(raw_arn.as_str()),
            &"expected value starting with \"arn:aws:kms\"",
        ))
    }
}

#[cfg(any(test, feature = "test-util"))]
impl Solver {
    pub fn test(name: &str, address: Address) -> Self {
        Self {
            name: name.to_string(),
            url: format!("http://localhost:11088/{name}").parse().unwrap(),
            submission_account: Account::Address(address),
            supports_auction_deltas: false,
            supports_compression: false,
        }
    }
}

#[cfg(test)]
mod test {
    use {super::*, alloy_primitives::address};

    #[test]
    fn urls_print_only_the_host() {
        use crate::{native_price_estimators::NativePriceEstimator, order_quoting};

        let url: Url = "https://user:SECRET@node.example/v2/SECRET?k=SECRET"
            .parse()
            .unwrap();
        let solver = Solver::new("s".into(), url.clone(), Account::Address(Address::ZERO));
        let quoting = order_quoting::ExternalSolver {
            name: "s".into(),
            url: url.clone(),
        };
        let native = NativePriceEstimator::driver("s".into(), url);
        let NativePriceEstimator::Driver(native_solver) = &native else {
            unreachable!()
        };

        for printed in [
            format!("{solver:?}"),
            format!("{solver}"),
            format!("{quoting:?}"),
            format!("{native_solver:?}"),
            format!("{native}"),
        ] {
            assert!(printed.contains("node.example"), "{printed}");
            assert!(!printed.contains("SECRET"), "{printed}");
        }
    }

    #[test]
    fn parse_driver_submission_account_address() {
        let toml = r#"
        name = "name1"
        url = "http://localhost:8080"
        address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
        "#;
        let driver = toml::from_str::<Solver>(toml).unwrap();

        let expected = Solver::new(
            "name1".into(),
            Url::parse("http://localhost:8080").unwrap(),
            Account::Address(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2")),
        );
        assert_eq!(driver, expected);
    }

    #[test]
    fn parse_driver_submission_account_arn() {
        let toml = r#"
        name = "name1"
        url = "http://localhost:8080"
        kms = "arn:aws:kms:supersecretstuff"
        "#;
        let driver = toml::from_str::<Solver>(toml).unwrap();

        let expected = Solver::new(
            "name1".into(),
            Url::parse("http://localhost:8080").unwrap(),
            Account::Kms(Arn("arn:aws:kms:supersecretstuff".into())),
        );
        assert_eq!(driver, expected);
    }

    #[test]
    fn auction_deltas_are_opt_in() {
        let toml = r#"
        name = "name1"
        url = "http://localhost:8080"
        address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
        "#;
        let driver = toml::from_str::<Solver>(toml).unwrap();
        assert!(!driver.supports_auction_deltas);

        let toml = format!("{toml}\nsupports-auction-deltas = true");
        let driver = toml::from_str::<Solver>(&toml).unwrap();
        assert!(driver.supports_auction_deltas);
    }

    #[test]
    fn compression_is_opt_in() {
        let toml = r#"
        name = "name1"
        url = "http://localhost:8080"
        address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
        "#;
        let driver = toml::from_str::<Solver>(toml).unwrap();
        assert!(!driver.supports_compression);

        let toml = format!("{toml}\nsupports-compression = true");
        let driver = toml::from_str::<Solver>(&toml).unwrap();
        assert!(driver.supports_compression);
    }

    #[test]
    fn deserialize_valid_arn() {
        let toml = r#"kms = "arn:aws:kms:us-east-1:123456789012:key/12345678-1234-1234-1234-123456789012""#;
        let account = toml::from_str::<Account>(toml).unwrap();

        let expected = Account::Kms(Arn("arn:aws:kms:us-east-1:123456789012:key/\
                                         12345678-1234-1234-1234-123456789012"
            .into()));
        assert_eq!(account, expected);
    }

    #[test]
    fn deserialize_invalid_arn_wrong_prefix() {
        let toml = r#"kms = "arn:aws:s3:us-east-1:123456789012:bucket/mybucket""#;
        let result = toml::from_str::<Account>(toml);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("expected value starting with \"arn:aws:kms\""),
            "Error message: {}",
            err
        );
    }

    #[test]
    fn deserialize_invalid_arn_not_arn() {
        let toml = r#"kms = "not-an-arn""#;
        let result = toml::from_str::<Account>(toml);

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("expected value starting with \"arn:aws:kms\""),
            "Error message: {}",
            err
        );
    }

    #[test]
    fn parse_multiple_solvers() {
        let toml = r#"
        [[drivers]]
        name = "solver1"
        url = "http://localhost:8080"
        address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"

        [[drivers]]
        name = "solver2"
        url = "http://localhost:8081"
        kms = "arn:aws:kms:us-east-1:123456789012:key/12345678-1234-1234-1234-123456789012"
        "#;

        #[derive(Deserialize)]
        struct Config {
            drivers: Vec<Solver>,
        }

        let config = toml::from_str::<Config>(toml).unwrap();

        assert_eq!(config.drivers.len(), 2);

        let expected_solver1 = Solver::new(
            "solver1".into(),
            Url::parse("http://localhost:8080").unwrap(),
            Account::Address(address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2")),
        );

        let expected_solver2 = Solver::new(
            "solver2".into(),
            Url::parse("http://localhost:8081").unwrap(),
            Account::Kms(Arn("arn:aws:kms:us-east-1:123456789012:key/\
                              12345678-1234-1234-1234-123456789012"
                .into())),
        );

        assert_eq!(config.drivers[0], expected_solver1);
        assert_eq!(config.drivers[1], expected_solver2);
    }
}
