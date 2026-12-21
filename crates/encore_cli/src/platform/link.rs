//! `encore platform link` — connecting a directory to an app on Encore Cloud.
//!
//! The only command that establishes the local↔cloud relationship. Everything it
//! does follows from one fact: the app id in `encore.app.json` is the app's identity,
//! and the `encore` git remote is that id spelled as a URL. So the id and the
//! remote move together, and neither is changed without the other.
//!
//! Order matters here in a way it does not elsewhere. Provisioning is *not*
//! idempotent server-side — the slug carries a random suffix, so a retry makes a
//! second app rather than finding the first — which is why the manifest is
//! written the moment an app comes back, and why provisioning checks the
//! account's apps for the intended name before asking for another.

use std::path::Path;

use clap::Args;
use encore_lib::manifest::{AppManifest, ManifestError};
use encore_lib::paths::{RootError, find_app_root};
use encore_platform::app::{self as cloud_app, App, GitHubLink, InvalidAppName};
use encore_platform::github::{self as cloud_github, AccountLink, InstalledAccounts, LinkAttempt};
use encore_platform::org::{self as cloud_org, Org};
use encore_platform::{AuthError, PlatformError};

use super::github::{self as gh, GitHubError};
use super::prompt::{self, Ask};
use super::remote::{self, Ensured, RemoteError, Removal};
use crate::git::{self, GitError};
use crate::report::{Hint, Outcome};
use crate::session::Session;

/// The arguments `encore platform link` takes.
#[derive(Debug, Default, Args)]
pub struct Link {
    /// Link to an existing app instead of creating one
    ///
    /// Pass an app ID or slug from the Platform Dashboard. Without a value,
    /// uses the ID already recorded in `encore.app.json` or prompts you to pick
    /// one of your apps.
    #[arg(long, value_name = "APP_ID", num_args = 0..=1, conflicts_with = "new")]
    pub attach: Option<Option<String>>,

    /// Create a new app on the Encore Platform, replacing any recorded ID
    ///
    /// Not needed if this directory has no app ID yet (running `encore platform link`
    /// with no flags already creates one). Replacing an existing ID leaves behind
    /// any local databases keyed to the old ID.
    #[arg(long)]
    pub new: bool,

    /// Name for the new app (defaults to the directory name)
    ///
    /// Encore appends four random characters to form the app slug. Apps cannot be
    /// renamed later.
    #[arg(long, value_name = "NAME", conflicts_with = "attach")]
    pub name: Option<String>,

    /// Organization to create the new app in
    ///
    /// Pass an organization ID or slug. Without it, a new app goes to your
    /// personal account, or prompts you to pick when you can create apps in
    /// other organizations too.
    #[arg(long, value_name = "ORG", conflicts_with = "attach")]
    pub org: Option<String>,

    /// Replace the recorded app ID when attaching to a different app
    ///
    /// Only applies with `--attach <app-id>`; `--new` always creates a new app.
    #[arg(short, long, conflicts_with = "new")]
    pub force: bool,

    /// Deploy from GitHub instead of push-to-deploy
    ///
    /// Skips adding an `encore` git remote and deploys via the Encore GitHub App
    /// (requires a one-time browser authorization).
    ///
    /// Without a value, uses the repository that `origin` points to or creates a
    /// new one named after the app. Pass `<owner>` to pick the GitHub account, or
    /// `<owner>/<name>` to specify both account and repository.
    #[arg(long, value_name = "OWNER[/NAME]", num_args = 0..=1, conflicts_with = "attach")]
    pub github: Option<Option<String>>,

    /// Skip adding the `encore` git remote
    #[arg(long, conflicts_with = "github")]
    pub no_remote: bool,
}

/// What went wrong linking.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    /// Logging in, which this command started because nobody was.
    #[error(transparent)]
    Login(#[from] crate::auth::CommandError),

    #[error(transparent)]
    Platform(#[from] PlatformError),

    #[error(transparent)]
    Remote(#[from] RemoteError),

    #[error(transparent)]
    GitHub(#[from] GitHubError),

    /// GitHub is not connected and there is no terminal to connect it on. Not a
    /// failure so much as a handoff: the URL is in the message because that is
    /// the whole of what the caller needs to pass along.
    #[error(
        "GitHub is not connected to your Encore account; open {url} to connect it, then try again"
    )]
    GitHubBrowser { url: String },

    /// GitHub *is* connected, but the App does not reach the account or
    /// repository this needs. A different sentence from the one above, because
    /// "not connected" would be wrong here and would send the reader looking for
    /// a problem they do not have.
    #[error(
        "the Encore GitHub App does not have access to this account or repository; \
         open {url} to grant access, then try again"
    )]
    GitHubAccessNeeded { url: String },

    #[error("timed out waiting for GitHub to be connected")]
    GitHubTimedOut,

    /// A repository was arrived at by matching the app's name, off a terminal.
    ///
    /// Not the same as the prompt being declined: nobody was asked. Connecting
    /// decides where every deploy of the app comes from, and inferring that from
    /// two names agreeing is the same overreach as picking an account — which is
    /// also an error rather than a guess when there is no one to confirm it.
    #[error(
        "no repository was specified, and {repo} cannot be confirmed without an interactive terminal"
    )]
    UnnamedRepo { repo: String },

    /// Connecting an app that already exists to a repository that does not.
    ///
    /// There is no mutation that creates a repository for an existing app —
    /// `createGitHubRepo` is an input to `createApp` and nowhere else — so this
    /// is the end of the road rather than something to recover from. GitHub
    /// answers a repository it will not show with the same 404 as one that is
    /// not there, so the message cannot claim which of the two this was.
    #[error("the Encore GitHub App cannot access repository {repo}")]
    NoSuchRepo { repo: String },

    #[error(transparent)]
    Git(#[from] GitError),

    /// A different app is already recorded, and nothing authorised replacing it.
    #[error("this app is already linked to {current}")]
    AlreadyLinked { current: String, requested: String },

    /// The platform answered 404, which covers both "no such app" and "not
    /// yours" — it will not say which.
    #[error("app {id} was not found or is not accessible")]
    NoSuchApp { id: String },

    /// `--attach` was given nothing to attach to: this directory records no id,
    /// and no app was named or chosen.
    #[error("no app specified to attach to, and this directory has no recorded app ID")]
    NoTarget,

    #[error("{name:?} is not a valid app name: {reason}")]
    InvalidName {
        name: String,
        reason: InvalidAppName,
    },

    /// The directory name held nothing an app name could be built from.
    #[error("could not derive a valid app name from directory {dir:?}")]
    UndeterminableName { dir: String },

    /// Provisioning would have made a second app with a name already in use —
    /// almost always a retry of a link that got further than it looked.
    #[error("you already have an app named {name} ({slug})")]
    NameInUse { name: String, slug: String },

    /// `--org` named nothing this account can create an app in. One it is in
    /// without that right reads the same as one it is not in: either way the
    /// app cannot go there.
    #[error("{key:?} is not an organization you can create apps in")]
    NoSuchOrg { key: String },

    /// `--org` says where to create an app, and none is being created.
    #[error("`--org` only applies to a new app, and this app is already linked to {current}")]
    OrgWithoutCreate { current: String },

    /// The replacement was declined at the prompt. Not a failure of anything —
    /// the answer to a question we asked.
    #[error("canceled; nothing was changed")]
    Declined,

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Hint for LinkError {
    fn hint(&self) -> Option<&str> {
        match self {
            LinkError::Root(err) => err.hint(),
            LinkError::Auth(err) => err.hint(),
            LinkError::Login(err) => err.hint(),
            LinkError::Platform(err) => err.hint(),
            LinkError::Remote(err) => err.hint(),
            // These read alongside the message, which already names the ids
            // involved — so the advice stays static rather than leaking a
            // formatted string to say them a second time.
            LinkError::AlreadyLinked { .. } => {
                Some("pass `--force` to relink to that app, or `--new` to create a new one")
            }
            LinkError::NoSuchApp { .. } => Some(
                "check the app ID in the Platform Dashboard, or verify your account with `encore auth whoami`",
            ),
            LinkError::NoTarget => Some(
                "pass an app ID to `--attach <app-id>`, or omit `--attach` to create a new app",
            ),
            LinkError::InvalidName { .. } | LinkError::UndeterminableName { .. } => {
                Some("pass `--name` using lowercase letters, digits, and hyphens")
            }
            LinkError::NameInUse { .. } => Some(
                "run with `--attach <app-id>` to link to the existing app, \
                 or pass `--name` to choose a different name",
            ),
            LinkError::NoSuchOrg { .. } => Some(
                "pass the organization's ID or slug from the Platform Dashboard, \
                 or omit `--org` in a terminal to pick from a list",
            ),
            LinkError::OrgWithoutCreate { .. } => {
                Some("pass `--new` to create a new app in that organization")
            }
            LinkError::GitHub(err) => err.hint(),
            LinkError::GitHubBrowser { .. } | LinkError::GitHubAccessNeeded { .. } => Some(
                "the Encore GitHub App only needs to be installed once per account; \
                 future apps will not require a browser",
            ),
            LinkError::GitHubTimedOut => {
                Some("run this command again to start a new browser authorization")
            }
            LinkError::UnnamedRepo { .. } => {
                Some("pass `--github <owner>/<name>` to specify which repository to connect")
            }
            LinkError::NoSuchRepo { .. } => Some(
                "create the repository on GitHub or grant the Encore GitHub App access to it, \
                 then try again (repositories can only be created automatically for new apps)",
            ),
            LinkError::Declined => Some(
                "the app ID in encore.app.json is unchanged, and `encore run` will keep using its existing local databases",
            ),
            LinkError::Manifest(_) | LinkError::Git(_) | LinkError::Other(_) => None,
        }
    }
}

/// The platform calls linking makes.
///
/// A trait so the decision logic — which app, whether the id may be replaced,
/// what to say — is testable without a network. The same reason `app`'s prompts
/// are behind [`crate::app`]'s `Ask`.
pub trait Platform {
    fn get(&self, id: &str) -> Result<Option<App>, PlatformError>;
    fn list(&self) -> Result<Vec<App>, PlatformError>;

    /// The organizations the account is in, those it cannot create apps in
    /// among them.
    fn orgs(&self) -> Result<Vec<Org>, PlatformError>;

    /// Creates an app in the organization with id `org`, or in the account's
    /// personal one.
    fn create(
        &self,
        name: &str,
        app_root_dir: &str,
        org: Option<&str>,
    ) -> Result<App, PlatformError>;

    /// Records where `encore.app.json` sits relative to the repository root.
    ///
    /// Sent at creation, so this is for the app that already exists: nothing in
    /// `connectGitHubRepo` carries an app root, and a monorepo app connected
    /// without one has the platform building the wrong directory.
    fn set_app_root(&self, id: &str, relpath: &str) -> Result<(), PlatformError>;
    fn github_link(&self, id: &str) -> Result<GitHubLink, PlatformError>;

    /// The GitHub account link, if the browser step has ever been completed.
    fn github_account_link(&self) -> Result<Option<AccountLink>, PlatformError>;

    /// Which accounts the App is installed on, without their repositories.
    ///
    /// What the browser wait asks, over and over. Separate from
    /// [`Self::github_account_link`] because the full tree costs a GitHub round
    /// trip per installation and a poll needs none of it.
    fn github_installed_accounts(&self) -> Result<Option<InstalledAccounts>, PlatformError>;

    /// Starts a link, yielding where to send the browser.
    fn begin_github_link(&self) -> Result<LinkAttempt, PlatformError>;

    /// Sends the user back to widen what an existing link reaches.
    fn widen_github_link(&self) -> Result<LinkAttempt, PlatformError>;

    /// Creates an app already connected to GitHub — one operation, so there is
    /// no window in which the app exists connected to nothing.
    fn create_with_github(
        &self,
        name: &str,
        target: &cloud_github::Target<'_>,
    ) -> Result<App, PlatformError>;

    /// Points an app that already exists at a GitHub repository.
    fn connect_github_repo(
        &self,
        repo: &cloud_github::ConnectRepo<'_>,
    ) -> Result<(), PlatformError>;
}

impl Platform for Session {
    fn get(&self, id: &str) -> Result<Option<App>, PlatformError> {
        self.runtime
            .block_on(cloud_app::get(&self.client, &self.token, id))
    }

    fn list(&self) -> Result<Vec<App>, PlatformError> {
        self.runtime
            .block_on(cloud_app::list(&self.client, &self.token))
    }

    fn orgs(&self) -> Result<Vec<Org>, PlatformError> {
        self.runtime
            .block_on(cloud_org::list(&self.client, &self.token))
    }

    fn create(
        &self,
        name: &str,
        app_root_dir: &str,
        org: Option<&str>,
    ) -> Result<App, PlatformError> {
        self.runtime.block_on(cloud_app::create(
            &self.client,
            &self.token,
            &cloud_app::NewApp {
                name,
                app_root_dir,
                org,
            },
        ))
    }

    fn set_app_root(&self, id: &str, relpath: &str) -> Result<(), PlatformError> {
        self.runtime.block_on(cloud_app::set_app_root(
            &self.client,
            &self.token,
            id,
            relpath,
        ))
    }

    fn github_link(&self, id: &str) -> Result<GitHubLink, PlatformError> {
        self.runtime
            .block_on(cloud_app::github_link(&self.client, &self.token, id))
    }

    fn github_account_link(&self) -> Result<Option<AccountLink>, PlatformError> {
        self.runtime
            .block_on(cloud_github::account_link(&self.client, &self.token))
    }

    fn github_installed_accounts(&self) -> Result<Option<InstalledAccounts>, PlatformError> {
        self.runtime
            .block_on(cloud_github::installed_accounts(&self.client, &self.token))
    }

    fn begin_github_link(&self) -> Result<LinkAttempt, PlatformError> {
        self.runtime
            .block_on(cloud_github::begin_account_link(&self.client, &self.token))
    }

    fn widen_github_link(&self) -> Result<LinkAttempt, PlatformError> {
        self.runtime
            .block_on(cloud_github::update_permissions(&self.client, &self.token))
    }

    fn create_with_github(
        &self,
        name: &str,
        target: &cloud_github::Target<'_>,
    ) -> Result<App, PlatformError> {
        self.runtime.block_on(cloud_github::create_app(
            &self.client,
            &self.token,
            name,
            target,
        ))
    }

    fn connect_github_repo(
        &self,
        repo: &cloud_github::ConnectRepo<'_>,
    ) -> Result<(), PlatformError> {
        self.runtime
            .block_on(cloud_github::connect_repo(&self.client, &self.token, repo))
    }
}

/// Runs `encore platform link`.
pub fn run(args: Link) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(outcome) => {
            println!("{}", outcome.report);
            for warning in &outcome.warnings {
                eprintln!("warning: {warning}");
            }
            Ok(())
        }
        Err(err) => crate::report::fail(&err),
    }
}

/// Connects to the platform and links.
fn execute(cwd: &Path, args: &Link) -> Result<Outcome, LinkError> {
    // Resolved before connecting: being outside an app is the likelier mistake
    // of the two, and finding that out should not need a network round trip.
    let (app_root, _) = find_app_root(cwd)?;
    let ask = prompt::asking();
    let cloud = connect(ask.interactive())?;
    execute_with(&app_root, args, &cloud, ask.as_ref())
}

/// Links the app at `app_root` to the existing app `id`, for `encore app new
/// --attach` and `encore app init --attach`.
///
/// The next step comes back apart from the report, for the caller to place or
/// drop: `new` commits after this, so "commit your work" would be wrong there.
pub(crate) fn attach(app_root: &Path, id: &str) -> Result<(Outcome, Option<String>), LinkError> {
    let ask = prompt::asking();
    let cloud = connect(ask.interactive())?;
    let args = Link {
        attach: Some(Some(id.to_owned())),
        ..Link::default()
    };
    link_probing(app_root, &args, &cloud, ask.as_ref(), probing())
}

/// Attach an MCP checkout to an existing Cloud app. Cloud calls here only read
/// the binding: changing which repository a deployment uses belongs to Cloud.
pub(crate) fn attach_checkout(root: &Path, id: &str) -> anyhow::Result<serde_json::Value> {
    let platform = connect(false)?;
    let app = fetch(&platform, id)?;
    let source = platform.github_link(&app.slug)?;
    bind_checkout(root, &app, &source)
}

const FIRST_PUSH: &str = "The first branch you push to Encore becomes the app's main branch. \
    By default, this push deploys to staging.";

