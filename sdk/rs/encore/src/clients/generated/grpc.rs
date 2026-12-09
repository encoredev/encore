//! Call types for generated gRPC service clients, backed by pooled `tonic`
//! channels (one per base URL).
//!
//! Calls speak gRPC over HTTP/2: cleartext HTTP/2 (`h2c` with prior knowledge)
//! for `http://` base URLs, and TLS (ALPN `h2`, trusting system roots or
//! `SSL_CERT_FILE`) for `https://` base URLs.
//!
//! Call timeouts are propagated as `grpc-timeout` deadlines and enforced across
//! the entire call, including connection establishment and reading every
//! message on a stream. Connection attempts also time out after
//! [`CONNECT_TIMEOUT`] even when no call timeout is set.
//!
//! Connection failures (refused, reset, dropped, or non-HTTP/2 peers) return
//! [`ErrCode::Unavailable`]. Non-gRPC HTTP responses (such as a proxy
//! `502 Bad Gateway`) are mapped to the standard gRPC error code for their HTTP
//! status and preserve that status. Decoded `google.rpc.Status` details from
//! the service are exposed in [`CallError::grpc_details`].

use std::collections::HashMap;
use std::fmt;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use encore_sdk_core::telemetry::Span as SdkSpan;
use encore_telemetry::semconv::attr;
use futures_core::Stream;
use http_body::Body as _;
use tonic::body::Body;
use tonic::client::Grpc;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::metadata::MetadataMap;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic_prost::ProstCodec;
use tower_service::Service;

use crate::opentelemetry::trace::{FutureExt as _, Span as _, SpanBuilder, Status};
use crate::opentelemetry::{Context as OtelContext, KeyValue};

use super::{CallError, ResponseHandle, Settings, base_url_of, invalid_header};
use crate::ErrCode;
use crate::clients;

/// A call's future.
type Sending<'c, T> = Pin<Box<dyn Future<Output = Result<T, CallError>> + Send + 'c>>;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Maximum duration for establishing a TCP connection and completing the TLS
/// handshake to a gRPC service.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How many channels are kept, each for a base URL: past it, the one used
/// longest ago is dropped.
const MAX_CHANNELS: usize = 64;

/// How long a channel no call has used is kept.
const IDLE_CHANNEL: Duration = Duration::from_secs(5 * 60);

/// How much of an answer that is not gRPC's is read for its message.
const MAX_ERROR_BODY: usize = 4096;

/// What every kind of call holds: where it goes, and its settings.
struct Call<'c> {
    service: &'c clients::ServiceClient,
    client: &'c Settings,
    settings: Settings,
    path: &'static str,
}

/// A call ready to send.
struct Prepared<T> {
    /// The channel it goes over.
    grpc: Grpc<Watched>,
    /// The request it sends its message or messages in.
    request: tonic::Request<T>,
    /// When it times out.
    deadline: Option<Instant>,
    /// What it has heard from the service.
    heard: Arc<Heard>,
    /// Ends on completion or drop.
    span: Option<SdkSpan>,
}

impl Call<'_> {
    /// The call, sending `message`.
    fn prepare<T>(&self, message: T) -> Result<Prepared<T>, CallError> {
        let settings = self.settings.under(self.client);
        let heard = Arc::new(Heard {
            response_info: settings.response_info.clone(),
            ..Heard::default()
        });
        let base = base_url_of(self.service, &settings)?;
        let origin: http::Uri = base.parse().map_err(|e| invalid_base(base, e))?;
        let grpc = grpc(base, origin.clone(), &heard)?;
        let mut metadata = metadata(&settings.headers)?;
        let span = clients::client_span(
            &OtelContext::current(),
            clients::origin_of_uri(&origin).as_ref(),
            metadata.contains_key(clients::TRACEPARENT.as_str()),
            || span_builder(self.path),
        );
        if let Some(span) = &span {
            let mut headers = metadata.into_headers();
            clients::inject_trace(span.span_context(), &mut headers);
            metadata = MetadataMap::from_headers(headers);
        }
        let mut request =
            tonic::Request::from_parts(metadata, tonic::Extensions::default(), message);
        let deadline = deadline(&mut request, settings.limit());
        Ok(Prepared {
            grpc,
            request,
            deadline,
            heard,
            span,
        })
    }

    fn path(&self) -> PathAndQuery {
        PathAndQuery::from_static(self.path)
    }
}

/// Bounded protobuf identifiers from the static operation, not the URI.
fn span_builder(path: &'static str) -> SpanBuilder {
    fn ident(s: &str) -> bool {
        let mut bytes = s.bytes();
        let letter = |b: u8| b.is_ascii_alphabetic() || b == b'_';
        bytes.next().is_some_and(letter) && bytes.all(|b| letter(b) || b.is_ascii_digit())
    }
    let Some((service, method)) = path
        .strip_prefix('/')
        .and_then(|p| p.split_once('/'))
        .filter(|(service, method)| {
            service.len() <= 128
                && method.len() <= 128
                && service.split('.').all(ident)
                && ident(method)
        })
    else {
        return SpanBuilder::from_name("gRPC");
    };
    SpanBuilder::from_name(format!("{service}/{method}"))
}

