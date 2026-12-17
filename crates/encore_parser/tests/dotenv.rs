//! The variables the app's `.env` files set (ADR 0012): the app root's for the
//! whole app, a service's for it, `.env.local` over `.env`, `$NAME` resolved
//! within a directory's two files; in the metadata with where each is set; and
//! read, watched and restarted on as a process's environment needs.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use encore_parser::ir::{DotEnvVar, ErrorCode, Severity};
use encore_parser::session::ParseSession;
use encore_parser::{FileInput, ParsedApp, parse_app_with_usage};

fn app(files: Vec<FileInput>) -> ParsedApp {
    let mut all = vec![
        FileInput::app_manifest("/app/encore.app.json", r#"{ "id": "app" }"#),
        FileInput::encore_service(
            "/app/billing/encore.service.json",
            r#"{"name":"billing","lang":"typescript"}"#,
        ),
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"typescript"}"#,
        ),
    ];
    all.extend(files);
    parse_app_with_usage(all)
}

fn var(service: Option<&str>, name: &str, value: &str) -> DotEnvVar {
    DotEnvVar {
        service: service.map(str::to_string),
        name: name.to_string(),
        value: encore_parser::ir::DotEnvValue(value.into()),
    }
}

#[test]
fn the_app_roots_files_are_the_apps_and_a_services_its_own() {
    let parsed = app(vec![
        FileInput::dotenv("/app/.env", "LOG_LEVEL=info\nREGION=eu\n"),
        FileInput::dotenv("/app/.env.local", "LOG_LEVEL=debug\n"),
        FileInput::dotenv(
            "/app/billing/.env",
            "STRIPE_URL=https://api.stripe.com\nWEBHOOK=$STRIPE_URL/hooks\n",
        ),
        FileInput::dotenv(
            "/app/billing/.env.local",
            "STRIPE_URL=http://localhost:12111\n",
        ),
    ]);
    assert_eq!(parsed.diagnostics, Vec::new());
    assert_eq!(
        parsed.metadata.dotenv,
        [
            var(None, "LOG_LEVEL", "debug"),
            var(None, "REGION", "eu"),
            // `.env.local` wins; `$NAME` resolved as `.env` itself saw it.
            var(Some("billing"), "STRIPE_URL", "http://localhost:12111"),
            var(Some("billing"), "WEBHOOK", "https://api.stripe.com/hooks"),
        ]
    );

    // Each is where its value was set.
    let lines: Vec<(String, u32)> = parsed
        .definitions
        .dotenv
        .iter()
        .map(|l| (l.path.clone(), l.line_start))
        .collect();
    assert_eq!(
        lines,
        [
            ("/app/.env.local".to_string(), 1),
            ("/app/.env".to_string(), 2),
            ("/app/billing/.env.local".to_string(), 1),
            ("/app/billing/.env".to_string(), 2),
        ]
    );
}

#[test]
fn the_first_dotenv_input_at_an_equivalent_path_wins() {
    let mut db = encore_parser::Database::new();
    let ws = encore_parser::build_workspace(
        &mut db,
        vec![
            FileInput::app_manifest("/app/encore.app.json", "{}"),
            FileInput::typescript("/app/.env", "WRONG_ROLE=1"),
            FileInput::dotenv("/app/./.env", "A=first"),
            FileInput::dotenv("/app/.env", "A=second"),
        ],
    );
    assert_eq!(
        encore_parser::dotenv::dotenv_vars(&db, ws),
        &[var(None, "A", "first")]
    );
}

#[test]
fn the_metadata_has_each_scopes_variables_where_they_were_set() {
    let parsed = app(vec![
        FileInput::dotenv("/app/.env", "LOG_LEVEL=info\n"),
        FileInput::dotenv(
            "/app/billing/.env",
            "# Stripe\nSTRIPE_URL=https://api.stripe.com\n",
        ),
    ]);
    let resources = parsed.to_proto().data.resources.unwrap();
    let names = |vars: &[encore_parser::metapb::DotEnvVar]| -> Vec<(String, String)> {
        vars.iter()
            .map(|v| (v.name.clone(), v.value.clone()))
            .collect()
    };
    assert_eq!(
        names(&resources.dotenv),
        [("LOG_LEVEL".into(), "info".into())]
    );
    let billing = resources.services["billing"].def.as_ref().unwrap();
    assert_eq!(
        names(&billing.dotenv),
        [("STRIPE_URL".into(), "https://api.stripe.com".into())]
    );
    assert!(billing.dotenv[0].defined_at.is_some());
    let users = resources.services["users"].def.as_ref().unwrap();
    assert!(users.dotenv.is_empty());
}

