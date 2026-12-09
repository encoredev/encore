extern crate napi_build;

fn main() -> std::io::Result<()> {
    // Packaging writes fresh type definitions into a temporary staging directory.
    println!("cargo:rerun-if-env-changed=TYPE_DEF_TMP_PATH");
    println!("cargo:rerun-if-env-changed=ENCORE_VERSION");
    napi_build::setup();
    Ok(())
}
