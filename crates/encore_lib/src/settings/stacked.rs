//! The priority-ordered stack of settings layers and typed value resolution.

use std::sync::Arc;

use serde::Deserialize;
use serde::de::IntoDeserializer;
use toml_edit::{Array, Item, Table, Value};

use super::error::SettingsGetError;
use super::layer::{SettingsLayer, SettingsSource};
use super::name_path::SettingsNamePathBuf;

const DEFAULT_CONFIG_TOML: &str = include_str!("default.toml");

/// A stack of [`SettingsLayer`]s, kept sorted by [`SettingsSource`] priority. Values
/// are resolved highest-priority-first; tables are shallow-merged across layers.
#[derive(Clone, Debug, Default)]
pub struct StackedSettings {
    layers: Vec<Arc<SettingsLayer>>,
}

impl StackedSettings {
    /// An empty stack with no layers.
    pub fn empty() -> Self {
        Self { layers: Vec::new() }
    }

    /// A stack seeded with the compiled-in [`SettingsSource::Default`] layer.
    pub fn with_defaults() -> Self {
        let mut settings = Self::empty();
        let layer = SettingsLayer::parse(SettingsSource::Default, DEFAULT_CONFIG_TOML)
            .expect("built-in default settings must be valid TOML");
        settings.add_layer(layer);
        settings
    }

    /// Adds a layer, keeping the stack sorted by source priority. Layers added
    /// with the same source preserve insertion order.
    pub fn add_layer(&mut self, layer: impl Into<Arc<SettingsLayer>>) {
        self.layers.push(layer.into());
        self.layers.sort_by_key(|layer| layer.source);
    }

    /// Adds several layers at once (see [`add_layer`](Self::add_layer)).
    pub fn extend_layers(&mut self, layers: impl IntoIterator<Item = SettingsLayer>) {
        self.layers.extend(layers.into_iter().map(Arc::new));
        self.layers.sort_by_key(|layer| layer.source);
    }

    /// Removes all layers from the given source.
    pub fn remove_layers(&mut self, source: SettingsSource) {
        self.layers.retain(|layer| layer.source != source);
    }

    /// All layers, in ascending priority order.
    pub fn layers(&self) -> &[Arc<SettingsLayer>] {
        &self.layers
    }

    /// Reads and deserializes the value at `name` into `T`.
    pub fn get<'de, T: Deserialize<'de>>(&self, name: &str) -> Result<T, SettingsGetError> {
        let path = parse_name(name)?;
        let (item, source_path) =
            self.resolve(&path)
                .ok_or_else(|| SettingsGetError::NotFound {
                    name: name.to_string(),
                })?;
        let value = item_into_value(item).ok_or_else(|| SettingsGetError::NotFound {
            name: name.to_string(),
        })?;
        T::deserialize(value.into_deserializer()).map_err(|err| SettingsGetError::Type {
            name: name.to_string(),
            error: Box::new(err),
            source_path,
        })
    }

    /// Resolves the raw value at `name`.
    pub fn get_value(&self, name: &str) -> Result<Value, SettingsGetError> {
        let path = parse_name(name)?;
        let (item, _) = self
            .resolve(&path)
            .ok_or_else(|| SettingsGetError::NotFound {
                name: name.to_string(),
            })?;
        item_into_value(item).ok_or_else(|| SettingsGetError::NotFound {
            name: name.to_string(),
        })
    }

    /// Resolves `name` as a (shallow-merged) table.
    pub fn get_table(&self, name: &str) -> Result<Table, SettingsGetError> {
        let path = parse_name(name)?;
        let (item, source_path) =
            self.resolve(&path)
                .ok_or_else(|| SettingsGetError::NotFound {
                    name: name.to_string(),
                })?;
        item.into_table().map_err(|_| SettingsGetError::Type {
            name: name.to_string(),
            error: "expected a table".into(),
            source_path,
        })
    }

    /// Resolves `name` across all layers (low → high priority). Consecutive
    /// tables are shallow-merged so higher-priority keys win; a non-table value
    /// from a higher layer replaces lower values entirely. Returns the resolved
    /// item and the path of the highest-priority layer that contributed.
    fn resolve(&self, name: &SettingsNamePathBuf) -> Option<(Item, Option<String>)> {
        let mut merged: Option<Item> = None;
        let mut source_path: Option<String> = None;
        for layer in &self.layers {
            let Some(item) = layer.look_up_item(name) else {
                continue;
            };
            let can_merge = matches!(&merged, Some(Item::Table(_))) && item.as_table().is_some();
            if can_merge {
                if let (Some(Item::Table(acc)), Some(table)) = (merged.as_mut(), item.as_table()) {
                    for (key, value) in table.iter() {
                        acc.insert(key, value.clone());
                    }
                }
            } else {
                merged = Some(item.clone());
            }
            source_path = layer.path.as_ref().map(|p| p.display().to_string());
        }
        merged.map(|item| (item, source_path))
    }
}

fn parse_name(name: &str) -> Result<SettingsNamePathBuf, SettingsGetError> {
    name.parse().map_err(|source| SettingsGetError::Name {
        name: name.to_string(),
        source,
    })
}

/// Converts a resolved [`Item`] into a [`Value`] for deserialization. Tables
/// become inline tables (only `Value` implements `IntoDeserializer` publicly).
fn item_into_value(item: Item) -> Option<Value> {
    match item {
        Item::Value(value) => Some(value),
        Item::Table(table) => Some(Value::InlineTable(table.into_inline_table())),
        Item::ArrayOfTables(array) => {
            let mut out = Array::new();
            for table in array {
                out.push(Value::InlineTable(table.into_inline_table()));
            }
            Some(Value::Array(out))
        }
        Item::None => None,
    }
}
