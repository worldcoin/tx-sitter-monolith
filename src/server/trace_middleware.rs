use std::borrow::Cow;

use opentelemetry_http::HeaderExtractor;
use poem::{Endpoint, IntoResponse, Middleware, Request, Response, Result};
use telemetry_batteries::opentelemetry::global;
use telemetry_batteries::tracing::trace_to_headers;
use telemetry_batteries::tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing::{field, Instrument, Level, Span};

pub struct TraceMiddleware;

impl<E: Endpoint> Middleware<E> for TraceMiddleware {
    type Output = TraceMiddlwareImpl<E>;

    fn transform(&self, ep: E) -> Self::Output {
        TraceMiddlwareImpl(ep)
    }
}

pub struct TraceMiddlwareImpl<E>(E);

impl<E: Endpoint> Endpoint for TraceMiddlwareImpl<E> {
    type Output = Response;

    async fn call(&self, req: Request) -> Result<Self::Output> {
        let span = tracing::span!(
            Level::INFO,
            "request",
            method = %req.method(),
            uri = %trace_path(req.uri()),
            http.request.method = %req.method(),
            http.response.status_code = field::Empty,
            otel.kind = "server",
            otel.status_code = field::Empty,
        );

        let parent = global::get_text_map_propagator(|propagator| {
            propagator.extract(&HeaderExtractor(req.headers()))
        });
        // Local tracing can run without an OpenTelemetry layer.
        let _ = span.set_parent(parent);

        let res = async move {
            tracing::debug!("started processing request");

            let res = self.0.call(req).await;
            let mut response = match res {
                Ok(r) => r.into_response(),
                Err(err) => {
                    if err.status().is_server_error() {
                        tracing::error!(error.message = %err, error.stack = ?err, error.kind = "Error", "error processing request");
                    }

                    err.into_response()
                },
            };

            let status = response.status();
            let span = Span::current();
            span.record("http.response.status_code", status.as_u16());
            if status.is_server_error() {
                span.record("otel.status_code", "ERROR");
                tracing::error!(%status, "finished processing request");
            } else if status.is_client_error() {
                tracing::warn!(%status, "finished processing request");
            } else {
                tracing::debug!(status = %response.status(), "finished processing request");
            }

            trace_to_headers(response.headers_mut());

            response
        }.instrument(span).await;

        Ok(res)
    }
}

fn trace_path(uri: &poem::http::Uri) -> Cow<'_, str> {
    let path = uri.path();
    match path.strip_prefix("/1/api/") {
        Some(rest) => match rest.split_once('/') {
            Some((_, suffix)) => format!("/1/api/.../{suffix}").into(),
            None => "/1/api/...".into(),
        },
        None => path.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_paths_omit_queries_and_relayer_credentials() {
        for (uri, expected) in [
            ("/health?example=value", "/health"),
            ("/1/api/example-token/rpc?example=value", "/1/api/.../rpc"),
            ("/1/api/example-token", "/1/api/..."),
        ] {
            assert_eq!(trace_path(&uri.parse().unwrap()), expected);
        }
    }
}
