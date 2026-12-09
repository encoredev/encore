//! Getting a usable access token, refreshing it when it has aged out.
//!
//! [`TokenSource`] is the only thing that touches refresh. Everything that needs
//! to authenticate asks it for a token; nothing else reads the credential file
//! for that purpose.
//!
//! Two properties are deliberate:
//!
//! * **The file is the truth, not a cached copy.** Credentials are re-read from
//!   disk once the short cache window lapses, so `encore auth logout` in one
//!   terminal takes effect in the daemon within a second, with no restart.
//! * **Identity survives a refresh.** The refresh endpoint returns only token
//!   fields, so the stored email/app-slug must be carried across rather than
//!   replaced — otherwise `encore auth whoami` would go blank after an hour.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;

use crate::client::PlatformClient;
use crate::credentials::{CredentialStore, Credentials, CredentialsError, Identity, go_timestamp};
use crate::error::{AuthError, PlatformError};
use crate::login;
use crate::secret::Secret;

/// The endpoint that exchanges a refresh token for a fresh access token.
///
/// The platform also accepts `grant_type=refresh_token` at `/oauth/token`, but
/// this is the endpoint the Go CLI uses, and using the same one keeps a shared
/// credential file behaving identically whichever binary refreshed it.
const REFRESH_PATH: &str = "/login/oauth:refresh-token";

/// The status the platform returns when the refresh token itself is rejected.
///
/// `api.Validation` maps to 422, and the refresh handler answers an invalid
/// refresh token with exactly that. It is the signal that the session is over
/// rather than that the request failed.
const REFRESH_TOKEN_REJECTED: u16 = 422;

/// How long a read of the credential file is reused before going back to disk.
///
/// Short enough that logging out is noticed promptly, long enough that a command
/// making many platform calls does not re-read the file for each one. Matches the
/// Go CLI's one-second cache.
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(1);

/// A token body as the platform's OAuth endpoints return it.
///
/// Note what is *not* here: the principal. The refresh endpoint returns
/// `login.OAuthToken`, which carries no email or app slug, so a refresh can only
/// update the token half of a credential (see [`TokenResponse::merge_into`]).
#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: Secret,
    #[serde(default)]
    pub token_type: String,
    /// Present when the platform rotates the refresh token; absent when the
    /// existing one stays valid.
    #[serde(default)]
    pub refresh_token: Secret,
    /// An absolute expiry. The platform sends this for newly issued tokens.
    #[serde(default, with = "go_timestamp")]
    pub expiry: Option<DateTime<Utc>>,
    /// A lifetime in seconds. The platform sends this for *refreshes* instead of
    /// an absolute expiry — see [`TokenResponse::expires_at`].
    #[serde(default)]
    pub expires_in: i64,
}

impl TokenResponse {
    /// When this token stops being valid, resolved to an absolute instant.
    ///
    /// The platform documents the split explicitly: `expiry` is used for new
    /// tokens, `expires_in` for refreshes. Resolving the relative form here is
    /// what keeps a refreshed credential from carrying the *old*, already-past
    /// expiry — which would make every subsequent request refresh again, forever.
    pub fn expires_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if self.expires_in > 0 {
            return now.checked_add_signed(TimeDelta::seconds(self.expires_in));
        }
        self.expiry
    }

    /// Applies this token to an existing credential, keeping its identity.
    ///
    /// Fields the response omits are left as they were: a refresh that does not
    /// rotate the refresh token must not clear the one already stored.
    pub fn merge_into(&self, mut credentials: Credentials, now: DateTime<Utc>) -> Credentials {
        credentials.access_token = self.access_token.clone();
        if !self.token_type.is_empty() {
            credentials.token_type = self.token_type.clone();
        }
        if !self.refresh_token.is_empty() {
            credentials.refresh_token = self.refresh_token.clone();
        }
        credentials.expiry = self.expires_at(now);
        // The absolute expiry just written is the single source of truth; a
        // leftover relative `expires_in` beside it would only mislead whoever
        // reads the file next.
        credentials.extra.remove("expires_in");
        credentials
    }
}

