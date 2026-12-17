//! `encore auth` — signing in to Encore Cloud, and who you are signed in as.
//!
//! `whoami` and `logout` never contact the platform and never need the daemon:
//! `whoami` works offline, and asking who you are cannot spend a token refresh
//! as a side effect. Only `login` makes a request.
//!
//! Output strings are matched to the Go CLI exactly. They are the sort of thing
//! shell scripts grep for, and there is nothing to gain by rewording them.

use std::io::{self, IsTerminal, Write};

use crate::report::{self, Hint};
use crate::term::status::ProgramStatus;
use crate::term::{self, Spinner};
use anyhow::{Result, bail};
use clap::Subcommand;
use encore_platform::login::device;
use encore_platform::{
    AuthError, CredentialStore, Credentials, CredentialsError, Identity, PlatformClient, Secret,
    login,
};

/// The `encore auth` subcommands.
///
/// Declared in alphabetical order because clap lists them in declaration order,
/// so this is what `encore auth --help` shows. Keep new ones in place rather than
/// appending them.
#[derive(Subcommand)]
pub enum AuthCommands {
    /// Log in to the Encore Platform
    ///
    /// Opens a browser to approve the login. Pass --auth-key to authenticate
    /// with a key instead.
    Login {
        /// Authenticate with an auth key instead of a browser
        ///
        /// Pass the flag without a value to be prompted for the key, or read it
        /// from stdin when input is piped:
        ///
        ///   encore auth login --auth-key                  # prompt (echo off)
        ///   echo "$KEY" | encore auth login --auth-key    # read from stdin
        ///
        /// Prefer prompting or piping over passing the key inline, since command
        /// arguments are visible in shell history and process listings. Other
        /// commands also read `$ENCORE_AUTH_KEY`, so CI usually does not need an
        /// explicit login.
        #[arg(short = 'k', long, num_args = 0..=1, verbatim_doc_comment)]
        auth_key: Option<Option<String>>,
    },

    /// Log out of the Encore Platform
    ///
    /// Removes the stored credential. A running daemon picks up the change
    /// within a second and does not need to be restarted.
    Logout,

    /// Show the currently logged-in user
    Whoami,
}

/// A failure from an `encore auth` command.
///
/// Two cases, because there are exactly two kinds of failure worth telling apart
/// when reporting one: those that can advise the user, and those that cannot.
///
/// Deliberately a typed error rather than `anyhow` all the way out. Recovering a
/// hint from an `anyhow::Error` means `downcast_ref` to each concrete type that
/// might carry one — `downcast_ref` matches on `TypeId`, so there is no way to
/// ask "does this implement `hint()`"; Rust has no cross-casting from
/// `dyn Error` to another trait object. That list of downcasts is then silently
/// wrong the moment a new error type appears. Matching on this instead makes the
/// compiler ask the question at every `?`.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    /// Authentication failed, and knows what to suggest about it.
    #[error(transparent)]
    Auth(#[from] AuthError),

    /// Something else went wrong — reading a key from the terminal, starting the
    /// async runtime — with no advice to offer beyond the message.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Hint for CommandError {
    fn hint(&self) -> Option<&str> {
        match self {
            CommandError::Auth(err) => err.hint(),
            CommandError::Other(_) => None,
        }
    }
}

// The platform crate's error types all describe authentication failures, so they
// arrive already carrying a hint.
impl From<CredentialsError> for CommandError {
    fn from(err: CredentialsError) -> Self {
        CommandError::Auth(AuthError::Credentials(err))
    }
}

impl From<encore_platform::PlatformError> for CommandError {
    fn from(err: encore_platform::PlatformError) -> Self {
        CommandError::Auth(AuthError::Platform(err))
    }
}

/// Runs an `encore auth` subcommand.
pub fn run(cmd: AuthCommands) -> Result<()> {
    match execute(cmd) {
        Ok(message) => {
            println!("{message}");
            Ok(())
        }
        Err(err) => report::fail(&err),
    }
}

/// Performs the subcommand, returning what to print on success.
fn execute(cmd: AuthCommands) -> Result<String, CommandError> {
    match cmd {
        AuthCommands::Login { auth_key } => login(auth_key, ProgramStatus::interactive_output()),
        AuthCommands::Logout => Ok(logout(&CredentialStore::from_env()?)?),
        AuthCommands::Whoami => Ok(whoami(&CredentialStore::from_env()?)?),
    }
}

