//! Calling one of an app's gRPC methods on a client's behalf: the `CallGrpc`
//! RPC.
//!
//! A call goes to the app's service proxy over cleartext HTTP/2, the way any
//! gRPC client's would, and like [`Call`](super::call) it opens the app and
//! starts the service if need be. The daemon knows nothing of the service's
//! schema. The request messages come in protobuf-encoded, as the client
//! encoded them from the service's descriptors, and the response messages go
//! back the same way. All this does is frame them (gRPC's 5-byte prefix), send
//! them, and report the response's headers, each response message as it
//! arrives, and the status the trailers end the call with.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes, BytesMut};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tonic::Status;

use super::Registry;
use super::call::{CallSpan, attach_caller};

/// The service proxy's routing header. It names the service, so the path goes
/// through as it is: a gRPC path is `/pkg.Service/Method`, with no service in
/// it.
const SERVICE_HEADER: &str = "x-encore-service";

/// The gRPC status codes of the failures that happen outside the server.
mod code {
    pub const UNKNOWN: u32 = 2;
    pub const DEADLINE_EXCEEDED: u32 = 4;
    pub const UNIMPLEMENTED: u32 = 12;
    pub const INTERNAL: u32 = 13;
    pub const UNAVAILABLE: u32 = 14;
}

/// A call to make.
pub struct GrpcCall {
    pub app_root: PathBuf,
    pub service: String,
    /// "/pkg.Service/Method".
    pub method: String,
    /// Protobuf-encoded, and all sent before the request side is closed.
    pub messages: Vec<Vec<u8>>,
    pub metadata: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    /// The caller's environment, "KEY=VALUE", should the call start the app.
    pub environ: Vec<String>,
    /// Who is calling.
    pub client: String,
}

/// One step of a call, in order: `Headers` (unless the call failed before it
/// had a response), any number of `Message`s, and always a `Status` last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallEvent {
    Headers {
        headers: Vec<(String, String)>,
        trace_id: String,
    },
    Message(Vec<u8>),
    Status(CallStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallStatus {
    pub code: u32,
    pub message: String,
    pub trailers: Vec<(String, String)>,
    pub duration_ms: u64,
    /// 0 if there was no response.
    pub http_status: u32,
}

/// Starts a call, returning its events as they happen. Fails before anything
/// is sent if the request makes no sense or the app cannot be started.
/// Dropping the receiver cancels the call, which resets its HTTP/2 stream.
pub async fn call(
    registry: &Arc<Registry>,
    req: GrpcCall,
) -> Result<mpsc::Receiver<CallEvent>, Status> {
    if req.service.is_empty() {
        return Err(Status::invalid_argument("missing service name"));
    }
    if !req.method.starts_with('/') {
        return Err(Status::invalid_argument(format!(
            "invalid method {:?}: expected a path like \"/pkg.Service/Method\"",
            req.method
        )));
    }
    let name = match req.client.as_str() {
        "" => "call",
        name => name,
    };
    let (workspace, client) = attach_caller(registry, &req.app_root, &req.environ, name).await?;
    let addr = workspace.hub().with_state(|state| {
        let url = state.proxy_url()?.parse::<http::Uri>().ok()?;
        Some(url.authority()?.to_string())
    });
    let Some(addr) = addr else {
        workspace.detach(client).await;
        return Err(Status::unavailable("the app's service proxy is not up"));
    };

    // The call's span roots its trace, as `Call`'s does: the proxy continues
    // the trace it is handed, so the trace has an id known up front.
    let span = CallSpan::start(
        &reqwest::Method::POST,
        &format!("http://{addr}{}", req.method),
        &req.client,
    );
    let spec = Spec {
        addr,
        service: req.service,
        method: req.method,
        messages: req.messages,
        metadata: req.metadata,
        timeout: req.timeout,
        trace_id: span.trace_id(),
        traceparent: span.traceparent(),
    };
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let mut http_status = 0;
        let broke = tokio::select! {
            // A call that has ended is not one its caller then cancelled.
            biased;
            broke = exchange(&spec, &tx, &mut http_status) => broke,
            // The caller ended the stream. Dropping the exchange drops the
            // request, which cancels it.
            _ = tx.closed() => Some(("_OTHER", "the caller cancelled the call".to_string())),
        };
        let outcome = match (u16::try_from(http_status), broke) {
            (_, Some(broke)) => Err(broke),
            (Ok(status), None) if status > 0 => Ok(status),
            _ => Err(("_OTHER", "the call ended without a response".to_string())),
        };
        let checkout = workspace.hub().workspace().to_string();
        span.end(workspace.store(), &checkout, outcome).await;
        workspace.detach(client).await;
    });
    Ok(rx)
}

