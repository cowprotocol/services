//! The layer over the API that sends one request for a token pair at a
//! time: a call for a pair that has a request in progress sends nothing and
//! waits for the response of that request.

use {
    crate::api::Api,
    alloy_primitives::Address,
    futures::{
        FutureExt,
        future::{BoxFuture, Shared, WeakShared},
    },
    std::{
        collections::HashMap,
        sync::{Arc, Mutex},
        time::Duration,
    },
    tokio::sync::Semaphore,
};

/// A request to the BFF that failed. Each caller that waits for the request
/// gets a copy.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum Error {
    /// No response, an error status or a body that is not the expected JSON.
    #[error(transparent)]
    Request(Arc<reqwest::Error>),
    #[error("no response in the request timeout, which includes the wait for a request permit")]
    Timeout,
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Request(Arc::new(error))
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
struct InFlightRequests(Arc<Mutex<Requests>>);

#[derive(Default)]
struct Requests {
    /// Each request in progress with its id.
    in_flight: HashMap<Tokens, (u64, WeakShared<BoxFuture<'static, Response>>)>,
    /// The number of requests that started. It is the id of the next request.
    started: u64,
}

/// Removes a request from the requests in progress when the request ends:
/// with a response, or without one when all its callers stop.
struct RemoveOnDrop {
    requests: Arc<Mutex<Requests>>,
    tokens: Tokens,
    id: u64,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let mut requests = self.requests.lock().unwrap();
        // A new request for the same tokens can start before this one is
        // dropped. The id makes sure that this one removes only itself.
        let is_this_request = |(id, _): &(u64, _)| *id == self.id;
        if requests
            .in_flight
            .get(&self.tokens)
            .is_some_and(is_this_request)
        {
            requests.in_flight.remove(&self.tokens);
        }
    }
}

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
        let in_flight = requests.in_flight.get(&tokens);
        if let Some(request) = in_flight.and_then(|(_, request)| request.upgrade()) {
            return request;
        }

        let request = new_request();
        let id = requests.started;
        requests.started += 1;
        let remove_on_drop = RemoveOnDrop {
            requests: Arc::clone(&self.0),
            tokens,
            id,
        };
        let request = async move {
            let _remove_on_drop = remove_on_drop;
            request.await
        }
        .boxed()
        .shared();

        // The map holds a weak pointer, so the request ends when no caller
        // waits for it. `downgrade` is `None` only after the request ends.
        let weak = request
            .downgrade()
            .expect("the request did not start, so it did not end");
        requests.in_flight.insert(tokens, (id, weak));
        request
    }
}

/// The BFF endpoints of one chain, with one request in progress for the same
/// two tokens at most. The same tokens in the other order are a different
/// request.
pub(crate) struct DeduplicatedClient {
    /// A request in progress holds the API until it ends.
    api: Arc<Api>,
    in_flight: InFlightRequests,
    /// One permit for each request that can run at one time. A call that
    /// waits for a request in progress takes no permit.
    request_permits: Arc<Semaphore>,
    /// Maximum time for one request, from the wait for a permit to the end
    /// of the response.
    request_timeout: Duration,
}

impl DeduplicatedClient {
    pub(crate) fn new(api: Api, max_concurrent_requests: usize, request_timeout: Duration) -> Self {
        Self {
            api: Arc::new(api),
            in_flight: InFlightRequests::default(),
            request_permits: Arc::new(Semaphore::new(max_concurrent_requests)),
            request_timeout,
        }
    }

    /// See [`Api::slippage_tolerance_bps`]. If a request for the two tokens
    /// is in progress, the call sends nothing and gets the response of that
    /// request. A new request starts when a request permit is free.
    ///
    /// Do not drop this future before it ends if another caller can wait for
    /// the same request: `Shared` can then fail to wake the other caller.
    pub(crate) async fn slippage_tolerance_bps(
        &self,
        base_token: Address,
        quote_token: Address,
    ) -> Result<Option<f64>, Error> {
        let new_request = || {
            let api = Arc::clone(&self.api);
            let request_permits = Arc::clone(&self.request_permits);
            let request_timeout = self.request_timeout;
            async move {
                let request = async {
                    // The semaphore is never closed, so the result is a permit.
                    let _permit = request_permits.acquire().await;
                    api.slippage_tolerance_bps(base_token, quote_token).await
                };
                match tokio::time::timeout(request_timeout, request).await {
                    Ok(response) => Ok(response?),
                    Err(_) => Err(Error::Timeout),
                }
            }
        };
        self.in_flight
            .in_flight_or_start((base_token, quote_token), new_request)
            .await
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::address, chain::Chain, futures::channel::oneshot};

    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

    #[tokio::test(start_paused = true)]
    async fn request_that_gets_no_permit_fails_at_the_request_timeout() {
        let config = toml::from_str("url = 'http://bff'").unwrap();
        // There is no permit, so the request waits for one and sends nothing.
        let client = DeduplicatedClient::new(
            Api::new(&config, Chain::Mainnet),
            0,
            Duration::from_secs(10),
        );

        let start = tokio::time::Instant::now();
        let response = client.slippage_tolerance_bps(USDC, WETH).await;
        assert!(matches!(response, Err(Error::Timeout)), "{response:?}");
        assert_eq!(start.elapsed(), Duration::from_secs(10));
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
        assert!(requests.0.lock().unwrap().in_flight.is_empty());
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
        assert!(requests.0.lock().unwrap().in_flight.is_empty());

        let second = requests.in_flight_or_start((USDC, WETH), || async { Ok(Some(35.)) });
        assert_eq!(second.now_or_never().unwrap().unwrap(), Some(35.));
    }

    #[test]
    fn request_that_ends_does_not_remove_a_newer_request_for_the_same_tokens() {
        let requests = InFlightRequests::default();
        let _newer = requests.in_flight_or_start((USDC, WETH), std::future::pending);
        // The end of an older request for the same tokens.
        drop(RemoveOnDrop {
            requests: Arc::clone(&requests.0),
            tokens: (USDC, WETH),
            id: u64::MAX,
        });

        let in_flight: Vec<Tokens> = requests
            .0
            .lock()
            .unwrap()
            .in_flight
            .keys()
            .copied()
            .collect();
        assert_eq!(in_flight, [(USDC, WETH)]);
    }
}
