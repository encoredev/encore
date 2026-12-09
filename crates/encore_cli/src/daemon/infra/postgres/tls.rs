//! The TLS the daemon reaches an external cluster with.
//!
//! tokio-postgres makes a TLS connector for every connection, before it knows
//! whether TLS is used. Building the client config reads the system's
//! trusted roots, which takes a noticeable while, so it is built the first
//! time a handshake starts: a daemon that never connects with TLS, as one with
//! only local clusters doesn't, never reads them.

use std::sync::{Arc, OnceLock};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};

/// Requires TLS but doesn't check the server's certificate, as libpq's
/// `sslmode=require`: no CA is configured for a cluster.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClusterTls;

impl<S> MakeTlsConnect<S> for ClusterTls
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = postgres_rustls::TlsStream<S>;
    type TlsConnect = Handshake;
    type Error = std::convert::Infallible;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Handshake, Self::Error> {
        Ok(Handshake(domain.to_string()))
    }
}

/// A TLS handshake with the server named by the domain, if one happens.
pub struct Handshake(String);

impl<S> TlsConnect<S> for Handshake
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = postgres_rustls::TlsStream<S>;
    type Error = std::io::Error;
    type Future = <postgres_rustls::TlsConnector as TlsConnect<S>>::Future;

    fn connect(self, stream: S) -> Self::Future {
        postgres_rustls::TlsConnector::new(client_config(), &self.0).connect(stream)
    }
}

fn client_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let tls = encore_sqlproxy::Tls {
                server_ca: None,
                verify_hostname: false,
                verify_ca: false,
                required: false,
                client_identity: None,
            };
            let config = encore_sqlproxy::tls::client_config(&tls)
                .expect("a TLS config that checks nothing is always valid");
            Arc::new(config)
        })
        .clone()
}
