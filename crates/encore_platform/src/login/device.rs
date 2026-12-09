//! The device-authorization flow: the CLI shows a code, a person approves it in
//! a browser, and the CLI polls until they have.
//!
//! This is the path `encore auth login` takes with no arguments. It suits
//! a terminal better than a redirect-based flow because nothing has to listen on
//! a local port — which is what makes it work over SSH and inside containers.
//!
//! Note the shape difference from the auth-key exchange: this grant returns its
//! token *flat*, with the token fields and the identity fields at the same
//! level, where `/login/auth-key` nests the token under `token`. That is the
//! platform's `encoreoauth2.Token`, which embeds `login.OAuthToken` and adds the
//! identity beside it.

use std::time::Duration;

use base64::Engine;
use chrono::Utc;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::client::PlatformClient;
use crate::credentials::Credentials;
use crate::error::{AuthError, PlatformError};
use crate::login::Actor;
use crate::secret::Secret;
use crate::token::TokenResponse;

/// Begins a device authorization.
const DEVICE_AUTH_PATH: &str = "/oauth/device-auth";

/// Exchanges an approved device code for a token.
const TOKEN_PATH: &str = "/oauth/token";

/// The grant type identifying the device-code flow, from RFC 8628.
const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// How this CLI identifies itself. The platform requires a non-empty client id
/// and records it against the attempt.
const CLIENT_ID: &str = "encore_cli";

/// How long to wait between polls when the platform does not say. It does say
/// (2 seconds), so this is only a floor for an older or stubbed platform.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Added to the polling interval each time the platform asks us to slow down.
const SLOW_DOWN_PENALTY: Duration = Duration::from_secs(5);

/// How long the flow may run when the platform does not say.
const DEFAULT_EXPIRY: Duration = Duration::from_secs(1800);

/// Bytes of randomness behind the PKCE verifier.
///
/// 32 bytes encode to 43 base64url characters, inside RFC 7636's 43–128 range.
const VERIFIER_BYTES: usize = 32;

/// The platform's reply to beginning a device authorization.
#[derive(Debug, Deserialize)]
struct BeginResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    /// Lifetime of both codes, in seconds.
    #[serde(default)]
    expires_in: u64,
    /// Seconds between polls. The platform documents 5 as the default when it
    /// omits this.
    #[serde(default)]
    interval: u64,
}

/// The flat token body the device-code grant returns: the token's fields and
/// the identity's at the same level.
#[derive(Debug, Deserialize)]
struct DeviceToken {
    #[serde(flatten)]
    token: TokenResponse,
    #[serde(flatten)]
    who: Actor,
}

impl DeviceToken {
    fn into_credentials(self, now: chrono::DateTime<Utc>) -> Credentials {
        self.who.credentials(&self.token, now)
    }
}

/// A device authorization waiting to be approved.
///
/// The caller shows [`user_code`](Self::user_code) and
/// [`verification_uri`](Self::verification_uri) to the user, then waits. The
/// device code and PKCE verifier are held privately: they are the secrets that
/// prove this CLI is the one that started the flow.
#[derive(Debug)]
pub struct DeviceAuthorization {
    /// The short code the user confirms matches what the CLI printed. Shown to
    /// the user, so not a secret.
    pub user_code: String,
    /// Where the user goes to approve.
    pub verification_uri: String,
    /// How long the codes remain valid.
    pub expires_in: Duration,
    device_code: Secret,
    code_verifier: Secret,
    interval: Duration,
}

impl DeviceAuthorization {
    /// How long to wait between polls.
    pub fn poll_interval(&self) -> Duration {
        self.interval
    }

    /// Shrinks the timings so tests exercise the waiting loop without waiting.
    ///
    /// Real time rather than a paused clock: the polls go over a real socket, and
    /// auto-advancing time under in-flight IO could trip the client's own
    /// request timeout instead of the interval under test.
    #[cfg(test)]
    fn with_timings(mut self, interval: Duration, expires_in: Duration) -> Self {
        self.interval = interval;
        self.expires_in = expires_in;
        self
    }
}

