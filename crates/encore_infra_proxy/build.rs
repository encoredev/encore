//! On musl, gives the linker an empty `libdl`. `libloading`, which PgDog's
//! plugin support uses, links `dl` on Linux, but musl keeps `dlopen` in libc
//! and ships `libdl.a` only as an empty archive, one Rust's bundled musl
//! leaves out.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("musl") {
        return;
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    // An ar archive with no members.
    std::fs::write(out.join("libdl.a"), b"!<arch>\n").expect("writing libdl.a");
    println!("cargo:rustc-link-search=native={}", out.display());
}