/// The metadata a call with `headers` sends: each a header, but for one
/// whose name ends in `-bin`, binary metadata, whose value must be base64,
/// as gRPC sends it. A header replaces one of the same name before it.
fn metadata(headers: &[(String, String)]) -> Result<MetadataMap, CallError> {
    let mut map = http::HeaderMap::new();
    for (name, value) in headers {
        let key = http::HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes())
            .map_err(|e| invalid_header(name, e))?;
        let value = http::HeaderValue::from_str(value).map_err(|e| invalid_header(name, e))?;
        map.insert(key, value);
    }
    let metadata = MetadataMap::from_headers(map);
    for (name, _) in headers {
        let name = name.to_ascii_lowercase();
        if !name.ends_with("-bin") {
            continue;
        }
        if let Some(Err(err)) = metadata.get_bin(name.as_str()).map(|v| v.to_bytes()) {
            return Err(invalid_header(
                &name,
                format_args!("binary metadata is sent base64-encoded: {err}"),
            ));
        }
    }
    Ok(metadata)
}

/// The client calls to `base` go over: the channel for `base`, which tells
/// the app's services from others by its origin, noting what the call hears
/// in `heard`.
fn grpc(base: &str, origin: http::Uri, heard: &Arc<Heard>) -> Result<Grpc<Watched>, CallError> {
    static CHANNELS: Mutex<Channels<Channel>> = Mutex::new(Channels::new());
    let channel =
        CHANNELS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(base, Instant::now(), || connect(base, &origin))?;
    Ok(Grpc::with_origin(
        Watched {
            inner: channel,
            heard: heard.clone(),
        },
        origin,
    ))
}

/// The error a base URL a call cannot be sent to is.
fn invalid_base(base: &str, err: impl fmt::Display) -> CallError {
    CallError::failed(
        ErrCode::InvalidArgument,
        format!("invalid base URL {base:?}: {err}"),
    )
}

/// The channels kept, by base URL, with when a call last used each. One that
/// no call has used for [`IDLE_CHANNEL`] is dropped, as is the one used
/// longest ago when [`MAX_CHANNELS`] are kept: a call holding it keeps it
/// until it ends.
struct Channels<C> {
    kept: Option<HashMap<String, (C, Instant)>>,
}

impl<C: Clone> Channels<C> {
    const fn new() -> Self {
        Channels { kept: None }
    }

    /// The channel for `base` at `now`: the one kept, or a new one, which
    /// `connect` makes.
    fn get(
        &mut self,
        base: &str,
        now: Instant,
        connect: impl FnOnce() -> Result<C, CallError>,
    ) -> Result<C, CallError> {
        let kept = self.kept.get_or_insert_with(HashMap::new);
        kept.retain(|_, (_, used)| now.saturating_duration_since(*used) < IDLE_CHANNEL);
        if let Some((channel, used)) = kept.get_mut(base) {
            *used = now;
            return Ok(channel.clone());
        }
        let channel = connect()?;
        if kept.len() >= MAX_CHANNELS {
            let oldest = kept
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(base, _)| base.clone());
            if let Some(oldest) = oldest {
                kept.remove(&oldest);
            }
        }
        kept.insert(base.to_string(), (channel.clone(), now));
        Ok(channel)
    }
}

/// A channel to `base`, which connects when a call first needs it: in the
/// clear to an `http://` URL, with TLS to an `https://` one.
fn connect(base: &str, origin: &http::Uri) -> Result<Channel, CallError> {
    let mut endpoint = Endpoint::from_shared(base.to_string())
        .map_err(|e| invalid_base(base, e))?
        .connect_timeout(CONNECT_TIMEOUT);
    match origin.scheme_str() {
        Some("http") => {}
        Some("https") => {
            let tls = ClientTlsConfig::new()
                .with_native_roots()
                .timeout(CONNECT_TIMEOUT);
            endpoint = endpoint.tls_config(tls).map_err(|err| {
                CallError::failed(
                    ErrCode::Unavailable,
                    format!("configuring TLS for {base}: {err}"),
                )
                .caused_by(err)
            })?;
        }
        _ => return Err(invalid_base(base, "gRPC is called at http:// or https://")),
    }
    // On the core's runtime, which outlives the one a call is made in, as
    // each test's does: the channel's worker runs there.
    let _runtime = crate::runtime::core().tokio_handle().enter();
    Ok(endpoint.connect_lazy())
}

/// What a call has heard from the service.
#[derive(Debug, Default)]
struct Heard {
    /// Whether its answer's headers arrived.
    answered: AtomicBool,
    /// Whether its gRPC status arrived, in the headers or the trailers.
    status: AtomicBool,
    /// A canonical wire status plus one; zero means unknown.
    canonical_status: AtomicU8,
    /// Optional caller-supplied sink for response status, headers, and trailers.
    response_info: Option<ResponseHandle>,
}