/// Begins a device authorization.
///
/// Generates a fresh PKCE verifier and sends only its hash, so the secret that
/// completes the flow never leaves this process until the poll that redeems it.
pub async fn begin(client: &PlatformClient) -> Result<DeviceAuthorization, PlatformError> {
    let code_verifier = generate_code_verifier();
    let challenge = code_challenge(code_verifier.expose());

    let response: BeginResponse = client
        .post_form(
            DEVICE_AUTH_PATH,
            &[("client_id", CLIENT_ID), ("code_challenge", &challenge)],
        )
        .await?;

    let interval = match response.interval {
        0 => DEFAULT_POLL_INTERVAL,
        seconds => Duration::from_secs(seconds),
    };
    let expires_in = match response.expires_in {
        0 => DEFAULT_EXPIRY,
        seconds => Duration::from_secs(seconds),
    };

    Ok(DeviceAuthorization {
        user_code: response.user_code,
        verification_uri: response.verification_uri,
        expires_in,
        device_code: Secret::new(response.device_code),
        code_verifier,
        interval,
    })
}

/// The result of asking whether the user has approved yet.
#[derive(Debug)]
pub enum PollOutcome {
    /// Not yet; ask again after the interval.
    Pending,
    /// Asking too often; lengthen the interval.
    SlowDown,
    /// Approved.
    Authorized(Box<Credentials>),
}

/// Asks once whether the authorization has been approved.
///
/// `auth_pending` and rate limiting are ordinary states of this flow rather than
/// failures, so they come back as outcomes; anything else is an error.
pub async fn poll(
    client: &PlatformClient,
    authorization: &DeviceAuthorization,
) -> Result<PollOutcome, PlatformError> {
    let result: Result<DeviceToken, PlatformError> = client
        .post_form(
            TOKEN_PATH,
            &[
                ("grant_type", DEVICE_CODE_GRANT),
                ("device_code", authorization.device_code.expose()),
                ("code_verifier", authorization.code_verifier.expose()),
            ],
        )
        .await;

    match result {
        Ok(token) => Ok(PollOutcome::Authorized(Box::new(
            token.into_credentials(Utc::now()),
        ))),
        Err(err) => match err.code() {
            // Both spellings: the platform uses `rate_limited` on this path and
            // `slow_down` on the OAuth-shaped ones.
            Some("auth_pending") => Ok(PollOutcome::Pending),
            Some("rate_limited" | "slow_down") => Ok(PollOutcome::SlowDown),
            _ => Err(err),
        },
    }
}

/// Waits for the user to approve the authorization.
///
/// Sleeps before the first poll: the user has just been shown a URL and cannot
/// possibly have finished yet, so asking immediately only wastes a request.
///
/// Gives up once the codes have expired. The platform reports that itself as
/// `auth_expired`, and the local deadline is a backstop so a platform that stops
/// answering cannot leave this looping forever.
pub async fn wait_for_credentials(
    client: &PlatformClient,
    authorization: &DeviceAuthorization,
) -> Result<Credentials, AuthError> {
    let deadline = tokio::time::Instant::now() + authorization.expires_in;
    let mut interval = authorization.interval;

    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(AuthError::TimedOut);
        }
        tokio::time::sleep(interval).await;

        match poll(client, authorization).await? {
            PollOutcome::Authorized(credentials) => return Ok(*credentials),
            PollOutcome::Pending => {}
            PollOutcome::SlowDown => {
                interval += SLOW_DOWN_PENALTY;
                tracing::debug!(?interval, "the platform asked us to poll less often");
            }
        }
    }
}

