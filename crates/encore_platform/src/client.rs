//! The HTTP client for the Encore Cloud platform.
//!
//! Two request shapes exist, because the platform has two conventions:
//!
//! * The `/login/*` endpoints take JSON and always wrap their reply in a
//!   `{"ok":…,"data":…,"error":…}` envelope — see [`PlatformClient::post`].
//! * The `/oauth/*` endpoints take form-encoded bodies and return their result
//!   unwrapped, using the envelope only for failures — see
//!   [`PlatformClient::post_form`].
//!
//! The client holds no global state and no ambient credentials: a token is
//! passed per request. That is what lets `encore auth logout` take effect
//! everywhere without restarting the daemon — the Go client kept the token
//! source in a package-level variable that `Logout` reassigned, which is why
//! logging out there had to kill the daemon to be believed.

use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::{PlatformConfig, go_arch, go_os};
use crate::error::{ApiError, Envelope, OAuthError, PlatformError};
use crate::secret::Secret;

/// How long a single request may take before it is abandoned.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a streamed reply may run. Longer than any rollout stage takes;
/// the bound exists only so that a stream cannot outlive one.
const STREAM_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

/// How long establishing the connection may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How many times a request may be attempted in total.
const MAX_ATTEMPTS: u32 = 3;

/// The first retry delay; each subsequent retry doubles it.
///
/// No jitter: a CLI is a single client, so there is no herd to spread out, and
/// deterministic backoff is one less thing to reason about in tests.
const BASE_BACKOFF: Duration = Duration::from_millis(250);

/// What a request carries.
enum Body<'a> {
    Empty,
    /// Pre-serialized JSON.
    Json(Vec<u8>),
    /// Form fields, encoded as `application/x-www-form-urlencoded`.
    Form(&'a [(&'a str, &'a str)]),
}

impl Body<'_> {
    /// Serializes `body`, naming `path` if it cannot be.
    fn json<B: Serialize + ?Sized>(path: &str, body: &B) -> Result<Self, PlatformError> {
        serde_json::to_vec(body)
            .map(Body::Json)
            .map_err(|source| PlatformError::EncodeRequest {
                path: path.to_owned(),
                source,
            })
    }
}

/// A client for the Encore Cloud platform's HTTP API.
#[derive(Debug, Clone)]
pub struct PlatformClient {
    http: reqwest::Client,
    config: PlatformConfig,
}

impl PlatformClient {
    /// Builds a client for the given platform.
    pub fn new(config: PlatformConfig) -> Result<Self, PlatformError> {
        let http = crate::tls::http_client()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(config.user_agent())
            .build()
            .map_err(|source| PlatformError::ClientSetup { source })?;
        Ok(Self { http, config })
    }

    /// How this client is configured.
    pub fn config(&self) -> &PlatformConfig {
        &self.config
    }

