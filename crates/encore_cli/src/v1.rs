//! Encore v1 apps. An app with an `encore.app` and no `encore.app.json`, whose
//! `go.mod` or `package.json` requires Encore v1's SDK (`encore.dev`), is an
//! Encore v1 app, which this CLI can't build or run. Encore v1 can: it is a
//! component (`encore-v1`, pinned at the last v1 release when this version
//! was released), and the commands Encore v1 has for an app (`encore run`,
//! `encore test`, `encore db shell`, …) run on it, downloaded the first time.
//!
//! The switch is made here, before the command line is parsed: Encore v1's
//! commands take arguments this CLI's don't, and its daemon is its own. The
//! commands that aren't an app's (`encore auth`, `encore version`, `encore
//! daemon`, …) and the ones only this CLI has (`encore migrate`, which moves a
//! v1 app to v2) stay this CLI's.
//!
//! `encore v1 <args>` runs any command line on Encore v1, wherever it is run:
//! the commands of Encore v1's that aren't an app's (`encore v1 daemon`,
//! `encore v1 app clone`, …), and an app's from outside it (`encore v1 gen
//! client <app-id>`, `encore v1 mcp start --app <app-id>`).
//!
//! An `encore.app` alone is no Encore v1 app: an Encore v2 app's manifest had
//! that name too until v2.0.0-alpha.17 (parser ADR 0003), and such an app
//! requires Encore v2's SDKs (`sdk.encore.dev/v2`, `@encore.dev/sdk`) if any.
//! This CLI tells it to rename the file.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use encore_lib::components::{Entry, Manifest, Platform};
use encore_lib::paths::RootError;

use crate::components::view::{DownloadsView, event_of, short_version};
use crate::components::{Installer, human_size};

/// The component that is Encore v1.
pub const COMPONENT: &str = "encore-v1";

/// The commands Encore v1 runs for an app, by the name or alias it gives
/// them, and for a command with others beside them, which of its
/// subcommands: `encore app link` is the app's, `encore app create` makes a
/// new one, which is an Encore v2 app.
const COMMANDS: &[(&str, Option<&[&str]>)] = &[
    ("alpha", None),
    ("app", Some(&["link"])),
    ("bits", None),
    ("build", None),
    ("check", None),
    ("config", None),
    ("db", None),
    ("debug", None),
    ("deploy", None),
    ("exec", None),
    ("gen", None),
    // What the sqlc plugin Encore v1 configures runs.
    ("generate-sql-schema", None),
    ("/plugin.CodegenService/Generate", None),
    ("k8s", None),
    ("kubernetes", None),
    ("llm-rules", None),
    ("logs", None),
    ("mcp", Some(&["start", "run"])),
    ("namespace", None),
    ("ns", None),
    ("run", None),
    ("secret", None),
    ("secrets", None),
    ("test", None),
];

/// What Encore v1 reads with a meaning of its own, but this CLI's
/// environment may set for it (a development checkout's `.env.local`): unset,
/// Encore v1 finds its runtimes in its own installation.
const UNSET: &[&str] = &["ENCORE_RUNTIMES_PATH", "ENCORE_RUNTIME_LIB"];

/// Where the Encore v1 daemon serves its dashboard: not on 127.0.0.1:9400, its
/// default, which is this CLI's daemon's. The two daemons run side by side, on
/// sockets of their own, and whichever of them finds the port taken gives up
/// on it after a few seconds and exits. Set on the `encore` started here, and
/// so on the daemon it starts; whatever `ENCORE_DEVDASH_LISTEN_ADDR` says is
/// this daemon's (it reads it too). A v1 daemon started otherwise, as one an
/// Encore v1 installed before this one left running, takes the port, and this
/// daemon stops it (see [`stop_daemon`]). The other ports Encore v1's daemon
/// listens on (9500 to 9900) are none of this daemon's.
const DASHBOARD_ADDR: &str = "127.0.0.1:9401";

/// How long a v1 daemon has to answer on its socket for [`stop_daemon`] to
/// stop it.
const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Runs the command line on Encore v1, and doesn't return, when it is one of
/// Encore v1's commands for an app, run in an Encore v1 app. Returns when it
/// isn't, for this CLI to run it.
pub fn run_if_v1_app() -> anyhow::Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if !is_app_command(&args) {
        return Ok(());
    }
    let Ok(cwd) = std::env::current_dir() else {
        return Ok(());
    };
    if v1_app_root(&cwd).is_none() {
        return Ok(());
    }
    let Some(entry) = Manifest::current().get(COMPONENT).cloned() else {
        // A build pinning no Encore v1: this CLI says what an encore.app is.
        return Ok(());
    };
    exec(&entry, &args, Some("Detected an Encore v1 app; installing"))
}

