use {
    eth_domain_types as eth,
    number::serialization::HexOrDecimalU256,
    serde_json::json,
    serde_with::serde_as,
};

/// Who a fee benefits, sent as `origin` on each protocol fee.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Origin {
    #[default]
    Protocol,
    Partner,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Protocol => "protocol",
            Origin::Partner => "partner",
        }
    }
}

#[serde_as]
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub struct Quote {
    /// How much tokens the trader is expected to buy
    #[serde_as(as = "HexOrDecimalU256")]
    pub buy: eth::U256,
    /// How much tokens the user is expected to sell (excluding network fee)
    #[serde_as(as = "HexOrDecimalU256")]
    pub sell: eth::U256,
    /// The expected network fee, which is expected to be taken as
    /// additional sell amount.
    #[serde_as(as = "HexOrDecimalU256")]
    pub network_fee: eth::U256,
    pub solver: eth::Address,
}

#[serde_as]
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Policy {
    #[serde(rename_all = "camelCase")]
    Surplus { factor: f64, max_volume_factor: f64 },
    #[serde(rename_all = "camelCase")]
    PriceImprovement {
        factor: f64,
        max_volume_factor: f64,
        quote: Quote,
    },
    #[serde(rename_all = "camelCase")]
    Volume { factor: f64 },
}

impl Policy {
    pub fn to_json_value(&self, origin: Origin) -> serde_json::Value {
        match self {
            Policy::Surplus {
                factor,
                max_volume_factor,
            } => json!({
                "surplus": {
                    "factor": factor,
                    "maxVolumeFactor": max_volume_factor,
                    "origin": origin.as_str(),
                }
            }),
            Policy::PriceImprovement {
                factor,
                max_volume_factor,
                quote,
            } => json!({
                "priceImprovement": {
                    "factor": factor,
                    "maxVolumeFactor": max_volume_factor,
                    "quote": {
                        "sellAmount": quote.sell.to_string(),
                        "buyAmount": quote.buy.to_string(),
                        "fee": quote.network_fee.to_string(),
                        "solver": quote.solver,
                    },
                    "origin": origin.as_str(),
                }
            }),
            Policy::Volume { factor } => json!({
                "volume": {
                    "factor": factor,
                    "origin": origin.as_str(),
                }
            }),
        }
    }
}
