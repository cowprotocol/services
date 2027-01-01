//! This module supplies the tools to associate 1 identifier with a task.
//! That identifier is accessable globally just for that task. The idea
//! is that this identifier is supposed to tie together related logs. That
//! is easy to accomplish in a single process (simply use a tracing span)
//! but if you want to tie together logs across multiple processes things
//! can get messier.
//! The most obvious option is to take that identifier and pass that through
//! the process until you make some request to another process and give that
//! process the identifier in your request.
//! However, if would do that the identifier would basically show up everywhere
//! although other components don't care about it and it doesn't even change
//! any behaviour in the process.
//! Instead we use task local storage that is globally visible but only
//! individual to each task. That way we can populate the storage with the
//! identifier once and not care about dragging it through the code base.
//! And when we issue requests to another process we can simply fetch the
//! current identifier specific to our task and send that along with the
//! request.

use {
    axum::http::{HeaderMap, HeaderValue},
    std::fmt,
    tracing::{
        Id,
        Span,
        Subscriber,
        field::{Field, Visit},
        span::Attributes,
    },
    tracing_subscriber::{Layer, Registry, layer::Context, registry::LookupSpan},
};

pub(crate) fn request_id(headers: &HeaderMap<HeaderValue>) -> String {
    if let Some(header) = headers.get(REQUEST_ID.header) {
        String::from_utf8_lossy(header.as_bytes()).to_string()
    } else {
        generate()
    }
}

/// A fresh request id for work no request started. Random, so that ids stay
/// unique across replicas and restarts.
pub fn generate() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Name of the span/field that stores the id used to associated logs
/// across processes. Must match the ones used in `make_span`
pub const SPAN_NAME: &str = "http_request";

pub fn info_span(request_id: String) -> Span {
    tracing::info_span!(SPAN_NAME, request_id = request_id)
}

/// A request header that our services forward to the next service.
/// `make_span` records it in the span field, `tracing_headers` reads it back.
pub struct PropagatedHeader {
    pub header: &'static str,
    pub span_field: &'static str,
    /// When true, only requests to our own services get the header.
    pub confidential: bool,
}

pub static REQUEST_ID: PropagatedHeader = PropagatedHeader {
    header: "x-request-id",
    span_field: "request_id",
    confidential: false,
};

pub(crate) static INTEGRATOR: PropagatedHeader = PropagatedHeader {
    header: "x-integrator",
    span_field: "integrator",
    confidential: true,
};

/// All the headers that our services forward to the next service.
pub(crate) static PROPAGATED_HEADERS: [&PropagatedHeader; 2] = [&REQUEST_ID, &INTEGRATOR];

/// Looks up the request id from the current tracing span.
pub fn from_current_span() -> Option<String> {
    propagated_values_from_current_span()?
        .get(&REQUEST_ID)
        .map(str::to_owned)
}

/// Looks up the integrator from the current tracing span. A blank value
/// counts as missing.
pub fn integrator_from_current_span() -> Option<String> {
    propagated_values_from_current_span()?
        .get(&INTEGRATOR)
        .map(str::trim)
        .filter(|integrator| !integrator.is_empty())
        .map(str::to_owned)
}

/// Looks up the propagated header values from the closest request span.
pub(crate) fn propagated_values_from_current_span() -> Option<PropagatedValues> {
    let mut result = None;

    Span::current().with_subscriber(|(id, sub)| {
        let Some(registry) = sub.downcast_ref::<Registry>() else {
            tracing::error!(
                "looking up request_ids using the `RequestIdLayer` requires the global tracing \
                 subscriber to be `tracing_subscriber::Registry`"
            );
            return;
        };
        let mut current_span = registry.span(id);
        while let Some(span) = current_span {
            if let Some(values) = span.extensions().get::<PropagatedValues>() {
                result = Some(values.clone());
                return;
            }
            current_span = span.parent();
        }
    });

    result
}