impl Heard {
    fn note_status(&self, headers: &http::HeaderMap, grpc: bool) {
        let mut values = headers.get_all("grpc-status").iter();
        let Some(value) = values.next() else { return };
        self.status.store(true, Ordering::Release);
        let code = if grpc && values.next().is_none() {
            match *value.as_bytes() {
                [digit @ b'0'..=b'9'] => digit - b'0' + 1,
                [b'1', digit @ b'0'..=b'6'] => digit - b'0' + 11,
                _ => 0,
            }
        } else {
            0
        };
        self.canonical_status.store(code, Ordering::Release);
    }

    fn finish(&self, span: Option<SdkSpan>, failed: bool) {
        if let Some(mut span) = span {
            let code = self.canonical_status.load(Ordering::Acquire).checked_sub(1);
            if let Some(code) = code {
                span.set_attribute(KeyValue::new(
                    attr::ENCORE_GRPC_STATUS_CODE,
                    i64::from(code),
                ));
            }
            if failed || code.is_some_and(|code| code != 0) {
                span.set_status(Status::error(""));
            }
        }
    }
}

/// The service a call goes through: its channel, with the trace and Request
/// Context, noting in `heard` what the service answers, and failing the call
/// with an answer that is not gRPC's as [`NotGrpc`].
#[derive(Clone)]
struct Watched {
    inner: Channel,
    heard: Arc<Heard>,
}

impl Service<http::Request<Body>> for Watched {
    type Response = http::Response<Body>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        // The RPC owns its span; the transport only propagates context.
        let origin = clients::origin_of_uri(request.uri());
        clients::prepare(
            &OtelContext::current(),
            clients::is_service(origin.as_ref()),
            request.headers_mut(),
        );
        let heard = self.heard.clone();
        let response = self.inner.call(request);
        Box::pin(async move {
            let response = response.await?;
            heard.answered.store(true, Ordering::Release);
            let not_grpc = NotGrpc::of(&response);
            let grpc = not_grpc.is_none();
            if let Some(info) = &heard.response_info {
                info.set_header(response.status().as_u16(), response.headers().clone());
            }
            if response.headers().contains_key("grpc-status") {
                heard.note_status(response.headers(), grpc && response.body().is_end_stream());
            } else if let Some(not_grpc) = not_grpc {
                return Err(Box::new(not_grpc.read(response.into_body()).await) as BoxError);
            }
            Ok(response.map(|body| Body::new(Trailers { body, heard, grpc })))
        })
    }
}

/// An answer's body, noting in `heard` when its trailers carry the status.
struct Trailers {
    body: Body,
    heard: Arc<Heard>,
    grpc: bool,
}

impl http_body::Body for Trailers {
    type Data = bytes::Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<bytes::Bytes>, tonic::Status>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &frame
            && let Some(trailers) = frame.trailers_ref()
        {
            if let Some(info) = &self.heard.response_info {
                info.set_trailers(trailers.clone());
            }
            self.heard.note_status(trailers, self.grpc);
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// An answer that is not gRPC's: an HTTP status other than 200 without a
/// gRPC status, as a proxy in the way answers, or a content type other than
/// gRPC's. Its code is the one gRPC gives its HTTP status.
#[derive(Debug)]
struct NotGrpc {
    status: http::StatusCode,
    content_type: String,
    code: ErrCode,
    message: String,
}

impl NotGrpc {
    /// The answer `response` is, when it is not gRPC's.
    fn of<B>(response: &http::Response<B>) -> Option<NotGrpc> {
        let status = response.status();
        let content_type = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let grpc = content_type
            .strip_prefix("application/grpc")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['+', ';']));
        if status == http::StatusCode::OK && grpc {
            return None;
        }
        // As gRPC maps an HTTP status to a code.
        let code = match status.as_u16() {
            400 => ErrCode::Internal,
            401 => ErrCode::Unauthenticated,
            403 => ErrCode::PermissionDenied,
            404 => ErrCode::Unimplemented,
            429 | 502 | 503 | 504 => ErrCode::Unavailable,
            _ => ErrCode::Unknown,
        };
        Some(NotGrpc {
            status,
            content_type,
            code,
            message: String::new(),
        })
    }

    /// The answer, its message the start of `body` when that is text.
    async fn read(mut self, mut body: Body) -> NotGrpc {
        let mut text = Vec::new();
        while text.len() < MAX_ERROR_BODY {
            match std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        text.extend_from_slice(&data);
                    }
                }
                _ => break,
            }
        }
        text.truncate(MAX_ERROR_BODY);
        self.message = self.message_for(&String::from_utf8_lossy(&text));
        self
    }

    /// The error's message, for an answer whose body starts with `text`:
    /// the text, when the answer is text.
    fn message_for(&self, text: &str) -> String {
        if self.content_type.starts_with("text/") && !text.trim().is_empty() {
            return text.trim().to_string();
        }
        let content_type = match self.content_type.as_str() {
            "" => "no content type",
            ct => ct,
        };
        format!(
            "service responded with {} ({content_type}), not gRPC",
            self.status
        )
    }

    /// The call's error.
    fn error(&self) -> CallError {
        let err = CallError::new(self.code, self.message.clone());
        if self.status.is_client_error() || self.status.is_server_error() {
            err.with_status(self.status.as_u16())
        } else {
            err
        }
    }
}

impl fmt::Display for NotGrpc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NotGrpc {}

