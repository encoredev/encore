//! Obtaining credentials from the platform.
//!
//! Two ways in:
//!
//! * The auth-key exchange, below — the non-interactive path, where CI jobs and
//!   agents present a key instead of opening a browser.
//! * The [`device`] flow, where a person approves the CLI in a browser.
//!
//! Both end in a [`Credentials`] ready to store, and both go through the
//! platform's `LoginResponse`-shaped or flat token replies documented here and
//! in [`device`].

pub mod device;

use serde::Deserialize;

use crate::client::PlatformClient;
use crate::credentials::Credentials;
use crate::error::PlatformError;
use crate::secret::Secret;
use crate::token::TokenResponse;

/// Exchanges an auth key for a token.
const AUTH_KEY_PATH: &str = "/login/auth-key";

/// The environment variable CI and agents use instead of an interactive login.
const AUTH_KEY_ENV: &str = "ENCORE_AUTH_KEY";

/// Who a token was issued to, as every login reply reports it beside the token.
///
/// Flattened into the replies rather than nested, because that is how both
/// shapes carry it — see [`LoginResponse`] and [`device`].
#[derive(Debug, Default, Deserialize)]
pub struct Actor {
    /// The platform's id for whoever this token represents, user or app.
    #[serde(default)]
    pub actor: String,
    /// Set when logging in as a person. Auth keys always resolve to an app, so
    /// this is empty for them.
    #[serde(default)]
    pub email: String,
    /// Set when logging in as an app.
    #[serde(default)]
    pub app_slug: String,
}

impl Actor {
    /// Pairs the identity with `token` to make credentials ready to store.
    pub(crate) fn credentials(
        self,
        token: &TokenResponse,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Credentials {
        Credentials {
            access_token: token.access_token.clone(),
            token_type: token.token_type.clone(),
            refresh_token: token.refresh_token.clone(),
            expiry: token.expires_at(now),
            actor: self.actor,
            email: self.email,
            app_slug: self.app_slug,
            extra: serde_json::Map::new(),
        }
    }
}

/// The platform's reply to a login that returns its token *nested*, as
/// `/login/auth-key` does. The credential file keeps those fields at the top
/// level, so the two are not interchangeable.
#[derive(Debug, Deserialize)]
pub struct LoginResponse {
    #[serde(flatten)]
    pub who: Actor,
    /// The token itself.
    pub token: TokenResponse,
}

impl LoginResponse {
    /// Turns the reply into credentials ready to be stored.
    pub fn into_credentials(self, now: chrono::DateTime<chrono::Utc>) -> Credentials {
        self.who.credentials(&self.token, now)
    }
}

/// Exchanges an auth key for credentials.
///
/// The key identifies an application, not a person, so the result always
/// describes an app — which is why `encore auth whoami` reports
/// `logged in as app <slug>` after this.
pub async fn with_auth_key(
    client: &PlatformClient,
    auth_key: &Secret,
) -> Result<Credentials, PlatformError> {
    // Serialized by hand rather than through a struct: the request has exactly
    // one field and wrapping the secret in a `Serialize` type would mean giving
    // `Secret` a serializer that leaks it into arbitrary payloads.
    let body = serde_json::json!({ "auth_key": auth_key.expose() });
    let response: LoginResponse = client.post(AUTH_KEY_PATH, &body, None).await?;
    Ok(response.into_credentials(chrono::Utc::now()))
}

/// The auth key set in the environment, if there is one.
///
/// Resolved by the caller rather than read wherever it is needed, so that the
/// one place this variable is consulted is obvious and everything downstream
/// stays testable without mutating process state. An empty value counts as
/// unset, as elsewhere in Encore.
pub fn auth_key_from_env() -> Option<Secret> {
    std::env::var(AUTH_KEY_ENV)
        .ok()
        .filter(|key| !key.is_empty())
        .map(Secret::new)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};

    use super::*;
    use crate::Identity;
    use crate::config::PlatformConfig;
    use crate::credentials::format_expiry;
    use crate::test_server::serve;

