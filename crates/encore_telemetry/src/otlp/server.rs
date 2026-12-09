//! Owned OTLP/gRPC transport with public health and bounded connection shutdown.

use std::future::Future;
use std::net::SocketAddr;

use hyper::rt::Executor;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::conn::auto,
    service::TowerToHyperService,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tonic::service::Routes;
use tonic_health::pb::health_server::{Health, HealthServer};

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("failed to bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("server error: {0}")]
    Serve(#[from] std::io::Error),
}

pub async fn bind(addr: SocketAddr) -> Result<TcpListener, ServeError> {
    TcpListener::bind(addr)
        .await
        .map_err(|source| ServeError::Bind { addr, source })
}

/// Tracks connection futures and Hyper's independently spawned HTTP/2 streams.
#[derive(Clone)]
struct OwnedExecutor {
    tasks: TaskTracker,
    force: CancellationToken,
    streams: Option<TaskTracker>,
}

impl<F> Executor<F> for OwnedExecutor
where
    F: Future + Send + 'static,
    F::Output: Send,
{
    fn execute(&self, future: F) {
        if self.force.is_cancelled() {
            return;
        }
        let force = self.force.clone();
        // Register before spawning so unpolled tasks also hold their scope open.
        let token = self.streams.as_ref().map(TaskTracker::token);
        self.tasks.spawn(async move {
            let _token = token;
            tokio::select! {
                biased;
                _ = force.cancelled() => {},
                _ = future => {},
            }
        });
    }
}

/// Cancels tracked work even when the server future is never polled.
struct ConnectionOwner(OwnedExecutor);

impl Drop for ConnectionOwner {
    fn drop(&mut self) {
        self.0.force.cancel();
        self.0.tasks.close();
    }
}

/// Serves `routes` and public health, which takes precedence over `routes`.
/// Shutdown allows `grace` for connections, then cancels and joins all streams.
/// At most 256 connections share the listener; acceptance waits for a slot.
/// Known network/resource errors and Unix `EPERM` retry after 100ms, interruptible by shutdown.
/// Other accept errors stop serving and drain owned work.
/// Connections retire after 60s from acceptance (GOAWAY for established HTTP/2),
/// with at most 10s to finish streams before cancellation and joining. Activity does not extend
/// this bound; clients must reconnect, including health Watch subscribers.
/// The server-wide `grace` takes precedence during shutdown.
/// Dropping the future cancels all owned connections and streams.
pub fn serve_otlp_grpc(
    listener: TcpListener,
    routes: Routes,
    health: HealthServer<impl Health>,
    shutdown: CancellationToken,
    grace: std::time::Duration,
) -> impl Future<Output = Result<(), ServeError>> + Send {
    serve_core(
        listener,
        routes,
        health,
        shutdown,
        grace,
        false,
        |socket| async { Ok(socket) },
    )
}

/// Serves gRPC and HTTP routes on one plaintext listener.
pub fn serve_otlp(
    listener: TcpListener,
    routes: Routes,
    health: HealthServer<impl Health>,
    shutdown: CancellationToken,
    grace: std::time::Duration,
) -> impl Future<Output = Result<(), ServeError>> + Send {
    serve_core(
        listener,
        routes,
        health,
        shutdown,
        grace,
        true,
        |socket| async { Ok(socket) },
    )
}

/// TLS counterpart of [`serve_otlp_grpc`]. Handshakes share the connection bound
/// (256) and are limited to 10s. Failed handshakes affect only that connection.
/// The caller supplies validated certificates and an explicit crypto provider.
#[cfg(feature = "server-tls")]
pub fn serve_otlp_grpc_tls(
    listener: TcpListener,
    routes: Routes,
    health: HealthServer<impl Health>,
    shutdown: CancellationToken,
    grace: std::time::Duration,
    config: std::sync::Arc<rustls::ServerConfig>,
) -> impl Future<Output = Result<(), ServeError>> + Send {
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    serve_core(
        listener,
        routes,
        health,
        shutdown,
        grace,
        false,
        move |socket| {
            let acceptor = acceptor.clone();
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(10), acceptor.accept(socket))
                    .await
                    .map_err(std::io::Error::other)?
            }
        },
    )
}

