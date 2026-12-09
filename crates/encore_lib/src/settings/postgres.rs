//! Settings schema for local Postgres drivers.
//!
//! `encore run` provisions an application's SQL databases through a *driver*,
//! selected by the `postgres.default-driver` key. That key names a
//! `[postgres.driver.<name>]` section describing one driver:
//!
//! ```toml
//! [postgres]
//! default-driver = "prod-mirror"
//!
//! [postgres.driver.local]
//! type = "docker"
//!
//! [postgres.driver.native]
//! type = "native"
//!
//! [postgres.driver.prod-mirror]
//! type = "external"
//! host = "db.example.com:5432"
//! sslmode = "require"
//! ```
//!
//! When `default-driver` is unset, an implicit native driver is used, so a
//! stock application needs no settings at all.
//!
//! This module only describes and validates the settings; constructing the
//! actual driver lives in the daemon, which owns the driver implementations.

use std::collections::HashMap;

use serde::Deserialize;

use super::{ResolvedSettings, SettingsGetError, SettingsResultExt, SslMode};

/// Which kind of driver a `[postgres.driver.<name>]` section configures
/// (its `type` key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostgresDriverType {
    /// Run a local Postgres cluster as a Docker container.
    Docker,
    /// Run a local Postgres cluster as a process of the Postgres Encore
    /// bundles, which has the page store.
    Native,
    /// Connect to an externally-managed Postgres cluster.
    External,
}

/// The raw, deserialized form of a `[postgres.driver.<name>]` section: the
/// `type` discriminant plus the union of every driver's settings. Validated into
/// a [`PostgresDriver`] by [`into_driver`](Self::into_driver).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PostgresDriverSettings {
    /// Which driver this section configures.
    #[serde(rename = "type")]
    pub typ: PostgresDriverType,
    /// External: the host to connect to (`host`, `host:port`, or a socket path).
    pub host: Option<String>,
    /// External: the root database name (defaults to `postgres`).
    pub database: Option<String>,
    /// External: the superuser username (defaults to `postgres`).
    pub superuser_username: Option<String>,
    /// External: the superuser password (defaults to `postgres`).
    pub superuser_password: Option<String>,
    /// External: whether to connect with TLS, `disable` (the default) or
    /// `require`.
    pub sslmode: Option<String>,
}

/// A validated Postgres driver selection. The daemon maps this to a concrete
/// driver implementation; keeping the settings-level description separate lets the
/// schema live in `encore_lib` without depending on the driver code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostgresDriver {
    /// A local Docker-backed cluster.
    Docker,
    /// A local cluster run as a process of the bundled Postgres.
    Native,
    /// An externally-managed cluster. Empty optional fields fall back to the
    /// driver's defaults (`postgres`).
    External {
        host: String,
        database: Option<String>,
        superuser_username: Option<String>,
        superuser_password: Option<String>,
        /// Whether to connect with TLS; `None` connects without.
        sslmode: Option<SslMode>,
    },
}

/// An error resolving the configured Postgres driver.
#[derive(Debug, thiserror::Error)]
pub enum PostgresDriverError {
    /// A settings value could not be read (e.g. a malformed section).
    #[error(transparent)]
    Settings(#[from] SettingsGetError),
    /// `postgres.default-driver` names a section that does not exist.
    #[error("postgres.default-driver = {name:?} but there is no [postgres.driver.{name}] section")]
    UnknownDriver { name: String },
    /// An external driver was configured without the required `host`.
    #[error("[postgres.driver.{name}] has type \"external\" but no host is set")]
    MissingHost { name: String },
    /// An external driver's `sslmode` is not one Encore knows.
    #[error(
        "[postgres.driver.{name}] has sslmode = {value:?}, but it must be \"disable\" or \"require\""
    )]
    InvalidSslMode { name: String, value: String },
}

impl PostgresDriverSettings {
    /// Validates this raw section into a [`PostgresDriver`]. `name` is only used
    /// in error messages.
    pub fn into_driver(self, name: &str) -> Result<PostgresDriver, PostgresDriverError> {
        match self.typ {
            PostgresDriverType::Docker => Ok(PostgresDriver::Docker),
            PostgresDriverType::Native => Ok(PostgresDriver::Native),
            PostgresDriverType::External => {
                let host = self.host.filter(|h| !h.is_empty()).ok_or_else(|| {
                    PostgresDriverError::MissingHost {
                        name: name.to_string(),
                    }
                })?;
                let sslmode = self
                    .sslmode
                    .map(|value| {
                        SslMode::from_name(&value).ok_or(PostgresDriverError::InvalidSslMode {
                            name: name.to_string(),
                            value,
                        })
                    })
                    .transpose()?;
                Ok(PostgresDriver::External {
                    host,
                    database: self.database,
                    superuser_username: self.superuser_username,
                    superuser_password: self.superuser_password,
                    sslmode,
                })
            }
        }
    }
}

impl ResolvedSettings {
    /// The configured `[postgres.driver.<name>]` sections, keyed by name. Empty
    /// when none are defined.
    pub fn postgres_drivers(
        &self,
    ) -> Result<HashMap<String, PostgresDriverSettings>, SettingsGetError> {
        Ok(self
            .stack()
            .get::<HashMap<String, PostgresDriverSettings>>("postgres.driver")
            .optional()?
            .unwrap_or_default())
    }

