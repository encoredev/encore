//! Components: the optional parts of Encore, installed apart from the CLI.
//!
//! A component has a name (`postgres`, `postgres/postgis`, `runtime/go`), a
//! version, and is built for each platform. The CLI release pins every
//! version: [`Manifest::current`] lists them. Installed components are kept in
//! a [`Store`] shared by every CLI of the user, so that two CLIs pinning one
//! version download it once, and a Postgres cluster can keep the build it was
//! made with after Encore moves on.
//!
//! This module names components and finds the installed ones. Downloading
//! and installing them is the CLI's (`encore_cli::components`), which has the
//! HTTP client.

mod manifest;
mod name;
pub mod platform;
mod store;

pub use manifest::{
    Artifact, DEV_VERSION, Delta, Entry, Format, Kind, Manifest, ManifestError, RELEASE_COMPONENTS,
    ReleaseComponent, ReleaseManifest, release_tag, set_release_tag,
};
pub use name::{InvalidName, Name, Spec};
pub use platform::Platform;
pub use store::{
    DIR_ENV, Installed, LAST_USED_FILE, METADATA_FILE, Metadata, Store, locate, now_secs,
    write_metadata,
};

use std::path::PathBuf;

/// Where the version of `name` this CLI uses is installed for the host, if it
/// is. Does not install it.
pub fn find(name: &str) -> Option<PathBuf> {
    let entry = Manifest::current().get(name)?;
    locate(entry, Platform::host()).map(|i| i.dir)
}
