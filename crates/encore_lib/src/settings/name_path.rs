//! Dotted TOML key paths used to address settings values.

use std::fmt;
use std::str::FromStr;

use toml_edit::{DocumentMut, Key, TomlError};

/// A dotted path of TOML keys identifying a settings value, e.g. `run.browser`.
///
/// Parsing goes through `toml_edit`, so quoted segments are handled correctly:
/// `tools."my.tool".path` is a three-component path, not five.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct SettingsNamePathBuf(Vec<Key>);

impl SettingsNamePathBuf {
    /// The empty (root) path.
    pub fn root() -> Self {
        Self(Vec::new())
    }

    /// Whether this is the root path (no components).
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The component keys.
    pub fn keys(&self) -> &[Key] {
        &self.0
    }

    /// The component key strings.
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(Key::get)
    }

    /// Appends a component key.
    pub fn push(&mut self, key: impl Into<Key>) {
        self.0.push(key.into());
    }
}

impl FromStr for SettingsNamePathBuf {
    type Err = TomlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Parse `<path> = false` and recover the dotted key path from the
        // resulting nested-table structure. A dotted key produces exactly one
        // entry per level, so we descend until we reach the sentinel value.
        let doc: DocumentMut = format!("{s} = false").parse()?;
        let mut keys = Vec::new();
        let mut item = doc.as_item();
        while let Some(table) = item.as_table_like() {
            let Some((key, child)) = table.iter().next() else {
                break;
            };
            keys.push(Key::new(key));
            item = child;
        }
        Ok(Self(keys))
    }
}

impl fmt::Display for SettingsNamePathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, key) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            write!(f, "{key}")?;
        }
        Ok(())
    }
}

impl<K: Into<Key>> FromIterator<K> for SettingsNamePathBuf {
    fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
        Self(iter.into_iter().map(Into::into).collect())
    }
}
