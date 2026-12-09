//! The CLI's connection to the daemon: started if it isn't running, and
//! restarted on this CLI if it isn't the daemon this CLI would start — another
//! release, another build, or another account or other local state (see
//! [`identity`]).
//!
//! A daemon is used only once it has said which it is: one that doesn't may
//! be on another account or other local state. A restart stops everything the
//! daemon runs, so a daemon is restarted only once it has also said it runs
//! nothing. One that runs something is left as it is, with a word on how to
//! restart it once that suits.

use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use encore_daemon_api as v3;

use crate::daemon::api;
use crate::daemon::identity::{self, Identity, Reason, Verdict};

/// How long the daemon has to say which it is. It answers from memory, so one
/// that takes longer is stuck. It is asked twice before the CLI gives up.
const ANSWER_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(5)
};

/// How long a restarted daemon has to take over from the one it replaces.
const RESTART_TIMEOUT: Duration = Duration::from_secs(15);

/// How long to wait for another CLI to finish starting the daemon.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// The daemon's API, with the daemon started, or restarted on this CLI, first
/// if need be.
pub(crate) async fn connect(socket_path: &Path) -> anyhow::Result<api::Client> {
    // The daemon running is nearly always the one to use, and finding that out
    // takes no lock, so commands started together don't wait on each other.
    if let Found::Use(api) = find(socket_path).await? {
        return Ok(*api);
    }
    // Starting or restarting it is one CLI's at a time. Another may have done
    // it while this one waited, so it looks again.
    let _lock = lock(socket_path).await;
    match find(socket_path).await? {
        Found::Use(api) => Ok(*api),
        Found::None => {
            crate::start_daemon_in_background(socket_path)?;
            crate::daemon::connect(socket_path)
                .await
                .context("connect to daemon after starting it")?;
            Ok(api::connect(socket_path))
        }
        Found::Restart(why) => {
            eprintln!("encore: {why}; restarting it");
            restart(socket_path, Identity::current()).await
        }
        Found::Unknown(why) => bail!(
            "the daemon {why}, so it was neither used nor restarted. If it is stuck, stop the \
             daemon process and try again"
        ),
    }
}

/// What a CLI finds at the daemon's socket.
enum Found {
    /// A daemon to use as it is: the one this CLI would start, or one that is
    /// kept, as said.
    Use(Box<api::Client>),
    /// No daemon: one is to be started.
    None,
    /// A daemon to restart on this CLI, for the reason given.
    Restart(String),
    /// A daemon that didn't say which it is, for the reason given: it may be
    /// on another account or other local state, and running an app.
    Unknown(String),
}

/// Finds out whether the daemon at `socket_path` is to be used, started or
/// restarted. Says why one that isn't this CLI's is kept, and fails where
/// using it would act on another account or other local state.
async fn find(socket_path: &Path) -> anyhow::Result<Found> {
    // Connecting is what finds out whether it is running; the API's own
    // connection is made when it is first used.
    if crate::daemon::connect(socket_path).await.is_err() {
        return Ok(Found::None);
    }

    let api = api::connect(socket_path);
    let cli = Identity::current();
    let (daemon, idle) = match tokio::time::timeout(ANSWER_TIMEOUT, identify(&api)).await {
        Ok(Ok(said)) => said,
        // A daemon from before the API can't serve this CLI, and has nothing
        // to ask what it runs: the developer restarts it.
        Ok(Err(err)) if err.code == connectrpc::ErrorCode::Unimplemented => {
            return Err(crate::outdated_daemon());
        }
        // One that is slow or failing is asked again once the lock is taken:
        // it may be one another CLI is replacing, and by then it is replaced.
        Ok(Err(err)) => {
            return Ok(Found::Unknown(format!(
                "failed to identify its Encore version ({err})"
            )));
        }
        Err(_) => {
            return Ok(Found::Unknown(format!(
                "didn't say which Encore it is within {}s",
                ANSWER_TIMEOUT.as_secs()
            )));
        }
    };

    // A daemon that is kept is never used with another account or other local
    // state than this CLI's: the command fails instead.
    let other = identity::differing(cli, &daemon);

    let reason = match identity::compare(cli, &daemon) {
        Verdict::Same => return Ok(Found::Use(Box::new(api))),
        Verdict::Later => {
            let later = format!(
                "the daemon is running Encore {}, which is newer than this CLI ({})",
                daemon.version, cli.version
            );
            if !other.is_empty() {
                return Err(other_locations(&other, &later));
            }
            eprintln!("encore: {later}; continuing with it");
            return Ok(Found::Use(Box::new(api)));
        }
        Verdict::Restart(reason) => reason,
    };
    let what = describe(&reason, cli, &daemon);
    if idle {
        return Ok(Found::Restart(what));
    }
    let busy = "it has active work that a restart would interrupt";
    if !other.is_empty() {
        return Err(other_locations(&other, busy));
    }
    eprintln!(
        "encore: {what}, but {busy}; continuing with it. Run `encore daemon` to restart it once \
         finished"
    );
    Ok(Found::Use(Box::new(api)))
}

