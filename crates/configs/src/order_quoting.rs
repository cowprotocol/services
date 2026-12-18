use {
    observe::redact::PartiallyRedactedUrl,
    serde::{Deserialize, Deserializer, de::Error},
    std::time::Duration,
};

const fn default_eip1271_onchain_quote_validity() -> Duration {
    Duration::from_mins(10)
}
const fn default_presign_onchain_quote_validity() -> Duration {
    Duration::from_mins(10)
}
const fn default_standard_offchain_quote_validity() -> Duration {
    Duration::from_mins(1)
}
const fn default_fast_path_quote_validity() -> Duration {
    Duration::from_secs(30)
}

/// Reference to an external solver used for price estimation during quoting.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case")]
pub struct ExternalSolver {
    pub name: String,
    pub url: PartiallyRedactedUrl,
}

/// An entry of `price-estimation-drivers`.
#[derive(Deserialize)]
struct ListedDriver {
    #[serde(flatten)]
    driver: ExternalSolver,
    #[serde(default)]
    suspended: bool,
}

/// Leaves out the drivers that are listed with `suspended = true`.
fn active_drivers<'de, D>(deserializer: D) -> Result<Vec<ExternalSolver>, D::Error>
where
    D: Deserializer<'de>,
{
    let listed = Vec::<ListedDriver>::deserialize(deserializer)?;
    // Without a driver nothing can be quoted. Rejecting the configuration lets
    // a service that reloads it keep the drivers it has.
    if !listed.is_empty() && listed.iter().all(|listed| listed.suspended) {
        return Err(D::Error::custom(
            "every price-estimation-driver is suspended",
        ));
    }
    Ok(listed
        .into_iter()
        .filter(|listed| !listed.suspended)
        .map(|listed| listed.driver)
        .collect())
}

/// Configuration for the order quoting / creation process.
#[derive(Debug, Deserialize)]
#[cfg_attr(any(test, feature = "test-util"), derive(serde::Serialize))]
#[serde(rename_all = "kebab-case")]
pub struct OrderQuoting {
    /// A list of external drivers used for price estimation. A driver that is
    /// listed with `suspended = true` is not part of it. A configuration that
    /// suspends every listed driver is rejected.
    #[serde(deserialize_with = "active_drivers")]
    pub price_estimation_drivers: Vec<ExternalSolver>,

    /// The time period an EIP1271-quote request is valid.
    #[serde(
        with = "humantime_serde",
        default = "default_eip1271_onchain_quote_validity"
    )]
    pub eip1271_onchain_quote_validity: Duration,

    /// The time period an PRESIGN-quote request is valid.
    #[serde(
        with = "humantime_serde",
        default = "default_presign_onchain_quote_validity"
    )]
    pub presign_onchain_quote_validity: Duration,

    /// The time period a regular offchain-quote request (ethsign/eip712) is
    /// valid.
    #[serde(
        with = "humantime_serde",
        default = "default_standard_offchain_quote_validity"
    )]
    pub standard_offchain_quote_validity: Duration,

    /// The time period a fast-path quote is valid. Kept short to
    /// limit the free option a quote grants between pricing and settlement.
    /// Otherwise people can get a quote solvers would be held accountable for,
    /// wait until the price moves in their favor, and finally place the order
    /// forcing the solver to execute at the advantageous price.
    #[serde(with = "humantime_serde", default = "default_fast_path_quote_validity")]
    pub fast_path_quote_validity: Duration,
}

