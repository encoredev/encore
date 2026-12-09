//! The secret values a local run uses, fetched from Encore Cloud.
//!
//! Distinct from [`crate::secrets`], which is about *where* a value applies and
//! never reads one back. This module reads the values themselves, for one
//! purpose: an app running locally needs what its `secret` declarations resolve
//! to, and the developer's user secrets, in `secrets.user.toml`, only override
//! what the team already shares.
//!
//! # Every call costs cryptography
//!
//! The platform decrypts each value it returns — one KMS operation per secret,
//! against a key shared by every app on the platform. That is why this is a
//! *conditional* request: the daemon polls it while an app runs, and a poll that
//! finds nothing new must cost nothing. Keep the validator from one reply and
//! present it with the next, and an unchanged app costs one indexed query
//! instead of N decrypts.
//!
//! The endpoint resolves the platform's `local` pseudo-environment — the values
//! `encore secret set --type local` writes. The `kind=development` in the query
//! is vestigial: the current implementation ignores it for resolution and reads
//! `type:local` regardless, but it must still parse, so it is sent.

use std::collections::BTreeMap;

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::client::Conditional;
use crate::error::PlatformError;
use crate::secret::Secret;

/// Secret values by key.
///
/// A plain map because that is what the platform sends. A key is an app-wide
/// secret's name, or `<service>.<name>` for a service's own
/// ([`crate::secrets::split_key`]); a consumer puts each where its scope says.
pub type Values = BTreeMap<String, String>;

/// The prefix on keys that are not secrets at all.
///
/// The same endpoint carries infrastructure overrides — `sqldb::<database>`,
/// whose value is a JSON connection string for an external database. One the
/// app's team sets for the Local environment points every member's local runs
/// at that database, so they are passed through rather than dropped; a
/// consumer that only wants secrets should skip them with [`is_infra_key`].
pub const INFRA_PREFIX: &str = "sqldb::";

/// Whether a key is an infrastructure override rather than a secret.
pub fn is_infra_key(key: &str) -> bool {
    key.starts_with(INFRA_PREFIX)
}

/// A fetch's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    /// The validator matched, so the caller's values are current.
    Unchanged,
    /// New values, and the validator to present next time.
    Values {
        values: Values,
        /// Absent when the platform implements no validator, in which case
        /// every fetch is a full one.
        etag: Option<String>,
    },
}

/// Fetches the values for a local run of `app`.
///
/// `known` is the validator from the previous fetch, or `None` to fetch
/// unconditionally.
pub async fn fetch(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    known: Option<&str>,
    reason: Reason,
) -> Result<Fetched, PlatformError> {
    let path = format!(
        "/apps/{}/secrets:values?kind=development{}",
        check_app_id(app)?,
        reason.query()
    );

    match client
        .get_if_changed::<Values>(&path, Some(token), known)
        .await?
    {
        Conditional::Unchanged => Ok(Fetched::Unchanged),
        Conditional::Fresh { value, etag } => Ok(Fetched::Values {
            values: value,
            etag,
        }),
    }
}

/// Why the values are being fetched.
///
/// The platform records an analytics event for a fetch that is *not* a poll,
/// treating it as "an app was started locally". Getting this wrong would either
/// lose that signal or report an app start every five minutes, so the caller
/// says which it is rather than a default deciding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// A command is starting and needs values now.
    Starting,
    /// A periodic check on behalf of an already-running app.
    Polling,
}

impl Reason {
    fn query(self) -> &'static str {
        match self {
            Reason::Starting => "",
            Reason::Polling => "&poll=true",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::{Fake, serve};

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, Fake) {
        let (base, fake) = serve(replies).await;
        (
            PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap(),
            fake,
        )
    }

    fn token() -> Secret {
        Secret::new("test-token")
    }

    #[tokio::test]
    async fn reads_the_values_and_keeps_the_validator() {
        let (client, fake) = client(vec![(
            200,
            r#"{"ok":true,"data":{"SigningKey":"hunter2","APIKey":"k"}}"#,
        )])
        .await;

        let fetched = fetch(&client, &token(), "shop-a4b2", None, Reason::Starting)
            .await
            .unwrap();

        match fetched {
            Fetched::Values { values, etag } => {
                assert_eq!(values["SigningKey"], "hunter2");
                assert_eq!(values["APIKey"], "k");
                // The fake server sets no ETag, which is the older-platform
                // case: a full fetch every time, and nothing breaks.
                assert_eq!(etag, None);
            }
            other => panic!("expected values, got {other:?}"),
        }

        let seen = fake.requests();
        assert_eq!(seen[0].method, "GET");
        assert_eq!(seen[0].path, "/apps/shop-a4b2/secrets:values");
        assert!(
            seen[0].query.contains("kind=development"),
            "{}",
            seen[0].query
        );
    }

