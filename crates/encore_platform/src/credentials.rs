//! The stored Encore Cloud credentials.
//!
//! Credentials live in a single JSON file named `.auth_token`, inside the
//! user-level config directory (see [`encore_lib::paths::config_dir`]).
//!
//! The file format is the one the legacy Go CLI writes, and the file is
//! deliberately *shared* with it: logging in with either binary logs in to
//! both, and there is no migration step for anyone mid-transition. The daemon's
//! management database is shared for the same reason. Two consequences of that
//! choice show up in this module — unrecognized fields are preserved verbatim
//! (see [`Credentials::extra`]), and Go's zero timestamp is understood as
//! "unset" (see the `go_timestamp` adapter).
//!
//! Being logged out is a state, not a failure: [`CredentialStore::load`]
//! returns `Ok(None)` for a missing file and reserves `Err` for a file that
//! exists but cannot be used.

use std::fmt;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::secret::Secret;

/// The credential file's name within the config directory.
const FILE_NAME: &str = ".auth_token";

/// How long before its stated expiry an access token is already treated as
/// stale, so a request is not sent with a token that expires in flight.
/// Matches the 10 seconds Go's `oauth2` package uses.
const EXPIRY_LEEWAY_SECS: i64 = 10;

/// Something that went wrong reaching the credential file itself.
///
/// Note what is absent: there is no "not logged in" variant. That is an
/// ordinary state and is reported as `Ok(None)`, so callers branch on a value
/// rather than matching on an error — the Go CLI signalled it by letting
/// `os.ErrNotExist` escape a config-loading function, which every caller then
/// had to know to test for.
#[derive(Debug, thiserror::Error)]
pub enum CredentialsError {
    #[error(transparent)]
    ConfigDir(#[from] encore_lib::paths::NoConfigDir),

    #[error("could not read the credential file at {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "the credential file at {} is not valid JSON; run `encore auth login` to replace it",
        path.display()
    )]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("could not write the credential file at {}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("could not remove the credential file at {}", path.display())]
    Delete {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Who a set of credentials authenticates as.
///
/// The platform issues tokens to two kinds of principal, and the distinction is
/// carried in the credential file only implicitly — an app-scoped token has an
/// `app_slug`, a user's does not. Naming the two cases makes callers handle
/// both; see [`Credentials::identity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    /// A person, authenticated interactively or with a user auth key.
    User { email: String },
    /// An application, authenticated with an app-scoped auth key.
    App { slug: String },
}

impl fmt::Display for Identity {
    /// Renders the identity as the CLI names it: an email for a user, and
    /// `app <slug>` for an app.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Identity::User { email } => f.write_str(email),
            Identity::App { slug } => write!(f, "app {slug}"),
        }
    }
}

/// A stored credential, together with the identity it belongs to.
///
/// Fields mirror the JSON the Go CLI writes: an embedded OAuth token plus the
/// principal it was issued to. The token values are wrapped in [`Secret`] so a
/// `Debug` of this struct cannot leak them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    /// The bearer token presented to the platform.
    pub access_token: Secret,

    /// The token's scheme, in practice always `Bearer`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token_type: String,

    /// Exchanged for a fresh access token once the current one expires.
    #[serde(default, skip_serializing_if = "Secret::is_empty")]
    pub refresh_token: Secret,

    /// When `access_token` stops being accepted, or `None` when the platform
    /// did not say. An absent field and Go's zero timestamp both mean `None`.
    #[serde(
        default,
        with = "go_timestamp",
        skip_serializing_if = "Option::is_none"
    )]
    pub expiry: Option<DateTime<Utc>>,

    /// The platform's id for the principal, user or app alike. Empty in files
    /// written by tooling old enough to predate the field.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor: String,

    /// The user's email; empty when authenticated as an app.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub email: String,

    /// The app's slug; empty when authenticated as a user.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app_slug: String,

    /// Every field this version of the tooling does not recognize, kept so that
    /// writing the file back never discards what another version put there.
    ///
    /// The Go CLI writes a `wg` object of WireGuard keys that nothing currently
    /// reads, and an `expires_in` alongside `expiry`; both survive a round trip
    /// through here without this crate having to model them.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Credentials {
    /// Who these credentials authenticate as.
    pub fn identity(&self) -> Identity {
        if self.app_slug.is_empty() {
            Identity::User {
                email: self.email.clone(),
            }
        } else {
            Identity::App {
                slug: self.app_slug.clone(),
            }
        }
    }

    /// Whether the access token should be refreshed before being used at
    /// `now`, allowing `EXPIRY_LEEWAY_SECS` so a token does not expire between
    /// the check and the request reaching the platform.
    ///
    /// Credentials with no stated expiry never go stale on their own; the
    /// platform rejecting the token is the only signal that they have.
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        match self.expiry {
            None => false,
            Some(expiry) => expiry.signed_duration_since(now).num_seconds() <= EXPIRY_LEEWAY_SECS,
        }
    }
}

