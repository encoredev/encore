//! The signing service's client: a gateway program's, which holds no keys.
//!
//! A program has its requests to services in other containers signed
//! ([`SigningClient::sign`]), and, where it owns the container's external
//! port, the calls other containers send it verified
//! ([`SigningClient::verify`]), and the requests the Encore platform sends it
//! ([`SigningClient::verify_platform`]), in place of the supervisor's
//! `container::auth` in `encore_gateway`. A verified call is then marked
//! verified for the service it is for as the supervisor marks one, which
//! takes no key.
//!
//! The client keeps one HTTP/2 connection to the socket, opened on first use
//! and again whenever it is lost, which every call shares. Each call has a
//! deadline ([`SigningClient::TIMEOUT`] by default), so a supervisor that
//! stops answering fails the request that waits on it rather than holding
//! it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use encore_reqauth::platform;
use encore_runtimecfg::signing::call_signing_client::CallSigningClient;
use encore_runtimecfg::signing::sign_request::Origin;
use encore_runtimecfg::signing::verify_response::Verdict as WireVerdict;
use encore_runtimecfg::signing::{SignRequest, VerifyPlatformRequest, VerifyRequest};
use http::{HeaderMap, HeaderName, HeaderValue};
use tonic::Code;
use tonic::transport::{Channel, Endpoint};

use crate::{Verdict, metadata};

/// A call to have signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call<'a> {
    /// A public request the gateway forwards to the service its route names.
    /// Signed only for a service on the gateway's routes, naming no caller.
    Forwarded { service: &'a str },
    /// A call the gateway's service makes itself, to any service. Names the
    /// gateway's service as its caller.
    Own { service: &'a str },
}

/// Why the signing service did not sign or verify a call.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// It could not be reached, or did not answer in time.
    #[error("the signing service at {} is unreachable: {message}", socket.display())]
    Unreachable { socket: PathBuf, message: String },
    /// It refused: the program is not one the supervisor started, the call
    /// is for a service it may not sign for, or for one it cannot.
    #[error("the signing service refused: {message}")]
    Refused { code: Code, message: String },
    /// It answered with what is not a signature or a verdict.
    #[error("the signing service answered with {0}")]
    InvalidAnswer(String),
}

/// A gateway program's connection to the signing service.
#[derive(Debug, Clone)]
pub struct SigningClient {
    socket: PathBuf,
    client: CallSigningClient<Channel>,
}

impl SigningClient {
    /// How long a call may take, connecting included, by default. The
    /// service answers from memory, so this is only ever reached when the
    /// supervisor is stuck or gone.
    pub const TIMEOUT: Duration = Duration::from_secs(2);

    /// A client of the service at `socket`, connected on first use.
    pub fn new(socket: impl Into<PathBuf>) -> SigningClient {
        SigningClient::with_timeout(socket, SigningClient::TIMEOUT)
    }

    /// [`new`](Self::new), each call taking at most `timeout`.
    pub fn with_timeout(socket: impl Into<PathBuf>, timeout: Duration) -> SigningClient {
        let socket = socket.into();
        let path = socket.clone();
        // The URI is not dialled: every connection is to the socket.
        let channel = Endpoint::from_static("http://signing.socket")
            .connect_timeout(timeout)
            .timeout(timeout)
            .connect_with_connector_lazy(tower::service_fn(move |_| {
                let path = path.clone();
                async move {
                    let stream = encore_os::ipc::UnixStream::connect(path).await?;
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
                }
            }));
        SigningClient {
            socket,
            client: CallSigningClient::new(channel),
        }
    }

    /// The socket it calls.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Signs `call`, whose request carries `headers`. Only its metadata
    /// headers are sent; apply the result to the request with
    /// [`Signed::apply`].
    pub async fn sign(&self, call: Call<'_>, headers: &HeaderMap) -> Result<Signed, Error> {
        let (service, origin) = match call {
            Call::Forwarded { service } => (service, Origin::Forwarded),
            Call::Own { service } => (service, Origin::Own),
        };
        let request = SignRequest {
            service: service.to_string(),
            origin: origin as i32,
            metadata: metadata::to_wire(headers, metadata::is_signed),
        };
        let response = self
            .client
            .clone()
            .sign(request)
            .await
            .map_err(|status| self.error(status))?
            .into_inner();
        let metadata = metadata::from_wire(response.metadata, metadata::is_metadata)
            .map_err(|err| Error::InvalidAnswer(format!("an invalid header: {err}")))?;
        Ok(Signed { metadata })
    }