/// The longest timeout gRPC can send: 8 digits of hours.
const MAX_TIMEOUT: Duration = Duration::from_secs(99_999_999 * 3600);

/// When a call with `timeout` times out, sent with `request` as its
/// deadline. A timeout longer than gRPC can send, or than the clock counts
/// to, is none.
fn deadline<T>(request: &mut tonic::Request<T>, timeout: Option<Duration>) -> Option<Instant> {
    let timeout = timeout.filter(|t| *t <= MAX_TIMEOUT)?;
    let deadline = Instant::now().checked_add(timeout)?;
    request.set_timeout(timeout);
    Some(deadline)
}

/// `call`, failed with `DeadlineExceeded` if it has not ended by `deadline`.
async fn within<T>(
    deadline: Option<Instant>,
    call: impl Future<Output = Result<T, CallError>>,
) -> Result<T, CallError> {
    let Some(deadline) = deadline else {
        return call.await;
    };
    tokio::time::timeout_at(deadline.into(), call)
        .await
        .unwrap_or_else(|_| Err(timed_out()))
}

/// The error of a call past its deadline.
fn timed_out() -> CallError {
    CallError::failed(ErrCode::DeadlineExceeded, "call exceeded its timeout")
}

/// `google.rpc.Status`, which gRPC sends a status's details in.
#[derive(Clone, PartialEq, prost::Message)]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<prost_types::Any>,
}

/// The error a failed call's status is, after it heard `heard`.
///
/// A status the service sent keeps its code and details, and has the HTTP
/// status Encore answers its code with. Any other, which tonic made of an
/// error of its own, or of the deadline, is no answer, and has none: past
/// the deadline it is `DeadlineExceeded`, as tonic fails a call then with
/// `Cancelled`; for want of an answer, `Unavailable`; else, as when the
/// service reset the call or its answer does not decode, the code tonic gave
/// it.
fn status_error(status: tonic::Status, deadline: Option<Instant>, heard: &Heard) -> CallError {
    if let Some(not_grpc) = find::<NotGrpc>(&status) {
        return not_grpc.error().caused_by(status);
    }
    let past_deadline = deadline.is_some_and(|d| Instant::now() >= d);
    let sent = heard.status.load(Ordering::Acquire) && std::error::Error::source(&status).is_none();
    let code = if past_deadline
        && matches!(
            status.code(),
            tonic::Code::Cancelled | tonic::Code::DeadlineExceeded
        ) {
        ErrCode::DeadlineExceeded
    } else if sent {
        code_of(status.code())
    } else if lost(&status, heard.answered.load(Ordering::Acquire)) {
        ErrCode::Unavailable
    } else {
        code_of(status.code())
    };
    let message = status.message().to_string();
    let err = if sent {
        let mut err = CallError::new(code, message);
        if let Ok(details) = <RpcStatus as prost::Message>::decode(status.details()) {
            err.grpc_details = details.details;
        }
        err
    } else {
        CallError::failed(code, message)
    };
    err.caused_by(status)
}

/// Whether a call that failed with `status`, a status tonic made, got no
/// answer: none came, or its connection was lost, but the service did not
/// reset the call's stream, which gRPC gives a code by its reason.
fn lost(status: &tonic::Status, answered: bool) -> bool {
    match find::<h2::Error>(status) {
        Some(err) if err.is_reset() && err.is_remote() => false,
        Some(err) if err.is_io() || err.is_go_away() => true,
        _ => !answered,
    }
}

/// The first error of type `E` in `status`'s sources.
fn find<E: std::error::Error + 'static>(status: &tonic::Status) -> Option<&E> {
    let mut source = std::error::Error::source(status);
    while let Some(err) = source {
        if let Some(found) = err.downcast_ref::<E>() {
            return Some(found);
        }
        source = err.source();
    }
    None
}

/// Encore's code for a gRPC status's.
fn code_of(code: tonic::Code) -> ErrCode {
    match code {
        tonic::Code::Ok | tonic::Code::Unknown => ErrCode::Unknown,
        tonic::Code::Cancelled => ErrCode::Canceled,
        tonic::Code::InvalidArgument => ErrCode::InvalidArgument,
        tonic::Code::DeadlineExceeded => ErrCode::DeadlineExceeded,
        tonic::Code::NotFound => ErrCode::NotFound,
        tonic::Code::AlreadyExists => ErrCode::AlreadyExists,
        tonic::Code::PermissionDenied => ErrCode::PermissionDenied,
        tonic::Code::ResourceExhausted => ErrCode::ResourceExhausted,
        tonic::Code::FailedPrecondition => ErrCode::FailedPrecondition,
        tonic::Code::Aborted => ErrCode::Aborted,
        tonic::Code::OutOfRange => ErrCode::OutOfRange,
        tonic::Code::Unimplemented => ErrCode::Unimplemented,
        tonic::Code::Internal => ErrCode::Internal,
        tonic::Code::Unavailable => ErrCode::Unavailable,
        tonic::Code::DataLoss => ErrCode::DataLoss,
        tonic::Code::Unauthenticated => ErrCode::Unauthenticated,
    }
}

