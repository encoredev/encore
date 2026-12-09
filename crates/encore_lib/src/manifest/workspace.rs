//! The workspace manifest (`.encore/workspace`).

use std::path::Path;

use serde::Deserialize;

use super::ManifestError;

/// Workspace-level settings parsed from `<app-root>/.encore/workspace`.
///
/// Every field is optional, so an empty (or absent) file yields an empty
/// manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceManifest {
    /// The infrastructure namespace to use for this workspace, if set.
    #[serde(default)]
    pub infra_namespace: Option<String>,
}

impl WorkspaceManifest {
    /// The manifest's path relative to the app root.
    pub const RELATIVE_PATH: &'static str = ".encore/workspace";

    /// Loads the workspace manifest from `<app_root>/.encore/workspace`.
    ///
    /// Returns `Ok(None)` when the file does not exist, letting callers
    /// distinguish "no manifest" from an explicitly empty one.
    pub fn load(app_root: &Path) -> Result<Option<Self>, ManifestError> {
        Self::load_file(&app_root.join(Self::RELATIVE_PATH))
    }

    /// Loads the workspace manifest directly from `path`.
    ///
    /// Returns `Ok(None)` when the file does not exist.
    pub fn load_file(path: &Path) -> Result<Option<Self>, ManifestError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ManifestError::Read {
                    path: path.display().to_string(),
                    source,
                });
            }
        };
        let manifest =
            toml_edit::de::from_str(&text).map_err(|source| ManifestError::ParseToml {
                path: path.display().to_string(),
                source,
            })?;
        Ok(Some(manifest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(app_root: &Path, contents: &str) {
        let dir = app_root.join(".encore");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace"), contents).unwrap();
    }

    #[test]
    fn absent_file_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(WorkspaceManifest::load(tmp.path()).unwrap(), None);
    }

    #[test]
    fn parses_infra_namespace() {
        let tmp = tempfile::tempdir().unwrap();
        write_manifest(tmp.path(), "infra_namespace = \"staging\"\n");

        let manifest = WorkspaceManifest::load(tmp.path()).unwrap().unwrap();
        assert_eq!(manifest.infra_namespace.as_deref(), Some("staging"));
    }

    #[test]
    fn empty_file_yields_empty_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        write_manifest(tmp.path(), "");

        let manifest = WorkspaceManifest::load(tmp.path()).unwrap().unwrap();
        assert_eq!(manifest, WorkspaceManifest::default());
        assert_eq!(manifest.infra_namespace, None);
    }

    #[test]
    fn rejects_unknown_fields() {
        let tmp = tempfile::tempdir().unwrap();
        write_manifest(tmp.path(), "not_a_field = true\n");

        let err = WorkspaceManifest::load(tmp.path()).unwrap_err();
        assert!(matches!(err, ManifestError::ParseToml { .. }));
    }
}