#[test]
fn files_anywhere_else_set_nothing() {
    let parsed = app(vec![
        FileInput::dotenv("/app/billing/sub/.env", "NESTED=1\n"),
        FileInput::dotenv("/app/web/.env", "VITE_URL=http://localhost\n"),
    ]);
    assert_eq!(parsed.diagnostics, Vec::new());
    assert_eq!(parsed.metadata.dotenv, Vec::new());
}

#[test]
fn a_service_rooted_at_the_app_root_shares_the_apps_files() {
    let parsed = parse_app_with_usage(vec![
        FileInput::app_manifest("/app/encore.app.json", r#"{ "id": "app" }"#),
        FileInput::encore_service(
            "/app/encore.service.json",
            r#"{"name":"api","lang":"typescript"}"#,
        ),
        FileInput::dotenv("/app/.env", "LOG_LEVEL=info\n"),
    ]);
    assert_eq!(parsed.metadata.dotenv, [var(None, "LOG_LEVEL", "info")]);
}

#[test]
fn a_file_that_does_not_parse_sets_nothing_and_is_an_error() {
    let text = "GOOD=1\nBAD=\"unterminated\n";
    let parsed = app(vec![
        FileInput::dotenv("/app/.env", text),
        FileInput::dotenv("/app/.env.local", "LOCAL=2\n"),
    ]);
    let errors: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidDotEnv)
        .collect();
    assert_eq!(errors.len(), 1, "{:#?}", parsed.diagnostics);
    assert_eq!(errors[0].severity, Severity::Error);
    assert!(
        errors[0].message.starts_with("/app/.env:"),
        "{}",
        errors[0].message
    );
    let range = errors[0].range.unwrap();
    assert_eq!(
        &text[range.lo as usize..range.hi as usize],
        "BAD=\"unterminated"
    );
    // The other file still counts.
    assert_eq!(parsed.metadata.dotenv, [var(None, "LOCAL", "2")]);
}

#[test]
fn a_name_nothing_sets_is_empty_and_a_warning() {
    let parsed = app(vec![FileInput::dotenv(
        "/app/.env",
        "DATA=$HOME/data\nQUOTED='$HOME'\n",
    )]);
    let warnings: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::UndefinedDotEnvName)
        .collect();
    assert_eq!(warnings.len(), 1, "{:#?}", parsed.diagnostics);
    assert_eq!(warnings[0].severity, Severity::Warning);
    assert!(warnings[0].message.contains("$HOME"));
    assert_eq!(
        parsed.metadata.dotenv,
        [var(None, "DATA", "/data"), var(None, "QUOTED", "$HOME")]
    );
}

#[test]
fn a_name_encore_sets_itself_is_left_out_of_the_metadata_with_a_warning() {
    let parsed = app(vec![
        FileInput::dotenv(
            "/app/.env",
            "PORT=3000\nENCORE_LOG=trace\nENCORE_LISTEN_ADDR=0.0.0.0:3000\nAPP=1\n",
        ),
        FileInput::dotenv("/app/billing/.env", "PORT=4000\nBILLING=$PORT\n"),
    ]);
    let warned: Vec<&str> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::ReservedDotEnvName)
        .inspect(|d| assert_eq!(d.severity, Severity::Warning))
        .filter_map(|d| d.message.split_whitespace().next())
        .collect();
    // Where a program run without Encore listens is expected: no warning.
    assert_eq!(warned, ["ENCORE_LOG"], "{:#?}", parsed.diagnostics);
    // A later line still resolves the name; the services are given neither.
    assert_eq!(
        parsed.metadata.dotenv,
        [
            var(None, "APP", "1"),
            var(Some("billing"), "BILLING", "4000")
        ]
    );
    // Each left is where it was set, in the same order.
    let lines: Vec<(String, u32)> = parsed
        .definitions
        .dotenv
        .iter()
        .map(|l| (l.path.clone(), l.line_start))
        .collect();
    assert_eq!(
        lines,
        [
            ("/app/.env".to_string(), 4),
            ("/app/billing/.env".to_string(), 2)
        ]
    );
}

