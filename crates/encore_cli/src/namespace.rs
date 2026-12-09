//! `encore namespace`: the app's infra namespaces — what its local data is
//! divided by — and forking, emptying and deleting one.

use std::time::Duration;

use clap::Subcommand;
use encore_daemon_api as v3;

use crate::daemon::namespaces::Forked;
use crate::{api_error, daemon_api, find_app_root, print_table, runtime, said, workspace};

#[derive(Subcommand)]
pub enum NamespaceCommands {
    /// List infra namespaces
    ///
    /// Lists the app's infra namespaces, their parent namespaces, and the
    /// workspaces using them. Namespaces with no workspaces are left behind by
    /// removed worktrees and can be deleted.
    #[command(alias = "ls")]
    List,
    /// Fork an infra namespace
    ///
    /// Creates a namespace as a fork of another, copying its Postgres
    /// databases, Redis data, and objects using copy-on-write storage.
    /// Pub/Sub messages are not copied.
    ///
    /// New namespaces are automatically forked from `default` on first use;
    /// this command re-forks a namespace from any parent. Any running app
    /// session using the target namespace is stopped first. Requires the
    /// native Postgres driver.
    Fork {
        /// Parent namespace to fork from (for example, `default`)
        parent: String,
        /// Target namespace to fork into (defaults to this workspace's namespace)
        namespace: Option<String>,
        /// Overwrite an existing namespace and discard its current data
        #[arg(long)]
        replace: bool,
    },
    /// Empty an infra namespace
    ///
    /// Removes all data from a namespace (databases, Redis data, objects, and
    /// Pub/Sub messages) and keeps it empty rather than re-forking on next use.
    /// Any running app session using the namespace is stopped first.
    Empty {
        /// Namespace to empty (defaults to this workspace's namespace)
        namespace: Option<String>,
    },
    /// Delete an infra namespace
    ///
    /// Deletes a namespace and all of its data. Existing forks keep their data.
    /// If used again later, it is recreated as a fresh fork of `default`.
    Delete {
        /// Namespace to delete
        namespace: String,
    },
}

pub fn run(cmd: NamespaceCommands) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let namespaces = &api.namespaces;
        match cmd {
            NamespaceCommands::List => {
                let listed = namespaces
                    .list(v3::ListNamespacesRequest {
                        workspace: workspace(&app_root, None),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| api_error("Namespaces.List", err))?
                    .into_owned()
                    .namespaces;
                if listed.is_empty() {
                    println!("this application has no infra namespaces yet");
                    return Ok(());
                }
                let forked = |unix_ms: u64| match unix_ms {
                    0 => "-".to_string(),
                    ms => chrono::DateTime::from_timestamp_millis(ms as i64)
                        .map(|at| {
                            at.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_default(),
                };
                let rows = listed
                    .iter()
                    .map(|ns| {
                        let mut workspaces = ns.workspaces.join(", ");
                        if workspaces.is_empty() {
                            workspaces = "-".into();
                        }
                        vec![
                            ns.name.clone(),
                            if ns.parent.is_empty() {
                                "-".into()
                            } else {
                                ns.parent.clone()
                            },
                            forked(ns.forked_unix_ms),
                            workspaces,
                            if ns.open { "open" } else { "-" }.into(),
                        ]
                    })
                    .collect();
                print_table(&["NAME", "PARENT", "FORKED", "WORKSPACES", "SESSION"], rows);
            }
            NamespaceCommands::Fork {
                parent,
                namespace,
                replace,
            } => {
                let forked = namespaces
                    .fork(v3::ForkNamespaceRequest {
                        workspace: workspace(&app_root, namespace),
                        parent,
                        replace,
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                stopped(&forked.stopped_sessions);
                let summary = Forked {
                    parent: forked.parent,
                    postgres: forked.postgres,
                    clickhouse: forked.clickhouse,
                    redis: forked.redis,
                    buckets: forked.buckets as usize,
                    took: Duration::from_millis(forked.took_ms),
                };
                println!("Infra namespace `{}` {summary}", forked.namespace);
            }
            NamespaceCommands::Empty { namespace } => {
                let emptied = namespaces
                    .empty(v3::EmptyNamespaceRequest {
                        workspace: workspace(&app_root, namespace),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?
                    .into_owned();
                stopped(&emptied.stopped_sessions);
                println!("Infra namespace `{}` is empty", emptied.namespace);
            }
            NamespaceCommands::Delete { namespace } => {
                namespaces
                    .delete(v3::DeleteNamespaceRequest {
                        workspace: workspace(&app_root, Some(namespace.clone())),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?;
                println!("Deleted infra namespace `{namespace}`");
            }
        }
        anyhow::Ok(())
    })
}

/// Says which sessions were stopped to change the namespace's data.
fn stopped(sessions: &[String]) {
    if !sessions.is_empty() {
        let noun = if sessions.len() == 1 {
            "session"
        } else {
            "sessions"
        };
        println!(
            "Stopped {noun} {}; the next command that needs the app will restart it",
            sessions.join(", ")
        );
    }
}
