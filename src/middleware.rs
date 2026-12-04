//! Middleware for enriching API errors with request context.
//!
//! This module provides a middleware layer and global hook system for automatically
//! enriching errors with request-specific metadata like URIs, methods, headers, etc.

use crate::ApiErrorBuilder;
use axum::{
    extract::Request,
    http::{HeaderMap, Method, Uri},
    response::Response,
};
use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tower::{Layer, Service};

thread_local! {
    static ENRICHMENT_CONTEXT: RefCell<Option<Arc<EnrichmentContext>>> = const { RefCell::new(None) };
}

/// Request information snapshot available to the error enricher.
///
/// This struct contains request metadata that can be used to enrich errors.
///
/// # Example
///
/// ```rust
/// use axum_anyhow::{ApiErrorBuilder, ErrorInterceptorLayer, RequestSnapshot};
/// use serde_json::json;
///
/// fn add_request_info(builder: ApiErrorBuilder, req: &RequestSnapshot) -> ApiErrorBuilder {
///     builder.meta(json!({ "method": req.method().as_str(), "uri": req.uri().to_string() }))
/// }
///
/// let layer = ErrorInterceptorLayer::new(add_request_info);
/// ```
#[derive(Clone, Debug)]
pub struct RequestSnapshot {
    /// The HTTP method of the request
    method: Method,
    /// The URI of the request
    uri: Uri,
    /// The HTTP headers of the request
    headers: HeaderMap,
}

impl RequestSnapshot {
    /// Returns a reference to the HTTP method of the request.
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Returns a reference to the URI of the request.
    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    /// Returns a reference to the HTTP headers of the request.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Creates a `RequestSnapshot` from an Axum `Request`.
    ///
    /// Extracts the method, URI, headers, and extensions from the request.
    pub fn from_request(request: &Request) -> Self {
        Self {
            method: request.method().clone(),
            uri: request.uri().clone(),
            headers: request.headers().clone(),
        }
    }
}

/// Type alias for the error enricher function.
type ErrorEnricher =
    Arc<dyn Fn(ApiErrorBuilder, &RequestSnapshot) -> ApiErrorBuilder + Send + Sync + 'static>;

/// Context for enriching errors with request information.
///
/// This struct combines the request context with the enricher callback,
/// making it easier to pass both pieces of data together through the middleware.
pub(crate) struct EnrichmentContext {
    request: RequestSnapshot,
    enricher: ErrorEnricher,
}

impl EnrichmentContext {
    /// Creates a new `EnrichmentContext` with the given context and enricher.
    fn new(request: RequestSnapshot, enricher: ErrorEnricher) -> Self {
        Self { request, enricher }
    }

    /// Runs `f` with `context` installed as the current thread's enrichment context,
    /// restoring the previous context afterwards, even if `f` panics.
    ///
    /// Many requests share a thread, so the context must only be installed while one
    /// request's future is being polled.
    fn scope<R>(context: &Arc<Self>, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<Arc<EnrichmentContext>>);

        impl Drop for Restore {
            fn drop(&mut self) {
                ENRICHMENT_CONTEXT.set(self.0.take());
            }
        }

        let _restore = Restore(ENRICHMENT_CONTEXT.replace(Some(context.clone())));
        f()
    }

    /// Applies the enricher to the given builder.
    fn apply(&self, builder: ApiErrorBuilder) -> ApiErrorBuilder {
        (self.enricher)(builder, &self.request)
    }

    /// Invokes the error enricher if one is set and request context is available.
    ///
    /// This is called internally by `ApiErrorBuilder::build()`.
    pub(crate) fn invoke(builder: ApiErrorBuilder) -> ApiErrorBuilder {
        ENRICHMENT_CONTEXT.with_borrow(|data| match data {
            Some(enrichment_ctx) => enrichment_ctx.apply(builder),
            None => builder,
        })
    }
}

/// Service that captures request context and makes it available for error enrichment.
pub struct ErrorInterceptor<S> {
    inner: S,
    enricher: ErrorEnricher,
}

impl<S> Clone for ErrorInterceptor<S>
where
    S: Clone,
{
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            enricher: self.enricher.clone(),
        }
    }
}

impl<S> Service<Request> for ErrorInterceptor<S>
where
    S: Service<Request, Response = Response>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ErrorInterceptorFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let snapshot = RequestSnapshot::from_request(&request);
        ErrorInterceptorFuture {
            context: Arc::new(EnrichmentContext::new(snapshot, self.enricher.clone())),
            inner: Box::pin(self.inner.call(request)),
        }
    }
}

/// Future returned by [`ErrorInterceptor`] that installs the request's enrichment
/// context each time the inner future is polled.
pub struct ErrorInterceptorFuture<F> {
    context: Arc<EnrichmentContext>,
    inner: Pin<Box<F>>,
}

