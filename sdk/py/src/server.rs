//! The HTTP side of `encore.server.run`: an ASGI server whose connections,
//! HTTP/1.1 and HTTP/2 (prior knowledge, as h2c), are served by hyper on the
//! SDK's tokio runtime, and whose requests are handled by the app on Python
//! event loops, the server's workers.
//!
//! A request reaches a worker without Rust ever waiting for Python: it is
//! queued on the worker, whose loop is woken by a byte written to a socket it
//! watches, and the loop takes every request queued since in one call. A
//! burst of requests costs one wakeup, and no tokio thread blocks on the GIL.
//!
//! The common request crosses into Python and back once each way: a body of
//! up to [`EAGER_BODY`] bytes is read before the request is handed over, and
//! a response whose body comes in one message is answered whole. Longer
//! bodies stream, each way, through awaitables. Over HTTP/2, a response may
//! end in trailers, as a gRPC call's does with its status.
//!
//! The ASGI protocol itself (scopes, `receive`, `send`, lifespan) is the
//! Python side's: `encore/server/_run.py`.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::Future;
use std::io::Write;
use std::net::{SocketAddr, TcpListener as StdListener, ToSocketAddrs};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HOST, HeaderName, HeaderValue};
use http::{HeaderMap, Response, StatusCode, Version};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Body as _, Frame, Incoming, SizeHint};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use pyo3::exceptions::{PyConnectionResetError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use encore_sdk_core::telemetry::opentelemetry::KeyValue;
use encore_sdk_core::telemetry::opentelemetry::trace::{Span as _, Status};
use encore_sdk_core::telemetry::{Span, SpanContextExt, Tracer};

use crate::aio::future_into_py;
use crate::server_span::{self, Exception};

/// The header a Request Context field travels in, before its name.
const FIELD_HEADER_PREFIX: &str = "x-encore-meta-ctx-";

/// The largest request body read before its request is handed to the app.
const EAGER_BODY: u64 = 64 * 1024;

/// Stop combining small request frames after this many or an eager body's
/// worth of data, whichever comes first.
const REQUEST_FRAMES: usize = 64;

/// How many body chunks a streamed response buffers before `send` waits.
const RESPONSE_CHUNKS: usize = 16;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

/// What every connection and request of a server shares.
struct Shared {
    workers: Mutex<Vec<Arc<WorkerInner>>>,
    next: AtomicUsize,
    limit: Option<Arc<Semaphore>>,
    /// Stop accepting, and close each connection once its requests are done.
    stop: CancellationToken,
    /// Close every connection now.
    abort: CancellationToken,
    /// The listener and every connection are closed.
    closed: CancellationToken,
    /// Requests handed to the app that it has not finished.
    inflight: watch::Sender<usize>,
    /// What records each request's span; none without tracing.
    tracer: Option<(Tracer, Arc<encore_sdk_core::Runtime>)>,
    /// How long a client may take to send a request's headers, the body read
    /// before the request is handed over, or the next part of a body that
    /// streams: a client that stops sending holds nothing for longer.
    read_timeout: Duration,
}

impl Shared {
    fn worker(&self) -> Option<Arc<WorkerInner>> {
        let workers = self.workers.lock().unwrap();
        if workers.is_empty() {
            return None;
        }
        let i = self.next.fetch_add(1, Ordering::Relaxed) % workers.len();
        Some(workers[i].clone())
    }
}

/// The server: its listener, bound when it is made, and its workers.
#[pyclass(frozen)]
pub struct HttpServer {
    shared: Arc<Shared>,
    /// Not started yet: no socket is bound to `addr` until then.
    pending: Mutex<bool>,
    addr: SocketAddr,
}

#[pymethods]
impl HttpServer {
    /// Binds `host:port`. Port 0 picks a free one: see `address`.
    ///
    /// `max_concurrency` caps the requests the app handles at once; a request
    /// beyond it waits, unread, for one to finish. With `tracing`, each
    /// request has a `SERVER` span, recorded by the runtime's telemetry.
    #[new]
    ///
    /// `read_timeout`, in seconds, is how long a client may take to send a
    /// request's headers, a small body (read before the request is handed
    /// over, and answered with 408 if it isn't), or the next part of a body
    /// that streams (whose request then reads as its client gone).
    #[pyo3(signature = (host, port, *, max_concurrency=None, tracing=false, read_timeout=30.0) -> "HttpServer")]
    fn new(
        host: &str,
        port: u16,
        max_concurrency: Option<usize>,
        tracing: bool,
        read_timeout: f64,
    ) -> PyResult<Self> {
        let read_timeout = Duration::try_from_secs_f64(read_timeout)
            .ok()
            .filter(|t| !t.is_zero())
            .ok_or_else(|| {
                PyValueError::new_err("read_timeout must be a positive number of seconds")
            })?;
        // The address is tried now, so a taken one fails at once, and port 0
        // becomes the free port it is then; but nothing is bound to it until
        // the server starts, once the app has. Until then a connection is
        // refused, rather than queued unanswered (or, on macOS, ignored by a
        // socket bound and not listening) while the service looks ready.
        let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                format!("{host} resolves to no address"),
            )
        })?;
        let addr = bind(addr)?.local_addr()?.as_socket().unwrap_or(addr);
        if max_concurrency == Some(0) {
            return Err(PyValueError::new_err("max_concurrency must be at least 1"));
        }
        let tracer = if tracing {
            let core = crate::runtime::core().map_err(PyRuntimeError::new_err)?;
            Some((core.telemetry().scoped_tracer(server_span::SCOPE, ""), core))
        } else {
            None
        };
        Ok(Self {
            shared: Arc::new(Shared {
                workers: Mutex::new(Vec::new()),
                next: AtomicUsize::new(0),
                limit: max_concurrency.map(|n| Arc::new(Semaphore::new(n))),
                stop: CancellationToken::new(),
                abort: CancellationToken::new(),
                closed: CancellationToken::new(),
                inflight: watch::Sender::new(0),
                tracer,
                read_timeout,
            }),
            pending: Mutex::new(true),
            addr,
        })
    }

    /// The address the server listens on: `(host, port)`.
    #[getter]
    fn address(&self) -> (String, u16) {
        (self.addr.ip().to_string(), self.addr.port())
    }

    /// Adds a worker: an event loop the server hands requests to, in turn.
    ///
    /// Returns the worker and the file descriptor (a socket handle on
    /// Windows) of the socket its loop watches: readable when requests wait
    /// for `take`. The caller owns, and closes, the socket.
    #[pyo3(signature = () -> "tuple[HttpWorker, int]")]
    fn add_worker(&self) -> PyResult<(HttpWorker, i64)> {
        let (reader, writer) = wake_pair()?;
        let inner = Arc::new(WorkerInner {
            queue: Mutex::new(VecDeque::new()),
            wake_pending: AtomicBool::new(false),
            waker: Mutex::new(writer),
        });
        self.shared.workers.lock().unwrap().push(inner.clone());
        Ok((HttpWorker { inner }, reader))
    }

    /// Starts listening, and accepting connections on the SDK's tokio runtime.
    fn start(&self) -> PyResult<()> {
        let mut pending = self.pending.lock().unwrap();
        if !*pending {
            return Err(PyRuntimeError::new_err("the server has already started"));
        }
        let socket = bind(self.addr)?;
        *pending = false;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        let runtime = get_runtime();
        let _guard = runtime.enter();
        let listener = tokio::net::TcpListener::from_std(StdListener::from(socket))?;
        runtime.spawn(serve(self.shared.clone(), listener));
        Ok(())
    }

    /// Stops accepting connections, and closes each open one once the
    /// requests on it are answered. Returns at once: see `drained`. A
    /// request waiting to hear of its client going away hears of it now.
    fn shutdown(&self) {
        self.shared.stop.cancel();
        // Never started: nothing to close.
        let mut pending = self.pending.lock().unwrap();
        if *pending {
            *pending = false;
            self.shared.closed.cancel();
        }
    }

    /// Closes every connection now, answered or not.
    fn abort(&self) {
        self.shared.stop.cancel();
        self.shared.abort.cancel();
    }

    /// Resolves once every connection is closed and the app has finished
    /// every request it was handed. Call `shutdown` first.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn drained<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shared = self.shared.clone();
        future_into_py(py, async move {
            shared.closed.cancelled().await;
            let mut inflight = shared.inflight.subscribe();
            let _ = inflight.wait_for(|n| *n == 0).await;
            Ok(())
        })
    }

    /// The requests the app is handling.
    #[getter]
    fn inflight(&self) -> usize {
        *self.shared.inflight.borrow()
    }
}

