//! Layered CLI and toolchain settings, modeled on Jujutsu's settings system.
//!
//! These are the settings that customize how the Encore tooling behaves — what
//! `encore run` listens on, which local Postgres driver to use, and so on. They
//! are distinct from an application's own per-service configuration, which is a
//! separate concept exposed to app code.
//!
//! Settings are a stack of [`SettingsLayer`]s, each a parsed TOML document
//! tagged with a [`SettingsSource`]. A [`StackedSettings`] resolves a value by
//! consulting layers in priority order (highest wins; tables shallow-merge).
//!
//! Typical use:
//!
//! ```no_run
//! use encore_lib::settings::{SettingsEnv, StackedSettings, SettingsResultExt};
//!
//! let mut env = SettingsEnv::from_environment();
//! env.with_app(std::path::Path::new("/path/to/app"));
//! let settings = env.resolve_settings(StackedSettings::with_defaults())?;
//!
//! let browser: String = settings.get("run.dashboard.browser")?;
//! let services: String = settings.get("run.default-services")?;
//! let editor: Option<String> = settings.get("ui.editor").optional()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ### Sources and file locations
//!
//! Layers are ordered (low → high priority): [`SettingsSource::Default`] (the
//! built-in `default.toml`), [`SettingsSource::User`], [`SettingsSource::App`], and
//! the env/flag layers. File locations:
//!
//! | Layer | Path |
//! |-------|------|
//! | User (platform) | `<config_dir>/encore/settings.toml` |
//! | User (drop-in)  | `<config_dir>/encore/settings.d/*.toml` (sorted) |
//! | App             | `<app-root>/.encore/settings.toml` |
//!
//! `$ENCORE_SETTINGS` overrides user-settings resolution: set to a file to load
//! it directly, or to a directory to load its sorted `*.toml` files.

mod byte_size;
mod clickhouse;
mod env;
mod error;
mod file;
mod integrations;
mod layer;
pub mod listen;
mod name_path;
mod postgres;
mod pubsub;
mod redis;
mod resolved;
mod resources;
mod stacked;
mod telemetry;
mod values;

pub use clickhouse::{ClickHouseDriver, ClickHouseSettingsError};
pub use env::SettingsEnv;
pub use error::{SettingsFileLoadError, SettingsGetError, SettingsLoadError, SettingsResultExt};
pub use file::SettingsFile;
pub use integrations::{Integration, IntegrationError, parse_integrations};
pub use layer::{SettingsLayer, SettingsSource};
pub use listen::{ListenAddrError, ListenSpec};
pub use name_path::SettingsNamePathBuf;
pub use postgres::{
    PostgresDriver, PostgresDriverError, PostgresDriverSettings, PostgresDriverType,
};
pub use pubsub::{NsqBroker, PubSubBrokerError, PubSubBrokerSettings, PubSubBrokerType};
pub use redis::{RedisMaxMemory, RedisSettingsError};
pub use resolved::{ResolvedSettings, ServiceSetError};
pub use resources::{
    BucketBinding, PubSubBinding, RemappedTopic, ResourceBindingError, ResourceBindings, SecretRef,
    SqlBinding, SqlPassword, SslMode,
};
pub use stacked::StackedSettings;
pub use telemetry::TelemetrySettingsError;
pub use values::{Browser, LlmRules, UnknownLlmRules};

/// A resolved settings value (`toml_edit::Value`).
pub type SettingsValue = toml_edit::Value;

