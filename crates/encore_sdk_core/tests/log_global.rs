//! A runtime leaves the `log` global logger to the app.

use encore_sdk_core::log::LogFromRust as _;

struct Nop;

impl log::Log for Nop {
    fn enabled(&self, _: &log::Metadata) -> bool {
        false
    }
    fn log(&self, _: &log::Record) {}
    fn flush(&self) {}
}

#[test]
fn runtime_leaves_the_log_global_unset() {
    let _rt = encore_sdk_core::Runtime::builder()
        .with_runtime_config(Default::default())
        .build()
        .unwrap();
    log::set_logger(&Nop).expect("the runtime claimed the log global");
    // Request handling logs through the root logger.
    encore_sdk_core::log::root().info("after the app's logger", None);
}
