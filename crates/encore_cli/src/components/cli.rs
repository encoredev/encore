//! `encore component`: list, install and remove the optional parts of Encore.
//!
//! `ls`, `add`, `rm` and `prune` are clients of the daemon's `Components`
//! service, so an install shows in every client and is never done twice at
//! once. `path` reads the store directly: a script asking where a component
//! is shouldn't need a daemon.
//!
//! A machine without network access gets its components by a copy of a
//! store (`encore component path`, `ENCORE_COMPONENTS_DIR`), a mirror
//! (`components.url`), or an installation's own `components/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use clap::Subcommand;
use encore_daemon_api as v3;
use encore_lib::components::{Entry, Manifest, Platform, Spec, Store};

use super::view::short_version;
use super::{Installer, human_size};
use crate::{daemon_api, print_table, runtime, said};

#[derive(Subcommand)]
pub enum ComponentCommands {
    /// List components
    ///
    /// Lists components used by this version of Encore and any installed
    /// versions, including sizes and status. Inside an app, marks components
    /// needed by the app.
    #[command(alias = "ls")]
    List {
        /// Filter components by name prefix (for example `runtime`, `postgres`)
        prefix: Option<String>,
        /// List components for a target platform (for example `linux/amd64`)
        #[arg(long)]
        platform: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Install components
    ///
    /// Installs the specified components, each with an optional `@version`
    /// (for example `postgres/postgis` or `postgres@19beta4-700e94a36600`).
    /// With no names inside an app, installs all components the app needs.
    /// Installing an extension also installs its parent component.
    #[command(alias = "install")]
    Add {
        names: Vec<String>,
        /// Install components for a target platform (for example `linux/amd64`)
        #[arg(long)]
        platform: Option<String>,
    },
    /// Remove installed components
    ///
    /// Removes all installed versions of each named component, or a specific
    /// version with `@version`. A prefix matches everything under it (for
    /// example `encore component remove runtime` removes all runtimes). Postgres
    /// builds used by a database cluster are kept unless `--force` is passed.
    #[command(visible_alias = "rm")]
    Remove {
        #[arg(required = true)]
        names: Vec<String>,
        /// Remove components only for this platform (for example `linux/amd64`)
        #[arg(long)]
        platform: Option<String>,
        /// Remove a Postgres build even if a database cluster uses it
        #[arg(long)]
        force: bool,
    },
    /// Remove unused components
    ///
    /// Removes installed component versions that are not used by this version
    /// of Encore, not used by any database cluster, and unused for
    /// `components.keep-unused-days` (30 days by default).
    Prune {
        /// Show what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,
        /// Remove all unused components regardless of when they were last used
        #[arg(long)]
        all: bool,
    },
    /// Print the installation path of a component
    ///
    /// With no name, prints the component store directory. For
    /// `browser/chromium`, prints the path to its executable.
    Path {
        name: Option<String>,
        /// Target platform (for example `linux/amd64`)
        #[arg(long)]
        platform: Option<String>,
        /// Install the component first if it is not installed
        #[arg(long)]
        install: bool,
    },
    /// Install the current Encore version of any outdated components
    #[command(hide = true)]
    Refresh,
}

pub fn run(cmd: ComponentCommands) -> anyhow::Result<()> {
    match cmd {
        ComponentCommands::List {
            prefix,
            platform,
            json,
        } => ls(prefix, platform, json),
        ComponentCommands::Add { names, platform } => add(names, platform),
        ComponentCommands::Remove {
            names,
            platform,
            force,
        } => rm(names, platform, force),
        ComponentCommands::Prune { dry_run, all } => prune(dry_run, all),
        ComponentCommands::Path {
            name,
            platform,
            install,
        } => path(name, platform, install),
        ComponentCommands::Refresh => refresh(),
    }
}

/// The app the working directory is in, if it is in one.
fn current_app() -> Option<buffa::MessageField<v3::WorkspaceRef>> {
    let root = crate::find_app_root().ok()?;
    Some(crate::workspace(&root, None))
}

fn ls(prefix: Option<String>, platform: Option<String>, json: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let listed = api
            .components
            .list(v3::ListComponentsRequest {
                prefix: prefix.unwrap_or_default(),
                platform: platform.unwrap_or_default(),
                workspace: current_app().unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?
            .into_owned();
        if json {
            println!("{}", serde_json::to_string_pretty(&listed)?);
            return Ok(());
        }
        let rows = listed
            .components
            .iter()
            .map(|c| {
                vec![
                    c.name.clone(),
                    display_version(c),
                    size_or_dash(c.download_size),
                    if c.installed {
                        human_size(c.disk_size)
                    } else {
                        "—".into()
                    },
                    status(c),
                ]
            })
            .collect();
        print_table(
            &["COMPONENT", "VERSION", "DOWNLOAD", "ON DISK", "STATUS"],
            rows,
        );
        let total: u64 = listed
            .components
            .iter()
            .filter(|c| c.installed && !c.system)
            .map(|c| c.disk_size)
            .sum();
        println!();
        println!("Store: {} ({})", listed.store, human_size(total));
        if !listed.auto_install {
            println!(
                "Automatic component installation is disabled (components.auto-install is \
                 false). Install components with `encore component add`."
            );
        }
        Ok(())
    })
}

fn display_version(c: &v3::Component) -> String {
    let mut version = short_version(&c.version);
    if !c.extends.is_empty() {
        version.push_str(&format!(" (for {})", short_version(&c.extends)));
    }
    version
}

fn size_or_dash(bytes: u64) -> String {
    if bytes == 0 {
        "—".into()
    } else {
        human_size(bytes)
    }
}

fn status(c: &v3::Component) -> String {
    let mut parts = Vec::new();
    if let Some(d) = c.downloading.as_option() {
        let pct = (d.done * 100).checked_div(d.total).unwrap_or(0);
        parts.push(format!("downloading {pct}%"));
    } else if c.local {
        // A development build's own, or one an older release bundled.
        parts.push(if c.version == encore_lib::components::DEV_VERSION {
            "from checkout".to_string()
        } else {
            "bundled with Encore".to_string()
        });
    } else if c.installed {
        parts.push(if c.system {
            "installed with Encore".to_string()
        } else {
            "installed".to_string()
        });
    } else {
        parts.push("available".to_string());
    }
    if !c.current {
        parts.push("not used by this version of Encore".into());
    } else if c.version == encore_lib::components::DEV_VERSION && !c.local {
        // Nothing is published for a development build to install.
        parts[0] = "not built in checkout".into();
    }
    if !c.used_by.is_empty() {
        let n = c.used_by.len();
        parts.push(format!(
            "{n} cluster{} using it",
            if n == 1 { "" } else { "s" }
        ));
    }
    if c.needed {
        parts.push("needed by this app".into());
    }
    parts.join(" · ")
}

fn add(names: Vec<String>, platform: Option<String>) -> anyhow::Result<()> {
    let workspace = if names.is_empty() {
        current_app().ok_or_else(|| {
            anyhow!(
                "specify components to install, or run inside an Encore app to install what it \
                 needs"
            )
        })?
    } else {
        Default::default()
    };
    let socket_path = crate::daemon::default_socket_path()?;
    let failed = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut stream = api
            .components
            .install(v3::InstallComponentsRequest {
                names,
                platform: platform.unwrap_or_default(),
                workspace,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        show_installs(&mut stream).await
    })?;
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Prints an install's events as they come; returns how many failed.
async fn show_installs<B, V>(
    stream: &mut connectrpc::client::ServerStream<B, V>,
) -> anyhow::Result<usize>
where
    B: hyper::body::Body<Data = bytes::Bytes> + Unpin,
    B::Error: std::fmt::Display,
    V: buffa::view::MessageView<'static, Owned = v3::ComponentEvent> + Send,
{
    let mut view = super::view::DownloadsView::stderr();
    let mut any = false;
    let mut failed = 0;
    while let Some(event) = stream.message().await.map_err(said)? {
        let outcome = view.show(&event.to_owned_message());
        any |= outcome.installed + outcome.failed > 0;
        failed += outcome.failed;
    }
    view.clear();
    if !any {
        eprintln!("Nothing to install.");
    }
    Ok(failed)
}

fn refresh() -> anyhow::Result<()> {
    let outdated = super::manage::outdated(&Installer::global());
    if outdated.is_empty() {
        return Ok(());
    }
    let mut by_platform: BTreeMap<Platform, Vec<String>> = BTreeMap::new();
    for (name, platform) in outdated {
        by_platform.entry(platform).or_default().push(name);
    }
    let socket_path = crate::daemon::default_socket_path()?;
    let failed = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let mut failed = 0;
        for (platform, names) in by_platform {
            let mut stream = api
                .components
                .install(v3::InstallComponentsRequest {
                    names,
                    platform: platform.to_string(),
                    ..Default::default()
                })
                .await
                .map_err(said)?;
            failed += show_installs(&mut stream).await?;
        }
        anyhow::Ok(failed)
    })?;
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

fn rm(names: Vec<String>, platform: Option<String>, force: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let removed = api
            .components
            .remove(v3::RemoveComponentsRequest {
                names,
                platform: platform.unwrap_or_default(),
                force,
                ..Default::default()
            })
            .await
            .map_err(said)?
            .into_owned();
        for c in &removed.removed {
            println!(
                "Removed {} {} ({})",
                c.name,
                short_version(&c.version),
                c.platform
            );
        }
        for r in &removed.refused {
            let c = r.component.as_option().cloned().unwrap_or_default();
            eprintln!(
                "Kept {} {}: {}",
                c.name,
                short_version(&c.version),
                r.reason
            );
        }
        if removed.removed.is_empty() && removed.refused.is_empty() {
            println!("No matching installed components.");
        }
        if !removed.refused.is_empty() {
            std::process::exit(1);
        }
        Ok(())
    })
}