fn login(
    auth_key: Option<Option<String>>,
    output: Option<io::Stderr>,
) -> Result<String, CommandError> {
    let runtime = crate::runtime()?;
    let result = runtime.block_on(run_login(
        auth_key,
        output,
        encore_os::signal::interrupt(),
        || {
            Ok((
                CredentialStore::from_env()?,
                crate::session::client::<CommandError>()?,
            ))
        },
    ));
    if let Some(result) = result {
        return result;
    }

    // Preserve the signal exit. Dropping the runtime would wait for a
    // blocking stdin read, even after the user pressed Ctrl-C.
    #[cfg(unix)]
    {
        // SAFETY: reset SIGINT to the system default before signalling ourselves.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
        std::process::exit(130);
    }
    #[cfg(windows)]
    std::process::exit(0xc000013a_u32 as i32); // STATUS_CONTROL_C_EXIT
}

async fn run_login<W: Write>(
    auth_key: Option<Option<String>>,
    output: Option<W>,
    interrupt: impl Future<Output = io::Result<()>>,
    setup: impl FnOnce() -> Result<(CredentialStore, PlatformClient), CommandError>,
) -> Option<Result<String, CommandError>> {
    let prompt = matches!(auth_key, Some(None)) && term::interactive();
    let mut status = None;
    let result = tokio::select! {
        // Register before the first report, but leave nested and piped logins alone.
        biased;
        Ok(()) = interrupt, if output.is_some() || prompt => None,
        result = async {
            let status = status.insert(ProgramStatus::start_on(output, "Logging in"));
            let result = authenticate(auth_key, status, setup).await;
            // Give an interrupt queued during the synchronous store priority.
            tokio::task::yield_now().await;
            result
        } => Some(result),
    };
    if let Some(mut status) = status {
        match &result {
            Some(Ok(_)) => status.done("Logged in"),
            Some(Err(_)) => status.error("Login failed"),
            None => status.idle("Login cancelled"),
        }
    }
    result
}

/// The nested option distinguishes three cases the user can express:
/// no flag at all (approve in a browser), the flag with a value (use that key),
/// and the flag alone (read a key from the terminal or stdin).
async fn authenticate(
    auth_key: Option<Option<String>>,
    status: &mut ProgramStatus<impl Write>,
    setup: impl FnOnce() -> Result<(CredentialStore, PlatformClient), CommandError>,
) -> Result<String, CommandError> {
    let (store, client) = setup()?;
    let credentials = match auth_key {
        None => login_in_browser(&client, status).await?,
        Some(key) => {
            let key = match key {
                Some(key) => Secret::new(key),
                None => read_auth_key(status).await?,
            };
            status.working("Logging in");
            login::with_auth_key(&client, &key).await?
        }
    };
    Ok(store_credentials(&store, &credentials)?)
}

/// The two lines that introduce a pairing code.
///
/// The code is emphasized because it is the one thing the user has to compare
/// against the browser, and the explanation below it is dimmed because it is
/// reassurance rather than instruction.
///
/// `styled` is passed in rather than read from the global so the rendering is
/// deterministic in tests.
fn pairing_code_banner(user_code: &str, styled: bool) -> String {
    let code = console::Style::new().bold().force_styling(styled);
    let note = console::Style::new().dim().force_styling(styled);
    format!(
        "Your pairing code is {}\n{}",
        code.apply_to(user_code),
        note.apply_to("This pairing code verifies your authentication with Encore."),
    )
}

/// Logs in through the browser, for a command that found nobody logged in and
/// has a terminal to do it on. Returns the confirmation line to print.
pub(crate) fn login_for_command() -> Result<String, CommandError> {
    login(None, None)
}

/// Runs the device-authorization flow: show a code, let the user approve it in a
/// browser, and wait.
async fn login_in_browser(
    client: &PlatformClient,
    status: &mut ProgramStatus<impl Write>,
) -> Result<Credentials, CommandError> {
    let authorization = device::begin(client).await?;

    // The pairing code is what lets the user confirm the page they are
    // approving belongs to this terminal, so it has to be shown before the
    // browser steals their attention.
    println!(
        "{}",
        pairing_code_banner(&authorization.user_code, term::colors_enabled_stdout())
    );

    // On a remote session a browser would open on the wrong machine, so print
    // the URL instead of pretending to have handled it.
    let opened = !crate::browser::is_ssh_session()
        && crate::browser::can_open()
        && crate::browser::open(&authorization.verification_uri);
    if opened {
        println!("Opened {} in your browser.", authorization.verification_uri);
    } else {
        println!(
            "To authenticate with Encore, please go to: {}",
            authorization.verification_uri
        );
    }
    status.blocked_auth("Approve login in browser");
    let credentials = {
        let _spinner = Spinner::start("Waiting for login confirmation");
        device::wait_for_credentials(client, &authorization).await?
    };
    status.working("Saving credentials");
    Ok(credentials)
}

