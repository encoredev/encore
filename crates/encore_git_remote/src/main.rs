//! `git-remote-encore` — the git remote helper for `encore://<app>` URLs.
//!
//! Git has an extension point for transports it does not know: meeting a URL
//! whose scheme it cannot handle, it looks for an executable named
//! `git-remote-<scheme>` on `PATH`, runs it, and talks to it over stdin and
//! stdout. That naming rule is why this is a binary of its own rather than a
//! subcommand — git finds it by file name or not at all.
//!
//! The protocol used here is the smallest one git offers. This helper answers
//! `capabilities` with `*connect` alone, which advertises: *I cannot speak git's
//! object protocol, but I can put you through to something that can.* Git then
//! asks to `connect git-upload-pack` (fetch) or `git-receive-pack` (push), this
//! end replies with one empty line meaning "you are through", and from that byte
//! on its stdin and stdout simply *are* the git wire protocol. Git does the real
//! work; this is a tunnel.
//!
//! The tunnel is ssh, and the interesting part is how it authenticates. Encore's
//! git server accepts a *token* rather than an ssh key, so the key offered here
//! is a well-known one that means nothing except "ask me for a token instead",
//! and the token travels in the remote command. That is why `git push encore`
//! works with no ssh key configured anywhere.
//
// `HelperError` wraps `PlatformError`; see that crate's `result_large_err` note.
#![allow(clippy::result_large_err)]

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use encore_platform::{CredentialStore, PlatformClient, PlatformConfig, Secret, TokenSource};

/// A private key that is meant to be public.
///
/// Encore's ssh server recognizes it as a request for token authentication
/// rather than as a credential — presenting it proves nothing and grants
/// nothing. The authority is the token in the remote command; this only selects
/// which way the server should ask.
///
/// Byte for byte the Go helper's, because the server matches it exactly.
const SENTINEL_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACCyj3F5Tp1eBIp7rMohszumYzlys/BFfmX/LVkXJS8magAAAJjsp3yz7Kd8
swAAAAtzc2gtZWQyNTUxOQAAACCyj3F5Tp1eBIp7rMohszumYzlys/BFfmX/LVkXJS8mag
AAAEDMiwRrf5WET2mTKjKjX7z6vox3n6hKGKbP7V4MDtVre7KPcXlOnV4EinusyiGzO6Zj
OXKz8EV+Zf8tWRclLyZqAAAAE2VuY29yZS1zZW50aW5lbC1rZXkBAg==
-----END OPENSSH PRIVATE KEY-----
";

/// What this helper tells git it can do.
///
/// The `*` marks the capability mandatory: a git too old to understand `connect`
/// must fail loudly rather than fall back to a transport this helper cannot
/// serve. The blank line terminates the list.
const CAPABILITIES: &str = "*connect\n\n";

/// The prefix git strips to find this helper, and that this helper strips to
/// find its scheme.
const HELPER_PREFIX: &str = "git-remote-";

/// Where each scheme's git server lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Endpoint {
    scheme: &'static str,
    host: &'static str,
    port: &'static str,
}

/// The schemes this helper serves.
///
/// Which one applies comes from the name the binary was invoked under, so
/// installing the same executable as `git-remote-encorelocal` points it at a
/// development server. That is the Go helper's trick, and the only reason argv[0]
/// is read at all.
const ENDPOINTS: &[Endpoint] = &[
    Endpoint {
        scheme: "encore",
        host: "git.encore.dev",
        port: "22",
    },
    Endpoint {
        scheme: "encorelocal",
        host: "localhost",
        port: "9040",
    },
];

#[derive(Debug, thiserror::Error)]
enum HelperError {
    #[error("{0} is not a git remote helper name; it must be git-remote-<scheme>")]
    NotAHelperName(String),

    #[error("no Encore git server is configured for {scheme}:// URLs")]
    UnknownScheme { scheme: String },

    #[error("git did not provide a remote URL")]
    NoUrl,

    #[error("{url} is not an {scheme}:// URL")]
    WrongScheme { url: String, scheme: String },

    #[error("{url} does not specify an app")]
    NoApp { url: String },