    /// `POST`s JSON to an enveloped endpoint and returns its `data`.
    ///
    /// `auth` is the access token to present, or `None` for the endpoints that
    /// take none — the login endpoints, which are what mint a token in the
    /// first place.
    pub async fn post<B, T>(
        &self,
        path: &str,
        body: &B,
        auth: Option<&Secret>,
    ) -> Result<T, PlatformError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        self.enveloped("POST", path, Body::json(path, body)?, auth)
            .await
    }

    /// `PATCH`es JSON to an enveloped endpoint and returns its `data`.
    ///
    /// The settings endpoints, which take one field at a time and leave the rest
    /// alone — so the body is what to change rather than what the record should
    /// become.
    pub async fn patch<B, T>(
        &self,
        path: &str,
        body: &B,
        auth: Option<&Secret>,
    ) -> Result<T, PlatformError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        self.enveloped("PATCH", path, Body::json(path, body)?, auth)
            .await
    }

    /// `GET`s from an enveloped endpoint and returns its `data`.
    pub async fn get<T>(&self, path: &str, auth: Option<&Secret>) -> Result<T, PlatformError>
    where
        T: DeserializeOwned,
    {
        self.enveloped("GET", path, Body::Empty, auth).await
    }

    /// `GET`s an endpoint only if what the caller already has is out of date.
    ///
    /// `known` is the validator from a previous reply. When the platform agrees
    /// nothing has changed it answers `304` with no body, and the caller keeps
    /// what it had — which for the secret values endpoint is the difference
    /// between one cheap indexed query and one KMS decrypt per secret.
    ///
    /// An endpoint with no validator simply never answers `304` and sends no
    /// `ETag`, so a caller written this way keeps working against an older
    /// platform.
    pub async fn get_if_changed<T>(
        &self,
        path: &str,
        auth: Option<&Secret>,
        known: Option<&str>,
    ) -> Result<Conditional<T>, PlatformError>
    where
        T: DeserializeOwned,
    {
        let headers: Vec<(&str, &str)> = known
            .map(|etag| vec![("If-None-Match", etag)])
            .unwrap_or_default();

        let (status, bytes, response_headers) = self
            .send_with("GET", path, Body::Empty, auth, &headers)
            .await?;

        if status == NOT_MODIFIED {
            return Ok(Conditional::Unchanged);
        }

        let etag = response_headers
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let value = unwrap_envelope("GET", path, status, &bytes)?;
        Ok(Conditional::Fresh { value, etag })
    }

    /// `POST`s a form-encoded body to an endpoint that returns its result
    /// unwrapped, as the OAuth endpoints do.
    pub async fn post_form<T>(&self, path: &str, form: &[(&str, &str)]) -> Result<T, PlatformError>
    where
        T: DeserializeOwned,
    {
        let (status, bytes) = self.send("POST", path, Body::Form(form), None).await?;
        unwrapped(path, status, &bytes)
    }

    /// `POST`s JSON to an endpoint that returns its result *unenveloped*.
    ///
    /// The GraphQL endpoint's shape: no `{ok, data, error}` wrapper, and — the
    /// part that matters — failure reported inside a 200. So a success status
    /// here means only "the request arrived", and the caller decides what the
    /// body says. See [`crate::graphql`].
    pub(crate) async fn post_unwrapped<B, T>(
        &self,
        path: &str,
        body: &B,
        auth: Option<&Secret>,
    ) -> Result<T, PlatformError>
    where
        B: Serialize + ?Sized,
        T: DeserializeOwned,
    {
        let (status, bytes) = self
            .send("POST", path, Body::json(path, body)?, auth)
            .await?;
        // A non-200 from `/graphql` is the platform refusing before the query
        // was ever run — an expired token, say — and those *are* enveloped.
        unwrapped(path, status, &bytes)
    }

    /// `GET`s an endpoint whose reply is a stream, and hands back the response
    /// unread once the platform has accepted the request.
    ///
    /// For the server-sent event endpoints, which answer for as long as what
    /// they follow is running. So [`REQUEST_TIMEOUT`] would cut them off, and
    /// this request is allowed [`STREAM_TIMEOUT`] instead. A stream that goes
    /// quiet is the reader's to notice.
    ///
    /// Tried once: a caller following a stream reconnects anyway, and knows
    /// where it left off, which a retry here would not.
    pub(crate) async fn open_stream(
        &self,
        path: &str,
        auth: Option<&Secret>,
        headers: &[(&str, &str)],
    ) -> Result<reqwest::Response, PlatformError> {
        let url = self.config.endpoint_url(path)?;
        let mut request = self
            .http
            .get(url.clone())
            .timeout(STREAM_TIMEOUT)
            .header("X-Encore-Version", self.config.cli_version())
            .header("X-Encore-GOOS", go_os())
            .header("X-Encore-GOARCH", go_arch());
        if let Some(token) = auth {
            request = request.bearer_auth(token.expose());
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let transport = |source| PlatformError::Transport {
            url: url.to_string(),
            source,
        };
        let response = request.send().await.map_err(transport)?;
        let status = response.status().as_u16();
        tracing::debug!(path, status, "encore platform stream");
        if response.status().is_success() {
            return Ok(response);
        }
        let bytes = response.bytes().await.map_err(transport)?;
        Err(PlatformError::Api(decode_failure(status, &bytes)))
    }

    /// Sends a request whose reply is always enveloped, and unwraps it.
    async fn enveloped<T>(
        &self,
        method: &str,
        path: &str,
        body: Body<'_>,
        auth: Option<&Secret>,
    ) -> Result<T, PlatformError>
    where
        T: DeserializeOwned,
    {
        let (status, bytes) = self.send(method, path, body, auth).await?;
        unwrap_envelope(method, path, status, &bytes)
    }

    /// Performs the HTTP request, retrying only where a retry is provably safe.
    ///
    /// Returns the status and body for any status the platform actually
    /// produced; only a failure to reach it or to read its reply is an `Err`.
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Body<'_>,
        auth: Option<&Secret>,
    ) -> Result<(u16, Vec<u8>), PlatformError> {
        let (status, bytes, _) = self.send_with(method, path, body, auth, &[]).await?;
        Ok((status, bytes))
    }

    /// As [`send`](Self::send), also sending `headers` and returning the
    /// response's own.
    ///
    /// Split out rather than folded in because only the conditional request
    /// needs either half, and threading both through every call site would make
    /// four callers carry an argument for one.
    async fn send_with(
        &self,
        method: &str,
        path: &str,
        body: Body<'_>,
        auth: Option<&Secret>,
        headers: &[(&str, &str)],
    ) -> Result<(u16, Vec<u8>, reqwest::header::HeaderMap), PlatformError> {
        let url = self.config.endpoint_url(path)?;
        let http_method = reqwest::Method::from_bytes(method.as_bytes())
            .expect("callers pass valid HTTP methods");

        let mut attempt = 0;
        loop {
            attempt += 1;

            let mut request = self
                .http
                .request(http_method.clone(), url.clone())
                // Kept as `X-Encore-GO*` for continuity with the Go CLI: the
                // platform has consumed these header names for years.
                .header("X-Encore-Version", self.config.cli_version())
                .header("X-Encore-GOOS", go_os())
                .header("X-Encore-GOARCH", go_arch());

            match &body {
                Body::Empty => {}
                Body::Json(encoded) => {
                    request = request
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(encoded.clone());
                }
                Body::Form(fields) => request = request.form(fields),
            }
            if let Some(token) = auth {
                request = request.bearer_auth(token.expose());
            }
            for (name, value) in headers {
                request = request.header(*name, *value);
            }

            let started = std::time::Instant::now();
            match request.send().await {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if is_retryable_status(status) && attempt < MAX_ATTEMPTS {
                        backoff(attempt).await;
                        continue;
                    }
                    let response_headers = response.headers().clone();
                    let bytes =
                        response
                            .bytes()
                            .await
                            .map_err(|source| PlatformError::Transport {
                                url: url.to_string(),
                                source,
                            })?;
                    // Deliberately no body: request and response bodies carry
                    // tokens and secret values, and the Go client's habit of
                    // trace-logging them whole is how credentials reach logs.
                    tracing::debug!(
                        method,
                        path,
                        status,
                        attempt,
                        elapsed_ms = started.elapsed().as_millis(),
                        "encore platform request"
                    );
                    return Ok((status, bytes.to_vec(), response_headers));
                }
                // Only a failure to *connect* is retried. A request that reached
                // the platform may already have been acted on, and some of these
                // endpoints are single-use — replaying an OAuth code exchange
                // would burn the code and lose the token it was about to return.
                Err(err) if err.is_connect() && attempt < MAX_ATTEMPTS => {
                    tracing::debug!(method, path, attempt, "retrying after connect failure");
                    backoff(attempt).await;
                }
                Err(source) => {
                    return Err(PlatformError::Transport {
                        url: url.to_string(),
                        source,
                    });
                }
            }
        }
    }
}

