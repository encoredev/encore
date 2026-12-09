//! Calling other services in the application.
//!
//! A [`ServiceClient`] targets a single service. Because
//! [`ServiceClient::new`] is `const`, you can declare clients as module-level
//! `static`s:
//!
//! ```ignore
//! use encore::clients::ServiceClient;
//!
//! static BILLING: ServiceClient = ServiceClient::new("billing");
//!
//! async fn invoices() -> anyhow::Result<Vec<Invoice>> {
//!     Ok(BILLING.get("/invoices").send().await?.error_for_status()?.json().await?)
//! }
//! ```
//!
//! Outgoing requests to application services automatically propagate the active
//! trace context and Request Context ([`crate::reqctx`]), so downstream
//! services continue the same trace and request metadata. Requests to external
//! origins never include Request Context headers. All [`ServiceClient`] instances
//! share a single connection pool, so creating a client on demand is as cheap
//! as using a `static`.
//!
//! Manual and generated service clients create one `encore.sdk` CLIENT span
//! for calls starting at a discovered origin with an active sampled parent,
//! unless the request sets `traceparent`. HTTP spans end at response headers and
//! record status codes only in the range 100–599. gRPC spans end when the RPC
//! completes or is dropped. For response streams, the span stays open until a
//! poll observes completion or a deadline, or until the stream is dropped.
//! Dropping an open stream after its deadline records an error. gRPC spans record
//! `encore.grpc.status_code` only when a valid gRPC status is received.
//!
//! SDK client spans do not identify a destination service.
//!
//! For Tower-based HTTP clients, use [`PropagateLayer`] for HTTP client spans
//! and context propagation. A manually layered `tonic` channel reports HTTP
//! outcomes; generated Encore gRPC clients emit one RPC span instead.
//!
//! Calling [`ServiceClient::new`] (or looking the service's URL up with
//! [`env::service`](crate::env::service)) declares a dependency on the
//! target service. Because Encore parses dependencies statically from source code,
//! pass the service name as a string literal, call the function directly
//! (rather than through a function pointer), and make the call inside a
//! service.
//!
//! # Generated clients
//!
//! When a service lists another service under `clients` in its
//! `encore.service.json`, Encore generates typed clients in
//! `encore_gen::clients` — one module per service, containing one module per
//! declared API. Each operation is a top-level function returning a call builder
//! that executes when `.await`ed:
//!
//! ```ignore
//! mod encore_gen;
//! use encore_gen::clients::catalog;
//!
//! let product = catalog::openapi::get_product("xyz").await?;
//! let users = catalog::openapi::list_users().limit(10).await?;
//! ```
//!
//! Failed calls return [`CallError`] regardless of API protocol, and `?`
//! converts it into an [`encore::Error`](crate::Error) with the same error
//! code:
//!
//! ```ignore
//! let product = match catalog::openapi::get_product("xyz").await {
//!     Ok(product) => Some(product),
//!     Err(err) if err.code == encore::ErrCode::NotFound => None,
//!     Err(err) => return Err(err.into()),
//! };
//! ```
//!
//! Use [`UnlessNotFound`] to turn a `NotFound` error into `Ok(None)`:
//!
//! ```ignore
//! use encore::clients::UnlessNotFound;
//!
//! let product = catalog::openapi::get_product("xyz").await.unless_not_found()?;
//! ```
//!
//! For APIs that require a `Future` directly (such as `tokio::spawn` or
//! `join_all`), call `.into_future()`. The resulting future captures the
//! caller's trace and Request Context just like an awaited call:
//!
//! ```ignore
//! use std::future::IntoFuture;
//!
//! let product = tokio::spawn(catalog::openapi::get_product("xyz").into_future());
//! ```
//!
//! Individual calls can override timeouts and headers, and each API module
//! provides a `Client` for sharing default settings across calls:
//!
//! ```ignore
//! let product = catalog::openapi::get_product("xyz")
//!     .timeout(Duration::from_secs(2))
//!     .await?;
//! let storefront = catalog::storefront::Client::new().header("x-tenant", "a");
//! ```
//!
//! Generated HTTP/OpenAPI/GraphQL clients use the same shared connection pool
//! and context propagation as [`ServiceClient`]. Generated gRPC clients ([`Unary`],
//! [`ServerStreaming`], [`ClientStreaming`], and [`BidiStreaming`]) speak gRPC
//! over HTTP/2 via `tonic`, sharing one channel per base URL — using cleartext
//! HTTP/2 (`h2c`) for `http://` URLs and TLS (trusting system roots or
//! `SSL_CERT_FILE`) for `https://` URLs.
//!
//! For gRPC calls, a timeout acts as an end-to-end deadline covering
//! connecting and every message on a stream. Bidirectional streams resolve
//! immediately without waiting for server headers so the server can read an
//! initial client message first. Decoded protobuf messages preserve unknown
//! fields from newer schemas when re-encoded, and gRPC error details are
//! exposed on [`CallError::grpc_details`]. Because a generated `Client` only
//! holds settings, constructing one per call is free and requires no cleanup.
//!
//! # Tests
//!
//! In unit tests under `encore test`, peer services are not started. Every
//! service still has a placeholder base URL so clients can be constructed, but
//! calls return `501 Not Implemented` identifying the service and path; mock
//! downstream calls in unit tests (or use [system tests](crate::testing::system)).

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{OnceLock, RwLock};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use encore_sdk_core::telemetry::{Span as SdkSpan, SpanContextExt, scope};
use encore_telemetry::semconv::attr;
use http::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LANGUAGE, CONTENT_LENGTH, CONTENT_LOCATION,
    CONTENT_TYPE, COOKIE, HeaderName, HeaderValue, LOCATION, PROXY_AUTHORIZATION, WWW_AUTHENTICATE,
};
use http::{HeaderMap, Method, StatusCode};
use serde::Serialize;