/// A TCP socket bound to `addr`, not yet listening.
fn bind(addr: SocketAddr) -> std::io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    // As std's listener does: a restarted server rebinds its port.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

/// A socket pair: the reader's descriptor, for the loop, and the writer.
#[cfg(unix)]
fn wake_pair() -> std::io::Result<(i64, WakeWriter)> {
    use std::os::fd::IntoRawFd;
    let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    Ok((reader.into_raw_fd() as i64, writer))
}

#[cfg(windows)]
fn wake_pair() -> std::io::Result<(i64, WakeWriter)> {
    use std::os::windows::io::IntoRawSocket;
    let listener = StdListener::bind(("127.0.0.1", 0))?;
    let writer = std::net::TcpStream::connect(listener.local_addr()?)?;
    let (reader, _) = listener.accept()?;
    reader.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    writer.set_nodelay(true)?;
    Ok((reader.into_raw_socket() as i64, writer))
}

#[cfg(unix)]
type WakeWriter = std::os::unix::net::UnixStream;
#[cfg(windows)]
type WakeWriter = std::net::TcpStream;

struct WorkerInner {
    queue: Mutex<VecDeque<Arc<RequestState>>>,
    /// A wakeup is written and the loop has not taken the queue since.
    wake_pending: AtomicBool,
    waker: Mutex<WakeWriter>,
}

impl WorkerInner {
    fn push(&self, request: Arc<RequestState>) {
        self.queue.lock().unwrap().push_back(request);
        if !self.wake_pending.swap(true, Ordering::SeqCst) {
            // A full socket already holds a wakeup the loop has yet to read.
            let _ = self.waker.lock().unwrap().write(&[1]);
        }
    }
}

/// A worker: the requests queued for one event loop.
#[pyclass(frozen)]
pub struct HttpWorker {
    inner: Arc<WorkerInner>,
}

#[pymethods]
impl HttpWorker {
    /// The requests queued since the last call, oldest first.
    ///
    /// Call it when the worker's socket is readable, after reading what it
    /// holds: a request queued after this call wakes the loop again.
    #[pyo3(signature = () -> "list[HttpRequest]")]
    fn take(&self) -> Vec<HttpRequest> {
        self.inner.wake_pending.store(false, Ordering::SeqCst);
        let queued: Vec<_> = self.inner.queue.lock().unwrap().drain(..).collect();
        queued
            .into_iter()
            .map(|state| HttpRequest { state })
            .collect()
    }
}

/// The request line and headers, as ASGI puts them in a scope.
struct Head {
    method: String,
    path: String,
    raw_path: Bytes,
    query: Bytes,
    headers: Vec<(Bytes, Bytes)>,
    version: &'static str,
    client: Option<(String, u16)>,
    server: (String, u16),
    arrival_ns: u64,
    /// The Request Context fields the request carries, in their wire form.
    fields: Vec<(String, String)>,
}

enum BodyIn {
    /// Read before the request was handed over: all of it.
    Whole(Bytes),
    /// Still on the connection.
    Streaming {
        incoming: Incoming,
        // A cancelled receive leaves the bytes already read for the next one.
        buffered: Vec<u8>,
    },
    /// Deliver the last bytes before reporting the disconnect.
    Broken,
    /// All read.
    Done,
}

