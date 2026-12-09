//! What can go wrong talking to the Encore Cloud platform.

use std::fmt;

use serde::Deserialize;

use crate::credentials::CredentialsError;

/// How much of an unparseable response body to quote back in an error.
const BODY_SNIPPET_LIMIT: usize = 256;

/// A failure reaching or using the Encore Cloud platform.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    /// The platform could not be reached, or the response body could not be
    /// read. Distinct from [`PlatformError::Api`]: nothing was decided, so a
    /// retry may well succeed.
    #[error("could not reach the Encore platform at {url}")]
    Transport {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    /// The platform answered, and the answer was a refusal.
    #[error(transparent)]
    Api(#[from] ApiError),

    /// The platform answered with something this client cannot interpret.
    #[error(
        "unexpected response from the Encore platform for {method} {path} (HTTP {status}): {reason}"
    )]
    Malformed {
        method: String,
        path: String,
        status: u16,
        reason: String,
    },

    /// The configured platform URL is not a URL.
    #[error("invalid Encore platform URL {url}")]
    InvalidUrl {
        url: String,
        #[source]
        source: url::ParseError,
    },

    /// The configured platform URL parses, but not as something this client can
    /// send a request to — `mailto:` and `data:` being the reachable cases, since
    /// both parse happily and neither has a host.
    #[error("the Encore platform URL {url} uses {scheme}, and must use http or https")]
    UnusableScheme { url: String, scheme: String },

    /// The HTTP client could not be constructed at all.
    #[error("could not create an HTTP client for the Encore platform")]
    ClientSetup {
        #[source]
        source: reqwest::Error,
    },

    /// A request body could not be encoded.
    #[error("could not encode the request body for {path}")]
    EncodeRequest {
        path: String,
        #[source]
        source: serde_json::Error,
    },

    /// A GraphQL operation was refused. Arrives inside an HTTP 200, which is
    /// why it is a variant of its own rather than an [`ApiError`].
    #[error("the Encore platform refused {operation}")]
    GraphQl {
        operation: String,
        #[source]
        errors: crate::graphql::GraphQlErrors,
    },

    /// An app id was not the shape of any id the platform issues, so it was
    /// refused before a request was built out of it. See
    /// [`app::check_app_id`](crate::app::check_app_id).
    #[error("{id:?} is not a valid Encore app id")]
    InvalidAppId { id: String },

    /// A streaming connection failed at the WebSocket layer — the handshake was
    /// refused with something other than an enveloped error, or an established
    /// stream broke. A handshake the platform *did* answer with an envelope
    /// becomes an [`Api`](PlatformError::Api) instead, so that a caller can read
    /// the code out of it. See [`crate::logs`].
    #[error("the connection to {url} failed")]
    Stream {
        url: String,
        #[source]
        source: tokio_tungstenite::tungstenite::Error,
    },
}

impl PlatformError {
    /// The platform's machine-readable error code, when the platform is what
    /// refused. Callers match on this to drive control flow — the device-auth
    /// poll loop continues while it sees `auth_pending`.
    pub fn code(&self) -> Option<&str> {
        match self {
            PlatformError::Api(err) => Some(err.code.as_str()),
            _ => None,
        }
    }

    /// The HTTP status the platform replied with, when it replied at all.
    ///
    /// Needed because one status is load-bearing rather than merely
    /// informational: `422` from the refresh endpoint means the refresh token
    /// itself was rejected, which ends the session.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            PlatformError::Api(err) => Some(err.status),
            _ => None,
        }
    }

    /// Which field the platform said was invalid, for a `validation` refusal
    /// that named one.
    ///
    /// A missing commit, branch and environment all arrive with one code and
    /// one message, distinguished only by this field.
    pub fn invalid_field(&self) -> Option<&str> {
        match self {
            PlatformError::Api(err) => err.detail.as_ref()?.get("field")?.as_str(),
            _ => None,
        }
    }

    /// A short suggestion for what the user should do about this, when there is
    /// one worth making.
    ///
    /// Kept beside the error rather than at the call sites so that every
    /// command reaching the platform gets the same advice for the same failure.
    /// Whether the same request could plausibly succeed if made again.
    ///
    /// For callers in a polling loop, where abandoning the wait costs a person
    /// the browser trip they are halfway through. Only failures about the
    /// connection or the platform's own health qualify — a 401 will still be a
    /// 401 in two seconds, and a body that is not the platform's will still not
    /// be, so neither is worth waiting out.
    pub fn is_transient(&self) -> bool {
        match self {
            PlatformError::Transport { .. } | PlatformError::Stream { .. } => true,
            PlatformError::Api(err) => err.status >= 500 || err.status == 429,
            _ => false,
        }
    }

    pub fn hint(&self) -> Option<&'static str> {
        match self {
            PlatformError::Api(err) => err.hint(),
            PlatformError::Transport { .. } | PlatformError::Stream { .. } => {
                Some("check your network connection, and $ENCORE_PLATFORM_API_URL if you set it")
            }
            PlatformError::InvalidUrl { .. } | PlatformError::UnusableScheme { .. } => {
                Some("$ENCORE_PLATFORM_API_URL must be an absolute URL, e.g. http://localhost:4000")
            }
            PlatformError::Malformed { .. } => Some(
                "this usually means $ENCORE_PLATFORM_API_URL points at something that is not the Encore platform",
            ),
            _ => None,
        }
    }
}