use crate::opentelemetry::trace::{
    Span as _, SpanBuilder, SpanContext, SpanKind, Status, TraceContextExt, Tracer as _,
};
use crate::opentelemetry::{Context, KeyValue};

/// Re-export of `reqwest` for working with [`ServiceClient`] request and response types.
pub use reqwest;

#[doc(hidden)]
pub mod generated;

pub use generated::{
    BidiStreaming, CallError, ClientStreaming, GraphQlSubscription, ResponseInfo, ServerStreaming,
    Stream, Streaming, Unary, UnlessNotFound,
};

/// The base URL of `service`, as [`crate::env::service`] gives it, and `None`
/// where that panics.
fn lookup(service: &str) -> Option<&'static str> {
    crate::env::find_service(service).map(|s| s.url.as_str())
}

/// Formats the error message for an unknown or unconfigured service.
pub(crate) fn unknown_service(service: &str) -> String {
    format!("encore: no base URL configured for service {service:?}")
}

/// HTTP client for calling another service in the application, created with
/// [`ServiceClient::new`].
#[derive(Debug)]
pub struct ServiceClient {
    service: &'static str,
    base: OnceLock<&'static str>,
}

impl ServiceClient {
    /// Creates a client for calling `service`.
    ///
    /// Requests accept paths relative to the service's base URL and
    /// automatically propagate the active trace and Request Context. This
    /// function is `const` so it can initialize a module-level `static`; the
    /// service URL is resolved on first use.
    ///
    /// Like [`crate::env::service`], calling `ServiceClient::new` records a
    /// static dependency on `service`, so pass the service name as a string
    /// literal and call `ServiceClient::new` directly inside a service.
    ///
    /// ```ignore
    /// use encore::clients::ServiceClient;
    ///
    /// static ORDERS: ServiceClient = ServiceClient::new("orders");
    /// ```
    pub const fn new(service: &'static str) -> Self {
        Self {
            service,
            base: OnceLock::new(),
        }
    }

