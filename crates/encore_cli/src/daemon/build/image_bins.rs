//! Encore's own binaries in an image — the supervisor, which serves the
//! container's edge too, and the infra proxy, and the collector when it
//! arrives — found for the image's platform. And the SDKs' native runtimes
//! for it, which a build for a platform other than the host's puts into the
//! image in place of the installation's own (see [`TS_RUNTIME`]).
//!
//! [`resolve`] looks in [`toolchain::image_bin_dir`] first: that is where a
//! development checkout builds them (`cargo xtask build-image-bins`). Else
//! they are components for the image's platform: the binaries are
//! `image-bins`, the runtimes `runtime/*` (see [`component_of`]), installed
//! when a build first needs them. A Linux host building for its own platform
//! shares the runtime components it runs its services with.

use std::path::PathBuf;

use encore_docker_build::Platform;
use encore_lib::toolchain;

use crate::components::{InstallError, Installer};

/// The container supervisor, every image's entrypoint.
pub(super) const SUPERVISOR: &str = "encore-supervisor";

/// The infra proxy an image runs when the app has SQL databases.
pub(super) const INFRA_PROXY: &str = "encore-infra-proxy";

/// The TypeScript runtime for an image's platform, laid out under the
/// platform's directory as an installation's `runtimes/` is: `cargo xtask
/// dist` for a Linux target stages them there. The installation's own are
/// built for the host, so a cross-build needs these.
pub(super) const TS_RUNTIME: &str = "runtimes/js/encore-runtime.node";

/// The TypeScript runtime's gateway variant, as [`TS_RUNTIME`], which a
/// service hosting a gateway loads instead: only its image has it.
pub(super) const TS_GATEWAY_RUNTIME: &str = "runtimes/js/encore-runtime-gateway.node";

/// The TypeScript API framework's native module (the request decoder
/// `@encore.dev/framework` loads), as [`TS_RUNTIME`].
pub(super) const TS_API_RUNTIME: &str = "runtimes/js/encore-api.node";

/// The Python runtime for an image's platform, one file per ABI, as in
/// [`TS_RUNTIME`]. Each is a path relative to `runtimes/python`, which is how
/// a build lays them out among the vendored dependencies.
pub(super) const PYTHON_RUNTIMES: &[&str] = &[
    "runtimes/python/_encore_runtime.abi3.so",
    "runtimes/python/cp314t/_encore_runtime.so",
    "runtimes/python/cp315t/_encore_runtime.so",
];

/// The Python runtime's gateway variant, as [`PYTHON_RUNTIMES`], which a
/// service hosting a gateway loads instead: only its image has them.
pub(super) const PYTHON_GATEWAY_RUNTIMES: &[&str] = &[
    "runtimes/python/_encore_runtime_gateway.abi3.so",
    "runtimes/python/cp314t/_encore_runtime_gateway.so",
    "runtimes/python/cp315t/_encore_runtime_gateway.so",
];

/// Why a binary for an image could not be had.
#[derive(Debug, thiserror::Error)]
pub(super) enum ImageBinError {
    #[error(transparent)]
    Toolchain(#[from] toolchain::Error),
    #[error(
        "{name} for {platform} has not been built: it should be at {}. Build it with \
         `{}`, or set {} to a directory holding <os>-<arch>/{name}",
        path.display(),
        build_command(name, platform),
        toolchain::IMAGE_BIN_DIR_ENV
    )]
    NotBuilt {
        name: String,
        platform: String,
        path: PathBuf,
    },
    #[error("{0} is not a platform images are built for")]
    Platform(String),
    #[error("{name} for {platform}: {error}")]
    Component {
        name: String,
        platform: String,
        error: InstallError,
    },
    #[error("component {component} for {platform} does not contain {name}")]
    NotInComponent {
        component: &'static str,
        name: String,
        platform: String,
    },
}

/// The xtask that builds `name` for `platform` in a checkout.
fn build_command(name: &str, platform: &str) -> String {
    if name.starts_with("runtimes/") {
        // The runtimes link glibc, so they come from the Linux distribution.
        format!("cargo xtask dist --target <the {platform} Linux triple>")
    } else {
        format!("cargo xtask build-image-bins --platform {platform}")
    }
}

