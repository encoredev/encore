//! TLS for the crate's clients: rustls with `aws-lc-rs`, trusting the webpki
//! roots and the system's.
//!
//! The webpki roots keep a machine with no CA bundle of its own (a bare
//! container) working. The system's let through a network that re-signs TLS
//! with a root it installed there: a corporate proxy, or endpoint protection
//! such as Aikido's, which every other tool on the machine trusts.
//!
//! The provider is named here rather than left to rustls to infer from the
//! features the process compiled in, so no binary linking this crate has to
//! install a process-wide default before the first connection. See
//! DEVELOPING.md for why `aws-lc-rs`.

use std::sync::{Arc, OnceLock};

/// A client configuration offering `alpn` protocols.
fn config(alpn: &[&[u8]]) -> rustls::ClientConfig {
    // Assembling a root store parses every trust anchor; do it once.
    static ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    let roots = ROOTS.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        add_system_roots(&mut roots);
        Arc::new(roots)
    });
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("aws-lc-rs supports rustls's default protocol versions")
    .with_root_certificates(Arc::clone(roots))
    .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config
}

/// Adds the system's trusted roots: the keychain on macOS, the certificate
/// store on Windows, where OpenSSL would find them on Linux (`SSL_CERT_FILE`,
/// `SSL_CERT_DIR` or the distribution's bundle). One that can't be read or
/// parsed is skipped: the webpki roots still stand.
fn add_system_roots(roots: &mut rustls::RootCertStore) {
    let found = rustls_native_certs::load_native_certs();
    for err in &found.errors {
        tracing::debug!(%err, "reading the system's trusted roots");
    }
    let (_, ignored) = roots.add_parsable_certificates(found.certs);
    if ignored > 0 {
        tracing::debug!(ignored, "skipped system roots that do not parse");
    }
}

/// A reqwest client builder with this crate's TLS, over HTTP/2 or HTTP/1.1.
///
/// Every reqwest client of the CLI's is built from it, those that only reach
/// this machine too: reqwest's own TLS verifies with the system's CA
/// certificates, and a client of it does not build on a Linux machine that
/// has none, whatever it would reach.
pub fn http_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(config(&[b"h2", b"http/1.1"]))
}

/// The configuration for WebSocket connections, which are HTTP/1.1.
pub(crate) fn websocket() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    Arc::clone(CONFIG.get_or_init(|| Arc::new(config(&[]))))
}

#[cfg(test)]
mod tests {
    /// What the CLI sends the platform is worth keeping past the day a
    /// quantum computer can read today's key exchanges: the handshake offers
    /// the hybrid post-quantum one first.
    #[test]
    fn a_handshake_offers_the_hybrid_post_quantum_key_exchange_first() {
        let config = super::config(&[b"h2"]);
        let first = config
            .crypto_provider()
            .kx_groups
            .first()
            .expect("a key exchange group");
        assert_eq!(first.name(), rustls::NamedGroup::X25519MLKEM768);
    }
}