#[test]
fn a_command_encore_exec_runs_still_reads_a_name_encore_sets_itself() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_app(root);
    fs::write(root.join(".env"), "PORT=3000\nAPP=1\n").unwrap();
    assert_eq!(
        encore_parser::dotenv::read(root).vars,
        [var(None, "APP", "1"), var(None, "PORT", "3000")]
    );
}

#[test]
fn a_nul_byte_in_a_value_is_an_error() {
    let parsed = app(vec![FileInput::dotenv("/app/.env", "A=x\0y\n")]);
    let errors: Vec<_> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidDotEnv)
        .collect();
    assert_eq!(errors.len(), 1, "{:#?}", parsed.diagnostics);
    assert!(errors[0].message.contains("NUL"), "{}", errors[0].message);
    assert_eq!(parsed.metadata.dotenv, []);
}

// What a session reads from disk, watches, and restarts on.

fn write_app(root: &Path) {
    fs::write(root.join("encore.app.json"), r#"{ "id": "app" }"#).unwrap();
    for service in ["users", "billing"] {
        let dir = root.join(service);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("encore.service.json"),
            format!(
                r#"{{ "name": "{service}", "lang": "typescript",
                    "dev": {{ "cmd": ["true"] }} }}"#
            ),
        )
        .unwrap();
        fs::write(dir.join("api.ts"), "export const x = 1;\n").unwrap();
    }
}

fn fingerprints(session: &ParseSession) -> HashMap<String, u64> {
    session
        .output()
        .fingerprints
        .entries
        .iter()
        .map(|f| (f.service.clone(), f.hash))
        .collect()
}

#[test]
fn a_gitignored_env_local_is_read_and_watched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_app(root);
    fs::write(root.join(".gitignore"), ".env.local\n").unwrap();
    fs::write(root.join(".env.local"), "API_KEY=local\n").unwrap();
    fs::write(root.join("users").join(".env.local"), "USERS_ONLY=1\n").unwrap();

    let session = ParseSession::seed(root.to_path_buf());
    let out = session.output();
    assert_eq!(out.diagnostics, Vec::new());
    assert_eq!(
        out.metadata.dotenv,
        [
            var(None, "API_KEY", "local"),
            var(Some("users"), "USERS_ONLY", "1")
        ]
    );
    assert!(
        out.watch_set
            .files
            .iter()
            .any(|p| Path::new(p).ends_with(".env.local"))
    );
    let filter = session.watch_filter();
    assert!(filter.should_reload(&root.join(".env.local")));
    assert!(filter.should_reload(&root.join("billing").join(".env.local")));
}

/// A `.env` is read as every file the parser reads is: a regular file in the
/// app's tree. One that is a symlink sets nothing, so a link to a file outside
/// the app (a developer's credentials) never ends up in the metadata.
#[cfg(unix)]
#[test]
fn a_symlinked_env_file_sets_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("app");
    fs::create_dir_all(&root).unwrap();
    write_app(&root);
    let outside = dir.path().join("credentials");
    fs::write(&outside, "SECRET=outside\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".env")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("users").join(".env.local")).unwrap();
    fs::write(root.join("billing").join(".env"), "BILLING=1\n").unwrap();

    let session = ParseSession::seed(root.clone());
    assert_eq!(
        session.output().metadata.dotenv,
        [var(Some("billing"), "BILLING", "1")]
    );
    let discovered = encore_parser::discover::discover_files(std::slice::from_ref(&root));
    let dotenv: Vec<&str> = discovered
        .files
        .iter()
        .filter(|f| f.path.ends_with(".env") || f.path.ends_with(".env.local"))
        .map(|f| f.text.as_str())
        .collect();
    assert_eq!(dotenv, ["BILLING=1\n"]);
    // Nor for a command that reads them from disk.
    assert_eq!(
        encore_parser::dotenv::read(&root).vars,
        [var(Some("billing"), "BILLING", "1")]
    );
}

