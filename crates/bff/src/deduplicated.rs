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
    },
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

/// The BFF endpoints of one chain, with one request in progress for the same
/// two tokens at most. The same tokens in the other order are a different
/// request.
pub(crate) struct DeduplicatedClient {
    /// A request in progress holds the API until it ends.
    api: Arc<Api>,
    in_flight: InFlightRequests,
}

impl DeduplicatedClient {
    pub(crate) fn new(api: Api) -> Self {
        Self {
            api: Arc::new(api),
            in_flight: InFlightRequests::default(),
        }
    }

    /// See [`Api::slippage_tolerance_bps`]. If a request for the two tokens
    /// is in progress, the call sends nothing and gets the response of that
    /// request.
    pub(crate) async fn slippage_tolerance_bps(
        &self,
        base_token: Address,
        quote_token: Address,
    ) -> Result<Option<f64>, Error> {
        let new_request = || {
            let api = Arc::clone(&self.api);
            async move { Ok(api.slippage_tolerance_bps(base_token, quote_token).await?) }
        };
        self.in_flight
            .in_flight_or_start((base_token, quote_token), new_request)
            .await
    }
}

#[cfg(test)]
mod tests {
    use {super::*, alloy_primitives::address, futures::channel::oneshot};

    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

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