/// What [`exchange`] sends, and where.
#[derive(Debug, Clone)]
struct Spec {
    /// The service proxy, "host:port".
    addr: String,
    service: String,
    method: String,
    messages: Vec<Vec<u8>>,
    metadata: Vec<(String, String)>,
    timeout: Option<Duration>,
    trace_id: String,
    /// The context of the call's span, which the request carries.
    traceparent: String,
}

/// How a call ended, before it is timed.
struct Ended {
    code: u32,
    message: String,
    trailers: Vec<(String, String)>,
    /// Whether it ended short of a status the app sent.
    failed: bool,
}

impl Ended {
    fn failed(code: u32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            trailers: Vec::new(),
            failed: true,
        }
    }
}

/// Makes the call, sending its events to `tx` and its status last. Sets
/// `http_status` once there is a response. Returns the kind of error and
/// why when the call failed short of a status from the app, as it does
/// when its deadline passes mid-stream; an HTTP status other than 200
/// says how the rest went.
async fn exchange(
    spec: &Spec,
    tx: &mpsc::Sender<CallEvent>,
    http_status: &mut u32,
) -> Option<(&'static str, String)> {
    let started = Instant::now();
    let (ended, timed_out) = match spec.timeout {
        Some(timeout) => {
            match tokio::time::timeout(timeout, respond(spec, tx, http_status)).await {
                Ok(ended) => (ended, false),
                Err(_) => (
                    Ended::failed(code::DEADLINE_EXCEEDED, "deadline exceeded"),
                    true,
                ),
            }
        }
        None => (respond(spec, tx, http_status).await, false),
    };
    let broke = (ended.failed && matches!(*http_status, 0 | 200)).then(|| {
        let kind = if timed_out { "timeout" } else { "_OTHER" };
        (kind, ended.message.clone())
    });
    let status = CallStatus {
        code: ended.code,
        message: ended.message,
        trailers: ended.trailers,
        duration_ms: started.elapsed().as_millis() as u64,
        http_status: *http_status,
    };
    let _ = tx.send(CallEvent::Status(status)).await;
    broke
}

/// Sends the request and relays the response, up to how it ended. Sets
/// `http_status` once there is a response.
async fn respond(spec: &Spec, tx: &mpsc::Sender<CallEvent>, http_status: &mut u32) -> Ended {
    let tcp = match TcpStream::connect(&spec.addr).await {
        Ok(tcp) => tcp,
        Err(e) => return Ended::failed(code::UNAVAILABLE, format!("connect to the app: {e}")),
    };
    let (mut sender, conn) = match http2::handshake(TokioExecutor::new(), TokioIo::new(tcp)).await {
        Ok(parts) => parts,
        Err(e) => return Ended::failed(code::UNAVAILABLE, format!("HTTP/2 handshake: {e}")),
    };
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!("grpc call connection ended: {e}");
        }
    });

    let request = match request(spec) {
        Ok(request) => request,
        Err(e) => return Ended::failed(code::INTERNAL, e),
    };
    let response = match sender.send_request(request).await {
        Ok(response) => response,
        Err(e) => return Ended::failed(code::UNAVAILABLE, format!("send the request: {e}")),
    };
    *http_status = response.status().as_u16().into();
    let headers = header_pairs(response.headers());
    let _ = tx
        .send(CallEvent::Headers {
            headers: headers.clone(),
            trace_id: spec.trace_id.clone(),
        })
        .await;

    let mut body = response.into_body();
    if *http_status != 200 {
        // Not a gRPC response at all: no such service or route, say.
        let text = match body.collect().await {
            Ok(collected) => String::from_utf8_lossy(&collected.to_bytes()).into_owned(),
            Err(_) => String::new(),
        };
        let code = match *http_status {
            404 => code::UNIMPLEMENTED,
            502..=504 => code::UNAVAILABLE,
            _ => code::UNKNOWN,
        };
        let message = match text.trim() {
            "" => format!("the app responded with HTTP {http_status}"),
            text => text.to_string(),
        };
        return Ended::failed(code, message);
    }

    let mut buf = BytesMut::new();
    let mut trailers = None;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(e) => return Ended::failed(code::UNAVAILABLE, format!("read the response: {e}")),
        };
        match frame.into_data() {
            Ok(data) => {
                buf.extend_from_slice(&data);
                loop {
                    match next_message(&mut buf) {
                        Ok(Some(message)) => {
                            let _ = tx.send(CallEvent::Message(message.to_vec())).await;
                        }
                        Ok(None) => break,
                        Err(e) => return Ended::failed(code::INTERNAL, e),
                    }
                }
            }
            Err(frame) => {
                if let Ok(map) = frame.into_trailers() {
                    trailers = Some(header_pairs(&map));
                }
            }
        }
    }
    if !buf.is_empty() {
        return Ended::failed(
            code::INTERNAL,
            "the response ended in the middle of a message",
        );
    }

    // A "trailers-only" response has the status in its headers.
    let trailers = trailers.unwrap_or_else(|| {
        headers
            .into_iter()
            .filter(|(name, _)| name.starts_with("grpc-"))
            .collect()
    });
    let find = |name: &str| {
        trailers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    match find("grpc-status").and_then(|s| s.parse::<u32>().ok()) {
        Some(code) => Ended {
            code,
            message: find("grpc-message").map(percent_decode).unwrap_or_default(),
            trailers,
            failed: false,
        },
        None => Ended {
            code: code::UNKNOWN,
            message: "the server ended the call without a gRPC status".to_string(),
            trailers,
            failed: true,
        },
    }
}