/// Waits for the channel to take a call.
async fn ready(grpc: &mut Grpc<Watched>) -> Result<(), CallError> {
    grpc.ready().await.map_err(|err| {
        let status = tonic::Status::from_error(err);
        CallError::failed(ErrCode::Unavailable, format!("connecting: {status}")).caused_by(status)
    })
}

/// The settings methods every kind of call has.
macro_rules! settings {
    () => {
        /// Sets a deadline for this call, overriding the client's default
        /// timeout.
        ///
        /// The deadline covers connecting, waiting for headers, and reading
        /// every message on a stream, failing with
        /// [`ErrCode::DeadlineExceeded`] if exceeded.
        pub fn timeout(mut self, timeout: Duration) -> Self {
            self.call.settings = self.call.settings.timeout(timeout);
            self
        }

        /// Disables any timeout inherited from the client for this call.
        pub fn no_timeout(mut self) -> Self {
            self.call.settings = self.call.settings.no_timeout();
            self
        }

        /// Attaches a gRPC metadata header, overriding any header with the same
        /// name set on the client.
        ///
        /// Names ending in `-bin` are treated as binary metadata and expect
        /// base64-encoded values.
        pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.call.settings = self.call.settings.header(name, value);
            self
        }

        /// Captures the response's HTTP status code, headers, and trailers into `info`.
        pub fn response_info(mut self, info: &mut super::ResponseInfo) -> Self {
            self.call.settings = self.call.settings.response_info(info);
            self
        }
    };
}

/// A unary gRPC call (one request message, one response message).
#[must_use = "a call is not sent until awaited"]
pub struct Unary<'c, Req, Resp> {
    call: Call<'c>,
    message: Req,
    answer: PhantomData<fn() -> Resp>,
}

impl<'c, Req, Resp> Unary<'c, Req, Resp> {
    /// A call of `path`, `/package.Service/Method`, sending `message`.
    #[doc(hidden)]
    pub fn new(
        service: &'c clients::ServiceClient,
        client: &'c Settings,
        path: &'static str,
        message: Req,
    ) -> Self {
        Unary {
            call: Call {
                service,
                client,
                settings: Settings::new(),
                path,
            },
            message,
            answer: PhantomData,
        }
    }

    settings!();
}

impl<'c, Req, Resp> IntoFuture for Unary<'c, Req, Resp>
where
    Req: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    type Output = Result<Resp, CallError>;
    type IntoFuture = Sending<'c, Resp>;

    /// Sends the call in the context `into_future` is called in, as awaiting
    /// it does, so a call spawned still carries the context of the code that
    /// made it.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(super::sent(async move {
            let Prepared {
                mut grpc,
                request,
                deadline,
                heard,
                span,
            } = self.call.prepare(self.message)?;
            let path = self.call.path();
            let result = within(deadline, async {
                ready(&mut grpc).await?;
                let codec = ProstCodec::<Req, Resp>::default();
                grpc.unary(request, path, codec)
                    .await
                    .map(tonic::Response::into_inner)
                    .map_err(|s| status_error(s, deadline, &heard))
            })
            .await;
            heard.finish(span, result.is_err());
            result
        }))
    }
}

/// A server-streaming gRPC call (one request message, stream of responses).
#[must_use = "a call is not sent until awaited"]
pub struct ServerStreaming<'c, Req, Resp> {
    call: Call<'c>,
    message: Req,
    answer: PhantomData<fn() -> Resp>,
}

impl<'c, Req, Resp> ServerStreaming<'c, Req, Resp> {
    /// A call of `path`, `/package.Service/Method`, sending `message`.
    #[doc(hidden)]
    pub fn new(
        service: &'c clients::ServiceClient,
        client: &'c Settings,
        path: &'static str,
        message: Req,
    ) -> Self {
        ServerStreaming {
            call: Call {
                service,
                client,
                settings: Settings::new(),
                path,
            },
            message,
            answer: PhantomData,
        }
    }

    settings!();
}

impl<'c, Req, Resp> IntoFuture for ServerStreaming<'c, Req, Resp>
where
    Req: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    type Output = Result<Streaming<Resp>, CallError>;
    type IntoFuture = Sending<'c, Streaming<Resp>>;

    /// Sends the call in the context `into_future` is called in, as awaiting
    /// it does, so a call spawned still carries the context of the code that
    /// made it.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(super::sent(async move {
            let Prepared {
                mut grpc,
                request,
                deadline,
                heard,
                span,
            } = self.call.prepare(self.message)?;
            let path = self.call.path();
            let result = within(deadline, async {
                ready(&mut grpc).await?;
                let codec = ProstCodec::<Req, Resp>::default();
                grpc.server_streaming(request, path, codec)
                    .await
                    .map_err(|s| status_error(s, deadline, &heard))
            })
            .await;
            match result {
                Ok(response) => Ok(Streaming::new(
                    State::Open(Box::new(response.into_inner())),
                    deadline,
                    heard,
                    span,
                )),
                Err(err) => {
                    heard.finish(span, true);
                    Err(err)
                }
            }
        }))
    }
}

/// A client-streaming gRPC call (stream of requests, one response message).
#[must_use = "a call is not sent until awaited"]
pub struct ClientStreaming<'c, S, Resp> {
    call: Call<'c>,
    messages: S,
    answer: PhantomData<fn() -> Resp>,
}