/// Which Encore the daemon is, as it says, and whether it is idle: whether a
/// restart would stop nothing.
async fn identify(api: &api::Client) -> Result<(Identity, bool), connectrpc::ConnectError> {
    let response = api.host.version(v3::VersionRequest::default()).await?;
    let response = response.into_owned();
    let idle = response.idle;
    Ok((Identity::from(response), idle))
}

/// Why the daemon is to be restarted, for the developer.
fn describe(reason: &Reason, cli: &Identity, daemon: &Identity) -> String {
    match reason {
        Reason::Release => format!(
            "the daemon is running Encore {}, while this CLI is {}",
            daemon.version, cli.version
        ),
        Reason::Build => format!(
            "the daemon is a different build of Encore {} than this CLI",
            daemon.version
        ),
        Reason::Locations(names) => {
            format!(
                "the daemon uses a different {} than this CLI",
                names.join(", ")
            )
        }
    }
}

/// The error for a daemon kept for `why`, though it uses others of `names` of
/// the [`identity::LOCATIONS`] than this CLI.
fn other_locations(names: &[&str], why: &str) -> anyhow::Error {
    anyhow!(
        "the daemon uses a different {} than this CLI (another Encore Platform account or local \
         state), and {why}, so it was not restarted. Run `encore daemon` to restart it with this \
         CLI",
        names.join(", ")
    )
}

/// Restarts the daemon on this CLI: the daemon it starts takes the socket
/// over, and the one running shuts down when it sees it replaced. Waits until
/// the new daemon is the one answering, and returns its API.
async fn restart(socket_path: &Path, cli: &Identity) -> anyhow::Result<api::Client> {
    crate::start_daemon_in_background(socket_path)?;
    // That returns once the socket exists, which the old daemon's still may.
    let deadline = Instant::now() + RESTART_TIMEOUT;
    loop {
        let api = api::connect(socket_path);
        if let Ok(Ok((daemon, _))) = tokio::time::timeout(ANSWER_TIMEOUT, identify(&api)).await
            && identity::compare(cli, &daemon) == Verdict::Same
        {
            return Ok(api);
        }
        if Instant::now() > deadline {
            bail!("timed out waiting for the daemon to restart; run `encore daemon` to restart it");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Takes `daemon.lock`, beside the socket, so that one CLI at a time starts or
/// restarts the daemon: two at once would each start one. Held until the file
/// is dropped.
///
/// Best effort: a lock that can't be taken in [`LOCK_TIMEOUT`] is held by a
/// CLI that is stuck or stopped, and this one goes on without it. Whoever
/// holds it is starting a daemon, which takes a while, but it is let go the
/// moment that's done, so it is tried again often.
async fn lock(socket_path: &Path) -> Option<File> {
    let path = socket_path.with_file_name("daemon.lock");
    let file = tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
    })
    .await
    .ok()?
    .ok()?;
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(_) => return None,
        }
    }
}