#[test]
fn an_edit_restarts_whom_the_file_sets_variables_for() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_app(root);
    fs::write(root.join(".env"), "LOG_LEVEL=info\n").unwrap();
    fs::write(root.join("users").join(".env"), "USERS=1\n").unwrap();
    fs::create_dir_all(root.join("users").join("sub")).unwrap();
    fs::write(root.join("users").join("sub").join(".env"), "NOTHING=1\n").unwrap();

    let mut session = ParseSession::seed(root.to_path_buf());
    let start = fingerprints(&session);

    // A service's own file restarts it alone.
    let users_env = root.join("users").join(".env");
    fs::write(&users_env, "USERS=2\n").unwrap();
    session.apply_changes(std::slice::from_ref(&users_env));
    let after_users = fingerprints(&session);
    assert_ne!(after_users["users"], start["users"]);
    assert_eq!(after_users["billing"], start["billing"]);
    assert_eq!(
        session.output().metadata.dotenv,
        [
            var(None, "LOG_LEVEL", "info"),
            var(Some("users"), "USERS", "2")
        ]
    );

    // The app root's restarts every service.
    let app_env = root.join(".env");
    fs::write(&app_env, "LOG_LEVEL=debug\n").unwrap();
    session.apply_changes(std::slice::from_ref(&app_env));
    let after_app = fingerprints(&session);
    assert_ne!(after_app["users"], after_users["users"]);
    assert_ne!(after_app["billing"], after_users["billing"]);

    // One that sets nothing restarts nothing.
    let nested = root.join("users").join("sub").join(".env");
    fs::write(&nested, "NOTHING=2\n").unwrap();
    session.apply_changes(std::slice::from_ref(&nested));
    assert_eq!(fingerprints(&session), after_app);

    // A file created later is picked up, gitignored or not.
    fs::write(root.join(".gitignore"), ".env.local\n").unwrap();
    session.apply_changes(&[root.join(".gitignore")]);
    let billing_local = root.join("billing").join(".env.local");
    fs::write(&billing_local, "BILLING=1\n").unwrap();
    session.apply_changes(std::slice::from_ref(&billing_local));
    assert!(
        session
            .output()
            .metadata
            .dotenv
            .contains(&var(Some("billing"), "BILLING", "1"))
    );

    fs::remove_file(&billing_local).unwrap();
    session.apply_changes(&[billing_local]);
    assert_eq!(fingerprints(&session), after_app);
}

// What a process of the app starts with.

#[test]
fn a_service_starts_with_the_apps_variables_and_its_own_over_them() {
    let vars = [
        var(None, "LOG_LEVEL", "info"),
        var(None, "REGION", "eu"),
        var(Some("billing"), "LOG_LEVEL", "debug"),
        var(Some("users"), "USERS", "1"),
    ];
    let env = |service| -> Vec<(String, String)> {
        encore_parser::dotenv::environment(&vars, service)
            .into_iter()
            .map(|(name, value)| (name, value.as_text().unwrap().to_string()))
            .collect()
    };
    let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    assert_eq!(
        env(Some("billing")),
        pairs(&[("LOG_LEVEL", "debug"), ("REGION", "eu")])
    );
    // Not the other services'.
    assert_eq!(env(None), pairs(&[("LOG_LEVEL", "info"), ("REGION", "eu")]));
}