    /// Returns the service's base URL without a trailing slash.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as [`crate::env::service`].
    pub fn base_url(&self) -> &'static str {
        self.try_base_url()
            .unwrap_or_else(|| panic!("{}", unknown_service(self.service)))
    }

    /// The service's base URL, as [`ServiceClient::base_url`] returns it, and `None`
    /// where that panics.
    pub(crate) fn try_base_url(&self) -> Option<&'static str> {
        if let Some(base) = self.base.get() {
            return Some(base);
        }
        let base = lookup(self.service)?;
        Some(self.base.get_or_init(|| base))
    }

    /// The service's name.
    pub(crate) fn name(&self) -> &'static str {
        self.service
    }

    /// A `GET` request for `path`. See [`ServiceClient::request`].
    pub fn get(&self, path: &str) -> RequestBuilder {
        self.request(Method::GET, path)
    }

    /// A `POST` request for `path`. See [`ServiceClient::request`].
    pub fn post(&self, path: &str) -> RequestBuilder {
        self.request(Method::POST, path)
    }

    /// A `PUT` request for `path`. See [`ServiceClient::request`].
    pub fn put(&self, path: &str) -> RequestBuilder {
        self.request(Method::PUT, path)
    }

    /// A `PATCH` request for `path`. See [`ServiceClient::request`].
    pub fn patch(&self, path: &str) -> RequestBuilder {
        self.request(Method::PATCH, path)
    }

    /// A `DELETE` request for `path`. See [`ServiceClient::request`].
    pub fn delete(&self, path: &str) -> RequestBuilder {
        self.request(Method::DELETE, path)
    }

    /// A `HEAD` request for `path`. See [`ServiceClient::request`].
    pub fn head(&self, path: &str) -> RequestBuilder {
        self.request(Method::HEAD, path)
    }

    /// Starts a request with `method` and `path`.
    ///
    /// Relative paths are joined to the service's base URL with a single `/`
    /// (so `/invoices` and `invoices` are equivalent). Absolute URLs with a
    /// scheme are used as-is.
    ///
    /// # Panics
    ///
    /// Panics under the same conditions as [`crate::env::service`].
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        // Looked up for an absolute URL too: the lookup is what records the
        // service's origin, and what fails for an unknown service.
        let base = self.base_url();
        if has_scheme(path) {
            request_to(method, path.to_string())
        } else {
            let url = format!("{base}/{}", path.trim_start_matches('/'));
            request_to(method, url)
        }
    }
}

/// A request for absolute `url`, sent as a [`ServiceClient`]'s are, for one that
/// has looked its service up already, or tried to.
pub(crate) fn request_to(method: Method, url: String) -> RequestBuilder {
    RequestBuilder {
        inner: shared().request(method, url),
    }
}

