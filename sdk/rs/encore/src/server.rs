//! HTTP/1.1 and HTTP/2 (`h2c`) server for [`crate::run`].

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{Request, Response};
use http_body::{Body, Frame, SizeHint};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tower_service::Service;

use crate::Error;
use crate::opentelemetry::KeyValue;
use crate::opentelemetry::trace::{FutureExt as _, Status, TraceContextExt as _};
use crate::shutdown::ShutdownResult;

/// The incoming HTTP request body passed to services served by [`crate::run`].
///
/// Wraps the server's underlying streaming body so application code does not
/// depend directly on `hyper`. Implements [`http_body::Body`] with
/// `Data = bytes::Bytes`, so frameworks such as `axum::Router` and
/// `tonic::service::Routes` accept it automatically.
#[derive(Debug)]
pub struct Incoming(hyper::body::Incoming);

impl Body for Incoming {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.get_mut().0)
            .poll_frame(cx)
            .map_err(|err| Error::internal(format!("failed to read request body: {err}")))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
}

/// Returns the `host:port` address the service should listen on.
///
/// Reads `ENCORE_LISTEN_ADDR` when set by Encore, otherwise `0.0.0.0:PORT`
/// (defaulting `PORT` to `8080`).
pub fn listen_addr() -> String {
    if let Ok(addr) = std::env::var("ENCORE_LISTEN_ADDR")
        && !addr.is_empty()
    {
        return addr;
    }
    let port = std::env::var("PORT")
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "8080".to_string());
    format!("0.0.0.0:{port}")
}

/// Binds [`listen_addr`], starts subscriptions (if enabled), serves `service`
/// over HTTP/1.1 and `h2c`, and drains cleanly on shutdown.
pub(crate) async fn serve<S, ResBody>(
    service: S,
    tracing: bool,
    signals: bool,
    subscriptions: bool,
) -> Result<(), Error>
where
    S: Service<Request<Incoming>, Response = Response<ResBody>> + Clone + Send + 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
    S::Future: Send + 'static,
    ResBody: Body<Data = Bytes> + Send + 'static,
    ResBody::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
{
    let addr = listen_addr();
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|err| Error::internal(format!("encore: failed to listen on {addr}: {err}")))?;

    // Initialize runtime eagerly and start subscriptions once bound.
    crate::runtime::core();
    if tracing {
        crate::runtime::register_otel_globals();
    }
    if subscriptions {
        crate::pubsub::start_registered();
    }

    let stop: Pin<Box<dyn std::future::Future<Output = ()> + Send>> = if signals {
        Box::pin(crate::shutdown::signal())
    } else {
        Box::pin(crate::shutdown::wait_for_begin())
    };
    tokio::pin!(stop);

    let graceful = GracefulShutdown::new();
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(std::time::Duration::from_secs(10));
    builder.http2().timer(TokioTimer::new());

    loop {
        tokio::select! {
            biased;
            () = &mut stop => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(conn) => conn,
                    Err(err) => {
                        tracing::error!("encore: accept failed: {err}");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let io = TokioIo::new(stream);
                let svc = service.clone();
                let hyper_svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let mut svc = svc.clone();
                    async move {
                        let req = req.map(Incoming);
                        if tracing {
                            let ctx = crate::telemetry::http::start_span(&req);
                            let res = call_service(&mut svc, req).with_context(ctx.clone()).await;
                            let span = ctx.span();
                            match &res {
                                Ok(resp) => {
                                    let status = resp.status();
                                    span.set_attribute(KeyValue::new(
                                        "http.response.status_code",
                                        i64::from(status.as_u16()),
                                    ));
                                    if status.is_server_error() {
                                        span.set_attribute(KeyValue::new(
                                            "error.type",
                                            status.as_str().to_owned(),
                                        ));
                                        span.set_status(Status::error(""));
                                    }
                                }
                                Err(err) => {
                                    span.set_status(Status::error(err.to_string()));
                                }
                            }
                            span.end();
                            res
                        } else {
                            // No span, but the request still has its Request
                            // Context.
                            let ctx = crate::reqctx::extract(
                                &crate::opentelemetry::Context::new(),
                                req.headers(),
                            );
                            call_service(&mut svc, req).with_context(ctx).await
                        }
                    }
                });
                let conn = builder.serve_connection_with_upgrades(io, hyper_svc);
                let fut = graceful.watch(conn.into_owned());
                tokio::spawn(async move {
                    if let Err(err) = fut.await {
                        tracing::debug!("encore: connection closed with error: {err}");
                    }
                });
            }
        }
    }

    // Stop accepting new connections and wait for active requests to drain
    // before Encore closes infrastructure connections (bounded by the shutdown
    // deadline).
    drop(listener);
    let cleanup = crate::runtime::core().shutdown_controller().cleanup();
    tokio::select! {
        () = graceful.shutdown() => {}
        _ = cleanup => {}
    }

    match crate::shutdown::drained().await {
        ShutdownResult::Success => Ok(()),
        ShutdownResult::Timeout => Err(Error::internal(
            "encore: shutdown did not complete within its deadline",
        )),
        ShutdownResult::Failed => Err(Error::internal("encore: shutdown cleanup failed")),
    }
}

async fn call_service<S, ResBody>(
    svc: &mut S,
    req: Request<Incoming>,
) -> Result<Response<ResBody>, Error>
where
    S: Service<Request<Incoming>, Response = Response<ResBody>>,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
{
    std::future::poll_fn(|cx| svc.poll_ready(cx))
        .await
        .map_err(|err| Error::internal(err.into().to_string()))?;
    svc.call(req)
        .await
        .map_err(|err| Error::internal(err.into().to_string()))
}