/// The credential file's location, and safe access to its contents.
///
/// Holding the path in a value (rather than resolving it inside each function,
/// as the Go CLI's package-level helpers did) is what makes this testable
/// without touching the developer's real credentials, and is why nothing here
/// needs global mutable state.
#[derive(Debug, Clone)]
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    /// The store for the current user, honoring `$ENCORE_CONFIG_DIR`.
    pub fn from_env() -> Result<Self, CredentialsError> {
        let dir = encore_lib::paths::config_dir()?;
        Ok(Self::at(dir.join(FILE_NAME)))
    }

    /// A store backed by an explicit file path.
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file this store reads and writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored credentials, or `None` when nobody is logged in.
    ///
    /// A missing file yields `None`. An unreadable file, or one holding
    /// something that is not valid JSON, is an error: it means a real problem
    /// worth reporting rather than silently treating the user as logged out.
    pub fn load(&self) -> Result<Option<Credentials>, CredentialsError> {
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(CredentialsError::Read {
                    path: self.path.clone(),
                    source,
                });
            }
        };

        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|source| CredentialsError::Parse {
                path: self.path.clone(),
                source,
            })
    }

    /// Replaces the stored credentials.
    ///
    /// The replacement is atomic and the file is never readable by anyone but
    /// its owner: the content is written to a temporary file in the same
    /// directory, created `0600` so the token is not briefly world-readable,
    /// and then renamed over the target. A concurrent reader therefore sees
    /// either the old credentials or the new ones, never a half-written file.
    pub fn store(&self, credentials: &Credentials) -> Result<(), CredentialsError> {
        let wrap = |source: std::io::Error| CredentialsError::Write {
            path: self.path.clone(),
            source,
        };

        let dir = self.path.parent().ok_or_else(|| {
            wrap(std::io::Error::new(
                ErrorKind::InvalidInput,
                "credential path has no parent directory",
            ))
        })?;
        std::fs::create_dir_all(dir).map_err(wrap)?;

        let json = serde_json::to_vec(credentials)
            .map_err(|err| wrap(std::io::Error::new(ErrorKind::InvalidData, err)))?;

        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(wrap)?;
        // tempfile already creates with 0600; set it explicitly so the
        // guarantee is stated here rather than inherited.
        //
        // The equivalent on Windows is an ACL granting only the owning user,
        // which `tempfile` does not set. Restricting it there needs its own
        // `#[cfg(windows)]` arm and is part of the wider Windows work; until
        // then a credential file on Windows inherits its directory's ACL.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tmp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(wrap)?;
        }
        tmp.write_all(&json).map_err(wrap)?;
        tmp.as_file().sync_all().map_err(wrap)?;
        tmp.persist(&self.path).map_err(|err| wrap(err.error))?;
        Ok(())
    }

    /// Removes the stored credentials, reporting whether there were any.
    ///
    /// Logging out when already logged out is not an error, but the caller can
    /// tell the difference and say so.
    pub fn delete(&self) -> Result<bool, CredentialsError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(source) => Err(CredentialsError::Delete {
                path: self.path.clone(),
                source,
            }),
        }
    }
}

/// Serde support for the credential file's `expiry`.
///
/// Go's `encoding/json` writes `time.Time` as an RFC 3339 string, and
/// `omitempty` has no effect on struct types — so the Go CLI always emits the
/// field, and when the value is unset it emits Go's zero timestamp,
/// `0001-01-01T00:00:00Z`, rather than `null`. Both spellings mean "the
/// platform did not say when this expires", which is `None` here.
///
/// Writing goes the other way: the field is skipped entirely when there is no
/// timestamp, and Go reads an absent `expiry` back as that same zero value. So
/// a file written here stays meaningful to the Go CLI.
pub(crate) mod go_timestamp {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    /// Go's `time.Time` zero value, as `encoding/json` renders it.
    const GO_ZERO: &str = "0001-01-01T00:00:00Z";

