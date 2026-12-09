//! The databases an app's team points elsewhere for local development, on
//! Encore Cloud.
//!
//! Encore Cloud's External Databases settings keep a connection string for a
//! database by environment type. One kept for Local reaches every member of the
//! app: the values the daemon fetches carry it under `sqldb::<database>`. A run
//! follows it as it would a `[resources.postgres]` remap of the database, which
//! wins where both say where the database is: it is this machine's own.
//!
//! A run's service reads them as its process starts, as it reads its secret
//! values, and the run calls it stale when they change (see
//! [`SecretsForRun::external_databases`](super::secrets::SecretsForRun::external_databases)).
//! The commands that only ask where a database is read them here.

use std::collections::BTreeMap;
use std::path::Path;

use encore_lib::settings::{
    ResolvedSettings, ResourceBindingError, ResourceBindings, SqlBinding, SqlPassword, SslMode,
};

use super::secrets::{SecretManager, cloud_app_id};

/// The app at `app_root`'s `[resources.*]` remaps, from `settings`, with the
/// databases its team points elsewhere for local development among them. A
/// team's database whose value doesn't parse is an error, as a remap in the
/// settings that doesn't is.
pub(crate) fn resource_bindings(
    app_root: &Path,
    settings: &ResolvedSettings,
    secrets: &SecretManager,
) -> Result<ResourceBindings, ResourceBindingError> {
    let settings = settings.resource_bindings()?;
    Ok(with_cloud(&settings, cloud_bindings(app_root, secrets)?))
}

/// `settings`, with `cloud`'s databases among them where `settings` don't
/// remap them.
pub(crate) fn with_cloud(
    settings: &ResourceBindings,
    cloud: BTreeMap<String, SqlBinding>,
) -> ResourceBindings {
    let mut bindings = settings.clone();
    for (name, binding) in cloud {
        bindings.postgres.entry(name).or_insert(binding);
    }
    bindings
}

/// The databases of the app at `app_root` that its team points elsewhere for
/// local development, as the values Encore Cloud last gave this machine say.
/// One whose connection string doesn't parse is an error naming it, as it was
/// to Encore v1's runtime config: leaving it out would give the app an empty
/// local database in its place.
pub(crate) fn cloud_bindings(
    app_root: &Path,
    secrets: &SecretManager,
) -> Result<BTreeMap<String, SqlBinding>, ResourceBindingError> {
    bindings_of(secrets.external_databases(&cloud_app_id(app_root)))
}

/// The bindings `values`, connection strings by database, describe.
pub(crate) fn bindings_of(
    values: BTreeMap<String, String>,
) -> Result<BTreeMap<String, SqlBinding>, ResourceBindingError> {
    values
        .into_iter()
        .map(|(name, value)| match binding_of(&value) {
            Ok(binding) => Ok((name, binding)),
            Err(reason) => Err(ResourceBindingError::CloudDatabase { name, reason }),
        })
        .collect()
}

/// The binding a `sqldb::<database>` value describes. The value is
/// `{"connection_string": "postgresql://user:password@host:port/database"}`,
/// as Encore Cloud's settings write it, or with the connection string in
/// libpq's other form, `host=... port=... user=... password=... dbname=...`,
/// which Encore v1 took too.
///
/// It is connected to over TLS, without checking the server's certificate,
/// unless it says `sslmode=disable`: as Encore v1 connected to it, and as
/// libpq's `sslmode=require` does. No error carries the value: it holds a
/// password.
fn binding_of(value: &str) -> Result<SqlBinding, String> {
    #[derive(serde::Deserialize)]
    struct Value {
        connection_string: String,
    }
    let Value { connection_string } = serde_json::from_str(value)
        .map_err(|_| "it is not a {\"connection_string\": ...} object".to_string())?;
    let parts = match url::Url::parse(&connection_string) {
        Ok(url) => parts_of_url(&url)?,
        Err(_) if !connection_string.contains("://") => parts_of_keywords(&connection_string)?,
        Err(err) => return Err(format!("its connection string is not a URL: {err}")),
    };
    // Postgres' own default for a database not named: the user's.
    let database = parts
        .database
        .filter(|database| !database.is_empty())
        .or_else(|| parts.user.clone())
        .unwrap_or_else(|| "postgres".to_string());
    Ok(SqlBinding::Postgres {
        host: parts.host,
        database,
        user: parts.user,
        password: parts.password.map(SqlPassword::Value),
        sslmode: Some(match parts.tls_disabled {
            true => SslMode::Disable,
            false => SslMode::Require,
        }),
    })
}

/// What a connection string says, in either of its forms.
struct Parts {
    /// `host:port`, an IPv6 host in brackets.
    host: String,
    user: Option<String>,
    password: Option<String>,
    database: Option<String>,
    /// Whether it says `sslmode=disable`.
    tls_disabled: bool,
}