/// A failure to authenticate.
///
/// One type for the whole domain: obtaining credentials, renewing them, and
/// reading or writing the file they live in. Callers get a single `hint()` to
/// render, and a single type to match on — which is why the CLI needs no runtime
/// type inspection to report one of these well.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// There are no stored credentials.
    #[error("not logged in")]
    NotLoggedIn,

    /// There were credentials, but the platform will not renew them. They have
    /// been removed.
    #[error("your Encore session has expired")]
    SessionExpired,

    /// A login was started but never approved before its codes expired.
    #[error("the login was not completed in time")]
    TimedOut,

    /// The credential file could not be read or written.
    #[error(transparent)]
    Credentials(#[from] CredentialsError),

    /// The platform could not be reached, or refused for another reason.
    #[error(transparent)]
    Platform(#[from] PlatformError),
}

impl AuthError {
    /// What the user should do about this.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            AuthError::NotLoggedIn => Some("run `encore auth login` to authenticate"),
            AuthError::SessionExpired => Some("run `encore auth login` to sign in again"),
            AuthError::TimedOut => Some("run `encore auth login` again to get a new pairing code"),
            AuthError::Credentials(_) => None,
            AuthError::Platform(err) => err.hint(),
        }
    }

    /// Whether this means "there is nobody logged in", either because there
    /// never was or because the session ended.
    ///
    /// A login that timed out is not included: nothing was lost, the attempt
    /// simply did not finish.
    pub fn is_logged_out(&self) -> bool {
        matches!(self, AuthError::NotLoggedIn | AuthError::SessionExpired)
    }
}

/// An error the platform itself returned.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// The HTTP status the platform replied with.
    pub status: u16,
    /// The platform's stable, machine-readable code, e.g. `invalid_auth_key`.
    pub code: String,
    /// The platform's human-readable message, when it sent one.
    pub detailed_error: String,
    /// Structured specifics, such as which field failed validation.
    pub detail: Option<serde_json::Value>,
}

impl ApiError {
    /// Builds an error from a decoded response envelope.
    pub(crate) fn from_wire(status: u16, wire: WireError) -> Self {
        Self {
            status,
            code: wire.code,
            detailed_error: wire.detailed_error,
            detail: wire.detail,
        }
    }

    /// Builds an error for a failure response whose body did not decode.
    ///
    /// The status alone is still actionable, and quoting a bounded snippet of
    /// the body is what makes a misconfigured `$ENCORE_PLATFORM_API_URL`
    /// diagnosable. Only failure bodies reach here, which is why quoting is
    /// safe: success bodies are the ones that carry tokens.
    pub(crate) fn from_unparsed(status: u16, body: &[u8]) -> Self {
        let snippet = String::from_utf8_lossy(body);
        let snippet = snippet.trim();
        let detailed_error = if snippet.is_empty() {
            String::new()
        } else if snippet.len() > BODY_SNIPPET_LIMIT {
            format!(
                "{}…",
                &snippet[..char_boundary_at_or_below(snippet, BODY_SNIPPET_LIMIT)]
            )
        } else {
            snippet.to_owned()
        };
        Self {
            status,
            code: String::new(),
            detailed_error,
            detail: None,
        }
    }

