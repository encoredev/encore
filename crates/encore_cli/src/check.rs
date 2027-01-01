//! `encore check`: boots a fresh instance of the application and runs a spec
//! of HTTP requests against it, printing each result. Designed for
//! non-interactive agents: command results go to stdout, framed so they are
//! machine-separable; everything else (daemon narration, app logs) goes to
//! stderr.
//!
//! The spec format is one command per line; multiple commands on a line are
//! separated by a top-level `;`. Blank lines and lines starting with `#` are
//! ignored. Only `curl <target> [args...]` is supported — `<target>` is
//! `gateway://<name>/<path>`, `service://<name>/<path>`, or `/<path>` when
//! `--gateway` or `--service` is passed on the CLI, and the remaining tokens
//! are passed to curl verbatim. A response with a status of 400 or above fails
//! its command unless it passes `--no-fail` (see the daemon's `run_curl`).

use std::io::{IsTerminal, Read, Write};

use anyhow::Context;

use crate::daemon::api;
use crate::daemon::pb::{
    CheckMessage, CurlCommand, SpecCommand, SpecCommandResult, SpecComplete, check_message,
    curl_command, spec_command,
};
use crate::term::status::ProgramStatus;
use encore_daemon_api as v3;

/// Runs `encore check` and returns the process exit code: 0 when every command
/// exited 0, 1 when the app failed to start or any command failed, 130 on
/// interrupt. A malformed spec exits 2 before contacting the daemon.
pub fn run(
    spec: Option<String>,
    timeout: u32,
    gateway: Option<String>,
    service: Option<String>,
) -> anyhow::Result<i32> {
    let mut status = ProgramStatus::for_terminal();
    let result = crate::interruptible(status.is_active(), async {
        status.working("Checking");
        check(spec, timeout, gateway, service).await
    });
    match result {
        Ok(0) => status.done("Check passed"),
        Ok(130) => status.idle("Check cancelled"),
        _ => status.error("Check failed"),
    }
    result
}

async fn check(
    spec: Option<String>,
    timeout: u32,
    gateway: Option<String>,
    service: Option<String>,
) -> anyhow::Result<i32> {
    let default_target = match resolve_default_target(gateway, service) {
        Ok(target) => target,
        Err(err) => {
            eprintln!("{err}");
            return Ok(2);
        }
    };
    // The spec comes from the positional argument if given, from stdin when it
    // is piped/redirected, and is empty otherwise — a bare `encore check` is a
    // "does the app boot?" smoke test.
    let (input, source) = match spec {
        Some(spec) => (spec, "<spec>"),
        None if !std::io::stdin().is_terminal() => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("read spec from stdin")?;
            (buf, "<stdin>")
        }
        None => (String::new(), "<spec>"),
    };
    let commands = match parse_spec(&input, source, default_target.as_ref()) {
        Ok(commands) => commands,
        Err(err) => {
            eprintln!("{err}");
            return Ok(2);
        }
    };

    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = crate::find_app_root()?;

    let api = crate::daemon_api(&socket_path).await?;
    let mut stream = api
        .builds
        .check(v3::CheckRequest {
            workspace: crate::workspace(&app_root, None),
            // The spec is parsed into the daemon's own commands, which
            // these are on the wire.
            commands: commands.iter().map(api::up).collect(),
            ready_timeout_seconds: timeout,
            // The daemon renders diagnostics, so it can't see our terminal;
            // tell it whether to use ANSI color based on ours.
            color: crate::term::colors_enabled_stderr(),
            // Our environment, for the daemon to start the instance in
            // (see BuildRequest.environ).
            environ: std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
            ..Default::default()
        })
        .await
        .map_err(|err| crate::api_error("Builds.Check", err))?;

    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    loop {
        tokio::select! {
            // Interrupt: returning drops the stream, which the daemon
            // observes and shuts the app instance down.
            _ = encore_os::signal::interrupt() => return anyhow::Ok(130), // 128 + SIGINT
            msg = stream.message() => match msg.context("read Check output")? {
                Some(msg) => match api::down::<_, CheckMessage>(&msg.to_owned_message()).msg {
                    Some(check_message::Msg::Output(out)) => {
                        // Daemon and app log noise routes to *our* stderr —
                        // stdout is for command results only.
                        stderr.write_all(&out.stderr)?;
                        stderr.write_all(&out.stdout)?;
                        stderr.flush()?;
                    }
                    Some(check_message::Msg::Result(r)) => render_result(&mut stdout, &r)?,
                    Some(check_message::Msg::Complete(c)) => return anyhow::Ok(render_complete(&c)),
                    None => {}
                },
                None => {
                    eprintln!("check: stream closed unexpectedly without a completion message");
                    return anyhow::Ok(1);
                }
            },
        }
    }
}