/// Runs `args` (Encore v1's command line, without the program) on Encore v1,
/// for `encore v1`, and doesn't return unless Encore v1 can't run it.
pub fn run(args: Vec<OsString>) -> anyhow::Result<()> {
    let Some(entry) = Manifest::current().get(COMPONENT).cloned() else {
        anyhow::bail!("this build of Encore pins no Encore v1 to run");
    };
    match version_command(&args) {
        Some(Version::Print) => {
            // In Encore v1's words, which tools read.
            println!("encore version v{}", entry.version);
            Ok(())
        }
        Some(Version::Update) => anyhow::bail!(
            "Encore v1 can't update itself here: Encore pins the Encore v1 it runs, \
             and `encore version upgrade` upgrades both"
        ),
        None => exec(&entry, &args, None),
    }
}

/// Encore v1's `encore version` commands, which `encore v1` doesn't run on
/// Encore v1: they update it, with Encore v1's installer or `brew upgrade`,
/// which install an Encore over this one, not the component. `encore version`
/// does when the release it checks for is an urgent one, and otherwise says to
/// run `encore version update`.
#[derive(Debug, PartialEq)]
enum Version {
    Print,
    Update,
}

/// Which of Encore v1's `encore version` commands `args` are, if one.
fn version_command(args: &[OsString]) -> Option<Version> {
    let mut words = words(args);
    if words.next() != Some(OsStr::new("version")) {
        return None;
    }
    match words.next() {
        None => Some(Version::Print),
        // `encore version <anything>` runs `encore version` too.
        Some(_) => Some(Version::Update),
    }
}

/// Runs `args` on the Encore v1 `entry` pins, installed now if it isn't, saying
/// so after `installing` when given. Doesn't return unless Encore v1 can't run.
fn exec(entry: &Entry, args: &[OsString], installing: Option<&str>) -> anyhow::Result<()> {
    let encore = install(entry, installing.unwrap_or("Installing"))?;
    let err = encore_os::process::run_foreground(std_command(&encore, args));
    Err(anyhow::Error::new(err).context(format!("running Encore v1 ({})", encore.display())))
}

/// A command running `args` on the Encore v1 at `encore`, with the
/// environment Encore v1 is run in.
fn std_command<S: AsRef<OsStr>>(encore: &Path, args: &[S]) -> std::process::Command {
    let mut command = std::process::Command::new(encore);
    command.args(args);
    for var in UNSET {
        command.env_remove(var);
    }
    command.env("ENCORE_DEVDASH_LISTEN_ADDR", DASHBOARD_ADDR);
    command
}

/// [`std_command`], for the daemon to run: the Encore v1 at `bin`, as
/// [`binary`] gives it, in `environ` (`KEY=value` entries) instead of the
/// daemon's environment.
pub(crate) fn command_in(bin: &Path, args: &[&str], environ: &[String]) -> tokio::process::Command {
    let mut command = std_command(bin, args);
    command.env_clear().envs(
        environ
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .filter(|(key, _)| !UNSET.contains(key)),
    );
    command.env("ENCORE_DEVDASH_LISTEN_ADDR", DASHBOARD_ADDR);
    command.into()
}

/// The Encore v1 this build pins, installed now if it isn't, without saying
/// so: for the daemon, which has no terminal to say it on.
pub(crate) async fn binary() -> anyhow::Result<PathBuf> {
    let Some(entry) = Manifest::current().get(COMPONENT) else {
        anyhow::bail!("this build of Encore pins no Encore v1 to run");
    };
    let installer = Installer::global();
    let platform = Platform::host();
    let installed = installer.need_entry(entry, platform).await?;
    Ok(executable(&installed.dir))
}

