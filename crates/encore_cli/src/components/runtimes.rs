//! The SDK runtimes as components: which one a service needs, whether it is
//! at hand, and installing it when it isn't.
//!
//! A runtime is at hand when `encore_lib::toolchain` finds it: through its
//! variable, in the installation (a checkout's, an older release's), or as an
//! installed component. Only when none has it is the component installed, so
//! a development checkout's own builds are used as they always were.

use encore_lib::components::Platform;
use encore_lib::toolchain;

use super::{InstallError, Installer};

/// The runtime components a service in `lang` ("go", "ts", "py", "rs", as
/// the run names languages) needs, with the gateway variant when it hosts a
/// gateway. Go's gateway variant is in its runtime, which only a build of
/// Encore that is no release needs: a release's Go service gets the SDK from
/// its `go.mod`, the SDK core with it (see `daemon::build::go_link_args`).
/// Rust's SDK is compiled from source.
pub fn for_service(lang: &str, gateway: bool) -> Vec<&'static str> {
    match (lang, gateway) {
        ("go", _) if crate::sdk_deps::go_release().is_some() => Vec::new(),
        ("go", _) => vec!["runtime/go"],
        ("ts", false) => vec!["runtime/ts"],
        ("ts", true) => vec!["runtime/ts", "runtime/ts-gateway"],
        ("py", false) => vec!["runtime/python"],
        ("py", true) => vec!["runtime/python", "runtime/python-gateway"],
        _ => Vec::new(),
    }
}

/// [`for_service`] for a parsed service, whose test or build process loads
/// the gateway variant only when it hosts a gateway.
pub fn for_ir(svc: &encore_parser::ir::Service) -> Vec<&'static str> {
    use encore_parser::ir::ServiceLang;
    let lang = match svc.lang {
        ServiceLang::Go => "go",
        ServiceLang::TypeScript => "ts",
        ServiceLang::Python => "py",
        ServiceLang::Rust => "rs",
    };
    for_service(lang, svc.gateway.is_some())
}

/// Whether the runtime component `name` is at hand without installing it:
/// its variable names it, the installation has it, or it is installed.
pub fn available(name: &str) -> bool {
    let file = |path: Result<std::path::PathBuf, toolchain::Error>| path.is_ok_and(|p| p.is_file());
    match name {
        "runtime/ts" => {
            file(toolchain::ts_runtime_path()) && file(toolchain::ts_api_runtime_path())
        }
        "runtime/ts-gateway" => file(toolchain::ts_gateway_runtime_path()),
        "runtime/python" => {
            encore_lib::devenv::var("ENCORE_PYTHON_RUNTIME_LIB").is_some_and(|v| !v.is_empty())
                || toolchain::python_runtime_dir()
                    .is_ok_and(|d| toolchain::has_python_runtime(&d, "_encore_runtime"))
        }
        "runtime/python-gateway" => toolchain::python_gateway_runtime_dir()
            .is_ok_and(|d| toolchain::has_python_runtime(&d, "_encore_runtime_gateway")),
        "runtime/go" => {
            toolchain::infra_sdk_path().is_ok_and(|sdk| toolchain::go_sdk_complete(&sdk))
        }
        _ => false,
    }
}

/// Whether the installation itself has the component `name` for `platform`,
/// so that the store's is not used: a checkout's own build, or an older
/// release that bundled it.
pub fn local(name: &str, platform: Platform) -> bool {
    let image_bin = |file: &str| {
        toolchain::image_bin_dir()
            .is_ok_and(|dir| dir.join(platform.to_string()).join(file).is_file())
    };
    if name == "image-bins" {
        return image_bin("encore-supervisor");
    }
    if platform != Platform::host() {
        let (prefix, file) = match name {
            "runtime/ts" => ("runtimes/js", "encore-runtime.node"),
            "runtime/ts-gateway" => ("runtimes/js", "encore-runtime-gateway.node"),
            "runtime/python" => ("runtimes/python", "_encore_runtime.abi3.so"),
            "runtime/python-gateway" => ("runtimes/python", "_encore_runtime_gateway.abi3.so"),
            _ => return false,
        };
        return image_bin(&format!("{prefix}/{file}"));
    }
    let store = encore_lib::components::Store::user();
    let outside_store =
        |path: &std::path::Path| store.as_ref().is_none_or(|s| !path.starts_with(s.root()));
    match name {
        "postgres" => toolchain::postgres_path().is_ok_and(|p| p.join("bin").is_dir()),
        "runtime/ts" => {
            toolchain::ts_runtime_path().is_ok_and(|p| p.is_file() && outside_store(&p))
        }
        "runtime/ts-gateway" => {
            toolchain::ts_gateway_runtime_path().is_ok_and(|p| p.is_file() && outside_store(&p))
        }
        "runtime/python" => toolchain::python_runtime_dir().is_ok_and(|d| {
            toolchain::has_python_runtime(&d, "_encore_runtime") && outside_store(&d)
        }),
        "runtime/python-gateway" => toolchain::python_gateway_runtime_dir().is_ok_and(|d| {
            toolchain::has_python_runtime(&d, "_encore_runtime_gateway") && outside_store(&d)
        }),
        "runtime/go" => toolchain::infra_sdk_path()
            .is_ok_and(|sdk| toolchain::go_sdk_complete(&sdk) && outside_store(&sdk)),
        _ => false,
    }
}

/// Makes the runtime component `name` at hand for this machine: installed if
/// it isn't, when `components.auto-install` allows it.
pub async fn ensure(name: &str) -> Result<(), InstallError> {
    if available(name) {
        return Ok(());
    }
    Installer::global()
        .need(name, Platform::host())
        .await
        .map(|_| ())
}

/// [`ensure`] for each of `names`.
pub async fn ensure_all(names: &[&str]) -> Result<(), InstallError> {
    for name in names {
        ensure(name).await?;
    }
    Ok(())
}

/// [`ensure`], from a blocking thread of the daemon's runtime (one
/// `spawn_blocking` runs): for work done with a parse.
pub fn ensure_blocking(name: &str) -> Result<(), InstallError> {
    if available(name) {
        return Ok(());
    }
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(ensure(name)),
        Err(_) => Err(InstallError::Io {
            name: name.to_string(),
            why: "not installed and cannot be installed automatically here; run `encore \
                  component add` first"
                .to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gateway_program_needs_the_gateway_variant_except_in_go() {
        assert_eq!(
            for_service("ts", true),
            ["runtime/ts", "runtime/ts-gateway"]
        );
        assert_eq!(for_service("py", false), ["runtime/python"]);
        assert_eq!(for_service("go", true), ["runtime/go"]);
        assert!(for_service("rs", true).is_empty());
        assert!(!available("runtime/unknown"));
    }
}