    /// Checks a call another container sent, which carries `headers`. Only
    /// its metadata headers are sent.
    pub async fn verify(&self, headers: &HeaderMap) -> Result<Verdict, Error> {
        let request = VerifyRequest {
            metadata: metadata::to_wire(headers, metadata::is_metadata),
        };
        let response = self
            .client
            .clone()
            .verify(request)
            .await
            .map_err(|status| self.error(status))?
            .into_inner();
        match WireVerdict::try_from(response.verdict) {
            Ok(WireVerdict::Verified) => Ok(Verdict::Verified),
            Ok(WireVerdict::Unsigned) => Ok(Verdict::Unsigned),
            Ok(WireVerdict::Refused) => Ok(Verdict::Refused(response.reason)),
            Ok(WireVerdict::Unspecified) | Err(_) => Err(Error::InvalidAnswer(format!(
                "verdict {}, which is none",
                response.verdict
            ))),
        }
    }

    /// Checks a request from the Encore platform, whose `x-encore-auth` is
    /// `mac` over `signed`, with the platform's keys. Only what the MAC covers
    /// is sent, never the body. Answers with the verdict: verified, or
    /// refused with why.
    pub async fn verify_platform(
        &self,
        mac: &str,
        signed: &platform::Signed<'_>,
    ) -> Result<Result<(), String>, Error> {
        let request = VerifyPlatformRequest {
            mac: mac.to_string(),
            date: signed.date.to_string(),
            method: signed.method.to_string(),
            service: signed.service.unwrap_or_default().to_string(),
            path: signed.path.to_string(),
            query: signed.query.unwrap_or_default().to_string(),
        };
        let response = self
            .client
            .clone()
            .verify_platform(request)
            .await
            .map_err(|status| self.error(status))?
            .into_inner();
        Ok(match response.verified {
            true => Ok(()),
            false => Err(response.reason),
        })
    }

    /// A failed call, as an [`Error`]: the server answers only with the
    /// codes [`Error::Refused`] covers, so the others are the transport's.
    fn error(&self, status: tonic::Status) -> Error {
        match status.code() {
            Code::Unavailable | Code::Cancelled | Code::DeadlineExceeded | Code::Unknown => {
                Error::Unreachable {
                    socket: self.socket.clone(),
                    message: status.message().to_string(),
                }
            }
            code => Error::Refused {
                code,
                message: status.message().to_string(),
            },
        }
    }
}

/// A call's metadata as the signing service signed it.
#[derive(Debug, Clone)]
pub struct Signed {
    metadata: HeaderMap,
}

impl Signed {
    /// The headers: the signature, the method that made it, and every header
    /// it covers.
    pub fn headers(&self) -> &HeaderMap {
        &self.metadata
    }

    /// Sets the signed metadata on a request's `headers`, in place of every
    /// metadata header they carry, so that the request carries what was
    /// signed and nothing the signature does not vouch for.
    pub fn apply(&self, headers: &mut HeaderMap) {
        let stale: Vec<HeaderName> = headers
            .keys()
            .filter(|name| metadata::is_metadata(name.as_str()))
            .cloned()
            .collect();
        for name in stale {
            headers.remove(name);
        }
        for (name, value) in &self.metadata {
            headers.append(name.clone(), value.clone());
        }
    }

    /// [`apply`](Self::apply), to pingora's request headers, through their
    /// own methods, which keep the case they send each header name in.
    #[cfg(feature = "pingora")]
    pub fn apply_to_request(&self, req: &mut pingora_http::RequestHeader) -> Result<(), Error> {
        let stale: Vec<HeaderName> = req
            .headers
            .keys()
            .filter(|name| metadata::is_metadata(name.as_str()))
            .cloned()
            .collect();
        for name in stale {
            req.remove_header(&name);
        }
        for (name, value) in &self.metadata {
            req.append_header(name.clone(), value.clone())
                .map_err(|err| Error::InvalidAnswer(format!("a header pingora refuses: {err}")))?;
        }
        Ok(())
    }

    /// The headers, by name and value.
    pub fn iter(&self) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
        self.metadata.iter()
    }
}
