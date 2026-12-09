//! The rustls configuration a database's TLS config describes.
//!
//! The server CA is trusted alongside the system's roots, as it was over
//! native-tls. The two checks are independent: `verify_hostname: false`
//! accepts a certificate for another name that still chains to a trusted
//! root, and `verify_ca: false` accepts a certificate whatever issued it,
//! still for the server's name unless `verify_hostname` is false too.

use std::sync::{Arc, OnceLock};

use anyhow::Context;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{ResolvesClientCert, WebPkiServerVerifier, verify_server_name};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::sign::CertifiedKey;
use rustls::{CertificateError, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};

use crate::Tls;

/// The client configuration to reach a server with `tls`.
pub fn client_config(tls: &Tls) -> anyhow::Result<rustls::ClientConfig> {
    // `aws-lc-rs`, named rather than taken from the process default, which
    // the host may not have installed.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());

    let mut roots = system_roots().clone();
    if let Some(server_ca) = &tls.server_ca {
        let certs = CertificateDer::pem_slice_iter(server_ca.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .context("unable to parse server ca certificate")?;
        anyhow::ensure!(
            !certs.is_empty(),
            "unable to parse server ca certificate: no certificate in PEM"
        );
        for cert in certs {
            roots
                .add(cert)
                .context("unable to parse server ca certificate")?;
        }
    }

    let verifier: Arc<dyn ServerCertVerifier> = if !tls.verify_ca {
        Arc::new(AcceptAnyIssuer {
            provider: provider.clone(),
            verify_hostname: tls.verify_hostname,
        })
    } else if roots.is_empty() {
        // No system roots and no server CA: nothing can be trusted, and
        // WebPkiServerVerifier refuses to build. Fail at the handshake, as
        // native-tls did, rather than refusing a server that may offer no TLS.
        Arc::new(TrustNothing(provider.clone()))
    } else {
        let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .context("failed to build TLS connector")?;
        if tls.verify_hostname {
            webpki
        } else {
            Arc::new(IgnoreHostname(webpki))
        }
    };

    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("failed to build TLS connector")?
        .dangerous()
        .with_custom_certificate_verifier(verifier);

    let config = match &tls.client_identity {
        Some(identity) => {
            let chain = CertificateDer::pem_slice_iter(identity.cert.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .context("failed to parse client certificate")?;
            anyhow::ensure!(
                !chain.is_empty(),
                "failed to parse client certificate: no certificate in PEM"
            );
            // PKCS#8, PKCS#1 or SEC1, whichever the PEM holds.
            let key = PrivateKeyDer::from_pem_slice(&identity.key)
                .context("failed to parse client certificate key")?;
            let key = provider
                .key_provider
                .load_private_key(key)
                .context("failed to parse client certificate key")?;
            // Not `with_client_auth_cert`, which parses the certificate to
            // check it matches the key and refuses X.509 v1 certificates,
            // which native-tls presented: the server is the one to judge it.
            builder.with_client_cert_resolver(Arc::new(PresentCertificate(Arc::new(
                CertifiedKey::new(chain, key),
            ))))
        }
        None => builder.with_no_client_auth(),
    };
    Ok(config)
}

/// The system's trusted roots, read once: where OpenSSL would find them
/// (`SSL_CERT_FILE`/`SSL_CERT_DIR` or the distribution's bundle) on Linux, the
/// keychain on macOS, the certificate store on Windows.
fn system_roots() -> &'static RootCertStore {
    static ROOTS: OnceLock<RootCertStore> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let found = rustls_native_certs::load_native_certs();
        for err in &found.errors {
            log::debug!("reading the system's trusted roots: {err}");
        }
        let mut roots = RootCertStore::empty();
        let (_, ignored) = roots.add_parsable_certificates(found.certs);
        if ignored > 0 {
            log::debug!("ignored {ignored} of the system's trusted roots that do not parse");
        }
        roots
    })
}

/// Presents the role's certificate to every server that asks for one.
#[derive(Debug)]
struct PresentCertificate(Arc<CertifiedKey>);

