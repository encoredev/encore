//! Opening a WebSocket to the platform, as the log stream and the database
//! tunnel both do.
//!
//! The handshake is the same for every route: the bearer token, the headers
//! the Go CLI sends, and the `Origin` the platform's upgrader allowlists for
//! the CLI. A refusal arrives as the HTTP response that was not a 101, and the
//! platform envelopes those exactly as it does an ordinary request, so it is
//! decoded into [`PlatformError::Api`] for the caller to match the code of.

use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};

use crate::PlatformClient;
use crate::client::decode_failure;
use crate::config::{go_arch, go_os};
use crate::error::PlatformError;
use crate::secret::Secret;

/// An open WebSocket to the platform.
pub(crate) type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Opens a WebSocket to `path`, which may carry a query, adding `headers` to
/// the ones every handshake sends.
///
/// Returns the socket and the URL it reached, for errors to name.
pub(crate) async fn dial(
    client: &PlatformClient,
    token: &Secret,
    path: &str,
    headers: &[(&'static str, &str)],
) -> Result<(Socket, String), PlatformError> {
    let url = client.config().ws_endpoint_url(path)?;

    let mut request =
        url.as_str()
            .into_client_request()
            .map_err(|source| PlatformError::Stream {
                url: url.to_string(),
                source,
            })?;
    let sent = request.headers_mut();
    sent.insert(
        "authorization",
        header_value(&format!("Bearer {}", token.expose())),
    );
    sent.insert("user-agent", header_value(&client.config().user_agent()));
    sent.insert(
        "x-encore-version",
        header_value(client.config().cli_version()),
    );
    sent.insert("x-encore-goos", header_value(go_os()));
    sent.insert("x-encore-goarch", header_value(go_arch()));
    // The platform's upgrader checks `Origin` against an allowlist that names
    // this exact value for CLI connections.
    sent.insert("origin", header_value("http://encore-cli.local"));
    for (name, value) in headers {
        sent.insert(*name, header_value(value));
    }

    match connect_async_tls_with_config(request, None, false, Some(tls())).await {
        Ok((socket, _response)) => Ok((socket, url.to_string())),
        // A refusal arrives as the HTTP response that was not a 101, and the
        // platform envelopes those exactly as it does for an ordinary request —
        // so it is worth decoding rather than reporting as a failed handshake.
        Err(WsError::Http(response)) => {
            let status = response.status().as_u16();
            let body = response.into_body().unwrap_or_default();
            Err(PlatformError::Api(decode_failure(status, &body)))
        }
        Err(source) => Err(PlatformError::Stream {
            url: url.to_string(),
            source,
        }),
    }
}

/// The TLS configuration for the platform's sockets.
fn tls() -> Connector {
    Connector::Rustls(crate::tls::websocket())
}

/// Builds a header value, replacing anything unrepresentable with an empty one.
///
/// Every caller passes a value this client constructed, so the fallback is
/// unreachable in practice — but a token is one of them, and panicking on a
/// malformed credential would be a poor way to report "log in again".
fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `wss` path is not reachable from these tests — a fake platform is
    /// served over plain HTTP — so the TLS configuration is asserted directly.
    ///
    /// It is worth its own test because getting it wrong is a *panic*, not an
    /// error: `rustls` aborts when the process compiles in more than one crypto
    /// provider and nothing has said which to use, and the `encore` binary does
    /// compile in two. Building the configuration here is the whole of the
    /// operation that panicked.
    #[test]
    fn builds_its_tls_configuration_without_asking_rustls_to_guess() {
        assert!(matches!(tls(), Connector::Rustls(_)));
    }
}