impl<'c, S, Resp> ClientStreaming<'c, S, Resp> {
    /// A call of `path`, `/package.Service/Method`, sending `messages`.
    #[doc(hidden)]
    pub fn new(
        service: &'c clients::ServiceClient,
        client: &'c Settings,
        path: &'static str,
        messages: S,
    ) -> Self {
        ClientStreaming {
            call: Call {
                service,
                client,
                settings: Settings::new(),
                path,
            },
            messages,
            answer: PhantomData,
        }
    }

    settings!();
}

impl<'c, S, Resp> IntoFuture for ClientStreaming<'c, S, Resp>
where
    S: Stream + Send + 'static,
    S::Item: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    type Output = Result<Resp, CallError>;
    type IntoFuture = Sending<'c, Resp>;

    /// Sends the call in the context `into_future` is called in, as awaiting
    /// it does, so a call spawned still carries the context of the code that
    /// made it.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(super::sent(async move {
            let Prepared {
                mut grpc,
                request,
                deadline,
                heard,
                span,
            } = self.call.prepare(self.messages)?;
            let path = self.call.path();
            let result = within(deadline, async {
                ready(&mut grpc).await?;
                let codec = ProstCodec::<S::Item, Resp>::default();
                grpc.client_streaming(request, path, codec)
                    .await
                    .map(tonic::Response::into_inner)
                    .map_err(|s| status_error(s, deadline, &heard))
            })
            .await;
            heard.finish(span, result.is_err());
            result
        }))
    }
}

/// A bidirectional-streaming gRPC call (stream of requests, stream of
/// responses).
#[must_use = "a call is not sent until awaited"]
pub struct BidiStreaming<'c, S, Resp> {
    call: Call<'c>,
    messages: S,
    answer: PhantomData<fn() -> Resp>,
}

impl<'c, S, Resp> BidiStreaming<'c, S, Resp> {
    /// A call of `path`, `/package.Service/Method`, sending `messages`.
    #[doc(hidden)]
    pub fn new(
        service: &'c clients::ServiceClient,
        client: &'c Settings,
        path: &'static str,
        messages: S,
    ) -> Self {
        BidiStreaming {
            call: Call {
                service,
                client,
                settings: Settings::new(),
                path,
            },
            messages,
            answer: PhantomData,
        }
    }

    settings!();
}

impl<'c, S, Resp> IntoFuture for BidiStreaming<'c, S, Resp>
where
    S: Stream + Send + 'static,
    S::Item: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    type Output = Result<Streaming<Resp>, CallError>;
    type IntoFuture = Sending<'c, Streaming<Resp>>;

    /// Sends the call in the context `into_future` is called in, as awaiting
    /// it does, so a call spawned still carries the context of the code that
    /// made it.
    ///
    /// It is answered once the call is made, without waiting for the
    /// service's answer, which a service may send only after it has read a
    /// message: a failure of the call then ends the stream.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(super::sent(async move {
            let Prepared {
                mut grpc,
                request,
                deadline,
                heard,
                span,
            } = self.call.prepare(self.messages)?;
            let path = self.call.path();
            let answering = heard.clone();
            let mut call: Answering<Resp> = Box::pin(
                async move {
                    ready(&mut grpc).await?;
                    let codec = ProstCodec::<S::Item, Resp>::default();
                    grpc.streaming(request, path, codec)
                        .await
                        .map(tonic::Response::into_inner)
                        .map_err(|s| status_error(s, deadline, &answering))
                }
                .with_context(crate::opentelemetry::Context::current()),
            );
            // Sent, as far as it goes without waiting.
            let state = std::future::poll_fn(|cx| match call.as_mut().poll(cx) {
                Poll::Ready(Ok(messages)) => Poll::Ready(Ok(Some(messages))),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Ready(Ok(None)),
            })
            .await;
            let state = match state {
                Ok(Some(messages)) => State::Open(Box::new(messages)),
                Ok(None) => State::Answering(call),
                Err(err) => {
                    heard.finish(span, true);
                    return Err(err);
                }
            };
            Ok(Streaming::new(state, deadline, heard, span))
        }))
    }
}

/// Stream of response messages from a server-streaming or bidirectional gRPC
/// call.
///
/// Implements [`Stream`] and also provides [`Streaming::message`]. The call's
/// deadline applies to every message; if the deadline expires before the next
/// message arrives, the stream terminates with [`ErrCode::DeadlineExceeded`].
pub struct Streaming<T> {
    state: State<T>,
    deadline: Option<Instant>,
    /// Wakes the stream at its deadline.
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
    heard: Arc<Heard>,
    /// Ends on completion or drop.
    span: Option<SdkSpan>,
}

/// A call waiting for its answer's headers.
type Answering<T> = Pin<Box<dyn Future<Output = Result<tonic::Streaming<T>, CallError>> + Send>>;

/// Where a stream of messages is.
enum State<T> {
    /// Its call is made, but not yet answered.
    Answering(Answering<T>),
    /// Its messages arrive.
    Open(Box<tonic::Streaming<T>>),
    /// It has ended, its call with it.
    Ended,
}