/// How a [`TokenSource`] should behave.
#[derive(Debug, Clone)]
pub struct TokenSourceOptions {
    /// How long a read of the credential file is reused before going back to
    /// disk. Shorter means a logout elsewhere is noticed sooner.
    pub cache_ttl: Duration,
    /// An auth key to exchange when there are no usable stored credentials.
    pub auth_key: Option<Secret>,
}

impl Default for TokenSourceOptions {
    fn default() -> Self {
        Self {
            cache_ttl: DEFAULT_CACHE_TTL,
            auth_key: None,
        }
    }
}

/// The credential file's contents, and when they were read.
#[derive(Default)]
struct Cache {
    credentials: Option<Credentials>,
    read_at: Option<Instant>,
}

impl Cache {
    fn is_fresh(&self, ttl: Duration) -> bool {
        self.read_at.is_some_and(|at| at.elapsed() < ttl)
    }
}

/// An access token and how long it is good for.
#[derive(Debug, Clone)]
pub struct Access {
    pub token: Secret,
    /// When the token stops being accepted, or `None` if the platform did not
    /// say — in which case nothing should cache it.
    pub expiry: Option<DateTime<Utc>>,
}

impl Access {
    /// The expiry as RFC 3339, to the second.
    ///
    /// Here rather than at the call site so that a caller needs no date library
    /// of its own to say when a token this crate issued runs out.
    ///
    /// Whole seconds, deliberately: sub-second precision says nothing useful
    /// about a token that lives for an hour, and the one consumer is Kubernetes,
    /// whose `metav1.Time` both emits and expects second precision. Distinct
    /// from [`credentials::format_expiry`](crate::credentials::format_expiry),
    /// which keeps sub-second digits because it has to write the credential file
    /// the way the Go CLI writes it.
    pub fn expires_at(&self) -> Option<String> {
        self.expiry
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    }

    /// The token a credential currently holds.
    fn of(credentials: &Credentials) -> Self {
        Access {
            token: credentials.access_token.clone(),
            expiry: credentials.expiry,
        }
    }
}

/// Supplies access tokens for the logged-in principal.
#[derive(Clone)]
pub struct TokenSource {
    inner: Arc<Inner>,
}

struct Inner {
    store: CredentialStore,
    client: PlatformClient,
    cache_ttl: Duration,
    /// An auth key to fall back on when there are no usable credentials. Set
    /// from `$ENCORE_AUTH_KEY` by the caller; see
    /// [`login::auth_key_from_env`].
    auth_key: Option<Secret>,
    /// Guards both the cache and the act of refreshing. Held across the refresh
    /// request so that concurrent callers do not each spend a refresh token: the
    /// second caller waits, then finds the token the first one stored.
    cache: tokio::sync::Mutex<Cache>,
}

impl TokenSource {
    /// A token source over a credential file and a platform client.
    pub fn new(store: CredentialStore, client: PlatformClient) -> Self {
        Self::with_options(store, client, TokenSourceOptions::default())
    }