fn prune(dry_run: bool, all: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let pruned = api
            .components
            .prune(v3::PruneComponentsRequest {
                dry_run,
                ignore_last_used: all,
                ..Default::default()
            })
            .await
            .map_err(said)?
            .into_owned();
        let verb = if dry_run { "Would remove" } else { "Removed" };
        for c in &pruned.removed {
            println!(
                "{verb} {} {} ({})",
                c.name,
                short_version(&c.version),
                c.platform
            );
        }
        if pruned.removed.is_empty() {
            println!("Nothing to prune.");
        } else {
            println!(
                "{} {}.",
                if dry_run { "Would free" } else { "Freed" },
                human_size(pruned.freed)
            );
        }
        Ok(())
    })
}

fn parse_platform(platform: Option<&str>) -> anyhow::Result<Platform> {
    match platform {
        None | Some("") => Ok(Platform::host()),
        Some(p) => Ok(p.parse()?),
    }
}

fn path(name: Option<String>, platform: Option<String>, install: bool) -> anyhow::Result<()> {
    let Some(name) = name else {
        let store = Store::user()
            .ok_or_else(|| anyhow!("could not determine component store directory"))?;
        println!("{}", store.root().display());
        return Ok(());
    };
    let platform = parse_platform(platform.as_deref())?;
    let spec: Spec = name.parse()?;
    let manifest = Manifest::current();
    let entry = match &spec.version {
        Some(v) => manifest.find(&spec.name, v),
        None => manifest.get(&spec.name),
    }
    .ok_or_else(|| anyhow!("unknown component {name:?}"))?
    .clone();

    let installer = Installer::global();
    let dir = match installer.installed(&entry, platform) {
        Some(installed) => installed.dir,
        None if install => {
            let socket_path = crate::daemon::default_socket_path()?;
            runtime()?.block_on(async {
                let api = daemon_api(&socket_path).await?;
                let mut stream = api
                    .components
                    .install(v3::InstallComponentsRequest {
                        names: vec![name.clone()],
                        platform: platform.to_string(),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?;
                if show_installs(&mut stream).await? > 0 {
                    std::process::exit(1);
                }
                anyhow::Ok(())
            })?;
            installer
                .installed(&entry, platform)
                .ok_or_else(|| anyhow!("{name} was installed, but could not be found"))?
                .dir
        }
        None => bail!(
            "{name} is not installed; install it with `encore component add {name}` or pass \
             `--install`"
        ),
    };
    println!(
        "{}",
        executable_in(&entry, &dir, platform)
            .unwrap_or(dir)
            .display()
    );
    Ok(())
}

/// The executable of a component that is one program: a browser's.
pub fn executable_in(entry: &Entry, dir: &Path, platform: Platform) -> Option<PathBuf> {
    if !entry.name.as_str().starts_with("browser/") {
        return None;
    }
    let exe = match platform.os {
        encore_lib::components::platform::Os::Windows => "chrome-headless-shell.exe",
        _ => "chrome-headless-shell",
    };
    Some(dir.join(exe))
}

/// Runs `work`, a request to the daemon that may wait on components, showing
/// on stderr every download the daemon makes meanwhile: what a command that
/// looks hung while a runtime downloads shows instead. A daemon too old to
/// stream them shows nothing, and `work` runs all the same.
pub(crate) async fn showing_downloads<T>(
    api: &crate::daemon::api::Client,
    work: impl std::future::Future<Output = T>,
) -> T {
    let Ok(mut stream) = api
        .components
        .watch(v3::WatchComponentsRequest::default())
        .await
    else {
        return work.await;
    };
    let mut view = super::view::DownloadsView::stderr();
    tokio::pin!(work);
    let result = loop {
        tokio::select! {
            result = &mut work => break result,
            event = stream.message() => match event {
                Ok(Some(event)) => {
                    view.show(&event.to_owned_message());
                }
                // The stream ended or failed: the work goes on unshown.
                _ => break work.await,
            },
        }
    };
    view.clear();
    result
}