fn bind_checkout(root: &Path, app: &App, source: &GitHubLink) -> anyhow::Result<serde_json::Value> {
    // All clients of the daemon share its checkouts and Git remotes. Serialize
    // the local read/modify/write sequence after the Cloud reads have finished.
    static BINDING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = BINDING.lock().unwrap_or_else(|err| err.into_inner());
    let manifest = AppManifest::load(root)?;
    anyhow::ensure!(
        manifest.app_id.is_empty() || manifest.app_id == app.slug,
        "checkout is already linked to {}",
        manifest.app_id
    );
    let repo = git::repo_root(root)?.ok_or_else(|| {
        anyhow::anyhow!("initialize a Git repository before linking this checkout")
    })?;
    let local_root = app_root_dir(root, Some(&repo));
    let cloud_root = if app.app_root_relpath.is_empty() {
        "."
    } else {
        &app.app_root_relpath
    };
    anyhow::ensure!(
        local_root == cloud_root,
        "Cloud builds from {cloud_root}, but this checkout's app is in {local_root}"
    );

    let host = if source.github_host.is_empty() {
        "github.com"
    } else {
        &source.github_host
    };
    let (remote_name, url) = if source.linked {
        let path = source.repo().ok_or_else(|| {
            anyhow::anyhow!("Cloud returned an incomplete GitHub repository binding")
        })?;
        (remote::ORIGIN, format!("https://{host}/{path}.git"))
    } else {
        (remote::NAME, remote::url(&remote::scheme(), &app.slug))
    };
    let matches_target = |actual: &str| {
        if !source.linked {
            return actual == url;
        }
        let expected = format!("{}/{}", source.owner, source.name);
        let matches_path = |path: &str| {
            path.trim_end_matches('/')
                .trim_end_matches(".git")
                .eq_ignore_ascii_case(&expected)
        };
        if !actual.contains("://") {
            let scp = match actual.split_once('@') {
                Some((user, rest))
                    if !user.is_empty()
                        && user
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)) =>
                {
                    rest
                }
                Some(_) => return false,
                None => actual,
            };
            return scp.split_once(':').is_some_and(|(server, path)| {
                server.eq_ignore_ascii_case(host) && matches_path(path)
            });
        }
        let Ok(parsed) = url::Url::parse(actual) else {
            return false;
        };
        let default_port = match parsed.scheme() {
            "https" => 443,
            "ssh" => 22,
            "git" => 9418,
            _ => return false,
        };
        let Some(server) = parsed.host_str() else {
            return false;
        };
        let bound_host = server.eq_ignore_ascii_case(host)
            && parsed.port().is_none_or(|port| port == default_port);
        // GitHub.com also publishes an SSH endpoint on the HTTPS port.
        let github_ssh = host.eq_ignore_ascii_case("github.com")
            && parsed.scheme() == "ssh"
            && server.eq_ignore_ascii_case("ssh.github.com")
            && parsed.port() == Some(443);
        (bound_host || github_ssh)
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && matches_path(parsed.path().trim_start_matches('/'))
    };
    let exists = git::remotes(&repo)?
        .iter()
        .any(|(name, _)| name == remote_name);
    // Preview a missing remote with a command-local entry. The verbose list
    // expands URL rewrites and includes every configured push destination.
    let temporary_config = format!("remote.{remote_name}.url={url}");
    let listing = if exists {
        git::run(&repo, &["remote", "-v"])?
    } else {
        git::run(&repo, &["-c", &temporary_config, "remote", "-v"])?
    };
    let mut fetch = false;
    let mut push = false;
    for line in listing.lines() {
        let Some((name, destination)) = line.split_once('\t') else {
            continue;
        };
        if name != remote_name {
            continue;
        }
        let (actual, direction) = destination
            .rsplit_once(' ')
            .ok_or_else(|| anyhow::anyhow!("could not read {remote_name} destination"))?;
        anyhow::ensure!(
            matches_target(actual),
            "Git remote {remote_name} is bound to another repository"
        );
        fetch |= direction == "(fetch)";
        push |= direction == "(push)";
    }
    anyhow::ensure!(
        fetch && push,
        "could not verify both Git destinations for {remote_name}"
    );
    if !exists {
        git::run(&repo, &["remote", "add", remote_name, &url])?;
    }
    if manifest.app_id != app.slug {
        AppManifest::set_app_id(root, &app.slug)?;
    }
    let mut binding = serde_json::json!({
        "app_slug": app.slug, "app_id": app.eid, "remote": remote_name,
        "repository": url, "main_branch": app.main_branch
    });
    if !source.linked && app.main_branch.is_none() {
        binding["first_push"] = FIRST_PUSH.into();
    }
    Ok(binding)
}

/// Connects to the platform, logging in first when nobody is logged in and
/// there is a terminal to do it on. Off a terminal, being logged out stays an
/// error: a browser flow nobody can see would only hang.
fn connect(interactive: bool) -> Result<Session, LinkError> {
    match Session::connect::<LinkError>() {
        Err(LinkError::Auth(err)) if err.is_logged_out() && interactive => {
            println!("{}\n", crate::auth::login_for_command()?);
            Session::connect()
        }
        other => other,
    }
}

/// Which app this command is going to end up pointing at.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Point the manifest at this id, which is not the one it names now.
    Attach(String),
    /// Confirm the id the manifest already names.
    Confirm(String),
    /// Have the platform make one.
    Provision,
    /// Nothing said which app, and there is an account to ask about.
    Choose,
}

/// What the recorded id is about to become.
enum Replacing<'a> {
    /// This app.
    App(&'a str),
    /// One the platform has yet to create, so there is no id to name.
    New,
}

/// Whether `target` changes the recorded id, and to what.
///
/// `None` when nothing changes — an unlinked app has nothing to lose, and
/// confirming an id it already carries changes neither the manifest nor the
/// infrastructure named after it.
fn replacing<'a>(current: &str, target: &'a Target) -> Option<Replacing<'a>> {
    if current.is_empty() {
        return None;
    }
    match target {
        Target::Attach(id) if id != current => Some(Replacing::App(id)),
        Target::Provision => Some(Replacing::New),
        _ => None,
    }
}

/// Links `app_root`, given somewhere to ask about apps.
fn execute_with(
    app_root: &Path,
    args: &Link,
    platform: &dyn Platform,
    ask: &dyn Ask,
) -> Result<Outcome, LinkError> {
    execute_probing(app_root, args, platform, ask, probing())
}

/// Links, with the repository probe named.
///
/// Split out so a test can say what git would have answered without one being
/// run — see [`Remotes`].
fn execute_probing(
    app_root: &Path,
    args: &Link,
    platform: &dyn Platform,
    ask: &dyn Ask,
    probe: &dyn Remotes,
) -> Result<Outcome, LinkError> {
    let (mut outcome, next) = link_probing(app_root, args, platform, ask, probe)?;
    if let Some(next) = next {
        outcome.report.push_str(&format!("\n\n{next}"));
    }
    Ok(outcome)
}

/// Links, returning the report and, apart from it, the command to run next.
fn link_probing(
    app_root: &Path,
    args: &Link,
    platform: &dyn Platform,
    ask: &dyn Ask,
    probe: &dyn Remotes,
) -> Result<(Outcome, Option<String>), LinkError> {
    let manifest = AppManifest::load(app_root)?;
    let current = manifest.app_id.trim().to_owned();

    let target = match resolve_target(&current, args)? {
        // `--attach` with nothing to attach to. Off a terminal there is nowhere
        // to offer a choice, and the account is not listed just to throw the
        // answer away.
        Target::Choose if ask.interactive() => match ask.app(&platform.list()?) {
            Some(slug) => Target::Attach(slug),
            None => return Err(LinkError::NoTarget),
        },
        Target::Choose => return Err(LinkError::NoTarget),
        chosen => chosen,
    };

    // Settled before the prompt, so that everything a question depends on is
    // already known to hold when it is put.
    let planned_name = match &target {
        Target::Provision => {
            let name = intended_name(args, app_root)?;
            ensure_name_free(platform, &name)?;
            Some(name)
        }
        _ => None,
    };

    // Where the new app goes, as far as it can be told without asking: an
    // `--org` that names nothing is reported before any question is put.
    let mut warnings = Vec::new();
    let placement = match (&target, args.org.as_deref()) {
        (Target::Provision, key) => placement(platform, ask, key, &mut warnings)?,
        (_, Some(_)) => return Err(LinkError::OrgWithoutCreate { current }),
        (_, None) => Placement::Personal,
    };

    // Asked before anything is fetched or created. Declining after provisioning
    // would leave an app in the cloud that nothing points at — the very state
    // the name check above exists to clean up after.
    if let Some(replacement) = replacing(&current, &target) {
        let named = match replacement {
            Replacing::App(id) => Some(id),
            Replacing::New => None,
        };
        if !ask.replace_id(&current, named) {
            return Err(LinkError::Declined);
        }
    }

    // After the replacement is agreed to: where a new app goes is not worth
    // answering for one that is not going to be made.
    let org = match placement {
        Placement::Personal => None,
        Placement::In(org) => Some(org),
        Placement::Ask(orgs) => pick_org(ask, orgs)?,
    };
    let org_id = org.as_ref().map(|org| org.id.as_str());

    // The repository is found before the app is made, so that a repository git
    // refuses to read is reported while there is still nothing to undo.
    let repo_root = git::repo_root(app_root)?;

    let layout = Layout {
        root: app_root,
        relative: app_root_dir(app_root, repo_root.as_deref()),
        repo: repo_root.as_deref(),
    };

    // Set by whichever GitHub path ran, which knows without asking.
    let mut github: Option<Deploys> = None;

    let (app, provisioned) = match &target {
        Target::Attach(id) | Target::Confirm(id) => (fetch(platform, id)?, false),
        Target::Provision => {
            let name = planned_name.as_deref().expect("settled above");
            let (app, known) = if args.github.is_some() {
                let (app, deploys) =
                    create_through_github(platform, ask, probe, args, name, org_id, &layout)?;
                (app, Some(deploys))
            } else {
                (platform.create(name, &layout.relative, org_id)?, None)
            };
            github = known;
            (app, true)
        }
        Target::Choose => unreachable!("resolved above"),
    };

    // An already-linked app asked to move to GitHub. `createApp` is not the tool
    // for that, and doing nothing was the old behaviour: the flag was ignored and
    // the `encore` push remote went on being added.
    if args.github.is_some() && !provisioned {
        github = Some(connect_to_github(
            platform, ask, probe, args, &app, &layout,
        )?);
    }

    let mut lines = Vec::new();
    lines.push(match (&target, provisioned) {
        (_, true) => format!("Created the Encore app {} on the Encore Platform", app.slug),
        (Target::Confirm(_), _) => format!("Already linked to {}", app.slug),
        _ => format!("Linked this app to {}", app.slug),
    });

    if let Some(org) = &org {
        lines.push(format!("  organization     {}", org.name));
    }

    // Written immediately: from here on an interruption leaves a linked app
    // rather than one that exists only in the cloud.
    if current != app.slug {
        AppManifest::set_app_id(app_root, &app.slug)?;
        lines.push(format!("  encore.app.json  recorded id {}", app.slug));
        if !current.is_empty() {
            lines.push(format!(
                "  note             local databases, buckets, and traces are keyed by app ID, \
                 so data stored under {current} is now orphaned rather than moved"
            ));
        }
    } else {
        lines.push("  encore.app.json  already records this id".to_owned());
    }

    let mut outcome = Outcome::new(String::new());
    outcome.warnings.append(&mut warnings);

    // Where this checkout says the app lives, against what the platform has.
    lines.extend(settle_app_root(
        platform,
        app_root,
        repo_root.as_deref(),
        &app,
        &mut outcome.warnings,
    )?);
    let deploys = match github {
        Some(known) => known,
        None => match platform.github_link(&app.slug)?.repo() {
            Some(repo) => Deploys::FromGitHub {
                is_empty: repo_is_empty(probe, app_root, repo_root.as_deref(), &repo),
                repo,
            },
            None => Deploys::ByPush,
        },
    };

    // Read once, here, rather than in each line that needs it: whether stdout
    // takes colour is a property of this run, not of a report line.
    let styled = crate::term::colors_enabled_stdout();

    lines.extend(settle_remote(
        probe,
        &layout,
        &app,
        &deploys,
        args.no_remote,
        styled,
        &mut outcome,
    )?);

    let next = next_step(app_root, &deploys, args.no_remote, styled, &mut outcome)?;

    outcome.report = lines.join("\n");
    Ok((outcome, next))
}

/// Decides what the arguments and the recorded id add up to.
///
/// One sentence covers the whole table: *ensure this directory is linked*.
/// Creating is how that is satisfied when nothing is recorded, and using the
/// recorded id is how it is satisfied when something is — which is why running
/// this twice is a no-op rather than a second app.
///
/// The one act that needs authorising is *replacing* a recorded id. `--new`
/// carries that authority on its own, since asking for a new app can only mean
/// one thing; `--attach` naming a different app needs `--force`, because an id
/// typed by hand is as likely to be a mistake as an intention.
fn resolve_target(current: &str, args: &Link) -> Result<Target, LinkError> {
    // `--new` says create, whatever is recorded.
    if args.new {
        return Ok(Target::Provision);
    }

    match args.attach.as_ref().map(Option::as_deref) {
        // `--attach <id>`: that app, and only that app.
        Some(Some(id)) if current == id => Ok(Target::Confirm(id.to_owned())),
        Some(Some(id)) if current.is_empty() || args.force => Ok(Target::Attach(id.to_owned())),
        Some(Some(id)) => Err(LinkError::AlreadyLinked {
            current: current.to_owned(),
            requested: id.to_owned(),
        }),

        // `--attach` alone: whatever this directory should be attached to. The
        // recorded id if there is one — which sets up the remote for a checkout
        // that has an id but no remote, the state a fresh clone is in — and
        // otherwise a choice between the apps this account can reach.
        Some(None) if !current.is_empty() => Ok(Target::Confirm(current.to_owned())),
        Some(None) => Ok(Target::Choose),

        // Nothing said: ensure it is linked. Creating over a recorded id is
        // never implied, so this can leave local infrastructure alone.
        None if current.is_empty() => Ok(Target::Provision),
        None => Ok(Target::Confirm(current.to_owned())),
    }
}

/// Looks an app up, turning "not found or not yours" into an error that says so.
fn fetch(platform: &dyn Platform, id: &str) -> Result<App, LinkError> {
    platform
        .get(id)?
        .ok_or_else(|| LinkError::NoSuchApp { id: id.to_owned() })
}

/// The name a new app would be created under.
///
/// Worked out before anything is asked or created, so an unusable name is
/// reported while it is still the only thing wrong.
fn intended_name(args: &Link, app_root: &Path) -> Result<String, LinkError> {
    match &args.name {
        // Given explicitly, so it is checked rather than adjusted: silently
        // changing what someone typed is the worse failure when the slug built
        // from it can never be changed.
        Some(name) => {
            cloud_app::check_app_name(name).map_err(|reason| LinkError::InvalidName {
                name: name.clone(),
                reason,
            })?;
            Ok(name.clone())
        }
        // Taken from the directory, which nobody chose with the platform's rules
        // in mind, so it is normalized instead.
        None => {
            let dir = app_root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            cloud_app::app_name_from(&dir).ok_or(LinkError::UndeterminableName { dir })
        }
    }
}

/// Refuses a name the account already has an app under.
///
/// Provisioning is not idempotent: the slug ends in four random characters, so a
/// retry makes a second app rather than finding the first. Looking the name up
/// is what turns "the last attempt died before writing the id" from a duplicate
/// app into a message naming the one already made.
///
/// Read-only, and run before anything is asked — a question whose answer cannot
/// be acted on is worse than no question.
fn ensure_name_free(platform: &dyn Platform, name: &str) -> Result<(), LinkError> {
    match platform.list()?.into_iter().find(|app| app.name == name) {
        Some(existing) => Err(LinkError::NameInUse {
            name: name.to_owned(),
            slug: existing.slug,
        }),
        None => Ok(()),
    }
}

/// Where a new app is created, as far as it is known before asking.
enum Placement {
    /// In the account's personal organization, which is where the platform
    /// puts an app created without naming one.
    Personal,
    /// In this one, which `--org` named.
    In(Org),
    /// In one of these, which the account can create apps in and which are
    /// not all its own: [`pick_org`] asks which.
    Ask(Vec<Org>),
}

/// Decides where a new app goes, short of asking.
///
/// `key` is `--org`: an id or a slug, matched against the organizations the
/// account can create apps in. Without it the account's organizations are only
/// listed where there is somebody to choose between them; off a terminal the
/// app goes where it always went, the personal organization, and the list is
/// not fetched to be thrown away.
///
/// A list that cannot be had is an error for `--org`, which needs it, and a
/// warning otherwise: the app can still be made, and saying where it went is
/// better than refusing to link over a question nobody asked.
fn placement(
    platform: &dyn Platform,
    ask: &dyn Ask,
    key: Option<&str>,
    warnings: &mut Vec<String>,
) -> Result<Placement, LinkError> {
    let creatable = |orgs: Vec<Org>| -> Vec<Org> {
        orgs.into_iter().filter(|org| org.can_create_app).collect()
    };
    if let Some(key) = key {
        return creatable(platform.orgs()?)
            .into_iter()
            .find(|org| org.is(key))
            .map(Placement::In)
            .ok_or_else(|| LinkError::NoSuchOrg {
                key: key.to_owned(),
            });
    }
    if !ask.interactive() {
        return Ok(Placement::Personal);
    }
    let orgs = match platform.orgs() {
        Ok(orgs) => creatable(orgs),
        Err(err) => {
            warnings.push(format!(
                "could not list your organizations, so the app was created in your personal \
                 account: {err}"
            ));
            return Ok(Placement::Personal);
        }
    };
    // Only the personal organization, or none at all: nothing to choose.
    if orgs.iter().all(|org| org.personal) {
        return Ok(Placement::Personal);
    }
    Ok(Placement::Ask(orgs))
}

/// What the organization picker offers for `orgs`, in order: the personal
/// organization first, then the others as the platform listed them.
///
/// An account whose personal organization is not among `orgs` is still offered
/// it, as `None`: the platform makes one when an app is created without naming
/// an organization.
fn org_choices(orgs: Vec<Org>) -> Vec<(String, Option<Org>)> {
    let (personal, others): (Vec<Org>, Vec<Org>) = orgs.into_iter().partition(|org| org.personal);
    let mut choices = Vec::with_capacity(others.len() + 1);
    match personal.into_iter().next() {
        Some(org) => choices.push((format!("{}  (personal)", org.name), Some(org))),
        None => choices.push(("Personal account".to_owned(), None)),
    }
    for org in others {
        let label = match &org.slug {
            Some(slug) => format!("{}  ({slug})", org.name),
            None => org.name.clone(),
        };
        choices.push((label, Some(org)));
    }
    choices
}

/// Asks which of `orgs` to create the app in. `None` is the personal account,
/// with no organization to name.
fn pick_org(ask: &dyn Ask, orgs: Vec<Org>) -> Result<Option<Org>, LinkError> {
    let mut choices = org_choices(orgs);
    let labels: Vec<String> = choices.iter().map(|(label, _)| label.clone()).collect();
    match ask.org(&labels) {
        Some(index) if index < choices.len() => Ok(choices.swap_remove(index).1),
        // Not answered. Nothing has been created or written yet.
        _ => Err(LinkError::Declined),
    }
}

/// Where `encore.app.json` sits relative to the repository root.
///
/// Joined with `/` rather than the platform separator, because it is read by a
/// Linux server.
fn app_root_dir(app_root: &Path, repo_root: Option<&Path>) -> String {
    let Some(repo_root) = repo_root else {
        return ".".to_owned();
    };

    // Canonicalized on both sides before comparing: git reports a resolved path,
    // while `app_root` may still hold the symlink it was reached through — which
    // is the ordinary case for a temporary directory on macOS.
    let (Ok(app), Ok(repo)) = (
        encore_lib::paths::canonicalize(app_root),
        encore_lib::paths::canonicalize(repo_root),
    ) else {
        return ".".to_owned();
    };

    match app.strip_prefix(&repo) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_owned(),
        Ok(rel) => rel
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        // The app root outside its own repository root should not happen; `.`
        // is the answer that leaves the platform looking where it already looks.
        Err(_) => ".".to_owned(),
    }
}