impl ResolvesClientCert for PresentCertificate {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// Accepts a certificate that chains to a trusted root whatever name it is
/// for. The chain is checked before the name, so a name error means the
/// chain was good.
#[derive(Debug)]
struct IgnoreHostname(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for IgnoreHostname {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            result => result,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Accepts a certificate whatever issued it, and, with `verify_hostname`,
/// only for the server's name. The handshake is still signed by the
/// certificate's key, so the connection is encrypted, just not authenticated:
/// anyone can issue a certificate for any name.
#[derive(Debug)]
struct AcceptAnyIssuer {
    provider: Arc<CryptoProvider>,
    verify_hostname: bool,
}

impl ServerCertVerifier for AcceptAnyIssuer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if self.verify_hostname {
            verify_server_name(&ParsedCertificate::try_from(end_entity)?, server_name)?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Rejects every certificate: there are no roots to trust.
#[derive(Debug)]
struct TrustNothing(Arc<CryptoProvider>);

impl ServerCertVerifier for TrustNothing {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Err(Error::InvalidCertificate(CertificateError::UnknownIssuer))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use rustls::server::WebPkiClientVerifier;

    use super::*;
    use crate::ClientIdentity;

    /// A CA and a server certificate it issued for `db.internal`.
    struct Pki {
        ca: String,
        server_chain: Vec<CertificateDer<'static>>,
        server_key: PrivateKeyDer<'static>,
        issuer: Issuer<'static, KeyPair>,
    }

    impl Pki {
        fn new() -> Pki {
            // Distinct names, so that no CA passes for another's issuer.
            static CAS: AtomicUsize = AtomicUsize::new(0);
            let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
            params.distinguished_name.push(
                rcgen::DnType::CommonName,
                format!("ca {}", CAS.fetch_add(1, Ordering::Relaxed)),
            );
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let key = KeyPair::generate().unwrap();
            let ca = params.self_signed(&key).unwrap();
            let issuer = Issuer::new(params, key);

            let key = KeyPair::generate().unwrap();
            let server = CertificateParams::new(vec!["db.internal".to_string()])
                .unwrap()
                .signed_by(&key, &issuer)
                .unwrap();
            Pki {
                ca: ca.pem(),
                server_chain: vec![server.der().clone()],
                server_key: PrivateKeyDer::from_pem_slice(key.serialize_pem().as_bytes()).unwrap(),
                issuer,
            }
        }

        /// A client certificate this CA issued, as the config would hold it.
        fn client_identity(&self) -> ClientIdentity {
            let key = KeyPair::generate().unwrap();
            let cert = CertificateParams::new(Vec::<String>::new())
                .unwrap()
                .signed_by(&key, &self.issuer)
                .unwrap();
            ClientIdentity {
                cert: cert.pem(),
                key: key.serialize_pem().into_bytes(),
            }
        }
    }

    fn tls(server_ca: &str) -> Tls {
        Tls {
            server_ca: Some(server_ca.to_string()),
            verify_hostname: true,
            verify_ca: true,
            required: false,
            client_identity: None,
        }
    }

    /// Handshakes with a server presenting `pki`'s certificate, dialing it as
    /// `name`; with `client_ca`, the server requires a client certificate
    /// that CA issued.
    async fn handshake(
        pki: &Pki,
        client_ca: Option<&Pki>,
        tls: &Tls,
        name: &str,
    ) -> Result<(), String> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap();
        let server = match client_ca {
            Some(ca) => {
                let mut roots = RootCertStore::empty();
                roots
                    .add(CertificateDer::from_pem_slice(ca.ca.as_bytes()).unwrap())
                    .unwrap();
                let verifier =
                    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                        .build()
                        .unwrap();
                server.with_client_cert_verifier(verifier)
            }
            None => server.with_no_client_auth(),
        }
        .with_single_cert(pki.server_chain.clone(), pki.server_key.clone_key())
        .unwrap();

        let client = client_config(tls).map_err(|err| format!("{err:#}"))?;
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let accept = async {
            let mut stream = tokio_rustls::TlsAcceptor::from(Arc::new(server))
                .accept(server_io)
                .await?;
            // Read the client's byte: TLS 1.3 checks the client's certificate
            // after the client considers the handshake done.
            tokio::io::AsyncReadExt::read_u8(&mut stream).await
        };
        let connect = async {
            let name = ServerName::try_from(name.to_string()).unwrap();
            let mut stream = tokio_rustls::TlsConnector::from(Arc::new(client))
                .connect(name, client_io)
                .await?;
            tokio::io::AsyncWriteExt::write_u8(&mut stream, 1).await?;
            tokio::io::AsyncWriteExt::flush(&mut stream).await?;
            // Kept open until the server is done writing.
            Ok::<_, std::io::Error>(stream)
        };
        let (accepted, connected) = tokio::join!(accept, connect);
        connected.map_err(|err| format!("client: {err}"))?;
        accepted.map(|_| ()).map_err(|err| format!("server: {err}"))
    }

    #[tokio::test]
    async fn a_server_the_ca_issued_for_its_name_is_trusted() {
        let pki = Pki::new();
        handshake(&pki, None, &tls(&pki.ca), "db.internal")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_server_certificate_for_another_name_is_refused() {
        let pki = Pki::new();
        let err = handshake(&pki, None, &tls(&pki.ca), "other.internal")
            .await
            .unwrap_err();
        assert!(err.contains("not valid for name"), "{err}");
    }

    #[tokio::test]
    async fn without_hostname_verification_another_name_is_trusted() {
        let pki = Pki::new();
        let tls = Tls {
            verify_hostname: false,
            ..tls(&pki.ca)
        };
        handshake(&pki, None, &tls, "other.internal").await.unwrap();
    }

    #[tokio::test]
    async fn without_hostname_verification_the_chain_is_still_checked() {
        let (pki, other) = (Pki::new(), Pki::new());
        let tls = Tls {
            verify_hostname: false,
            ..tls(&other.ca)
        };
        let err = handshake(&pki, None, &tls, "db.internal")
            .await
            .unwrap_err();
        assert!(err.contains("UnknownIssuer"), "{err}");
    }

    #[tokio::test]
    async fn a_server_another_ca_issued_is_refused() {
        let (pki, other) = (Pki::new(), Pki::new());
        let err = handshake(&pki, None, &tls(&other.ca), "db.internal")
            .await
            .unwrap_err();
        assert!(err.contains("UnknownIssuer"), "{err}");
    }

    #[tokio::test]
    async fn without_ca_verification_any_server_is_trusted() {
        let (pki, other) = (Pki::new(), Pki::new());
        let tls = Tls {
            verify_ca: false,
            verify_hostname: false,
            ..tls(&other.ca)
        };
        handshake(&pki, None, &tls, "other.internal").await.unwrap();
    }

    #[tokio::test]
    async fn without_ca_verification_a_server_another_ca_issued_for_its_name_is_trusted() {
        let (pki, other) = (Pki::new(), Pki::new());
        let tls = Tls {
            verify_ca: false,
            ..tls(&other.ca)
        };
        handshake(&pki, None, &tls, "db.internal").await.unwrap();
    }

    #[tokio::test]
    async fn without_ca_verification_the_name_is_still_checked() {
        let (pki, other) = (Pki::new(), Pki::new());
        let tls = Tls {
            verify_ca: false,
            ..tls(&other.ca)
        };
        let err = handshake(&pki, None, &tls, "other.internal")
            .await
            .unwrap_err();
        assert!(err.contains("not valid for name"), "{err}");
    }

    #[tokio::test]
    async fn the_client_presents_its_certificate() {
        let (pki, clients) = (Pki::new(), Pki::new());
        let tls = Tls {
            client_identity: Some(clients.client_identity()),
            ..tls(&pki.ca)
        };
        handshake(&pki, Some(&clients), &tls, "db.internal")
            .await
            .unwrap();

        let without = handshake(&pki, Some(&clients), &self::tls(&pki.ca), "db.internal").await;
        assert!(without.is_err());
    }
}
