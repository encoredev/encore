//! A session's ClickHouse proxy: a small HTTP reverse proxy in front of the
//! app's ClickHouse server, which the services' runtime config points at.
//!
//! Each request is routed by the database it names — the `database` URL
//! parameter, else the `X-ClickHouse-Database` header, else the one database
//! the service its user is uses — and that database is started first: the
//! server, then the database's unit, which creates the database, its roles
//! and its users, and migrates it ([`Resolver`]). A request naming no
//! database of the app's starts the server alone. Everything else passes
//! through unchanged, bodies streamed both ways: the server authenticates the
//! request's user, and its roles decide what it may do.
//!
//! While a database can't be started, the proxy answers as ClickHouse answers
//! a failed query: an error status, `X-ClickHouse-Exception-Code`, and
//! `Code: N. DB::Exception: …` text, so the SDKs report it as a server error
//! with the reason.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::servers::ClickHouseServers;
use crate::daemon::infra::postgres::ClusterId;
use crate::daemon::infra::postgres::proxy::DbResolveError;

/// Where a request is sent once its database is up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    /// The server's HTTP port, on 127.0.0.1.
    pub http_port: u16,
    /// The server, for noting it as used.
    pub server: ClusterId,
}

/// Starts what a request needs.
#[async_trait]
pub trait Resolver: Send + Sync {
    /// Makes sure `database` (a physical database's name as a request gives
    /// it) is up, if it is one of the app's, else the server; and says where
    /// the server is.
    async fn resolve(&self, database: Option<&str>) -> Result<Upstream, DbResolveError>;

    /// The database a request that names none is for, by the user it is
    /// made as: the one database a service's user's service uses.
    fn database_of_user(&self, user: &str) -> Option<String>;
}

type Body = Either<Incoming, Full<Bytes>>;

/// What has been made sure of, by database (`None`: the server alone), until
/// the server is stopped: so that a request to a database that is up isn't
/// held up by the session's control loop.
#[derive(Default)]
struct Cache(Mutex<HashMap<Option<String>, Upstream>>);

/// Serves the proxy on `listener` until `cancel` fires.
pub async fn serve(listener: TcpListener, resolver: Arc<dyn Resolver>, cancel: CancellationToken) {
    let cache = Arc::new(Cache::default());
    // A server that stops is made sure of again.
    {
        let cache = cache.clone();
        let cancel = cancel.clone();
        let mut stopped = ClickHouseServers::global().stopped();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    id = stopped.recv() => match id {
                        Ok(id) => cache.0.lock().unwrap().retain(|_, up| up.server != id),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            cache.0.lock().unwrap().clear();
                        }
                        Err(_) => return,
                    }
                }
            }
        });
    }
    loop {
        let (stream, _) = tokio::select! {
            _ = cancel.cancelled() => return,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(err) => {
                    tracing::debug!(error = %err, "clickhouse proxy: accept failed");
                    continue;
                }
            },
        };
        // Replies are small and latency-bound: don't let Nagle hold them
        // back waiting for the client's ACK.
        let _ = stream.set_nodelay(true);
        let resolver = resolver.clone();
        let cache = cache.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                let resolver = resolver.clone();
                let cache = cache.clone();
                async move { Ok::<_, Infallible>(handle(req, &*resolver, &cache).await) }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service);
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = conn => {}
            }
        });
    }
}

async fn handle(req: Request<Incoming>, resolver: &dyn Resolver, cache: &Cache) -> Response<Body> {
    let database = database_of(&req)
        .or_else(|| user_of(&req).and_then(|user| resolver.database_of_user(&user)));
    let cached = cache.0.lock().unwrap().get(&database).cloned();
    let upstream = match cached {
        Some(upstream) => upstream,
        None => match resolver.resolve(database.as_deref()).await {
            Ok(upstream) => {
                cache
                    .0
                    .lock()
                    .unwrap()
                    .insert(database.clone(), upstream.clone());
                upstream
            }
            Err(err) => return refused(&err),
        },
    };
    let servers = ClickHouseServers::global();
    let _hold = servers.hold(&upstream.server);
    match forward(req, upstream.http_port).await {
        Ok(resp) => resp,
        Err(err) => {
            // The server is gone, if it is: whatever is next made sure of
            // starts it again.
            servers.forget(&upstream.server);
            cache.0.lock().unwrap().clear();
            exception(
                StatusCode::INTERNAL_SERVER_ERROR,
                210,
                "NETWORK_ERROR",
                &format!("cannot reach local ClickHouse server: {err}"),
            )
        }
    }
}

/// Sends `req` to the server on `port` as it is, and returns its response.
async fn forward(req: Request<Incoming>, port: u16) -> Result<Response<Body>, String> {
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let (mut parts, body) = req.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    parts.uri = path
        .parse()
        .map_err(|e: http::uri::InvalidUri| e.to_string())?;
    if let Ok(host) = format!("127.0.0.1:{port}").parse() {
        parts.headers.insert(hyper::header::HOST, host);
    }
    let resp = sender
        .send_request(Request::from_parts(parts, body))
        .await
        .map_err(|e| e.to_string())?;
    Ok(resp.map(Either::Left))
}

