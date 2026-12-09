//! Supply Python native libraries without changing Python's module search path.

use std::collections::BTreeMap;

pub(crate) fn configure_python_runtime(env: &mut BTreeMap<String, String>) {
    if !env
        .get("ENCORE_PYTHON_RUNTIME_LIB")
        .is_some_and(|p| !p.is_empty())
        && let Some(path) = encore_lib::devenv::var("ENCORE_PYTHON_RUNTIME_LIB")
    {
        env.insert(
            "ENCORE_PYTHON_RUNTIME_LIB".to_string(),
            path.to_string_lossy().into_owned(),
        );
    }
    if env
        .get("ENCORE_PYTHON_RUNTIME_DIR")
        .is_some_and(|p| !p.is_empty())
    {
        return;
    }
    // A gateway program loads the runtime's gateway variant, which a
    // component keeps apart from the plain runtime.
    let gateway = env
        .get("ENCORE_GATEWAY_LISTEN")
        .is_some_and(|v| !v.is_empty());
    let directory = env
        .get("ENCORE_RUNTIMES_PATH")
        .filter(|p| !p.is_empty())
        .map(|p| Ok(std::path::Path::new(p).join("python")))
        .unwrap_or_else(|| match gateway {
            true => encore_lib::toolchain::python_gateway_runtime_dir(),
            false => encore_lib::toolchain::python_runtime_dir(),
        });
    if let Ok(path) = directory {
        env.insert(
            "ENCORE_PYTHON_RUNTIME_DIR".to_string(),
            path.to_string_lossy().into_owned(),
        );
    }
}