    #[error("not logged in to the Encore Platform: {0}")]
    Auth(#[from] encore_platform::AuthError),

    #[error(transparent)]
    Platform(#[from] encore_platform::PlatformError),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("unsupported git remote command: {0}")]
    Unsupported(String),
}

fn main() {
    if let Err(err) = run() {
        // Prefixed the way git's own helpers report, so the message reads as
        // coming from the transport rather than from nowhere.
        eprintln!("git-remote-encore: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), HelperError> {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let endpoint = endpoint_for(argv.first().map(OsString::as_os_str).unwrap_or_default())?;

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();

    while let Some(line) = lines.next().transpose()? {
        match parse_command(&line) {
            Request::Capabilities => {
                // Flushed, because git waits on this before it will say
                // anything else.
                let mut stdout = std::io::stdout();
                stdout.write_all(CAPABILITIES.as_bytes())?;
                stdout.flush()?;
            }
            Request::Connect(service) => return connect(endpoint, &argv, &service),
            // Git sends a blank line when it has decided not to proceed.
            Request::Done => return Ok(()),
            Request::Unsupported(other) => return Err(HelperError::Unsupported(other)),
        }
    }
    Ok(())
}

/// A line git sent.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Capabilities,
    Connect(String),
    Done,
    Unsupported(String),
}

fn parse_command(line: &str) -> Request {
    // A line read on Windows may keep its carriage return, and `capabilities\r`
    // is the same request — treating it as unsupported would break the
    // handshake before it started.
    let line = line.trim_end_matches(['\r', '\n']);
    match line {
        "" => Request::Done,
        "capabilities" => Request::Capabilities,
        _ => match line.strip_prefix("connect ") {
            Some(service) => Request::Connect(service.to_owned()),
            None => Request::Unsupported(line.to_owned()),
        },
    }
}

/// The endpoint implied by the name this binary was invoked under.
fn endpoint_for(argv0: &OsStr) -> Result<Endpoint, HelperError> {
    let file = Path::new(argv0)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();

    // Git looks for `git-remote-encore.exe` on Windows, so argv[0] carries the
    // extension there. Stripped by name rather than with `file_stem`, which cuts
    // at the *last* dot and would quietly eat the tail of any scheme containing
    // one — and a scheme may contain one.
    let name = file.strip_suffix(".exe").unwrap_or(&file);

    let scheme = name
        .strip_prefix(HELPER_PREFIX)
        .ok_or_else(|| HelperError::NotAHelperName(name.to_owned()))?;

    ENDPOINTS
        .iter()
        .copied()
        .find(|endpoint| endpoint.scheme == scheme)
        .ok_or_else(|| HelperError::UnknownScheme {
            scheme: scheme.to_owned(),
        })
}

/// The URL git named, from the arguments it was invoked with.
///
/// Git passes the remote's name and then its URL, or the URL twice when the
/// remote is anonymous. Preferring the second argument and falling back to the
/// first covers both — the Go helper indexes argv[2] and would panic given only
/// one.
fn url_in(argv: &[OsString]) -> Result<String, HelperError> {
    argv.get(2)
        .or_else(|| argv.get(1))
        .map(|arg| arg.to_string_lossy().into_owned())
        .ok_or(HelperError::NoUrl)
}

/// The app id in a remote URL.
///
/// A prefix strip rather than a URL parse, deliberately. These URLs are written
/// by `encore platform link` in exactly one shape, and a general parser would
/// lowercase the host and apply IDNA rules to it — neither of which an app id
/// asked for, and one of which mangles the underscore an EID contains.
fn app_in(url: &str, scheme: &str) -> Result<String, HelperError> {
    let rest =
        url.strip_prefix(&format!("{scheme}://"))
            .ok_or_else(|| HelperError::WrongScheme {
                url: url.to_owned(),
                scheme: scheme.to_owned(),
            })?;

    // The trailing slash and `.git` suffix are things git and people add; the
    // server wants neither.
    let app = rest.trim_end_matches('/');
    let app = app.strip_suffix(".git").unwrap_or(app);

    // Checked rather than trusted: it ends up inside a quoted argument on the
    // far side, so anything that is not an id has no business being sent.
    encore_platform::app::check_app_id(app).map_err(|_| HelperError::NoApp {
        url: url.to_owned(),
    })?;
    Ok(app.to_owned())
}

fn connect(endpoint: Endpoint, argv: &[OsString], service: &str) -> Result<(), HelperError> {
    let url = url_in(argv)?;
    let app = app_in(&url, endpoint.scheme)?;
    let token = access_token()?;

    let key = write_sentinel_key()?;
    // An empty config file of its own: ssh would otherwise apply whatever `Host`
    // stanzas the machine holds for this hostname, and a redirected or key-pinned
    // host would break a connection that has nothing to do with them.
    let config = tempfile::NamedTempFile::new()?;

    // Git waits for this before sending a byte of its protocol, so it goes out
    // before ssh is spawned — and is flushed, or ssh would inherit a stdout with
    // git's go-ahead still sitting in the buffer.
    {
        let mut stdout = std::io::stdout();
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }

    let mut command = Command::new("ssh");
    command
        .args(ssh_args(
            config.path(),
            key.path(),
            endpoint,
            &remote_command(&token, service, &app),
        ))
        .env_clear()
        .envs(ssh_env())
        // Inherited, not piped: from here the child's stdin and stdout are
        // git's, and this process has nothing left to say on them.
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let status = command.status()?;
    if !status.success() {
        // Git reads the helper's exit status, so ssh's is passed straight
        // through rather than flattened into a generic failure.
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// The arguments ssh is given.
///
/// Separated out so the shape can be checked without opening a connection.
fn ssh_args(config: &Path, key: &Path, endpoint: Endpoint, command: &str) -> Vec<OsString> {
    vec![
        // No X11 forwarding and no pty: this is a pipe, not a session.
        OsString::from("-x"),
        OsString::from("-T"),
        OsString::from("-F"),
        config.as_os_str().to_owned(),
        // Offer the sentinel and nothing else. Without this ssh would try every
        // key an agent holds first, and could be refused before the server is
        // ever asked for a token.
        OsString::from("-o"),
        OsString::from("IdentitiesOnly=yes"),
        OsString::from("-i"),
        key.as_os_str().to_owned(),
        OsString::from("-p"),
        OsString::from(endpoint.port),
        OsString::from(endpoint.host),
        OsString::from(command),
    ]
}

/// The command run on the far side.
///
/// The token rides here rather than in the key, which is the whole scheme: the
/// server reads it, resolves the app, and runs the git service against it.
fn remote_command(token: &Secret, service: &str, app: &str) -> String {
    format!("token={} {service} '{app}'", token.expose())
}

/// Environment variables ssh keeps.
///
/// Everything else is cleared, and that is what keeps the local machine out of
/// the connection: `SSH_ASKPASS` with `DISPLAY` can raise a graphical password
/// prompt in the middle of a fetch, and `SSH_AUTH_SOCK` invites an agent into an
/// exchange meant to use one specific key.
///
/// `PATH` survives because ssh is found through it, and because ssh finds its own
/// helpers the same way. The Windows entries survive because a process there
/// needs `SystemRoot` to load system libraries at all — an empty environment is
/// not a hardening measure there but a crash.
#[cfg(windows)]
const KEEP_ENV: &[&str] = &[
    "PATH",
    "SystemRoot",
    "SystemDrive",
    "TEMP",
    "TMP",
    "USERPROFILE",
];

/// See the Windows list above.
#[cfg(not(windows))]
const KEEP_ENV: &[&str] = &["PATH"];

fn ssh_env() -> Vec<(OsString, OsString)> {
    KEEP_ENV
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value)))
        .collect()
}

/// Writes the sentinel key to a file only its owner can read.
///
/// Not a precaution: ssh refuses a key file others can read, so a wider mode
/// means the fetch fails outright. `tempfile` already creates at `0600`; it is
/// set again so the guarantee is stated where it is depended on.
fn write_sentinel_key() -> Result<tempfile::NamedTempFile, HelperError> {
    let mut file = tempfile::NamedTempFile::new()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }

    file.write_all(SENTINEL_KEY.as_bytes())?;
    file.flush()?;
    Ok(file)
}

/// A usable access token, refreshing the stored one if it has aged out.
///
/// A current-thread runtime: this process exists to hand two pipes to ssh, and
/// spinning up a thread pool for one HTTP request it will usually not even make
/// would be the heaviest thing it does.
fn access_token() -> Result<Secret, HelperError> {
    let config = PlatformConfig::from_env(env!("CARGO_PKG_VERSION"))?;
    let client = PlatformClient::new(config)?;
    let store = CredentialStore::from_env().map_err(encore_platform::AuthError::from)?;
    let source = TokenSource::new(store, client);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(source.access_token())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_capability_list_is_the_one_git_expects() {
        // One capability per line, terminated by a blank one.
        let mut lines = CAPABILITIES.split('\n');
        assert_eq!(lines.next(), Some("*connect"));
        assert_eq!(lines.next(), Some(""));
    }

    #[test]
    fn the_lines_git_sends_are_understood() {
        assert_eq!(parse_command("capabilities"), Request::Capabilities);
        assert_eq!(
            parse_command("connect git-upload-pack"),
            Request::Connect("git-upload-pack".into())
        );
        assert_eq!(
            parse_command("connect git-receive-pack"),
            Request::Connect("git-receive-pack".into())
        );
        // Git terminates with an empty line rather than closing the pipe.
        assert_eq!(parse_command(""), Request::Done);
        assert_eq!(parse_command("list"), Request::Unsupported("list".into()));
    }

    #[test]
    fn a_carriage_return_does_not_change_a_command() {
        assert_eq!(parse_command("capabilities\r"), Request::Capabilities);
        assert_eq!(
            parse_command("connect git-upload-pack\r"),
            Request::Connect("git-upload-pack".into())
        );
    }

    #[test]
    fn the_scheme_comes_from_the_name_it_was_invoked_under() {
        // How one executable serves a development server: install it as
        // `git-remote-encorelocal` and `encorelocal://` URLs reach localhost.
        let production = endpoint_for(OsStr::new("/usr/local/bin/git-remote-encore")).unwrap();
        assert_eq!(production.scheme, "encore");
        assert_eq!((production.host, production.port), ("git.encore.dev", "22"));

        let local = endpoint_for(OsStr::new("git-remote-encorelocal")).unwrap();
        assert_eq!(local.scheme, "encorelocal");
        assert_eq!((local.host, local.port), ("localhost", "9040"));
    }

    #[test]
    fn a_windows_executable_suffix_is_not_part_of_the_scheme() {
        // Named without a directory so the assertion is about the suffix rather
        // than about which character separates path components — that differs by
        // platform, and it is `std`'s business rather than this module's.
        let endpoint = endpoint_for(OsStr::new("git-remote-encore.exe")).unwrap();
        assert_eq!(endpoint.scheme, "encore");
    }

    #[test]
    fn only_an_executable_suffix_is_cut_from_the_name() {
        // The reason `file_stem` is not used: it cuts at the last dot, so a
        // scheme with one in it would arrive truncated and match nothing —
        // reported as an unknown scheme rather than mistaken for a known one.
        assert!(matches!(
            endpoint_for(OsStr::new("git-remote-encore.dev")),
            Err(HelperError::UnknownScheme { scheme }) if scheme == "encore.dev"
        ));
    }

    #[test]
    fn a_name_that_is_not_a_helper_is_refused() {
        for argv0 in ["encore", "/usr/bin/ssh", ""] {
            assert!(
                matches!(
                    endpoint_for(OsStr::new(argv0)),
                    Err(HelperError::NotAHelperName(_))
                ),
                "{argv0:?}"
            );
        }
        assert!(matches!(
            endpoint_for(OsStr::new("git-remote-http")),
            Err(HelperError::UnknownScheme { .. })
        ));
    }

    #[test]
    fn the_app_is_taken_from_the_url() {
        assert_eq!(app_in("encore://shop-a4b2", "encore").unwrap(), "shop-a4b2");
        // The other id form the platform issues.
        assert_eq!(
            app_in("encore://app_00tt2knrirfk1b3j4i5g", "encore").unwrap(),
            "app_00tt2knrirfk1b3j4i5g"
        );
        // What git and people add on the end.
        assert_eq!(
            app_in("encore://shop-a4b2.git", "encore").unwrap(),
            "shop-a4b2"
        );
        assert_eq!(
            app_in("encore://shop-a4b2/", "encore").unwrap(),
            "shop-a4b2"
        );
        assert_eq!(
            app_in("encorelocal://shop-a4b2", "encorelocal").unwrap(),
            "shop-a4b2"
        );
    }

    #[test]
    fn an_underscore_survives_being_read() {
        // Why this is a prefix strip and not a URL parse: an EID contains an
        // underscore, which is not legal in a hostname, so a parser would either
        // reject it or mangle it.
        let app = app_in("encore://app_00tt2knrirfk1b3j4i5g", "encore").unwrap();
        assert!(app.contains('_'), "{app}");
    }

    #[test]
    fn a_url_for_somewhere_else_is_refused() {
        for url in [
            "https://github.com/fredr/shop.git",
            "encorelocal://shop-a4b2",
            "shop-a4b2",
        ] {
            assert!(
                matches!(app_in(url, "encore"), Err(HelperError::WrongScheme { .. })),
                "{url}"
            );
        }
    }

    #[test]
    fn an_app_that_is_not_an_app_id_never_reaches_the_command_line() {
        // It ends up inside a quoted argument on the far side, so a value
        // carrying a quote or a space is refused rather than sent.
        for url in [
            "encore://",
            "encore://shop a4b2",
            "encore://shop';id;'",
            "encore://../other",
            "encore://shop/../other",
        ] {
            assert!(
                matches!(app_in(url, "encore"), Err(HelperError::NoApp { .. })),
                "{url} was accepted"
            );
        }
    }

    #[test]
    fn the_url_is_read_from_either_position() {
        let named = [
            OsString::from("git-remote-encore"),
            OsString::from("encore"),
            OsString::from("encore://shop-a4b2"),
        ];
        assert_eq!(url_in(&named).unwrap(), "encore://shop-a4b2");

        // An anonymous remote: git passes the URL and nothing else.
        let anonymous = [
            OsString::from("git-remote-encore"),
            OsString::from("encore://shop-a4b2"),
        ];
        assert_eq!(url_in(&anonymous).unwrap(), "encore://shop-a4b2");

        assert!(matches!(
            url_in(&[OsString::from("git-remote-encore")]),
            Err(HelperError::NoUrl)
        ));
    }

    #[test]
    fn the_remote_command_carries_the_token_and_the_app() {
        let token = Secret::new("tok-123".to_owned());
        assert_eq!(
            remote_command(&token, "git-upload-pack", "shop-a4b2"),
            "token=tok-123 git-upload-pack 'shop-a4b2'"
        );
    }

    #[test]
    fn ssh_is_pinned_to_the_key_and_the_endpoint() {
        let args = ssh_args(
            Path::new("/tmp/cfg"),
            Path::new("/tmp/key"),
            ENDPOINTS[0],
            "token=t git-upload-pack 'shop-a4b2'",
        );
        let args: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        // The empty config file, so the machine's own Host stanzas cannot
        // redirect or re-key this connection.
        let at = args.iter().position(|arg| arg == "-F").unwrap();
        assert_eq!(args[at + 1], "/tmp/cfg");

        // Only the sentinel is offered, so an agent full of keys cannot get the
        // connection refused before the server is asked for a token.
        assert!(args.contains(&"IdentitiesOnly=yes".to_owned()), "{args:?}");
        let at = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[at + 1], "/tmp/key");

        // No pty, no X11: this is a pipe.
        assert!(args.contains(&"-T".to_owned()), "{args:?}");
        assert!(args.contains(&"-x".to_owned()), "{args:?}");

        // The host and the command come last, in that order, as ssh expects.
        assert_eq!(args[args.len() - 2], "git.encore.dev");
        assert_eq!(args[args.len() - 1], "token=t git-upload-pack 'shop-a4b2'");
    }

    #[test]
    fn the_sentinel_key_is_a_whole_openssh_key() {
        assert!(SENTINEL_KEY.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----\n"));
        // The trailing newline included: ssh rejects a key file without one.
        assert!(SENTINEL_KEY.ends_with("-----END OPENSSH PRIVATE KEY-----\n"));
    }

    #[test]
    fn the_key_file_is_readable_only_by_its_owner() {
        let file = write_sentinel_key().unwrap();
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), SENTINEL_KEY);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(file.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "mode was {:o}", mode & 0o777);
        }
    }

    #[test]
    fn the_environment_ssh_gets_keeps_only_what_it_needs() {
        let names: Vec<String> = ssh_env()
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();

        // PATH, because ssh is found through it.
        assert!(names.contains(&"PATH".to_owned()), "{names:?}");

        // And nothing that would let the local machine into the exchange: an
        // askpass prompt in the middle of a fetch, or an agent offering keys to
        // a connection meant to use exactly one.
        for unwanted in ["SSH_AUTH_SOCK", "SSH_ASKPASS", "DISPLAY", "SSH_AGENT_PID"] {
            assert!(!names.contains(&unwanted.to_owned()), "{unwanted} survived");
        }
    }
}
