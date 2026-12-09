//! Where a run's services' compiled binaries are kept.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The directory a run's services' compiled binaries are built into and run
/// from: under the user's cache directory, beside those of the app root's
/// other runs, and its own. A run started while another of the same root is
/// up — `encore check` beside `encore run` — never clears the other's
/// binaries, or builds onto the one a service of it is running. Removed when
/// the run is dropped.
pub(super) struct BinRoot {
    dir: tempfile::TempDir,
}

/// The bin roots of this daemon's runs that are not yet dropped: what
/// [`BinRoot::clear_others`] leaves be. Only this daemon builds under its
/// cache directory.
fn live() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    static LIVE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    LIVE.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl BinRoot {
    /// A new bin root for a run of the app at `app_root`, under `cache`.
    pub(super) fn new(cache: &Path, app_root: &Path, mode: super::super::Mode) -> Option<Self> {
        let parent = app_dir(cache, app_root, mode);
        // Made and counted live under one lock, so that another run's
        // clearing never sees it as left behind.
        let mut live = live();
        std::fs::create_dir_all(&parent).ok()?;
        let dir = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&parent)
            .ok()?;
        live.insert(dir.path().to_path_buf());
        Some(Self { dir })
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Removes what the app root's runs that are gone left beside this one:
    /// a run that ended without being dropped (the daemon was stopped) leaves
    /// its own, and a binary still running when its run was dropped can be
    /// in the way of removing it (Windows).
    pub(super) fn clear_others(&self) {
        let Some(parent) = self.path().parent() else {
            return;
        };
        let live = live();
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if live.contains(&path) {
                continue;
            }
            let removed = match entry.file_type() {
                Ok(typ) if typ.is_dir() => std::fs::remove_dir_all(&path),
                _ => std::fs::remove_file(&path),
            };
            match removed {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(dir = %path.display(), "could not remove old service binaries: {err}")
                }
            }
        }
    }
}

impl Drop for BinRoot {
    fn drop(&mut self) {
        live().remove(self.dir.path());
    }
}

/// Where the runs of the app at `app_root` keep their binaries: keyed by the
/// app root so two apps (or two checkouts of one) never share a directory,
/// and test sessions apart from runs.
fn app_dir(cache: &Path, app_root: &Path, mode: super::super::Mode) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    app_root.hash(&mut hasher);
    if mode.is_test() {
        mode.hash(&mut hasher);
    }
    cache.join("run").join(format!("{:016x}", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::super::super::Mode;
    use super::*;

    /// A service binary built into `root`, as a run builds one.
    fn build(root: &BinRoot) -> PathBuf {
        let dir = root.path().join("api");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("service-1");
        std::fs::write(&bin, "binary").unwrap();
        bin
    }

    #[test]
    fn a_run_beside_another_keeps_off_its_binaries() {
        let cache = tempfile::tempdir().unwrap();
        let app_root = Path::new("/src/shop");
        let running = BinRoot::new(cache.path(), app_root, Mode::Run).unwrap();
        running.clear_others();
        let bin = build(&running);

        // `encore check` while `encore run` is up: a run of the same root.
        let check = BinRoot::new(cache.path(), app_root, Mode::Run).unwrap();
        check.clear_others();
        assert_ne!(check.path(), running.path());
        assert_eq!(std::fs::read_to_string(&bin).unwrap(), "binary");
        let built = build(&check);
        assert_ne!(built, bin);

        // A run's binaries go with it.
        drop(check);
        assert!(!built.exists());
        assert!(bin.exists());
    }

    #[test]
    fn what_a_run_that_is_gone_left_is_cleared() {
        let cache = tempfile::tempdir().unwrap();
        let app_root = Path::new("/src/shop");
        // Left by a daemon that ended without dropping its runs.
        let left = app_dir(cache.path(), app_root, Mode::Run).join("run-gone/api");
        std::fs::create_dir_all(&left).unwrap();

        let run = BinRoot::new(cache.path(), app_root, Mode::Run).unwrap();
        run.clear_others();
        assert!(!left.exists());
        assert!(run.path().is_dir());
    }
}