impl<T> Streaming<T> {
    fn new(
        state: State<T>,
        deadline: Option<Instant>,
        heard: Arc<Heard>,
        span: Option<SdkSpan>,
    ) -> Self {
        Streaming {
            state,
            deadline,
            timer: deadline.map(|d| Box::pin(tokio::time::sleep_until(d.into()))),
            heard,
            span,
        }
    }

    fn finish(&mut self, failed: bool) {
        // Drop the call to cancel it if it is still open.
        self.state = State::Ended;
        self.timer = None;
        self.heard.finish(self.span.take(), failed);
    }

    /// The next message; `None` after the last.
    pub async fn message(&mut self) -> Result<Option<T>, CallError> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx))
            .await
            .transpose()
    }
}

impl<T> std::fmt::Debug for Streaming<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Streaming").finish_non_exhaustive()
    }
}

impl<T> Stream for Streaming<T> {
    type Item = Result<T, CallError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        if matches!(this.state, State::Ended) {
            return Poll::Ready(None);
        }
        let past_deadline = this
            .timer
            .as_mut()
            .is_some_and(|timer| timer.as_mut().poll(cx).is_ready());
        let item = loop {
            if past_deadline {
                break Some(Err(timed_out()));
            }
            match &mut this.state {
                State::Answering(call) => match call.as_mut().poll(cx) {
                    Poll::Ready(Ok(messages)) => this.state = State::Open(Box::new(messages)),
                    Poll::Ready(Err(err)) => break Some(Err(err)),
                    Poll::Pending => return Poll::Pending,
                },
                State::Open(messages) => match Pin::new(messages).poll_next(cx) {
                    Poll::Ready(Some(Ok(message))) => return Poll::Ready(Some(Ok(message))),
                    Poll::Ready(Some(Err(status))) => {
                        break Some(Err(status_error(status, this.deadline, &this.heard)));
                    }
                    Poll::Ready(None) => break None,
                    Poll::Pending => return Poll::Pending,
                },
                State::Ended => break None,
            }
        };
        this.finish(item.is_some());
        Poll::Ready(item)
    }
}

impl<T> Drop for Streaming<T> {
    fn drop(&mut self) {
        let past_deadline = self
            .timer
            .as_ref()
            .is_some_and(|timer| tokio::time::Instant::now() >= timer.deadline());
        self.finish(past_deadline);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a call that the service answered with a status heard.
    fn answered() -> Heard {
        Heard {
            answered: AtomicBool::new(true),
            status: AtomicBool::new(true),
            ..Default::default()
        }
    }

    /// What a call that the service answered, but sent no status, heard.
    fn headers_only() -> Heard {
        Heard {
            answered: AtomicBool::new(true),
            ..Default::default()
        }
    }

    #[test]
    fn a_cancel_past_the_deadline_is_deadline_exceeded() {
        let past = Some(Instant::now() - Duration::from_millis(1));
        let future = Some(Instant::now() + Duration::from_secs(60));
        let none = Heard::default();
        assert_eq!(
            status_error(tonic::Status::cancelled("Timeout expired"), past, &none).code,
            ErrCode::DeadlineExceeded
        );
        assert_eq!(
            status_error(
                tonic::Status::cancelled("Timeout expired"),
                future,
                &answered()
            )
            .code,
            ErrCode::Canceled
        );
        assert_eq!(
            status_error(
                tonic::Status::cancelled("Timeout expired"),
                None,
                &answered()
            )
            .code,
            ErrCode::Canceled
        );
        let err = status_error(
            tonic::Status::not_found("no such product"),
            None,
            &answered(),
        );
        assert_eq!((err.code, err.status), (ErrCode::NotFound, 404));
        assert_eq!(err.message, "no such product");
    }

    #[test]
    fn a_timeout_too_long_to_send_is_none() {
        let mut request = tonic::Request::new(());
        assert_eq!(deadline(&mut request, Some(Duration::MAX)), None);
        assert!(request.metadata().get("grpc-timeout").is_none());
        assert!(deadline(&mut request, Some(Duration::from_secs(1))).is_some());
        assert!(request.metadata().get("grpc-timeout").is_some());
    }

    #[test]
    fn only_a_status_the_service_sent_has_an_http_status() {
        let past = Some(Instant::now() - Duration::from_millis(1));
        let timed_out = status_error(
            tonic::Status::cancelled("Timeout expired"),
            past,
            &Heard::default(),
        );
        assert_eq!(timed_out.status, 0);
        let refused = tonic::Status::from_error(Box::new(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
        )));
        assert_eq!(status_error(refused, None, &Heard::default()).status, 0);
        let sent = status_error(tonic::Status::unavailable("draining"), None, &answered());
        assert_eq!((sent.code, sent.status), (ErrCode::Unavailable, 503));
        // A status tonic made of an answer it could not read, as of one that
        // does not decode, is not the service's.
        let undecodable = status_error(tonic::Status::internal("bad frame"), None, &headers_only());
        assert_eq!(
            (undecodable.code, undecodable.status),
            (ErrCode::Internal, 0)
        );
    }