/// Statuses that mean the platform declined to handle the request at all, so
/// re-sending it cannot duplicate any effect.
fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// Waits before attempt `attempt + 1`.
async fn backoff(attempt: u32) {
    let delay = BASE_BACKOFF * 2u32.pow(attempt - 1);
    tokio::time::sleep(delay).await;
}

/// The status the platform answers a conditional request with when the caller's
/// copy is current.
const NOT_MODIFIED: u16 = 304;

/// What a conditional request found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conditional<T> {
    /// The caller's copy is current; the platform sent no body.
    Unchanged,
    /// A new value, and the validator to present next time — absent when the
    /// platform does not implement one.
    Fresh { value: T, etag: Option<String> },
}

/// Reads the platform's `{ok, data, error}` envelope.
///
/// Shared by the plain and conditional request paths, which differ only in how
/// they came by the bytes.
/// Decodes the reply of an endpoint that returns its result unenveloped, where
/// only a failure status carries an envelope.
fn unwrapped<T>(path: &str, status: u16, bytes: &[u8]) -> Result<T, PlatformError>
where
    T: DeserializeOwned,
{
    if !(200..300).contains(&status) {
        return Err(PlatformError::Api(decode_failure(status, bytes)));
    }
    serde_json::from_slice(bytes).map_err(|err| PlatformError::Malformed {
        method: "POST".to_owned(),
        path: path.to_owned(),
        status,
        reason: err.to_string(),
    })
}