/// Prints one command's result to stdout, framed by `=== [i/N] ... ===` lines
/// so multiple results are machine-separable.
fn render_result(stdout: &mut impl Write, r: &SpecCommandResult) -> std::io::Result<()> {
    writeln!(stdout, "=== [{}/{}] {} ===", r.index, r.total, r.display)?;
    if !r.stdout.is_empty() {
        stdout.write_all(&r.stdout)?;
        if r.stdout.last() != Some(&b'\n') {
            writeln!(stdout)?;
        }
    }
    if !r.stderr.is_empty() {
        writeln!(stdout, "--- stderr ---")?;
        stdout.write_all(&r.stderr)?;
        if r.stderr.last() != Some(&b'\n') {
            writeln!(stdout)?;
        }
    }
    writeln!(stdout, "--- exit: {} ---", r.exit_code)?;
    stdout.flush()
}

/// Prints the completion summary to stderr and returns the process exit code.
fn render_complete(c: &SpecComplete) -> i32 {
    if !c.error.is_empty() {
        eprintln!("check: {}", c.error);
        return 1;
    }
    // Without a spec the check is that the app starts.
    if c.total == 0 {
        eprintln!(
            "check: {}/{} services ready",
            c.services_ready, c.services_total
        );
        return 0;
    }
    eprintln!("check: {}/{} commands succeeded", c.succeeded, c.total);
    if c.succeeded == c.total { 0 } else { 1 }
}

/// Validates the optional `--gateway` / `--service` default target for bare
/// `/path` commands in a spec.
fn resolve_default_target(
    gateway: Option<String>,
    service: Option<String>,
) -> Result<Option<curl_command::Target>, String> {
    match (gateway, service) {
        (Some(_), Some(_)) => Err("--gateway and --service cannot be used together".to_string()),
        (Some(name), None) => {
            validate_target_name(&name, "--gateway")?;
            Ok(Some(curl_command::Target::Gateway(name)))
        }
        (None, Some(name)) => {
            validate_target_name(&name, "--service")?;
            Ok(Some(curl_command::Target::Service(name)))
        }
        (None, None) => Ok(None),
    }
}

fn validate_target_name(name: &str, flag: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name.chars().any(char::is_whitespace) {
        return Err(format!("{flag} value {name:?} must be a non-empty name"));
    }
    Ok(())
}

/// Parses a single `curl` target token into `(target, path)`.
///
/// Accepts `gateway://<name>[/<path>]`, `service://<name>[/<path>]`, or a bare
/// `/<path>` when `default_target` was supplied via `--gateway` or `--service`.
fn parse_curl_target(
    raw: &str,
    default_target: Option<&curl_command::Target>,
) -> Result<(curl_command::Target, String), String> {
    if let Some(rest) = raw.strip_prefix("gateway://") {
        let (name, path) = split_target_and_path(rest);
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(format!(
                "curl target {raw:?} must name a gateway (e.g. gateway://api/ping)"
            ));
        }
        return Ok((curl_command::Target::Gateway(name.to_string()), path));
    }
    if let Some(rest) = raw.strip_prefix("service://") {
        let (name, path) = split_target_and_path(rest);
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(format!(
                "curl target {raw:?} must name a service (e.g. service://users/health)"
            ));
        }
        return Ok((curl_command::Target::Service(name.to_string()), path));
    }
    if raw.starts_with('/') {
        let Some(target) = default_target else {
            return Err(format!(
                "curl path {raw:?} has no target; use gateway://<name>{raw} or service://<name>{raw}, or pass --gateway / --service"
            ));
        };
        return Ok((target.clone(), raw.to_string()));
    }
    Err(format!(
        "invalid curl target {raw:?} (expected gateway://<name>/..., service://<name>/..., or a /path with --gateway / --service)"
    ))
}