/// The answer to a request whose database couldn't be started.
fn refused(err: &DbResolveError) -> Response<Body> {
    match err {
        DbResolveError::UnknownDatabase(_) => exception(
            StatusCode::NOT_FOUND,
            81,
            "UNKNOWN_DATABASE",
            &err.to_string(),
        ),
        DbResolveError::UnknownRole(_) => {
            exception(StatusCode::FORBIDDEN, 192, "UNKNOWN_USER", &err.to_string())
        }
        DbResolveError::StartFailed { .. } => exception(
            StatusCode::INTERNAL_SERVER_ERROR,
            1002,
            "UNKNOWN_EXCEPTION",
            &err.to_string(),
        ),
        DbResolveError::Shutdown => exception(
            StatusCode::SERVICE_UNAVAILABLE,
            210,
            "NETWORK_ERROR",
            "the app's session has ended",
        ),
    }
}

/// An error as ClickHouse sends one.
pub(crate) fn exception(
    status: StatusCode,
    code: i32,
    name: &str,
    message: &str,
) -> Response<Body> {
    let text =
        format!("Code: {code}. DB::Exception: {message}. ({name}) (Encore's ClickHouse proxy)\n");
    Response::builder()
        .status(status)
        .header("X-ClickHouse-Exception-Code", code.to_string())
        .header("Content-Type", "text/plain; charset=UTF-8")
        .body(Either::Right(Full::new(Bytes::from(text))))
        .expect("a valid response")
}

/// The database a request names: its `database` parameter, or its
/// `X-ClickHouse-Database` header.
fn database_of<B>(req: &Request<B>) -> Option<String> {
    query_param(req, "database").or_else(|| header(req, "x-clickhouse-database"))
}

/// The user a request is made as: its `X-ClickHouse-User` header, its `user`
/// parameter, or its basic authorization.
fn user_of<B>(req: &Request<B>) -> Option<String> {
    header(req, "x-clickhouse-user")
        .or_else(|| query_param(req, "user"))
        .or_else(|| {
            use base64::Engine;
            let auth = header(req, "authorization")?;
            let encoded = auth.strip_prefix("Basic ")?;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .ok()?;
            let decoded = String::from_utf8(decoded).ok()?;
            Some(decoded.split_once(':')?.0.to_string())
        })
        .filter(|u| !u.is_empty())
}

fn query_param<B>(req: &Request<B>, name: &str) -> Option<String> {
    url::form_urlencoded::parse(req.uri().query()?.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
}

fn header<B>(req: &Request<B>, name: &str) -> Option<String> {
    req.headers()
        .get(name)?
        .to_str()
        .ok()
        .map(str::to_string)
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(uri: &str, headers: &[(&str, &str)]) -> Request<()> {
        let mut b = Request::builder().uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap()
    }

    #[test]
    fn a_request_names_its_database_by_parameter_or_header() {
        assert_eq!(
            database_of(&req("/?database=events&query_id=1", &[])),
            Some("events".into())
        );
        assert_eq!(
            database_of(&req("/", &[("X-ClickHouse-Database", "events")])),
            Some("events".into())
        );
        assert_eq!(database_of(&req("/ping", &[])), None);
    }

    #[test]
    fn a_request_s_user_is_read_however_it_is_given() {
        assert_eq!(
            user_of(&req("/", &[("X-ClickHouse-User", "svc_api")])),
            Some("svc_api".into())
        );
        assert_eq!(
            user_of(&req("/?user=svc_api&password=x", &[])),
            Some("svc_api".into())
        );
        // "svc_api:encore"
        assert_eq!(
            user_of(&req(
                "/",
                &[("Authorization", "Basic c3ZjX2FwaTplbmNvcmU=")]
            )),
            Some("svc_api".into())
        );
    }

    /// A request that fails on its way to a server that still runs — the
    /// server reset it, or its client's body broke off — fails alone: the
    /// server is not forgotten, which would drop, and so kill, the process
    /// every other client of it is using.
    #[tokio::test]
    async fn a_failed_request_leaves_a_running_server_alone() {
        use super::super::Driver;
        use super::super::servers::tests::Fake;
        use crate::daemon::infra::postgres::ClusterType;

        struct Fixed(Upstream);
        #[async_trait]
        impl Resolver for Fixed {
            async fn resolve(&self, _: Option<&str>) -> Result<Upstream, DbResolveError> {
                Ok(self.0.clone())
            }
            fn database_of_user(&self, _: &str) -> Option<String> {
                None
            }
        }

        // A server that takes each connection and drops it unanswered.
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = upstream.accept().await {
                use tokio::io::AsyncReadExt;
                let _ = stream.read(&mut [0; 1024]).await;
            }
        });
        let id = ClusterId::new("proxy-failed-request", ClusterType::Run);
        let driver: Arc<dyn Driver> = Arc::new(Fake::default());
        let servers = ClickHouseServers::global();
        servers.insert(&id, &driver, driver.start(&id).await.unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let resolver = Arc::new(Fixed(Upstream {
            http_port,
            server: id.clone(),
        }));
        tokio::spawn(serve(listener, resolver, cancel.clone()));

        let stream = TcpStream::connect(proxy).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(conn);
        let resp = sender
            .send_request(
                Request::post("/?database=events")
                    .body(Full::new(Bytes::from_static(
                        b"INSERT INTO events VALUES (1)",
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            servers.running(&id).is_some(),
            "a server that still runs was forgotten"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_failure_reads_as_a_clickhouse_exception() {
        use http_body_util::BodyExt;
        let resp = refused(&DbResolveError::StartFailed {
            database: "events".into(),
            detail: "migration 2_add.up.sql failed".into(),
            migration: true,
        });
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(resp.headers()["X-ClickHouse-Exception-Code"], "1002");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("Code: 1002. DB::Exception: "), "{text}");
        assert!(text.contains("2_add.up.sql"), "{text}");
    }
}
