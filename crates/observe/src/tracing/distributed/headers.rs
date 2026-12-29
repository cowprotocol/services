use {
    super::request_id::propagated_values_from_current_span,
    axum::http::{HeaderMap, HeaderValue},
    opentelemetry::global,
    opentelemetry_http::HeaderInjector,
    tracing::Span,
    tracing_opentelemetry::OpenTelemetrySpanExt,
};

/// The service that gets the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    /// A service that we run. It gets all the propagated headers.
    Internal,
    /// A service that a partner or a third party can run. It does not get the
    /// confidential headers.
    External,
}

/// Returns the headers that send the trace context and the propagated headers
/// of the current span to the next service.
pub fn tracing_headers(destination: Destination) -> HeaderMap {
    let mut headers = HeaderMap::new();

    let cx = Span::current().context();
    global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&cx, &mut HeaderInjector(&mut headers))
    });

    let values = propagated_values_from_current_span().unwrap_or_default();
    for (header, value) in values.0 {
        if header.confidential && destination == Destination::External {
            continue;
        }
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.insert(header.header, value);
        }
    }

    headers
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            config::Config,
            tracing::distributed::{axum::make_span, request_id::PROPAGATED_HEADERS},
        },
        tracing::Instrument,
    };

    fn init_tracing() {
        let obs_config = Config::new("error", tracing::Level::ERROR.into(), false, None);
        crate::tracing::init::initialize_reentrant(&obs_config);
    }

    /// Makes a request that has a value for each propagated header.
    fn request_with_all_propagated_headers() -> axum::http::Request<()> {
        let mut request = axum::http::Request::builder();
        for header in PROPAGATED_HEADERS {
            request = request.header(header.header, format!("{}-value", header.span_field));
        }
        request.body(()).unwrap()
    }

    #[tokio::test]
    async fn tracing_headers_forward_all_headers_to_internal() {
        init_tracing();
        let request = request_with_all_propagated_headers();

        let headers = async { tracing_headers(Destination::Internal) }
            .instrument(make_span(&request))
            .await;

        for header in PROPAGATED_HEADERS {
            assert_eq!(
                headers.get(header.header).unwrap(),
                &format!("{}-value", header.span_field)
            );
        }
    }

    #[tokio::test]
    async fn tracing_headers_skip_confidential_headers_to_external() {
        init_tracing();
        let request = request_with_all_propagated_headers();

        let headers = async { tracing_headers(Destination::External) }
            .instrument(make_span(&request))
            .await;

        for header in PROPAGATED_HEADERS {
            if header.confidential {
                assert!(headers.get(header.header).is_none());
            } else {
                assert_eq!(
                    headers.get(header.header).unwrap(),
                    &format!("{}-value", header.span_field)
                );
            }
        }
    }

    #[tokio::test]
    async fn tracing_headers_skip_missing_integrator() {
        init_tracing();
        let request = axum::http::Request::builder()
            .header("X-Request-ID", "abc123")
            .body(())
            .unwrap();

        let headers = async { tracing_headers(Destination::Internal) }
            .instrument(make_span(&request))
            .await;

        assert_eq!(headers.get("X-Request-ID").unwrap(), "abc123");
        assert!(headers.get("X-Integrator").is_none());
    }
}
