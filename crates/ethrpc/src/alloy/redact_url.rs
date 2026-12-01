//! Transport layer that keeps only the host of the node URL in transport
//! errors, because the URL can hold an API key.

use {
    alloy_json_rpc::RequestPacket,
    alloy_transport::{RpcError, TransportError, TransportErrorKind},
    futures::{TryFutureExt, future::MapErr},
    std::task::{Context, Poll},
    tower::{Layer, Service},
};

/// MUST be installed below [`BatchCallLayer`](super::buffering::BatchCallLayer),
/// which turns transport errors into strings.
pub(crate) struct RedactUrlLayer;

impl<S> Layer<S> for RedactUrlLayer {
    type Service = RedactUrlService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RedactUrlService { inner }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RedactUrlService<S> {
    inner: S,
}

impl<S> Service<RequestPacket> for RedactUrlService<S>
where
    S: Service<RequestPacket, Error = TransportError>,
{
    type Error = TransportError;
    type Future = MapErr<S::Future, fn(TransportError) -> TransportError>;
    type Response = S::Response;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        self.inner.call(req).map_err(redact)
    }
}

fn redact(mut err: TransportError) -> TransportError {
    if let RpcError::Transport(TransportErrorKind::Custom(inner)) = &mut err
        && let Some(url) = inner
            .downcast_mut::<reqwest::Error>()
            .and_then(reqwest::Error::url_mut)
    {
        serde_ext::redact_url(url);
    }
    err
}

#[cfg(test)]
mod tests {
    use {super::super::provider, alloy_provider::Provider};

    #[tokio::test]
    async fn transport_errors_show_only_the_host() {
        let (provider, _) = provider("http://127.0.0.1:1/SECRET", Default::default(), None);
        let err = provider.get_block_number().await.unwrap_err();
        let printed = format!("{err} {err:?}");
        assert!(printed.contains("127.0.0.1"), "{printed}");
        assert!(!printed.contains("SECRET"), "{printed}");
    }
}