impl<F: Future> Future for ErrorInterceptorFuture<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        EnrichmentContext::scope(&this.context, || this.inner.as_mut().poll(cx))
    }
}

/// Middleware layer that enables error enrichment with request context.
///
/// This layer captures request information (method, URI, headers) and makes it available
/// to the error enricher callback.
///
/// # Example
///
/// ```rust
/// use axum::Router;
/// use axum_anyhow::ErrorInterceptorLayer;
/// use serde_json::json;
///
/// // Create the layer with an enricher
/// let enricher_layer = ErrorInterceptorLayer::new(|builder, ctx| {
///     builder.meta(json!({
///         "method": ctx.method().as_str(),
///         "uri": ctx.uri().to_string(),
///         "user_agent": ctx.headers()
///             .get("user-agent")
///             .and_then(|v| v.to_str().ok())
///             .unwrap_or("unknown"),
///     }))
/// });
///
/// // Apply the middleware
/// let app: Router = Router::new()
///     .layer(enricher_layer);
/// ```
#[derive(Clone)]
pub struct ErrorInterceptorLayer {
    enricher: ErrorEnricher,
}

impl ErrorInterceptorLayer {
    /// Creates a new `ErrorInterceptorLayer` with the given enricher function.
    ///
    /// The enricher will be called for every error created during request handling,
    /// allowing you to add request-specific metadata.
    pub fn new<F>(enricher: F) -> Self
    where
        F: Fn(ApiErrorBuilder, &RequestSnapshot) -> ApiErrorBuilder + Send + Sync + 'static,
    {
        Self {
            enricher: Arc::new(enricher),
        }
    }
}

impl<S> Layer<S> for ErrorInterceptorLayer {
    type Service = ErrorInterceptor<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ErrorInterceptor {
            inner,
            enricher: self.enricher.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::StatusCode, routing::get, Router};
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use serial_test::serial;

    fn uri_enricher() -> ErrorEnricher {
        Arc::new(|builder: ApiErrorBuilder, req: &RequestSnapshot| {
            builder.meta(json!({
                "method": req.method().as_str(),
                "uri": req.uri().to_string(),
            }))
        })
    }

    fn context_for(method: Method, uri: &str) -> Arc<EnrichmentContext> {
        let snapshot = RequestSnapshot {
            method,
            uri: uri.parse().unwrap(),
            headers: HeaderMap::default(),
        };
        Arc::new(EnrichmentContext::new(snapshot, uri_enricher()))
    }

    fn build_not_found() -> crate::ApiError {
        crate::ApiError::builder()
            .status(StatusCode::NOT_FOUND)
            .title("Not Found")
            .build()
    }

    #[test]
    #[serial]
    fn test_error_enricher() {
        let error = EnrichmentContext::scope(&context_for(Method::GET, "/test"), build_not_found);

        let meta = error.meta().unwrap();
        assert_eq!(meta["method"], "GET");
        assert_eq!(meta["uri"], "/test");
    }

    #[test]
    #[serial]
    fn test_enricher_without_context() {
        assert!(build_not_found().meta().is_none());
    }

    #[test]
    #[serial]
    fn test_scope_restores_previous_context() {
        let outer = context_for(Method::GET, "/outer");
        let inner = context_for(Method::POST, "/inner");

        EnrichmentContext::scope(&outer, || {
            EnrichmentContext::scope(&inner, || {});
            assert_eq!(build_not_found().meta().unwrap()["uri"], "/outer");
        });

        assert!(build_not_found().meta().is_none());
    }

    #[test]
    #[serial]
    fn test_scope_restores_previous_context_on_panic() {
        let result = std::panic::catch_unwind(|| {
            EnrichmentContext::scope(&context_for(Method::GET, "/panics"), || panic!("boom"));
        });

        assert!(result.is_err());
        assert!(build_not_found().meta().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn test_concurrent_requests_keep_their_own_context() {
        async fn fails_after_yielding() -> crate::ApiResult<()> {
            tokio::task::yield_now().await;
            Err(build_not_found())
        }

        async fn succeeds_after_yielding() -> crate::ApiResult<()> {
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            Ok(())
        }

        let app = Router::new()
            .route("/fails", get(fails_after_yielding))
            .route("/succeeds", get(succeeds_after_yielding))
            .layer(ErrorInterceptorLayer::new(|builder, req| {
                builder.meta(json!({ "uri": req.uri().to_string() }))
            }));
        let request = |uri| axum::http::Request::get(uri).body(Body::empty()).unwrap();

        let (failed, _) = tokio::join!(
            app.clone().call(request("/fails")),
            app.clone().call(request("/succeeds")),
        );

        let body = failed.unwrap().into_body().collect().await.unwrap();
        let json: Value = serde_json::from_slice(&body.to_bytes()).unwrap();
        assert_eq!(json["meta"]["uri"], "/fails");
    }
}
