//! The layer over the API that limits how many requests run at one time: a
//! request waits for a permit and then holds the permit until it ends.

use {crate::api::Api, alloy_primitives::Address, std::time::Duration, tokio::sync::Semaphore};

/// A request to the BFF that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// No response, an error status or a body that is not the expected JSON.
    #[error(transparent)]
    Request(#[from] reqwest::Error),
    #[error("no response in the request timeout, which includes the wait for a request permit")]
    Timeout,
}

/// The BFF endpoints of one chain, with a maximum number of requests that
/// run at one time.
pub(crate) struct PermitClient {
    api: Api,
    /// One permit for each request that can run at one time.
    request_permits: Semaphore,
    /// Maximum time for one request, from the wait for a permit to the end
    /// of the response.
    request_timeout: Duration,
}

impl PermitClient {
    pub(crate) fn new(api: Api, max_concurrent_requests: usize, request_timeout: Duration) -> Self {
        Self {
            api,
            request_permits: Semaphore::new(max_concurrent_requests),
            request_timeout,
        }
    }

    /// See [`Api::slippage_tolerance_bps`]. The request starts when a request
    /// permit is free. It fails if it does not end in the request timeout.
    pub(crate) async fn slippage_tolerance_bps(
        &self,
        base_token: Address,
        quote_token: Address,
    ) -> Result<Option<f64>, Error> {
        let request = async {
            // The semaphore is never closed, so the result is a permit.
            let _permit = self.request_permits.acquire().await;
            self.api
                .slippage_tolerance_bps(base_token, quote_token)
                .await
        };
        match tokio::time::timeout(self.request_timeout, request).await {
            Ok(response) => Ok(response?),
            Err(_) => Err(Error::Timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::address, chain::Chain};

    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    #[tokio::test(start_paused = true)]
    async fn request_that_gets_no_permit_fails_at_the_request_timeout() {
        let config = toml::from_str("url = 'http://bff'").unwrap();
        // There is no permit, so the request waits for one and sends nothing.
        let client = PermitClient::new(
            Api::new(&config, Chain::Mainnet),
            0,
            Duration::from_secs(10),
        );

        let start = tokio::time::Instant::now();
        let response = client.slippage_tolerance_bps(USDC, WETH).await;
        assert!(matches!(response, Err(Error::Timeout)), "{response:?}");
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }
}
