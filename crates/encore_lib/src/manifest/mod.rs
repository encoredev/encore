//! Parsing of Encore app manifest files.
//!
//! An Encore app is described by a couple of small files:
//!
//! * `encore.app.json` at the app root — the [`AppManifest`] (e.g. the Encore Cloud
//!   app id).
//! * `.encore/workspace` — the optional [`WorkspaceManifest`], capturing
//!   workspace-level settings (e.g. the infra namespace) that sit outside the
//!   layered [`settings`](crate::settings) system.
//!
//! [`Manifest`] bundles both for a single app root.

use std::path::Path;

mod app;
pub mod hujson;
mod workspace;

pub use app::AppManifest;
pub use workspace::WorkspaceManifest;

/// The combined manifest data for an Encore app, loaded from its app root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Parsed from `encore.app.json`.
    pub app: AppManifest,
    /// Parsed from `.encore/workspace`, or the default when that file is absent.
    pub workspace: WorkspaceManifest,
}

impl Manifest {
    /// The infra namespace used when neither the workspace manifest nor the
    /// version-control workspace yields one.
    ///
    /// Local infrastructure is isolated per `(app, infra namespace)`, so two
    /// checkouts of the same app can run side by side under different namespaces
    /// without sharing databases. The effective namespace is the workspace
    /// manifest's `infra_namespace` when set, otherwise one derived from the VCS
    /// workspace, falling back to this default.
    pub const DEFAULT_INFRA_NAMESPACE: &'static str = "default";

    /// Loads both the app and workspace manifests from `app_root`.
    ///
    /// The app manifest (`encore.app.json`) is required; the workspace manifest is
    /// optional and falls back to its default when absent.
    pub fn load(app_root: &Path) -> Result<Self, ManifestError> {
        Ok(Self {
            app: AppManifest::load(app_root)?,
            workspace: WorkspaceManifest::load(app_root)?.unwrap_or_default(),
        })
    }
}

/// An error loading a manifest file.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("reading manifest {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing manifest {path}: {source}")]
    ParseToml {
        path: String,
        #[source]
        source: toml_edit::de::Error,
    },
    #[error("parsing manifest {path}: {source}")]
    ParseJson {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("writing manifest {path}: {source}")]
    Write {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} already exists")]
    Exists { path: String },
    /// The manifest was read but cannot be rewritten, because it is not shaped
    /// like a manifest. Kept separate from [`ParseJson`](Self::ParseJson): that
    /// one means "we could not understand this file", while this means "we
    /// understood it well enough to know we must not touch it".
    #[error("cannot edit manifest {path}: {reason}")]
    NotEditable { path: String, reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_both_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("encore.app.json"), r#"{"id": "my-app"}"#).unwrap();
        std::fs::create_dir_all(tmp.path().join(".encore")).unwrap();
        std::fs::write(
            tmp.path().join(".encore/workspace"),
            "infra_namespace = \"staging\"\n",
        )
        .unwrap();

        let manifest = Manifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app.app_id, "my-app");
        assert_eq!(
            manifest.workspace.infra_namespace.as_deref(),
            Some("staging")
        );
    }

    #[test]
    fn absent_workspace_manifest_uses_default() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("encore.app.json"), "{}").unwrap();

        let manifest = Manifest::load(tmp.path()).unwrap();
        assert_eq!(manifest.app.app_id, "");
        assert_eq!(manifest.workspace, WorkspaceManifest::default());
        assert_eq!(manifest.workspace.infra_namespace, None);
    }
}
