//! TLS for the destinations: rustls with `aws-lc-rs`, named here so no
//! destination depends on a process-wide default. See DEVELOPING.md.

use std::sync::Arc;

use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// The OTLP/HTTP client's TLS: the webpki roots, HTTP/1.1.
pub(super) fn http_config() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports rustls's default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

pub(super) type GrpcConnector = HttpsConnector<HttpConnector>;

/// The OTLP/gRPC connector: the platform's native roots, HTTP/2.
pub(super) fn grpc_connector() -> std::io::Result<GrpcConnector> {
    Ok(HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(provider())?
        .https_only()
        .enable_http2()
        .build())
}