/// Whether `path` is an absolute URL: it starts with a scheme.
fn has_scheme(path: &str) -> bool {
    let Some((scheme, _)) = path.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Builder for an HTTP request sent by [`ServiceClient`], wrapping
/// [`reqwest::RequestBuilder`] with Encore context propagation.
#[derive(Debug)]
#[must_use = "a request is not sent until `.send()` is called"]
pub struct RequestBuilder {
    inner: reqwest::RequestBuilder,
}

impl RequestBuilder {
    /// Adds a header.
    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.map(|b| b.header(key, value))
    }

    /// Adds headers.
    pub fn headers(self, headers: HeaderMap) -> Self {
        self.map(|b| b.headers(headers))
    }

    /// Adds query parameters, as reqwest's
    /// [`query`](reqwest::RequestBuilder::query) does.
    pub fn query<T: Serialize + ?Sized>(self, query: &T) -> Self {
        self.map(|b| b.query(query))
    }

    /// Sends `json` as the body, as JSON.
    pub fn json<T: Serialize + ?Sized>(self, json: &T) -> Self {
        self.map(|b| b.json(json))
    }

    /// Sends `form` as the body, URL-encoded.
    pub fn form<T: Serialize + ?Sized>(self, form: &T) -> Self {
        self.map(|b| b.form(form))
    }

    /// Sends `body` as the body.
    pub fn body<T: Into<reqwest::Body>>(self, body: T) -> Self {
        self.map(|b| b.body(body))
    }

    /// Sets a per-request timeout applied to the initial request and each
    /// redirect.
    pub fn timeout(self, timeout: Duration) -> Self {
        self.map(|b| b.timeout(timeout))
    }

    /// Adds a bearer token `Authorization` header.
    pub fn bearer_auth<T: std::fmt::Display>(self, token: T) -> Self {
        self.map(|b| b.bearer_auth(token))
    }

    /// Adds a basic `Authorization` header.
    pub fn basic_auth<U: std::fmt::Display, P: std::fmt::Display>(
        self,
        username: U,
        password: Option<P>,
    ) -> Self {
        self.map(|b| b.basic_auth(username, password))
    }

    /// Applies a custom transformation to the underlying
    /// [`reqwest::RequestBuilder`] for options not directly exposed here.
    pub fn map(self, f: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder) -> Self {
        RequestBuilder {
            inner: f(self.inner),
        }
    }

    /// Sends the request, propagating the active trace and Request Context
    /// when targeting an application service (and stripping Request Context
    /// headers otherwise).
    ///
    /// Context is taken from the polling context (such as via
    /// `.send().with_context(cx)`) if it contains a trace or Request Context;
    /// otherwise it falls back to the context active when `send` was called so
    /// spawned futures preserve the caller's context.
    ///
    /// Follows up to 10 redirects, re-evaluating context propagation for each
    /// hop so redirects to external origins never receive Request Context
    /// headers. Following the Fetch specification, 301/302 converts `POST` to
    /// `GET`, 303 converts any method other than `GET`/`HEAD` to `GET`, and
    /// 307/308 preserves the method and body. After 10 redirects, or if a
    /// redirect requires re-sending a streamed body, the redirect response is
    /// returned as-is.
    pub fn send(self) -> impl Future<Output = Result<reqwest::Response, reqwest::Error>> {
        let called_in = Context::current();
        let request = self.inner.build().map(say_empty_length);
        async move {
            let polled_in = Context::current();
            let cx = if carries_context(&polled_in) {
                polled_in
            } else {
                called_in
            };
            let request = request?;
            let origin = origin_of(request.url());
            let mut span = client_span(
                &cx,
                origin.as_ref(),
                request.headers().contains_key(TRACEPARENT),
                || http_span_builder(request.method()),
            );
            let child = span.as_ref().map(|span| span.span_context());
            let response = follow_redirects(&cx, request, child).await;
            end_http_span(
                &mut span,
                response.as_ref().ok().map(reqwest::Response::status),
            );
            response
        }
    }
}

/// How many redirects a request follows, as reqwest's default policy.
const MAX_REDIRECTS: usize = 10;

/// The headers that describe a body, which a redirect dropping it drops too,
/// as fetch does.
const BODY_HEADERS: [HeaderName; 5] = [
    CONTENT_TYPE,
    CONTENT_LENGTH,
    CONTENT_ENCODING,
    CONTENT_LANGUAGE,
    CONTENT_LOCATION,
];

/// The headers a redirect to another origin drops, as reqwest's does.
const CREDENTIAL_HEADERS: [HeaderName; 4] =
    [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION, WWW_AUTHENTICATE];