/// A fresh PKCE code verifier.
fn generate_code_verifier() -> Secret {
    let mut bytes = [0u8; VERIFIER_BYTES];
    // The OS CSPRNG: this value is what stops anyone else redeeming our device
    // code, so it must not come from a seeded generator.
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    Secret::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The PKCE challenge for a verifier: `base64url(sha256(verifier))`, unpadded.
///
/// The platform recomputes exactly this and compares in constant time, so the
/// encoding has to match it precisely.
fn code_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;
    use crate::config::PlatformConfig;
    use crate::credentials::format_expiry;
    use crate::test_server::{Fake, serve};

    /// What `BeginDeviceAuthorizationFlow` returns: a bare body, HTTP 200.
    const BEGIN_REPLY: &str = concat!(
        r#"{"device_code":"dev-code-1","user_code":"WDJB-MJHT","#,
        r#""verification_uri":"https://app.encore.dev/auth/device/abc","#,
        r#""expires_in":1800,"interval":2}"#
    );

    /// The device-code grant's reply: token fields and identity, all flat.
    const TOKEN_REPLY: &str = concat!(
        r#"{"access_token":"tok","token_type":"Bearer","refresh_token":"r1","#,
        r#""expiry":"2030-01-01T00:00:00Z","actor":"usr_1","email":"dev@encore.dev"}"#
    );

    const PENDING: &str = r#"{"ok":false,"error":{"code":"auth_pending"}}"#;

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    /// The verifier and challenge must satisfy exactly what the platform
    /// recomputes: `base64url_nopad(sha256(verifier))`.
    #[test]
    fn the_challenge_is_the_hash_of_the_verifier() {
        // A worked example, independent of our own helpers: the RFC 7636
        // appendix-B verifier and its published challenge.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            code_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn the_verifier_is_a_valid_pkce_length() {
        let verifier = generate_code_verifier();
        let len = verifier.expose().len();
        assert!(
            (43..=128).contains(&len),
            "length {len} is outside RFC 7636"
        );
    }

    #[test]
    fn each_verifier_is_different() {
        let a = generate_code_verifier();
        let b = generate_code_verifier();
        assert_ne!(a.expose(), b.expose(), "verifiers must not repeat");
    }

    #[test]
    fn the_verifier_uses_only_url_safe_characters() {
        let verifier = generate_code_verifier();
        assert!(
            verifier
                .expose()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "got {}",
            verifier.expose()
        );
    }

    #[tokio::test]
    async fn begin_sends_only_the_challenge_never_the_verifier() {
        let (client, fake) = client(vec![(200, BEGIN_REPLY)]).await;

        let authorization = begin(&client).await.unwrap();

        let request = &fake.requests()[0];
        assert_eq!(request.path, "/oauth/device-auth");
        assert_eq!(
            request.form_field("client_id").as_deref(),
            Some("encore_cli")
        );

        let challenge = request.form_field("code_challenge").expect("a challenge");
        assert!(!challenge.is_empty());
        // The whole point of PKCE: the secret stays here until it is redeemed.
        assert!(request.form_field("code_verifier").is_none());
        assert!(!request.body.contains("verifier"));

        assert_eq!(authorization.user_code, "WDJB-MJHT");
        assert_eq!(
            authorization.verification_uri,
            "https://app.encore.dev/auth/device/abc"
        );
        assert_eq!(authorization.poll_interval(), Duration::from_secs(2));
        assert_eq!(authorization.expires_in, Duration::from_secs(1800));
    }

    #[tokio::test]
    async fn falls_back_to_safe_timings_when_the_platform_omits_them() {
        let reply = r#"{"device_code":"d","user_code":"u","verification_uri":"https://x"}"#;
        let (client, _fake) = client(vec![(200, reply)]).await;

        let authorization = begin(&client).await.unwrap();
        assert_eq!(authorization.poll_interval(), DEFAULT_POLL_INTERVAL);
        assert_eq!(authorization.expires_in, DEFAULT_EXPIRY);
    }

    #[tokio::test]
    async fn a_poll_redeems_the_device_code_and_the_verifier() {
        let (client, fake) = client(vec![(200, BEGIN_REPLY), (200, TOKEN_REPLY)]).await;
        let authorization = begin(&client).await.unwrap();

        let outcome = poll(&client, &authorization).await.unwrap();
        let PollOutcome::Authorized(credentials) = outcome else {
            panic!("expected authorization, got {outcome:?}");
        };

        assert_eq!(credentials.access_token.expose(), "tok");
        assert_eq!(credentials.refresh_token.expose(), "r1");
        assert_eq!(
            credentials.identity(),
            Identity::User {
                email: "dev@encore.dev".into()
            }
        );
        assert_eq!(
            credentials.expiry.map(format_expiry).as_deref(),
            Some("2030-01-01T00:00:00Z")
        );

        let request = &fake.requests()[1];
        assert_eq!(request.path, "/oauth/token");
        assert_eq!(
            request.form_field("grant_type").as_deref(),
            Some("urn:ietf:params:oauth:grant-type:device_code")
        );
        assert_eq!(
            request.form_field("device_code").as_deref(),
            Some("dev-code-1")
        );
        assert!(request.form_field("code_verifier").is_some());
    }

    /// `auth_pending` is how the flow says "not yet", so it must not surface as
    /// an error — the Go client's whole poll loop hinges on the same check.
    #[tokio::test]
    async fn a_pending_authorization_is_not_a_failure() {
        let (client, _fake) = client(vec![(200, BEGIN_REPLY), (400, PENDING)]).await;
        let authorization = begin(&client).await.unwrap();

        assert!(matches!(
            poll(&client, &authorization).await.unwrap(),
            PollOutcome::Pending
        ));
    }

    #[tokio::test]
    async fn rate_limiting_asks_for_a_longer_interval() {
        let limited = r#"{"ok":false,"error":{"code":"rate_limited"}}"#;
        let (client, _fake) = client(vec![(200, BEGIN_REPLY), (429, limited)]).await;
        let authorization = begin(&client).await.unwrap();

        assert!(matches!(
            poll(&client, &authorization).await.unwrap(),
            PollOutcome::SlowDown
        ));
    }

    /// An expired pairing code shares HTTP 400 with `auth_pending`, so only the
    /// code distinguishes them. Treating it as pending would poll forever.
    #[tokio::test]
    async fn an_expired_pairing_code_is_an_error_not_a_pending_state() {
        let expired = r#"{"ok":false,"error":{"code":"auth_expired"}}"#;
        let (client, _fake) = client(vec![(200, BEGIN_REPLY), (400, expired)]).await;
        let authorization = begin(&client).await.unwrap();

        let err = poll(&client, &authorization).await.unwrap_err();
        assert_eq!(err.code(), Some("auth_expired"));
        assert!(err.hint().unwrap().contains("start again"));
    }

    #[tokio::test]
    async fn an_unknown_device_code_is_an_error() {
        let missing = r#"{"ok":false,"error":{"code":"auth_not_found"}}"#;
        let (client, _fake) = client(vec![(200, BEGIN_REPLY), (404, missing)]).await;
        let authorization = begin(&client).await.unwrap();

        assert_eq!(
            poll(&client, &authorization).await.unwrap_err().code(),
            Some("auth_not_found")
        );
    }

    #[tokio::test]
    async fn waiting_polls_until_the_user_approves() {
        let (client, fake) = client(vec![
            (200, BEGIN_REPLY),
            (400, PENDING),
            (400, PENDING),
            (200, TOKEN_REPLY),
        ])
        .await;
        let authorization = begin(&client)
            .await
            .unwrap()
            .with_timings(Duration::from_millis(5), Duration::from_secs(30));

        let credentials = wait_for_credentials(&client, &authorization).await.unwrap();
        assert_eq!(credentials.access_token.expose(), "tok");
        // One begin, two pending polls, then the approval.
        assert_eq!(fake.count(), 4);
    }

    #[tokio::test]
    async fn waiting_gives_up_once_the_codes_expire() {
        // Never approved, and the codes outlive only a couple of polls.
        let (client, _fake) = client(vec![(200, BEGIN_REPLY), (400, PENDING)]).await;
        let authorization = begin(&client)
            .await
            .unwrap()
            .with_timings(Duration::from_millis(5), Duration::from_millis(20));

        let err = wait_for_credentials(&client, &authorization)
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::TimedOut), "{err:?}");
        assert!(err.hint().unwrap().contains("again"));
    }

    #[tokio::test]
    async fn waiting_surfaces_a_real_failure_immediately() {
        let expired = r#"{"ok":false,"error":{"code":"auth_expired"}}"#;
        let (client, _fake) = client(vec![(200, BEGIN_REPLY), (400, expired)]).await;
        let authorization = begin(&client)
            .await
            .unwrap()
            .with_timings(Duration::from_millis(5), Duration::from_secs(30));

        let err = wait_for_credentials(&client, &authorization)
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::Platform(_)), "{err:?}");
    }

    #[test]
    fn debug_output_hides_the_device_code_and_verifier() {
        let authorization = DeviceAuthorization {
            user_code: "WDJB-MJHT".into(),
            verification_uri: "https://x".into(),
            expires_in: DEFAULT_EXPIRY,
            device_code: Secret::new("dev-code-1"),
            code_verifier: Secret::new("verifier-1"),
            interval: DEFAULT_POLL_INTERVAL,
        };
        let rendered = format!("{authorization:?}");
        assert!(!rendered.contains("dev-code-1"), "{rendered}");
        assert!(!rendered.contains("verifier-1"), "{rendered}");
        // The parts the user must see are still legible.
        assert!(rendered.contains("WDJB-MJHT"));
    }
}