/// Splits the remainder after `gateway://` or `service://` into `(name, path)`,
/// normalizing a missing path (or query-only remainder) to start with `/`.
fn split_target_and_path(rest: &str) -> (&str, String) {
    match rest.find(['/', '?', '#']) {
        Some(idx) if rest.as_bytes()[idx] == b'/' => (&rest[..idx], rest[idx..].to_string()),
        Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
        None => (rest, "/".to_string()),
    }
}

/// Parses a check spec (see the module docs for the format). `source` names
/// the input in error messages.
fn parse_spec(
    input: &str,
    source: &str,
    default_target: Option<&curl_command::Target>,
) -> Result<Vec<SpecCommand>, String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut commands = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let line_no = idx + 1;
        let raw = raw.trim();
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let segments = tokenize(raw).map_err(|e| format!("{source}:{line_no}: {e}"))?;
        for tokens in segments {
            let Some((cmd, rest)) = tokens.split_first() else {
                continue;
            };
            match cmd.as_str() {
                "curl" => {
                    let Some((raw_target, args)) = rest.split_first() else {
                        return Err(format!(
                            "{source}:{line_no}: curl requires a target argument"
                        ));
                    };
                    let (target, path) = parse_curl_target(raw_target, default_target)
                        .map_err(|e| format!("{source}:{line_no}: {e}"))?;
                    if crate::daemon::check::starts_another_transfer(args) {
                        return Err(format!(
                            "{source}:{line_no}: curl's --next is not supported: a command makes one request"
                        ));
                    }
                    commands.push(SpecCommand {
                        cmd: Some(spec_command::Cmd::Curl(CurlCommand {
                            path,
                            args: args.to_vec(),
                            target: Some(target),
                        })),
                    });
                }
                other => {
                    return Err(format!(
                        "{source}:{line_no}: unsupported command {other:?} (only 'curl' is supported)"
                    ));
                }
            }
        }
    }
    Ok(commands)
}

