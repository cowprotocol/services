use {
    alloy_primitives::{Address, U256},
    anyhow::ensure,
    serde::{Deserialize, Deserializer, Serialize},
    std::collections::HashSet,
};

/// Configuration for per-order penalty caps (CIP-87).
///
/// The cap is a fraction of the order's volume, bounded
/// by an absolute USD amount.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct PenaltyCapConfig {
    /// Fraction of an order's volume used as its penalty cap unless a
    /// bucket override applies.
    pub default_factor: PenaltyFactor,

    /// Upper bound for any order's penalty cap, denominated in USD.
    pub absolute_cap_usd: f64,

    /// Token whose native price is used to convert the USD bound into the
    /// native token (e.g. USDC).
    pub usd_reference_token: Address,

    /// Volume factor overrides for orders where both traded tokens belong
    /// to the same bucket (e.g. correlated tokens).
    #[serde(default)]
    pub overrides: Vec<PenaltyCapOverride>,
}

/// Penalty cap factor override for orders trading within a token bucket.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct PenaltyCapOverride {
    /// Set of tokens forming the bucket.
    pub tokens: HashSet<Address>,

    /// Volume factor applied when both traded tokens are in the bucket.
    pub factor: PenaltyFactor,
}

/// Penalty cap volume factor in the range [0, 1).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PenaltyFactor(f64);

impl PenaltyFactor {
    /// Factors are valid strictly below this.
    const EXCLUSIVE_MAX: f64 = 1.0;
    /// High precision scale factor (1 million) for sub-basis-point
    /// precision, allowing factors like 0.00001 (0.1 BPS) to be
    /// represented without rounding to 0.
    const HIGH_PRECISION_SCALE: u64 = 1_000_000;

    /// Multiplies an amount by this factor, using high precision scaling
    /// to support sub-basis-point factors. Returns `None` if the
    /// multiplication overflows.
    pub fn apply_to(&self, amount: U256) -> Option<U256> {
        let scaled = (self.0 * Self::HIGH_PRECISION_SCALE as f64).round() as u64;
        amount
            .checked_mul(U256::from(scaled))
            .map(|amount| amount / U256::from(Self::HIGH_PRECISION_SCALE))
    }

    /// [`Self::apply_to`] for chains whose amounts fit `u64`.
    ///
    /// Never panics: a factor below `EXCLUSIVE_MAX` scales to at most
    /// `HIGH_PRECISION_SCALE`, so the product fits `U256` and the result is
    /// at most `amount`.
    pub fn apply_to_u64(&self, amount: u64) -> u64 {
        self.apply_to(U256::from(amount))
            .expect("a u64 times the scale fits U256")
            .to()
    }

    /// Get the inner value
    pub fn get(&self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for PenaltyFactor {
    type Error = anyhow::Error;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        ensure!(
            (0.0..Self::EXCLUSIVE_MAX).contains(&value),
            "factor must be in the range [0, 1)"
        );
        // Reject factors that `apply_to`'s scaling cannot represent
        // exactly, since they would get silently rounded (in the worst
        // case to 0).
        let scaled = value * Self::HIGH_PRECISION_SCALE as f64;
        ensure!(
            (scaled - scaled.round()).abs() < 1e-6,
            "factor must be a multiple of {}",
            1. / Self::HIGH_PRECISION_SCALE as f64
        );
        Ok(PenaltyFactor(value))
    }
}

impl<'de> Deserialize<'de> for PenaltyFactor {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = f64::deserialize(deserializer)?;
        PenaltyFactor::try_from(raw)
            .map_err(|err| serde::de::Error::custom(format!("invalid penalty factor {raw}: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::address};

    #[test]
    fn deserialize_penalty_cap_config() {
        let toml = r#"
        default-factor = 0.0004
        absolute-cap-usd = 20
        usd-reference-token = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"

        [[overrides]]
        factor = 0.00001
        tokens = [
            "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2",
            "0xae7ab96520DE3A18E5e111B5EaAb095312D7fE84",
        ]
        "#;
        let config: PenaltyCapConfig = toml::from_str(toml).unwrap();
        assert_eq!(config.default_factor.get(), 0.0004);
        assert_eq!(config.absolute_cap_usd, 20.);
        assert_eq!(
            config.usd_reference_token,
            address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48")
        );
        assert_eq!(config.overrides.len(), 1);
        assert_eq!(config.overrides[0].factor.get(), 0.00001);
        assert_eq!(config.overrides[0].tokens.len(), 2);
    }

    #[test]
    fn rejects_unrepresentable_factors() {
        // Factors that scaling would silently round are rejected.
        assert!(PenaltyFactor::try_from(0.0000005).is_err()); // rounds to 0
        assert!(PenaltyFactor::try_from(0.0000015).is_err()); // rounds to 0.000002
        assert!(PenaltyFactor::try_from(1.5).is_err()); // out of range
        assert!(
            toml::from_str::<PenaltyCapConfig>(
                r#"
            default-factor = 0.0000005
            absolute-cap-usd = 20
            usd-reference-token = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
            "#
            )
            .is_err()
        );

        // The smallest representable factor and zero are accepted.
        assert!(PenaltyFactor::try_from(0.000001).is_ok());
        assert!(PenaltyFactor::try_from(0.).is_ok());
    }

    #[test]
    fn apply_sub_basis_point_factor() {
        let factor = PenaltyFactor::try_from(0.00001).unwrap();
        // 0.1 BPS of 1e18 is 1e13.
        assert_eq!(
            factor.apply_to(U256::from(1_000_000_000_000_000_000_u128)),
            Some(U256::from(10_000_000_000_000_u128))
        );
        assert_eq!(factor.apply_to(U256::MAX), None);
    }

    #[test]
    fn apply_to_u64_fits_at_the_largest_amount_and_factors() {
        let factor = PenaltyFactor::try_from(0.999999).unwrap();
        assert_eq!(factor.apply_to_u64(u64::MAX), 18_446_725_626_965_477_905);

        // The largest valid factor rounds up to the full scale, the most a
        // factor can scale to: the result then equals the amount.
        let factor = PenaltyFactor::try_from(PenaltyFactor::EXCLUSIVE_MAX.next_down()).unwrap();
        assert_eq!(factor.apply_to_u64(u64::MAX), u64::MAX);
    }
}