enum ResponseOut {
    /// The head is not sent: `start` holds it once the app has given it.
    Pending {
        head: Option<oneshot::Sender<Response<Body>>>,
        start: Option<Response<()>>,
        /// The app said trailers follow the body.
        trailers: bool,
    },
    /// The head is sent, and the body streams; `trailers` sends what
    /// follows it, when the app said trailers do.
    Streaming {
        body: mpsc::Sender<Bytes>,
        trailers: Option<oneshot::Sender<HeaderMap>>,
    },
    /// The body is all sent, and its trailers not yet: `headers` gathers
    /// them until the app sends the last.
    Trailers {
        tx: oneshot::Sender<HeaderMap>,
        headers: HeaderMap,
    },
    Done,
}

struct RequestState {
    head: Head,
    /// Async, so a `receive` cancelled while it reads leaves the body as it
    /// was rather than lose it.
    body: tokio::sync::Mutex<BodyIn>,
    response: Mutex<ResponseOut>,
    /// The client went away, or the request's body broke off.
    disconnected: CancellationToken,
    /// The app sent all of its response.
    completed: CancellationToken,
    /// The app gave up on a response whose body streams: it ends in an
    /// error, so the client cannot take it for a whole one.
    cut_off: CancellationToken,
    finished: AtomicBool,
    permit: Mutex<Option<OwnedSemaphorePermit>>,
    shared: Arc<Shared>,
    /// The request's span, until the app finishes the request.
    span: Mutex<Option<Span>>,
    /// The status the app started its response with; 0 before it did.
    status: std::sync::atomic::AtomicU16,
}

impl RequestState {
    /// Records that the app is done with the request, once.
    fn finished(&self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.completed.cancel();
        self.permit.lock().unwrap().take();
        self.shared.inflight.send_modify(|n| *n -= 1);
    }

    fn respond(&self, head: oneshot::Sender<Response<Body>>, start: Response<()>, body: Body) {
        let remaining = start
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let (parts, ()) = start.into_parts();
        let body = ResponseBody {
            inner: body,
            remaining,
            ended: false,
            cut: false,
            cut_off: Box::pin(self.cut_off.clone().cancelled_owned()),
            disconnected: self.disconnected.clone(),
            completed: self.completed.clone(),
        };
        let _ = head.send(Response::from_parts(parts, body.boxed_unsync()));
    }

    /// The app sent the last of the body: the response is complete, or
    /// waits for its trailers.
    fn body_ended(&self, response: &mut ResponseOut) {
        if let ResponseOut::Streaming { trailers, .. } =
            std::mem::replace(response, ResponseOut::Done)
        {
            match trailers {
                Some(tx) => {
                    *response = ResponseOut::Trailers {
                        tx,
                        headers: HeaderMap::new(),
                    }
                }
                None => self.completed.cancel(),
            }
        }
    }
}

impl Drop for RequestState {
    fn drop(&mut self) {
        // A request the app never finished, as when its task was lost.
        if !self.finished.swap(true, Ordering::SeqCst) {
            self.shared.inflight.send_modify(|n| *n -= 1);
        }
    }
}

/// A response's body, as hyper sends it. Dropped before the app completed
/// the response, the client went away: hyper drops a body it can no longer
/// send. Cut off by the app, it ends in an error, which closes the
/// connection (or resets the HTTP/2 stream) rather than end the body as if
/// it were whole.
struct ResponseBody {
    inner: Body,
    /// The bytes still to send of a body whose length the head declares:
    /// hyper drops a body once it has sent that many, before the app may
    /// have said it is done.
    remaining: Option<u64>,
    /// The body came to its end.
    ended: bool,
    cut: bool,
    cut_off: Pin<Box<WaitForCancellationFutureOwned>>,
    disconnected: CancellationToken,
    completed: CancellationToken,
}

impl hyper::body::Body for ResponseBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let this = self.get_mut();
        if this.cut {
            return Poll::Ready(None);
        }
        // What the app sent before it gave up goes out first.
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(remaining), Some(data)) = (this.remaining.as_mut(), frame.data_ref()) {
                    *remaining = remaining.saturating_sub(data.len() as u64);
                }
                return polled;
            }
            Poll::Ready(Some(Err(_))) => return polled,
            Poll::Ready(None) => this.ended = true,
            Poll::Pending => {}
        }
        if this.cut_off.as_mut().poll(cx).is_ready() {
            this.cut = true;
            return Poll::Ready(Some(Err(std::io::Error::other("the response was cut off"))));
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        !self.cut && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ResponseBody {
    fn drop(&mut self) {
        // All of it sent is no client gone, whether the app said it was done
        // yet or not.
        let sent = self.ended || self.remaining == Some(0);
        if !sent && !self.completed.is_cancelled() {
            self.disconnected.cancel();
        }
    }
}

/// What `send` raises once the client went away: an `OSError`, as ASGI 2.4
/// says, which frameworks stop a streamed response on.
fn client_gone() -> PyErr {
    PyConnectionResetError::new_err("client disconnected")
}

/// A request handed to the app.
#[pyclass(frozen)]
pub struct HttpRequest {
    state: Arc<RequestState>,
}

/// `(method, path, raw_path, query_string, headers, http_version, client,
/// server, arrival_ns)`, as an ASGI scope has them.
type HeadTuple<'py> = (
    &'py str,
    &'py str,
    Cow<'py, [u8]>,
    Cow<'py, [u8]>,
    Vec<(Cow<'py, [u8]>, Cow<'py, [u8]>)>,
    &'static str,
    Option<(String, u16)>,
    (String, u16),
    u64,
);