    /// The platform's reply, as `LoginResponse` marshals it: the token nested
    /// under `token`, and an absolute `expiry` because this is a new token.
    const APP_LOGIN: &str = concat!(
        r#"{"ok":true,"data":{"actor":"app_2abc","app_slug":"my-app","token":{"#,
        r#""access_token":"tok","token_type":"Bearer","refresh_token":"r1","#,
        r#""expiry":"2030-01-01T00:00:00Z"}}}"#
    );

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, crate::test_server::Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    #[tokio::test]
    async fn exchanges_a_key_for_app_credentials() {
        let (client, fake) = client(vec![(200, APP_LOGIN)]).await;

        let credentials = with_auth_key(&client, &Secret::new("ek_secret"))
            .await
            .unwrap();

        assert_eq!(credentials.access_token.expose(), "tok");
        assert_eq!(credentials.refresh_token.expose(), "r1");
        assert_eq!(credentials.actor, "app_2abc");
        assert_eq!(
            credentials.identity(),
            Identity::App {
                slug: "my-app".into()
            }
        );
        assert_eq!(
            credentials.expiry.map(format_expiry).as_deref(),
            Some("2030-01-01T00:00:00Z")
        );

        let request = &fake.requests()[0];
        assert_eq!(request.path, "/login/auth-key");
        assert_eq!(request.method, "POST");
        assert_eq!(request.body, r#"{"auth_key":"ek_secret"}"#);
        // The exchange is what mints a token, so it carries none.
        assert!(request.headers.get("authorization").is_none());
    }

    /// A refresh-style reply (relative lifetime) must still produce an absolute
    /// expiry, the same as it does on the refresh path.
    #[tokio::test]
    async fn resolves_a_relative_lifetime_at_login() {
        let reply = r#"{"ok":true,"data":{"actor":"app_1","app_slug":"a","token":{"access_token":"t","expires_in":3600}}}"#;
        let (client, _fake) = client(vec![(200, reply)]).await;

        let credentials = with_auth_key(&client, &Secret::new("k")).await.unwrap();
        let expiry = credentials.expiry.expect("an expiry");
        assert!(expiry > Utc::now());
        assert!(expiry < Utc::now() + TimeDelta::seconds(3601));
    }

    /// The production behaviour, verified against the live API in phase 2.
    #[tokio::test]
    async fn reports_an_invalid_key_with_a_usable_hint() {
        let rejection =
            r#"{"ok":false,"error":{"code":"invalid_auth_key","detail":null,"detailed_error":""}}"#;
        let (client, _fake) = client(vec![(401, rejection)]).await;

        let err = with_auth_key(&client, &Secret::new("nope"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("invalid_auth_key"));
        assert!(err.hint().unwrap().contains("Dashboard"));
    }

    #[tokio::test]
    async fn reports_a_missing_key_the_platform_rejects() {
        let rejection = r#"{"ok":false,"error":{"code":"missing_auth_key"}}"#;
        let (client, _fake) = client(vec![(400, rejection)]).await;

        let err = with_auth_key(&client, &Secret::new("")).await.unwrap_err();
        assert_eq!(err.code(), Some("missing_auth_key"));
    }

    #[test]
    fn a_user_login_keeps_its_email() {
        // The same response type serves the interactive flows, which do carry one.
        let body = r#"{"actor":"usr_1","email":"dev@encore.dev","token":{"access_token":"t"}}"#;
        let response: LoginResponse = serde_json::from_str(body).unwrap();
        let credentials = response.into_credentials(Utc::now());
        assert_eq!(
            credentials.identity(),
            Identity::User {
                email: "dev@encore.dev".into()
            }
        );
    }

    #[test]
    fn fresh_credentials_carry_no_unknown_fields() {
        let body = r#"{"actor":"app_1","app_slug":"a","token":{"access_token":"t"}}"#;
        let response: LoginResponse = serde_json::from_str(body).unwrap();
        let credentials = response.into_credentials(Utc::now());
        // Nothing to preserve on a brand-new credential; the file gains fields
        // only from tooling that writes them.
        assert!(credentials.extra.is_empty());
        assert_eq!(
            serde_json::to_string(&credentials).unwrap(),
            r#"{"access_token":"t","actor":"app_1","app_slug":"a"}"#
        );
    }
}