    /// A token source with explicit options.
    ///
    /// A constructor rather than builder methods on `self`: clones of a
    /// `TokenSource` share one cache, so adjusting settings afterwards could only
    /// either affect every clone or silently detach this one.
    pub fn with_options(
        store: CredentialStore,
        client: PlatformClient,
        options: TokenSourceOptions,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                client,
                cache_ttl: options.cache_ttl,
                auth_key: options.auth_key,
                cache: tokio::sync::Mutex::new(Cache::default()),
            }),
        }
    }

    /// The credential file this source reads.
    pub fn store(&self) -> &CredentialStore {
        &self.inner.store
    }

    /// The stored credentials, or `None` when nobody is logged in.
    ///
    /// Never contacts the platform, so the token it returns may be expired. Ask
    /// for [`access_token`](Self::access_token) to get one that is usable.
    pub async fn credentials(&self) -> Result<Option<Credentials>, AuthError> {
        let mut cache = self.inner.cache.lock().await;
        let credentials = self.load(&mut cache)?;
        Ok(credentials.cloned())
    }

    /// Who is logged in, or `None` when nobody is.
    ///
    /// Deliberately independent of tokens: this answers from the file alone, so
    /// `encore auth whoami` works offline and never triggers a refresh.
    pub async fn identity(&self) -> Result<Option<Identity>, AuthError> {
        Ok(self
            .credentials()
            .await?
            .as_ref()
            .map(Credentials::identity))
    }

    /// Forgets the cached credentials, so the next read comes from disk.
    ///
    /// Called after logging out or in, where waiting out the cache window would
    /// mean reporting stale state back to the user who just changed it.
    pub async fn invalidate(&self) {
        *self.inner.cache.lock().await = Cache::default();
    }

    /// An access token that is valid now, refreshing first if it is not.
    ///
    /// With no usable stored credentials, falls back to exchanging a configured
    /// auth key — the path CI jobs and agents take, where there is nobody to run
    /// an interactive login. The exchange happens here, on first need, rather
    /// than at startup: a command that never talks to the platform should not
    /// make a network call just in case.
    pub async fn access_token(&self) -> Result<Secret, AuthError> {
        Ok(self.access().await?.token)
    }

    /// The same token, with the moment it stops being accepted.
    ///
    /// The expiry is `None` when the platform did not state one, which callers
    /// should treat as "do not cache" rather than "never expires".
    pub async fn access(&self) -> Result<Access, AuthError> {
        let mut cache = self.inner.cache.lock().await;

        match self.token_from_store(&mut cache).await {
            Err(err) if err.is_logged_out() => {
                match self.login_with_auth_key(&mut cache).await? {
                    Some(token) => Ok(token),
                    // No key to fall back on, so report why there were no
                    // credentials rather than replacing it with something vaguer.
                    None => Err(err),
                }
            }
            other => other,
        }
    }

    /// Exchanges the configured auth key for credentials, if one was configured.
    async fn login_with_auth_key(&self, cache: &mut Cache) -> Result<Option<Access>, AuthError> {
        let Some(auth_key) = &self.inner.auth_key else {
            return Ok(None);
        };

        tracing::debug!("exchanging the configured auth key for credentials");
        let credentials = login::with_auth_key(&self.inner.client, auth_key).await?;
        let token = Access::of(&credentials);

        self.inner.store.store(&credentials)?;
        cache.credentials = Some(credentials);
        cache.read_at = Some(Instant::now());

        Ok(Some(token))
    }

    /// A token from the stored credentials, refreshing them if they have aged out.
    async fn token_from_store(&self, cache: &mut Cache) -> Result<Access, AuthError> {
        let Some(credentials) = self.load(cache)? else {
            return Err(AuthError::NotLoggedIn);
        };

        if !credentials.is_expired(Utc::now()) {
            return Ok(Access::of(credentials));
        }

        // Expired, and nothing to renew it with.
        if credentials.refresh_token.is_empty() {
            tracing::debug!("stored credentials expired with no refresh token");
            return Err(AuthError::SessionExpired);
        }

        let current = credentials.clone();
        let refreshed = match self.refresh(&current).await {
            Ok(refreshed) => refreshed,
            Err(err) => {
                // The credentials were removed, so the cached copy must go too:
                // otherwise the rest of the cache window would keep reporting a
                // session that has already ended.
                if matches!(err, AuthError::SessionExpired) {
                    *cache = Cache::default();
                }
                return Err(err);
            }
        };
        let token = Access::of(&refreshed);

        self.inner.store.store(&refreshed)?;
        cache.credentials = Some(refreshed);
        cache.read_at = Some(Instant::now());

        Ok(token)
    }

    /// Reads the credential file, reusing the previous read while it is fresh.
    ///
    /// Returns a borrow of the cache so the caller can act on it while still
    /// holding the lock.
    fn load<'a>(&self, cache: &'a mut Cache) -> Result<Option<&'a Credentials>, CredentialsError> {
        if !cache.is_fresh(self.inner.cache_ttl) {
            // Synchronous IO: the file is a few hundred bytes, and reading it is
            // far cheaper than moving it to a blocking pool would be.
            cache.credentials = self.inner.store.load()?;
            cache.read_at = Some(Instant::now());
        }
        Ok(cache.credentials.as_ref())
    }

    /// Exchanges the refresh token for a fresh access token.
    ///
    /// A rejection of the refresh token itself ends the session: the stored
    /// credentials are removed, because leaving them would make every later
    /// command attempt the same doomed refresh. Any other failure leaves them
    /// alone — a platform outage must not log the user out.
    async fn refresh(&self, current: &Credentials) -> Result<Credentials, AuthError> {
        tracing::debug!("refreshing the Encore access token");

        let response: TokenResponse = self
            .inner
            .client
            .post_form(
                REFRESH_PATH,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", current.refresh_token.expose()),
                ],
            )
            .await
            .map_err(|err| self.classify_refresh_failure(err))?;

        Ok(response.merge_into(current.clone(), Utc::now()))
    }

    /// Decides whether a failed refresh ended the session or merely failed.
    fn classify_refresh_failure(&self, err: PlatformError) -> AuthError {
        let rejected = err.http_status() == Some(REFRESH_TOKEN_REJECTED)
            // `/oauth/token`'s refresh grant reports the same condition in the
            // OAuth spelling instead.
            || err.code() == Some("invalid_grant");

        if !rejected {
            return AuthError::Platform(err);
        }

        tracing::debug!("the platform rejected the refresh token; clearing credentials");
        if let Err(err) = self.inner.store.delete() {
            // Worth reporting, but the session is over either way.
            tracing::warn!(%err, "could not remove the rejected credentials");
        }
        AuthError::SessionExpired
    }
}