/// A body chunk, and whether more follow; `None` when the body broke off.
type Chunk = Option<(Cow<'static, [u8]>, bool)>;

#[pymethods]
impl HttpRequest {
    /// `(method, path, raw_path, query_string, headers, http_version, client,
    /// server, arrival_ns)`: the request as an ASGI scope has it, and when it
    /// arrived, in nanoseconds since the Unix epoch.
    #[pyo3(signature = () -> "tuple[str, str, bytes, bytes, list[tuple[bytes, bytes]], str, tuple[str, int] | None, tuple[str, int], int]")]
    fn head(&self) -> HeadTuple<'_> {
        let h = &self.state.head;
        (
            &h.method,
            &h.path,
            Cow::Borrowed(&h.raw_path[..]),
            Cow::Borrowed(&h.query[..]),
            h.headers
                .iter()
                .map(|(k, v)| (Cow::Borrowed(&k[..]), Cow::Borrowed(&v[..])))
                .collect(),
            h.version,
            h.client.clone(),
            h.server.clone(),
            h.arrival_ns,
        )
    }

    /// The whole body, when it was read before the request was handed over;
    /// `None` when it streams, through `receive_body`.
    #[pyo3(signature = () -> "bytes | None")]
    fn take_body(&self) -> Option<Cow<'static, [u8]>> {
        let mut body = self.state.body.try_lock().ok()?;
        match &mut *body {
            BodyIn::Whole(bytes) => {
                let bytes = std::mem::take(bytes);
                *body = BodyIn::Done;
                Some(Cow::Owned(bytes.to_vec()))
            }
            _ => None,
        }
    }

    /// The next chunk of the body, and whether more follow: `(b"", False)`
    /// once it is all read, and `None` when it broke off, as when the client
    /// went away while sending it.
    #[pyo3(signature = () -> "typing.Awaitable[tuple[bytes, bool] | None]")]
    fn receive_body<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        future_into_py(py, async move {
            let mut body = state.body.lock().await;
            let (incoming, buffered) = match &mut *body {
                BodyIn::Whole(bytes) => {
                    let bytes = std::mem::take(bytes);
                    *body = BodyIn::Done;
                    return Ok::<Chunk, PyErr>(Some((Cow::Owned(bytes.to_vec()), false)));
                }
                BodyIn::Done => return Ok(Some((Cow::Borrowed(&[][..]), false))),
                BodyIn::Broken => return Ok(None),
                BodyIn::Streaming { incoming, buffered } => (incoming, buffered),
            };

            // Hyper hands off HTTP/1 data one frame at a time. Once we have
            // data, give the connection a turn to supply another frame, but
            // never wait for the client to send more to finish this receive.
            let mut frames = 0;
            let more = loop {
                let next = if buffered.is_empty() {
                    match tokio::time::timeout(state.shared.read_timeout, incoming.frame()).await {
                        Ok(next) => next,
                        Err(_) => {
                            state.disconnected.cancel();
                            *body = BodyIn::Done;
                            return Ok(None);
                        }
                    }
                } else {
                    tokio::select! {
                        biased;
                        frame = incoming.frame() => frame,
                        _ = tokio::task::yield_now() => break true,
                    }
                };
                match next {
                    Some(Ok(frame)) => {
                        // Trailers are not given to the app.
                        let Ok(data) = frame.into_data() else {
                            continue;
                        };
                        buffered.extend_from_slice(&data);
                        if incoming.is_end_stream() {
                            break false;
                        }
                        frames += 1;
                        if data.is_empty()
                            || frames >= REQUEST_FRAMES
                            || buffered.len() >= EAGER_BODY as usize
                        {
                            break true;
                        }
                    }
                    Some(Err(_)) => {
                        state.disconnected.cancel();
                        let data = std::mem::take(buffered);
                        *body = BodyIn::Broken;
                        return Ok((!data.is_empty()).then_some((Cow::Owned(data), true)));
                    }
                    None => break false,
                }
            };
            let data = std::mem::take(buffered);
            if !more {
                *body = BodyIn::Done;
            }
            Ok(Some((Cow::Owned(data), more)))
        })
    }

    /// Resolves when the client goes away, the response is all sent, or the
    /// server shuts down: a long-lived response, as a stream of events,
    /// waiting for its client to go away ends then, rather than hold the
    /// shutdown to its deadline.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn wait_disconnect<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        future_into_py(py, async move {
            tokio::select! {
                _ = state.disconnected.cancelled() => {}
                _ = state.completed.cancelled() => {}
                _ = state.shared.stop.cancelled() => {}
            }
            Ok(())
        })
    }

    /// Whether the client went away.
    #[getter]
    fn disconnected(&self) -> bool {
        self.state.disconnected.is_cancelled()
    }

    /// The Request Context fields the request carries: `(name, value)` in
    /// their wire form.
    #[pyo3(signature = () -> "list[tuple[str, str]]")]
    fn fields(&self) -> Vec<(String, String)> {
        self.state.head.fields.clone()
    }

    /// The 25-byte context and the tracestate of the request's span; `None`
    /// without one.
    #[pyo3(signature = () -> "tuple[bytes, str] | None")]
    fn span_context(&self) -> Option<(Cow<'static, [u8]>, String)> {
        let span = self.state.span.lock().unwrap();
        let ctx = span.as_ref()?.span_context();
        Some((
            Cow::Owned(ctx.to_bytes().to_vec()),
            ctx.trace_state().header(),
        ))
    }

    /// Whether the request's span records: it is sampled, and not ended.
    #[getter]
    fn span_recording(&self) -> bool {
        self.state
            .span
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|span| span.is_recording())
    }

    /// Sets an attribute of the request's span. A value OpenTelemetry does
    /// not record is ignored.
    #[pyo3(signature = (key, value) -> "None")]
    fn span_set_attribute(&self, key: String, value: &Bound<'_, PyAny>) {
        let Some(value) = server_span::attribute_value(value) else {
            return;
        };
        if let Some(span) = self.state.span.lock().unwrap().as_mut() {
            span.set_attribute(KeyValue::new(key, value));
        }
    }

    /// Adds an event to the request's span.
    #[pyo3(signature = (name, attributes=None, timestamp_ns=None) -> "None")]
    fn span_add_event(
        &self,
        name: String,
        attributes: Option<Vec<(String, Bound<'_, PyAny>)>>,
        timestamp_ns: Option<u64>,
    ) {
        let attributes: Vec<KeyValue> = attributes
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, v)| server_span::attribute_value(&v).map(|v| KeyValue::new(k, v)))
            .collect();
        let at = timestamp_ns
            .map(|ns| UNIX_EPOCH + Duration::from_nanos(ns))
            .unwrap_or_else(SystemTime::now);
        if let Some(span) = self.state.span.lock().unwrap().as_mut() {
            span.add_event_with_timestamp(name, at, attributes);
        }
    }

    /// Sets the request span's status: 0 unset, 1 ok, 2 error.
    #[pyo3(signature = (code, description=None) -> "None")]
    fn span_set_status(&self, code: u8, description: Option<String>) {
        let status = match code {
            1 => Status::Ok,
            2 => Status::error(description.unwrap_or_default()),
            _ => Status::Unset,
        };
        if let Some(span) = self.state.span.lock().unwrap().as_mut() {
            span.set_status(status);
        }
    }

    /// Renames the request's span.
    #[pyo3(signature = (name) -> "None")]
    fn span_update_name(&self, name: String) {
        if let Some(span) = self.state.span.lock().unwrap().as_mut() {
            span.update_name(name);
        }
    }

    /// The response's status and headers: `http.response.start`. With
    /// `trailers`, the response ends with `send_trailers`, after its body.
    #[pyo3(signature = (status, headers, trailers=false) -> "None")]
    fn start_response(
        &self,
        status: u16,
        headers: Vec<(Vec<u8>, Vec<u8>)>,
        trailers: bool,
    ) -> PyResult<()> {
        let status = StatusCode::from_u16(status)
            .map_err(|_| PyValueError::new_err(format!("invalid HTTP status {status}")))?;
        let mut response = Response::new(());
        *response.status_mut() = status;
        append_headers(response.headers_mut(), headers, "header")?;
        match &mut *self.state.response.lock().unwrap() {
            ResponseOut::Pending {
                start,
                trailers: promised,
                ..
            } if start.is_none() => {
                self.state
                    .status
                    .store(response.status().as_u16(), Ordering::SeqCst);
                *start = Some(response);
                *promised = trailers;
                Ok(())
            }
            _ => Err(PyRuntimeError::new_err(
                "ASGI: 'http.response.start' sent after the response started",
            )),
        }
    }

    /// A chunk of the response's body: `http.response.body`. `more` says
    /// whether others follow. Returns False when the chunk could not be
    /// taken without waiting: send it with `send_body_wait` instead.
    /// Raises `ConnectionResetError` once the client went away.
    #[pyo3(signature = (data, more) -> "bool")]
    fn send_body(&self, data: &[u8], more: bool) -> PyResult<bool> {
        let state = &self.state;
        if state.disconnected.is_cancelled() {
            return Err(client_gone());
        }
        let mut response = state.response.lock().unwrap();
        match &mut *response {
            ResponseOut::Pending {
                head,
                start,
                trailers,
            } => {
                let (Some(tx), Some(start)) = (head.take(), start.take()) else {
                    return Err(PyRuntimeError::new_err(
                        "ASGI: 'http.response.body' sent before 'http.response.start'",
                    ));
                };
                if !more && !*trailers {
                    let body = Full::new(Bytes::copy_from_slice(data))
                        .map_err(|never| match never {})
                        .boxed_unsync();
                    *response = ResponseOut::Done;
                    state.completed.cancel();
                    state.respond(tx, start, body);
                    return Ok(true);
                }
                let (body_tx, body_rx) = mpsc::channel(RESPONSE_CHUNKS);
                if !data.is_empty() {
                    let _ = body_tx.try_send(Bytes::copy_from_slice(data));
                }
                let (trailers_tx, trailers_rx) = trailers.then(oneshot::channel).unzip();
                state.respond(tx, start, channel_body(body_rx, trailers_rx));
                *response = ResponseOut::Streaming {
                    body: body_tx,
                    trailers: trailers_tx,
                };
                if !more {
                    state.body_ended(&mut response);
                }
                Ok(true)
            }
            ResponseOut::Streaming { body, .. } => {
                if !data.is_empty() {
                    match body.try_send(Bytes::copy_from_slice(data)) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => return Ok(false),
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            state.disconnected.cancel();
                            return Err(client_gone());
                        }
                    }
                }
                if !more {
                    state.body_ended(&mut response);
                }
                Ok(true)
            }
            ResponseOut::Trailers { .. } => Err(PyRuntimeError::new_err(
                "ASGI: 'http.response.body' sent after response body ended",
            )),
            ResponseOut::Done => Err(PyRuntimeError::new_err(
                "ASGI: 'http.response.body' sent after the response completed",
            )),
        }
    }

    /// `send_body`, waiting for room for the chunk.
    #[pyo3(signature = (data, more) -> "typing.Awaitable[None]")]
    fn send_body_wait<'py>(
        &self,
        py: Python<'py>,
        data: Vec<u8>,
        more: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        if state.disconnected.is_cancelled() {
            return Err(client_gone());
        }
        let tx = match &*state.response.lock().unwrap() {
            ResponseOut::Streaming { body, .. } => body.clone(),
            _ => {
                return Err(PyRuntimeError::new_err(
                    "send_body_wait() can only be called on a streaming response",
                ));
            }
        };
        future_into_py(py, async move {
            if !data.is_empty() && tx.send(Bytes::from(data)).await.is_err() {
                state.disconnected.cancel();
                return Err(client_gone());
            }
            if !more {
                state.body_ended(&mut state.response.lock().unwrap());
            }
            Ok(())
        })
    }

    /// The response's trailers: `http.response.trailers`, after the last of
    /// its body. `more` says whether others follow; all are sent together,
    /// once none do. Raises `ConnectionResetError` once the client went
    /// away.
    #[pyo3(signature = (headers, more) -> "None")]
    fn send_trailers(&self, headers: Vec<(Vec<u8>, Vec<u8>)>, more: bool) -> PyResult<()> {
        let state = &self.state;
        if state.disconnected.is_cancelled() {
            return Err(client_gone());
        }
        let mut sent = HeaderMap::new();
        append_headers(&mut sent, headers, "trailer")?;
        let mut response = state.response.lock().unwrap();
        match &mut *response {
            ResponseOut::Trailers { headers, .. } => {
                for (name, value) in &sent {
                    headers.append(name, value.clone());
                }
            }
            ResponseOut::Pending {
                trailers: false, ..
            }
            | ResponseOut::Streaming { trailers: None, .. } => {
                return Err(PyRuntimeError::new_err(
                    "ASGI: 'http.response.trailers' sent for a response started without 'trailers'",
                ));
            }
            ResponseOut::Pending { .. } | ResponseOut::Streaming { .. } => {
                return Err(PyRuntimeError::new_err(
                    "ASGI: 'http.response.trailers' sent before response body ended",
                ));
            }
            ResponseOut::Done => {
                return Err(PyRuntimeError::new_err(
                    "ASGI: 'http.response.trailers' sent after the response completed",
                ));
            }
        }
        if !more
            && let ResponseOut::Trailers { tx, headers } =
                std::mem::replace(&mut *response, ResponseOut::Done)
        {
            // Complete before hyper has the trailers: it may drop the
            // body once it sent them, without polling it to its end.
            state.completed.cancel();
            let _ = tx.send(headers);
        }
        Ok(())
    }

    /// The app returned. A response it never started is a 500; one whose
    /// body it never finished is cut off.
    #[pyo3(signature = () -> "None")]
    fn finish(&self) {
        self.end(false, None);
    }

    /// The app raised: answered with a 500 if it had not started its
    /// response, and cut off if it had. The exception, its type's name,
    /// message and traceback, is recorded on the request's span.
    #[pyo3(signature = (type_name, message, stacktrace) -> "None")]
    fn fail(&self, type_name: String, message: String, stacktrace: String) {
        let exception = Exception {
            type_name,
            message,
            stacktrace,
        };
        self.end(true, Some(exception));
    }

    /// Whether the app started its response.
    #[getter]
    fn started(&self) -> bool {
        !matches!(
            &*self.state.response.lock().unwrap(),
            ResponseOut::Pending { start: None, .. }
        )
    }
}