#[cfg(any(test, feature = "test-util"))]
impl ExternalSolver {
    pub fn new(name: &str, url: &str) -> Self {
        Self {
            name: name.to_string(),
            url: url.parse().unwrap(),
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl OrderQuoting {
    pub fn test_with_drivers(drivers: Vec<ExternalSolver>) -> Self {
        Self {
            price_estimation_drivers: drivers,
            ..crate::test_util::TestDefault::test_default()
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl crate::test_util::TestDefault for OrderQuoting {
    fn test_default() -> Self {
        Self {
            price_estimation_drivers: vec![],
            eip1271_onchain_quote_validity: default_eip1271_onchain_quote_validity(),
            presign_onchain_quote_validity: default_presign_onchain_quote_validity(),
            standard_offchain_quote_validity: default_standard_offchain_quote_validity(),
            fast_path_quote_validity: default_fast_path_quote_validity(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_defaults() {
        let toml = r#"
        price-estimation-drivers = []
        "#;
        let config: OrderQuoting = toml::from_str(toml).unwrap();
        assert!(config.price_estimation_drivers.is_empty());
        assert_eq!(
            config.eip1271_onchain_quote_validity,
            Duration::from_mins(10)
        );
        assert_eq!(
            config.presign_onchain_quote_validity,
            Duration::from_mins(10)
        );
        assert_eq!(
            config.standard_offchain_quote_validity,
            Duration::from_mins(1)
        );
        assert_eq!(config.fast_path_quote_validity, Duration::from_secs(30));
    }

    #[test]
    fn deserialize_full() {
        let toml = r#"
        eip1271-onchain-quote-validity = "5m"
        presign-onchain-quote-validity = "20m"
        standard-offchain-quote-validity = "30s"
        fast-path-quote-validity = "3s"

        [[price-estimation-drivers]]
        name = "test-solver"
        url = "http://localhost:8080"
        "#;
        let config: OrderQuoting = toml::from_str(toml).unwrap();
        assert_eq!(config.price_estimation_drivers.len(), 1);
        assert_eq!(config.price_estimation_drivers[0].name, "test-solver");
        assert_eq!(
            config.price_estimation_drivers[0].url.as_str(),
            "http://localhost:8080/"
        );
        assert_eq!(
            config.eip1271_onchain_quote_validity,
            Duration::from_mins(5)
        );
        assert_eq!(
            config.presign_onchain_quote_validity,
            Duration::from_mins(20)
        );
        assert_eq!(
            config.standard_offchain_quote_validity,
            Duration::from_secs(30)
        );
        assert_eq!(config.fast_path_quote_validity, Duration::from_secs(3));
    }

    #[test]
    fn deserialize_multiple_drivers() {
        let toml = r#"
        [[price-estimation-drivers]]
        name = "solver-a"
        url = "http://solver-a:8080"

        [[price-estimation-drivers]]
        name = "solver-b"
        url = "http://solver-b:9090"
        "#;
        let config: OrderQuoting = toml::from_str(toml).unwrap();
        assert_eq!(config.price_estimation_drivers.len(), 2);
        assert_eq!(config.price_estimation_drivers[0].name, "solver-a");
        assert_eq!(config.price_estimation_drivers[1].name, "solver-b");
    }

    fn driver_names(toml: &str) -> Result<Vec<String>, toml::de::Error> {
        let config: OrderQuoting = toml::from_str(toml)?;
        Ok(config
            .price_estimation_drivers
            .into_iter()
            .map(|driver| driver.name)
            .collect())
    }

    #[test]
    fn leaves_out_suspended_drivers() {
        let toml = r#"
        [[price-estimation-drivers]]
        name = "solver-a"
        url = "http://solver-a:8080"
        suspended = true

        [[price-estimation-drivers]]
        name = "solver-b"
        url = "http://solver-b:9090"
        suspended = false

        [[price-estimation-drivers]]
        name = "solver-c"
        url = "http://solver-c:9090"
        "#;
        assert_eq!(driver_names(toml).unwrap(), ["solver-b", "solver-c"]);
    }

    #[test]
    fn not_every_driver_can_be_suspended() {
        let list = |suspended: usize, active: usize| {
            let driver = |name: usize, suspended: bool| {
                format!("{{ name = \"{name}\", url = \"http://{name}\", suspended = {suspended} }}")
            };
            let drivers: Vec<_> = (0..suspended)
                .map(|name| driver(name, true))
                .chain((suspended..suspended + active).map(|name| driver(name, false)))
                .collect();
            format!("price-estimation-drivers = [{}]", drivers.join(", "))
        };
        for (suspended, active) in [(0, 0), (0, 1), (1, 1), (2, 1), (5, 1)] {
            let names = driver_names(&list(suspended, active)).unwrap();
            assert_eq!(names.len(), active, "{suspended} of {}", suspended + active);
        }
        for suspended in [1, 3] {
            let err = driver_names(&list(suspended, 0)).unwrap_err();
            assert!(
                err.message()
                    .contains("every price-estimation-driver is suspended"),
                "{suspended}: {err}"
            );
        }
    }

    #[test]
    fn deserialize_missing_required_field() {
        let toml = "";
        let result = toml::from_str::<OrderQuoting>(toml);
        assert!(result.is_err());
    }

    #[test]
    fn roundtrip_serialization() {
        let config = OrderQuoting {
            price_estimation_drivers: vec![ExternalSolver {
                name: "test".to_string(),
                url: "http://localhost:1234".parse().unwrap(),
            }],
            eip1271_onchain_quote_validity: Duration::from_secs(300),
            presign_onchain_quote_validity: Duration::from_secs(600),
            standard_offchain_quote_validity: Duration::from_secs(60),
            fast_path_quote_validity: Duration::from_secs(5),
        };
        let serialized = toml::to_string(&config).unwrap();
        let deserialized: OrderQuoting = toml::from_str(&serialized).unwrap();
        assert_eq!(
            config.eip1271_onchain_quote_validity,
            deserialized.eip1271_onchain_quote_validity
        );
        assert_eq!(
            config.presign_onchain_quote_validity,
            deserialized.presign_onchain_quote_validity
        );
        assert_eq!(
            config.standard_offchain_quote_validity,
            deserialized.standard_offchain_quote_validity
        );
        assert_eq!(
            config.fast_path_quote_validity,
            deserialized.fast_path_quote_validity
        );
        assert_eq!(
            config.price_estimation_drivers.len(),
            deserialized.price_estimation_drivers.len()
        );
    }
}
