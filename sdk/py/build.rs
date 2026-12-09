fn main() {
    // Its one input is the target, which Cargo builds apart anyway. With none
    // named, Cargo would rerun this whenever a file of the crate had a newer
    // modification time, as all have after a fresh checkout, and rebuild the
    // runtime.
    println!("cargo:rerun-if-env-changed=PYO3_CONFIG_FILE");
    pyo3_build_config::add_extension_module_link_args();
}