    pub(crate) fn serialize<S>(
        value: &Option<DateTime<Utc>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(timestamp) => {
                serializer.serialize_str(&timestamp.to_rfc3339_opts(SecondsFormat::AutoSi, true))
            }
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Some(raw) = Option::<String>::deserialize(deserializer)? else {
            return Ok(None);
        };
        if raw.is_empty() || raw == GO_ZERO {
            return Ok(None);
        }
        DateTime::parse_from_rfc3339(&raw)
            .map(|timestamp| Some(timestamp.with_timezone(&Utc)))
            .map_err(serde::de::Error::custom)
    }
}

/// Formats a timestamp the way the credential file spells it. Exposed for the
/// login flows, which receive an expiry from the platform.
pub fn format_expiry(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A credential file as the Go CLI writes it for a logged-in user: note the
    /// always-present `expiry`, and the `wg` object this crate does not model.
    ///
    /// Captured from `json.Marshal` on Go's `conf.Config`, not written by hand.
    const GO_USER_FILE: &str = concat!(
        r#"{"access_token":"tok-abc","token_type":"Bearer","#,
        r#""refresh_token":"refresh-xyz","expiry":"2026-08-19T14:22:31.123456789Z","#,
        r#""actor":"usr_2abc","email":"fredrik@encore.dev","wg":{}}"#
    );

    /// An app-scoped credential with no expiry, which Go spells as its zero
    /// timestamp, and with WireGuard keys populated.
    const GO_APP_FILE: &str = concat!(
        r#"{"access_token":"tok-app","expiry":"0001-01-01T00:00:00Z","#,
        r#""actor":"app_1","app_slug":"my-app","wg":{"pub":"PUB","priv":"PRIV"}}"#
    );

    fn parse(json: &str) -> Credentials {
        serde_json::from_str(json).expect("fixture parses")
    }

    /// A fixed instant, so expiry tests name the moment they mean instead of
    /// depending on the wall clock.
    fn at(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    #[test]
    fn reads_a_go_written_user_credential() {
        let creds = parse(GO_USER_FILE);
        assert_eq!(creds.access_token.expose(), "tok-abc");
        assert_eq!(creds.refresh_token.expose(), "refresh-xyz");
        assert_eq!(creds.token_type, "Bearer");
        assert_eq!(creds.actor, "usr_2abc");
        assert_eq!(
            creds.identity(),
            Identity::User {
                email: "fredrik@encore.dev".into()
            }
        );
        assert_eq!(
            creds.expiry.map(format_expiry).as_deref(),
            Some("2026-08-19T14:22:31.123456789Z")
        );
    }

    #[test]
    fn treats_the_go_zero_timestamp_as_no_expiry() {
        assert_eq!(parse(GO_APP_FILE).expiry, None);
    }

    #[test]
    fn treats_an_absent_expiry_as_no_expiry() {
        assert_eq!(parse(r#"{"access_token":"t"}"#).expiry, None);
    }

    #[test]
    fn identifies_an_app_scoped_credential() {
        let creds = parse(GO_APP_FILE);
        assert_eq!(
            creds.identity(),
            Identity::App {
                slug: "my-app".into()
            }
        );
    }

    /// The strongest statement of Go compatibility available: for the same
    /// credential, this crate's output is byte-for-byte what the Go CLI's
    /// `json.Marshal(*conf.Config)` produces — same fields, same order, same
    /// timestamp rendering. Verified by feeding this exact string to the Go
    /// `conf.Config` decoder and comparing against its own encoder output.
    ///
    /// It is stricter than sharing the file strictly requires (either side only
    /// has to *parse* the other's output), and that is the point: a drift in
    /// field order or timestamp precision shows up here as a failing test
    /// rather than as a subtly different file in a user's config directory.
    #[test]
    fn writes_byte_identical_json_to_the_go_cli() {
        let creds = parse(GO_USER_FILE);
        assert_eq!(serde_json::to_string(&creds).unwrap(), GO_USER_FILE);
    }

    #[test]
    fn preserves_fields_it_does_not_model() {
        let creds = parse(GO_APP_FILE);
        let round_tripped = parse(&serde_json::to_string(&creds).unwrap());
        assert_eq!(round_tripped, creds);

        let wg = round_tripped.extra.get("wg").expect("wg survives");
        assert_eq!(wg["pub"], "PUB");
        assert_eq!(wg["priv"], "PRIV");
    }

    #[test]
    fn preserves_expires_in_alongside_expiry() {
        let creds = parse(r#"{"access_token":"t","expires_in":3600}"#);
        let json = serde_json::to_string(&creds).unwrap();
        assert!(json.contains(r#""expires_in":3600"#), "got {json}");
    }

    #[test]
    fn omits_empty_optional_fields_when_writing() {
        let creds = parse(r#"{"access_token":"t"}"#);
        let json = serde_json::to_string(&creds).unwrap();
        assert_eq!(json, r#"{"access_token":"t"}"#);
    }

    #[test]
    fn debug_output_does_not_contain_the_tokens() {
        let rendered = format!("{:?}", parse(GO_USER_FILE));
        assert!(!rendered.contains("tok-abc"), "got {rendered}");
        assert!(!rendered.contains("refresh-xyz"), "got {rendered}");
    }

    #[test]
    fn expiry_uses_a_leeway_so_tokens_do_not_lapse_in_flight() {
        let creds = parse(GO_USER_FILE);
        let expiry = creds.expiry.unwrap();

        assert!(!creds.is_expired(expiry - chrono::TimeDelta::seconds(60)));
        // Inside the leeway window: still nominally valid, already refreshable.
        assert!(creds.is_expired(expiry - chrono::TimeDelta::seconds(5)));
        assert!(creds.is_expired(expiry));
        assert!(creds.is_expired(expiry + chrono::TimeDelta::seconds(60)));
    }

    #[test]
    fn credentials_without_an_expiry_never_go_stale() {
        let creds = parse(GO_APP_FILE);
        // Any instant, however far out: with no stated expiry there is nothing
        // to compare against, so only the platform can invalidate the token.
        assert!(!creds.is_expired(at("2999-01-01T00:00:00Z")));
    }

    #[test]
    fn load_reports_a_missing_file_as_logged_out() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(tmp.path().join(".auth_token"));
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn load_reports_a_corrupt_file_as_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".auth_token");
        std::fs::write(&path, "not json").unwrap();

        let err = CredentialStore::at(&path).load().unwrap_err();
        assert!(matches!(err, CredentialsError::Parse { .. }));
        // The message has to tell the user how to recover.
        assert!(err.to_string().contains("encore auth login"));
    }

    #[test]
    fn store_then_load_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        // A nested directory that does not exist yet, as on a fresh machine.
        let store = CredentialStore::at(tmp.path().join("encore").join(".auth_token"));

        let creds = parse(GO_USER_FILE);
        store.store(&creds).unwrap();
        assert_eq!(store.load().unwrap().as_ref(), Some(&creds));
    }

    #[test]
    fn store_overwrites_existing_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(tmp.path().join(".auth_token"));

        store.store(&parse(GO_USER_FILE)).unwrap();
        store.store(&parse(GO_APP_FILE)).unwrap();

        let loaded = store.load().unwrap().unwrap();
        assert_eq!(
            loaded.identity(),
            Identity::App {
                slug: "my-app".into()
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn stored_credentials_are_only_readable_by_their_owner() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(tmp.path().join(".auth_token"));
        store.store(&parse(GO_USER_FILE)).unwrap();

        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "got {:o}", mode & 0o777);
    }

    #[test]
    fn delete_reports_whether_there_was_anything_to_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(tmp.path().join(".auth_token"));

        assert!(!store.delete().unwrap(), "nothing stored yet");
        store.store(&parse(GO_USER_FILE)).unwrap();
        assert!(store.delete().unwrap(), "credentials were removed");
        assert!(!store.delete().unwrap(), "already removed");
        assert_eq!(store.load().unwrap(), None);
    }

    #[test]
    fn identity_renders_the_way_the_cli_reports_it() {
        assert_eq!(
            Identity::User {
                email: "a@b.com".into()
            }
            .to_string(),
            "a@b.com"
        );
        assert_eq!(
            Identity::App {
                slug: "my-app".into()
            }
            .to_string(),
            "app my-app"
        );
    }
}
