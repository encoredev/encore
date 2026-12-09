//! The entry Encore generates for a TypeScript framework service (parser
//! ADR 0010), written where `encore run` and `encore build` take it from.

use std::path::{Path, PathBuf};

use anyhow::Context;
use encore_parser::ts_entry::{ENTRY_DIR, ENTRY_FILE, generated_entry};

/// Writes the entry Encore generates for the TypeScript service `svc`, whose
/// parsed API is `api`, into `<node_modules>/.encore/<service>/entry.ts` of
/// the `node_modules` nearest its root, and returns its path; `None` when it
/// gets none. Nothing is written into the app's sources.
///
/// Blocking: writes a file.
pub(crate) fn write_entry(
    svc: &encore_parser::ir::Service,
    api: Option<&encore_parser::ir::ServiceApi>,
    domains: &[encore_parser::ir::Domain],
) -> anyhow::Result<Option<PathBuf>> {
    let Some(api) = api else {
        return Ok(None);
    };
    let root = Path::new(&svc.root_dir);
    // Whether it gets one at all, before looking for where it goes.
    if generated_entry(svc, api, domains, &svc.root_dir).is_none() {
        return Ok(None);
    }
    let node_modules = nearest_node_modules(root).with_context(|| {
        format!(
            "no node_modules directory found at or above {}: install the service's dependencies \
             (including @encore.dev/framework)",
            root.display()
        )
    })?;
    let mut svc_components = Path::new(&svc.name).components();
    anyhow::ensure!(
        matches!(
            (svc_components.next(), svc_components.next()),
            (Some(std::path::Component::Normal(_)), None)
        ),
        "invalid service name for generated entrypoint: {:?}",
        svc.name
    );
    let dir = node_modules.join(ENTRY_DIR).join(&svc.name);
    let source = match generated_entry(svc, api, domains, &dir.to_string_lossy()) {
        Some(Ok(source)) => source,
        Some(Err(err)) => anyhow::bail!(
            "failed to generate entrypoint for service {}: {err}",
            svc.name
        ),
        None => return Ok(None),
    };
    std::fs::create_dir_all(&dir)?;
    let entry = dir.join(ENTRY_FILE);
    write_if_changed(&entry, &source)?;
    Ok(Some(entry))
}

/// Writes `contents` to `path` unless it already holds them, so a rebuild
/// sees no change it did not make.
fn write_if_changed(path: &Path, contents: &str) -> std::io::Result<()> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to write path containing `..`: {}", path.display()),
        ));
    }
    if std::fs::read_to_string(path).ok().as_deref() == Some(contents) {
        return Ok(());
    }
    std::fs::write(path, contents)
}

/// The `node_modules` directory at or above `dir`, nearest first.
fn nearest_node_modules(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|d| d.join("node_modules"))
        .find(|d| d.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_node_modules_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path();
        std::fs::create_dir_all(app.join("node_modules")).unwrap();
        std::fs::create_dir_all(app.join("users/src")).unwrap();
        assert_eq!(
            nearest_node_modules(&app.join("users/src")),
            Some(app.join("node_modules"))
        );
        std::fs::create_dir_all(app.join("users/node_modules")).unwrap();
        assert_eq!(
            nearest_node_modules(&app.join("users")),
            Some(app.join("users/node_modules"))
        );
    }
}