/// What a `postgresql://` URL says.
fn parts_of_url(url: &url::Url) -> Result<Parts, String> {
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err(format!(
            "its connection string's scheme is {:?}, not \"postgresql\"",
            url.scheme()
        ));
    }
    // An IPv6 host keeps its brackets, so that the port can follow it.
    let host = match url.host_str() {
        Some(host) if !host.is_empty() => host,
        _ => return Err("its connection string has no host".to_string()),
    };
    Ok(Parts {
        host: format!("{host}:{}", url.port().unwrap_or(5432)),
        user: Some(decoded(url.username())?).filter(|user| !user.is_empty()),
        password: url.password().map(decoded).transpose()?,
        database: Some(decoded(url.path().trim_start_matches('/'))?),
        tls_disabled: url
            .query_pairs()
            .any(|(key, value)| key == "sslmode" && value == "disable"),
    })
}

/// What a connection string of `keyword=value` pairs says. Keywords other
/// than `host`, `port`, `user`, `password`, `dbname` and `sslmode` say
/// nothing about where the database is, and are passed over.
fn parts_of_keywords(connection_string: &str) -> Result<Parts, String> {
    let mut keywords = keyword_values(connection_string)?;
    let host = keywords
        .remove("host")
        .filter(|host| !host.is_empty())
        .ok_or("its connection string has no host")?;
    if host.starts_with('/') || host.contains(',') {
        return Err("its connection string's host is not one server's name or address".to_string());
    }
    let port = match keywords.remove("port") {
        Some(port) => port
            .parse::<u16>()
            .map_err(|_| "its connection string's port is not a port number")?,
        None => 5432,
    };
    // An IPv6 address is bracketed, so that the port can follow it.
    let host = match host.contains(':') {
        true => format!("[{host}]:{port}"),
        false => format!("{host}:{port}"),
    };
    Ok(Parts {
        host,
        user: keywords.remove("user").filter(|user| !user.is_empty()),
        password: keywords.remove("password"),
        database: keywords.remove("dbname"),
        tls_disabled: keywords
            .get("sslmode")
            .is_some_and(|mode| mode == "disable"),
    })
}

/// The `keyword=value` pairs of a connection string in libpq's keyword form:
/// whitespace between pairs, and optionally around `=`; a value with spaces in
/// it in single quotes; a backslash escaping the character after it.
fn keyword_values(connection_string: &str) -> Result<BTreeMap<String, String>, String> {
    let not_pairs = || "its connection string is neither a URL nor keyword=value pairs".to_string();
    let mut pairs = BTreeMap::new();
    let mut chars = connection_string.chars().peekable();
    let skip_whitespace = |chars: &mut std::iter::Peekable<std::str::Chars>| {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
    };
    loop {
        skip_whitespace(&mut chars);
        if chars.peek().is_none() {
            return Ok(pairs);
        }
        let mut keyword = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && !c.is_whitespace()) {
            keyword.push(c);
        }
        skip_whitespace(&mut chars);
        if chars.next() != Some('=') {
            return Err(not_pairs());
        }
        skip_whitespace(&mut chars);
        let mut value = String::new();
        if chars.next_if_eq(&'\'').is_some() {
            loop {
                match chars.next() {
                    Some('\'') => break,
                    Some('\\') => value.push(chars.next().ok_or_else(not_pairs)?),
                    Some(c) => value.push(c),
                    None => return Err(not_pairs()),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                match c {
                    '\\' => value.push(chars.next().ok_or_else(not_pairs)?),
                    c => value.push(c),
                }
            }
        }
        pairs.insert(keyword, value);
    }
}