impl HttpRequest {
    fn end(&self, failed: bool, exception: Option<Exception>) {
        let state = &self.state;
        // The status the client is answered with, when the app has said.
        let mut status = match state.status.load(Ordering::SeqCst) {
            0 => None,
            code => Some(code),
        };
        {
            let mut response = state.response.lock().unwrap();
            match std::mem::replace(&mut *response, ResponseOut::Done) {
                ResponseOut::Pending {
                    head,
                    start,
                    trailers,
                } => {
                    if let Some(tx) = head {
                        match start {
                            // Started with trailers, and no body or trailers
                            // sent: cut off, as an unfinished body is.
                            Some(start) if !failed && trailers => {
                                state.cut_off.cancel();
                                let (_, rx) = mpsc::channel(1);
                                state.respond(tx, start, channel_body(rx, None));
                            }
                            // Started, with no body sent: an empty one.
                            Some(start) if !failed => {
                                state.completed.cancel();
                                state.respond(tx, start, empty_body());
                            }
                            _ => {
                                status = Some(500);
                                let _ = tx.send(internal_error());
                            }
                        }
                    }
                }
                // An unfinished body, or one whose trailers never came: cut
                // off before the senders go, so the body ends in an error,
                // not as if it were whole.
                unfinished @ (ResponseOut::Streaming { .. } | ResponseOut::Trailers { .. }) => {
                    state.cut_off.cancel();
                    drop(unfinished);
                }
                ResponseOut::Done => {}
            }
        }
        if let Some(span) = state.span.lock().unwrap().take() {
            server_span::finish(span, status, exception);
        }
        state.finished();
    }
}

