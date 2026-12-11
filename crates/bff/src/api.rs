//! The requests to the BFF. A token pair has one request in progress at
//! most: a call for a pair that has a request in progress sends nothing and
//! waits for the response of that request.

use {
    crate::Config,
    alloy_primitives::Address,
    chain::Chain,
    futures::{
        FutureExt,
        future::{BoxFuture, Shared, WeakShared},
    },
    serde::Deserialize,
    std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    },
    url::Url,
};

/// A request to the BFF that failed: no response, an error status or a body
/// that is not the expected JSON. Each caller that waits for the request gets
/// a copy.
#[derive(Debug, Clone, thiserror::Error)]
#[error(transparent)]
pub(crate) struct Error(Arc<reqwest::Error>);

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self(Arc::new(error))
    }
}

/// The slippage tolerance in basis points, `None` when the BFF has no value.
type Response = Result<Option<f64>, Error>;

/// A request that many callers can wait for. Each caller gets the response.
type SharedRequest = Shared<BoxFuture<'static, Response>>;

/// The base token and the quote token of a request.
type Tokens = (Address, Address);

/// The requests in progress. A request is in progress from its start until
/// it has a response or until no caller waits for it.
#[derive(Default)]
struct InFlightRequests(Arc<Mutex<HashMap<Tokens, WeakShared<BoxFuture<'static, Response>>>>>);

impl InFlightRequests {
    /// The request of `tokens` that is in progress. If there is none,
    /// `new_request` builds the request that becomes the one in progress.
    fn in_flight_or_start<Request>(
        &self,
        tokens: Tokens,
        new_request: impl FnOnce() -> Request,
    ) -> SharedRequest
    where
        Request: Future<Output = Response> + Send + 'static,
    {
        // The lock is held while `new_request` runs, because the time to build
        // a request is negligible. If the lock is a problem, build the request
        // without the lock and then do the check again.
        let mut requests = self.0.lock().unwrap();
        if let Some(request) = requests.get(&tokens).and_then(WeakShared::upgrade) {
            return request;
        }

        // A request removes its entry only when it has a response. If all its
        // callers stop before that, the entry stays. Remove those entries
        // here, or the map grows with each cancelled request.
        requests.retain(|_, request| request.upgrade().is_some());

        let request = new_request();
        let all_requests = Arc::clone(&self.0);
        let request = async move {
            let response = request.await;
            all_requests.lock().unwrap().remove(&tokens);
            response
        }
        .boxed()
        .shared();

        // The map holds a weak pointer, so the request ends when no caller
        // waits for it. `downgrade` is `None` only after the request ends.
        let weak = request
            .downgrade()
            .expect("the request did not start, so it did not end");
        requests.insert(tokens, weak);
        request
    }
}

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
    /// `{url}/{chain id}/markets/`.
    markets: Url,
    http: reqwest::Client,
    in_flight: InFlightRequests,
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
            in_flight: InFlightRequests::default(),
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
        let new_request = || {
            let url = self.slippage_tolerance_url(base_token, quote_token);
            let response = self.http.get(url).send();
            async move {
                let response: SlippageTolerance =
                    response.await?.error_for_status()?.json().await?;
                Ok(response.known_bps())
            }
        };
        self.in_flight
            .in_flight_or_start((base_token, quote_token), new_request)
            .await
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
    use {super::*, alloy_primitives::address, futures::channel::oneshot};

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

    #[test]
    fn request_in_progress_does_not_start_again() {
        let requests = InFlightRequests::default();
        let (respond, response) = oneshot::channel();
        let first = requests
            .in_flight_or_start((USDC, WETH), || async move { Ok(response.await.unwrap()) });
        let second =
            requests.in_flight_or_start((USDC, WETH), || -> std::future::Pending<Response> {
                unreachable!("the second caller does not build a request")
            });
        // Other tokens have their own request.
        let other = requests.in_flight_or_start((USDC, Address::ZERO), || async { Ok(Some(40.)) });

        assert!(first.clone().now_or_never().is_none());
        assert!(second.clone().now_or_never().is_none());
        assert_eq!(other.now_or_never().unwrap().unwrap(), Some(40.));

        respond.send(Some(35.)).unwrap();
        assert_eq!(first.now_or_never().unwrap().unwrap(), Some(35.));
        assert_eq!(second.now_or_never().unwrap().unwrap(), Some(35.));
    }

    #[test]
    fn request_with_a_response_is_not_in_progress() {
        let requests = InFlightRequests::default();
        let first = requests.in_flight_or_start((USDC, WETH), || async { Ok(Some(35.)) });
        assert_eq!(first.clone().now_or_never().unwrap().unwrap(), Some(35.));

        // A caller still holds the first request, but the next call starts a
        // new one.
        assert!(requests.0.lock().unwrap().is_empty());
        let second = requests.in_flight_or_start((USDC, WETH), || async { Ok(Some(40.)) });
        assert_eq!(second.now_or_never().unwrap().unwrap(), Some(40.));
        assert_eq!(first.now_or_never().unwrap().unwrap(), Some(35.));
    }

    #[test]
    fn request_that_no_caller_waits_for_is_not_in_progress() {
        let requests = InFlightRequests::default();
        let first = requests.in_flight_or_start((USDC, WETH), std::future::pending);
        assert!(first.clone().now_or_never().is_none());
        drop(first);

        let second = requests.in_flight_or_start((USDC, WETH), || async { Ok(Some(35.)) });
        assert_eq!(second.now_or_never().unwrap().unwrap(), Some(35.));

        // The start of a request removes each request that no caller waits
        // for.
        let stopped = requests.in_flight_or_start((USDC, WETH), std::future::pending);
        drop(stopped);
        let _other = requests.in_flight_or_start((USDC, Address::ZERO), std::future::pending);
        let in_flight: Vec<Tokens> = requests.0.lock().unwrap().keys().copied().collect();
        assert_eq!(in_flight, [(USDC, Address::ZERO)]);
    }
}