/// Whether `args` (the command line without the program) name one of
/// [`COMMANDS`].
fn is_app_command(args: &[OsString]) -> bool {
    let mut words = words(args);
    let Some(command) = words.next() else {
        return false;
    };
    match COMMANDS
        .iter()
        .find(|(name, _)| OsStr::new(name) == command)
    {
        None => false,
        Some((_, None)) => true,
        Some((_, Some(subcommands))) => words
            .next()
            .is_some_and(|sub| subcommands.iter().any(|s| OsStr::new(s) == sub)),
    }
}

/// The arguments that aren't flags, in order. Encore v1's flags may come
/// before its command: `-v` and `--trace <file>` are every command's.
fn words(args: &[OsString]) -> impl Iterator<Item = &OsStr> {
    let mut args = args.iter().map(OsString::as_os_str);
    std::iter::from_fn(move || {
        loop {
            let arg = args.next()?;
            if arg == "--trace" {
                args.next();
            } else if arg == "--" {
                return None;
            } else if !arg.as_encoded_bytes().starts_with(b"-") {
                return Some(arg);
            }
        }
    })
}

/// The root of the Encore v1 app `dir` is in, if it is in one: the nearest
/// directory up from it with an app manifest has an `encore.app` and no
/// `encore.app.json`, and [requires Encore v1's SDK](requires_encore_v1).
fn v1_app_root(dir: &Path) -> Option<PathBuf> {
    match encore_lib::paths::find_app_root(dir) {
        Err(RootError::LegacyManifest {
            path,
            beside: false,
        }) => Path::new(&path)
            .parent()
            .filter(|root| requires_encore_v1(root))
            .map(Path::to_path_buf),
        _ => None,
    }
}

/// Whether the app at `root` requires Encore v1's SDK, as every Encore v1 app
/// does at its root: a Go app's `go.mod` the module `encore.dev`, a TypeScript
/// app's `package.json` the package `encore.dev`.
pub(crate) fn requires_encore_v1(root: &Path) -> bool {
    let (typescript, go) = encore_v1_sdks(root);
    typescript || go
}

/// Whether `root` is an Encore v1 app to upgrade: it [requires Encore v1's
/// SDK](requires_encore_v1), or holds the journal of an upgrade that has
/// begun, which may have switched the dependencies already.
pub(crate) fn is_v1_upgrade_root(root: &Path) -> bool {
    use crate::daemon::migrate::record::{Journal, Record, is_v1};
    requires_encore_v1(root)
        || Journal::at(root)
            .read()
            .is_ok_and(|lines| !lines.is_empty() && is_v1(&Record::fold(&lines)))
}

/// Whether the app at `root` requires Encore v1's SDK in its `package.json`
/// (TypeScript) and in its `go.mod` (Go).
pub(crate) fn encore_v1_sdks(root: &Path) -> (bool, bool) {
    let go_mod = std::fs::read_to_string(root.join("go.mod"));
    let go = go_mod.is_ok_and(|text| go_mod_requires_encore_v1(&text));
    let typescript = std::fs::read(root.join("package.json"))
        .ok()
        .and_then(|package| serde_json::from_slice::<serde_json::Value>(&package).ok())
        .is_some_and(|package| {
            ["dependencies", "devDependencies"]
                .iter()
                .any(|deps| package[deps].get("encore.dev").is_some())
        });
    (typescript, go)
}

/// Whether a `go.mod` requires the module `encore.dev`, on a `require` line of
/// its own or in a `require ( … )` block.
fn go_mod_requires_encore_v1(text: &str) -> bool {
    let mut in_block = false;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or_default();
        let mut words = line.split_whitespace();
        let module = if in_block {
            if line.trim_start().starts_with(')') {
                in_block = false;
                continue;
            }
            words.next()
        } else if words.next() == Some("require") {
            match words.next() {
                Some("(") => {
                    in_block = true;
                    continue;
                }
                module => module,
            }
        } else {
            continue;
        };
        if module == Some("encore.dev") {
            return true;
        }
    }
    false
}

/// Encore v1's `encore`, installed now if it isn't, saying so after
/// `installing`.
fn install(entry: &Entry, installing: &str) -> anyhow::Result<PathBuf> {
    let installer = Installer::global();
    let platform = Platform::host();
    let dir = match installer.installed(entry, platform) {
        Some(installed) => {
            installed.touch();
            installed.dir
        }
        None => {
            let size = entry
                .artifacts
                .get(&platform)
                .map(|a| format!(", {}", human_size(a.size)))
                .unwrap_or_default();
            eprintln!(
                "{installing} Encore v1 ({}{size})...",
                short_version(&entry.version)
            );
            crate::runtime()?
                .block_on(async {
                    let mut events = installer.subscribe();
                    let mut view = DownloadsView::stderr();
                    let need = installer.need_entry(entry, platform);
                    tokio::pin!(need);
                    let installed = loop {
                        tokio::select! {
                            installed = &mut need => break installed,
                            Ok(event) = events.recv() => {
                                view.show(&event_of(&event));
                            }
                        }
                    };
                    view.clear();
                    installed
                })?
                .dir
        }
    };
    Ok(executable(&dir))
}

