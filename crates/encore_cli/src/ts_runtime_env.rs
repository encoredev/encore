//! Tell the TypeScript SDK where Encore's native Node.js addons are, as
//! `encore run` does, for the commands `encore test` and `encore exec` start:
//! the runtime, `@encore.dev/framework`'s module, and the runtime's gateway variant,
//! which only a gateway program (`ENCORE_GATEWAY_LISTEN` set) loads.

use std::collections::BTreeMap;

use encore_lib::toolchain::{ts_api_runtime_path, ts_gateway_runtime_path, ts_runtime_path};

pub(crate) fn configure_ts_runtime(env: &mut BTreeMap<String, String>) {
    for (key, path) in [
        ("ENCORE_RUNTIME_LIB", ts_runtime_path()),
        ("ENCORE_API_RUNTIME_LIB", ts_api_runtime_path()),
        ("ENCORE_GATEWAY_RUNTIME_LIB", ts_gateway_runtime_path()),
    ] {
        if env.get(key).is_some_and(|p| !p.is_empty()) {
            continue;
        }
        if let Ok(path) = path {
            env.insert(key.to_string(), path.to_string_lossy().into_owned());
        }
    }
}
