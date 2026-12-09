//! Regenerates `include/encore_sdk_core_gateway.h` from the C ABI in
//! src/ffi.rs, as the SDK core's build regenerates its own header.

#[cfg(feature = "ffi")]
use std::path::{Path, PathBuf};

fn main() {
    // The inputs Cargo reruns this for. With none named, it would rerun
    // whenever a file of the crate had a newer modification time, as all have
    // after a fresh checkout, and every gateway runtime would rebuild: with
    // `ffi`, the C ABI's sources, which CI names by their hash (`header`).
    println!("cargo:rerun-if-env-changed=ENCORE_SDK_GATEWAY_FFI_HASH");
    #[cfg(feature = "ffi")]
    header();
}

#[cfg(feature = "ffi")]
fn header() {
    // Regenerate when the C ABI or the cbindgen config change: by their hash
    // when one is given (`main` names it), else by modification time.
    let content_tracking =
        std::env::var("ENCORE_SDK_GATEWAY_FFI_HASH").is_ok_and(|hash| !hash.is_empty());
    if !content_tracking {
        println!("cargo:rerun-if-changed=src/ffi.rs");
        println!("cargo:rerun-if-changed=cbindgen.toml");
    }

    let crate_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let out_file = out_dir.join("encore_sdk_core_gateway.h");

    // Only the C ABI's module: the rest of the crate is no part of it.
    let config = cbindgen::Config::from_root_or_default(&crate_dir);
    let builder = cbindgen::Builder::new()
        .with_config(config)
        .with_src(crate_dir.join("src").join("ffi.rs"));
    // cbindgen reports some failures by panicking; a header problem must not
    // fail the library's build.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builder.generate())) {
        Ok(Ok(bindings)) => {
            bindings.write_to_file(&out_file);
            stage(&crate_dir, &out_file);
        }
        Ok(Err(err)) => println!("cargo:warning=cbindgen failed to generate the header: {err}"),
        Err(_) => println!("cargo:warning=cbindgen panicked while generating the header"),
    }
}

#[cfg(feature = "ffi")]
/// Copies the header into the crate's `include/`, which xtask stages for
/// the Go SDK, when building from the repository. A build from the registry
/// writes only into `OUT_DIR`, not its sources.
fn stage(crate_dir: &Path, header: &Path) {
    if !(crate_dir.join("../../proto/encore").is_dir()
        && crate_dir.join("../../Cargo.toml").is_file())
    {
        return;
    }
    let include = crate_dir.join("include");
    if let Err(err) = std::fs::create_dir_all(&include)
        .and_then(|()| replace(header, &include.join("encore_sdk_core_gateway.h")))
    {
        println!("cargo:warning=unable to stage the C header: {err}");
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