/// Brings the `encore` remote into line with how the app deploys.
///
/// The remote exists for exactly one purpose — pushing to deploy — so it is
/// added when that is how the app deploys and removed when it stops being. An
/// app on the GitHub integration deploys from GitHub, and a leftover
/// `encore://` remote there is a trap rather than a spare.
fn settle_remote(
    probe: &dyn Remotes,
    layout: &Layout<'_>,
    app: &App,
    deploys: &Deploys,
    no_remote: bool,
    styled: bool,
    outcome: &mut Outcome,
) -> Result<Vec<String>, LinkError> {
    let (app_root, repo_root) = (layout.root, layout.repo);
    let mut lines = Vec::new();

    if let Deploys::FromGitHub { repo, is_empty } = deploys {
        lines.push(format!("  deploys          from GitHub ({repo})"));

        if let Some(root) = repo_root {
            // Whatever the app used to do, pushing is not how it deploys now.
            if let Removal::Removed { url } = remote::remove(root)? {
                lines.push(format!(
                    "  git              removed the {} remote ({url}) (app now deploys from GitHub)",
                    remote::NAME
                ));
            }
            lines.extend(settle_origin(
                probe, root, app, repo, *is_empty, styled, outcome,
            )?);
        }
        return Ok(lines);
    }

    if no_remote {
        lines.push("  git              no remote added (--no-remote)".to_owned());
        return Ok(lines);
    }

    // A repository is created if one is needed and absent — but never a commit.
    // A repository we did not make is not ours to write history into.
    let root = match repo_root {
        Some(root) => root.to_path_buf(),
        None => match git::ensure_repository(app_root) {
            Ok(_) => {
                lines.push("  git              initialized a git repository".to_owned());
                match git::repo_root(app_root)? {
                    Some(root) => root,
                    None => return Ok(lines),
                }
            }
            Err(err) => {
                // git may simply not be installed, which is no reason to undo a
                // link that otherwise succeeded.
                outcome.warnings.push(err.to_string());
                return Ok(lines);
            }
        },
    };

    lines.push(match remote::ensure(&root, &app.slug, &remote::scheme())? {
        Ensured::Added { url } => {
            format!(
                "  git              added the {} remote ({url})",
                remote::NAME
            )
        }
        Ensured::Repointed { from, to } => format!(
            "  git              updated the {} remote to {to} (was {from})",
            remote::NAME
        ),
        Ensured::Unchanged { url } => {
            format!(
                "  git              the {} remote already points to {url}",
                remote::NAME
            )
        }
    });
    if app.main_branch.is_none() {
        lines.push(format!("  deploys          {FIRST_PUSH}"));
    }

    Ok(lines)
}

/// How the app deploys, which is the only thing the remote logic needs to know.
///
/// One value from two sources: queried for an app that already existed, and
/// *known* for one just created through GitHub. Asking the platform to confirm
/// what this command did a moment ago would be a round trip that can also
/// disagree with itself — and disagreeing here means writing an `encore` remote
/// to an app that deploys from GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Deploys {
    /// By pushing to the `encore` remote.
    ByPush,
    /// From a GitHub repository.
    FromGitHub {
        repo: String,
        /// Whether it holds nothing yet.
        is_empty: bool,
    },
}

/// The wait between asks, and how long to keep asking.
///
/// Real durations off the test configuration, which would otherwise spend
/// seconds of every run sitting through waits that are the thing under test.
#[cfg(not(test))]
mod pace {
    use std::time::Duration;

    /// How soon to ask whether the browser trip has finished, the first time.
    pub const POLL: Duration = Duration::from_secs(2);

    /// The longest gap between asks.
    pub const POLL_MAX: Duration = Duration::from_secs(15);

    /// How long to keep asking. The platform expires an attempt after thirty
    /// minutes.
    pub const EXPIRY: Duration = Duration::from_secs(30 * 60);
}

#[cfg(test)]
mod pace {
    use std::time::Duration;

    pub const POLL: Duration = Duration::from_millis(1);
    pub const POLL_MAX: Duration = Duration::from_millis(2);
    pub const EXPIRY: Duration = Duration::from_millis(60);
}

/// Creates the app with a GitHub repository attached.
fn create_through_github(
    platform: &dyn Platform,
    ask: &dyn Ask,
    probe: &dyn Remotes,
    args: &Link,
    name: &str,
    org: Option<&str>,
    layout: &Layout<'_>,
) -> Result<(App, Deploys), LinkError> {
    let (app_root, app_root_dir, repo_root) = (layout.root, &layout.relative, layout.repo);
    // Creating asks about an existing repository however it was *named* — what
    // it warns about is the deploy that adopting starts, which is true whether a
    // flag named the repository or the app's name matched it. So the provenance
    // is only read on the connect path; what silences the question here is the
    // repository holding nothing to deploy.
    let (link, gh::Planned { plan, .. }) = plan_github(platform, ask, args, name, repo_root)?;

    // Set by the adopt branch, which is the only one that has to ask: a
    // repository this run creates is empty by construction.
    let mut empty = false;

    let target = match &plan {
        gh::Plan::Create {
            installation,
            name: repo_name,
            ..
        } => {
            // The platform's create input carries no app root, so it records
            // `.` whatever this app's layout is. That used to be a refusal;
            // `settle_app_root` corrects it afterwards instead, which is the
            // one thing `PATCH /apps/{id}/settings` is for.
            cloud_github::Target {
                account_link: &link.id,
                installation: *installation,
                repo: cloud_github::NewRepo::Create {
                    name: repo_name,
                    // Always private, and there is deliberately no flag for the
                    // other choice. A repository created by mistake is a
                    // nuisance; one created public by mistake has published
                    // whatever was pushed to it, and this command can be driven
                    // by an agent acting on a one-line instruction. Making it
                    // public is a decision for github.com, where the
                    // consequences are spelled out.
                    public: false,
                },
                org,
            }
        }
        gh::Plan::Adopt {
            installation,
            name: repo_name,
            ..
        } => {
            // Adopting deploys: the resolver reads the repository's default
            // branch and rolls it out. Nobody asked for that in so many words —
            // unless there is no branch to read, in which case adopting starts
            // nothing and the question would be about an event that cannot
            // happen.
            empty = repo_is_empty(probe, app_root, repo_root, &plan.repo());
            if !empty && !ask.adopt_repo(&plan.repo(), name) {
                return Err(LinkError::Declined);
            }
            cloud_github::Target {
                account_link: &link.id,
                installation: *installation,
                repo: cloud_github::NewRepo::Adopt {
                    name: repo_name,
                    app_root_dir,
                },
                org,
            }
        }
    };

    match platform.create_with_github(name, &target) {
        Ok(app) => Ok((
            app,
            Deploys::FromGitHub {
                repo: plan.repo(),
                is_empty: empty || matches!(plan, gh::Plan::Create { .. }),
            },
        )),
        // The repository existed after all. That is not a wrong guess so much as
        // an unanswerable one: the list this was decided from cannot show every
        // repository, so one it omits looks free. The platform is the one that
        // knows, and now that it has said so, adopting is what was
        // wanted — on a terminal, once that is agreed to, because adopting
        // deploys the default branch.
        Err(err) if already_exists(&err) => {
            let repo = plan.repo();
            // The same question, and the same reason for skipping it: the
            // repository the platform just refused to create may be one somebody
            // made and never pushed to.
            let empty = repo_is_empty(probe, app_root, repo_root, &repo);
            if !empty && !ask.adopt_repo(&repo, name) {
                return Err(LinkError::Declined);
            }
            let target = cloud_github::Target {
                account_link: &link.id,
                installation: installation_of(&plan),
                repo: cloud_github::NewRepo::Adopt {
                    name: repo_name_of(&plan),
                    app_root_dir,
                },
                org,
            };
            let app = platform.create_with_github(name, &target)?;
            Ok((
                app,
                Deploys::FromGitHub {
                    repo,
                    is_empty: empty,
                },
            ))
        }
        Err(err) => Err(err.into()),
    }
}

/// Whether the platform refused because the repository is already there.
///
/// Matched on the code rather than the message, which the platform is free to
/// Turns the platform's refusal to resolve a repository into the right refusal.
///
/// The platform resolves it through the installation alone, so its 404 covers
/// two states it cannot separate: no such repository, and one the Encore GitHub
/// App was never granted. Git, asked with the user's own credentials, separates
/// them — a repository that answers *exists*, whatever the App can see of it,
/// and the way out of that is a permissions page rather than `git init`.
///
/// The same two-client reasoning the platform's own import path uses, done from
/// the side that has the other set of credentials.
fn refused_repo(
    platform: &dyn Platform,
    err: PlatformError,
    repo: &str,
    seen: git::Remote,
) -> LinkError {
    if !missing_repo(&err) {
        return LinkError::Platform(err);
    }

    if seen == git::Remote::Silent {
        return LinkError::NoSuchRepo {
            repo: repo.to_owned(),
        };
    }

    // It is there. Widening is the one thing that can help, and the attempt
    // outlives this process — so the URL is handed over rather than waited on,
    // which also keeps a repository-level grant (something no poll here can
    // observe) from looking like a hung command.
    match platform.widen_github_link() {
        Ok(attempt) => LinkError::GitHubAccessNeeded {
            url: attempt.redirect_url,
        },
        // The refusal we already have is more use than one about the recovery.
        Err(_) => LinkError::NoSuchRepo {
            repo: repo.to_owned(),
        },
    }
}

/// Whether a refusal was the platform failing to resolve the repository.
///
/// The code is checked first so this stops matching prose the moment the
/// platform grows one; today `ConnectGitHubRepo`'s resolver builds the error
/// with `fmt.Errorf` and tags nothing, leaving the message as the only signal.
/// Reading it wrong costs only the plainer wording — the raw refusal is what a
/// miss falls back to.
fn missing_repo(err: &PlatformError) -> bool {
    let PlatformError::GraphQl { errors, .. } = err else {
        return false;
    };
    errors.has_code("REPOSITORY_NOT_FOUND")
        || errors
            .0
            .iter()
            .any(|err| err.message.contains("unable to find repository"))
}

/// reword.
fn already_exists(err: &PlatformError) -> bool {
    matches!(err, PlatformError::GraphQl { errors, .. }
        if errors.has_code("REPOSITORY_ALREADY_EXISTS"))
}

fn installation_of(plan: &gh::Plan) -> i64 {
    match plan {
        gh::Plan::Create { installation, .. } | gh::Plan::Adopt { installation, .. } => {
            *installation
        }
    }
}

fn repo_name_of(plan: &gh::Plan) -> &str {
    match plan {
        gh::Plan::Create { name, .. } | gh::Plan::Adopt { name, .. } => name,
    }
}

/// Resolves the account link and works out what to do with GitHub.
///
/// Answering: which account, which repository, and does it exist.
fn plan_github(
    platform: &dyn Platform,
    ask: &dyn Ask,
    args: &Link,
    app_name: &str,
    repo_root: Option<&Path>,
) -> Result<(AccountLink, gh::Planned), LinkError> {
    let link = github_account_link(platform, ask)?;

    let inputs = gh::Inputs {
        flag: args.github.as_ref().and_then(Option::as_deref),
        origin: github_origin(repo_root)?,
        app_name,
    };

    match gh::plan(&link, &inputs, ask) {
        Ok(plan) => Ok((link, plan)),
        // The App is installed, just not where this needs it. That is the same
        // browser page as a first-time link and the same one-time cost, so it is
        // offered rather than refused.
        Err(err) if needs_wider_access(&err) => {
            let link = widen_github_access(platform, ask, &err)?;
            let plan = gh::plan(&link, &inputs, ask)?;
            Ok((link, plan))
        }
        Err(err) => Err(err.into()),
    }
}

/// Points an app that is already linked at a GitHub repository.
///
/// Only adopting is possible here. `connectGitHubRepo` resolves the repository
/// through the installation and fails if it is not there, so a repository that
/// does not exist yet has to be made on GitHub first.
fn connect_to_github(
    platform: &dyn Platform,
    ask: &dyn Ask,
    probe: &dyn Remotes,
    args: &Link,
    app: &App,
    layout: &Layout<'_>,
) -> Result<Deploys, LinkError> {
    let (app_root, repo_root) = (layout.root, layout.repo);
    let (link, gh::Planned { plan, named }) =
        plan_github(platform, ask, args, &app.name, repo_root)?;

    // The create/adopt distinction does not apply here: connecting is the only
    // thing this mutation does, and the platform resolves the repository against
    // GitHub itself. Refusing up front on a missing repository would be reading
    // absence out of a list that cannot show it.
    let (installation, account, name) = match plan {
        gh::Plan::Adopt {
            installation,
            account,
            name,
        }
        | gh::Plan::Create {
            installation,
            account,
            name,
        } => (installation, account, name),
    };
    let repo = format!("{account}/{name}");

    // Asked once, here, and used twice: whether an absent `origin` is safe to
    // point at, and — if the platform refuses the repository — whether it was
    // ever there to refuse.
    let seen = inspect_repo(probe, app_root, repo_root, &repo);

    // Already pointing there: connecting again would be a no-op on the platform
    // and a lie in the report, which says what this run changed. Asked before
    // the question below, since there is nothing to agree to.
    let deploys = Deploys::FromGitHub {
        repo: repo.clone(),
        is_empty: matches!(seen, git::Remote::Answered { empty: true }),
    };
    if platform.github_link(&app.slug)?.repo().as_deref() == Some(repo.as_str()) {
        return Ok(deploys);
    }

    // Repo name based on app name, the user did not specifically choose it,
    // lets verify that this is what the user wants.
    if named == gh::Named::AppName {
        if !ask.interactive() {
            return Err(LinkError::UnnamedRepo { repo });
        }
        if !ask.connect_repo(&repo, &app.name) {
            return Err(LinkError::Declined);
        }
    }

    platform
        .connect_github_repo(&cloud_github::ConnectRepo {
            app_slug: &app.slug,
            account_link: &link.id,
            installation,
            repo_name: &name,
        })
        .map_err(|err| refused_repo(platform, err, &repo, seen))?;
    Ok(deploys)
}

/// The GitHub repository `origin` points at, when it points at one.
///
/// Restricted to `github.com`, and that restriction runs deeper than this
/// function. An installation carries no host, and the whole `--github` path —
/// account link, installations, `createApp`, `connectGitHubRepo` — is
/// github.com's; connecting a GitHub Enterprise repository goes through a
/// different surface entirely, which nothing here calls. So a GHE `origin` is
/// left unmatched rather than half-matched: guessing would risk adopting a
/// repository that merely shares an owner's name, on a host we could not
/// connect anyway.
fn github_origin(repo_root: Option<&Path>) -> Result<Option<(String, String)>, LinkError> {
    let Some(root) = repo_root else {
        return Ok(None);
    };

    let origin = git::remotes(root)?
        .into_iter()
        .find(|(name, _)| name == remote::ORIGIN)
        .map(|(_, url)| url);

    Ok(origin
        .and_then(|url| remote::repo_in(&url))
        .filter(|(host, _, _)| host == "github.com")
        .map(|(_, owner, name)| (owner, name)))
}

/// Whether this refusal is one more GitHub access would fix.
fn needs_wider_access(err: &GitHubError) -> bool {
    matches!(
        err,
        GitHubError::UnknownAccount { .. } | GitHubError::NoInstallation
    )
}

/// Sends the user to GitHub to widen what the App reaches, then re-reads.
///
/// Distinct from starting a link: an account link already exists here, and
/// beginning a new one would *delete* it. `updateGitHubPermissions` extends the
/// grant instead — and the link that comes back has a new id, which is why this
/// returns the freshly read one rather than the one it was called with.
fn widen_github_access(
    platform: &dyn Platform,
    ask: &dyn Ask,
    reason: &GitHubError,
) -> Result<AccountLink, LinkError> {
    let wanted = match reason {
        GitHubError::UnknownAccount { account, known } => (Some(account.as_str()), known.clone()),
        _ => (None, Vec::new()),
    };
    let (account, known) = wanted;

    let attempt = platform.widen_github_link()?;

    if !ask.interactive() || !ask.install_github(account, &known) {
        return Err(LinkError::GitHubAccessNeeded {
            url: attempt.redirect_url,
        });
    }

    ask.open_browser(&attempt.redirect_url);
    eprintln!("Waiting for authorization in your browser...");

    // Waiting on the *account* rather than on a link, because a link is already
    // there. Whatever comes back is a different record — completing a link
    // replaces the previous one — so the link is re-read once the wait is over,
    // never carried across it.
    wait_for_browser(|| {
        let Some(installed) = platform.github_installed_accounts()? else {
            return Ok(None);
        };
        let reaches = match account {
            Some(account) => installed.reaches(account),
            None => !installed.accounts.is_empty(),
        };
        if !reaches {
            return Ok(None);
        }
        // Landed — so read the tree, which is what decides whether a repository
        // is created or adopted. A link that is not there on this read is one
        // being replaced underneath us, and the next ask will find it.
        Ok(platform.github_account_link()?)
    })
}

/// The GitHub account link, taking the browser trip when there is not one.
///
/// The only place this CLI may need a person mid-command, and the shape follows
/// from that. On a terminal it opens the browser and waits. Off one it stops and
/// hands back the URL — blocking an agent's turn for half an hour to wait on a
/// human is worse than asking it to come back, and the attempt outlives the
/// process, so the human clicks and the next run finds the finished link.
///
/// Either way it happens once per *account*: the link belongs to the user, so
/// every app after the first needs no browser at all.
fn github_account_link(platform: &dyn Platform, ask: &dyn Ask) -> Result<AccountLink, LinkError> {
    if let Some(link) = platform.github_account_link()?
        && !link.installations.is_empty()
    {
        return Ok(link);
    }
    // Authorised but installed nowhere. The same page fixes it, so fall
    // through rather than reporting a state the user cannot act on.

    let attempt = platform.begin_github_link()?;

    if !ask.interactive() {
        return Err(LinkError::GitHubBrowser {
            url: attempt.redirect_url,
        });
    }

    eprintln!("GitHub is not connected to your Encore account yet.");
    ask.open_browser(&attempt.redirect_url);
    eprintln!("Waiting for authorization in your browser...");

    wait_for_browser(|| match platform.github_installed_accounts()? {
        None => Ok(None),
        Some(installed) if !installed.accounts.is_empty() => Ok(platform.github_account_link()?),
        // The link completed with nothing installed. Waiting longer will not
        // change that — an organisation owner may still have to approve the
        // installation — so say what happened rather than time out.
        Some(_) => Err(GitHubError::NoInstallation.into()),
    })
}