fn request(spec: &Spec) -> Result<http::Request<Full<Bytes>>, String> {
    let mut builder = http::Request::post(format!("http://{}{}", spec.addr, spec.method))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        // The daemon cannot decompress, so it asks for no compression.
        .header("grpc-accept-encoding", "identity")
        .header(SERVICE_HEADER, spec.service.as_str())
        .header("traceparent", spec.traceparent.as_str())
        // From outside the app, so marked as a gateway marks what it hands a
        // service: the service proxy does not report it as a call that lost
        // its context (encore_gateway ADR 0003).
        .header(
            "tracestate",
            encore_telemetry::propagation::with_mark(
                None,
                (spec.metadata.iter()).any(|(k, _)| {
                    encore_telemetry::propagation::is_context_header(&k.to_ascii_lowercase())
                }),
            ),
        );
    if let Some(timeout) = spec.timeout {
        builder = builder.header("grpc-timeout", grpc_timeout(timeout));
    }
    for (name, value) in &spec.metadata {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
        .body(Full::new(encode_messages(&spec.messages)))
        .map_err(|e| format!("invalid request: {e}"))
}

/// A deadline as a `grpc-timeout` value, which has at most eight digits: in
/// the finest unit it fits in, rounded up so the server never gives up before
/// the daemon does.
fn grpc_timeout(timeout: Duration) -> String {
    const MAX: u128 = 99_999_999;
    let ms = timeout.as_millis().max(1);
    for (unit, per) in [("m", 1), ("S", 1_000), ("M", 60_000), ("H", 3_600_000)] {
        let value = ms.div_ceil(per);
        if value <= MAX {
            return format!("{value}{unit}");
        }
    }
    format!("{MAX}H")
}

/// Frames messages the gRPC way: a compression flag (always 0) and a 4-byte
/// big-endian length before each.
fn encode_messages(messages: &[Vec<u8>]) -> Bytes {
    let mut out = BytesMut::with_capacity(messages.iter().map(|m| m.len() + 5).sum());
    for message in messages {
        out.extend_from_slice(&[0]);
        out.extend_from_slice(&(message.len() as u32).to_be_bytes());
        out.extend_from_slice(message);
    }
    out.freeze()
}

/// Takes the next whole message off the front of `buf`, or `None` until
/// enough of it has arrived.
fn next_message(buf: &mut BytesMut) -> Result<Option<Bytes>, &'static str> {
    if buf.len() < 5 {
        return Ok(None);
    }
    if buf[0] != 0 {
        return Err("server sent a compressed gRPC message, which is not supported");
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if buf.len() < 5 + len {
        return Ok(None);
    }
    buf.advance(5);
    Ok(Some(buf.split_to(len).freeze()))
}

/// Decodes a grpc-message value, which is percent-encoded.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(b) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn header_pairs(map: &http::HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string())))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http_body_util::StreamBody;
    use hyper::body::{Frame, Incoming};
    use hyper::service::service_fn;
    use tokio::net::TcpListener;

    use super::*;
    use crate::daemon::workspace::call::random_hex;

    #[test]
    fn frames_round_trip_across_chunk_boundaries() {
        let encoded = encode_messages(&[b"hello".to_vec(), vec![], b"world!".to_vec()]);
        let mut buf = BytesMut::new();
        let mut out = Vec::new();
        // A byte at a time, as the network might hand them over.
        for b in encoded.iter() {
            buf.extend_from_slice(&[*b]);
            while let Some(message) = next_message(&mut buf).unwrap() {
                out.push(message.to_vec());
            }
        }
        assert_eq!(out, vec![b"hello".to_vec(), vec![], b"world!".to_vec()]);
        assert!(buf.is_empty());
    }

    #[test]
    fn a_deadline_fits_in_eight_digits() {
        let ms = Duration::from_millis;
        assert_eq!(grpc_timeout(ms(0)), "1m");
        assert_eq!(grpc_timeout(ms(1_500)), "1500m");
        assert_eq!(grpc_timeout(ms(99_999_999)), "99999999m");
        // Nine digits of milliseconds is seconds, rounded up.
        assert_eq!(grpc_timeout(ms(100_000_001)), "100001S");
        // The longest `timeout_ms` a request can carry.
        assert_eq!(grpc_timeout(ms(u32::MAX.into())), "4294968S");
        assert_eq!(grpc_timeout(Duration::MAX), "99999999H");
    }

    #[test]
    fn a_compressed_message_is_refused() {
        let mut buf = BytesMut::from(&[1u8, 0, 0, 0, 0][..]);
        assert!(next_message(&mut buf).is_err());
    }

    #[test]
    fn grpc_messages_are_percent_decoded() {
        assert_eq!(
            percent_decode("customer_id%20is%20required"),
            "customer_id is required"
        );
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("caf%C3%A9"), "café");
    }

    /// A tiny gRPC server over h2c. `/test.Echo/Echo` answers each request
    /// message with itself, `/test.Echo/Fail` is a trailers-only error, and
    /// `/test.Echo/Slow` never answers. Every response says which service the
    /// routing header named.
    async fn serve() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let svc = service_fn(|req: http::Request<Incoming>| async move {
                        let path = req.uri().path().to_string();
                        let routed = req
                            .headers()
                            .get(SERVICE_HEADER)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let mut buf = BytesMut::from(&body[..]);
                        let mut messages = Vec::new();
                        while let Some(m) = next_message(&mut buf).unwrap() {
                            messages.push(m.to_vec());
                        }
                        // Every route answers through here, so they share a body type.
                        let respond =
                            |status: u16, headers: &[(&str, &str)], frames: Vec<Frame<Bytes>>| {
                                let mut builder = http::Response::builder()
                                    .status(status)
                                    .header("x-routed-to", routed.clone());
                                for (k, v) in headers {
                                    builder = builder.header(*k, *v);
                                }
                                let frames: Vec<Result<Frame<Bytes>, Infallible>> =
                                    frames.into_iter().map(Ok).collect();
                                builder
                                    .body(StreamBody::new(tokio_stream::iter(frames)))
                                    .unwrap()
                            };
                        let grpc = [("content-type", "application/grpc")];
                        let resp = match path.as_str() {
                            "/test.Echo/Echo" => {
                                let mut trailers = http::HeaderMap::new();
                                trailers.insert("grpc-status", "0".parse().unwrap());
                                let mut frames: Vec<Frame<Bytes>> = messages
                                    .iter()
                                    .map(|m| Frame::data(encode_messages(std::slice::from_ref(m))))
                                    .collect();
                                frames.push(Frame::trailers(trailers));
                                respond(200, &grpc, frames)
                            }
                            "/test.Echo/Fail" => respond(
                                200,
                                &[
                                    ("content-type", "application/grpc"),
                                    ("grpc-status", "3"),
                                    ("grpc-message", "customer_id%20is%20required"),
                                ],
                                vec![],
                            ),
                            "/test.Echo/Slow" => {
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                respond(200, &grpc, vec![])
                            }
                            _ => respond(
                                404,
                                &[],
                                vec![Frame::data(Bytes::from_static(b"no such route"))],
                            ),
                        };
                        Ok::<_, Infallible>(resp)
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tcp), svc)
                        .await;
                });
            }
        });
        addr
    }

    fn spec(addr: &str, method: &str, messages: Vec<Vec<u8>>) -> Spec {
        Spec {
            addr: addr.to_string(),
            service: "payments".to_string(),
            method: method.to_string(),
            messages,
            metadata: vec![("authorization".into(), "Bearer t".into())],
            timeout: None,
            trace_id: random_hex::<16>(),
            traceparent: format!("00-{}-{}-01", random_hex::<16>(), random_hex::<8>()),
        }
    }

    /// Every event of the call to `spec`.
    async fn events(spec: Spec) -> Vec<CallEvent> {
        call_to(spec).await.0
    }

    /// Every event of the call to `spec`, and how it broke, if it did.
    async fn call_to(spec: Spec) -> (Vec<CallEvent>, Option<(&'static str, String)>) {
        let (tx, mut rx) = mpsc::channel(16);
        let call = tokio::spawn(async move { exchange(&spec, &tx, &mut 0).await });
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (events, call.await.unwrap())
    }

    fn final_status(events: &[CallEvent]) -> &CallStatus {
        match events.last() {
            Some(CallEvent::Status(s)) => s,
            other => panic!("expected a status last, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn each_response_message_is_streamed_then_the_status() {
        let addr = serve().await;
        let spec = spec(
            &addr,
            "/test.Echo/Echo",
            vec![b"a".to_vec(), b"bc".to_vec()],
        );
        let trace = spec.trace_id.clone();
        let events = events(spec).await;

        match &events[0] {
            CallEvent::Headers { headers, trace_id } => {
                assert!(headers.contains(&("x-routed-to".into(), "payments".into())));
                assert_eq!(trace_id, &trace);
            }
            other => panic!("expected the headers first, got {other:?}"),
        }
        assert_eq!(events[1], CallEvent::Message(b"a".to_vec()));
        assert_eq!(events[2], CallEvent::Message(b"bc".to_vec()));
        let status = final_status(&events);
        assert_eq!((status.code, status.http_status), (0, 200));
        assert!(
            status
                .trailers
                .contains(&("grpc-status".into(), "0".into()))
        );
    }

    #[tokio::test]
    async fn a_trailers_only_error_is_read() {
        let addr = serve().await;
        let events = events(spec(&addr, "/test.Echo/Fail", vec![vec![]])).await;
        let status = final_status(&events);
        assert_eq!(status.code, 3);
        assert_eq!(status.message, "customer_id is required");
    }

    #[tokio::test]
    async fn what_is_not_grpc_and_what_fails_get_statuses() {
        let addr = serve().await;
        let not_found = events(spec(&addr, "/nope/Nope", vec![])).await;
        let status = final_status(&not_found);
        assert_eq!(
            (status.code, status.http_status),
            (code::UNIMPLEMENTED, 404)
        );
        assert_eq!(status.message, "no such route");

        // Nothing listening.
        let closed = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let unreachable = events(spec(&closed.to_string(), "/x/Y", vec![])).await;
        assert_eq!(unreachable.len(), 1);
        let status = final_status(&unreachable);
        assert_eq!((status.code, status.http_status), (code::UNAVAILABLE, 0));
    }

    #[tokio::test]
    async fn the_deadline_is_kept() {
        let addr = serve().await;
        let mut spec = spec(&addr, "/test.Echo/Slow", vec![]);
        spec.timeout = Some(Duration::from_millis(100));
        let (events, broke) = call_to(spec).await;
        let status = final_status(&events);
        assert_eq!(status.code, code::DEADLINE_EXCEEDED);
        // It had no response by then.
        assert_eq!(status.http_status, 0);
        assert_eq!(broke, Some(("timeout", "deadline exceeded".to_string())));
    }

    #[tokio::test]
    async fn only_a_call_the_app_did_not_end_broke() {
        let addr = serve().await;
        // The app's statuses, a failure among them, and its HTTP status.
        for method in ["/test.Echo/Echo", "/test.Echo/Fail", "/nope/Nope"] {
            let (_, broke) = call_to(spec(&addr, method, vec![vec![]])).await;
            assert_eq!(broke, None, "{method}");
        }
    }
}
