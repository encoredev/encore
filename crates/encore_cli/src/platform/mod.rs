//! `encore platform` — the commands that need an Encore Cloud account.
//!
//! Everything here acts on the relationship between a directory and a cloud
//! app, which is why it sits apart from `encore app`: those commands act on a
//! directory, and work with no account at all.

pub mod kubernetes;
pub mod link;
pub mod logs;

mod github;
mod prompt;
pub(crate) mod remote;

use clap::Subcommand;

/// The `encore platform` subcommands.
///
/// Declared in alphabetical order because clap lists them in declaration order,
/// so this is what `encore platform --help` shows. Keep new ones in place rather
/// than appending them.
#[derive(Subcommand)]
pub enum PlatformCommands {
    /// Manage Kubernetes clusters
    ///
    /// Access goes through the Encore Platform's cluster proxy using your Encore
    /// permissions, so no cluster credentials are stored locally.
    #[command(visible_alias = "k8s")]
    Kubernetes {
        #[command(subcommand)]
        command: kubernetes::KubernetesCommands,
    },

    /// Connect this app to the Encore Platform
    ///
    /// Saves the app ID in `encore.app.json` and configures the `encore` git remote
    /// for push-to-deploy. Pass `--new` to create a new app.
    Link(link::Link),
}

/// Runs an `encore platform` subcommand.
pub fn run(cmd: PlatformCommands) -> anyhow::Result<()> {
    match cmd {
        PlatformCommands::Kubernetes { command } => kubernetes::run(command),
        PlatformCommands::Link(args) => link::run(args),
    }
}