/// The component that holds `name` (a binary, or a path such as
/// [`TS_RUNTIME`]), and the file's path in it.
pub(super) fn component_of(name: &str) -> (&'static str, &str) {
    if let Some(file) = name.strip_prefix("runtimes/js/") {
        let component = if file == "encore-runtime-gateway.node" {
            "runtime/ts-gateway"
        } else {
            "runtime/ts"
        };
        return (component, file);
    }
    if let Some(file) = name.strip_prefix("runtimes/python/") {
        let component = if file.contains("_encore_runtime_gateway") {
            "runtime/python-gateway"
        } else {
            "runtime/python"
        };
        return (component, file);
    }
    ("image-bins", name)
}

/// The file `name` built for `platform`: a binary, or a path such as
/// [`TS_RUNTIME`] below the platform's directory.
pub(super) async fn resolve(name: &str, platform: &Platform) -> Result<PathBuf, ImageBinError> {
    let dir = match toolchain::image_bin_dir() {
        Ok(dir) => Some(dir),
        // An override pointing at nothing is a mistake to report, not a reason
        // to install something else.
        Err(err @ toolchain::Error::Missing { .. }) => return Err(err.into()),
        Err(toolchain::Error::NotFound { .. }) => None,
    };
    let local = dir.map(|dir| dir.join(platform_dir(platform)).join(name));
    if let Some(path) = local.as_ref().filter(|path| path.is_file()) {
        return Ok(path.clone());
    }

    let shown = format!("{}/{}", platform.os, platform.arch);
    let target: encore_lib::components::Platform = platform_dir(platform)
        .parse()
        .map_err(|_| ImageBinError::Platform(shown.clone()))?;
    let (component, file) = component_of(name);
    let installed = match Installer::global().need(component, target).await {
        Ok(installed) => installed,
        // A development build has nothing published: it builds its own.
        Err(InstallError::Development { .. }) => {
            return Err(ImageBinError::NotBuilt {
                name: name.to_string(),
                platform: shown,
                path: local.unwrap_or_default(),
            });
        }
        Err(error) => {
            return Err(ImageBinError::Component {
                name: name.to_string(),
                platform: shown,
                error,
            });
        }
    };
    let path = installed.dir.join(file);
    if !path.is_file() {
        return Err(ImageBinError::NotInComponent {
            component,
            name: name.to_string(),
            platform: shown,
        });
    }
    Ok(path)
}

/// `linux-amd64`, the directory a platform's binaries are kept in.
fn platform_dir(platform: &Platform) -> String {
    format!("{}-{}", platform.os, platform.arch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_file_an_image_takes_is_in_a_component() {
        assert_eq!(component_of(SUPERVISOR), ("image-bins", SUPERVISOR));
        assert_eq!(component_of(INFRA_PROXY), ("image-bins", INFRA_PROXY));
        assert_eq!(
            component_of(TS_RUNTIME),
            ("runtime/ts", "encore-runtime.node")
        );
        assert_eq!(
            component_of(TS_API_RUNTIME),
            ("runtime/ts", "encore-api.node")
        );
        assert_eq!(
            component_of(TS_GATEWAY_RUNTIME),
            ("runtime/ts-gateway", "encore-runtime-gateway.node")
        );
        for name in PYTHON_RUNTIMES {
            let (component, file) = component_of(name);
            assert_eq!(component, "runtime/python");
            assert!(!file.starts_with("runtimes/"), "{file}");
        }
        for name in PYTHON_GATEWAY_RUNTIMES {
            assert_eq!(component_of(name).0, "runtime/python-gateway");
        }
        assert_eq!(
            component_of("runtimes/python/cp314t/_encore_runtime.so").1,
            "cp314t/_encore_runtime.so"
        );
    }

    #[test]
    fn a_missing_runtime_names_the_task_that_builds_it() {
        let err = ImageBinError::NotBuilt {
            name: TS_RUNTIME.to_string(),
            platform: "linux/amd64".to_string(),
            path: PathBuf::from("/x"),
        };
        assert!(err.to_string().contains("cargo xtask dist"), "{err}");
        let err = ImageBinError::NotBuilt {
            name: SUPERVISOR.to_string(),
            platform: "linux/amd64".to_string(),
            path: PathBuf::from("/x"),
        };
        assert!(err.to_string().contains("build-image-bins"), "{err}");
    }
}
