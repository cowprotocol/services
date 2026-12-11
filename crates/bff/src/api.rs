//! The requests to the BFF. Each call sends one request.

use {crate::Config, alloy_primitives::Address, chain::Chain, serde::Deserialize, url::Url};

/// A request to the BFF that failed: no response, an error status or a body
/// that is not the expected JSON.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct Error(#[from] reqwest::Error);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlippageTolerance {
    slippage_bps: f64,
}

impl SlippageTolerance {
    /// The BFF answers 0 when it has no price history for a token.
    fn known_bps(&self) -> Option<f64> {
        (self.slippage_bps > 0.).then_some(self.slippage_bps)
    }
}

/// The BFF endpoints of one chain.
pub(crate) struct Api {
    http: reqwest::Client,
    /// `{url}/{chain id}/markets/`.
    markets: Url,
}

impl Api {
    pub(crate) fn new(config: &Config, chain: Chain) -> Self {
        // Make sure the URL ends with a slash so that the join appends to the
        // path and does not replace its last segment.
        let mut url = config.url.clone();
        if !url.path().ends_with('/') {
            let with_slash = format!("{}/", url.path());
            url.set_path(&with_slash);
        }
        Self {
            http: reqwest::Client::builder()
                .timeout(config.request_timeout)
                .build()
                .expect("reqwest client builder with default TLS settings is infallible"),
            markets: url
                .join(&format!("{}/markets/", chain.id()))
                .expect("base url is valid and the path has only digits and letters"),
        }
    }

    /// The slippage tolerance that the BFF proposes for the market of the two
    /// tokens, in basis points. The BFF computes it from how much the price
    /// of one token moves against the other, so the order of the tokens does
    /// not change it. `None` when the BFF has no price history for a token.
    pub(crate) async fn slippage_tolerance_bps(
        &self,
        base_token: Address,
        quote_token: Address,
    ) -> Result<Option<f64>, Error> {
        let response: SlippageTolerance = self
            .http
            .get(self.slippage_tolerance_url(base_token, quote_token))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(response.known_bps())
    }

    /// `{base token}-{quote token}/slippageTolerance` under `markets`.
    fn slippage_tolerance_url(&self, base_token: Address, quote_token: Address) -> Url {
        self.markets
            .join(&format!(
                "{base_token:#x}-{quote_token:#x}/slippageTolerance"
            ))
            .expect("the path has only hex addresses and letters")
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::address};

    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    #[test]
    fn slippage_tolerance_url_has_the_chain_and_the_tokens_in_lowercase() {
        let url = |base: &str| {
            let config = toml::from_str(&format!("url = '{base}'")).unwrap();
            Api::new(&config, Chain::Mainnet)
                .slippage_tolerance_url(WETH, USDC)
                .to_string()
        };
        let path = "1/markets/0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2-\
                    0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48/slippageTolerance";
        assert_eq!(
            url("https://bff.cow.fi"),
            format!("https://bff.cow.fi/{path}")
        );
        // A base URL with a path keeps it, with or without the last slash.
        assert_eq!(
            url("http://bff:3010/api"),
            format!("http://bff:3010/api/{path}")
        );
        assert_eq!(
            url("http://bff:3010/api/"),
            format!("http://bff:3010/api/{path}")
        );
    }

    #[test]
    fn slippage_of_zero_is_unknown() {
        let known_bps = |body: &str| {
            serde_json::from_str::<SlippageTolerance>(body)
                .unwrap()
                .known_bps()
        };
        assert_eq!(known_bps(r#"{"slippageBps": 35}"#), Some(35.));
        assert_eq!(known_bps(r#"{"slippageBps": 2.5}"#), Some(2.5));
        assert_eq!(known_bps(r#"{"slippageBps": 0}"#), None);
    }
}