/// Sends `request`, and the requests the redirects it is answered with ask
/// for, each prepared for its own URL in `cx`.
async fn follow_redirects(
    cx: &Context,
    mut request: reqwest::Request,
    child: Option<&SpanContext>,
) -> Result<reqwest::Response, reqwest::Error> {
    let client = shared();
    let mut redirects = 0;
    loop {
        let origin = origin_of(request.url());
        let internal = is_service(origin.as_ref());
        prepare(cx, internal, request.headers_mut());
        let again = request.try_clone();
        let method = request.method().clone();
        let headers = request.headers().clone();
        let timeout = request.timeout().copied();
        // Keep the baseline headers for redirects; send the child only to services.
        if let Some(child) = child.filter(|_| internal) {
            inject_trace(child, request.headers_mut());
        }
        let response = client.execute(request).await?;
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|l| l.to_str().ok())
            .and_then(|l| response.url().join(l).ok());
        let Some(location) = location else {
            return Ok(response);
        };
        if redirects == MAX_REDIRECTS {
            return Ok(response);
        }
        // As fetch does: a 301 or 302 turns only a POST into a GET, and a
        // 303 anything but a HEAD; the others keep the method and body.
        let to_get = match response.status() {
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
            StatusCode::SEE_OTHER => method != Method::GET && method != Method::HEAD,
            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT => false,
            _ => return Ok(response),
        };
        let mut next = if to_get {
            // Without the body, so a streamed one is no obstacle.
            let mut next = reqwest::Request::new(Method::GET, location.clone());
            *next.headers_mut() = headers;
            *next.timeout_mut() = timeout;
            for name in BODY_HEADERS {
                next.headers_mut().remove(name);
            }
            next
        } else {
            match again {
                Some(next) => next,
                // A streamed body cannot be sent again.
                None => return Ok(response),
            }
        };
        if origin_of(&location) != origin {
            for name in CREDENTIAL_HEADERS {
                next.headers_mut().remove(name);
            }
        }
        *next.url_mut() = location;
        request = next;
        redirects += 1;
    }
}

/// The reqwest client every [`ServiceClient`] sends with: one, so they share its
/// connections. It follows no redirects itself: [`follow_redirects`] does,
/// preparing each.
fn shared() -> &'static reqwest::Client {
    static SHARED: OnceLock<reqwest::Client> = OnceLock::new();
    SHARED.get_or_init(|| {
        let core = crate::runtime::core();
        let mut builder = reqwest::Client::builder()
            // The core's TLS, as its own HTTP clients have: the system's
            // roots, which honour `SSL_CERT_FILE`, as the gRPC clients'.
            .tls_backend_preconfigured(encore_sdk_core::tls::http_client_config())
            .redirect(reqwest::redirect::Policy::none());
        // A system test's process has a Tokio runtime for each test, and one
        // for each fixture it builds, which ends with it. A connection is
        // driven by the runtime it was opened in, so one kept for the next
        // call would be dead by the time another test took it up: there
        // none is kept.
        if core.system_test().is_some() {
            builder = builder.pool_max_idle_per_host(0);
        }
        builder
            .build()
            .expect("encore: building the HTTP client for service calls")
    })
}

/// Tower [`Layer`](tower_layer::Layer) for services returning [`http::Response`].
///
/// Propagates the active trace and Request Context to application services and
/// strips Request Context headers for other origins. For requests to application
/// services with a sampled parent and no explicit `traceparent`, it creates an
/// HTTP client span and propagates that span's trace context.
///
/// The layer wraps the inner future without changing the response or error.
/// The span ends at response headers, a transport error, or on drop. A dropped
/// future records no HTTP status. On a manually layered `tonic` channel, the
/// span reports HTTP status, not gRPC status, and does not wait for trailers.
///
/// Use this with `hyper-util`, `tonic` channels, or any Tower HTTP client:
///
/// ```ignore
/// use encore::{clients, env};
///
/// let base = env::service("search").url.as_str();
/// let channel = tonic::transport::Endpoint::from_static(base).connect_lazy();
/// let search = SearchClient::with_origin(
///     tower::ServiceBuilder::new().layer(clients::PropagateLayer).service(channel),
///     base.parse()?,
/// );
/// ```
///
/// A request is treated as targeting an application service if its URI matches
/// the origin of a service's URL ([`crate::env::service`]; requests without an explicit
/// origin, such as a `tonic` client not constructed with `with_origin`, are
/// not). This layer does not follow redirects itself; place redirect middleware
/// outside it so each redirected request is prepared individually.
#[derive(Debug, Clone, Copy, Default)]
pub struct PropagateLayer;

impl<S> tower_layer::Layer<S> for PropagateLayer {
    type Service = Propagate<S>;

    fn layer(&self, inner: S) -> Propagate<S> {
        Propagate { inner }
    }
}

/// Tower service produced by [`PropagateLayer`].
#[derive(Debug, Clone)]
pub struct Propagate<S> {
    inner: S,
}