#[test]
fn read_from_disk_the_files_set_what_a_parse_says() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_app(root);
    fs::write(root.join(".gitignore"), ".env.local\nignored/\n").unwrap();
    fs::write(root.join(".env"), "LOG_LEVEL=info\nURL=http://$HOST\n").unwrap();
    fs::write(root.join(".env.local"), "HOST=localhost\n").unwrap();
    fs::write(root.join("billing").join(".env"), "BILLING=1\n").unwrap();
    // A service the ignore rules leave out is no service of the app's.
    let ignored = root.join("ignored");
    fs::create_dir_all(&ignored).unwrap();
    fs::write(
        ignored.join("encore.service.json"),
        r#"{ "name": "ignored", "lang": "typescript" }"#,
    )
    .unwrap();
    fs::write(ignored.join(".env"), "IGNORED=1\n").unwrap();

    let read = encore_parser::dotenv::read(root);
    assert_eq!(read.errors, Vec::<String>::new());
    assert_eq!(
        read.vars,
        ParseSession::seed(root.to_path_buf())
            .output()
            .metadata
            .dotenv
    );
    assert_eq!(
        read.vars,
        [
            var(None, "HOST", "localhost"),
            var(None, "LOG_LEVEL", "info"),
            // `.env` sees nothing of `.env.local`.
            var(None, "URL", "http://"),
            var(Some("billing"), "BILLING", "1"),
        ]
    );
    assert_eq!(
        read.service_at(&root.join("billing").join("src")),
        Some("billing")
    );
    assert_eq!(read.service_at(root), None);
}

#[test]
fn read_from_disk_a_file_that_does_not_parse_is_an_error_with_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_app(root);
    fs::write(root.join("users").join(".env"), "A=1\n\nB=\"open\n").unwrap();

    let read = encore_parser::dotenv::read(root);
    let path = root.join("users").join(".env");
    assert_eq!(read.errors.len(), 1, "{:?}", read.errors);
    assert!(
        read.errors[0].starts_with(&format!("{}:3: ", path.display())),
        "{}",
        read.errors[0]
    );
    assert_eq!(read.vars, Vec::new());
}

/// The app, with `billing`'s own secret `Key` and the shared `Shared`
/// declared, and `files`.
fn app_with_secrets(files: Vec<FileInput>) -> ParsedApp {
    let mut all = vec![
        FileInput::typescript(
            "/app/billing/keys.ts",
            "import { secret } from \"@encore.dev/sdk/config\";\n\
             export const key = secret(\"Key\");\n",
        ),
        FileInput::typescript(
            "/app/users/keys.ts",
            "import { secret } from \"@encore.dev/sdk/config\";\n\
             export const shared = secret(\"Shared\", { scope: \"shared\" });\n",
        ),
    ];
    all.extend(files);
    app(all)
}