/// Propagated header values recovered from a request span. The span stores
/// all of them together, so they always come from the same request.
#[derive(Clone, Default)]
pub(crate) struct PropagatedValues(pub Vec<(&'static PropagatedHeader, String)>);

impl PropagatedValues {
    /// Returns the value of the given header, if the span has it.
    pub fn get(&self, header: &PropagatedHeader) -> Option<&str> {
        self.0
            .iter()
            .find(|(candidate, _)| candidate.header == header.header)
            .map(|(_, value)| value.as_str())
    }
}

/// Tracing layer that allows us to recover the request id
/// from the current tracing span.
pub struct RequestIdLayer;

impl<S: Subscriber + for<'lookup> LookupSpan<'lookup>> Layer<S> for RequestIdLayer {
    /// When creating a new span check if it contains the request_id and store
    /// it in the trace's extension storage to make it available for lookup
    /// later on.
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else {
            return;
        };
        if span.name() != SPAN_NAME {
            return;
        }

        struct RequestIdVisitor(PropagatedValues);
        impl Visit for RequestIdVisitor {
            // empty body because we want to use `record_str()` anyway
            fn record_debug(&mut self, _field: &Field, _value: &dyn fmt::Debug) {}

            fn record_str(&mut self, field: &Field, value: &str) {
                if let Some(header) = PROPAGATED_HEADERS
                    .iter()
                    .find(|header| header.span_field == field.name())
                {
                    self.0.0.push((header, value.to_string()));
                }
            }
        }

        let mut visitor = RequestIdVisitor(PropagatedValues::default());
        attrs.values().record(&mut visitor);

        // Only spans with a request id hold propagated values.
        if visitor.0.get(&REQUEST_ID).is_some() {
            span.extensions_mut().insert(visitor.0);
        }
    }
}

#[cfg(test)]
mod test {
    use {super::*, crate::config::Config, tracing::Instrument};

    fn init_tracing(env_filter: &str) {
        let obs_config = Config::new(env_filter, tracing::Level::ERROR.into(), false, None);
        crate::tracing::init::initialize_reentrant(&obs_config);
    }

    #[tokio::test]
    async fn request_id_from_current_span() {
        init_tracing("error");
        async {
            assert_eq!(Some("test".to_string()), from_current_span());
        }
        .instrument(info_span("test".to_string()))
        .await
    }

    #[tokio::test]
    async fn request_id_not_set() {
        init_tracing("debug");
        async {
            assert_eq!(None, from_current_span());
        }
        .await
    }

    #[tokio::test]
    async fn request_id_from_ancestor_span() {
        init_tracing("error");
        async {
            async {
                async {
                    // we traverse the span hierarchy until we find a span with
                    // the request id
                    assert_eq!(Some("test".to_string()), from_current_span());
                }
                .instrument(tracing::info_span!("wrap2", value = "value2"))
                .await
            }
            .instrument(tracing::info_span!("wrap1", value = "value1"))
            .await
        }
        .instrument(info_span("test".to_string()))
        .await
    }

    #[tokio::test]
    async fn request_id_from_first_ancestor_span() {
        init_tracing("error");
        async {
            async {
                async {
                    // if multiple ancestors have a request id we take the
                    // closest one
                    assert_eq!(Some("test_inner".to_string()), from_current_span());
                }
                .instrument(tracing::info_span!("wrap", value = "value"))
                .await
            }
            .instrument(info_span("test_inner".to_string()))
            .await
        }
        .instrument(info_span("test".to_string()))
        .await
    }

    #[tokio::test]
    async fn request_id_within_spawned_task() {
        init_tracing("error");
        async {
            tokio::spawn(
                async {
                    // we can spawn a new task and still find the request id if
                    // the spawned task was instrumented
                    // with a span that contains the request id
                    assert_eq!(Some("test".to_string()), from_current_span());
                }
                .instrument(Span::current()),
            )
            .await
            .unwrap();
        }
        .instrument(info_span("test".to_string()))
        .await
    }

    #[tokio::test]
    async fn make_span_is_readable_by_from_current_span() {
        // Guards the wiring between `make_span` (creates the request span) and
        // `from_current_span` (reads it): they must agree on span name + field.
        init_tracing("error");
        let request = axum::http::Request::builder()
            .header("X-Request-ID", "abc123")
            .body(())
            .unwrap();
        async {
            assert_eq!(Some("abc123".to_string()), from_current_span());
        }
        .instrument(crate::tracing::distributed::axum::make_span(&request))
        .await
    }

    #[tokio::test]
    async fn make_span_is_readable_by_integrator_from_current_span() {
        init_tracing("error");
        let span = |integrator: Option<&str>| {
            let mut request = axum::http::Request::builder().header("X-Request-ID", "abc123");
            if let Some(integrator) = integrator {
                request = request.header("X-Integrator", integrator);
            }
            crate::tracing::distributed::axum::make_span(&request.body(()).unwrap())
        };
        async {
            assert_eq!(Some("partner".to_string()), integrator_from_current_span());
        }
        .instrument(span(Some("partner")))
        .await;
        async {
            assert_eq!(None, integrator_from_current_span());
        }
        .instrument(span(Some(" ")))
        .await;
        async {
            assert_eq!(None, integrator_from_current_span());
        }
        .instrument(span(None))
        .await;
    }

    #[test]
    fn returns_existing_request_id_header() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Request-ID", HeaderValue::from_static("abc123"));

        let id = request_id(&headers);
        assert_eq!(id, "abc123");
    }

    #[test]
    fn generates_unique_request_id_when_header_missing() {
        let headers = HeaderMap::new();

        let id1 = request_id(&headers);
        let id2 = request_id(&headers);

        assert_eq!(id1.len(), 32);
        assert_ne!(id1, id2);
    }
}