fn retry_accept_error(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if matches!(
        error.raw_os_error(),
        Some(
            // Firewall rules can reject one connection without invalidating the listener.
            libc::EPERM
                | libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::ENETDOWN
                | libc::EPROTO
                | libc::ENOPROTOOPT
                | libc::EHOSTDOWN
                | libc::EHOSTUNREACH
                | libc::EOPNOTSUPP
                | libc::ENETUNREACH
        )
    ) {
        return true;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if error.raw_os_error() == Some(libc::ENONET) {
        return true;
    }
    // Winsock descriptor/buffer pressure and transient network failures.
    #[cfg(windows)]
    if matches!(
        error.raw_os_error(),
        Some(
            10004
                | 10024
                | 10035
                | 10050
                | 10051
                | 10052
                | 10053
                | 10054
                | 10055
                | 10060
                | 10061
                | 10064
                | 10065
        )
    ) {
        return true;
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
    )
}

fn serve_core<F, Fut, IO>(
    listener: TcpListener,
    routes: Routes,
    health: HealthServer<impl Health>,
    shutdown: CancellationToken,
    grace: std::time::Duration,
    http1: bool,
    transport: F,
) -> impl Future<Output = Result<(), ServeError>> + Send
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: Future<Output = std::io::Result<IO>> + Send + 'static,
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // Capture outside the async block: unpolled drop must cancel owned work.
    let owner = ConnectionOwner(OwnedExecutor {
        tasks: TaskTracker::new(),
        force: CancellationToken::new(),
        streams: None,
    });
    async move {
        let owner = owner;
        let result = {
            let routes = Routes::from(
                Routes::new(
                    health
                        .max_decoding_message_size(4096)
                        .max_encoding_message_size(4096),
                )
                .into_axum_router()
                .fallback_service(routes.into_axum_router()),
            )
            .prepare();
            let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(256));
            let result = loop {
                // Backpressure before accept avoids an extra descriptor at capacity.
                let permit = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break Ok(()),
                    permit = permits.clone().acquire_owned() => permit.expect("connection pool stays open"),
                };
                let accepted = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break Ok(()),
                    accepted = listener.accept() => accepted,
                };
                let (socket, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) if retry_accept_error(&error) => {
                        // Per-peer errors and descriptor pressure must not stop serving.
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => break Ok(()),
                            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
                        }
                        continue;
                    }
                    Err(error) => break Err(ServeError::Serve(error)),
                };
                if socket.set_nodelay(true).is_err() {
                    continue;
                }
                // No handshake is polled in the accept loop.
                let transport = transport(socket);
                let routes = routes.clone();
                let shutdown = shutdown.clone();
                let streams = TaskTracker::new();
                let executor = OwnedExecutor {
                    tasks: owner.0.tasks.clone(),
                    force: owner.0.force.child_token(),
                    streams: Some(streams.clone()),
                };
                // Capture the guard outside async, including unpolled owner cancellation.
                let stream_owner = executor.force.clone().drop_guard();
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
                owner.0.execute(async move {
                    let _permit = permit;
                    let _stream_owner = stream_owner;
                    let socket = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return,
                        result = transport => match result { Ok(io) => io, Err(_) => return },
                    };
                    {
                        let mut builder = auto::Builder::new(executor.clone());
                        if http1 {
                            builder
                                .http1()
                                .timer(TokioTimer::new())
                                .header_read_timeout(std::time::Duration::from_secs(10))
                                .max_buf_size(16 * 1024);
                        } else {
                            builder = builder.http2_only();
                        }
                        builder
                            .http2()
                            .max_concurrent_streams(32)
                            .max_header_list_size(16 * 1024);
                        let connection = builder.serve_connection(
                            TokioIo::new(socket),
                            TowerToHyperService::new(routes),
                        );
                        tokio::pin!(connection);
                        tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => {
                                connection.as_mut().graceful_shutdown();
                                let _ = connection.await;
                            },
                            _ = tokio::time::sleep_until(deadline) => {
                                connection.as_mut().graceful_shutdown();
                                tokio::select! {
                                    biased;
                                    _ = shutdown.cancelled() => {
                                        let _ = connection.await;
                                    },
                                    _ = tokio::time::timeout(
                                        std::time::Duration::from_secs(10),
                                        &mut connection,
                                    ) => {},
                                }
                            },
                            _ = &mut connection => {},
                        }
                    }
                    executor.force.cancel();
                    streams.close();
                    // Keep the slot until independently spawned stream destructors finish.
                    streams.wait().await;
                });
            };
            drop(listener);
            shutdown.cancel();
            result
        };
        owner.0.tasks.close();
        if tokio::time::timeout(grace, owner.0.tasks.wait())
            .await
            .is_err()
        {
            owner.0.force.cancel();
            owner.0.tasks.wait().await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp::collector::trace::v1::{
        ExportTraceServiceRequest, ExportTraceServiceResponse,
        trace_service_server::{TraceService, TraceServiceServer},
    };
    use std::sync::Arc;
    use std::time::Duration;
    use tonic_health::pb::{
        HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
    };

    struct Receiver(Arc<()>, Option<Arc<std::sync::atomic::AtomicUsize>>);

    struct ActiveStream(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for ActiveStream {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tonic::async_trait]
    impl TraceService for Receiver {
        async fn export(
            &self,
            _: tonic::Request<ExportTraceServiceRequest>,
        ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
            let _ = &self.0;
            if let Some(active) = &self.1 {
                active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _guard = ActiveStream(active.clone());
                std::future::pending::<()>().await;
            }
            Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
        }
    }

    #[test]
    fn accept_errors_retry_only_transient_failures() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionRefused,
            ErrorKind::Interrupted,
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
        ] {
            assert!(retry_accept_error(&Error::from(kind)), "{kind:?}");
        }
        #[cfg(unix)]
        for code in [
            libc::EPERM,
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ENETDOWN,
            libc::EPROTO,
            libc::ENOPROTOOPT,
            libc::EHOSTDOWN,
            libc::EHOSTUNREACH,
            libc::EOPNOTSUPP,
            libc::ENETUNREACH,
        ] {
            assert!(
                retry_accept_error(&Error::from_raw_os_error(code)),
                "{code}"
            );
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert!(retry_accept_error(&Error::from_raw_os_error(libc::ENONET)));
        #[cfg(windows)]
        for code in [
            10004, 10024, 10035, 10050, 10051, 10052, 10053, 10054, 10055, 10060, 10061, 10064,
            10065,
        ] {
            assert!(
                retry_accept_error(&Error::from_raw_os_error(code)),
                "{code}"
            );
        }
        for kind in [
            ErrorKind::InvalidInput,
            ErrorKind::Other,
            ErrorKind::PermissionDenied,
        ] {
            assert!(!retry_accept_error(&Error::from(kind)), "{kind:?}");
        }
        #[cfg(unix)]
        for code in [libc::EBADF, libc::EINVAL, libc::EACCES] {
            assert!(
                !retry_accept_error(&Error::from_raw_os_error(code)),
                "{code}"
            );
        }
        #[cfg(windows)]
        for code in [10009, 10022] {
            assert!(
                !retry_accept_error(&Error::from_raw_os_error(code)),
                "{code}"
            );
        }
    }

    async fn global_grace_with_active_streams(retiring: bool) {
        let listener = bind(([127, 0, 0, 1], 0).into()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let guard = Arc::new(());
        let weak = Arc::downgrade(&guard);
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (_, health) = tonic_health::server::health_reporter();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve_otlp_grpc(
            listener,
            Routes::new(TraceServiceServer::new(Receiver(
                guard,
                Some(active.clone()),
            ))),
            health,
            shutdown.clone(),
            Duration::from_secs(30),
        ));
        let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, connection) = h2::client::handshake(socket).await.unwrap();
        let driver = tokio::spawn(connection);
        let request = |path: &str| {
            http::Request::post(format!("http://{addr}/{path}"))
                .header("content-type", "application/grpc")
                .body(())
                .unwrap()
        };
        let (pending, mut body) = sender
            .send_request(
                request("opentelemetry.proto.collector.trace.v1.TraceService/Export"),
                false,
            )
            .unwrap();
        body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]), true)
            .unwrap();
        let (watch, mut watch_body) = sender
            .send_request(request("grpc.health.v1.Health/Watch"), false)
            .unwrap();
        watch_body
            .send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]), true)
            .unwrap();
        let mut watch = watch.await.unwrap().into_body();
        watch.data().await.unwrap().unwrap();
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 1);
        tokio::time::pause();
        if retiring {
            tokio::time::advance(Duration::from_secs(60)).await;
            for _ in 0..100 {
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        shutdown.cancel();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(11)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            active.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "global grace must not inherit the 10s retirement cap"
        );
        assert!(!server.is_finished());
        assert!(!driver.is_finished());
        tokio::time::advance(Duration::from_secs(18)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!server.is_finished());
        tokio::time::advance(Duration::from_millis(1001)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(
            server.is_finished(),
            "global deadline forces and joins streams"
        );
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(weak.upgrade().is_none());
        tokio::time::resume();
        server.await.unwrap().unwrap();
        drop((sender, body, pending, watch_body, watch));
        let _ = driver.await;
    }

    #[tokio::test]
    async fn global_grace_exceeds_retirement_cap() {
        global_grace_with_active_streams(false).await;
    }

    #[tokio::test]
    async fn global_grace_overrides_in_progress_retirement() {
        global_grace_with_active_streams(true).await;
    }

    #[tokio::test]
    async fn public_health_cannot_be_overridden_by_routes() {
        let listener = bind(([127, 0, 0, 1], 0).into()).await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (unhealthy, extra) = tonic_health::server::health_reporter();
        unhealthy
            .set_service_status("", tonic_health::ServingStatus::NotServing)
            .await;
        let (_, public) = tonic_health::server::health_reporter();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve_otlp_grpc(
            listener,
            Routes::new(extra),
            public,
            shutdown.clone(),
            Duration::from_millis(10),
        ));
        let channel = tonic::transport::Endpoint::from_shared(endpoint)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut health = HealthClient::new(channel);
        assert_eq!(
            health
                .check(HealthCheckRequest::default())
                .await
                .unwrap()
                .into_inner()
                .status(),
            ServingStatus::Serving
        );
        shutdown.cancel();
        server.await.unwrap().unwrap();
    }

    async fn release_stalled_request(abort: bool) {
        let listener = bind(([127, 0, 0, 1], 0).into()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let guard = Arc::new(());
        let weak = Arc::downgrade(&guard);
        let routes = Routes::new(TraceServiceServer::new(Receiver(guard, None)));
        let (_, health) = tonic_health::server::health_reporter();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve_otlp_grpc(
            listener,
            routes,
            health,
            shutdown.clone(),
            Duration::from_millis(10),
        ));
        let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, connection) = h2::client::handshake(socket).await.unwrap();
        let connection = tokio::spawn(connection);
        let request = |path: &str| {
            http::Request::post(format!("http://{addr}/{path}"))
                .header("content-type", "application/grpc")
                .body(())
                .unwrap()
        };
        let (stalled, mut body) = sender
            .send_request(
                request("opentelemetry.proto.collector.trace.v1.TraceService/Export"),
                false,
            )
            .unwrap();
        body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 8, 1]), false)
            .unwrap();
        let (healthy, mut health_body) = sender
            .send_request(request("grpc.health.v1.Health/Check"), false)
            .unwrap();
        health_body
            .send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]), true)
            .unwrap();
        let response = healthy.await.unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        if abort {
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        } else {
            shutdown.cancel();
            server.await.unwrap().unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
            let _ = stalled.await;
            drop((sender, body, health_body, response));
            let _ = connection.await;
        })
        .await
        .expect("all owned connection and stream futures release their routes");
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }

    #[tokio::test]
    async fn owner_drop_releases_stalled_streams() {
        release_stalled_request(true).await;
    }

    #[tokio::test]
    async fn shutdown_forces_and_joins_stalled_streams() {
        release_stalled_request(false).await;
    }

    #[tokio::test]
    async fn unpolled_server_drop_releases_listener_and_routes() {
        let listener = bind(([127, 0, 0, 1], 0).into()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let guard = Arc::new(());
        let weak = Arc::downgrade(&guard);
        let (_, health) = tonic_health::server::health_reporter();
        drop(serve_otlp_grpc(
            listener,
            Routes::new(TraceServiceServer::new(Receiver(guard, None))),
            health,
            CancellationToken::new(),
            Duration::from_millis(10),
        ));
        assert!(weak.upgrade().is_none());
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }
    #[cfg(feature = "server-tls")]
    async fn tls_ownership(mode: u8) {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
        )
        .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let config = Arc::new(config);
        let key_weak = Arc::downgrade(&config);
        let guard = Arc::new(());
        let weak = Arc::downgrade(&guard);
        let listener = bind(([127, 0, 0, 1], 0).into()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_, health) = tonic_health::server::health_reporter();
        let shutdown = CancellationToken::new();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = serve_otlp_grpc_tls(
            listener,
            Routes::new(TraceServiceServer::new(Receiver(
                guard,
                (mode >= 3).then(|| active.clone()),
            ))),
            health,
            shutdown.clone(),
            Duration::from_millis(10),
            config,
        );
        if mode == 0 {
            drop(server);
        } else {
            let task = tokio::spawn(server);
            let stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
            // A malformed handshake must not poison the accept loop either.
            let mut malformed = tokio::net::TcpStream::connect(addr).await.unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut malformed, b"not TLS")
                .await
                .unwrap();
            drop(malformed);
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert.cert.der().clone()).unwrap();
            let mut client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            client_config.alpn_protocols = vec![b"h2".to_vec()];
            let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            let socket = tokio_rustls::TlsConnector::from(Arc::new(client_config))
                .connect(
                    rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                    socket,
                )
                .await
                .unwrap();
            if mode == 6 {
                let mut socket = socket;
                let mut settings_header = [0; 9];
                // Server SETTINGS proves TLS accept completed without a client h2 preface.
                tokio::time::timeout(
                    Duration::from_secs(2),
                    tokio::io::AsyncReadExt::read_exact(&mut socket, &mut settings_header),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(settings_header[3], 4);
                tokio::time::pause();
                // Past the server's 60s, which it counts from accepting the
                // socket: only a handshake lies between that and here, and
                // one done within a timer's millisecond would leave an
                // advance of exactly 60s a tick short of the deadline.
                tokio::time::advance(Duration::from_secs(61)).await;
                for _ in 0..100 {
                    tokio::task::yield_now().await;
                }
                tokio::time::advance(Duration::from_secs(11)).await;
                tokio::time::resume();
                let mut received = Vec::new();
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    tokio::io::AsyncReadExt::read_to_end(&mut socket, &mut received),
                )
                .await
                .expect("post-handshake idle TLS connection retires");
                drop((socket, stalled));
                shutdown.cancel();
                task.await.unwrap().unwrap();
            } else {
                let (mut sender, connection) = h2::client::handshake(socket).await.unwrap();
                let mut driver = tokio::spawn(connection);
                let uri = format!(
                    "https://localhost:{}/opentelemetry.proto.collector.trace.v1.TraceService/Export",
                    addr.port()
                );
                let (pending, mut body) = sender
                    .send_request(
                        http::Request::post(uri)
                            .header("content-type", "application/grpc")
                            .body(())
                            .unwrap(),
                        false,
                    )
                    .unwrap();
                if mode >= 3 {
                    body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]), true)
                        .unwrap();
                } else {
                    body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 8, 1]), false)
                        .unwrap();
                }
                let channel = tonic::transport::Endpoint::from_shared(format!("https://{addr}"))
                    .unwrap()
                    .tls_config(
                        tonic::transport::ClientTlsConfig::new()
                            .domain_name("localhost")
                            .ca_certificate(tonic::transport::Certificate::from_pem(
                                cert.cert.pem(),
                            )),
                    )
                    .unwrap()
                    .connect_timeout(Duration::from_secs(2))
                    .connect()
                    .await
                    .unwrap();
                let mut client = HealthClient::new(channel);
                tokio::time::timeout(
                    Duration::from_secs(2),
                    client.check(HealthCheckRequest::default()),
                )
                .await
                .unwrap()
                .unwrap();
                if mode >= 3 {
                    let mut watch = client
                        .watch(HealthCheckRequest::default())
                        .await
                        .unwrap()
                        .into_inner();
                    watch.message().await.unwrap().unwrap();
                    assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 1);
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(60)).await;
                    for _ in 0..100 {
                        tokio::task::yield_now().await;
                    }
                    // The peer remains responsive and its Watch and export stay open during GOAWAY.
                    assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 1);
                    if mode == 3 {
                        tokio::time::advance(Duration::from_secs(11)).await;
                    } else if mode == 4 {
                        shutdown.cancel();
                        tokio::time::advance(Duration::from_millis(20)).await;
                    } else {
                        task.abort();
                    }
                    tokio::time::resume();
                    tokio::time::timeout(Duration::from_secs(2), &mut driver)
                        .await
                        .expect("aged TLS connection closes despite active streams")
                        .unwrap()
                        .ok();
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while active.load(std::sync::atomic::Ordering::SeqCst) != 0 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("connection retirement joins stream destructors");
                    assert!(
                        tokio::time::timeout(Duration::from_secs(2), watch.message())
                            .await
                            .expect("aged health Watch closes")
                            .is_err()
                    );
                    if mode == 3 {
                        let fresh =
                            tonic::transport::Endpoint::from_shared(format!("https://{addr}"))
                                .unwrap()
                                .tls_config(
                                    tonic::transport::ClientTlsConfig::new()
                                        .domain_name("localhost")
                                        .ca_certificate(tonic::transport::Certificate::from_pem(
                                            cert.cert.pem(),
                                        )),
                                )
                                .unwrap()
                                .connect()
                                .await
                                .unwrap();
                        HealthClient::new(fresh)
                            .check(HealthCheckRequest::default())
                            .await
                            .unwrap();
                    }
                    drop(watch);
                }
                if mode == 1 || mode == 3 || mode == 4 {
                    shutdown.cancel();
                    task.await.unwrap().unwrap();
                } else {
                    task.abort();
                    assert!(task.await.unwrap_err().is_cancelled());
                }
                drop((stalled, client, sender, body, pending));
                if mode < 3 {
                    let _ = tokio::time::timeout(Duration::from_secs(2), driver)
                        .await
                        .expect("TLS stream driver released");
                }
            }
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while weak.upgrade().is_some() || key_weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("TLS keys and routes released");
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }

    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_age_retires_watch_and_joins_streams() {
        tls_ownership(3).await;
    }
    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_age_retires_post_handshake_idle_peer() {
        tls_ownership(6).await;
    }
    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_shutdown_during_retirement_joins_streams() {
        tls_ownership(4).await;
    }
    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_owner_drop_during_retirement_releases_streams() {
        tls_ownership(5).await;
    }

    #[tokio::test]
    async fn preface_idle_connections_release_all_slots() {
        use tokio::io::AsyncReadExt;
        let listener = bind(([127, 0, 0, 1], 0).into()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_, health) = tonic_health::server::health_reporter();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve_otlp_grpc(
            listener,
            Routes::default(),
            health,
            shutdown.clone(),
            Duration::from_millis(10),
        ));
        let mut sockets = Vec::new();
        for _ in 0..256 {
            let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut settings_header = [0; 9];
            tokio::time::timeout(
                Duration::from_secs(2),
                socket.read_exact(&mut settings_header),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(settings_header[3], 4);
            sockets.push(socket);
        }
        // The next TCP connection stays in the listener backlog, not accepted and reset.
        let mut queued = tokio::net::TcpStream::connect(addr).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), queued.read_u8())
                .await
                .is_err(),
            "capacity must neither respond nor close the queued connection"
        );
        let (mut sender, connection) = h2::client::handshake(queued).await.unwrap();
        let driver = tokio::spawn(connection);
        let (mut pending, mut body) = sender
            .send_request(
                http::Request::post(format!("http://{addr}/grpc.health.v1.Health/Check"))
                    .header("content-type", "application/grpc")
                    .body(())
                    .unwrap(),
                false,
            )
            .unwrap();
        body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]), true)
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut pending)
                .await
                .is_err(),
            "queued request must wait for a slot without a response or reset"
        );
        assert!(!driver.is_finished());
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(2), async {
            for socket in &mut sockets {
                let mut bytes = Vec::new();
                socket.read_to_end(&mut bytes).await.unwrap();
            }
        })
        .await
        .expect("all preface-idle connections retire");
        let response = tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .expect("queued request is served after retirement frees a slot")
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        let mut response = response.into_body();
        assert!(!response.data().await.unwrap().unwrap().is_empty());
        assert_eq!(
            response.trailers().await.unwrap().unwrap()["grpc-status"],
            "0"
        );
        shutdown.cancel();
        server.await.unwrap().unwrap();
        drop((sender, body, response));
        let _ = driver.await;
    }

    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_unpolled_drop_releases_keys_routes_listener() {
        tls_ownership(0).await;
    }
    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_stalled_handshake_allows_health_and_shutdown_joins() {
        tls_ownership(1).await;
    }
    #[cfg(feature = "server-tls")]
    #[tokio::test]
    async fn tls_abort_releases_stalled_handshake_keys_routes() {
        tls_ownership(2).await;
    }
}
