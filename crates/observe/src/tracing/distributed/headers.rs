use {
    super::request_id::{INTEGRATOR_HEADER, REQUEST_ID_HEADER, info_from_current_span},
    axum::http::{HeaderMap, HeaderValue},
    opentelemetry::global,
    opentelemetry_http::HeaderInjector,
    tracing::Span,
    tracing_opentelemetry::OpenTelemetrySpanExt,
};

/// Returns the headers that send the trace context, the request id and the
/// integrator of the current span to the next service.
pub fn tracing_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();

    let cx = Span::current().context();
    global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&cx, &mut HeaderInjector(&mut headers))
    });

    if let Some(info) = info_from_current_span() {
        if let Ok(value) = HeaderValue::from_str(&info.request_id) {
            headers.insert(REQUEST_ID_HEADER, value);
        }
        if let Some(Ok(value)) = info.integrator.as_deref().map(HeaderValue::from_str) {
            headers.insert(INTEGRATOR_HEADER, value);
        }
    }

    headers
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{config::Config, tracing::distributed::axum::make_span},
        tracing::Instrument,
    };

    #[tokio::test]
    async fn tracing_headers_forward_request_id_and_integrator() {
        let obs_config = Config::new("error", tracing::Level::ERROR.into(), false, None);
        crate::tracing::init::initialize_reentrant(&obs_config);
        let request = axum::http::Request::builder()
            .header("X-Request-ID", "abc123")
            .header("X-Integrator", "acme")
            .body(())
            .unwrap();

        let headers = async { tracing_headers() }
            .instrument(make_span(&request))
            .await;

        assert_eq!(headers.get("X-Request-ID").unwrap(), "abc123");
        assert_eq!(headers.get("X-Integrator").unwrap(), "acme");
    }

    #[tokio::test]
    async fn tracing_headers_skip_missing_integrator() {
        let obs_config = Config::new("error", tracing::Level::ERROR.into(), false, None);
        crate::tracing::init::initialize_reentrant(&obs_config);
        let request = axum::http::Request::builder()
            .header("X-Request-ID", "abc123")
            .body(())
            .unwrap();

        let headers = async { tracing_headers() }
            .instrument(make_span(&request))
            .await;

        assert_eq!(headers.get("X-Request-ID").unwrap(), "abc123");
        assert!(headers.get("X-Integrator").is_none());
    }
}
