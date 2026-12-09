//! Settings for the local ClickHouse server `encore run` hosts for an app's
//! ClickHouse databases.
//!
//! ```toml
//! [clickhouse]
//! driver = "native"   # or "docker"
//! ```
//!
//! Like the Postgres settings, this module only reads and validates them; the
//! drivers live in the daemon.

use serde::Deserialize;

use super::{ResolvedSettings, SettingsGetError, SettingsResultExt};

/// How the local ClickHouse server is run (`clickhouse.driver`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClickHouseDriver {
    /// The single ClickHouse binary, run as a process of the daemon's.
    Native,
    /// Encore's ClickHouse image, `encoredotdev/clickhouse`, in Docker.
    Docker,
}

impl ClickHouseDriver {
    /// The driver used when `clickhouse.driver` is unset: native, except on
    /// Windows, where ClickHouse publishes no binary.
    pub fn platform_default() -> Self {
        if cfg!(windows) {
            ClickHouseDriver::Docker
        } else {
            ClickHouseDriver::Native
        }
    }

    /// What it is called in the settings and in what the daemon reports.
    pub fn as_str(self) -> &'static str {
        match self {
            ClickHouseDriver::Native => "native",
            ClickHouseDriver::Docker => "docker",
        }
    }
}

/// An error reading the ClickHouse settings.
#[derive(Debug, thiserror::Error)]
pub enum ClickHouseSettingsError {
    #[error("clickhouse.driver: {0}; expected \"native\" or \"docker\"")]
    Driver(#[from] SettingsGetError),
}

impl ResolvedSettings {
    /// `clickhouse.driver`: how the local ClickHouse server is run. Unset, it
    /// is [`ClickHouseDriver::platform_default`].
    pub fn clickhouse_driver(&self) -> Result<ClickHouseDriver, ClickHouseSettingsError> {
        Ok(self
            .stack()
            .get::<ClickHouseDriver>("clickhouse.driver")
            .optional()?
            .unwrap_or_else(ClickHouseDriver::platform_default))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource, StackedSettings};

    fn driver(toml: &str) -> Result<ClickHouseDriver, ClickHouseSettingsError> {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::User, toml).unwrap());
        ResolvedSettings::from_stack(stack).clickhouse_driver()
    }

    #[test]
    fn unset_is_the_platform_s_default() {
        assert_eq!(driver("").unwrap(), ClickHouseDriver::platform_default());
    }

    #[test]
    fn a_driver_is_read_by_its_name() {
        assert_eq!(
            driver("[clickhouse]\ndriver = \"docker\"").unwrap(),
            ClickHouseDriver::Docker
        );
        assert_eq!(
            driver("[clickhouse]\ndriver = \"native\"").unwrap(),
            ClickHouseDriver::Native
        );
    }

    #[test]
    fn an_unknown_driver_says_which_setting() {
        let err = driver("[clickhouse]\ndriver = \"podman\"").unwrap_err();
        assert!(err.to_string().starts_with("clickhouse.driver:"), "{err}");
    }
}