/// Waits for a browser trip to land, or for the attempt to expire.
///
/// `poll` reports `None` while nothing has happened yet, and may report an error
/// to end the wait early.
fn wait_for_browser<T>(
    mut poll: impl FnMut() -> Result<Option<T>, LinkError>,
) -> Result<T, LinkError> {
    let deadline = std::time::Instant::now() + pace::EXPIRY;
    let mut gap = pace::POLL;
    let mut trouble: Option<PlatformError> = None;

    while std::time::Instant::now() < deadline {
        std::thread::sleep(gap);
        gap = (gap * 2).min(pace::POLL_MAX);

        match poll() {
            Ok(Some(landed)) => return Ok(landed),
            Ok(None) => {}
            Err(LinkError::Platform(err)) if err.is_transient() => {
                if trouble.is_none() {
                    eprintln!("The Encore platform is temporarily unreachable; still waiting...");
                }
                trouble = Some(err);
            }
            Err(err) => return Err(err),
        }
    }

    match trouble {
        Some(err) => Err(err.into()),
        None => Err(LinkError::GitHubTimedOut),
    }
}

/// Records the relative app root in the repository.
///
/// Two routes leave it wrong. `connectGitHubRepo` has no field for it, so
/// connecting a repository to an app that already exists cannot carry one; and
/// `createGitHubRepo` has none either, so an app whose repository this run
/// created is recorded at the repository root however deep it really sits.
/// `POST /apps` and `importGitHubRepo` both carry it and need no correction,
/// which is why this compares rather than always writing.
///
/// The rule is narrow, because the value affects everyone who deploys the app:
///
/// * No repository here means no evidence, so nothing is sent.
/// * The platform's default (`.`, or nothing at all) is not an answer, so a
///   subdirectory found here replaces it.
/// * A *different* subdirectory is somebody else's answer, and this checkout is
///   in no position to overrule it, warn not write.
fn settle_app_root(
    platform: &dyn Platform,
    app_root: &Path,
    repo_root: Option<&Path>,
    app: &App,
    warnings: &mut Vec<String>,
) -> Result<Vec<String>, LinkError> {
    if repo_root.is_none() {
        return Ok(Vec::new());
    }

    let local = app_root_dir(app_root, repo_root);
    let recorded = match app.app_root_relpath.trim() {
        // The platform stores `.` for the repository root, and an older app may
        // carry nothing at all; both mean the same thing.
        "" => ".",
        recorded => recorded,
    };

    if recorded == local {
        return Ok(Vec::new());
    }

    if recorded != "." {
        warnings.push(format!(
            "{} builds from {recorded}, but this checkout is in {local}; \
             update it in the Platform Dashboard if {local} is correct",
            app.slug
        ));
        return Ok(Vec::new());
    }

    platform.set_app_root(&app.slug, &local)?;
    Ok(vec![format!(
        "  app root         recorded {local} as the deploy build directory"
    )])
}

/// Brings `origin` into line with the repository the app deploys from, as far as
/// it is ours to.
///
/// If the repository holds nothing yet we consider it safe to set as origin,
/// otherwise report how to set it up and leave it to the user.
///
/// Warns if origin already points to a different repository.
fn settle_origin(
    probe: &dyn Remotes,
    repo_root: &Path,
    app: &App,
    repo: &str,
    is_empty: bool,
    styled: bool,
    outcome: &mut Outcome,
) -> Result<Vec<String>, LinkError> {
    let existing = git::remotes(repo_root)?
        .into_iter()
        .find(|(name, _)| name == remote::ORIGIN)
        .map(|(_, url)| url);

    let Some(url) = existing else {
        if is_empty {
            // Ours to point: the repository holds nothing, so a push to it
            // cannot collide with anything.
            let url = origin_url(probe, repo_root, repo);
            git::run(repo_root, &["remote", "add", remote::ORIGIN, &url])?;
            return Ok(vec![format!(
                "  git              added the {} remote ({url})",
                remote::ORIGIN
            )]);
        }
        return Ok(vec![
            format!(
                "  note             no {} remote configured, so this checkout does not push to {repo}",
                remote::ORIGIN
            ),
            format!(
                "                   add one with: {}",
                command(styled).apply_to(format!(
                    "git remote add {} {}",
                    remote::ORIGIN,
                    origin_url(probe, repo_root, repo)
                ))
            ),
        ]);
    };

    let points_at = remote::repo_in(&url)
        .filter(|(host, _, _)| host == "github.com")
        .map(|(_, owner, name)| format!("{owner}/{name}"));

    if points_at.as_deref() == Some(repo) {
        return Ok(Vec::new());
    }

    // Includes a URL that could not be read: unable to confirm it is the right
    // repository is the same answer as knowing it is wrong, since both leave the
    // reader needing to check.
    outcome.warnings.push(format!(
        "{} points to {url}, but {} deploys from {repo}; pushing to {} will not trigger deploys",
        remote::ORIGIN,
        app.slug,
        remote::ORIGIN
    ));
    Ok(Vec::new())
}

/// Where the app sits, in the three forms this needs it.
///
/// They travel together because they are one fact: the directory holding
/// `encore.app.json`, the repository containing it, and the path between them that
/// the platform stores.
struct Layout<'a> {
    /// The directory holding `encore.app.json`.
    root: &'a Path,
    /// That directory relative to the repository root, as the platform records
    /// it. `.` when the app *is* the repository, or when there is none.
    relative: String,
    /// The repository root, when this is in one at all.
    repo: Option<&'a Path>,
}

/// Asking a repository we do not have what it holds.
///
/// A trait for one reason: the real implementation talks to github.com, and a
/// test that did would be slow, flaky, and dependent on a repository existing.
trait Remotes {
    fn inspect(&self, dir: &Path, url: &str) -> git::Remote;
}

/// Git, which is the only thing that can answer this.
#[cfg(not(test))]
struct Git;

#[cfg(not(test))]
impl Remotes for Git {
    fn inspect(&self, dir: &Path, url: &str) -> git::Remote {
        git::inspect_remote(dir, url)
    }
}

/// Answers nothing, which is what every caller must already cope with.
#[cfg(test)]
struct Unreachable;

#[cfg(test)]
impl Remotes for Unreachable {
    fn inspect(&self, _dir: &Path, _url: &str) -> git::Remote {
        git::Remote::Silent
    }
}

/// The probe an ordinary run uses.
///
/// Under test it is `Unreachable`, so no test reaches a network by accident;
/// the ones that are *about* the probe pass their own to [`execute_probing`].
#[cfg(not(test))]
fn probing() -> &'static dyn Remotes {
    &Git
}

#[cfg(test)]
fn probing() -> &'static dyn Remotes {
    &Unreachable
}

/// What git says about the repository an app deploys from.
///
/// The URL matters. `origin`, when it points at that repository, is the one the
/// user has already made work — their protocol, their credentials. Otherwise an
/// https URL, which is the form that answers for a public repository without
/// any credentials at all.
fn inspect_repo(
    probe: &dyn Remotes,
    app_root: &Path,
    repo_root: Option<&Path>,
    repo: &str,
) -> git::Remote {
    let dir = repo_root.unwrap_or(app_root);

    let origin = repo_root.and_then(|root| {
        let remotes = git::remotes(root).ok()?;
        let (_, url) = remotes
            .into_iter()
            .find(|(name, _)| name == remote::ORIGIN)?;
        let (host, owner, name) = remote::repo_in(&url)?;
        (host == "github.com" && format!("{owner}/{name}") == repo).then_some(url)
    });

    let url = origin.unwrap_or_else(|| format!("https://github.com/{repo}.git"));
    probe.inspect(dir, &url)
}

/// The two ways to write a GitHub remote.
///
/// Which one a person can actually push with is a property of their machine —
/// an ssh key, or a credential helper holding a token — not of the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Ssh,
    Https,
}

impl Form {
    /// How this form writes `owner/name`.
    fn url(self, repo: &str) -> String {
        match self {
            Form::Ssh => format!("git@github.com:{repo}.git"),
            Form::Https => format!("https://github.com/{repo}.git"),
        }
    }

    /// Which form `url` is written in, as far as it matters here.
    fn of(url: &str) -> Form {
        match url.starts_with("http://") || url.starts_with("https://") {
            true => Form::Https,
            false => Form::Ssh,
        }
    }
}

/// The URL to give an `origin` that is not there yet.
///
/// A github.com remote already in this repository settles it: whatever form that
/// one is written in is a form this person pushes with, here, today.
///
/// Failing that, ask. `git ls-remote` against each form says which one this
/// machine can actually reach — an ssh key that exists, or a credential helper
/// holding a token — and a URL that has just answered is not a guess. Ssh is
/// tried first only because it decides ties, and a repository this command
/// creates is private, where an unauthenticated https read fails.
///
/// Note what does *not* need reading: `url.<base>.insteadOf`. Git applies those
/// rewrites when it uses a remote, not when it is written, so a person who has
/// them is served by either form.
fn origin_url(probe: &dyn Remotes, dir: &Path, repo: &str) -> String {
    if let Some(form) = existing_form(dir) {
        return form.url(repo);
    }

    for form in [Form::Ssh, Form::Https] {
        let url = form.url(repo);
        if probe.inspect(dir, &url) != git::Remote::Silent {
            return url;
        }
    }

    // Neither answered — no network, most likely. The URL is printed either way,
    // so a wrong guess here is visible rather than silent.
    Form::Ssh.url(repo)
}

/// The form of any github.com remote this repository already has.
fn existing_form(dir: &Path) -> Option<Form> {
    git::remotes(dir).ok()?.into_iter().find_map(|(_, url)| {
        let (host, _, _) = remote::repo_in(&url)?;
        (host == "github.com").then(|| Form::of(&url))
    })
}

/// Whether that repository holds nothing yet.
///
/// A repository that will not answer is treated as holding something, which is
/// the answer that changes nothing about what this command already did.
fn repo_is_empty(
    probe: &dyn Remotes,
    app_root: &Path,
    repo_root: Option<&Path>,
    repo: &str,
) -> bool {
    matches!(
        inspect_repo(probe, app_root, repo_root, repo),
        git::Remote::Answered { empty: true }
    )
}

/// The style for a command the reader is meant to type.
fn command(styled: bool) -> console::Style {
    console::Style::new().bold().force_styling(styled)
}

/// The command to run next, when there is one worth naming.
fn next_step(
    app_root: &Path,
    deploys: &Deploys,
    no_remote: bool,
    styled: bool,
    outcome: &mut Outcome,
) -> Result<Option<String>, LinkError> {
    let command = command(styled);

    // An empty repository deploys nothing until something is pushed to it, so
    // that push is the one thing left to do — and worth naming, because nothing
    // happens until it is done.
    if let Deploys::FromGitHub { is_empty, .. } = deploys {
        return Ok(is_empty.then(|| {
            format!(
                "Next: {}",
                command.apply_to(format!("git push -u {} HEAD", remote::ORIGIN))
            )
        }));
    }

    if no_remote {
        return Ok(None);
    }

    // git's own answer to pushing an unborn branch is `src refspec main does not
    // match any`, which explains nothing — so the empty repository is worth
    // catching here rather than leaving to the push.
    // A branch with no upstream is refused a bare `git push encore` under git's
    // default `push.default`, so the first push sets it.
    let push = if git::has_upstream(app_root) {
        format!("git push {}", remote::NAME)
    } else {
        format!("git push -u {} HEAD", remote::NAME)
    };

    if !git::has_commits(app_root)? {
        return Ok(Some(format!(
            "Next: commit your work, then {} to deploy",
            command.apply_to(push)
        )));
    }

    if !helper_installed(&remote::scheme()) {
        outcome.warnings.push(format!(
            "the {} remote is configured, but `git push {}` requires the git-remote-{} helper on your \
             PATH; install it alongside the encore binary",
            remote::NAME,
            remote::NAME,
            remote::scheme()
        ));
    }

    Ok(Some(format!("Next: {}", command.apply_to(push))))
}

/// Whether git could find the remote helper for `scheme`.
///
/// Git resolves a helper by executable name — `git-remote-encore` for an
/// `encore://` URL — searching `PATH`, so this asks the same question git will.
/// Without it a push fails with `git: 'remote-encore' is not a git command`,
/// which gives no hint that an Encore component is what is missing.
fn helper_installed(scheme: &str) -> bool {
    let name = format!("git-remote-{scheme}");
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };

    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(&name);
        candidate.is_file() || candidate.with_extension("exe").is_file()
    })
}

#[cfg(test)]
pub(super) mod test_double {
    use super::*;
    use std::cell::RefCell;

