//! Filesystem and environment resolution: turning the world into a layered
//! [`StackedSettings`].

use std::path::{Path, PathBuf};

use super::error::SettingsLoadError;
use super::layer::{SettingsLayer, SettingsSource};
use super::stacked::StackedSettings;

/// Resolves settings file locations from the environment and builds the layer
/// stack. Kept free of discovery side effects (the app root is injected via
/// [`with_app`](Self::with_app)) so it can be unit-tested with fixed paths.
#[derive(Clone, Debug, Default)]
pub struct SettingsEnv {
    config_dir: Option<PathBuf>,
    encore_settings_env: Option<PathBuf>,
    app_settings_path: Option<PathBuf>,
}

impl SettingsEnv {
    /// Builds a `SettingsEnv` from the process environment (the settings
    /// directory, see [`crate::paths::settings_dir`], and `$ENCORE_SETTINGS`).
    pub fn from_environment() -> Self {
        Self {
            config_dir: crate::paths::settings_dir(),
            encore_settings_env: std::env::var_os("ENCORE_SETTINGS").map(PathBuf::from),
            app_settings_path: None,
        }
    }

    /// Points the [`SettingsSource::App`] layer at
    /// `<app_root>/.encore/settings.toml`.
    pub fn with_app(&mut self, app_root: &Path) -> &mut Self {
        self.app_settings_path = Some(app_root.join(".encore").join("settings.toml"));
        self
    }

    /// The app-level settings path, if an app root has been set.
    pub fn app_settings_path(&self) -> Option<&Path> {
        self.app_settings_path.as_deref()
    }

    /// Candidate user-level settings file paths, in ascending-priority (load)
    /// order. When `$ENCORE_SETTINGS` is set it replaces the default user paths:
    /// a file is loaded directly, a directory contributes its sorted
    /// `*.toml` files.
    pub fn user_settings_paths(&self) -> Vec<PathBuf> {
        if let Some(env_path) = &self.encore_settings_env {
            return if env_path.is_dir() {
                toml_files_in(env_path)
            } else {
                vec![env_path.clone()]
            };
        }
        let mut paths = Vec::new();
        if let Some(config_dir) = &self.config_dir {
            paths.push(config_dir.join("settings.toml"));
            paths.extend(toml_files_in(&config_dir.join("settings.d")));
        }
        paths
    }

    /// The subset of [`user_settings_paths`](Self::user_settings_paths) that exist.
    pub fn existing_user_settings_paths(&self) -> Vec<PathBuf> {
        self.user_settings_paths()
            .into_iter()
            .filter(|path| path.is_file())
            .collect()
    }

    /// The file to create when writing user settings for the first time.
    pub fn new_user_settings_path(&self) -> Option<PathBuf> {
        if let Some(env_path) = &self.encore_settings_env
            && !env_path.is_dir()
        {
            return Some(env_path.clone());
        }
        self.config_dir
            .as_ref()
            .map(|dir| dir.join("settings.toml"))
    }

    /// Builds the full stack on top of `base` (typically
    /// [`StackedSettings::with_defaults`]): user files, then the app file.
    pub fn resolve_settings(
        &self,
        mut base: StackedSettings,
    ) -> Result<StackedSettings, SettingsLoadError> {
        for path in self.existing_user_settings_paths() {
            base.add_layer(SettingsLayer::load_from_file(SettingsSource::User, path)?);
        }
        if let Some(path) = &self.app_settings_path
            && path.is_file()
        {
            base.add_layer(SettingsLayer::load_from_file(
                SettingsSource::App,
                path.clone(),
            )?);
        }
        Ok(base)
    }
}

/// Returns the `*.toml` files directly inside `dir`, sorted by path. Empty if
/// `dir` is missing or unreadable.
pub(crate) fn toml_files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    paths.sort();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn resolves_user_and_app_layers_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config/encore");
        let app_root = tmp.path().join("app");

        // Platform user settings + a settings.d drop-in + the app settings.
        write(
            &config_dir.join("settings.toml"),
            "[run]\ndefault-services = \"api\"\n[run.dashboard]\nbrowser = \"always\"\n",
        );
        write(
            &config_dir.join("settings.d/50-local.toml"),
            "[run]\ndefault-services = \"api,worker\"\n",
        );
        write(
            &app_root.join(".encore/settings.toml"),
            "[run.dashboard]\nbrowser = \"never\"\n",
        );

        let mut env = SettingsEnv {
            config_dir: Some(config_dir),
            encore_settings_env: None,
            app_settings_path: None,
        };
        env.with_app(&app_root);

        let settings = env
            .resolve_settings(crate::settings::StackedSettings::with_defaults())
            .unwrap();

        // App overrides user for the dashboard browser; the settings.d drop-in
        // overrides the platform file for default-services.
        assert_eq!(
            settings.get::<String>("run.dashboard.browser").unwrap(),
            "never"
        );
        assert_eq!(
            settings.get::<String>("run.default-services").unwrap(),
            "api,worker"
        );
    }

    #[test]
    fn encore_settings_env_replaces_user_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let override_file = tmp.path().join("custom.toml");
        write(&override_file, "[run]\nbrowser = \"never\"\n");

        let env = SettingsEnv {
            config_dir: Some(tmp.path().join("config/encore")),
            encore_settings_env: Some(override_file.clone()),
            app_settings_path: None,
        };

        // Only the override file is consulted, not the platform path.
        assert_eq!(env.user_settings_paths(), vec![override_file]);
    }
}
