//! Error types for the settings system.

/// An error loading or saving a settings file.
#[derive(Debug, thiserror::Error)]
pub enum SettingsLoadError {
    #[error("reading settings {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("writing settings {path}: {source}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing settings {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: toml_edit::TomlError,
    },
}

/// An error reading a typed value out of a [`StackedSettings`](super::StackedSettings).
#[derive(Debug, thiserror::Error)]
pub enum SettingsGetError {
    /// No layer defines a value at the requested name.
    #[error("setting not found: {name}")]
    NotFound { name: String },
    /// The requested name is not a valid dotted settings key.
    #[error("invalid setting name {name}: {source}")]
    Name {
        name: String,
        #[source]
        source: toml_edit::TomlError,
    },
    /// A value exists but has the wrong type or otherwise failed to deserialize.
    #[error("invalid value for setting {name}: {error}")]
    Type {
        name: String,
        #[source]
        error: Box<dyn std::error::Error + Send + Sync>,
        /// The file the offending value came from, if known.
        source_path: Option<String>,
    },
}

/// An error loading an editable [`SettingsFile`](super::SettingsFile).
#[derive(Debug, thiserror::Error)]
pub enum SettingsFileLoadError {
    #[error(transparent)]
    Load(#[from] SettingsLoadError),
}

/// Extension trait for treating a missing settings value as `None` rather than an
/// error. Mirrors jujutsu's `ConfigGetResultExt`.
pub trait SettingsResultExt<T> {
    /// Maps [`SettingsGetError::NotFound`] to `Ok(None)`, leaving other results
    /// unchanged.
    fn optional(self) -> Result<Option<T>, SettingsGetError>;
}

impl<T> SettingsResultExt<T> for Result<T, SettingsGetError> {
    fn optional(self) -> Result<Option<T>, SettingsGetError> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(SettingsGetError::NotFound { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }
}