/// The `encore` of the Encore v1 installation at `dir`.
fn executable(dir: &Path) -> PathBuf {
    dir.join("bin")
        .join(format!("encore{}", std::env::consts::EXE_SUFFIX))
}

/// Where Encore v1's daemon listens: `encore/encored.sock` in the platform
/// cache directory, where Go's `os.UserCacheDir` and `dirs::cache_dir` agree
/// it is. `ENCORE_HOME`, which Encore v1 doesn't read, doesn't move it.
fn daemon_socket() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("encore").join("encored.sock"))
}

/// Stops the Encore v1 daemon, if one is running, as Encore v1 itself does:
/// by removing its socket, which it watches, exiting once the socket is gone.
/// Returns whether there was one to stop.
///
/// For this daemon's dashboard, whose port a v1 daemon started without
/// [`DASHBOARD_ADDR`] has: one an Encore v1 installed before this one left
/// running. Encore v1 starts its daemon again when one of its commands needs
/// it, and when that is through this CLI, on [`DASHBOARD_ADDR`].
pub async fn stop_daemon() -> bool {
    match daemon_socket() {
        Some(socket) => stop_daemon_at(&socket).await,
        None => false,
    }
}

/// [`stop_daemon`], for the daemon listening on `socket`. A socket nothing
/// answers on is left: no daemon holds anything for it, and Encore v1 removes
/// it when it next starts one.
async fn stop_daemon_at(socket: &Path) -> bool {
    let connect = encore_os::ipc::UnixStream::connect(socket);
    if !matches!(
        tokio::time::timeout(DAEMON_CONNECT_TIMEOUT, connect).await,
        Ok(Ok(_))
    ) {
        return false;
    }
    match std::fs::remove_file(socket) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(socket = %socket.display(), "could not stop the Encore v1 daemon: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<OsString> {
        line.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn encore_v1_runs_its_commands_for_an_app() {
        for line in [
            "run",
            "run --watch=false",
            "test ./... -run TestFoo",
            "-v db shell mydb",
            "--trace /tmp/trace run",
            "--trace=/tmp/trace check",
            "secrets set --type dev Key",
            "ns switch other",
            "app link my-app-x",
            "mcp start --app=my-app",
            "gen client --lang=typescript",
            "/plugin.CodegenService/Generate",
        ] {
            assert!(is_app_command(&args(line)), "{line}");
        }
    }

    #[test]
    fn this_cli_runs_the_rest() {
        for line in [
            "",
            "--help",
            "help run",
            "version",
            "auth login",
            "daemon",
            "telemetry disable",
            "migrate",
            "status",
            "component ls",
            "app create my-app",
            "app",
            "mcp clients",
            "--trace run",
            "-- run",
        ] {
            assert!(!is_app_command(&args(line)), "{line:?}");
        }
    }

    #[test]
    fn encore_v1_does_not_update_itself() {
        for line in ["version", "-v version", "version --help"] {
            assert_eq!(version_command(&args(line)), Some(Version::Print), "{line}");
        }
        for line in ["version update", "--trace t version update", "version x"] {
            assert_eq!(
                version_command(&args(line)),
                Some(Version::Update),
                "{line}"
            );
        }
        for line in ["", "update", "run version update", "-- version update"] {
            assert_eq!(version_command(&args(line)), None, "{line:?}");
        }
    }

    #[test]
    fn an_app_with_an_encore_app_and_no_encore_app_json_is_a_v1_app() {
        let v1 = tempfile::tempdir().unwrap();
        std::fs::write(v1.path().join("encore.app"), "{}").unwrap();
        std::fs::write(
            v1.path().join("go.mod"),
            "module app\n\ngo 1.22\n\nrequire encore.dev v1.46.0\n",
        )
        .unwrap();
        let nested = v1.path().join("svc/sub");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(v1_app_root(&nested).as_deref(), Some(v1.path()));

        let both = tempfile::tempdir().unwrap();
        std::fs::write(both.path().join("encore.app"), "{}").unwrap();
        std::fs::write(both.path().join("encore.app.json"), "{}").unwrap();
        assert_eq!(v1_app_root(both.path()), None);

        // A v2 app inside a v1 app's directory is the nearer manifest.
        let inner = v1.path().join("v2app");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("encore.app.json"), "{}").unwrap();
        assert_eq!(v1_app_root(&inner), None);
    }

    #[test]
    fn an_encore_v1_app_requires_encore_dev() {
        let go = tempfile::tempdir().unwrap();
        std::fs::write(go.path().join("encore.app"), "{\"id\": \"\"}").unwrap();
        std::fs::write(
            go.path().join("go.mod"),
            "module encore.app\n\ngo 1.22\n\nrequire (\n\tencore.dev v1.46.0\n\
             \tgithub.com/x/y v1.2.3 // indirect\n)\n",
        )
        .unwrap();
        assert_eq!(v1_app_root(go.path()).as_deref(), Some(go.path()));

        let ts = tempfile::tempdir().unwrap();
        std::fs::write(ts.path().join("encore.app"), "{\"lang\": \"typescript\"}").unwrap();
        std::fs::write(
            ts.path().join("package.json"),
            r#"{"name": "app", "dependencies": {"encore.dev": "^1.46.0"}}"#,
        )
        .unwrap();
        assert_eq!(v1_app_root(ts.path()).as_deref(), Some(ts.path()));
    }

    #[test]
    fn an_encore_v2_app_from_before_the_manifest_rename_is_not_a_v1_app() {
        // What `encore app new` made before v2.0.0-alpha.17: an `encore.app`
        // holding `{}`, and services requiring Encore v2's SDKs.
        let app = tempfile::tempdir().unwrap();
        std::fs::write(app.path().join("encore.app"), "{}\n").unwrap();
        let go = app.path().join("api");
        std::fs::create_dir_all(&go).unwrap();
        std::fs::write(go.join("encore.service.json"), "{}").unwrap();
        std::fs::write(
            go.join("go.mod"),
            "module api\n\ngo 1.27\n\nrequire sdk.encore.dev v0.1.0\n",
        )
        .unwrap();
        assert_eq!(v1_app_root(&go), None);
        assert_eq!(v1_app_root(app.path()), None);

        // At the root, too: neither SDK is Encore v1's.
        std::fs::write(
            app.path().join("go.mod"),
            "module app\n\ngo 1.27\n\nrequire sdk.encore.dev v0.1.0\n",
        )
        .unwrap();
        std::fs::write(
            app.path().join("package.json"),
            r#"{"name": "app", "dependencies": {"@encore.dev/sdk": "^2.0.0"}}"#,
        )
        .unwrap();
        assert_eq!(v1_app_root(app.path()), None);
    }

    #[test]
    fn encore_v1_runs_in_its_environment() {
        let command = std_command(Path::new("encore"), &["run"]);
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&(
            OsStr::new("ENCORE_DEVDASH_LISTEN_ADDR"),
            Some(OsStr::new(DASHBOARD_ADDR))
        )));
        for var in UNSET {
            assert!(envs.contains(&(OsStr::new(var), None)), "{var}");
        }
    }

    #[test]
    fn encore_v1_is_pinned() {
        let entry = Manifest::current()
            .get(COMPONENT)
            .expect("components.toml pins Encore v1");
        assert!(entry.version.starts_with("1."), "{}", entry.version);
    }

    #[tokio::test]
    async fn a_running_v1_daemon_is_stopped_by_removing_its_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("encored.sock");
        let _daemon = encore_os::ipc::UnixListener::bind(&socket).unwrap();

        assert!(stop_daemon_at(&socket).await);
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn a_socket_no_v1_daemon_answers_on_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("encored.sock");
        // Dropping a listener doesn't unlink its socket: a daemon that was
        // killed leaves it so.
        drop(encore_os::ipc::UnixListener::bind(&socket).unwrap());

        assert!(!stop_daemon_at(&socket).await);
        assert!(socket.exists());

        let missing = dir.path().join("missing.sock");
        assert!(!stop_daemon_at(&missing).await);
    }
}