fn empty_body() -> Body {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn internal_error() -> Response<Body> {
    let body = Full::new(Bytes::from_static(b"Internal Server Error"))
        .map_err(|never| match never {})
        .boxed_unsync();
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// An empty response of `status` to a request of `version`. On HTTP/1 it
/// closes the connection: one answered before its request was read whole
/// leaves the rest of it on the connection, which can carry no other. HTTP/2
/// has no such header, and needs none: the request's stream ends alone.
fn status_response(status: StatusCode, version: Version) -> Response<Body> {
    let mut response = Response::new(empty_body());
    *response.status_mut() = status;
    if matches!(version, Version::HTTP_10 | Version::HTTP_11) {
        response
            .headers_mut()
            .insert(http::header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// The body `rx` streams, then the trailers `trailers` sends, if any.
fn channel_body(
    mut rx: mpsc::Receiver<Bytes>,
    mut trailers: Option<oneshot::Receiver<HeaderMap>>,
) -> Body {
    let frames = futures::stream::poll_fn(move |cx| {
        if let Some(data) = ready!(rx.poll_recv(cx)) {
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
        let Some(rx) = trailers.as_mut() else {
            return Poll::Ready(None);
        };
        let sent = ready!(Pin::new(rx).poll(cx));
        trailers = None;
        Poll::Ready(sent.ok().map(|headers| Ok(Frame::trailers(headers))))
    });
    StreamBody::new(frames).boxed_unsync()
}

/// Appends `headers` to `map`; `kind`, "header" or "trailer", names them in
/// the error for one that is invalid.
fn append_headers(
    map: &mut HeaderMap,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    kind: &str,
) -> PyResult<()> {
    for (name, value) in headers {
        let name = HeaderName::from_bytes(&name).map_err(|_| {
            PyValueError::new_err(format!(
                "invalid response {kind} name {:?}",
                String::from_utf8_lossy(&name)
            ))
        })?;
        let value = HeaderValue::from_bytes(&value).map_err(|_| {
            PyValueError::new_err(format!("invalid value for response {kind} {name}"))
        })?;
        map.append(name, value);
    }
    Ok(())
}

/// Accepts connections until stopped, then closes them as their requests
/// are answered, or at once when aborted.
async fn serve(shared: Arc<Shared>, listener: tokio::net::TcpListener) {
    let mut builder = auto::Builder::new(TokioExecutor::new());
    // hyper times nothing out without a timer: with one, a client slow to
    // send an HTTP/1 request's headers is closed. HTTP/2 has no such
    // deadline in hyper; each connection's idle deadline (below) is it.
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(shared.read_timeout);
    builder.http2().timer(TokioTimer::new());
    let connections = Arc::new(watch::Sender::new(0usize));
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                // A connection that failed before it was accepted, or too
                // many open files: try again shortly, rather than spin.
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            },
            _ = shared.stop.cancelled() => break,
        };
        let _ = stream.set_nodelay(true);
        let local = stream.local_addr().ok();
        let activity = Arc::new(Activity::new());
        let conn_shared = shared.clone();
        let conn_activity = activity.clone();
        let service = hyper::service::service_fn(move |request| {
            let active = conn_activity.begin();
            let response = handle(conn_shared.clone(), peer, local, request);
            async move {
                // In progress until its response's body is sent, or dropped.
                let response = response.await?;
                Ok::<_, Infallible>(response.map(|body| {
                    ActiveBody {
                        inner: body,
                        _active: active,
                    }
                    .boxed_unsync()
                }))
            }
        });
        let conn = builder
            .serve_connection(TokioIo::new(stream), service)
            .into_owned();
        connections.send_modify(|n| *n += 1);
        let shared = shared.clone();
        let connections = connections.clone();
        tokio::spawn(async move {
            let mut conn = std::pin::pin!(conn);
            let mut closing = false;
            loop {
                tokio::select! {
                    _ = conn.as_mut() => break,
                    _ = shared.abort.cancelled() => break,
                    _ = shared.stop.cancelled(), if !closing => {
                        conn.as_mut().graceful_shutdown();
                        activity.touch();
                        closing = true;
                    }
                    // A connection with no request in progress for
                    // read_timeout, as one stalled in a request's headers,
                    // is closed gracefully; one still open, and still with
                    // none, a read_timeout later is dropped: an unfinished
                    // HTTP/2 header block keeps a graceful close waiting.
                    _ = activity.idle_for(shared.read_timeout) => {
                        if closing {
                            break;
                        }
                        conn.as_mut().graceful_shutdown();
                        activity.touch();
                        closing = true;
                    }
                }
            }
            connections.send_modify(|n| *n -= 1);
        });
    }
    drop(listener);
    let mut open = connections.subscribe();
    tokio::select! {
        _ = open.wait_for(|n| *n == 0) => {}
        _ = shared.abort.cancelled() => {}
    }
    shared.closed.cancel();
}

/// Whether a connection has a request in progress, and since when it has
/// had none: a request is in progress from its headers' arrival until its
/// response's body is sent, or dropped.
struct Activity {
    active: AtomicUsize,
    idle_since: Mutex<tokio::time::Instant>,
}

impl Activity {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            idle_since: Mutex::new(tokio::time::Instant::now()),
        }
    }

    /// Restarts the time without a request in progress.
    fn touch(&self) {
        *self.idle_since.lock().unwrap() = tokio::time::Instant::now();
    }

    /// A request in progress, until the guard is dropped.
    fn begin(self: &Arc<Self>) -> ActiveRequest {
        self.active.fetch_add(1, Ordering::SeqCst);
        ActiveRequest(self.clone())
    }

    /// Resolves once the connection has had no request in progress for
    /// `timeout`.
    async fn idle_for(&self, timeout: Duration) {
        loop {
            if self.active.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(timeout).await;
                continue;
            }
            let deadline = *self.idle_since.lock().unwrap() + timeout;
            if tokio::time::Instant::now() >= deadline && self.active.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep_until(deadline).await;
        }
    }
}