    /// One `create_with_github` call: the app's name, the `owner/name` it was
    /// pointed at, whether that was created or adopted, whether it is public,
    /// and the app root sent with it — `.` for a created repository, which is
    /// the platform's limitation rather than a choice.
    pub type GitHubCreate = (String, String, &'static str, bool, String);

    /// A platform with its answers written down in advance.
    #[derive(Default)]
    pub struct Fake {
        /// What `list` returns, and what `get` looks in.
        pub apps: Vec<App>,
        /// What `create` returns.
        pub creates: Option<App>,
        /// What `github_link` returns.
        pub github: GitHubLink,
        /// Every `create` call, as `(name, app_root_dir)`.
        pub created: RefCell<Vec<(String, String)>>,
        /// What `orgs` returns.
        pub orgs: Vec<Org>,
        /// Whether `orgs` fails instead.
        pub orgs_unreachable: bool,
        /// How many times `orgs` was asked.
        pub orgs_listed: std::cell::Cell<u32>,
        /// The organization each app was created in, by either `create`.
        pub created_in: RefCell<Vec<Option<String>>>,
        /// Every `set_app_root` call, as `(app id, relpath)`.
        pub roots: RefCell<Vec<(String, String)>>,
        /// What `github_account_link` returns. `None` is the state before the
        /// browser step has ever been completed.
        pub account_link: Option<AccountLink>,
        /// Whether the widen-access mutation was reached.
        pub widened: std::cell::Cell<bool>,
        /// Every `connect_github_repo` call, as `(app slug, repo name)`.
        pub connected: RefCell<Vec<(String, String)>>,
        /// What `github_account_link` returns *after* widening, standing in for
        /// the human finishing on github.com. `None` leaves the answer
        /// unchanged, which is the flow that never completes.
        pub account_link_after_widening: Option<AccountLink>,
        /// Every `create_with_github` call.
        pub github_created: RefCell<Vec<GitHubCreate>>,
        /// Repository names the platform refuses to create because they are
        /// already there — the state a truncated listing cannot show.
        pub repo_already_exists: Vec<String>,
        /// Repository names `connect_github_repo` cannot resolve, in the words
        /// the platform's resolver actually uses.
        pub repo_missing: Vec<String>,
        /// Failures the next polls will hit before answering, newest last.
        pub poll_failures: RefCell<Vec<PlatformError>>,
        /// How many times the poll was asked.
        pub polls: std::cell::Cell<u32>,
        /// How many asks answer "not yet" before the browser trip lands, so a
        /// test can be about a wait rather than about an instant.
        pub slow_browser: u32,
        /// How many times the whole link — installations and their repositories
        /// — was read.
        pub full_reads: std::cell::Cell<u32>,
    }

    impl Fake {
        /// A platform holding one app, reachable by slug.
        pub fn holding(app: App) -> Self {
            Fake {
                apps: vec![app],
                ..Default::default()
            }
        }

        /// A platform that will create `app`.
        pub fn creating(app: App) -> Self {
            Fake {
                creates: Some(app),
                ..Default::default()
            }
        }
    }

    impl Fake {
        /// A platform with GitHub already connected.
        pub fn with_github(link: AccountLink, creates: App) -> Self {
            Fake {
                account_link: Some(link),
                creates: Some(creates),
                ..Default::default()
            }
        }
    }

    impl Platform for Fake {
        fn github_account_link(&self) -> Result<Option<AccountLink>, PlatformError> {
            self.full_reads.set(self.full_reads.get() + 1);
            if self.widened.get()
                && let Some(wider) = &self.account_link_after_widening
            {
                return Ok(Some(wider.clone()));
            }
            Ok(self.account_link.clone())
        }

        fn github_installed_accounts(&self) -> Result<Option<InstalledAccounts>, PlatformError> {
            self.polls.set(self.polls.get() + 1);
            if let Some(err) = self.poll_failures.borrow_mut().pop() {
                return Err(err);
            }
            // Still in the browser: the state before widening, whatever the
            // widen mutation has already been told.
            let link = match self.polls.get() <= self.slow_browser {
                true => self.account_link.clone(),
                false => self.github_account_link()?,
            };
            Ok(link.map(|link| InstalledAccounts {
                link_id: link.id,
                accounts: link
                    .installations
                    .into_iter()
                    .map(|inst| inst.account_name)
                    .collect(),
            }))
        }

        fn begin_github_link(&self) -> Result<LinkAttempt, PlatformError> {
            Ok(LinkAttempt {
                id: "acl_new".to_owned(),
                redirect_url: "https://github.com/apps/encoredev/installations/new?state=acl_new"
                    .to_owned(),
            })
        }

        fn widen_github_link(&self) -> Result<LinkAttempt, PlatformError> {
            self.widened.set(true);
            Ok(LinkAttempt {
                id: "acl_wider".to_owned(),
                redirect_url: "https://github.com/apps/encoredev/installations/new?state=acl_wider"
                    .to_owned(),
            })
        }

        fn create_with_github(
            &self,
            name: &str,
            target: &cloud_github::Target<'_>,
        ) -> Result<App, PlatformError> {
            let (repo, kind, public, root) = match target.repo {
                cloud_github::NewRepo::Create { name, public } => {
                    (name.to_owned(), "create", public, ".".to_owned())
                }
                cloud_github::NewRepo::Adopt { name, app_root_dir } => {
                    (name.to_owned(), "adopt", false, app_root_dir.to_owned())
                }
            };
            self.created_in
                .borrow_mut()
                .push(target.org.map(str::to_owned));
            self.github_created.borrow_mut().push((
                name.to_owned(),
                repo.clone(),
                kind,
                public,
                root,
            ));
            if kind == "create" && self.repo_already_exists.contains(&repo) {
                return Err(PlatformError::GraphQl {
                    operation: "CreateAppWithGitHub".to_owned(),
                    errors: encore_platform::graphql::GraphQlErrors(vec![
                        serde_json::from_value(serde_json::json!({
                            "message": "Repository already exists",
                            "extensions": { "code": "REPOSITORY_ALREADY_EXISTS" }
                        }))
                        .unwrap(),
                    ]),
                });
            }
            Ok(self
                .creates
                .clone()
                .expect("test did not say what `create_with_github` returns"))
        }

        fn connect_github_repo(
            &self,
            repo: &cloud_github::ConnectRepo<'_>,
        ) -> Result<(), PlatformError> {
            if self.repo_missing.iter().any(|name| name == repo.repo_name) {
                return Err(PlatformError::GraphQl {
                    operation: "ConnectGitHubRepo".to_owned(),
                    errors: encore_platform::graphql::GraphQlErrors(vec![
                        serde_json::from_value(serde_json::json!({
                            "message": "unable to find repository: get installation \
                                repository: GET https://api.github.com/repos/fredr/x: \
                                404 Not Found []"
                        }))
                        .unwrap(),
                    ]),
                });
            }
            self.connected
                .borrow_mut()
                .push((repo.app_slug.to_owned(), repo.repo_name.to_owned()));
            Ok(())
        }

        fn get(&self, id: &str) -> Result<Option<App>, PlatformError> {
            Ok(self
                .apps
                .iter()
                .find(|app| app.slug == id || app.eid == id)
                .cloned())
        }

        fn list(&self) -> Result<Vec<App>, PlatformError> {
            Ok(self.apps.clone())
        }

        fn orgs(&self) -> Result<Vec<Org>, PlatformError> {
            self.orgs_listed.set(self.orgs_listed.get() + 1);
            if self.orgs_unreachable {
                return Err(PlatformError::GraphQl {
                    operation: "ListOrgs".to_owned(),
                    errors: encore_platform::graphql::GraphQlErrors(vec![
                        serde_json::from_value(serde_json::json!({"message": "not now"})).unwrap(),
                    ]),
                });
            }
            Ok(self.orgs.clone())
        }

        fn create(
            &self,
            name: &str,
            app_root_dir: &str,
            org: Option<&str>,
        ) -> Result<App, PlatformError> {
            self.created_in.borrow_mut().push(org.map(str::to_owned));
            self.created
                .borrow_mut()
                .push((name.to_owned(), app_root_dir.to_owned()));
            Ok(self
                .creates
                .clone()
                .expect("test did not say what `create` returns"))
        }

        fn set_app_root(&self, id: &str, relpath: &str) -> Result<(), PlatformError> {
            self.roots
                .borrow_mut()
                .push((id.to_owned(), relpath.to_owned()));
            Ok(())
        }

        fn github_link(&self, _id: &str) -> Result<GitHubLink, PlatformError> {
            Ok(self.github.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::prompt::test_double::Scripted;
    use super::test_double::Fake;
    use super::*;
    use crate::git::test_repo::Repo;

    /// Links with nothing to ask on, which is what most of these tests want.
    fn link(app_root: &Path, args: &Link, platform: &dyn Platform) -> Result<Outcome, LinkError> {
        execute_with(app_root, args, platform, &prompt::Silent)
    }

    fn app(slug: &str, name: &str) -> App {
        App {
            slug: slug.to_owned(),
            name: name.to_owned(),
            ..Default::default()
        }
    }

    /// A repository holding an Encore app, with `id` recorded when given.
    fn linked_repo(id: Option<&str>) -> Repo {
        let repo = Repo::new();
        AppManifest::create(repo.path()).unwrap();
        if let Some(id) = id {
            AppManifest::set_app_id(repo.path(), id).unwrap();
        }
        repo
    }

    /// `--attach <id>` when given an id, and a bare `encore platform link`
    /// otherwise.
    fn args(attach: Option<&str>) -> Link {
        Link {
            attach: attach.map(|id| Some(id.to_owned())),
            ..Default::default()
        }
    }

    /// `--attach` with no value: attach to whatever this directory should be
    /// attached to.
    fn attach_bare() -> Link {
        Link {
            attach: Some(None),
            ..Default::default()
        }
    }

    /// `--new`: create even though an id may already be recorded.
    fn create() -> Link {
        Link {
            new: true,
            ..Default::default()
        }
    }

    fn recorded(repo: &Repo) -> String {
        AppManifest::load(repo.path()).unwrap().app_id
    }

    fn encore_remote(repo: &Repo) -> Option<String> {
        match remote::existing(repo.path()).unwrap() {
            remote::Existing::Encore { url, .. } => Some(url),
            _ => None,
        }
    }

    #[test]
    fn mcp_checkout_binding_retries_and_refuses_a_conflicting_push_url() {
        let repo = linked_repo(None);
        let app = app("shop-a4b2", "shop");
        let source = GitHubLink::default();
        let first = bind_checkout(repo.path(), &app, &source).unwrap();
        assert_eq!(first["first_push"], FIRST_PUSH);
        assert_eq!(first, bind_checkout(repo.path(), &app, &source).unwrap());
        assert_eq!(recorded(&repo), app.slug);
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://shop-a4b2"));

        let other = linked_repo(None);
        git::run(
            other.path(),
            &[
                "config",
                "url.encore://wrong.insteadOf",
                "encore://shop-a4b2",
            ],
        )
        .unwrap();
        assert!(bind_checkout(other.path(), &app, &source).is_err());
        assert!(recorded(&other).is_empty());
        assert!(encore_remote(&other).is_none());
    }

    #[test]
    fn mcp_checkout_binding_checks_github_origin_and_monorepo_root() {
        let repo = linked_repo(None);
        let app = app("shop-a4b2", "shop");
        let github = GitHubLink {
            linked: true,
            owner: "acme".into(),
            name: "shop".into(),
            ..Default::default()
        };
        git::run(
            repo.path(),
            &["remote", "add", "origin", "git@github.com:acme/shop.git"],
        )
        .unwrap();
        git::run(
            repo.path(),
            &[
                "config",
                "remote.origin.pushurl",
                "git@github.com:other/shop.git",
            ],
        )
        .unwrap();
        assert!(bind_checkout(repo.path(), &app, &github).is_err());
        assert!(recorded(&repo).is_empty());
        git::run(repo.path(), &["config", "--unset", "remote.origin.pushurl"]).unwrap();
        for url in [
            "https://github.com:8443/acme/shop.git",
            "ssh://git@ssh.github.com:22/acme/shop.git",
            "https://ssh.github.com/acme/shop.git",
        ] {
            git::run(repo.path(), &["remote", "set-url", "origin", url]).unwrap();
            assert!(bind_checkout(repo.path(), &app, &github).is_err(), "{url}");
            assert!(recorded(&repo).is_empty());
        }
        for url in [
            "git://github.com/acme/shop.git",
            "github.com:acme/shop.git",
            "https://github.com:443/acme/shop.git",
            "ssh://git@github.com:22/acme/shop.git",
            "ssh://git@ssh.github.com:443/acme/shop.git",
        ] {
            git::run(repo.path(), &["remote", "set-url", "origin", url]).unwrap();
            git::run(
                repo.path(),
                &[
                    "remote",
                    "set-url",
                    "--push",
                    "origin",
                    "git@github.com:acme/shop.git",
                ],
            )
            .unwrap();
            assert!(bind_checkout(repo.path(), &app, &github).is_ok(), "{url}");
        }
        let repo = linked_repo(None);
        git::run(
            repo.path(),
            &["remote", "add", "origin", "git@github.com:acme/shop.git"],
        )
        .unwrap();
        let mut nested = app.clone();
        nested.app_root_relpath = "backend".into();
        assert!(bind_checkout(repo.path(), &nested, &github).is_err());
        assert!(recorded(&repo).is_empty());
        let binding = bind_checkout(repo.path(), &app, &github).unwrap();
        assert_eq!(binding["remote"], "origin");
        assert!(binding.get("first_push").is_none());
        assert_eq!(recorded(&repo), app.slug);
    }

    #[test]
    fn linking_an_unlinked_app_records_the_id_and_adds_the_remote() {
        let repo = linked_repo(None);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap();

        assert_eq!(recorded(&repo), "shop-a4b2");
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://shop-a4b2"));
        assert!(
            outcome.report.contains("Linked this app to shop-a4b2"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn an_id_that_cannot_be_reached_changes_nothing() {
        let repo = linked_repo(None);
        let platform = Fake::default();

        let err = link(repo.path(), &args(Some("nope-0000")), &platform).unwrap_err();

        assert!(matches!(err, LinkError::NoSuchApp { .. }), "{err:?}");
        assert_eq!(recorded(&repo), "", "the manifest was written anyway");
        assert_eq!(encore_remote(&repo), None);
    }

    #[test]
    fn relinking_to_the_same_id_needs_no_force() {
        let repo = linked_repo(Some("shop-a4b2"));
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap();

        assert!(
            outcome.report.contains("Already linked to shop-a4b2"),
            "{}",
            outcome.report
        );
        assert_eq!(recorded(&repo), "shop-a4b2");
    }

    #[test]
    fn replacing_a_different_id_needs_force() {
        let repo = linked_repo(Some("other-x9y1"));
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let err = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap_err();

        assert!(matches!(err, LinkError::AlreadyLinked { .. }), "{err:?}");
        assert_eq!(recorded(&repo), "other-x9y1", "the id was replaced anyway");
        // The message names which app it is linked to; the advice says how to
        // change that.
        assert!(err.to_string().contains("other-x9y1"), "{err}");
        assert!(err.hint().unwrap().contains("--force"), "{err:?}");
    }

    #[test]
    fn force_replaces_the_id_and_the_remote_together() {
        // The invariant: a manifest naming one app while `git push encore` sends
        // to another is the state worth never producing.
        let repo = linked_repo(Some("other-x9y1"));
        repo.git(&["remote", "add", remote::NAME, "encore://other-x9y1"]);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(
            repo.path(),
            &Link {
                force: true,
                ..args(Some("shop-a4b2"))
            },
            &platform,
        )
        .unwrap();

        assert_eq!(recorded(&repo), "shop-a4b2");
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://shop-a4b2"));
        assert!(
            outcome.report.contains("note"),
            "the re-keying went unmentioned: {}",
            outcome.report
        );
    }

    #[test]
    fn asking_for_nothing_in_an_unlinked_app_creates_one() {
        // The common path, and the reason it is the bare form: `app new shop`
        // then `encore platform link` should not need a flag to mean the obvious
        // thing.
        let repo = linked_repo(None);
        let platform = Fake::creating(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(None), &platform).unwrap();

        assert_eq!(platform.created.borrow().len(), 1, "nothing was created");
        assert!(outcome.report.contains(FIRST_PUSH), "{}", outcome.report);
        assert_eq!(recorded(&repo), "shop-a4b2");
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://shop-a4b2"));
        assert!(
            outcome.report.contains("Created the Encore app shop-a4b2"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn asking_for_nothing_in_a_linked_app_never_creates_a_second() {
        // The safety half of the same rule: creating over a recorded id is only
        // ever `--new`, so re-running this cannot orphan the databases named
        // after the old one.
        let repo = linked_repo(Some("shop-a4b2"));
        let platform = Fake {
            apps: vec![app("shop-a4b2", "shop")],
            creates: Some(app("second-c3d4", "shop")),
            ..Default::default()
        };

        let outcome = link(repo.path(), &args(None), &platform).unwrap();

        assert!(
            platform.created.borrow().is_empty(),
            "a second app was made"
        );
        assert_eq!(recorded(&repo), "shop-a4b2");
        assert!(
            outcome.report.contains("Already linked"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn attaching_with_no_id_uses_the_one_already_recorded() {
        // What a fresh clone of a team repo needs: the id travels in the
        // manifest, so all that is missing is the remote.
        let repo = linked_repo(Some("shop-a4b2"));
        let platform = Fake::holding(app("shop-a4b2", "shop"));
        let ask = Scripted::default();

        let outcome = execute_with(repo.path(), &attach_bare(), &platform, &ask).unwrap();

        // No picker: there was nothing to choose, the answer was recorded.
        assert!(!ask.asked("app"), "it asked despite knowing the answer");
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://shop-a4b2"));
        assert!(
            outcome.report.contains("Already linked"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn asking_for_nothing_in_a_linked_app_confirms_it() {
        // Idempotent, and says so rather than erroring: an agent that cannot
        // tell "already done" from "broken" retries forever.
        let repo = linked_repo(Some("shop-a4b2"));
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(None), &platform).unwrap();

        assert!(
            outcome.report.contains("Already linked"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn provisioning_names_the_app_after_the_directory() {
        let repo = linked_repo(None);
        let platform = Fake::creating(app("shop-a4b2", "shop"));

        link(repo.path(), &create(), &platform).unwrap();

        let created = platform.created.borrow();
        let (name, _) = &created[0];
        // The tempdir's name, normalized — whatever it happens to be, it has to
        // be a name the platform accepts.
        assert_eq!(cloud_app::check_app_name(name), Ok(()), "{name:?}");
        assert_eq!(recorded(&repo), "shop-a4b2");
    }

    #[test]
    fn an_explicit_name_is_checked_rather_than_normalized() {
        let repo = linked_repo(None);
        let platform = Fake::creating(app("shop-a4b2", "shop"));

        let err = link(
            repo.path(),
            &Link {
                new: true,
                name: Some("MyApp".to_owned()),
                ..Default::default()
            },
            &platform,
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::InvalidName { .. }), "{err:?}");
        assert!(
            platform.created.borrow().is_empty(),
            "it was created anyway"
        );
    }

    #[test]
    fn a_name_already_in_use_is_refused_rather_than_duplicated() {
        // Scenario 13: the previous attempt made the app but never recorded the
        // id. Provisioning again would leave two, and the slug's random suffix
        // means the second is indistinguishable from a deliberate one.
        let repo = linked_repo(None);
        let platform = Fake {
            apps: vec![app("shop-a4b2", "shop")],
            creates: Some(app("shop-c3d4", "shop")),
            ..Default::default()
        };

        let err = link(
            repo.path(),
            &Link {
                new: true,
                name: Some("shop".to_owned()),
                ..Default::default()
            },
            &platform,
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::NameInUse { .. }), "{err:?}");
        assert!(
            platform.created.borrow().is_empty(),
            "a second app was made"
        );
        // The message names the app already made, so a retry has somewhere to go
        // rather than only being told no.
        assert!(err.to_string().contains("shop-a4b2"), "{err}");
        assert!(err.hint().unwrap().contains("--name"), "{err:?}");
    }

    #[test]
    fn a_github_linked_app_gets_no_remote_and_is_told_why() {
        let repo = linked_repo(None);
        let platform = Fake {
            apps: vec![app("shop-a4b2", "shop")],
            github: GitHubLink {
                linked: true,
                owner: "fredr".to_owned(),
                name: "shop".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap();

        assert_eq!(encore_remote(&repo), None, "a remote was added anyway");
        assert!(
            outcome.report.contains("from GitHub (fredr/shop)"),
            "{}",
            outcome.report
        );
        // And nothing tells the user to push to a remote that is not there.
        assert!(!outcome.report.contains(FIRST_PUSH));
        assert!(!outcome.report.contains("Next:"), "{}", outcome.report);
    }

    /// A platform holding a GitHub-connected app.
    fn github_linked() -> Fake {
        Fake {
            apps: vec![app("shop-a4b2", "shop")],
            github: GitHubLink {
                linked: true,
                owner: "fredr".to_owned(),
                name: "shop".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn an_origin_pointing_at_the_right_repository_is_left_unmentioned() {
        // Nothing to do and nothing to say. Both spellings count as right, so a
        // checkout cloned over ssh is not nagged for it.
        for url in [
            "git@github.com:fredr/shop.git",
            "https://github.com/fredr/shop.git",
        ] {
            let repo = linked_repo(None);
            repo.git(&["remote", "add", remote::ORIGIN, url]);

            let outcome = link(repo.path(), &args(Some("shop-a4b2")), &github_linked()).unwrap();

            assert!(outcome.warnings.is_empty(), "{url}: {:?}", outcome.warnings);
            assert!(
                !outcome.report.contains("note"),
                "{url}: {}",
                outcome.report
            );
        }
    }

    #[test]
    fn no_origin_is_reported_with_the_command_that_would_add_one() {
        // Offered rather than run: which URL form works depends on how the
        // reader authenticates to GitHub, and a remote that looks configured but
        // cannot authenticate is worse than none.
        let repo = linked_repo(None);

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &github_linked()).unwrap();

        assert!(
            outcome.report.contains("no origin remote configured"),
            "{}",
            outcome.report
        );
        assert!(
            outcome
                .report
                .contains("git remote add origin git@github.com:fredr/shop.git"),
            "{}",
            outcome.report
        );
        // Not a warning: a checkout with no origin may be exactly what someone
        // wanted, so this is a note to act on rather than a problem to fix.
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        // And nothing was added behind their back.
        assert!(
            !git::remotes(repo.path())
                .unwrap()
                .iter()
                .any(|(name, _)| name == remote::ORIGIN),
            "an origin was created"
        );
    }

    #[test]
    fn an_origin_pointing_elsewhere_is_warned_about() {
        // The GitHub twin of a stale `encore` remote: you push to one
        // repository while the app deploys from another, and nothing else in
        // the output would say so.
        let repo = linked_repo(None);
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@github.com:someone/other.git",
        ]);

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &github_linked()).unwrap();

        let warning = outcome.warnings.join("\n");
        assert!(warning.contains("someone/other"), "{warning}");
        assert!(warning.contains("fredr/shop"), "{warning}");
        // Reported, never rewritten — origin is not Encore's to change.
        assert_eq!(
            repo.git(&["remote", "get-url", remote::ORIGIN]),
            "git@github.com:someone/other.git"
        );
    }

    #[test]
    fn the_same_path_on_another_host_is_still_the_wrong_repository() {
        let repo = linked_repo(None);
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@gitlab.com:fredr/shop.git",
        ]);

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &github_linked()).unwrap();

        assert!(
            !outcome.warnings.is_empty(),
            "a different host went unnoticed"
        );
    }

    #[test]
    fn moving_to_github_takes_the_stale_remote_with_it() {
        // Scenario 17: the remote exists exactly when the app deploys by push,
        // so once it does not, the remote is a trap rather than a spare.
        let repo = linked_repo(Some("shop-a4b2"));
        repo.git(&["remote", "add", remote::NAME, "encore://shop-a4b2"]);
        let platform = Fake {
            apps: vec![app("shop-a4b2", "shop")],
            github: GitHubLink {
                linked: true,
                owner: "fredr".to_owned(),
                name: "shop".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };

        let outcome = link(repo.path(), &args(None), &platform).unwrap();

        assert_eq!(encore_remote(&repo), None);
        assert!(
            outcome.report.contains("removed the encore remote"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn no_remote_skips_the_remote_entirely() {
        let repo = linked_repo(None);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(
            repo.path(),
            &Link {
                no_remote: true,
                ..args(Some("shop-a4b2"))
            },
            &platform,
        )
        .unwrap();

        assert_eq!(recorded(&repo), "shop-a4b2", "the id is still recorded");
        assert_eq!(encore_remote(&repo), None);
        assert!(outcome.report.contains("--no-remote"), "{}", outcome.report);
        assert!(!outcome.report.contains(FIRST_PUSH));
    }

    #[test]
    fn an_app_with_a_main_branch_skips_first_push_guidance() {
        let repo = linked_repo(None);
        let mut existing = app("shop-a4b2", "shop");
        existing.main_branch = Some("trunk".into());
        let binding = bind_checkout(repo.path(), &existing, &GitHubLink::default()).unwrap();
        assert!(binding.get("first_push").is_none());

        let platform = Fake::holding(existing);
        let outcome = link(repo.path(), &args(None), &platform).unwrap();
        assert!(!outcome.report.contains(FIRST_PUSH));
    }

    #[test]
    fn a_repository_with_no_commits_is_told_to_commit_first() {
        // git's own answer to pushing an unborn branch explains nothing.
        let repo = linked_repo(None);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap();

        assert!(
            outcome.report.contains("commit your work"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn a_repository_with_commits_is_told_to_push() {
        let repo = linked_repo(None);
        repo.commit();
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap();

        assert!(
            outcome.report.contains("Next: git push -u encore HEAD"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn a_branch_with_an_upstream_is_told_to_push_plainly() {
        let repo = linked_repo(None);
        repo.commit();
        git::set_upstream(repo.path(), remote::NAME).unwrap();
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let outcome = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap();

        assert!(
            outcome.report.contains("Next: git push encore\n")
                || outcome.report.ends_with("Next: git push encore"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn a_foreign_remote_stops_the_command_after_the_id_is_recorded() {
        // The id is written before the remote is touched, so the refusal leaves
        // a linked app rather than an app that exists only in the cloud.
        let repo = linked_repo(None);
        repo.git(&[
            "remote",
            "add",
            remote::NAME,
            "git@github.com:someone/else.git",
        ]);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let err = link(repo.path(), &args(Some("shop-a4b2")), &platform).unwrap_err();

        assert!(
            matches!(err, LinkError::Remote(RemoteError::Foreign { .. })),
            "{err:?}"
        );
        assert_eq!(recorded(&repo), "shop-a4b2");
    }

    #[test]
    fn an_app_in_a_subfolder_reports_its_path_and_uses_the_repository_remote() {
        // A monorepo: the platform is told which folder the app lives in, and
        // the remote goes on the repository, because remotes are per-repository.
        let repo = Repo::new();
        let app_root = repo.path().join("services").join("api");
        std::fs::create_dir_all(&app_root).unwrap();
        AppManifest::create(&app_root).unwrap();
        let platform = Fake::creating(app("api-a4b2", "api"));

        link(&app_root, &create(), &platform).unwrap();

        let created = platform.created.borrow();
        assert_eq!(created[0].1, "services/api", "wrong app root reported");
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://api-a4b2"));
    }

    /// A monorepo checkout: `encore.app.json` in `apps/shop`, the repository two
    /// directories up, and an `origin` on the repository as monorepos have.
    fn monorepo(id: Option<&str>) -> (Repo, std::path::PathBuf) {
        let repo = Repo::new();
        let app_root = repo.path().join("apps").join("shop");
        std::fs::create_dir_all(&app_root).unwrap();
        AppManifest::create(&app_root).unwrap();
        if let Some(id) = id {
            AppManifest::set_app_id(&app_root, id).unwrap();
        }
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@github.com:fredr/monorepo.git",
        ]);
        (repo, app_root)
    }

    /// An app the platform believes lives at the repository root.
    fn app_rooted_at(slug: &str, relpath: &str) -> App {
        App {
            slug: slug.to_owned(),
            name: slug.to_owned(),
            app_root_relpath: relpath.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn a_new_app_inside_a_monorepo_is_created_rooted_at_its_own_folder() {
        // The whole flow the monorepo case is: `encore app new` in `apps/`, then
        // `cloud link --github` in the app it made. Nothing records an id yet, so
        // this creates the app — and the repository is the monorepo `origin`
        // already points at, adopted with this app's folder as its root.
        let (_repo, app_root) = monorepo(None);
        let platform = Fake::with_github(
            account_link_holding("monorepo"),
            app_rooted_at("shop-a4b2", "apps/shop"),
        );

        execute_with(
            &app_root,
            &with_github(None),
            &platform,
            &Scripted::adopting(),
        )
        .unwrap();

        let created = platform.github_created.borrow();
        assert_eq!(created[0].1, "monorepo", "it made a repository per app");
        assert_eq!(created[0].2, "adopt");
        assert_eq!(created[0].4, "apps/shop", "wrong app root");
        // Sent at creation, so there is nothing left to reconcile afterwards.
        assert!(platform.roots.borrow().is_empty());
    }

    #[test]
    fn connecting_a_monorepo_app_records_the_folder_it_lives_in() {
        // The gap `connectGitHubRepo` leaves: it carries no app root, so without
        // this the platform goes on building the repository root and CI deploys
        // a directory with no `encore.app.json` in it.
        let (_repo, app_root) = monorepo(Some("shop-a4b2"));
        let mut platform = Fake::with_github(
            account_link_holding("monorepo"),
            app_rooted_at("shop-a4b2", "."),
        );
        platform.apps = vec![app_rooted_at("shop-a4b2", ".")];

        let outcome = execute_with(
            &app_root,
            &with_github(None),
            &platform,
            &Scripted::default(),
        )
        .unwrap();

        assert_eq!(
            platform.roots.borrow()[0],
            ("shop-a4b2".to_owned(), "apps/shop".to_owned())
        );
        assert!(
            outcome
                .report
                .contains("app root         recorded apps/shop"),
            "{}",
            outcome.report
        );
        // And it connected the repository `origin` names, not one per app.
        assert_eq!(platform.connected.borrow()[0].1, "monorepo");
    }

    #[test]
    fn a_folder_the_platform_already_records_is_left_alone() {
        let (_repo, app_root) = monorepo(Some("shop-a4b2"));
        let mut platform = Fake::with_github(
            account_link_holding("monorepo"),
            app_rooted_at("shop-a4b2", "apps/shop"),
        );
        platform.apps = vec![app_rooted_at("shop-a4b2", "apps/shop")];

        let outcome = execute_with(
            &app_root,
            &with_github(None),
            &platform,
            &Scripted::default(),
        )
        .unwrap();

        assert!(platform.roots.borrow().is_empty(), "it wrote it again");
        assert!(!outcome.report.contains("app root"), "{}", outcome.report);
    }

    #[test]
    fn a_different_folder_is_reported_rather_than_overwritten() {
        // Somebody answered this question already, and a checkout with a
        // different layout is in no position to overrule them.
        let (_repo, app_root) = monorepo(Some("shop-a4b2"));
        let mut platform = Fake::with_github(
            account_link_holding("monorepo"),
            app_rooted_at("shop-a4b2", "services/shop"),
        );
        platform.apps = vec![app_rooted_at("shop-a4b2", "services/shop")];

        let outcome = execute_with(
            &app_root,
            &with_github(None),
            &platform,
            &Scripted::default(),
        )
        .unwrap();

        assert!(platform.roots.borrow().is_empty(), "it overwrote it");
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(
            outcome.warnings[0].contains("builds from services/shop")
                && outcome.warnings[0].contains("apps/shop"),
            "{}",
            outcome.warnings[0]
        );
    }

    #[test]
    fn an_app_outside_a_repository_says_nothing_about_where_it_lives() {
        // `.` here is the absence of an answer, not an answer — sending it would
        // overwrite a path somebody set from a checkout that had one.
        let tmp = tempfile::tempdir().unwrap();
        AppManifest::create(tmp.path()).unwrap();
        AppManifest::set_app_id(tmp.path(), "shop-a4b2").unwrap();
        let mut platform = Fake::holding(app_rooted_at("shop-a4b2", "apps/shop"));
        platform.apps = vec![app_rooted_at("shop-a4b2", "apps/shop")];

        link(tmp.path(), &Link::default(), &platform).unwrap();

        assert!(platform.roots.borrow().is_empty(), "it clobbered the path");
    }

    #[test]
    fn the_command_to_run_next_is_set_apart_from_the_prose() {
        // The rest of a report is a record of what happened; this line is the
        // one instruction in it, and the only text the reader has to type.
        let deploys = Deploys::FromGitHub {
            repo: "fredr/shop".to_owned(),
            is_empty: true,
        };
        let ask = |styled| {
            let mut outcome = Outcome::new(String::new());
            next_step(Path::new("/nowhere"), &deploys, false, styled, &mut outcome)
                .unwrap()
                .unwrap()
        };

        // Unchanged where there is no terminal to colour, which is what a script
        // reading stdout gets.
        assert_eq!(ask(false), "Next: git push -u origin HEAD");

        let bold = ask(true);
        assert!(bold.contains("git push -u origin HEAD"), "{bold:?}");
        assert!(
            bold.starts_with("Next: \u{1b}["),
            "the label was styled instead of the command: {bold:?}"
        );
    }

    #[test]
    fn an_app_that_is_its_own_repository_reports_a_dot() {
        let repo = linked_repo(None);
        let platform = Fake::creating(app("shop-a4b2", "shop"));

        link(repo.path(), &create(), &platform).unwrap();

        assert_eq!(platform.created.borrow()[0].1, ".");
    }

    #[test]
    fn an_app_outside_any_repository_reports_a_dot_and_gets_one() {
        let tmp = tempfile::tempdir().unwrap();
        AppManifest::create(tmp.path()).unwrap();
        let platform = Fake::creating(app("shop-a4b2", "shop"));

        let outcome = link(tmp.path(), &create(), &platform).unwrap();

        assert_eq!(platform.created.borrow()[0].1, ".");
        assert!(
            tmp.path().join(".git").exists(),
            "no repository was created"
        );
        assert!(
            outcome.report.contains("initialized a git repository"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn the_reported_app_root_never_uses_a_backslash() {
        // Read by a Linux server: `services\api` would be recorded as one
        // strangely named directory rather than a path.
        let repo = Repo::new();
        let nested = repo.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();

        let reported = app_root_dir(&nested, Some(repo.path()));

        assert_eq!(reported, "a/b");
        assert!(!reported.contains('\\'), "{reported:?}");
    }

    #[test]
    fn the_picker_answers_when_nothing_named_an_app() {
        let repo = linked_repo(None);
        let platform = Fake::holding(app("shop-a4b2", "shop"));
        let ask = Scripted::choosing("shop-a4b2");

        let outcome = execute_with(repo.path(), &attach_bare(), &platform, &ask).unwrap();

        assert!(ask.asked("app"), "the picker was never offered");
        assert_eq!(recorded(&repo), "shop-a4b2");
        assert!(outcome.report.contains("shop-a4b2"), "{}", outcome.report);
    }

    #[test]
    fn a_declined_picker_earns_the_advice_that_names_the_flag() {
        let repo = linked_repo(None);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        // Escape at the picker answers nothing, which is the same answer as
        // having no terminal — so it gets the same advice.
        let err =
            execute_with(repo.path(), &attach_bare(), &platform, &Scripted::default()).unwrap_err();

        assert!(matches!(err, LinkError::NoTarget), "{err:?}");
        assert!(err.hint().unwrap().contains("--attach"));
        assert_eq!(recorded(&repo), "");
    }

    #[test]
    fn off_a_terminal_the_account_is_not_even_listed() {
        // The picker cannot be shown, so listing the account would be a network
        // round trip made only to throw the answer away.
        let repo = linked_repo(None);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let err = link(repo.path(), &attach_bare(), &platform).unwrap_err();

        assert!(matches!(err, LinkError::NoTarget), "{err:?}");
    }

    #[test]
    fn a_new_app_is_not_created_until_the_replacement_is_agreed_to() {
        // The order that matters most in this command: the question comes before
        // the app exists, so declining cannot leave one in the cloud that
        // nothing points at.
        let repo = linked_repo(Some("other-x9y1"));
        let platform = Fake::creating(app("shop-a4b2", "shop"));
        let ask = Scripted::default();

        let err = execute_with(repo.path(), &create(), &platform, &ask).unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert!(ask.asked("replace_id"), "it was never asked");
        assert!(
            platform.created.borrow().is_empty(),
            "an app was created and then abandoned"
        );
        assert_eq!(recorded(&repo), "other-x9y1");
    }

    #[test]
    fn declining_a_forced_relink_leaves_the_id_and_the_remote_alone() {
        let repo = linked_repo(Some("other-x9y1"));
        repo.git(&["remote", "add", remote::NAME, "encore://other-x9y1"]);
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        let err = execute_with(
            repo.path(),
            &Link {
                force: true,
                ..args(Some("shop-a4b2"))
            },
            &platform,
            &Scripted::default(),
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert_eq!(recorded(&repo), "other-x9y1");
        assert_eq!(encore_remote(&repo).as_deref(), Some("encore://other-x9y1"));
    }

    #[test]
    fn agreeing_lets_the_replacement_through() {
        let repo = linked_repo(Some("other-x9y1"));
        let platform = Fake::holding(app("shop-a4b2", "shop"));

        execute_with(
            repo.path(),
            &Link {
                force: true,
                ..args(Some("shop-a4b2"))
            },
            &platform,
            &Scripted::consenting(),
        )
        .unwrap();

        assert_eq!(recorded(&repo), "shop-a4b2");
    }

    #[test]
    fn nothing_is_confirmed_when_the_id_is_not_changing() {
        // An unlinked app has nothing to lose, and confirming an id already
        // recorded changes neither the manifest nor what is named after it.
        for id in [None, Some("shop-a4b2")] {
            let repo = linked_repo(id);
            let platform = Fake::holding(app("shop-a4b2", "shop"));
            let ask = Scripted::default();

            execute_with(repo.path(), &args(Some("shop-a4b2")), &platform, &ask).unwrap();

            assert!(!ask.asked("replace_id"), "asked needlessly for {id:?}");
        }
    }

    /// An account link whose one installation is on `account`.
    fn account_link_on(account: &str) -> AccountLink {
        use encore_platform::github::Installation;
        AccountLink {
            id: "acl_1".to_owned(),
            username: "fredr".to_owned(),
            installations: vec![Installation {
                id: 42,
                account_name: account.to_owned(),
                is_org: false,
                repositories: vec![],
            }],
        }
    }

    /// An account link with one personal installation holding `existing`.
    fn account_link() -> AccountLink {
        use encore_platform::github::{Installation, Repository};
        AccountLink {
            id: "acl_1".to_owned(),
            username: "fredr".to_owned(),
            installations: vec![Installation {
                id: 42,
                account_name: "fredr".to_owned(),
                is_org: false,
                repositories: vec![Repository {
                    id: 7,
                    owner: "fredr".to_owned(),
                    name: "existing".to_owned(),
                    private: true,
                    default_branch: "main".to_owned(),
                }],
            }],
        }
    }

    /// `--github`, optionally naming an account or an account and repository.
    fn with_github(repo: Option<&str>) -> Link {
        Link {
            github: Some(repo.map(str::to_owned)),
            ..Default::default()
        }
    }

    #[test]
    fn an_account_the_app_is_not_installed_on_offers_to_install_it() {
        // The gap: installations existed, just not on the account asked for, so
        // an earlier version refused without mentioning the one action that
        // helps. `updateGitHubPermissions` is the same browser page and the same
        // one-time cost as a first link.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("rs-hello2-a4b2", "rs-hello2"));
        // Declines at the prompt, so the URL comes back instead — the assertion
        // is that it was *offered*, which is what was missing.
        let ask = Scripted::default();

        let err = execute_with(
            repo.path(),
            &with_github(Some("someone-else")),
            &platform,
            &ask,
        )
        .unwrap_err();

        assert!(ask.asked("install_github"), "it was never offered");
        assert!(platform.widened.get(), "the widen mutation was not reached");
        // Not "GitHub is not connected": it is, just not to that account.
        assert!(!err.to_string().contains("not connected"), "{err}");
        assert!(
            matches!(err, LinkError::GitHubAccessNeeded { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn a_repository_missing_from_the_list_does_not_offer_to_install_anything() {
        // Issue as reported: `origin` naming a repository the list did not show
        // was treated as an access problem, so the command offered to install an
        // App that was already installed. The list is one page of a hundred; a
        // gap in it is not evidence of anything.
        let repo = linked_repo(None);
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@github.com:fredr/beyond-page-one.git",
        ]);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        let ask = Scripted::adopting();

        execute_with(repo.path(), &with_github(None), &platform, &ask).unwrap();

        assert!(
            !ask.asked("install_github"),
            "it offered to install an App that is already installed"
        );
        assert!(
            !platform.widened.get(),
            "it went to widen access needlessly"
        );
        // And it went ahead with the repository origin named.
        assert_eq!(platform.github_created.borrow()[0].1, "beyond-page-one");
        assert_eq!(platform.github_created.borrow()[0].2, "adopt");
    }

    #[test]
    fn accepting_the_install_waits_and_then_carries_on() {
        // The other half: the account appears while polling, and the command
        // finishes without being run twice. Polling looks for the *account*
        // rather than for a link, because a link was there all along.
        let repo = linked_repo(None);
        // Installed somewhere, just not on `fredr` — which is the state an
        // empty list would *not* reproduce: no installations at all takes the
        // first-time path instead.
        let mut platform = Fake::with_github(
            account_link_on("encoredev"),
            app("rs-hello2-a4b2", "rs-hello2"),
        );
        platform.account_link_after_widening = Some(account_link_on("fredr"));
        let ask = Scripted::installing();

        let outcome = execute_with(
            repo.path(),
            &Link {
                // Named explicitly so the assertion does not depend on what the
                // temporary directory happens to be called.
                name: Some("rs-hello2".to_owned()),
                ..with_github(Some("fredr"))
            },
            &platform,
            &ask,
        )
        .unwrap();

        assert!(platform.widened.get(), "it never went to widen access");
        assert!(
            ask.asked("open_browser"),
            "it never sent the browser anywhere"
        );
        // The repository took the app's name, since only the account was given.
        assert_eq!(platform.github_created.borrow()[0].1, "rs-hello2");
        assert!(
            outcome.report.contains("from GitHub (fredr/rs-hello2)"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn declining_the_install_hands_back_the_url_rather_than_stopping_flat() {
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));

        let err = execute_with(
            repo.path(),
            &with_github(Some("someone-else")),
            &platform,
            &Scripted::default(),
        )
        .unwrap_err();

        let LinkError::GitHubAccessNeeded { url } = &err else {
            panic!("{err:?}");
        };
        assert!(url.contains("installations/new"), "{url}");
        assert!(platform.github_created.borrow().is_empty());
    }

    #[test]
    fn off_a_terminal_the_install_is_reported_not_offered() {
        // Nothing to open a browser with, so the URL goes back — and the prompt
        // is never put, because there is nowhere to put it.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));

        let err = link(repo.path(), &with_github(Some("someone-else")), &platform).unwrap_err();

        assert!(
            matches!(err, LinkError::GitHubAccessNeeded { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn a_refusal_access_cannot_fix_is_not_sent_to_the_browser() {
        // A malformed value is a decision to change, not a permission to widen —
        // so it must not open anything.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        let ask = Scripted::default();

        let err =
            execute_with(repo.path(), &with_github(Some("fredr/")), &platform, &ask).unwrap_err();

        assert!(
            matches!(err, LinkError::GitHub(GitHubError::MalformedRepo { .. })),
            "{err:?}"
        );
        assert!(
            !ask.asked("install_github"),
            "it offered a browser for a typo"
        );
        assert!(!ask.asked("open_browser"), "it opened a browser for a typo");
        assert!(!platform.widened.get());
    }

    /// A platform holding a linked app, with GitHub connected to the account.
    fn linked_with_github(slug: &str) -> Fake {
        Fake {
            apps: vec![app(slug, slug)],
            account_link: Some(account_link_holding("rs-hello2")),
            ..Default::default()
        }
    }

    /// An account link whose installation holds `repo`.
    fn account_link_holding(repo: &str) -> AccountLink {
        use encore_platform::github::{Installation, Repository};
        AccountLink {
            id: "acl_1".to_owned(),
            username: "fredr".to_owned(),
            installations: vec![Installation {
                id: 42,
                account_name: "fredr".to_owned(),
                is_org: false,
                repositories: vec![Repository {
                    id: 7,
                    owner: "fredr".to_owned(),
                    name: repo.to_owned(),
                    private: true,
                    default_branch: "main".to_owned(),
                }],
            }],
        }
    }

    #[test]
    fn github_on_an_already_linked_app_connects_it_rather_than_being_ignored() {
        // The bug this fixes: `--github` only did anything while provisioning, so
        // on a linked app the flag was silently dropped and the command went on
        // to add the `encore` push remote as though GitHub had never come up.
        let repo = linked_repo(Some("rs-hello2-t922"));
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@github.com:fredr/rs-hello2.git",
        ]);
        repo.git(&["remote", "add", remote::NAME, "encore://rs-hello2-t922"]);
        let platform = linked_with_github("rs-hello2-t922");

        let outcome = link(repo.path(), &with_github(None), &platform).unwrap();

        // `origin` decided the repository, and the platform was told.
        assert_eq!(
            platform.connected.borrow()[0],
            ("rs-hello2-t922".to_owned(), "rs-hello2".to_owned())
        );
        assert!(
            outcome.report.contains("from GitHub (fredr/rs-hello2)"),
            "{}",
            outcome.report
        );
        // And the push remote is gone, because pushing is no longer how it
        // deploys — the old behaviour added one instead.
        assert_eq!(encore_remote(&repo), None, "the encore remote survived");
        assert!(
            outcome.report.contains("removed the encore remote"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn connecting_an_app_already_pointing_there_changes_nothing() {
        // Idempotent, and quiet about it: reporting a connection this run did not
        // make would be a lie about what happened.
        let repo = linked_repo(Some("rs-hello2-t922"));
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@github.com:fredr/rs-hello2.git",
        ]);
        let mut platform = linked_with_github("rs-hello2-t922");
        platform.github = GitHubLink {
            linked: true,
            owner: "fredr".to_owned(),
            name: "rs-hello2".to_owned(),
            ..Default::default()
        };

        let outcome = link(repo.path(), &with_github(None), &platform).unwrap();

        assert!(
            platform.connected.borrow().is_empty(),
            "it reconnected something already connected"
        );
        assert!(
            outcome.report.contains("from GitHub (fredr/rs-hello2)"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn connecting_a_repository_nothing_named_is_asked_about_first() {
        // `--github fredr` on a linked app with no origin: the repository is
        // arrived at by matching the app's name, and connecting it decides where
        // every deploy of the app comes from. Two names agreeing is not consent.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let platform = linked_with_github("rs-hello2-t922");
        let ask = Scripted::default();

        let err =
            execute_with(repo.path(), &with_github(Some("fredr")), &platform, &ask).unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert!(ask.asked("connect_repo"), "it was never asked");
        assert!(
            platform.connected.borrow().is_empty(),
            "it connected despite the refusal"
        );
    }

    #[test]
    fn off_a_terminal_a_repository_nothing_named_is_an_error_not_a_yes() {
        // The account picker already refuses to guess with nobody to ask; a
        // repository is no more inferable, and a CI job connecting the wrong one
        // is where it would go least noticed.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let platform = linked_with_github("rs-hello2-t922");

        let err = link(repo.path(), &with_github(Some("fredr")), &platform).unwrap_err();

        let LinkError::UnnamedRepo { repo } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(repo, "fredr/rs-hello2-t922");
        // The way out is in the hint, not in a retry of the same command.
        assert!(
            err.hint().unwrap().contains("--github <owner>/<name>"),
            "{:?}",
            err.hint()
        );
        assert!(
            platform.connected.borrow().is_empty(),
            "it connected anyway"
        );
    }

    #[test]
    fn agreeing_connects_the_repository_the_names_matched() {
        let repo = linked_repo(Some("rs-hello2-t922"));
        let platform = linked_with_github("rs-hello2-t922");

        execute_with(
            repo.path(),
            &with_github(Some("fredr")),
            &platform,
            &Scripted::connecting(),
        )
        .unwrap();

        assert_eq!(
            platform.connected.borrow()[0],
            ("rs-hello2-t922".to_owned(), "rs-hello2-t922".to_owned())
        );
    }

    #[test]
    fn the_repository_already_connected_is_not_asked_about() {
        // Nothing would change, so there is nothing to agree to — and a question
        // here would greet every re-run of a command that is already done.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let mut platform = linked_with_github("rs-hello2-t922");
        platform.github = GitHubLink {
            linked: true,
            owner: "fredr".to_owned(),
            name: "rs-hello2-t922".to_owned(),
            ..Default::default()
        };
        let ask = Scripted::default();

        execute_with(repo.path(), &with_github(Some("fredr")), &platform, &ask).unwrap();

        assert!(!ask.asked("connect_repo"), "it asked about a no-op");
        assert!(platform.connected.borrow().is_empty(), "it connected again");
    }

    #[test]
    fn a_repository_named_on_the_command_line_is_not_asked_about() {
        // Typing it *is* the answer. Asking again would make `--github` unusable
        // in exactly the places a flag is for.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let platform = linked_with_github("rs-hello2-t922");
        let ask = Scripted::default();

        execute_with(
            repo.path(),
            &with_github(Some("fredr/rs-hello2")),
            &platform,
            &ask,
        )
        .unwrap();

        assert!(!ask.asked("connect_repo"), "it asked about a named repo");
        assert_eq!(
            platform.connected.borrow()[0],
            ("rs-hello2-t922".to_owned(), "rs-hello2".to_owned())
        );
    }

    #[test]
    fn a_repository_origin_points_at_is_not_asked_about() {
        // `origin` is the user's own doing, and it names one repository rather
        // than resembling one.
        let repo = linked_repo(Some("rs-hello2-t922"));
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "git@github.com:fredr/rs-hello2.git",
        ]);
        let platform = linked_with_github("rs-hello2-t922");
        let ask = Scripted::default();

        execute_with(repo.path(), &with_github(None), &platform, &ask).unwrap();

        assert!(!ask.asked("connect_repo"), "it asked about `origin`");
        assert_eq!(
            platform.connected.borrow()[0],
            ("rs-hello2-t922".to_owned(), "rs-hello2".to_owned())
        );
    }

    /// A probe with its answer written down, standing in for the repository
    /// this run would otherwise reach over the network.
    struct Says {
        answer: git::Remote,
        /// When set, only URLs containing this get that answer — which is how a
        /// machine with one kind of credentials and not the other behaves.
        only: Option<&'static str>,
        asked: std::cell::RefCell<Vec<String>>,
    }

    impl Says {
        fn new(answer: git::Remote) -> Self {
            Says {
                answer,
                only: None,
                asked: std::cell::RefCell::new(Vec::new()),
            }
        }

        /// Answers only for URLs containing `needle`.
        fn only(mut self, needle: &'static str) -> Self {
            self.only = Some(needle);
            self
        }

        fn asked(&self) -> Vec<String> {
            self.asked.borrow().clone()
        }
    }

    impl Remotes for Says {
        fn inspect(&self, _dir: &Path, url: &str) -> git::Remote {
            self.asked.borrow_mut().push(url.to_owned());
            match self.only {
                Some(needle) if !url.contains(needle) => git::Remote::Silent,
                _ => self.answer,
            }
        }
    }

    /// What git says about a repository that exists and holds nothing.
    fn empty_remote() -> Says {
        Says::new(git::Remote::Answered { empty: true })
    }

    /// And one that holds something.
    fn full_remote() -> Says {
        Says::new(git::Remote::Answered { empty: false })
    }

    #[test]
    fn a_new_origin_is_written_the_way_this_repository_already_writes_them() {
        // Nothing to ask: a github.com remote already here is proof of a form
        // this person pushes with, on this machine, today.
        let repo = linked_repo(None);
        repo.git(&[
            "remote",
            "add",
            "upstream",
            "https://github.com/someone/else.git",
        ]);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        let probe = empty_remote();

        let outcome = execute_probing(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &Scripted::default(),
            &probe,
        )
        .unwrap();

        assert!(
            outcome
                .report
                .contains("added the origin remote (https://github.com/fredr/existing.git)"),
            "{}",
            outcome.report
        );
        // And it did not go asking about URLs when the answer was already here.
        assert!(
            !probe
                .asked()
                .iter()
                .any(|url| url.contains("git@github.com")),
            "{:?}",
            probe.asked()
        );
    }

    #[test]
    fn a_form_this_machine_cannot_reach_is_not_the_one_written_down() {
        // No remote to copy, so both forms are tried. Only https answers here —
        // a machine with a credential helper and no ssh key — so https is what
        // `origin` gets, rather than the ssh guess that used to be automatic.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        let probe = empty_remote().only("https://");

        let outcome = execute_probing(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &Scripted::default(),
            &probe,
        )
        .unwrap();

        assert!(
            outcome
                .report
                .contains("added the origin remote (https://github.com/fredr/existing.git)"),
            "{}",
            outcome.report
        );
        // Ssh was tried first and said nothing, which is what settled it.
        assert!(
            probe.asked().iter().any(|url| url.starts_with("git@")),
            "{:?}",
            probe.asked()
        );
    }

    #[test]
    fn a_repository_that_answers_nothing_falls_back_to_the_old_guess() {
        // Offline, most likely. The URL is printed either way, so a wrong guess
        // is visible rather than silent.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        // Empty by creation, so `origin` is still written — but nothing can be
        // learned about how to write it.
        let probe = Says::new(git::Remote::Silent);

        let outcome = execute_probing(
            repo.path(),
            &with_github(Some("fredr/newthing")),
            &platform,
            &Scripted::default(),
            &probe,
        )
        .unwrap();

        assert!(
            outcome
                .report
                .contains("added the origin remote (git@github.com:fredr/newthing.git)"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn adopting_an_empty_repository_is_not_confirmed_because_nothing_deploys() {
        // The prompt warns that connecting starts a rollout of the default
        // branch. An empty repository has none, so the warning would describe an
        // event that cannot happen — and the question would be rhetorical.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        let ask = Scripted::default();

        execute_probing(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &ask,
            &empty_remote(),
        )
        .unwrap();

        assert!(
            !ask.asked("adopt_repo"),
            "it asked about an empty repository"
        );
        assert_eq!(platform.github_created.borrow()[0].2, "adopt");
    }

    #[test]
    fn adopting_one_that_holds_something_still_is() {
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        let ask = Scripted::default();

        let err = execute_probing(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &ask,
            &full_remote(),
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert!(ask.asked("adopt_repo"));
    }

    #[test]
    fn an_empty_repository_gets_an_origin_and_a_push_to_make() {
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));

        let outcome = execute_probing(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &Scripted::default(),
            &empty_remote(),
        )
        .unwrap();

        assert!(
            outcome
                .report
                .contains("added the origin remote (git@github.com:fredr/existing.git)"),
            "{}",
            outcome.report
        );
        assert!(
            outcome.report.contains("Next: git push -u origin HEAD"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn a_repository_that_holds_something_is_left_to_the_user() {
        // The old rule, unchanged for the case it was written for: an `origin`
        // we did not verify is reported rather than written.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("x-a4b2", "x"));

        let outcome = execute_probing(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &Scripted::adopting(),
            &full_remote(),
        )
        .unwrap();

        assert!(
            outcome.report.contains("no origin remote configured"),
            "{}",
            outcome.report
        );
        assert!(!outcome.report.contains("Next:"), "{}", outcome.report);
    }

    #[test]
    fn a_repository_the_app_cannot_see_but_git_can_is_a_permissions_problem() {
        // The platform resolves the repository through the installation alone,
        // so its 404 means either "not there" or "not granted". Git, with the
        // user's own credentials, tells them apart — and the way out of the
        // second is a permissions page, not `git init`.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let mut platform = linked_with_github("rs-hello2-t922");
        platform.repo_missing = vec!["rs-hello2".to_owned()];

        let err = execute_probing(
            repo.path(),
            &with_github(Some("fredr/rs-hello2")),
            &platform,
            &Scripted::default(),
            &full_remote(),
        )
        .unwrap_err();

        let LinkError::GitHubAccessNeeded { url } = &err else {
            panic!("{err:?}");
        };
        assert!(url.contains("/apps/encoredev/installations/new"), "{url}");
        assert!(err.hint().is_some());
    }

    #[test]
    fn a_repository_git_cannot_see_either_is_still_reported_as_missing() {
        // Silence is not evidence: no network, no credentials and no repository
        // all look the same, so the plainer message stands.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let mut platform = linked_with_github("rs-hello2-t922");
        platform.repo_missing = vec!["rs-hello2".to_owned()];

        let err = execute_probing(
            repo.path(),
            &with_github(Some("fredr/rs-hello2")),
            &platform,
            &Scripted::default(),
            &Says::new(git::Remote::Silent),
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::NoSuchRepo { .. }), "{err:?}");
    }

    #[test]
    fn a_repository_that_is_not_there_at_all_says_so_plainly() {
        // The other end of the same guess: connecting cannot create, so when the
        // platform cannot resolve the repository this is over. What it must not
        // do is hand back the platform's account of an HTTP request the reader
        // never made.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let mut platform = linked_with_github("rs-hello2-t922");
        platform.repo_missing = vec!["rs-hello2-t922".to_owned()];

        let err = execute_with(
            repo.path(),
            &with_github(Some("fredr")),
            &platform,
            &Scripted::connecting(),
        )
        .unwrap_err();

        let LinkError::NoSuchRepo { repo } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(repo, "fredr/rs-hello2-t922");
        assert!(!err.to_string().contains("api.github.com"), "{err}");
        assert!(err.hint().is_some(), "no way forward was offered");
    }

    #[test]
    fn connecting_attempts_a_repository_the_list_does_not_show() {
        // Connecting cannot create, so there is nothing to decide — and refusing
        // up front on "not in the list" would refuse repositories that exist,
        // since the list can omit them. The platform resolves the name
        // against GitHub itself, so it is the one that gets to say no.
        let repo = linked_repo(Some("rs-hello2-t922"));
        let platform = linked_with_github("rs-hello2-t922");

        link(
            repo.path(),
            &with_github(Some("fredr/beyond-page-one")),
            &platform,
        )
        .unwrap();

        assert_eq!(
            platform.connected.borrow()[0],
            ("rs-hello2-t922".to_owned(), "beyond-page-one".to_owned())
        );
    }

    #[test]
    fn creating_a_repository_sets_origin_and_adds_no_encore_remote() {
        // The remote exists to push to, and this app does not deploy by push —
        // so the one it gets is `origin`, pointing at the repository just made.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("newthing-a4b2", "newthing"));

        let outcome = link(repo.path(), &with_github(Some("fredr/newthing")), &platform).unwrap();

        let created = platform.github_created.borrow();
        assert_eq!(created[0].2, "create");
        // Always private. There is no flag for the other choice, so this is the
        // guard that it stays that way — an agent can reach this command with a
        // one-line instruction, and a repository made public by mistake has
        // already published whatever was pushed to it.
        assert!(!created[0].3, "the repository was created public");
        drop(created);
        assert_eq!(encore_remote(&repo), None, "a push remote was added anyway");
        assert_eq!(
            repo.git(&["remote", "get-url", remote::ORIGIN]),
            "git@github.com:fredr/newthing.git"
        );
        // The repository is empty, so the push is what makes anything happen.
        assert!(
            outcome.report.contains("Next: git push -u origin"),
            "{}",
            outcome.report
        );
    }

    /// A 503 from the platform's gateway, which is what a brief outage or a
    /// deploy looks like from here.
    fn gateway_reset() -> PlatformError {
        PlatformError::Api(encore_platform::ApiError {
            status: 503,
            code: String::new(),
            detailed_error: "upstream connect error or disconnect/reset before headers".to_owned(),
            detail: None,
        })
    }

    /// The widen flow of `accepting_the_install_waits_and_then_carries_on`,
    /// which is the only path that waits on a browser.
    fn waiting_for_fredr() -> Fake {
        let mut platform = Fake::with_github(
            account_link_on("encoredev"),
            app("rs-hello2-a4b2", "rs-hello2"),
        );
        platform.account_link_after_widening = Some(account_link_on("fredr"));
        platform
    }

    fn named_rs_hello2() -> Link {
        Link {
            name: Some("rs-hello2".to_owned()),
            ..with_github(Some("fredr"))
        }
    }

    #[test]
    fn a_wait_rides_out_the_platform_being_briefly_unreachable() {
        // What made this look random: the install had completed, but one 503
        // mid-wait abandoned the trip — and the next run then found an
        // installation the user had already granted, so nothing looked wrong
        // except the run that failed.
        let repo = linked_repo(None);
        let mut platform = waiting_for_fredr();
        platform.poll_failures = std::cell::RefCell::new(vec![gateway_reset(), gateway_reset()]);

        execute_with(
            repo.path(),
            &named_rs_hello2(),
            &platform,
            &Scripted::installing(),
        )
        .unwrap();

        assert!(
            platform.polls.get() > 2,
            "it gave up on a failure it could have ridden out ({} asks)",
            platform.polls.get()
        );
    }

    #[test]
    fn a_wait_does_not_ride_out_being_logged_out() {
        // The other half of the rule: half an hour of waiting cannot turn a 401
        // into anything else, so it is reported at once.
        let repo = linked_repo(None);
        let mut platform = waiting_for_fredr();
        platform.poll_failures =
            std::cell::RefCell::new(vec![PlatformError::Api(encore_platform::ApiError {
                status: 401,
                code: "unauthorized".to_owned(),
                detailed_error: String::new(),
                detail: None,
            })]);

        let err = execute_with(
            repo.path(),
            &named_rs_hello2(),
            &platform,
            &Scripted::installing(),
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::Platform(_)), "{err:?}");
        assert_eq!(platform.polls.get(), 1, "it kept asking anyway");
    }

    #[test]
    fn a_wait_asks_for_the_accounts_not_the_repositories() {
        // Every installation's repositories cost the platform a GitHub round
        // trip to resolve, and a wait that asks for them spends half an hour of
        // them on a person reading a consent screen.
        let repo = linked_repo(None);
        let mut platform = waiting_for_fredr();
        platform.slow_browser = 5;

        execute_with(
            repo.path(),
            &named_rs_hello2(),
            &platform,
            &Scripted::installing(),
        )
        .unwrap();

        // The tree is read to decide what to create, not to decide whether to
        // keep waiting — so its cost is paid once, not once per ask.
        assert!(platform.polls.get() > 5, "{} asks", platform.polls.get());
        assert!(
            platform.full_reads.get() < platform.polls.get(),
            "the full link was read {} times over {} asks",
            platform.full_reads.get(),
            platform.polls.get()
        );
    }

    #[test]
    fn a_repository_that_turns_out_to_exist_is_adopted_rather_than_failing() {
        // The recovery the truncated listing needs. Nothing here can tell
        // whether a repository past page one exists, so this guesses "create",
        // and the platform's refusal is the answer — at which point adopting is
        // plainly what was wanted.
        let repo = linked_repo(None);
        let mut platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        platform.repo_already_exists = vec!["beyond-page-one".to_owned()];

        execute_with(
            repo.path(),
            &with_github(Some("fredr/beyond-page-one")),
            &platform,
            &Scripted::adopting(),
        )
        .unwrap();

        let created = platform.github_created.borrow();
        // Tried to create, was refused, then adopted the same repository.
        assert_eq!(created[0].2, "create");
        assert_eq!(created[1].2, "adopt");
        assert_eq!(created[1].1, "beyond-page-one");
    }

    #[test]
    fn declining_to_adopt_one_that_turns_out_to_exist_stops_there() {
        // Adopting deploys the default branch, so it is still a question — being
        // asked it late does not make it rhetorical.
        let repo = linked_repo(None);
        let mut platform = Fake::with_github(account_link(), app("x-a4b2", "x"));
        platform.repo_already_exists = vec!["beyond-page-one".to_owned()];

        let err = execute_with(
            repo.path(),
            &with_github(Some("fredr/beyond-page-one")),
            &platform,
            &Scripted::default(),
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert_eq!(recorded(&repo), "", "an app was linked anyway");
    }

    #[test]
    fn adopting_a_repository_is_confirmed_before_it_deploys() {
        // Connecting an existing repository starts a rollout of its default
        // branch. Nobody asked for that in so many words.
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("third-a4b2", "third"));
        let ask = Scripted::default();

        let err = execute_with(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &ask,
        )
        .unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert!(ask.asked("adopt_repo"), "it was never asked");
        assert!(
            platform.github_created.borrow().is_empty(),
            "the app was created despite the refusal"
        );
        assert_eq!(recorded(&repo), "");
    }

    #[test]
    fn agreeing_adopts_and_never_promises_a_push() {
        let repo = linked_repo(None);
        let platform = Fake::with_github(account_link(), app("third-a4b2", "third"));

        let outcome = execute_with(
            repo.path(),
            &with_github(Some("fredr/existing")),
            &platform,
            &Scripted::adopting(),
        )
        .unwrap();

        assert_eq!(platform.github_created.borrow()[0].2, "adopt");
        // Not ours to point at: we did not make that repository, so `origin` is
        // reported rather than written.
        assert!(
            outcome.report.contains("no origin remote configured"),
            "{}",
            outcome.report
        );
        // And no push is suggested — adopting already deployed.
        assert!(!outcome.report.contains("Next:"), "{}", outcome.report);
    }

    #[test]
    fn no_account_link_and_no_terminal_hands_back_the_url() {
        // The whole agent story: this cannot be completed without a person, so
        // the URL goes back rather than the turn being held for half an hour.
        let repo = linked_repo(None);
        let platform = Fake {
            creates: Some(app("newthing-a4b2", "newthing")),
            ..Default::default()
        };

        let err = link(repo.path(), &with_github(None), &platform).unwrap_err();

        let LinkError::GitHubBrowser { url } = &err else {
            panic!("{err:?}");
        };
        assert!(url.contains("/apps/encoredev/installations/new"), "{url}");
        // The URL is in the message, because passing it along is the whole of
        // what the caller has to do.
        assert!(err.to_string().contains(url), "{err}");
        assert!(platform.github_created.borrow().is_empty());
    }

    #[test]
    fn an_app_in_a_subdirectory_can_have_a_repository_created_for_it() {
        // `CreateAppCreateGitHubRepoInput` carries no app root, so the platform
        // records `.` and would then look for `encore.app.json` where it is not.
        // That used to be refused; the settings call corrects it instead.
        let repo = Repo::new();
        let app_root = repo.path().join("services").join("api");
        std::fs::create_dir_all(&app_root).unwrap();
        AppManifest::create(&app_root).unwrap();
        let platform = Fake::with_github(
            account_link(),
            // What `createGitHubRepo` leaves behind: an app rooted at the
            // repository top level, whatever the app's real layout.
            app_rooted_at("api-a4b2", "."),
        );

        let outcome = link(&app_root, &with_github(Some("fredr/newthing")), &platform).unwrap();

        let created = platform.github_created.borrow();
        assert_eq!(created[0].2, "create");
        assert_eq!(
            platform.roots.borrow()[0],
            ("api-a4b2".to_owned(), "services/api".to_owned()),
            "the app was left rooted at the repository top level"
        );
        // Under the headline with the rest of the detail, not above it.
        let (headline, root) = (
            outcome.report.find("Created the Encore app").unwrap(),
            outcome
                .report
                .find("app root         recorded services/api")
                .unwrap(),
        );
        assert!(headline < root, "{}", outcome.report);
    }

    #[test]
    fn an_app_in_a_subdirectory_can_adopt_one() {
        // The import input *does* carry an app root, so this is the only way a
        // monorepo app reaches GitHub.
        let repo = Repo::new();
        let app_root = repo.path().join("services").join("api");
        std::fs::create_dir_all(&app_root).unwrap();
        AppManifest::create(&app_root).unwrap();
        let platform = Fake::with_github(account_link(), app("api-a4b2", "api"));

        execute_with(
            &app_root,
            &with_github(Some("fredr/existing")),
            &platform,
            &Scripted::adopting(),
        )
        .unwrap();

        assert_eq!(platform.github_created.borrow()[0].2, "adopt");
    }

    #[test]
    fn origin_pointing_at_the_created_repository_is_left_alone() {
        // Already right, and never overwritten — even a repository we made is
        // not licence to rewrite a remote somebody set.
        let repo = linked_repo(None);
        repo.git(&[
            "remote",
            "add",
            remote::ORIGIN,
            "https://github.com/fredr/newthing.git",
        ]);
        let platform = Fake::with_github(account_link(), app("newthing-a4b2", "newthing"));

        let outcome = link(repo.path(), &with_github(Some("fredr/newthing")), &platform).unwrap();

        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(
            repo.git(&["remote", "get-url", remote::ORIGIN]),
            "https://github.com/fredr/newthing.git"
        );
    }

    #[test]
    fn every_target_the_arguments_can_express() {
        let attach = Link {
            attach: Some(Some("shop-a4b2".into())),
            ..Default::default()
        };
        assert_eq!(
            resolve_target("", &attach).unwrap(),
            Target::Attach("shop-a4b2".into())
        );
        assert_eq!(
            resolve_target("shop-a4b2", &attach).unwrap(),
            Target::Confirm("shop-a4b2".into())
        );
        assert!(resolve_target("other-x9y1", &attach).is_err());

        let forced = Link {
            force: true,
            ..attach
        };
        assert_eq!(
            resolve_target("other-x9y1", &forced).unwrap(),
            Target::Attach("shop-a4b2".into())
        );

        let new = Link {
            new: true,
            ..Default::default()
        };
        assert_eq!(resolve_target("", &new).unwrap(), Target::Provision);
        // `--new` replaces an id without needing `--force`: asking for a new app
        // can only mean one thing.
        assert_eq!(
            resolve_target("other-x9y1", &new).unwrap(),
            Target::Provision
        );
    }

    fn org(id: &str, name: &str, slug: Option<&str>) -> Org {
        Org {
            id: id.to_owned(),
            name: name.to_owned(),
            slug: slug.map(str::to_owned),
            personal: false,
            can_create_app: true,
        }
    }

    fn personal_org() -> Org {
        Org {
            personal: true,
            ..org("org_own", "Ada", None)
        }
    }

    /// A platform that will create `shop-a4b2`, for an account in `orgs`.
    fn creating_among(orgs: Vec<Org>) -> Fake {
        Fake {
            orgs,
            ..Fake::creating(app("shop-a4b2", "shop"))
        }
    }

    fn in_org(key: &str) -> Link {
        Link {
            org: Some(key.to_owned()),
            ..Default::default()
        }
    }

    #[test]
    fn an_org_named_by_slug_or_id_is_where_the_app_is_created() {
        for key in ["acme", "org_acme"] {
            let repo = linked_repo(None);
            let platform =
                creating_among(vec![personal_org(), org("org_acme", "Acme", Some("acme"))]);

            let outcome = link(repo.path(), &in_org(key), &platform).unwrap();

            assert_eq!(
                *platform.created_in.borrow(),
                [Some("org_acme".to_owned())],
                "{key}"
            );
            assert!(
                outcome.report.contains("organization     Acme"),
                "{}",
                outcome.report
            );
        }
    }

    #[test]
    fn an_org_that_takes_no_apps_from_this_account_is_refused_before_anything_is_made() {
        let guest = Org {
            can_create_app: false,
            ..org("org_guest", "Guest", Some("guest"))
        };
        for key in ["guest", "nowhere"] {
            let repo = linked_repo(None);
            let platform = creating_among(vec![personal_org(), guest.clone()]);

            let err = link(repo.path(), &in_org(key), &platform).unwrap_err();

            assert!(
                matches!(&err, LinkError::NoSuchOrg { key: named } if named == key),
                "{err:?}"
            );
            assert!(platform.created.borrow().is_empty(), "an app was created");
            assert_eq!(recorded(&repo), "");
        }
    }

    #[test]
    fn an_org_that_cannot_be_looked_up_is_an_error_when_one_was_named() {
        let repo = linked_repo(None);
        let platform = Fake {
            orgs_unreachable: true,
            ..creating_among(Vec::new())
        };

        let err = link(repo.path(), &in_org("acme"), &platform).unwrap_err();

        assert!(matches!(err, LinkError::Platform(_)), "{err:?}");
        assert!(platform.created.borrow().is_empty(), "an app was created");
    }

    #[test]
    fn an_org_is_not_taken_for_an_app_that_already_exists() {
        // Linked already, so nothing is created: `--org` would be ignored, and
        // saying so beats leaving the app where it is without a word.
        let repo = linked_repo(Some("shop-a4b2"));
        let platform = Fake {
            orgs: vec![org("org_acme", "Acme", Some("acme"))],
            ..Fake::holding(app("shop-a4b2", "shop"))
        };

        let err = link(repo.path(), &in_org("acme"), &platform).unwrap_err();

        assert!(
            matches!(&err, LinkError::OrgWithoutCreate { current } if current == "shop-a4b2"),
            "{err:?}"
        );
        assert_eq!(platform.orgs_listed.get(), 0);
    }

    #[test]
    fn off_a_terminal_a_new_app_goes_to_the_personal_account_unasked() {
        let repo = linked_repo(None);
        let platform = creating_among(vec![personal_org(), org("org_acme", "Acme", None)]);

        let outcome = link(repo.path(), &args(None), &platform).unwrap();

        assert_eq!(*platform.created_in.borrow(), [None]);
        assert_eq!(platform.orgs_listed.get(), 0, "listed to no purpose");
        assert!(
            !outcome.report.contains("organization"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn an_account_with_only_its_own_org_is_not_asked_where() {
        let guest = Org {
            can_create_app: false,
            ..org("org_guest", "Guest", None)
        };
        for orgs in [vec![], vec![personal_org()], vec![personal_org(), guest]] {
            let repo = linked_repo(None);
            let platform = creating_among(orgs);
            let ask = Scripted::default();

            execute_with(repo.path(), &args(None), &platform, &ask).unwrap();

            assert!(!ask.asked("org"), "asked with nothing to choose between");
            assert_eq!(*platform.created_in.borrow(), [None]);
        }
    }

    #[test]
    fn the_org_picker_offers_the_personal_org_first_and_creates_in_the_one_picked() {
        let repo = linked_repo(None);
        let platform = creating_among(vec![
            org("org_acme", "Acme", Some("acme")),
            personal_org(),
            org("org_side", "Side project", None),
        ]);
        let ask = Scripted {
            org: Some(1),
            ..Default::default()
        };

        let outcome = execute_with(repo.path(), &args(None), &platform, &ask).unwrap();

        assert_eq!(
            *ask.orgs_offered.borrow(),
            ["Ada  (personal)", "Acme  (acme)", "Side project"]
        );
        assert_eq!(*platform.created_in.borrow(), [Some("org_acme".to_owned())]);
        assert!(
            outcome.report.contains("organization     Acme"),
            "{}",
            outcome.report
        );
    }

    #[test]
    fn picking_the_personal_org_names_it() {
        let repo = linked_repo(None);
        let platform = creating_among(vec![personal_org(), org("org_acme", "Acme", None)]);
        let ask = Scripted {
            org: Some(0),
            ..Default::default()
        };

        execute_with(repo.path(), &args(None), &platform, &ask).unwrap();

        assert_eq!(*platform.created_in.borrow(), [Some("org_own".to_owned())]);
    }

    #[test]
    fn an_account_without_a_personal_org_is_still_offered_its_own_account() {
        // Its personal organization does not exist yet, or does not let it
        // create apps: the platform makes one for an app that names none.
        let repo = linked_repo(None);
        let platform = creating_among(vec![org("org_acme", "Acme", None)]);
        let ask = Scripted {
            org: Some(0),
            ..Default::default()
        };

        execute_with(repo.path(), &args(None), &platform, &ask).unwrap();

        assert_eq!(*ask.orgs_offered.borrow(), ["Personal account", "Acme"]);
        assert_eq!(*platform.created_in.borrow(), [None]);
    }

    #[test]
    fn an_unanswered_org_picker_creates_nothing() {
        let repo = linked_repo(None);
        let platform = creating_among(vec![personal_org(), org("org_acme", "Acme", None)]);
        let ask = Scripted::default();

        let err = execute_with(repo.path(), &args(None), &platform, &ask).unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert!(ask.asked("org"), "it was never asked");
        assert!(platform.created.borrow().is_empty(), "an app was created");
        assert_eq!(recorded(&repo), "");
    }

    #[test]
    fn a_named_org_is_not_asked_about() {
        let repo = linked_repo(None);
        let platform = creating_among(vec![personal_org(), org("org_acme", "Acme", Some("acme"))]);
        let ask = Scripted::default();

        execute_with(repo.path(), &in_org("acme"), &platform, &ask).unwrap();

        assert!(!ask.asked("org"), "asked what the flag had answered");
        assert_eq!(*platform.created_in.borrow(), [Some("org_acme".to_owned())]);
    }

    #[test]
    fn where_to_create_is_asked_after_the_replacement_is_agreed_to() {
        // Declining the replacement ends it: where the app that is not going
        // to be made would have gone is not asked.
        let repo = linked_repo(Some("other-x9y1"));
        let platform = creating_among(vec![personal_org(), org("org_acme", "Acme", None)]);
        let ask = Scripted {
            org: Some(1),
            ..Default::default()
        };

        let err = execute_with(repo.path(), &create(), &platform, &ask).unwrap_err();

        assert!(matches!(err, LinkError::Declined), "{err:?}");
        assert!(
            !ask.asked("org"),
            "asked about an app that is not being made"
        );

        let ask = Scripted {
            replace: true,
            org: Some(1),
            ..Default::default()
        };
        execute_with(repo.path(), &create(), &platform, &ask).unwrap();
        assert_eq!(*ask.asked.borrow(), ["replace_id", "org"]);
        assert_eq!(*platform.created_in.borrow(), [Some("org_acme".to_owned())]);
    }

    #[test]
    fn orgs_that_cannot_be_listed_do_not_stop_a_link_nobody_named_one_for() {
        let repo = linked_repo(None);
        let platform = Fake {
            orgs_unreachable: true,
            ..creating_among(Vec::new())
        };
        let ask = Scripted::default();

        let outcome = execute_with(repo.path(), &args(None), &platform, &ask).unwrap();

        assert_eq!(*platform.created_in.borrow(), [None]);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("could not list your organizations")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn an_app_created_through_github_goes_to_the_org_too() {
        let repo = linked_repo(None);
        let platform = Fake {
            orgs: vec![personal_org(), org("org_acme", "Acme", Some("acme"))],
            ..Fake::with_github(account_link(), app("newthing-a4b2", "newthing"))
        };
        let args = Link {
            org: Some("acme".to_owned()),
            ..with_github(Some("fredr/newthing"))
        };

        link(repo.path(), &args, &platform).unwrap();

        assert_eq!(platform.github_created.borrow().len(), 1);
        assert_eq!(*platform.created_in.borrow(), [Some("org_acme".to_owned())]);
    }
}
