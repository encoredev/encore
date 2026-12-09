//! An editable, format-preserving single settings file.

use std::path::{Path, PathBuf};

use toml_edit::{Item, Value};

use super::error::{SettingsFileLoadError, SettingsGetError, SettingsLoadError};
use super::layer::{SettingsLayer, SettingsSource};
use super::name_path::SettingsNamePathBuf;

/// A single editable settings file. Backed by `toml_edit`, so edits and
/// [`save`](Self::save) preserve existing comments and formatting.
#[derive(Clone, Debug)]
pub struct SettingsFile {
    layer: SettingsLayer,
}

impl SettingsFile {
    /// Loads `path`, or starts from an empty document if the file does not yet
    /// exist (so the first `set_value` + `save` creates it).
    pub fn load_or_empty(
        source: SettingsSource,
        path: PathBuf,
    ) -> Result<Self, SettingsFileLoadError> {
        let layer = match SettingsLayer::load_from_file(source, path.clone()) {
            Ok(layer) => layer,
            Err(SettingsLoadError::Read { source: io, .. })
                if io.kind() == std::io::ErrorKind::NotFound =>
            {
                let mut layer = SettingsLayer::empty(source);
                layer.path = Some(path);
                layer
            }
            Err(err) => return Err(err.into()),
        };
        Ok(Self { layer })
    }

    /// The file's path.
    pub fn path(&self) -> Option<&Path> {
        self.layer.path.as_deref()
    }

    /// The underlying layer (e.g. to add it to a [`StackedSettings`]).
    pub fn layer(&self) -> &SettingsLayer {
        &self.layer
    }

    /// Sets the value at `name`, creating intermediate tables as needed.
    pub fn set_value(
        &mut self,
        name: &SettingsNamePathBuf,
        value: impl Into<Value>,
    ) -> Result<(), SettingsGetError> {
        self.layer.set_value(name, value)
    }

    /// Deletes the value at `name`, returning it if present.
    pub fn delete_value(&mut self, name: &SettingsNamePathBuf) -> Option<Item> {
        self.layer.delete_value(name)
    }

    /// Writes the document back to its file, creating parent directories.
    pub fn save(&self) -> Result<(), SettingsLoadError> {
        let path = self
            .layer
            .path
            .as_ref()
            .expect("a SettingsFile always has a path");
        let display = path.display().to_string();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| SettingsLoadError::Write {
                path: display.clone(),
                source,
            })?;
        }
        std::fs::write(path, self.layer.data.to_string()).map_err(|source| {
            SettingsLoadError::Write {
                path: display,
                source,
            }
        })?;
        Ok(())
    }
}