/// Splits a spec line into one or more command segments, each a list of
/// shell-style tokens. A top-level `;` (outside any quotes) ends a segment.
/// Handles single quotes (literal), double quotes (with backslash escapes for
/// `\"` and `\\`), and backslash escapes outside quotes — the small subset of
/// POSIX shell tokenization curl-style argument lists need.
fn tokenize(line: &str) -> Result<Vec<Vec<String>>, String> {
    #[derive(PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }

    fn flush_tok(tokens: &mut Vec<String>, cur: &mut String, in_tok: &mut bool) {
        if *in_tok {
            tokens.push(std::mem::take(cur));
            *in_tok = false;
        }
    }
    fn flush_seg(
        segments: &mut Vec<Vec<String>>,
        tokens: &mut Vec<String>,
        cur: &mut String,
        in_tok: &mut bool,
    ) {
        flush_tok(tokens, cur, in_tok);
        if !tokens.is_empty() {
            segments.push(std::mem::take(tokens));
        }
    }

    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_tok = false;
    let mut quote = Quote::None;

    let mut chars = line.chars().peekable();
    while let Some(r) = chars.next() {
        match quote {
            Quote::Single => {
                if r == '\'' {
                    quote = Quote::None;
                    continue;
                }
                cur.push(r);
                in_tok = true;
            }
            Quote::Double => {
                if r == '\\'
                    && let Some(&next) = chars.peek()
                    && (next == '"' || next == '\\')
                {
                    cur.push(next);
                    in_tok = true;
                    chars.next();
                    continue;
                }
                if r == '"' {
                    quote = Quote::None;
                    continue;
                }
                cur.push(r);
                in_tok = true;
            }
            Quote::None => match r {
                ' ' | '\t' => flush_tok(&mut tokens, &mut cur, &mut in_tok),
                ';' => flush_seg(&mut segments, &mut tokens, &mut cur, &mut in_tok),
                '\'' => {
                    quote = Quote::Single;
                    in_tok = true;
                }
                '"' => {
                    quote = Quote::Double;
                    in_tok = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                        in_tok = true;
                    }
                }
                _ => {
                    cur.push(r);
                    in_tok = true;
                }
            },
        }
    }
    if quote != Quote::None {
        return Err("unterminated quote".to_string());
    }
    flush_seg(&mut segments, &mut tokens, &mut cur, &mut in_tok);
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unwraps a parsed command into its (target, path, args).
    fn curl(cmd: &SpecCommand) -> (curl_command::Target, &str, Vec<&str>) {
        match &cmd.cmd {
            Some(spec_command::Cmd::Curl(c)) => (
                c.target.clone().expect("target"),
                c.path.as_str(),
                c.args.iter().map(String::as_str).collect(),
            ),
            None => panic!("not a curl command"),
        }
    }

    fn gw(name: &str) -> curl_command::Target {
        curl_command::Target::Gateway(name.to_string())
    }

    fn svc(name: &str) -> curl_command::Target {
        curl_command::Target::Service(name.to_string())
    }

    #[test]
    fn parses_targets_paths_args_and_segments() {
        let cmds = parse_spec(
            "curl gateway://api/ping; curl service://users/hello/world -i; curl gateway://admin; curl service://billing?limit=5",
            "<spec>",
            None,
        )
        .unwrap();
        assert_eq!(cmds.len(), 4);
        assert_eq!(curl(&cmds[0]), (gw("api"), "/ping", vec![]));
        assert_eq!(curl(&cmds[1]), (svc("users"), "/hello/world", vec!["-i"]));
        assert_eq!(curl(&cmds[2]), (gw("admin"), "/", vec![]));
        assert_eq!(curl(&cmds[3]), (svc("billing"), "/?limit=5", vec![]));
    }

    #[test]
    fn bare_paths_use_default_target_and_explicit_targets_override_it() {
        let default_gw = gw("api");
        let cmds = parse_spec(
            "curl /ping; curl service://users/health -i; curl gateway://admin/stats",
            "<spec>",
            Some(&default_gw),
        )
        .unwrap();
        assert_eq!(cmds.len(), 3);
        assert_eq!(curl(&cmds[0]), (gw("api"), "/ping", vec![]));
        assert_eq!(curl(&cmds[1]), (svc("users"), "/health", vec!["-i"]));
        assert_eq!(curl(&cmds[2]), (gw("admin"), "/stats", vec![]));

        let default_svc = svc("users");
        let cmds = parse_spec("curl /health", "<spec>", Some(&default_svc)).unwrap();
        assert_eq!(curl(&cmds[0]), (svc("users"), "/health", vec![]));
    }

    #[test]
    fn accepts_a_leading_utf8_bom() {
        let cmds = parse_spec(
            "\u{feff}curl gateway://api/notes -d '\u{feff}body'\r\n",
            "<stdin>",
            None,
        )
        .unwrap();
        assert_eq!(
            curl(&cmds[0]),
            (gw("api"), "/notes", vec!["-d", "\u{feff}body"])
        );
    }

    #[test]
    fn skips_blank_lines_and_comments() {
        let cmds = parse_spec(
            "# a comment\n\n  \ncurl gateway://api/ping\n",
            "<spec>",
            None,
        )
        .unwrap();
        assert_eq!(cmds.len(), 1);
        assert_eq!(curl(&cmds[0]), (gw("api"), "/ping", vec![]));
    }

    #[test]
    fn empty_spec_is_allowed() {
        assert!(parse_spec("", "<spec>", None).unwrap().is_empty());
    }

    #[test]
    fn quotes_protect_semicolons_and_spaces() {
        // A JSON body with both a space and a semicolon must stay one token,
        // and must not split the line into a second command.
        let cmds = parse_spec(
            r#"curl gateway://api/users -X POST -d '{"name": "a;b"}'; curl service://users/ping"#,
            "<spec>",
            None,
        )
        .unwrap();
        assert_eq!(cmds.len(), 2);
        assert_eq!(
            curl(&cmds[0]),
            (
                gw("api"),
                "/users",
                vec!["-X", "POST", "-d", r#"{"name": "a;b"}"#]
            )
        );
        assert_eq!(curl(&cmds[1]), (svc("users"), "/ping", vec![]));
    }

    #[test]
    fn double_quotes_unescape_quote_and_backslash_only() {
        // \" and \\ unescape inside double quotes; other backslashes are kept.
        let cmds = parse_spec(
            r#"curl gateway://api/x -d "a \"b\" \\ c\d""#,
            "<spec>",
            None,
        )
        .unwrap();
        assert_eq!(
            curl(&cmds[0]),
            (gw("api"), "/x", vec!["-d", r#"a "b" \ c\d"#])
        );
    }

    #[test]
    fn backslash_escapes_outside_quotes() {
        let cmds = parse_spec(r"curl gateway://api/x a\ b \;", "<spec>", None).unwrap();
        assert_eq!(curl(&cmds[0]), (gw("api"), "/x", vec!["a b", ";"]));
    }

    #[test]
    fn rejects_unterminated_quotes() {
        let err = parse_spec("curl gateway://api/x 'oops", "<stdin>", None).unwrap_err();
        assert_eq!(err, "<stdin>:1: unterminated quote");
    }

    #[test]
    fn rejects_invalid_targets_and_unknown_commands() {
        let err = parse_spec("curl /ping", "<spec>", None).unwrap_err();
        assert!(err.contains("has no target"), "{err}");
        let err = parse_spec("curl ping", "<spec>", None).unwrap_err();
        assert!(err.contains("invalid curl target"), "{err}");
        let err = parse_spec("curl http://example.com/ping", "<spec>", None).unwrap_err();
        assert!(err.contains("invalid curl target"), "{err}");
        let err = parse_spec("curl gateway:///ping", "<spec>", None).unwrap_err();
        assert!(err.contains("must name a gateway"), "{err}");
        let err = parse_spec("curl service://", "<spec>", None).unwrap_err();
        assert!(err.contains("must name a service"), "{err}");
        let err = parse_spec("curl", "<spec>", None).unwrap_err();
        assert!(err.contains("requires a target argument"), "{err}");
        let err = parse_spec("wget gateway://api/ping", "<spec>", None).unwrap_err();
        assert!(err.contains("unsupported command \"wget\""), "{err}");
        let err = parse_spec("curl gateway://api/a --next -w x", "<spec>", None).unwrap_err();
        assert!(err.contains("--next is not supported"), "{err}");
    }

    #[test]
    fn invalid_spec_exits_two_before_connecting() {
        assert_eq!(run(Some("not a command".into()), 1, None, None).unwrap(), 2);
    }

    #[test]
    fn rejects_invalid_default_target_flags() {
        assert!(resolve_default_target(Some("api".into()), Some("users".into())).is_err());
        assert!(resolve_default_target(Some("".into()), None).is_err());
        assert!(resolve_default_target(None, Some("a/b".into())).is_err());
    }

    #[test]
    fn errors_name_the_source_and_line() {
        let err = parse_spec(
            "curl gateway://api/ok\nwget gateway://api/nope",
            "<stdin>",
            None,
        )
        .unwrap_err();
        assert!(err.starts_with("<stdin>:2: "), "{err}");
    }
}