    /// The saving only happens if the validator survives a round trip: read
    /// from the reply, then presented on the next request. A client that failed
    /// to read it would silently pay a full decrypt on every poll, forever,
    /// with nothing failing — so this asserts both halves.
    #[tokio::test]
    async fn carries_the_validator_from_one_fetch_into_the_next() {
        const TAG: &str = r#"W/"9f86d081884c7d65""#;
        let (client, fake) = client(vec![
            (200, r#"{"ok":true,"data":{"SigningKey":"hunter2"}}"#),
            (304, ""),
        ])
        .await;
        fake.sends_etag(TAG);

        let first = fetch(&client, &token(), "shop-a4b2", None, Reason::Starting)
            .await
            .unwrap();
        let carried = match first {
            Fetched::Values { etag, .. } => etag.expect("the reply's validator"),
            other => panic!("expected values, got {other:?}"),
        };
        assert_eq!(carried, TAG, "kept exactly as sent, since it is opaque");

        let second = fetch(
            &client,
            &token(),
            "shop-a4b2",
            Some(&carried),
            Reason::Polling,
        )
        .await
        .unwrap();
        assert_eq!(second, Fetched::Unchanged);

        let seen = fake.requests();
        assert_eq!(
            seen[1]
                .headers
                .get("if-none-match")
                .and_then(|value| value.to_str().ok()),
            Some(TAG)
        );
    }

    /// The platform derives the validator from a digest of its secret versions,
    /// but nothing here may depend on that: it is opaque, so whatever arrives is
    /// sent back byte for byte.
    #[tokio::test]
    async fn treats_the_validator_as_opaque() {
        for tag in [
            r#"W/"9f86d081884c7d65""#,
            r#""strong-form""#,
            r#"W/"1730000000123456""#,
        ] {
            let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{}}"#)]).await;
            fake.sends_etag(tag);

            let fetched = fetch(&client, &token(), "shop-a4b2", None, Reason::Starting)
                .await
                .unwrap();
            match fetched {
                Fetched::Values { etag, .. } => assert_eq!(etag.as_deref(), Some(tag)),
                other => panic!("expected values, got {other:?}"),
            }
        }
    }

    /// The whole point of the module: an unchanged app must not pay for a
    /// decrypt per secret.
    #[tokio::test]
    async fn a_matching_validator_yields_unchanged() {
        let (client, fake) = client(vec![(304, "")]).await;

        let fetched = fetch(
            &client,
            &token(),
            "shop-a4b2",
            Some(r#"W/"123""#),
            Reason::Polling,
        )
        .await
        .unwrap();

        assert_eq!(fetched, Fetched::Unchanged);
        let seen = fake.requests();
        assert_eq!(
            seen[0]
                .headers
                .get("if-none-match")
                .and_then(|value| value.to_str().ok()),
            Some(r#"W/"123""#)
        );
    }

    /// Nothing to compare against means an unconditional fetch, so the header
    /// must be absent rather than empty.
    #[tokio::test]
    async fn a_first_fetch_sends_no_validator() {
        let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{}}"#)]).await;

        fetch(&client, &token(), "shop-a4b2", None, Reason::Starting)
            .await
            .unwrap();

        assert!(!fake.requests()[0].headers.contains_key("if-none-match"));
    }

    /// The platform treats a non-poll fetch as "an app started locally". A poll
    /// reporting that every five minutes would corrupt the signal.
    #[tokio::test]
    async fn a_poll_says_it_is_a_poll() {
        let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{}}"#)]).await;

        fetch(&client, &token(), "shop-a4b2", None, Reason::Polling)
            .await
            .unwrap();

        assert!(fake.requests()[0].query.contains("poll=true"));
    }

    #[tokio::test]
    async fn a_starting_fetch_does_not() {
        let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{}}"#)]).await;

        fetch(&client, &token(), "shop-a4b2", None, Reason::Starting)
            .await
            .unwrap();

        assert!(!fake.requests()[0].query.contains("poll"));
    }

    #[tokio::test]
    async fn a_refusal_is_reported() {
        let (client, _) = client(vec![(
            403,
            r#"{"ok":false,"error":{"code":"permission_denied"}}"#,
        )])
        .await;

        let err = fetch(&client, &token(), "shop-a4b2", None, Reason::Starting)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("permission_denied"));
    }

    /// An "id" with a slash in it is not an id, and must not be pasted into a
    /// request path.
    #[tokio::test]
    async fn refuses_an_app_id_that_is_not_one() {
        let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{}}"#)]).await;

        let err = fetch(&client, &token(), "../../admin", None, Reason::Starting)
            .await
            .unwrap_err();
        assert!(matches!(err, PlatformError::InvalidAppId { .. }));
        assert_eq!(fake.count(), 0, "nothing should have been sent");
    }

    /// Infrastructure overrides ride along on the same endpoint. They are kept,
    /// because external-database support will need them — and recognisable, so a
    /// consumer wanting only secrets can skip them.
    #[test]
    fn tells_infrastructure_overrides_from_secrets() {
        assert!(is_infra_key("sqldb::mydb"));
        assert!(!is_infra_key("SigningKey"));
        assert!(!is_infra_key("sqldb"));
    }
}