    /// A short suggestion for recovering from this particular refusal.
    pub fn hint(&self) -> Option<&'static str> {
        // The device-flow codes come from the platform's `OAuth2API.writeErr`;
        // note that `auth_pending` and `auth_expired` both arrive as HTTP 400,
        // so the code, not the status, is what distinguishes them.
        match (self.status, self.code.as_str()) {
            (_, "invalid_auth_key") => {
                Some("check the key, or create a new one in the Platform Dashboard")
            }
            // An expected step of the device flow, not a problem to report.
            (_, "auth_pending") => None,
            (_, "auth_expired" | "auth_not_found") => {
                Some("the pairing code is no longer valid; run `encore auth login` to start again")
            }
            (_, "rate_limited") | (429, _) => {
                Some("you are being rate limited; wait a moment and try again")
            }
            (_, "unsupported_grant_type" | "invalid_request" | "invalid_client") => {
                Some("this CLI is not compatible with the platform it is talking to")
            }
            // `writeOAuth2Error`'s spelling of a dead or rejected grant.
            (_, "invalid_grant") => {
                Some("your session is no longer valid; run `encore auth login` again")
            }
            // The OAuth spelling of rate limiting.
            (_, "slow_down") => Some("you are being rate limited; wait a moment and try again"),
            (401 | 403, _) => Some("run `encore auth login` to authenticate"),
            (_, "internal") | (500..=599, _) => {
                Some("the Encore platform is having trouble; try again shortly")
            }
            _ => None,
        }
    }
}

/// The largest index at or below `limit` that splits `text` between characters.
///
/// `str::floor_char_boundary` would do this, but it is still unstable.
fn char_boundary_at_or_below(text: &str, limit: usize) -> usize {
    let mut end = limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

impl std::error::Error for ApiError {}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.detailed_error.is_empty() {
            return f.write_str(&self.detailed_error);
        }
        if !self.code.is_empty() {
            // Codes are snake_case identifiers; read them as words.
            return write!(
                f,
                "the Encore platform rejected the request: {}",
                self.code.replace('_', " ")
            );
        }
        write!(f, "the Encore platform returned HTTP {}", self.status)
    }
}

/// The platform's response envelope, which wraps every reply it sends.
///
/// The field names are fixed lowercase snake_case. That is not an inference from
/// observed traffic but from the platform's own declaration — `api.Response` in
/// `server/api/webapi/api/api.go` tags them `json:"ok"`, `json:"error,omitempty"`
/// and `json:"data,omitempty"`. Since the platform only ever *writes* this
/// shape, the tags are authoritative and no other casing can occur.
///
/// (The Go client declares these fields capitalized and works only because
/// `encoding/json` matches names case-insensitively when decoding. A port that
/// copied those names verbatim would fail on every response.)
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Envelope {
    pub ok: bool,
    /// Absent rather than null on success: the platform tags it `omitempty`.
    #[serde(default)]
    pub error: Option<WireError>,
    #[serde(default)]
    pub data: Option<serde_json::Value>,
}

/// The `error` object inside an [`Envelope`].
///
/// Mirrors the anonymous struct in the platform's `api.Error`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct WireError {
    /// The platform's stable code, from `CodedError.ExternalCode()`.
    pub code: String,
    /// Structured specifics, from `CodedError.ExternalDetail()`.
    #[serde(default)]
    pub detail: Option<serde_json::Value>,
    /// The platform's own human-readable message, which it annotates as such.
    /// The Go client does not model this field and so discards the only
    /// user-facing message the platform offers.
    #[serde(default)]
    pub detailed_error: String,
}

/// A spec-compliant OAuth 2.0 error body.
///
/// The platform uses *both* error shapes, chosen per handler, so a client must
/// understand each:
///
/// * `api.Error` → the [`Envelope`] above. Used by every `/login/*` endpoint and
///   by the device-code grant (`OAuth2API.writeErr`).
/// * `writeOAuth2Error` → this shape. Used by the `refresh_token` grant on
///   `/oauth/token`, by the authorization endpoints, and for malformed-request
///   rejections — the places that have to obey the OAuth spec.
///
/// The two are told apart by trying each; they share no field names.
#[derive(Debug, Deserialize)]
pub(crate) struct OAuthError {
    pub error: String,
    #[serde(default)]
    pub error_description: String,
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_the_platform_being_unwell_is_worth_waiting_out() {
        // What a polling caller rides out. The 503 is the one that mattered: a
        // gateway resetting a connection mid-wait used to abandon a browser trip
        // the user had already finished.
        let unwell = ApiError {
            status: 503,
            code: String::new(),
            detailed_error: "upstream connect error or disconnect/reset before headers".to_owned(),
            detail: None,
        };
        assert!(PlatformError::Api(unwell).is_transient());

        let logged_out = ApiError {
            status: 401,
            code: "unauthorized".to_owned(),
            detailed_error: String::new(),
            detail: None,
        };
        assert!(!PlatformError::Api(logged_out).is_transient());

        // Not the platform at all — waiting will not make it become the platform.
        assert!(
            !PlatformError::Malformed {
                method: "POST".to_owned(),
                path: "/graphql".to_owned(),
                status: 200,
                reason: "expected value".to_owned(),
            }
            .is_transient()
        );
    }
    use super::*;

