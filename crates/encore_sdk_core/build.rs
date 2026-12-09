use std::path::{Path, PathBuf};

fn main() -> std::io::Result<()> {
    // The inputs Cargo reruns this for. With none named, it would rerun
    // whenever a file of the crate had a newer modification time, as all
    // have after a fresh checkout, and the crate and every runtime would
    // rebuild: the workspace's location, which a build elsewhere has a
    // target directory of its own for, and with `ffi`, the FFI sources,
    // which CI names by their hash (`generate_c_header`).
    println!("cargo:rerun-if-env-changed=ENCORE_SDK_FFI_HASH");

    // We add an extra compile time environment variable which allows our error module
    // to know where the root of the workspace that we are compiling is - thus in stack traces
    // we can show the relative path to the file that caused the error.
    println!(
        "cargo:rustc-env=ENCORE_BINARY_SRC_PATH={}",
        workspace_dir().to_string_lossy()
    );

    // When building the C ABI (the `ffi` feature), regenerate the C header from
    // the `extern "C"` surface in src/ffi. Cargo sets CARGO_FEATURE_FFI for
    // build scripts when the feature is enabled, and cbindgen reads the same
    // CARGO_FEATURE_* variables so the `#[cfg(feature = "ffi")]` module is
    // included.
    #[cfg(feature = "ffi")]
    generate_c_header();

    Ok(())
}

#[cfg(feature = "ffi")]
fn generate_c_header() {
    let crate_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
    let crate_path = Path::new(&crate_dir);

    // Regenerate when the FFI sources or the cbindgen config change: by their
    // hash when one is given (`main` names it), else by modification time.
    let content_tracking = env::var("ENCORE_SDK_FFI_HASH").is_ok_and(|hash| !hash.is_empty());
    if !content_tracking {
        println!("cargo:rerun-if-changed=src/ffi");
        println!("cargo:rerun-if-changed=cbindgen.toml");
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    if let Err(err) = std::fs::create_dir_all(&out_dir) {
        println!("cargo:warning=encore-sdk-core: unable to create include dir: {err}");
        return;
    }
    let out_file = out_dir.join("encore_sdk_core.h");

    // Parse only the FFI sources, not the whole crate: the rest of the crate
    // contains types (e.g. the `DateTime` alias over `chrono::DateTime`) that
    // cbindgen cannot model and would panic on. The FFI surface never exposes
    // those types — every non-FFI type appears only behind an opaque pointer.
    // Point cbindgen at the FFI module root; it follows the `pub mod`
    // declarations to the submodules itself. (Adding the submodules explicitly
    // here would double-parse and emit duplicate declarations.)
    let ffi_root = crate_path.join("src").join("ffi").join("mod.rs");

    let config = cbindgen::Config::from_root_or_default(crate_path);
    let builder = cbindgen::Builder::new()
        .with_config(config)
        .with_src(ffi_root);

    // cbindgen reports some failures by panicking rather than returning Err, so
    // isolate it: a header-generation problem must not fail the build (the
    // library artifact is still valid). Surface it as a warning instead.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builder.generate()));
    match result {
        Ok(Ok(bindings)) => {
            bindings.write_to_file(&out_file);
            // xtask stages this header for Go builds from a repository checkout.
            // Registry builds must only write into OUT_DIR, not their sources.
            if crate_path.join("../../proto/encore").is_dir()
                && crate_path.join("../../Cargo.toml").is_file()
            {
                let include = crate_path.join("include");
                if let Err(err) = std::fs::create_dir_all(&include)
                    .and_then(|()| replace(&out_file, &include.join("encore_sdk_core.h")))
                {
                    println!("cargo:warning=encore-sdk-core: unable to stage C header: {err}");
                }
            }
        }
        Ok(Err(err)) => {
            println!("cargo:warning=encore-sdk-core: cbindgen failed to generate header: {err}");
        }
        Err(_) => {
            println!("cargo:warning=encore-sdk-core: cbindgen panicked while generating header");
        }
    }
}

/// Replaces `dest` with a copy of `src` in one step, by renaming a copy over
/// it: xtask builds this crate in several target directories side by side,
/// and one may be staging the header for the Go SDK as another writes it.
#[cfg(feature = "ffi")]
fn replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    let mut temp = dest.as_os_str().to_os_string();
    temp.push(format!(".{}.tmp", std::process::id()));
    let temp = PathBuf::from(temp);
    std::fs::copy(src, &temp)
        .and_then(|_| std::fs::rename(&temp, dest))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

fn workspace_dir() -> PathBuf {
    let output = std::process::Command::new(env!("CARGO"))
        .arg("locate-project")
        .arg("--workspace")
        .arg("--message-format=plain")
        .output()
        .unwrap()
        .stdout;

    let cargo_toml_file = Path::new(std::str::from_utf8(&output).unwrap().trim());
    cargo_toml_file.parent().unwrap().to_path_buf()
}

#[cfg(feature = "ffi")]
use std::env;
