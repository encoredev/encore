//! The app a command is acting on: the directory it runs in, and whether that
//! app exists on Encore Cloud.

use std::path::{Path, PathBuf};

use encore_lib::manifest::{AppManifest, ManifestError};
use encore_lib::paths::{RootError, find_app_root};

/// An app found around a working directory.
pub(crate) struct Located {
    pub(crate) root: PathBuf,
    /// The app's id on Encore Cloud, absent when the app is not linked.
    pub(crate) app_id: Option<String>,
}

impl Located {
    /// Finds the app around `cwd` and reads its manifest.
    ///
    /// Every command that needs an account does this before it connects: a
    /// directory that is not an app, or an app that was never linked, is the
    /// caller's mistake and should not cost a network round trip to hear about.
    ///
    /// Generic over the error so each command family keeps reporting through its
    /// own type; name it at the call site.
    pub(crate) fn find<E>(cwd: &Path) -> Result<Self, E>
    where
        E: From<RootError> + From<ManifestError>,
    {
        let (root, _) = find_app_root(cwd)?;
        let manifest = AppManifest::load(&root)?;
        let app_id = Some(manifest.app_id.trim().to_owned()).filter(|id| !id.is_empty());
        Ok(Located { root, app_id })
    }
}