impl std::fmt::Debug for TokenSource {
    /// Deliberately says nothing about the credentials it holds.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSource")
            .field("path", &self.inner.store.path())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::credentials::format_expiry;
    use crate::test_server::{Fake, serve};

    /// What the platform sends back from a refresh: a relative `expires_in`, and
    /// `expiry` present but zero (Go emits struct fields even with `omitempty`).
    const REFRESH_REPLY: &str = concat!(
        r#"{"access_token":"new-access","token_type":"Bearer","#,
        r#""expiry":"0001-01-01T00:00:00Z","expires_in":3600}"#
    );

    /// A credential with the given expiry and refresh token.
    fn creds(expiry: Option<DateTime<Utc>>, refresh: &str) -> Credentials {
        let mut value = serde_json::json!({
            "access_token": "old-access",
            "token_type": "Bearer",
            "actor": "usr_1",
            "email": "dev@encore.dev",
            "wg": {}
        });
        if !refresh.is_empty() {
            value["refresh_token"] = refresh.into();
        }
        if let Some(expiry) = expiry {
            value["expiry"] = format_expiry(expiry).into();
        }
        serde_json::from_value(value).expect("valid credentials")
    }

    fn in_an_hour() -> DateTime<Utc> {
        Utc::now() + TimeDelta::hours(1)
    }

    fn an_hour_ago() -> DateTime<Utc> {
        Utc::now() - TimeDelta::hours(1)
    }

    struct Harness {
        _tmp: tempfile::TempDir,
        store: CredentialStore,
        fake: Fake,
        source: TokenSource,
    }

    async fn harness(replies: Vec<(u16, &str)>, initial: Option<Credentials>) -> Harness {
        harness_with(replies, initial, TokenSourceOptions::default()).await
    }

