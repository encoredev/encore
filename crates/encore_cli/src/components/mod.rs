//! Components: the optional parts of Encore, installed apart from the CLI
//! when they are needed or asked for. What they are and where they live is
//! `encore_lib::components`; this installs them.

pub mod cli;
mod delta;
pub mod feed;
pub mod install;
pub mod manage;
pub mod runtimes;
pub mod view;

pub use install::{Download, Event, InstallError, Installer, human_size};

/// What a daemon does about components as it starts, in the background:
/// installs the new version of each component an upgrade of Encore left at
/// an older one (`brew upgrade` included), when components may be installed
/// without asking, so that nothing waits on it later; and prunes the store,
/// at most once a day.
pub fn maintain(installer: std::sync::Arc<Installer>) {
    tokio::spawn(async move {
        let outdated = {
            let installer = installer.clone();
            tokio::task::spawn_blocking(move || manage::outdated(&installer))
                .await
                .unwrap_or_default()
        };
        for (name, platform) in outdated {
            installer.prefetch(&name, platform);
        }
        let Some(store) = installer.store().cloned() else {
            return;
        };
        let manifest = installer.manifest().clone();
        let _ = tokio::task::spawn_blocking(move || {
            if manage::prune_due(&store) {
                let (removed, freed) =
                    manage::prune(&store, &manifest, Some(manage::keep_unused()), false);
                if !removed.is_empty() {
                    tracing::info!(
                        removed = removed.len(),
                        freed,
                        "pruned components nothing needs"
                    );
                }
            }
        })
        .await;
    });
}