/// Reads an auth key that was not supplied on the command line.
///
/// Only trailing newlines are removed from what comes back, matching the Go
/// CLI's handling of piped secret values: a key is an opaque string, so trimming
/// all whitespace could silently alter one.
async fn read_auth_key(status: &mut ProgramStatus<impl Write>) -> Result<Secret> {
    if !term::interactive() || !io::stderr().is_terminal() {
        return parse_auth_key(&term::read_secret("Enter auth key: ")?);
    }

    // The login future owns the terminal mode, not the blocking reader. Dropping
    // it on Ctrl-C restores echo before reporting cancellation.
    #[cfg(unix)]
    let _echo = EchoOff::new()?;
    status.blocked_auth("Enter auth key");
    #[cfg(unix)]
    let input = {
        use tokio::io::AsyncBufReadExt;
        write!(io::stderr(), "Enter auth key: ")?;
        let mut line = String::new();
        tokio::io::BufReader::new(tokio::io::stdin())
            .read_line(&mut line)
            .await?;
        writeln!(io::stderr())?;
        line
    };
    // Windows reads console key events directly without switching echo modes.
    #[cfg(windows)]
    let input = tokio::task::spawn_blocking(|| term::read_secret("Enter auth key: "))
        .await?
        .map_err(|err| {
            if err.kind() == io::ErrorKind::Unsupported {
                anyhow::anyhow!(
                    "cannot prompt for an auth key on this platform yet; \
                     pass it with `--auth-key=<KEY>` or pipe it to stdin"
                )
            } else {
                anyhow::Error::new(err)
            }
        })?;
    parse_auth_key(&input)
}

#[cfg(unix)]
struct EchoOff(libc::termios);

#[cfg(unix)]
impl EchoOff {
    fn new() -> io::Result<Self> {
        // SAFETY: tcgetattr initializes the buffer on success. Both calls
        // operate on stdin, the same terminal the reader uses.
        unsafe {
            let mut original = std::mem::MaybeUninit::uninit();
            if libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let original = original.assume_init();
            let mut hidden = original;
            hidden.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(original))
        }
    }
}

#[cfg(unix)]
impl Drop for EchoOff {
    fn drop(&mut self) {
        // SAFETY: restore the settings read from this terminal before the prompt.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.0) };
    }
}

/// Interprets raw input as an auth key.
fn parse_auth_key(input: &str) -> Result<Secret> {
    let key = input.trim_end_matches(['\r', '\n']);
    if key.is_empty() {
        bail!("no auth key provided");
    }
    Ok(Secret::new(key))
}

/// Describes who the stored credential belongs to.
fn whoami(store: &CredentialStore) -> Result<String, CredentialsError> {
    // The trailing period on one line but not the others is the Go CLI's, kept
    // deliberately: these exact strings are what scripts match on.
    Ok(match store.load()? {
        None => "not logged in.".to_owned(),
        Some(credentials) => format!("logged in as {}", credentials.identity()),
    })
}

/// Removes the stored credential.
fn logout(store: &CredentialStore) -> Result<String, CredentialsError> {
    // The platform links the telemetry id to whoever reports under it while
    // logged in, and cannot link it to a second account. So whoever logs in
    // next on this machine gets an id of their own.
    crate::telemetry::rotate_anon_id();
    let had_credentials = store.delete()?;
    // The Go CLI reports the same thing either way, and logging out while
    // already logged out is not worth a different answer: the end state is what
    // was asked for.
    tracing::debug!(had_credentials, "logged out");
    Ok("encore: logged out.".to_owned())
}

/// Persists freshly obtained credentials.
fn store_credentials(
    store: &CredentialStore,
    credentials: &Credentials,
) -> Result<String, CredentialsError> {
    store.store(credentials)?;
    // A running daemon picks these up within a second; nothing to restart.
    tracing::debug!(identity = %credentials.identity(), "logged in");
    Ok(login_success_message(
        &credentials.identity(),
        term::colors_enabled_stdout(),
    ))
}