fn unwrap_envelope<T>(
    method: &str,
    path: &str,
    status: u16,
    bytes: &[u8],
) -> Result<T, PlatformError>
where
    T: DeserializeOwned,
{
    let malformed = |reason: String| PlatformError::Malformed {
        method: method.to_owned(),
        path: path.to_owned(),
        status,
        reason,
    };

    let envelope: Envelope = match serde_json::from_slice(bytes) {
        Ok(envelope) => envelope,
        // A failure status with an unparseable body is still a refusal, and
        // reporting it as one is more useful than reporting a decode error.
        Err(_) if !(200..300).contains(&status) => {
            return Err(PlatformError::Api(decode_failure(status, bytes)));
        }
        Err(err) => return Err(malformed(err.to_string())),
    };

    if !envelope.ok {
        return Err(PlatformError::Api(ApiError::from_wire(
            status,
            envelope.error.unwrap_or_default(),
        )));
    }

    // An endpoint that returns nothing sends no `data`; `T` is `()` there,
    // which deserializes from null.
    let data = envelope.data.unwrap_or(serde_json::Value::Null);
    serde_json::from_value(data).map_err(|err| malformed(err.to_string()))
}

/// Interprets a failure response body.
///
/// Always yields an [`ApiError`] rather than a decode failure, because the
/// caller's next move is decided by the code — and a refusal we could not parse
/// is still a refusal. A body that is not an envelope at all means we are not
/// talking to the platform, and gets quoted so that is diagnosable.
///
/// Both of the platform's error shapes are tried, because it emits both
/// depending on the handler: the envelope from `api.Error`, and the
/// spec-compliant OAuth body from `writeOAuth2Error` (see [`OAuthError`]).
/// Within `/oauth/token` the shape even depends on the grant — the device-code
/// grant envelopes, the refresh grant does not.
pub(crate) fn decode_failure(status: u16, bytes: &[u8]) -> ApiError {
    if let Ok(envelope) = serde_json::from_slice::<Envelope>(bytes)
        && let Some(wire) = envelope.error
    {
        return ApiError::from_wire(status, wire);
    }
    if let Ok(oauth) = serde_json::from_slice::<OAuthError>(bytes) {
        return ApiError {
            status,
            code: oauth.error,
            detailed_error: oauth.error_description,
            detail: None,
        };
    }
    ApiError::from_unparsed(status, bytes)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::test_server::serve;

    fn client(base: &str) -> PlatformClient {
        PlatformClient::new(PlatformConfig::new(base, "9.9.9").unwrap()).unwrap()
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Token {
        access_token: String,
    }

    #[tokio::test]
    async fn unwraps_the_envelopes_data() {
        let (base, _fake) =
            serve(vec![(200, r#"{"ok":true,"data":{"access_token":"tok"}}"#)]).await;
        let got: Token = client(&base)
            .post("/login/auth-key", &serde_json::json!({}), None)
            .await
            .unwrap();
        assert_eq!(got.access_token, "tok");
    }

    #[tokio::test]
    async fn sends_the_diagnostic_headers_the_platform_expects() {
        let (base, fake) = serve(vec![(200, r#"{"ok":true,"data":null}"#)]).await;
        let _: () = client(&base).get("/whoami", None).await.unwrap();

        let seen = fake.requests();
        let headers = &seen[0].headers;
        assert_eq!(headers["x-encore-version"], "9.9.9");
        assert_eq!(headers["user-agent"], "EncoreCLI/9.9.9");
        // Go's spellings, not Rust's.
        assert!(!headers["x-encore-goarch"].to_str().unwrap().contains('_'));
        assert!(headers.get("authorization").is_none(), "no token was given");
    }

    #[tokio::test]
    async fn presents_a_bearer_token_when_given_one() {
        let (base, fake) = serve(vec![(200, r#"{"ok":true,"data":null}"#)]).await;
        let token = Secret::new("tok-abc");
        let _: () = client(&base).get("/apps", Some(&token)).await.unwrap();

        let seen = fake.requests();
        assert_eq!(seen[0].headers["authorization"], "Bearer tok-abc");
    }

    #[tokio::test]
    async fn turns_the_envelopes_error_into_an_api_error() {
        // The production shape, verified against the real platform.
        let (base, _fake) = serve(vec![(
            401,
            r#"{"ok":false,"error":{"code":"invalid_auth_key","detail":null,"detailed_error":""}}"#,
        )])
        .await;

        let err = client(&base)
            .post::<_, Token>("/login/auth-key", &serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("invalid_auth_key"));
        assert!(err.hint().unwrap().contains("Dashboard"));
    }

    #[tokio::test]
    async fn form_endpoints_send_form_encoding_and_get_a_bare_body() {
        let (base, fake) = serve(vec![(200, r#"{"access_token":"tok"}"#)]).await;
        let got: Token = client(&base)
            .post_form(
                "/oauth/token",
                &[("grant_type", "device_code"), ("x", "a b")],
            )
            .await
            .unwrap();
        assert_eq!(got.access_token, "tok");

        let seen = fake.requests();
        assert_eq!(
            seen[0].headers[axum::http::header::CONTENT_TYPE],
            "application/x-www-form-urlencoded"
        );
        assert_eq!(seen[0].body, "grant_type=device_code&x=a+b");
    }

    #[tokio::test]
    async fn form_endpoint_failures_still_yield_the_platform_code() {
        // HTTP 400 is what the platform's writeErr uses for auth_pending.
        let (base, _fake) = serve(vec![(
            400,
            r#"{"ok":false,"error":{"code":"auth_pending","detail":null,"detailed_error":""}}"#,
        )])
        .await;
        let err = client(&base)
            .post_form::<Token>("/oauth/token", &[])
            .await
            .unwrap_err();
        // The device-auth poll keys its whole loop off this.
        assert_eq!(err.code(), Some("auth_pending"));
    }

    #[tokio::test]
    async fn understands_the_oauth_error_shape_the_refresh_grant_uses() {
        let (base, _fake) = serve(vec![(
            400,
            r#"{"error":"invalid_grant","error_description":"invalid refresh token"}"#,
        )])
        .await;
        let err = client(&base)
            .post_form::<Token>("/oauth/token", &[("grant_type", "refresh_token")])
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("invalid_grant"));
    }

    #[tokio::test]
    async fn accepts_any_success_status_with_a_bare_body() {
        // The OAuth endpoints reply 200 with an unwrapped body; accepting the
        // whole 2xx range means a 201 from any of them would work too.
        let (base, _fake) = serve(vec![(201, r#"{"access_token":"tok"}"#)]).await;
        let got: Token = client(&base)
            .post_form("/oauth/device-auth", &[("client_id", "encore_cli")])
            .await
            .unwrap();
        assert_eq!(got.access_token, "tok");
    }

    #[tokio::test]
    async fn retries_a_503_then_succeeds() {
        let (base, fake) = serve(vec![
            (503, r#"{"ok":false,"error":{"code":"unavailable"}}"#),
            (200, r#"{"ok":true,"data":{"access_token":"tok"}}"#),
        ])
        .await;

        let got: Token = client(&base)
            .post("/login/auth-key", &serde_json::json!({}), None)
            .await
            .unwrap();
        assert_eq!(got.access_token, "tok");
        assert_eq!(fake.count(), 2, "should have retried once");
    }

    #[tokio::test]
    async fn gives_up_after_the_attempt_limit() {
        let (base, fake) = serve(vec![(
            503,
            r#"{"ok":false,"error":{"code":"unavailable"}}"#,
        )])
        .await;
        let err = client(&base)
            .post::<_, Token>("/login/auth-key", &serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("unavailable"));
        assert_eq!(
            fake.count(),
            MAX_ATTEMPTS as usize,
            "should stop at the attempt limit"
        );
    }

    #[tokio::test]
    async fn never_retries_a_plain_rejection() {
        // A 400 is a decision; replaying it could duplicate a side effect and
        // cannot change the answer.
        let (base, fake) =
            serve(vec![(400, r#"{"ok":false,"error":{"code":"validation"}}"#)]).await;
        let _ = client(&base)
            .post::<_, Token>("/login/oauth:exchange-token", &serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(fake.count(), 1, "must not be replayed");
    }

    #[tokio::test]
    async fn reports_a_non_platform_response_as_malformed() {
        let (base, _fake) = serve(vec![(200, "<html>hello</html>")]).await;
        let err = client(&base)
            .post::<_, Token>("/login/auth-key", &serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert!(matches!(err, PlatformError::Malformed { .. }), "{err:?}");
        assert!(err.hint().unwrap().contains("ENCORE_PLATFORM_API_URL"));
    }

    #[tokio::test]
    async fn quotes_a_failing_gateway_that_is_not_the_platform() {
        let (base, _fake) = serve(vec![(502, "<html>Bad Gateway</html>")]).await;
        let err = client(&base)
            .post::<_, Token>("/login/auth-key", &serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Bad Gateway"), "{err}");
    }

    #[tokio::test]
    async fn an_endpoint_returning_nothing_deserializes_as_unit() {
        let (base, _fake) = serve(vec![(200, r#"{"ok":true}"#)]).await;
        let nothing: () = client(&base)
            .post("/login/logout", &serde_json::json!({}), None)
            .await
            .unwrap();
        assert_eq!(nothing, ());
    }

    #[tokio::test]
    async fn reports_an_unreachable_platform_as_transport() {
        // Port 1 on loopback refuses connections immediately.
        let err = client("http://127.0.0.1:1")
            .get::<()>("/whoami", None)
            .await
            .unwrap_err();
        assert!(matches!(err, PlatformError::Transport { .. }), "{err:?}");
        assert!(err.hint().unwrap().contains("network"));
    }

    #[tokio::test]
    async fn requests_reach_the_path_that_was_asked_for() {
        let (base, fake) = serve(vec![(200, r#"{"ok":true,"data":null}"#)]).await;
        let _: () = client(&base)
            .get("/login/oauth:create-session", None)
            .await
            .unwrap();
        let seen = fake.requests();
        assert_eq!(seen[0].method, "GET");
        // A doubled slash here would mean `endpoint_url` regressed.
        assert_eq!(seen[0].path, "/login/oauth:create-session");
    }
}

/// Tests that talk to the real Encore Cloud platform.
///
/// Ignored by default: they need network access and depend on a service outside
/// this repository, so they must never gate CI. Run them deliberately when
/// changing how responses are decoded:
///
/// ```sh
/// cargo test -p encore-platform -- --ignored --nocapture
/// ```
#[cfg(test)]
mod production_tests {
    use super::*;

    /// Confirms the envelope decoding against the live API, using the one
    /// endpoint that gives a definite, side-effect-free refusal: exchanging an
    /// auth key that cannot exist. Nothing is created and nothing is consumed.
    #[tokio::test]
    #[ignore = "talks to the production Encore platform"]
    async fn rejects_an_invalid_auth_key() {
        let config = PlatformConfig::from_env("0.0.0-test").unwrap();
        eprintln!("platform: {}", config.api_base_url());
        let client = PlatformClient::new(config).unwrap();

        let body = serde_json::json!({ "auth_key": "definitely-not-a-real-key" });
        let err = client
            .post::<_, serde_json::Value>("/login/auth-key", &body, None)
            .await
            .expect_err("an invalid key must be refused");

        eprintln!("code: {:?}", err.code());
        eprintln!("message: {err}");
        eprintln!("hint: {:?}", err.hint());

        assert_eq!(
            err.code(),
            Some("invalid_auth_key"),
            "the platform's error code changed, or decoding broke: {err}"
        );
    }
}