/// The secrets each service's usage says it reads, by service.
fn secrets_read(parsed: &ParsedApp) -> Vec<(String, Vec<String>)> {
    let resources = parsed.to_proto().data.resources.unwrap();
    let mut out: Vec<(String, Vec<String>)> = resources
        .services
        .iter()
        .map(|(name, svc)| {
            let usage = svc.def.as_ref().and_then(|d| d.resource_usage.as_ref());
            let mut secrets: Vec<String> = usage
                .map(|u| u.secrets.iter().map(|s| s.secret.clone()).collect())
                .unwrap_or_default();
            secrets.sort();
            (name.clone(), secrets)
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_value_reading_a_secret_is_a_template_and_reads_it() {
    use encore_parser::metapb::dot_env_var::template::part::Part;
    let parsed = app_with_secrets(vec![
        FileInput::dotenv("/app/.env", "DB_URL=postgres://app:${secret:Shared}@db\n"),
        FileInput::dotenv("/app/billing/.env", "KEY=${secret:Key}\n"),
    ]);
    assert_eq!(parsed.diagnostics, Vec::new());

    let resources = parsed.to_proto().data.resources.unwrap();
    let url = &resources.dotenv[0];
    assert_eq!(url.value, "");
    let parts: Vec<Part> = url
        .template
        .as_ref()
        .unwrap()
        .parts
        .iter()
        .filter_map(|p| p.part.clone())
        .collect();
    assert_eq!(
        parts,
        [
            Part::Text("postgres://app:".into()),
            Part::Secret("Shared".into()),
            Part::Text("@db".into()),
        ]
    );

    // Being given the value is reading the secret: billing's own of the
    // name, the shared one for each service given the app root's value.
    assert_eq!(
        secrets_read(&parsed),
        [
            (
                "billing".to_string(),
                vec!["Shared".to_string(), "billing.Key".to_string()]
            ),
            ("users".to_string(), vec!["Shared".to_string()]),
        ]
    );
}

#[test]
fn a_value_reading_a_secret_a_service_has_none_of_is_an_error() {
    // The app root's value reaches users, which has no secret `Key`; billing
    // has its own. A service setting the variable itself is given its own.
    let parsed = app_with_secrets(vec![
        FileInput::dotenv("/app/.env", "KEY=${secret:Key}\nOTHER=${secret:Nope}\n"),
        FileInput::dotenv("/app/billing/.env", "OTHER=billing\n"),
    ]);
    let errors: Vec<&str> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::UnknownDotEnvSecret)
        .inspect(|d| assert_eq!(d.severity, Severity::Error))
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(
        errors,
        [
            "KEY references undeclared secret \"Key\" for service \"users\"; declare it as a \
             service-scoped or shared secret",
            "OTHER references undeclared secret \"Nope\" for service \"users\"; declare it as a \
             service-scoped or shared secret",
        ],
        "{:#?}",
        parsed.diagnostics
    );
}

#[test]
fn a_secret_where_nothing_is_substituted_is_text() {
    let parsed = app_with_secrets(vec![FileInput::dotenv(
        "/app/.env",
        "A='${secret:Nope}'\nB=\\${secret:Nope}\n",
    )]);
    assert_eq!(parsed.diagnostics, Vec::new());
    assert_eq!(
        parsed.metadata.dotenv,
        [
            var(None, "A", "${secret:Nope}"),
            var(None, "B", "${secret:Nope}")
        ]
    );
}

#[test]
fn literal_overrides_hide_templates_but_leave_other_reads_in_order() {
    use encore_parser::{Database, build_workspace, dotenv::secret_reads};

    let mut db = Database::new();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::app_manifest("/app/encore.app.json", r#"{"id":"app"}"#),
            FileInput::encore_service(
                "/app/users/encore.service.json",
                r#"{"name":"users","lang":"typescript"}"#,
            ),
            FileInput::dotenv(
                "/app/.env",
                "A=${secret:A}\nB=${secret:B}/${secret:B}\nC=$A\nPORT=${secret:Ignored}\nZ=${secret:Z}\n",
            ),
            FileInput::dotenv(
                "/app/users/.env",
                "A=${secret:Old}\nLOCAL=${secret:Local}\nZ=literal\n",
            ),
            FileInput::dotenv("/app/users/.env.local", "A=literal\n"),
        ],
    );
    let reads: Vec<_> = secret_reads(&db, ws)["users"]
        .iter()
        .map(|r| {
            (
                r.variable.as_str(),
                r.secret.as_str(),
                r.location.line_start,
            )
        })
        .collect();
    assert_eq!(
        reads,
        [
            ("B", "B", 2),
            ("B", "B", 2),
            ("C", "A", 3),
            ("LOCAL", "Local", 2)
        ]
    );
}

#[test]
fn changing_a_secrets_scope_rechecks_unchanged_dotenv_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_app(root);
    fs::write(root.join(".env"), "TOKEN=${secret:Token}\n").unwrap();
    let path = root.join("billing/keys.ts");
    let declare = |options: &str| {
        fs::write(
            &path,
            format!(
                "import {{ secret }} from \"@encore.dev/sdk/config\";\n\
             export const token = secret(\"Token\"{options});\n"
            ),
        )
        .unwrap();
    };
    declare(r#", { scope: "shared" }"#);
    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(session.output().diagnostics, Vec::new());

    declare("");
    session.apply_changes(std::slice::from_ref(&path));
    let out = session.output();
    assert_eq!(out.diagnostics.len(), 1, "{:?}", out.diagnostics);
    assert_eq!(out.diagnostics[0].code, ErrorCode::UnknownDotEnvSecret);
    assert!(out.diagnostics[0].message.contains("for service \"users\""));

    declare(r#", { scope: "global" }"#);
    session.apply_changes(std::slice::from_ref(&path));
    assert_eq!(session.output().diagnostics, Vec::new());
}