    #[test]
    fn decodes_the_production_error_envelope() {
        // Captured verbatim from POST /login/auth-key with an invalid key.
        let body =
            r#"{"ok":false,"error":{"code":"invalid_auth_key","detail":null,"detailed_error":""}}"#;
        let envelope: Envelope = serde_json::from_str(body).unwrap();
        assert!(!envelope.ok);
        let err = ApiError::from_wire(401, envelope.error.unwrap());
        assert_eq!(err.code, "invalid_auth_key");
        assert_eq!(
            err.to_string(),
            "the Encore platform rejected the request: invalid auth key"
        );
        assert!(err.hint().unwrap().contains("Dashboard"));
    }

    #[test]
    fn decodes_structured_detail() {
        let body = r#"{"ok":false,"error":{"code":"validation","detail":{"field":"env"}}}"#;
        let envelope: Envelope = serde_json::from_str(body).unwrap();
        assert!(!envelope.ok);
        let wire = envelope.error.unwrap();
        assert_eq!(wire.code, "validation");
        assert_eq!(wire.detail.unwrap()["field"], "env");
    }

    #[test]
    fn a_success_envelope_omits_error_entirely() {
        // The platform tags `error` omitempty, so absence is the success case.
        let envelope: Envelope = serde_json::from_str(r#"{"ok":true,"data":{"a":1}}"#).unwrap();
        assert!(envelope.ok);
        assert!(envelope.error.is_none());
    }

    #[test]
    fn an_expired_pairing_code_is_distinguished_by_code_not_status() {
        // Both `auth_pending` and `auth_expired` arrive as HTTP 400.
        let pending = ApiError::from_wire(
            400,
            WireError {
                code: "auth_pending".into(),
                ..Default::default()
            },
        );
        let expired = ApiError::from_wire(
            400,
            WireError {
                code: "auth_expired".into(),
                ..Default::default()
            },
        );
        assert_eq!(pending.hint(), None);
        assert!(expired.hint().unwrap().contains("start again"));
    }

    #[test]
    fn prefers_the_platforms_own_message_when_it_sends_one() {
        let wire = WireError {
            code: "validation".into(),
            detailed_error: "environment \"prod\" does not exist".into(),
            detail: None,
        };
        let err = ApiError::from_wire(400, wire);
        assert_eq!(err.to_string(), "environment \"prod\" does not exist");
    }

    #[test]
    fn falls_back_to_the_status_when_there_is_nothing_else() {
        let err = ApiError::from_wire(503, WireError::default());
        assert_eq!(err.to_string(), "the Encore platform returned HTTP 503");
        assert!(err.hint().unwrap().contains("try again"));
    }

    #[test]
    fn decodes_the_oauth_error_shape_the_refresh_grant_uses() {
        let body = r#"{"error":"invalid_grant","error_description":"invalid refresh token"}"#;
        let err: OAuthError = serde_json::from_str(body).unwrap();
        assert_eq!(err.error, "invalid_grant");
        assert_eq!(err.error_description, "invalid refresh token");
    }

    #[test]
    fn quotes_an_unparseable_failure_body() {
        let err = ApiError::from_unparsed(502, b"<html>Bad Gateway</html>");
        assert!(err.to_string().contains("Bad Gateway"), "{err}");
    }

    #[test]
    fn bounds_the_quoted_body() {
        let err = ApiError::from_unparsed(500, "x".repeat(10_000).as_bytes());
        assert!(
            err.detailed_error.len() <= BODY_SNIPPET_LIMIT + 4,
            "unbounded"
        );
    }

    #[test]
    fn quoting_a_body_never_panics_on_multibyte_boundaries() {
        // A snippet limit that lands mid-character must not split it.
        let err = ApiError::from_unparsed(500, "é".repeat(1_000).as_bytes());
        assert!(!err.detailed_error.is_empty());
    }

    #[test]
    fn auth_failures_point_at_login() {
        let err = ApiError::from_wire(401, WireError::default());
        assert_eq!(err.hint(), Some("run `encore auth login` to authenticate"));
    }

    #[test]
    fn a_pending_device_authorization_is_not_worth_a_hint() {
        let wire = WireError {
            code: "auth_pending".into(),
            ..Default::default()
        };
        assert_eq!(ApiError::from_wire(428, wire).hint(), None);
    }

    #[test]
    fn exposes_the_code_for_control_flow() {
        let wire = WireError {
            code: "auth_pending".into(),
            ..Default::default()
        };
        let err = PlatformError::Api(ApiError::from_wire(428, wire));
        assert_eq!(err.code(), Some("auth_pending"));
    }
}