/// Confirms a login, naming who it was for.
///
/// Named rather than left to `whoami`, because with an auth key the account is
/// not always the one the user expected. Piped output goes without the tick, so
/// it stays plain ASCII and easy to match on; the identity is named either way.
fn login_success_message(identity: &Identity, styled: bool) -> String {
    let name = console::Style::new().bold().force_styling(styled);
    let tick = console::Style::new().green().force_styling(styled);

    let prefix = if styled {
        format!("{} ", tick.apply_to(term::TICK))
    } else {
        String::new()
    };

    format!("{prefix}Logged in as {}", name.apply_to(identity))
}

#[cfg(test)]
mod tests {
    use encore_platform::Credentials;

    use super::*;

    fn store() -> (tempfile::TempDir, CredentialStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(tmp.path().join(".auth_token"));
        (tmp, store)
    }

    fn write(store: &CredentialStore, json: &str) {
        let credentials: Credentials = serde_json::from_str(json).unwrap();
        store.store(&credentials).unwrap();
    }

    async fn fake_platform() -> PlatformClient {
        use axum::{Router, routing::post};
        use encore_platform::PlatformConfig;

        let api = Router::new()
            .route("/login/auth-key", post(async || {
                r#"{"ok":true,"data":{"app_slug":"fixture","token":{"access_token":"secret"}}}"#
            }))
            .route("/oauth/device-auth", post(async || {
                r#"{"device_code":"private","user_code":"code","verification_uri":"https://invalid.invalid/approve","interval":1}"#
            }))
            .route("/oauth/token", post(async || {
                r#"{"email":"user@example.invalid","access_token":"secret"}"#
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
        PlatformClient::new(PlatformConfig::new(&url, "test").unwrap()).unwrap()
    }

    fn assert_reports(bytes: &[u8], expected: &[(&str, &str)]) {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let records: String = expected
            .iter()
            .map(|(state, message)| {
                let msg = STANDARD.encode(message);
                format!("\x1b]7501;state={state}:app=encore:msg={msg}\x1b\\")
            })
            .collect();
        assert_eq!(std::str::from_utf8(bytes).unwrap(), records);
    }

    #[tokio::test]
    async fn browser_login_reports_only_static_messages_and_stores_before_success() {
        let (_tmp, store) = store();
        let client = fake_platform().await;
        let mut bytes = Vec::new();
        run_login(None, Some(&mut bytes), std::future::pending(), || {
            Ok((store.clone(), client))
        })
        .await
        .unwrap()
        .unwrap();
        assert!(store.load().unwrap().is_some());
        assert_reports(
            &bytes,
            &[
                ("working", "Logging in"),
                ("blocked:kind=auth", "Approve login in browser"),
                ("working", "Saving credentials"),
                ("done", "Logged in"),
            ],
        );
    }

    #[tokio::test]
    async fn supplied_key_never_blocks_and_a_failed_store_never_reports_success() {
        let (_tmp, store) = store();
        std::fs::create_dir(store.path()).unwrap();
        let client = fake_platform().await;
        let mut bytes = Vec::new();
        let result = run_login(
            Some(Some("key".into())),
            Some(&mut bytes),
            std::future::pending(),
            || Ok((store, client)),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(CommandError::Auth(AuthError::Credentials(_)))
        ));
        assert_reports(
            &bytes,
            &[("working", "Logging in"), ("error", "Login failed")],
        );
    }

    #[tokio::test]
    async fn interrupt_is_armed_before_setup_and_wins_if_queued_during_storage() {
        let (_tmp, store) = store();
        let client = fake_platform().await;
        let mut bytes = Vec::new();
        let armed = std::cell::Cell::new(false);
        let interrupt = std::future::poll_fn(|_| {
            armed.set(true);
            if store.path().is_file() {
                std::task::Poll::Ready(Ok(()))
            } else {
                std::task::Poll::Pending
            }
        });
        let result = run_login(
            Some(Some("key".into())),
            Some(&mut bytes),
            interrupt,
            || {
                assert!(armed.get());
                Ok((store.clone(), client))
            },
        )
        .await;
        assert!(result.is_none());
        assert_reports(
            &bytes,
            &[("working", "Logging in"), ("idle", "Login cancelled")],
        );
    }

    #[test]
    fn whoami_reports_a_user_by_email() {
        let (_tmp, store) = store();
        write(
            &store,
            r#"{"access_token":"t","actor":"usr_1","email":"dev@encore.dev"}"#,
        );
        assert_eq!(whoami(&store).unwrap(), "logged in as dev@encore.dev");
    }

    #[test]
    fn whoami_reports_an_app_by_slug() {
        let (_tmp, store) = store();
        write(
            &store,
            r#"{"access_token":"t","actor":"app_1","app_slug":"my-app"}"#,
        );
        assert_eq!(whoami(&store).unwrap(), "logged in as app my-app");
    }

    #[test]
    fn whoami_reports_being_logged_out() {
        let (_tmp, store) = store();
        assert_eq!(whoami(&store).unwrap(), "not logged in.");
    }

    /// An expired credential still identifies its owner: `whoami` answers from
    /// the file and must not try to renew anything.
    #[test]
    fn whoami_does_not_care_whether_the_token_is_expired() {
        let (_tmp, store) = store();
        write(
            &store,
            r#"{"access_token":"t","expiry":"2000-01-01T00:00:00Z","email":"dev@encore.dev"}"#,
        );
        assert_eq!(whoami(&store).unwrap(), "logged in as dev@encore.dev");
    }

    #[test]
    fn whoami_surfaces_a_corrupt_credential_file() {
        let (tmp, store) = store();
        std::fs::write(tmp.path().join(".auth_token"), "not json").unwrap();

        let err = whoami(&store).unwrap_err();
        // Reporting "not logged in" here would be a lie that hides the problem.
        assert!(matches!(err, CredentialsError::Parse { .. }));
        assert!(err.to_string().contains("encore auth login"));
    }

    #[test]
    fn a_successful_login_names_who_you_are() {
        let user = Identity::User {
            email: "dev@encore.dev".into(),
        };
        assert_eq!(
            login_success_message(&user, false),
            "Logged in as dev@encore.dev"
        );

        let app = Identity::App {
            slug: "ci-app".into(),
        };
        assert_eq!(
            login_success_message(&app, false),
            "Logged in as app ci-app"
        );
    }

    #[test]
    fn a_styled_confirmation_is_ticked_and_balanced() {
        let styled = login_success_message(
            &Identity::User {
                email: "dev@encore.dev".into(),
            },
            true,
        );
        // Ticked where `console` takes the terminal to draw one (not, say,
        // a Windows console outside Windows Terminal); never a lone space.
        let tick = crate::term::TICK.to_string();
        if tick.is_empty() {
            assert!(styled.starts_with("Logged in as "), "{styled:?}");
        } else {
            assert!(styled.contains(&tick), "{styled}");
        }
        assert_eq!(
            styled.matches("\x1b[0m").count(),
            styled.matches("\x1b[32m").count() + styled.matches("\x1b[1m").count(),
            "every style must be closed: {styled:?}"
        );
    }

    #[test]
    fn a_piped_confirmation_is_plain_ascii() {
        // Easy to match on, and safe on a terminal that cannot draw a tick.
        let plain = login_success_message(&Identity::App { slug: "ci".into() }, false);
        assert!(plain.is_ascii(), "{plain}");
        assert!(!plain.contains('\x1b'), "{plain:?}");
    }

    #[test]
    fn a_successful_login_reports_the_way_the_go_cli_does() {
        let (_tmp, store) = store();
        let credentials: Credentials =
            serde_json::from_str(r#"{"access_token":"t","actor":"app_1","app_slug":"ci-app"}"#)
                .unwrap();

        assert_eq!(
            store_credentials(&store, &credentials).unwrap(),
            "Logged in as app ci-app"
        );
        assert_eq!(whoami(&store).unwrap(), "logged in as app ci-app");
    }

    #[test]
    fn logging_in_replaces_any_previous_credential() {
        let (_tmp, store) = store();
        write(&store, r#"{"access_token":"old","email":"dev@encore.dev"}"#);

        let credentials: Credentials =
            serde_json::from_str(r#"{"access_token":"new","actor":"app_1","app_slug":"ci"}"#)
                .unwrap();
        store_credentials(&store, &credentials).unwrap();

        assert_eq!(whoami(&store).unwrap(), "logged in as app ci");
    }

    fn api_error(status: u16, code: &str) -> encore_platform::PlatformError {
        encore_platform::PlatformError::Api(encore_platform::ApiError {
            status,
            code: code.into(),
            detailed_error: String::new(),
            detail: None,
        })
    }

    /// A platform refusal keeps its advice on the way out through `?`, which is
    /// what `report` renders.
    #[test]
    fn a_platform_refusal_carries_its_hint() {
        let err = CommandError::from(api_error(401, "invalid_auth_key"));
        assert!(err.hint().unwrap().contains("Dashboard"));
    }

    /// The conversions must land platform and credential failures under `Auth`,
    /// not `Other` — putting them in `Other` would silently drop the hint.
    #[test]
    fn platform_and_credential_failures_keep_their_advice() {
        assert!(matches!(
            CommandError::from(api_error(401, "unauthenticated")),
            CommandError::Auth(_)
        ));

        let corrupt = CredentialsError::Parse {
            path: "/tmp/.auth_token".into(),
            source: serde_json::from_str::<Credentials>("x").unwrap_err(),
        };
        assert!(matches!(
            CommandError::from(corrupt),
            CommandError::Auth(AuthError::Credentials(_))
        ));
    }

    #[test]
    fn a_timed_out_login_advises_starting_again() {
        let err = CommandError::from(AuthError::TimedOut);
        assert!(err.hint().unwrap().contains("again"), "{err:?}");
    }

    #[test]
    fn an_error_without_advice_gets_no_hint() {
        let err = CommandError::from(anyhow::anyhow!("something went wrong"));
        assert_eq!(err.hint(), None);
    }

    #[test]
    fn an_auth_key_keeps_its_exact_value() {
        assert_eq!(parse_auth_key("ek_abc123").unwrap().expose(), "ek_abc123");
    }

    #[test]
    fn a_trailing_newline_from_a_pipe_is_removed() {
        // `echo "$KEY" | encore auth login --auth-key` adds one.
        assert_eq!(parse_auth_key("ek_abc\n").unwrap().expose(), "ek_abc");
        assert_eq!(parse_auth_key("ek_abc\r\n").unwrap().expose(), "ek_abc");
    }

    #[test]
    fn only_trailing_newlines_are_removed() {
        // A key is opaque, so trimming all whitespace could alter a valid one.
        assert_eq!(parse_auth_key("  ek_abc  ").unwrap().expose(), "  ek_abc  ");
    }

    #[test]
    fn no_input_is_an_error_rather_than_an_empty_key() {
        // Sending "" to the platform would earn a confusing `missing_auth_key`.
        assert!(parse_auth_key("").is_err());
        assert!(parse_auth_key("\n").is_err());
    }

    #[test]
    fn the_pairing_code_is_emphasized_and_its_explanation_dimmed() {
        let banner = pairing_code_banner("WDJB-MJHT", true);
        assert_eq!(
            banner,
            "Your pairing code is \x1b[1mWDJB-MJHT\x1b[0m\n\
             \x1b[2mThis pairing code verifies your authentication with Encore.\x1b[0m"
        );
    }

    #[test]
    fn a_piped_banner_carries_no_escape_sequences() {
        // Escapes leaking into a pipe is the failure that matters here.
        let banner = pairing_code_banner("WDJB-MJHT", false);
        assert!(!banner.contains('\x1b'), "got {banner:?}");
        assert_eq!(
            banner,
            "Your pairing code is WDJB-MJHT\n\
             This pairing code verifies your authentication with Encore."
        );
    }

    /// `console` closes each style it opens; this guards against a hand-rolled
    /// `format!` sneaking back in with an unbalanced escape, which would bleed
    /// into the rest of the terminal.
    #[test]
    fn every_style_is_closed_again() {
        let banner = pairing_code_banner("X", true);
        let opened = banner.matches("\x1b[1m").count() + banner.matches("\x1b[2m").count();
        assert!(opened > 0, "expected styling: {banner:?}");
        assert_eq!(banner.matches("\x1b[0m").count(), opened);
    }

    #[test]
    fn logout_removes_the_credential() {
        let (_tmp, store) = store();
        write(&store, r#"{"access_token":"t","email":"dev@encore.dev"}"#);

        assert_eq!(logout(&store).unwrap(), "encore: logged out.");
        assert_eq!(store.load().unwrap(), None);
        assert_eq!(whoami(&store).unwrap(), "not logged in.");
    }

    #[test]
    fn logout_is_idempotent() {
        let (_tmp, store) = store();
        assert_eq!(logout(&store).unwrap(), "encore: logged out.");
        assert_eq!(logout(&store).unwrap(), "encore: logged out.");
    }
}