impl<S, B, R> tower_service::Service<http::Request<B>> for Propagate<S>
where
    S: tower_service::Service<http::Request<B>, Response = http::Response<R>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = PropagateFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<B>) -> Self::Future {
        let origin = origin_of_uri(request.uri());
        let cx = Context::current();
        let span = client_span(
            &cx,
            origin.as_ref(),
            request.headers().contains_key(TRACEPARENT),
            || http_span_builder(request.method()),
        );
        if let Some(span) = &span {
            inject_trace(span.span_context(), request.headers_mut());
        }
        prepare(&cx, is_service(origin.as_ref()), request.headers_mut());
        PropagateFuture {
            inner: Box::pin(self.inner.call(request)),
            span,
        }
    }
}

/// Response future of [`Propagate`].
#[doc(hidden)]
pub struct PropagateFuture<F> {
    inner: Pin<Box<F>>,
    span: Option<SdkSpan>,
}

impl<F, R, E> Future for PropagateFuture<F>
where
    F: Future<Output = Result<http::Response<R>, E>>,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let response = std::task::ready!(this.inner.as_mut().poll(cx));
        end_http_span(
            &mut this.span,
            response.as_ref().ok().map(http::Response::status),
        );
        Poll::Ready(response)
    }
}

/// A URL's scheme, host and port, with the scheme's default port when it
/// has none.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

fn origin_of(url: &reqwest::Url) -> Option<Origin> {
    Some(Origin {
        scheme: url.scheme().to_ascii_lowercase(),
        host: url.host_str()?.to_ascii_lowercase(),
        port: url.port_or_known_default(),
    })
}

fn origin_of_uri(uri: &http::Uri) -> Option<Origin> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let port = uri.port_u16().or(match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    });
    Some(Origin {
        host: uri.host()?.to_ascii_lowercase(),
        scheme,
        port,
    })
}

/// The origins of the base URLs [`lookup`] has returned: where the app's
/// services are reached. Every service URL is the egress endpoint's, or
/// locally the run proxy's, plus the service's path; nothing else is served
/// at either.
static ORIGINS: RwLock<Option<HashSet<Origin>>> = RwLock::new(None);

/// Records the origin of `base`, a service's base URL.
pub(crate) fn register(base: &str) {
    let Some(origin) = reqwest::Url::parse(base).ok().and_then(|u| origin_of(&u)) else {
        return;
    };
    if is_service(Some(&origin)) {
        return;
    }
    ORIGINS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(origin);
}

/// Whether `origin` is one of the app's services'.
fn is_service(origin: Option<&Origin>) -> bool {
    origin.is_some_and(|origin| {
        ORIGINS
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|o| o.contains(origin))
    })
}

fn http_span_builder(method: &Method) -> SpanBuilder {
    let method = crate::telemetry::http::method_attribute(method.as_str());
    SpanBuilder::from_name(if method == "_OTHER" { "HTTP" } else { method })
        .with_attributes([KeyValue::new(attr::HTTP_REQUEST_METHOD, method)])
}

fn end_http_span(span: &mut Option<SdkSpan>, status: Option<StatusCode>) {
    let Some(mut span) = span.take() else { return };
    if let Some(status) = status.filter(|status| (100..=599).contains(&status.as_u16())) {
        span.set_attribute(KeyValue::new(
            attr::HTTP_RESPONSE_STATUS_CODE,
            i64::from(status.as_u16()),
        ));
    }
    if status.is_none_or(|status| status.is_client_error() || status.is_server_error()) {
        span.set_status(Status::error(""));
    }
}

/// Whether `cx` holds a trace or Request Context to send.
pub(crate) fn carries_context(cx: &Context) -> bool {
    cx.span().span_context().is_valid() || !encore_sdk_core::reqctx::Values::of(cx).is_empty()
}

const TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");
const TRACESTATE: HeaderName = HeaderName::from_static("tracestate");

