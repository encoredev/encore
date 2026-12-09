//! The rustls crypto provider: `aws-lc-rs`, named explicitly. It has the
//! post-quantum key exchange (X25519MLKEM768) `ring` lacks, and rustls's
//! `prefer-post-quantum` feature has it offered first. See DEVELOPING.md.

/// Installs `aws-lc-rs` as the process-wide provider, for dependencies (e.g.
/// the google-cloud clients, redis) that build TLS configurations without
/// naming one. A provider the host installed first stays.
pub(crate) fn install_default_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// The TLS of the core's HTTP clients, and the Rust SDK's: rustls with
/// `aws-lc-rs`, trusting the system's roots (which honour `SSL_CERT_FILE`),
/// offering HTTP/2 and HTTP/1.1.
///
/// Named and handed to reqwest, rather than left to it: reqwest's own would
/// verify with the operating system's verifier, which on macOS and Windows
/// reads no `SSL_CERT_FILE`, and would take whichever provider the process
/// has installed.
pub fn http_client_config() -> rustls::ClientConfig {
    client_config(&encore_sqlproxy::Tls {
        server_ca: None,
        required: true,
        verify_hostname: true,
        verify_ca: true,
        client_identity: None,
    })
    .expect("a TLS configuration of the system's roots builds")
}

/// The TLS of an HTTP client of a server with `tls` for its config: as
/// [`http_client_config`], with the server's CA beside the system's roots,
/// the checks it turns off, and the client's certificate.
pub fn client_config(tls: &encore_sqlproxy::Tls) -> anyhow::Result<rustls::ClientConfig> {
    let mut config = encore_sqlproxy::tls::client_config(tls)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

/// The TLS of the GCS clients: as [`http_client_config`], trusting the
/// webpki roots beside the system's.
///
/// The GCS client carried the webpki roots, and trusted those alone: a
/// bucket stays reachable from an image without a CA bundle of its own, and
/// one where `SSL_CERT_FILE` names a root (a proxy's) too.
#[cfg(feature = "gcs")]
pub(crate) fn gcs_client_config() -> rustls::ClientConfig {
    let mut config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("aws-lc-rs supports rustls's default protocol versions")
    .with_root_certificates(gcs_roots().clone())
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    config
}

/// The webpki roots and the system's, read once.
#[cfg(feature = "gcs")]
fn gcs_roots() -> &'static std::sync::Arc<rustls::RootCertStore> {
    static ROOTS: std::sync::OnceLock<std::sync::Arc<rustls::RootCertStore>> =
        std::sync::OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let found = rustls_native_certs::load_native_certs();
        for err in &found.errors {
            log::debug!("reading the system's trusted roots: {err}");
        }
        roots.add_parsable_certificates(found.certs);
        std::sync::Arc::new(roots)
    })
}

/// `aws_config::defaults`, with an HTTPS client of rustls with `aws-lc-rs`.
#[cfg(feature = "aws")]
pub(crate) fn aws_config(version: aws_config::BehaviorVersion) -> aws_config::ConfigLoader {
    use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};

    aws_config::defaults(version).http_client(
        aws_smithy_http_client::Builder::new()
            .tls_provider(Provider::Rustls(CryptoMode::AwsLc))
            .build_https(),
    )
}

#[cfg(test)]
mod tests {
    /// A handshake offers the hybrid post-quantum key exchange first: what
    /// the provider is `aws-lc-rs` for. Without `prefer-post-quantum` it is
    /// offered last, and a server that takes the client's first key share
    /// never picks it.
    #[test]
    fn the_provider_prefers_the_hybrid_post_quantum_key_exchange() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let first = provider.kx_groups.first().expect("a key exchange group");
        assert_eq!(first.name(), rustls::NamedGroup::X25519MLKEM768);
    }

    /// Without a CA bundle on the system, GCS is still reached: its roots
    /// are among the webpki roots.
    #[cfg(feature = "gcs")]
    #[test]
    fn the_gcs_clients_trust_the_webpki_roots_and_offer_http2() {
        let roots = super::gcs_roots();
        for root in webpki_roots::TLS_SERVER_ROOTS {
            assert!(roots.roots.contains(root));
        }
        let config = super::gcs_client_config();
        let first = config.crypto_provider().kx_groups.first().unwrap();
        assert_eq!(first.name(), rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(
            config.alpn_protocols,
            [b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }

    /// reqwest is handed this configuration whole, ALPN included: without
    /// `h2` in it, every call would be made over HTTP/1.1.
    #[test]
    fn the_http_clients_offer_the_hybrid_key_exchange_and_http2() {
        let config = super::http_client_config();
        let first = config.crypto_provider().kx_groups.first().unwrap();
        assert_eq!(first.name(), rustls::NamedGroup::X25519MLKEM768);
        assert_eq!(
            config.alpn_protocols,
            [b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }
}