struct ActiveRequest(Arc<Activity>);

/// A response's body, its request in progress until it is dropped.
struct ActiveBody {
    inner: Body,
    _active: ActiveRequest,
}

impl hyper::body::Body for ActiveBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        Pin::new(&mut self.get_mut().inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        *self.0.idle_since.lock().unwrap() = tokio::time::Instant::now();
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether `name` can be a Request Context field's: what the parser lets a
/// declaration have, kebab-case, 1 to 63 lowercase letters, digits and
/// hyphens, from a letter to a letter or digit.
fn valid_field_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let (Some(first), Some(last)) = (bytes.first(), bytes.last()) else {
        return false;
    };
    bytes.len() <= 63
        && first.is_ascii_lowercase()
        && *last != b'-'
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Marks a request disconnected if hyper drops its handling before the app
/// answers: the client went away.
struct Disconnect(Option<Arc<RequestState>>);

impl Drop for Disconnect {
    fn drop(&mut self) {
        if let Some(state) = self.0.take() {
            state.disconnected.cancel();
        }
    }
}

async fn handle(
    shared: Arc<Shared>,
    peer: SocketAddr,
    local: Option<SocketAddr>,
    request: http::Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    let arrival = SystemTime::now();
    let arrival_ns = arrival
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let (parts, incoming) = request.into_parts();
    let version = match parts.version {
        Version::HTTP_10 => "1.0",
        Version::HTTP_2 => "2",
        Version::HTTP_3 => "3",
        _ => "1.1",
    };
    let span = shared.tracer.as_ref().map(|(tracer, core)| {
        server_span::start(tracer, core.redactor(), &parts, peer, arrival, version)
    });
    // A request answered before the app sees it, its span ended with it.
    let early = |span: Option<Span>, status: StatusCode| {
        if let Some(span) = span {
            server_span::finish(span, Some(status.as_u16()), None);
        }
        Ok(status_response(status, parts.version))
    };
    let Some(worker) = shared.worker() else {
        return early(span, StatusCode::SERVICE_UNAVAILABLE);
    };

    let declared = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let body = if incoming.is_end_stream() {
        BodyIn::Whole(Bytes::new())
    } else if declared.is_some_and(|n| n <= EAGER_BODY) {
        // Bounded, and given up on at shutdown: the app has not seen the
        // request, so a client slow to send its body holds nothing for long.
        let read = tokio::time::timeout(shared.read_timeout, incoming.collect());
        tokio::select! {
            read = read => match read {
                Ok(Ok(collected)) => BodyIn::Whole(collected.to_bytes()),
                // The client went away while sending it.
                Ok(Err(_)) => return early(span, StatusCode::BAD_REQUEST),
                Err(_) => return early(span, StatusCode::REQUEST_TIMEOUT),
            },
            _ = shared.stop.cancelled() => return early(span, StatusCode::SERVICE_UNAVAILABLE),
        }
    } else {
        BodyIn::Streaming {
            incoming,
            buffered: Vec::new(),
        }
    };
    // Taken once the body is read, so a client slow to send it holds up no
    // other request.
    // Waiting for one is given up on at shutdown too: the app has not seen
    // the request.
    let permit = match &shared.limit {
        Some(limit) => tokio::select! {
            permit = limit.clone().acquire_owned() => match permit {
                Ok(permit) => Some(permit),
                Err(_) => return early(span, StatusCode::SERVICE_UNAVAILABLE),
            },
            _ = shared.stop.cancelled() => return early(span, StatusCode::SERVICE_UNAVAILABLE),
        },
        None => None,
    };

    let raw_path = parts.uri.path();
    let path = percent_encoding::percent_decode_str(raw_path)
        .decode_utf8_lossy()
        .into_owned();
    let mut headers: Vec<(Bytes, Bytes)> = Vec::with_capacity(parts.headers.len() + 1);
    // HTTP/2 names the host in the request's authority, not a header.
    if !parts.headers.contains_key(HOST)
        && let Some(authority) = parts.uri.authority()
    {
        headers.push((
            Bytes::from_static(b"host"),
            Bytes::copy_from_slice(authority.as_str().as_bytes()),
        ));
    }
    // HTTP/2 may split the cookies into a header each, which an HTTP/1
    // app reads as one, joined with "; " (RFC 9113, section 8.2.3).
    let split_cookies =
        parts.version == Version::HTTP_2 && parts.headers.get_all(COOKIE).iter().nth(1).is_some();
    let mut fields = Vec::new();
    for (name, value) in &parts.headers {
        if split_cookies && name == COOKIE {
            continue;
        }
        if let Some(field) = name.as_str().strip_prefix(FIELD_HEADER_PREFIX)
            && let Ok(value) = value.to_str()
            && valid_field_name(field)
            && !fields.iter().any(|(f, _)| f == field)
        {
            fields.push((field.to_string(), value.to_string()));
        }
        headers.push((
            Bytes::copy_from_slice(name.as_str().as_bytes()),
            Bytes::copy_from_slice(value.as_bytes()),
        ));
    }
    if split_cookies {
        let joined: Vec<&[u8]> = parts
            .headers
            .get_all(COOKIE)
            .iter()
            .map(|v| v.as_bytes())
            .collect();
        headers.push((
            Bytes::from_static(b"cookie"),
            Bytes::from(joined.join(&b"; "[..])),
        ));
    }
    let server = local
        .map(|a| (a.ip().to_string(), a.port()))
        .unwrap_or_else(|| ("0.0.0.0".to_string(), 0));

    let (head_tx, head_rx) = oneshot::channel();
    let state = Arc::new(RequestState {
        head: Head {
            method: parts.method.as_str().to_string(),
            path,
            raw_path: Bytes::copy_from_slice(raw_path.as_bytes()),
            query: Bytes::copy_from_slice(parts.uri.query().unwrap_or("").as_bytes()),
            headers,
            version,
            client: Some((peer.ip().to_string(), peer.port())),
            server,
            arrival_ns,
            fields,
        },
        body: tokio::sync::Mutex::new(body),
        response: Mutex::new(ResponseOut::Pending {
            head: Some(head_tx),
            start: None,
            trailers: false,
        }),
        disconnected: CancellationToken::new(),
        completed: CancellationToken::new(),
        cut_off: CancellationToken::new(),
        finished: AtomicBool::new(false),
        permit: Mutex::new(permit),
        shared: shared.clone(),
        span: Mutex::new(span),
        status: std::sync::atomic::AtomicU16::new(0),
    });
    shared.inflight.send_modify(|n| *n += 1);
    let mut guard = Disconnect(Some(state.clone()));
    worker.push(state);
    let response = head_rx.await.unwrap_or_else(|_| internal_error());
    guard.0 = None;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_responses_close_http1_connections_only() {
        for version in [Version::HTTP_10, Version::HTTP_11] {
            let response = status_response(StatusCode::REQUEST_TIMEOUT, version);
            assert_eq!(response.headers()[http::header::CONNECTION], "close");
        }
        // HTTP/2 forbids connection-specific headers.
        let response = status_response(StatusCode::REQUEST_TIMEOUT, Version::HTTP_2);
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(response.headers().get(http::header::CONNECTION).is_none());
    }
}