/// A settings item, which may be a value or a table (`toml_edit::Item`).
pub type SettingsItem = toml_edit::Item;

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(source: SettingsSource, text: &str) -> SettingsLayer {
        SettingsLayer::parse(source, text).expect("test settings should parse")
    }

    #[test]
    fn higher_priority_layer_wins_for_scalars() {
        let mut settings = StackedSettings::empty();
        settings.add_layer(layer(
            SettingsSource::Default,
            "[run.dashboard]\nbrowser = \"auto\"\n",
        ));
        settings.add_layer(layer(
            SettingsSource::User,
            "[run.dashboard]\nbrowser = \"always\"\n",
        ));
        settings.add_layer(layer(
            SettingsSource::App,
            "[run.dashboard]\nbrowser = \"never\"\n",
        ));

        let browser: String = settings.get("run.dashboard.browser").unwrap();
        assert_eq!(browser, "never");
    }

    #[test]
    fn defaults_resolve_when_unset() {
        let settings = StackedSettings::with_defaults();
        assert_eq!(
            settings.get::<String>("run.dashboard.browser").unwrap(),
            "auto"
        );
        // The same default reads cleanly into the typed Browser enum.
        assert_eq!(
            settings.get::<Browser>("run.dashboard.browser").unwrap(),
            Browser::Auto
        );
        assert_eq!(
            settings.get::<String>("run.default-services").unwrap(),
            "all()"
        );
    }

    #[test]
    fn tables_shallow_merge_across_layers() {
        let mut settings = StackedSettings::empty();
        settings.add_layer(layer(
            SettingsSource::User,
            "[server]\nhost = \"localhost\"\nport = 8080\n",
        ));
        settings.add_layer(layer(SettingsSource::App, "[server]\nport = 9090\n"));

        // port overridden by App, host retained from User.
        assert_eq!(settings.get::<String>("server.host").unwrap(), "localhost");
        assert_eq!(settings.get::<u64>("server.port").unwrap(), 9090);
    }

    #[test]
    fn missing_value_is_not_found() {
        let settings = StackedSettings::with_defaults();
        let err = settings.get::<String>("does.not.exist").unwrap_err();
        assert!(matches!(err, SettingsGetError::NotFound { .. }));
    }

    #[test]
    fn optional_maps_not_found_to_none() {
        let settings = StackedSettings::with_defaults();
        let value: Option<String> = settings.get("does.not.exist").optional().unwrap();
        assert_eq!(value, None);
    }

    #[test]
    fn wrong_type_reports_type_error_with_source() {
        let mut settings = StackedSettings::empty();
        let mut user = layer(SettingsSource::User, r#"port = "not a number""#);
        user.path = Some(std::path::PathBuf::from("/tmp/settings.toml"));
        settings.add_layer(user);

        let err = settings.get::<u64>("port").unwrap_err();
        match err {
            SettingsGetError::Type { source_path, .. } => {
                assert_eq!(source_path.as_deref(), Some("/tmp/settings.toml"));
            }
            other => panic!("expected Type error, got {other:?}"),
        }
    }

    #[test]
    fn typed_enum_section_deserializes() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Dashboard {
            browser: Browser,
        }

        let mut settings = StackedSettings::empty();
        settings.add_layer(layer(
            SettingsSource::App,
            "[run.dashboard]\nbrowser = \"always\"\n",
        ));

        assert_eq!(
            settings.get::<Browser>("run.dashboard.browser").unwrap(),
            Browser::Always
        );
        assert_eq!(
            settings.get::<Dashboard>("run.dashboard").unwrap(),
            Dashboard {
                browser: Browser::Always
            }
        );
    }

    #[test]
    fn invalid_browser_value_is_rejected() {
        let mut settings = StackedSettings::empty();
        settings.add_layer(layer(
            SettingsSource::App,
            "[run.dashboard]\nbrowser = \"sometimes\"\n",
        ));

        let err = settings
            .get::<Browser>("run.dashboard.browser")
            .unwrap_err();
        assert!(matches!(err, SettingsGetError::Type { .. }));
    }

    #[test]
    fn table_deserializes_into_alias_map() {
        use std::collections::HashMap;

        let mut settings = StackedSettings::empty();
        settings.add_layer(layer(
            SettingsSource::User,
            "[svcset-aliases]\ncritical = \"users | billing\"\n",
        ));
        // App-level aliases merge with (and override) user-level ones.
        settings.add_layer(layer(
            SettingsSource::App,
            "[svcset-aliases]\nworkers = \"tag:worker\"\n",
        ));

        let aliases: HashMap<String, String> = settings.get("svcset-aliases").unwrap();
        assert_eq!(aliases.len(), 2);
        assert_eq!(aliases["critical"], "users | billing");
        assert_eq!(aliases["workers"], "tag:worker");
    }

    #[test]
    fn parses_dotted_and_quoted_names() {
        use std::str::FromStr;

        let simple = SettingsNamePathBuf::from_str("run.browser").unwrap();
        assert_eq!(simple.components().collect::<Vec<_>>(), ["run", "browser"]);

        let quoted = SettingsNamePathBuf::from_str(r#"tools."my.tool".path"#).unwrap();
        assert_eq!(
            quoted.components().collect::<Vec<_>>(),
            ["tools", "my.tool", "path"]
        );
    }

    #[test]
    fn set_value_preserves_comments_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(
            &path,
            "# keep me\n[run.dashboard]\nbrowser = \"auto\" # inline\n",
        )
        .unwrap();

        let mut file = SettingsFile::load_or_empty(SettingsSource::User, path.clone()).unwrap();
        let name = "run.dashboard.browser"
            .parse::<SettingsNamePathBuf>()
            .unwrap();
        file.set_value(&name, "never").unwrap();
        file.save().unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("# keep me"), "leading comment preserved");
        assert!(written.contains("# inline"), "inline comment preserved");
        assert!(written.contains("\"never\""), "value updated");

        // And the saved file re-resolves to the new value.
        let mut settings = StackedSettings::empty();
        settings.add_layer(SettingsLayer::load_from_file(SettingsSource::User, path).unwrap());
        assert_eq!(
            settings.get::<String>("run.dashboard.browser").unwrap(),
            "never"
        );
    }

    #[test]
    fn load_or_empty_creates_missing_file_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested/settings.toml");

        let mut file = SettingsFile::load_or_empty(SettingsSource::User, path.clone()).unwrap();
        let name = "run.dashboard.browser"
            .parse::<SettingsNamePathBuf>()
            .unwrap();
        file.set_value(&name, "always").unwrap();
        file.save().unwrap();

        assert!(path.is_file(), "save creates the file and parent dirs");
        assert!(std::fs::read_to_string(&path).unwrap().contains("always"));
    }
}