/// A part of a URL, percent-decoded.
fn decoded(part: &str) -> Result<String, String> {
    percent_encoding::percent_decode_str(part)
        .decode_utf8()
        .map(|part| part.into_owned())
        .map_err(|_| "its connection string is not UTF-8 once decoded".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(connection_string: &str) -> String {
        serde_json::json!({ "connection_string": connection_string }).to_string()
    }

    #[test]
    fn a_connection_string_is_followed_over_tls_with_its_own_credentials() {
        let binding = binding_of(&value(
            "postgresql://app:p%40ss@db.example.com:6543/users_prod",
        ))
        .unwrap();
        assert_eq!(
            binding,
            SqlBinding::Postgres {
                host: "db.example.com:6543".to_string(),
                database: "users_prod".to_string(),
                user: Some("app".to_string()),
                password: Some(SqlPassword::Value("p@ss".to_string())),
                sslmode: Some(SslMode::Require),
            }
        );
    }

    #[test]
    fn only_sslmode_disable_turns_tls_off() {
        let sslmode = |query: &str| {
            let SqlBinding::Postgres { sslmode, .. } = binding_of(&value(&format!(
                "postgres://app@db.example.com/users{query}"
            )))
            .unwrap();
            sslmode
        };
        assert_eq!(sslmode("?sslmode=disable"), Some(SslMode::Disable));
        for query in [
            "",
            "?sslmode=prefer",
            "?sslmode=require",
            "?sslmode=verify-full",
        ] {
            assert_eq!(sslmode(query), Some(SslMode::Require), "{query:?}");
        }
    }

    #[test]
    fn what_a_connection_string_leaves_out_is_postgres_default() {
        let binding = binding_of(&value("postgres://app@[::1]")).unwrap();
        assert_eq!(
            binding,
            SqlBinding::Postgres {
                host: "[::1]:5432".to_string(),
                database: "app".to_string(),
                user: Some("app".to_string()),
                password: None,
                sslmode: Some(SslMode::Require),
            }
        );
    }

    #[test]
    fn a_keyword_value_connection_string_is_followed_as_a_url_is() {
        let binding = binding_of(&value(
            "host=db.example.com port=6543 user=app password='p@ss w\\'rd' dbname=users_prod",
        ))
        .unwrap();
        assert_eq!(
            binding,
            SqlBinding::Postgres {
                host: "db.example.com:6543".to_string(),
                database: "users_prod".to_string(),
                user: Some("app".to_string()),
                password: Some(SqlPassword::Value("p@ss w'rd".to_string())),
                sslmode: Some(SslMode::Require),
            }
        );
        let binding = binding_of(&value(
            "  host = ::1   user=app sslmode=disable application_name=x",
        ))
        .unwrap();
        assert_eq!(
            binding,
            SqlBinding::Postgres {
                host: "[::1]:5432".to_string(),
                database: "app".to_string(),
                user: Some("app".to_string()),
                password: None,
                sslmode: Some(SslMode::Disable),
            }
        );
    }

    #[test]
    fn a_value_that_is_not_a_postgres_connection_string_is_refused_without_its_password() {
        for bad in [
            "postgres://app:hunter2@db.example.com/users".to_string(),
            value("mysql://app:hunter2@db.example.com/users"),
            value("postgres://app:hunter2@/users"),
            value("not a url hunter2"),
            value("hunter2"),
            value("host=db.example.com password='hunter2"),
            value("password=hunter2 dbname=users"),
            value("host=db.example.com port=hunter2"),
            value("host=/var/run/postgresql password=hunter2"),
        ] {
            let why = binding_of(&bad).unwrap_err();
            assert!(!why.contains("hunter2"), "{bad:?}: {why}");
        }
    }

    /// An app at a directory of its own, linked to `app-id`, whose settings
    /// are `settings`, with `values` as Encore Cloud's.
    fn app_with(settings: &str, values: &[(&str, String)]) -> (tempfile::TempDir, SecretManager) {
        let app = tempfile::tempdir().unwrap();
        std::fs::write(app.path().join("encore.app.json"), r#"{"id": "app-id"}"#).unwrap();
        std::fs::create_dir(app.path().join(".encore")).unwrap();
        std::fs::write(app.path().join(".encore/settings.toml"), settings).unwrap();
        let secrets = SecretManager::offline();
        secrets.store_values(
            "app-id",
            values
                .iter()
                .map(|(key, value)| (*key, value.clone()))
                .collect::<Vec<_>>(),
        );
        (app, secrets)
    }

    #[test]
    fn a_remap_in_the_settings_wins_over_encore_clouds() {
        let (app, secrets) = app_with(
            "[resources.postgres]\nusers = \"postgres://mine.example.com/users\"\n",
            &[
                (
                    "sqldb::users",
                    value("postgres://app:pw@team.example.com/users"),
                ),
                (
                    "sqldb::orders",
                    value("postgres://app:pw@team.example.com/orders"),
                ),
                ("Token", "not a database".to_string()),
            ],
        );

        let settings = ResolvedSettings::for_app(app.path()).unwrap();
        let bindings = resource_bindings(app.path(), &settings, &secrets).unwrap();
        let host = |name: &str| {
            let SqlBinding::Postgres { host, .. } = bindings.postgres.get(name)?;
            Some(host.as_str())
        };
        assert_eq!(host("users"), Some("mine.example.com"));
        assert_eq!(host("orders"), Some("team.example.com:5432"));
        assert_eq!(bindings.postgres.len(), 2);
    }

    #[test]
    fn a_team_database_that_does_not_parse_is_an_error_naming_it() {
        let (app, secrets) = app_with(
            "",
            &[
                (
                    "sqldb::orders",
                    value("postgres://app:pw@team.example.com/orders"),
                ),
                ("sqldb::users", value("not a connection string hunter2")),
            ],
        );

        let settings = ResolvedSettings::for_app(app.path()).unwrap();
        let err = resource_bindings(app.path(), &settings, &secrets)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("database \"users\": "), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }
}