    async fn harness_with_ttl(
        replies: Vec<(u16, &str)>,
        initial: Option<Credentials>,
        cache_ttl: Duration,
    ) -> Harness {
        let options = TokenSourceOptions {
            cache_ttl,
            ..Default::default()
        };
        harness_with(replies, initial, options).await
    }

    async fn harness_with(
        replies: Vec<(u16, &str)>,
        initial: Option<Credentials>,
        options: TokenSourceOptions,
    ) -> Harness {
        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(tmp.path().join(".auth_token"));
        if let Some(credentials) = &initial {
            store.store(credentials).unwrap();
        }

        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        let source = TokenSource::with_options(store.clone(), client, options);

        Harness {
            _tmp: tmp,
            store,
            fake,
            source,
        }
    }

    #[tokio::test]
    async fn returns_the_stored_token_while_it_is_still_valid() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(in_an_hour()), "r1")),
        )
        .await;

        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "old-access");
        assert_eq!(h.fake.count(), 0, "must not contact the platform");
    }

    #[tokio::test]
    async fn refreshes_an_expired_token_and_persists_it() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "new-access");

        let stored = h.store.load().unwrap().unwrap();
        assert_eq!(stored.access_token.expose(), "new-access");
    }

    /// The trap the platform's own comment warns about: a refresh reports a
    /// *relative* lifetime, so the absolute expiry has to be recomputed. Storing
    /// the response as-is would leave the old, already-past expiry in place and
    /// send every later request through another refresh, forever.
    #[tokio::test]
    async fn resolves_a_relative_expires_in_to_an_absolute_expiry() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        h.source.access_token().await.unwrap();

        let stored = h.store.load().unwrap().unwrap();
        let expiry = stored.expiry.expect("an expiry was written");
        assert!(
            expiry > Utc::now(),
            "expiry must be in the future: {expiry}"
        );
        assert!(
            expiry < Utc::now() + TimeDelta::seconds(3601),
            "expiry must reflect the 3600s lifetime: {expiry}"
        );

        // And the proof it terminates: a second call reuses the new token.
        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "new-access");
        assert_eq!(h.fake.count(), 1, "must not refresh in a loop");
    }

    #[tokio::test]
    async fn drops_the_stale_relative_lifetime_from_the_file() {
        let mut initial = creds(Some(an_hour_ago()), "r1");
        initial
            .extra
            .insert("expires_in".into(), serde_json::json!(60));
        let h = harness(vec![(200, REFRESH_REPLY)], Some(initial)).await;

        h.source.access_token().await.unwrap();

        let stored = h.store.load().unwrap().unwrap();
        assert!(
            !stored.extra.contains_key("expires_in"),
            "the absolute expiry is the only source of truth"
        );
    }

    /// The refresh endpoint returns only token fields, so the principal has to be
    /// carried over. Replacing the credential wholesale would blank out
    /// `encore auth whoami` after the first refresh.
    #[tokio::test]
    async fn keeps_the_identity_across_a_refresh() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        h.source.access_token().await.unwrap();

        let stored = h.store.load().unwrap().unwrap();
        assert_eq!(stored.actor, "usr_1");
        assert_eq!(
            stored.identity(),
            Identity::User {
                email: "dev@encore.dev".into()
            }
        );
    }

    #[tokio::test]
    async fn keeps_the_refresh_token_when_the_platform_does_not_rotate_it() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        h.source.access_token().await.unwrap();

        let stored = h.store.load().unwrap().unwrap();
        assert_eq!(stored.refresh_token.expose(), "r1");
    }

    #[tokio::test]
    async fn adopts_a_rotated_refresh_token() {
        let reply = r#"{"access_token":"new-access","refresh_token":"r2","expires_in":3600}"#;
        let h = harness(vec![(200, reply)], Some(creds(Some(an_hour_ago()), "r1"))).await;

        h.source.access_token().await.unwrap();

        let stored = h.store.load().unwrap().unwrap();
        assert_eq!(stored.refresh_token.expose(), "r2");
    }

    #[tokio::test]
    async fn sends_the_refresh_grant_the_platform_expects() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        h.source.access_token().await.unwrap();

        let request = &h.fake.requests()[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/login/oauth:refresh-token");
        assert_eq!(
            request.form_field("grant_type").as_deref(),
            Some("refresh_token")
        );
        assert_eq!(request.form_field("refresh_token").as_deref(), Some("r1"));
    }

    /// HTTP 422 is `api.Validation`, which the refresh handler uses for an
    /// invalid refresh token. It means the session is over, not that the request
    /// failed.
    #[tokio::test]
    async fn a_rejected_refresh_token_ends_the_session() {
        let rejection =
            r#"{"ok":false,"error":{"code":"validation","detail":{"field":"refresh_token"}}}"#;
        let h = harness(
            vec![(422, rejection)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::SessionExpired), "{err:?}");
        assert!(err.is_logged_out());
        assert!(err.hint().unwrap().contains("encore auth login"));

        // The dead credentials are cleared rather than left to fail forever.
        assert_eq!(h.store.load().unwrap(), None);
    }

    #[tokio::test]
    async fn an_ended_session_is_not_still_reported_from_cache() {
        let rejection = r#"{"ok":false,"error":{"code":"validation"}}"#;
        let h = harness(
            vec![(422, rejection)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let _ = h.source.access_token().await.unwrap_err();
        assert_eq!(h.source.identity().await.unwrap(), None);
    }

    /// The other endpoint reports the same condition in the OAuth spelling.
    #[tokio::test]
    async fn the_oauth_spelling_of_a_rejected_grant_also_ends_the_session() {
        let rejection = r#"{"error":"invalid_grant","error_description":"invalid refresh token"}"#;
        let h = harness(
            vec![(400, rejection)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::SessionExpired), "{err:?}");
        assert_eq!(h.store.load().unwrap(), None);
    }

    /// A platform outage must never log the user out — only a refusal of the
    /// refresh token itself may.
    #[tokio::test]
    async fn a_platform_failure_leaves_the_credentials_alone() {
        let h = harness(
            vec![(500, r#"{"ok":false,"error":{"code":"internal"}}"#)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::Platform(_)), "{err:?}");
        assert!(!err.is_logged_out());
        assert!(
            h.store.load().unwrap().is_some(),
            "credentials must survive"
        );
    }

    #[tokio::test]
    async fn expired_credentials_with_nothing_to_renew_them_end_the_session() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "")),
        )
        .await;

        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::SessionExpired), "{err:?}");
        assert_eq!(h.fake.count(), 0, "nothing to send");
    }

    #[tokio::test]
    async fn reports_not_logged_in_when_there_is_no_credential_file() {
        let h = harness(vec![(200, REFRESH_REPLY)], None).await;

        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::NotLoggedIn), "{err:?}");
        assert!(err.is_logged_out());
        assert_eq!(h.source.identity().await.unwrap(), None);
    }

    /// `whoami` must work offline and must never spend a refresh.
    #[tokio::test]
    async fn identity_is_answered_from_the_file_alone() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let identity = h.source.identity().await.unwrap().unwrap();
        assert_eq!(
            identity,
            Identity::User {
                email: "dev@encore.dev".into()
            }
        );
        assert_eq!(h.fake.count(), 0, "identity needs no network");
    }

    #[tokio::test]
    async fn credentials_without_an_expiry_are_used_as_they_are() {
        let h = harness(vec![(200, REFRESH_REPLY)], Some(creds(None, "r1"))).await;

        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "old-access");
        assert_eq!(h.fake.count(), 0);
    }

    /// The property that lets `encore auth logout` be believed by an already
    /// running daemon.
    #[tokio::test]
    async fn notices_a_logout_once_the_cache_window_lapses() {
        let h = harness_with_ttl(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(in_an_hour()), "r1")),
            Duration::ZERO,
        )
        .await;
        let source = &h.source;

        assert!(source.identity().await.unwrap().is_some());
        h.store.delete().unwrap();
        assert_eq!(
            source.identity().await.unwrap(),
            None,
            "a logout elsewhere must be seen"
        );
    }

    #[tokio::test]
    async fn reuses_a_read_within_the_cache_window() {
        let h = harness_with_ttl(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(in_an_hour()), "r1")),
            Duration::from_secs(60),
        )
        .await;
        let source = &h.source;

        assert_eq!(source.access_token().await.unwrap().expose(), "old-access");

        // Change the file behind its back; the cached read should still win.
        let mut replacement = creds(Some(in_an_hour()), "r1");
        replacement.access_token = Secret::new("changed");
        h.store.store(&replacement).unwrap();

        assert_eq!(source.access_token().await.unwrap().expose(), "old-access");
    }

    #[tokio::test]
    async fn invalidate_forces_a_fresh_read() {
        let h = harness_with_ttl(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(in_an_hour()), "r1")),
            Duration::from_secs(60),
        )
        .await;
        let source = &h.source;

        assert_eq!(source.access_token().await.unwrap().expose(), "old-access");

        let mut replacement = creds(Some(in_an_hour()), "r1");
        replacement.access_token = Secret::new("changed");
        h.store.store(&replacement).unwrap();
        source.invalidate().await;

        assert_eq!(source.access_token().await.unwrap().expose(), "changed");
    }

    /// A refresh token may be single-use, so two commands racing must not each
    /// spend one.
    #[tokio::test]
    async fn concurrent_callers_refresh_only_once() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(an_hour_ago()), "r1")),
        )
        .await;

        let (first, second) = tokio::join!(h.source.access_token(), h.source.access_token());

        assert_eq!(first.unwrap().expose(), "new-access");
        assert_eq!(second.unwrap().expose(), "new-access");
        assert_eq!(h.fake.count(), 1, "the refresh must happen once");
    }

    #[tokio::test]
    async fn debug_reveals_nothing_about_the_credentials() {
        let h = harness(
            vec![(200, REFRESH_REPLY)],
            Some(creds(Some(in_an_hour()), "r1")),
        )
        .await;
        let rendered = format!("{:?}", h.source);
        assert!(!rendered.contains("old-access"), "{rendered}");
        assert!(!rendered.contains("r1"), "{rendered}");
    }

    /// The reply to an auth-key exchange, for the CI fallback path.
    const AUTH_KEY_LOGIN: &str = concat!(
        r#"{"ok":true,"data":{"actor":"app_2","app_slug":"ci-app","token":{"#,
        r#""access_token":"ci-token","token_type":"Bearer","expiry":"2030-01-01T00:00:00Z"}}}"#
    );

    fn with_key(key: &str) -> TokenSourceOptions {
        TokenSourceOptions {
            auth_key: Some(Secret::new(key)),
            ..Default::default()
        }
    }

    /// The CI path: no credential file, a key in the environment.
    #[tokio::test]
    async fn falls_back_to_the_configured_auth_key() {
        let h = harness_with(vec![(200, AUTH_KEY_LOGIN)], None, with_key("ek_1")).await;

        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "ci-token");

        // The exchange is persisted, so later commands in the same job reuse it
        // instead of exchanging the key again.
        let stored = h.store.load().unwrap().unwrap();
        assert_eq!(
            stored.identity(),
            Identity::App {
                slug: "ci-app".into()
            }
        );
    }

    #[tokio::test]
    async fn the_exchanged_credentials_are_reused_rather_than_re_exchanged() {
        let h = harness_with(vec![(200, AUTH_KEY_LOGIN)], None, with_key("ek_1")).await;

        h.source.access_token().await.unwrap();
        h.source.access_token().await.unwrap();

        assert_eq!(h.fake.count(), 1, "the key is exchanged once");
    }

    /// Stored credentials win: a key in the environment is a fallback, not an
    /// override, matching the Go CLI's "log in with the env key if needed".
    #[tokio::test]
    async fn stored_credentials_take_precedence_over_the_auth_key() {
        let h = harness_with(
            vec![(200, AUTH_KEY_LOGIN)],
            Some(creds(Some(in_an_hour()), "r1")),
            with_key("ek_1"),
        )
        .await;

        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "old-access");
        assert_eq!(h.fake.count(), 0, "the key is not needed");
    }

    /// An ended session in CI should recover by re-exchanging the key rather
    /// than failing the job.
    #[tokio::test]
    async fn an_expired_session_recovers_through_the_auth_key() {
        let h = harness_with(
            vec![
                (422, r#"{"ok":false,"error":{"code":"validation"}}"#),
                (200, AUTH_KEY_LOGIN),
            ],
            Some(creds(Some(an_hour_ago()), "r1")),
            with_key("ek_1"),
        )
        .await;

        let token = h.source.access_token().await.unwrap();
        assert_eq!(token.expose(), "ci-token");
        assert_eq!(h.fake.count(), 2, "a failed refresh then an exchange");
    }

    #[tokio::test]
    async fn a_rejected_auth_key_is_reported_as_the_platform_said() {
        let rejection = r#"{"ok":false,"error":{"code":"invalid_auth_key"}}"#;
        let h = harness_with(vec![(401, rejection)], None, with_key("nope")).await;

        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::Platform(_)), "{err:?}");
        assert!(err.hint().unwrap().contains("Dashboard"));
    }

    /// Without a key, the reason there were no credentials must survive rather
    /// than being replaced by something vaguer.
    #[tokio::test]
    async fn without_an_auth_key_the_original_reason_is_kept() {
        let h = harness(vec![(200, AUTH_KEY_LOGIN)], None).await;
        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::NotLoggedIn), "{err:?}");

        let h = harness(
            vec![(200, AUTH_KEY_LOGIN)],
            Some(creds(Some(an_hour_ago()), "")),
        )
        .await;
        let err = h.source.access_token().await.unwrap_err();
        assert!(matches!(err, AuthError::SessionExpired), "{err:?}");
    }

    /// `identity` reads the file; it does not log anybody in.
    #[tokio::test]
    async fn the_auth_key_does_not_make_whoami_log_in() {
        let h = harness_with(vec![(200, AUTH_KEY_LOGIN)], None, with_key("ek_1")).await;

        assert_eq!(h.source.identity().await.unwrap(), None);
        assert_eq!(h.fake.count(), 0);
    }

    #[test]
    fn a_relative_lifetime_wins_over_an_absolute_expiry() {
        let response: TokenResponse = serde_json::from_str(REFRESH_REPLY).unwrap();
        // `expiry` decoded as the Go zero value, i.e. absent.
        assert_eq!(response.expiry, None);

        let now = Utc::now();
        let resolved = response.expires_at(now).unwrap();
        assert_eq!((resolved - now).num_seconds(), 3600);
    }

    #[test]
    fn an_absolute_expiry_is_used_when_there_is_no_relative_one() {
        let body = r#"{"access_token":"a","expiry":"2030-01-01T00:00:00Z"}"#;
        let response: TokenResponse = serde_json::from_str(body).unwrap();
        assert_eq!(
            response
                .expires_at(Utc::now())
                .map(format_expiry)
                .as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
    }

    #[test]
    fn a_token_with_neither_never_expires() {
        let response: TokenResponse = serde_json::from_str(r#"{"access_token":"a"}"#).unwrap();
        assert_eq!(response.expires_at(Utc::now()), None);
    }
}
