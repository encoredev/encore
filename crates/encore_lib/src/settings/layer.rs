//! A single settings source: one parsed TOML document tagged with where
//! it came from.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, Value};

use super::error::{SettingsGetError, SettingsLoadError};
use super::name_path::SettingsNamePathBuf;

/// Where a [`SettingsLayer`] came from. Declaration order is ascending priority:
/// later variants override earlier ones during resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum SettingsSource {
    /// Compiled-in defaults.
    Default,
    /// Values derived from the environment (low-priority base).
    EnvBase,
    /// User-level files: the platform `settings.toml` and its `settings.d/*.toml`
    /// drop-ins.
    User,
    /// App-level file: `<app-root>/.encore/settings.toml`.
    ///
    /// More specific than [`SettingsSource::User`] (and than a future git
    /// workspace layer, which would slot in just below this).
    App,
    /// Values supplied via `--setting` command-line flags.
    CommandArg,
    /// Explicit `ENCORE_*` environment overrides (highest priority).
    EnvOverrides,
}

/// One parsed TOML document tagged with its [`SettingsSource`] and, when loaded
/// from disk, the file it came from.
#[derive(Clone, Debug)]
pub struct SettingsLayer {
    pub source: SettingsSource,
    pub path: Option<PathBuf>,
    pub data: DocumentMut,
}

impl SettingsLayer {
    /// An empty layer with no values.
    pub fn empty(source: SettingsSource) -> Self {
        Self {
            source,
            path: None,
            data: DocumentMut::new(),
        }
    }

    /// A layer wrapping an already-parsed document.
    pub fn with_data(source: SettingsSource, data: DocumentMut) -> Self {
        Self {
            source,
            path: None,
            data,
        }
    }

    /// Parses `text` as an in-memory layer.
    pub fn parse(source: SettingsSource, text: &str) -> Result<Self, SettingsLoadError> {
        let data = text
            .parse::<DocumentMut>()
            .map_err(|source| SettingsLoadError::Parse {
                path: "<memory>".to_string(),
                source,
            })?;
        Ok(Self {
            source,
            path: None,
            data,
        })
    }

    /// Reads and parses a layer from `path`.
    pub fn load_from_file(
        source: SettingsSource,
        path: PathBuf,
    ) -> Result<Self, SettingsLoadError> {
        let display = path.display().to_string();
        let text = std::fs::read_to_string(&path).map_err(|source| SettingsLoadError::Read {
            path: display.clone(),
            source,
        })?;
        let data = text
            .parse::<DocumentMut>()
            .map_err(|source| SettingsLoadError::Parse {
                path: display,
                source,
            })?;
        Ok(Self {
            source,
            path: Some(path),
            data,
        })
    }

    /// Loads each `*.toml` file directly inside `dir` (sorted by filename) as
    /// its own layer. Returns an empty vec if `dir` does not exist.
    pub fn load_from_dir(
        source: SettingsSource,
        dir: &Path,
    ) -> Result<Vec<Self>, SettingsLoadError> {
        super::env::toml_files_in(dir)
            .into_iter()
            .map(|path| Self::load_from_file(source, path))
            .collect()
    }

    /// Looks up the item at `name`, or `None` if absent.
    pub fn look_up_item(&self, name: &SettingsNamePathBuf) -> Option<&Item> {
        let mut item = self.data.as_item();
        for key in name.components() {
            item = item.as_table_like()?.get(key)?;
        }
        if item.is_none() { None } else { Some(item) }
    }

    /// Sets the value at `name`, creating intermediate tables as needed.
    pub fn set_value(
        &mut self,
        name: &SettingsNamePathBuf,
        value: impl Into<Value>,
    ) -> Result<(), SettingsGetError> {
        let Some((last, parents)) = name.keys().split_last() else {
            return Err(SettingsGetError::NotFound {
                name: name.to_string(),
            });
        };
        // Precompute the error context so the walk below doesn't borrow `self`
        // while `node` holds a mutable borrow of `self.data`.
        let source_path = self.path.as_ref().map(|p| p.display().to_string());
        let not_a_table = || SettingsGetError::Type {
            name: name.to_string(),
            error: "a parent of this key is not a table".into(),
            source_path: source_path.clone(),
        };

        let mut node = self.data.as_item_mut();
        for key in parents {
            let table = node.as_table_like_mut().ok_or_else(not_a_table)?;
            if !table.contains_key(key.get()) {
                table.insert(key.get(), Item::Table(Table::new()));
            }
            node = table.get_mut(key.get()).expect("just inserted");
        }
        let table = node.as_table_like_mut().ok_or_else(not_a_table)?;
        // Preserve the existing value's decor (e.g. a trailing inline comment)
        // when overwriting, so edits keep the user's formatting.
        let mut new_value: Value = value.into();
        if let Some(Item::Value(old)) = table.get(last.get()) {
            *new_value.decor_mut() = old.decor().clone();
        }
        table.insert(last.get(), Item::Value(new_value));
        Ok(())
    }

    /// Deletes the value at `name`, returning it if present.
    pub fn delete_value(&mut self, name: &SettingsNamePathBuf) -> Option<Item> {
        let (last, parents) = name.keys().split_last()?;
        let mut node = self.data.as_item_mut();
        for key in parents {
            node = node.as_table_like_mut()?.get_mut(key.get())?;
        }
        node.as_table_like_mut()?.remove(last.get())
    }

    /// Whether the layer holds no values.
    pub fn is_empty(&self) -> bool {
        self.data.as_table().is_empty()
    }
}