    #[test]
    fn no_answer_is_unavailable() {
        // As tonic fails a call whose connection was refused or reset, or
        // whose peer speaks no HTTP/2, before any answer.
        for status in [
            tonic::Status::from_error(Box::new(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            ))),
            tonic::Status::from_error(Box::new(h2::Error::from(h2::Reason::PROTOCOL_ERROR))),
        ] {
            let err = status_error(status, None, &Heard::default());
            assert_eq!((err.code, err.status), (ErrCode::Unavailable, 0), "{err}");
        }
    }

    #[test]
    fn a_status_keeps_its_details() {
        let detail = prost_types::Any {
            type_url: "type.googleapis.com/conformance.v1.Detail".into(),
            value: vec![0x0a, 0x03, b'w', b'h', b'y'],
        };
        let details = prost::Message::encode_to_vec(&RpcStatus {
            code: 5,
            message: "nope".into(),
            details: vec![detail.clone()],
        });
        let status = tonic::Status::with_details(tonic::Code::NotFound, "nope", details.into());
        let err = status_error(status, None, &answered());
        assert_eq!(
            (err.code, err.message.as_str()),
            (ErrCode::NotFound, "nope")
        );
        assert_eq!(err.grpc_details, [detail]);
        let err = status_error(tonic::Status::not_found("nope"), None, &answered());
        assert!(err.grpc_details.is_empty());
    }

    #[test]
    fn an_answer_that_is_not_grpc_is_its_http_status() {
        let response = |status: u16, content_type: &str| {
            http::Response::builder()
                .status(status)
                .header("content-type", content_type)
                .body(())
                .unwrap()
        };
        assert!(NotGrpc::of(&response(200, "application/grpc")).is_none());
        assert!(NotGrpc::of(&response(200, "application/grpc+proto")).is_none());
        let mut bad_gateway = NotGrpc::of(&response(502, "text/plain")).unwrap();
        bad_gateway.message = bad_gateway.message_for("service down\n");
        let err = bad_gateway.error();
        assert_eq!(
            (err.code, err.status, err.message.as_str()),
            (ErrCode::Unavailable, 502, "service down")
        );
        // Through tonic, as the call sees it.
        let status = tonic::Status::from_error(Box::new(bad_gateway));
        let err = status_error(status, None, &Heard::default());
        assert_eq!((err.code, err.status), (ErrCode::Unavailable, 502));

        for (status, code) in [
            (400, ErrCode::Internal),
            (401, ErrCode::Unauthenticated),
            (403, ErrCode::PermissionDenied),
            (404, ErrCode::Unimplemented),
            (429, ErrCode::Unavailable),
            (503, ErrCode::Unavailable),
            (504, ErrCode::Unavailable),
            (500, ErrCode::Unknown),
        ] {
            let answer = NotGrpc::of(&response(status, "application/json")).unwrap();
            assert_eq!(answer.code, code, "{status}");
            assert_eq!(answer.error().status, status);
        }
        let html = NotGrpc::of(&response(200, "text/html")).unwrap();
        assert_eq!(html.code, ErrCode::Unknown);
        assert_eq!(html.error().status, 500);
        assert_eq!(
            html.message_for(""),
            "service responded with 200 OK (text/html), not gRPC"
        );
    }

    #[test]
    fn binary_metadata_is_base64() {
        let headers = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let metadata = metadata(&headers(&[("X-Id-Bin", "AP8Q"), ("x-plain", "a")])).unwrap();
        assert_eq!(
            metadata.get_bin("x-id-bin").unwrap().to_bytes().unwrap(),
            &[0x00, 0xff, 0x10][..]
        );
        assert_eq!(metadata.get("x-plain").unwrap(), "a");
        let err = super::metadata(&headers(&[("x-id-bin", "not base64!")])).unwrap_err();
        assert_eq!(err.code, ErrCode::InvalidArgument);
        assert!(err.message.contains("base64"), "{err}");
        let err = super::metadata(&headers(&[("x y", "a")])).unwrap_err();
        assert_eq!(err.code, ErrCode::InvalidArgument);
    }

    #[test]
    fn channels_are_dropped_when_idle_or_too_many() {
        let mut channels = Channels::<usize>::new();
        let start = Instant::now();
        let mut made = 0;
        let mut get = |channels: &mut Channels<usize>, base: &str, at: Duration| {
            channels
                .get(base, start + at, || {
                    made += 1;
                    Ok(made)
                })
                .unwrap()
        };
        assert_eq!(get(&mut channels, "http://a", Duration::ZERO), 1);
        assert_eq!(get(&mut channels, "http://a", Duration::from_secs(1)), 1);
        // Idle for longer than a channel is kept.
        let later = Duration::from_secs(1) + IDLE_CHANNEL;
        assert_eq!(get(&mut channels, "http://a", later), 2);
        for i in 0..MAX_CHANNELS * 2 {
            let at = later + Duration::from_millis(i as u64);
            get(&mut channels, &format!("http://{i}"), at);
        }
        let kept = channels.kept.as_ref().unwrap();
        assert_eq!(kept.len(), MAX_CHANNELS);
        // The ones used last.
        assert!(kept.contains_key(&format!("http://{}", MAX_CHANNELS * 2 - 1)));
        assert!(!kept.contains_key("http://0"));
    }
}