    /// `postgres.default-driver`: the name of the driver to use, if set.
    pub fn postgres_default_driver(&self) -> Result<Option<String>, SettingsGetError> {
        self.stack()
            .get::<String>("postgres.default-driver")
            .optional()
    }

    /// Resolves the Postgres driver to use: the `[postgres.driver.<name>]`
    /// section named by `postgres.default-driver`, or an implicit native driver
    /// when that key is unset. Errors if it names a missing or invalid section.
    pub fn postgres_driver(&self) -> Result<PostgresDriver, PostgresDriverError> {
        let Some(name) = self.postgres_default_driver()? else {
            return Ok(PostgresDriver::Native);
        };
        let cfg = self
            .postgres_drivers()?
            .remove(&name)
            .ok_or_else(|| PostgresDriverError::UnknownDriver { name: name.clone() })?;
        cfg.into_driver(&name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource, StackedSettings};

    fn resolved(toml: &str) -> ResolvedSettings {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::App, toml).unwrap());
        ResolvedSettings::from_stack(stack)
    }

    #[test]
    fn unset_default_driver_is_implicit_native() {
        let settings = ResolvedSettings::from_stack(StackedSettings::with_defaults());
        assert_eq!(settings.postgres_driver().unwrap(), PostgresDriver::Native);
    }

    #[test]
    fn named_docker_driver_resolves() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"local\"\n\
             [postgres.driver.local]\ntype = \"docker\"\n",
        );
        assert_eq!(settings.postgres_driver().unwrap(), PostgresDriver::Docker);
    }

    #[test]
    fn named_native_driver_resolves() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"native\"\n\
             [postgres.driver.native]\ntype = \"native\"\n",
        );
        assert_eq!(settings.postgres_driver().unwrap(), PostgresDriver::Native);
    }

    #[test]
    fn named_external_driver_resolves_with_settings() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"prod\"\n\
             [postgres.driver.prod]\ntype = \"external\"\n\
             host = \"db.example.com:5432\"\n\
             superuser-username = \"root\"\n\
             superuser-password = \"hunter2\"\n",
        );
        assert_eq!(
            settings.postgres_driver().unwrap(),
            PostgresDriver::External {
                host: "db.example.com:5432".to_string(),
                database: None,
                superuser_username: Some("root".to_string()),
                superuser_password: Some("hunter2".to_string()),
                sslmode: None,
            }
        );
    }

    #[test]
    fn an_external_driver_can_require_tls() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"prod\"\n\
             [postgres.driver.prod]\ntype = \"external\"\n\
             host = \"db.example.com:5432\"\nsslmode = \"require\"\n",
        );
        assert!(matches!(
            settings.postgres_driver().unwrap(),
            PostgresDriver::External {
                sslmode: Some(SslMode::Require),
                ..
            }
        ));
    }

    #[test]
    fn an_external_drivers_unknown_sslmode_is_an_error() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"prod\"\n\
             [postgres.driver.prod]\ntype = \"external\"\n\
             host = \"db.example.com:5432\"\nsslmode = \"verify-full\"\n",
        );
        let err = settings.postgres_driver().unwrap_err();
        assert_eq!(
            err.to_string(),
            "[postgres.driver.prod] has sslmode = \"verify-full\", but it must be \"disable\" or \"require\""
        );
    }

    #[test]
    fn unknown_default_driver_is_an_error() {
        let settings = resolved("[postgres]\ndefault-driver = \"missing\"\n");
        let err = settings.postgres_driver().unwrap_err();
        assert!(matches!(
            err,
            PostgresDriverError::UnknownDriver { name } if name == "missing"
        ));
    }

    #[test]
    fn external_driver_without_host_is_an_error() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"prod\"\n\
             [postgres.driver.prod]\ntype = \"external\"\n",
        );
        let err = settings.postgres_driver().unwrap_err();
        assert!(matches!(
            err,
            PostgresDriverError::MissingHost { name } if name == "prod"
        ));
    }

    #[test]
    fn app_layer_overrides_user_default_driver() {
        // User picks the external driver; the app overrides back to docker.
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(
            SettingsLayer::parse(
                SettingsSource::User,
                "[postgres]\ndefault-driver = \"prod\"\n\
                 [postgres.driver.prod]\ntype = \"external\"\nhost = \"db:5432\"\n\
                 [postgres.driver.local]\ntype = \"docker\"\n",
            )
            .unwrap(),
        );
        stack.add_layer(
            SettingsLayer::parse(
                SettingsSource::App,
                "[postgres]\ndefault-driver = \"local\"\n",
            )
            .unwrap(),
        );
        let settings = ResolvedSettings::from_stack(stack);
        // The app-level default-driver wins, but the user-level driver
        // definitions still resolve (tables shallow-merge across layers).
        assert_eq!(settings.postgres_driver().unwrap(), PostgresDriver::Docker);
    }

    #[test]
    fn unknown_driver_type_is_a_config_error() {
        let settings = resolved(
            "[postgres]\ndefault-driver = \"weird\"\n\
             [postgres.driver.weird]\ntype = \"sqlite\"\n",
        );
        let err = settings.postgres_driver().unwrap_err();
        assert!(matches!(err, PostgresDriverError::Settings(_)));
    }
}