/// Only sampled callers to discovered origins get an SDK child span.
fn client_span(
    cx: &Context,
    origin: Option<&Origin>,
    explicit_parent: bool,
    builder: impl FnOnce() -> SpanBuilder,
) -> Option<SdkSpan> {
    let span = cx.span();
    let sc = span.span_context();
    if explicit_parent || !sc.is_valid() || !sc.is_sampled() || !is_service(origin) {
        return None;
    }
    Some(
        crate::telemetry::tracer(scope::SDK)
            .build_with_context(builder().with_kind(SpanKind::Client), cx),
    )
}

/// Propagates active trace and Request Context headers onto `headers` when
/// `uri` targets one of the app's services (and strips stale Request Context
/// headers otherwise).
pub(crate) fn prepare_headers_for_uri(uri: &http::Uri, headers: &mut HeaderMap) {
    let origin = origin_of_uri(uri);
    prepare(&Context::current(), is_service(origin.as_ref()), headers);
}

/// Sets the trace and Request Context of `cx` on an outbound request:
/// drops the Request Context headers it carried, then, when it is for one of
/// the app's services, sets the context's fields and, unless it carries one,
/// the W3C trace context of its span, whose `tracestate` carries Encore's
/// mark.
fn prepare(cx: &Context, internal: bool, headers: &mut HeaderMap) {
    if !internal {
        let stale: Vec<HeaderName> = headers
            .keys()
            .filter(|name| encore_telemetry::propagation::is_context_header(name.as_str()))
            .cloned()
            .collect();
        for name in stale {
            headers.remove(name);
        }
        return;
    }
    // In a system test a call carries the test, where `cx` does not. One
    // whose test cannot be told panics, rather than go out as no test's.
    let cx = &crate::testing::outgoing(cx);
    crate::reqctx::inject(cx, headers);
    if headers.contains_key(TRACEPARENT) {
        return;
    }
    inject_trace(cx.span().span_context(), headers);
}

fn inject_trace(sc: &SpanContext, headers: &mut HeaderMap) {
    if !sc.is_valid() {
        return;
    }
    if let Ok(value) = HeaderValue::from_str(&sc.to_traceparent()) {
        headers.insert(TRACEPARENT, value);
    }
    // A tracestate the request carried belongs to another trace's
    // traceparent: the span's own, with Encore's mark, replaces it.
    headers.remove(TRACESTATE);
    let state = sc.trace_state().header();
    if !state.is_empty()
        && let Ok(value) = HeaderValue::from_str(&state)
    {
        headers.insert(TRACESTATE, value);
    }
}

/// `request`, with a `Content-Length: 0` when it is a POST, PUT or PATCH with
/// an empty body or none. Over HTTP/1.1 hyper writes an empty body with
/// neither a length nor chunked encoding, and a front end that wants one,
/// such as Google's in front of Cloud Run, refuses that with a 411.
fn say_empty_length(mut request: reqwest::Request) -> reqwest::Request {
    let has_payload = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH
    );
    let empty = request
        .body()
        .is_none_or(|b| b.as_bytes().is_some_and(<[u8]>::is_empty));
    if has_payload && empty {
        request
            .headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_urls_are_told_from_paths() {
        for url in ["http://x/y", "https://x", "h2c+x://y"] {
            assert!(has_scheme(url), "{url}");
        }
        for path in ["/x", "x", "x/y:z", "", "1a:b", "/a:b"] {
            assert!(!has_scheme(path), "{path}");
        }
    }

    #[test]
    fn origins_have_the_schemes_default_port() {
        let url = |s: &str| origin_of(&reqwest::Url::parse(s).unwrap());
        let uri = |s: &str| origin_of_uri(&s.parse().unwrap());
        assert_eq!(url("http://LocalHost/x"), url("http://localhost:80/y"));
        assert_eq!(url("https://egress"), uri("HTTPS://egress:443/a"));
        assert_eq!(url("http://[::1]:9000/a"), uri("http://[::1]:9000"));
        assert_ne!(url("http://localhost:4000"), url("http://localhost:4001"));
        assert_eq!(uri("/package.Service/Method"), None);
    }
}
