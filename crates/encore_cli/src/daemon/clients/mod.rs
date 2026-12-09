//! Generates every consumer's clients and materializes them onto disk.
//!
//! The parser computes what each consumer's clients are generated from, as
//! salsa values (`SessionOutput::service_clients` for service-to-service
//! clients, `SessionOutput::gateway_clients` for frontends' Gateway Clients,
//! `SessionOutput::suite_clients` for system test suites'); the daemon
//! generates them (parser ADR 0019): [`generate`] turns a clean parse's
//! surfaces into files ([`generate::generate`], with the protoc plugins of
//! [`plugins`] for gRPC messages), and [`sync`] writes them. It does so
//! where the parse is taken to be used: after a clean parse
//! (`daemon/parser/parse.rs`), before a build (`daemon/build`) and before
//! tests (`daemon/test`), and for `encore gen clients`. What cannot be
//! generated is added to the parse's diagnostics, as the parser's own
//! problems are, so the parse is not clean and nothing is written.
//!
//! This module owns the clients' on-disk form: a daemon-owned `encore_gen`
//! directory per consumer (`src/encore_gen` for Rust, whose clients must be
//! modules of the consumer crate), synced to exactly what was generated.
//! Layout per consumer language:
//!
//! - Go:         `encore_gen/clients/<package>/<package>.go`, a package per
//!   `api` entry of the service, named after the service and the entry
//! - TypeScript: `encore_gen/clients/<service>/<entry>.ts`, a module per `api`
//!   entry of the service, named after the entry, re-exported as a namespace
//!   by the service's `<service>/index.ts`, which `clients/index.ts`
//!   re-exports in turn
//! - Python:     `encore_gen/clients/<service>/<entry>.py`, a module per `api`
//!   entry of the service, named after the entry, in the service's generated
//!   package (`<service>/__init__.py`), with an `__init__.py` at both levels
//!   above
//! - Rust:       `src/encore_gen/clients/<service>/<entry>.rs`, a module per
//!   `api` entry of the service, named after the entry, in the service's
//!   generated module (`<service>/mod.rs`), with a `mod.rs` at both levels
//!   above; the top one keeps the crate's lints and `cargo fmt` out of it
//!
//! Gateway Clients land in `encore_gen/gateway/<gateway>.ts` under the
//! consuming frontend's root — a file frontend's own `encore_gen`, or the
//! hosting service's, where the same directory may also hold that service's
//! `clients/` (the mirror computes one desired tree per root).
//!
//! A system test suite is a consumer too: its `encore_gen` holds a client
//! per service it has one for, and a TypeScript suite's the Gateway Clients
//! of its gateways.
//!
//! Besides its own files, a client can have files it shares with the
//! consumer's other clients (`encore_clientgen::GeneratedClient::shared`:
//! what is generated per `.proto` file, which several services' specs can
//! import). They land at their own paths under `encore_gen`, e.g.
//! `encore_gen/protos/shop/common/v1/money_pb.ts`, once however many of the
//! consumer's clients give them: protobuf-go panics on a second registration
//! of a file, and a message is one type across a consumer's clients. Two
//! clients giving one path different contents, or a shared file at the path
//! of a client's own, is a problem of the consumer's (an `ENC0021` of
//! [`generate`], naming both targets and the path), so nothing is written
//! and the last good files stay; a shared file that no client gives any more
//! is removed, as any file is.
//!
//! Every owned dir carries a self-ignoring `.gitignore`, which doubles as
//! the ownership marker: a directory without it was not written by us and is
//! never deleted or overwritten (a warning points at the collision instead).
//!
//! Sync is a mirror with two softenings. Files are written atomically
//! (temp + rename) and only when their bytes differ — a spurious mtime bump
//! retriggers the user's own watchers (tsc, cargo-watch) for nothing. And
//! callers only sync what a *clean* parse generated (no error diagnostics,
//! the generation's own included), so a broken spec keeps the last good
//! clients on disk rather than deleting them mid-edit; a dependency that is
//! gone from a clean parse is removed.

pub mod generate;
pub mod plugins;
mod tree;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context as _;
use encore_lib::svcset;
use encore_parser::SessionOutput;
use encore_parser::ir::{ServiceLang, Severity};

pub use generate::Generated;
use generate::{Client, GatewayFiles};
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use super::parser::Snapshot;
use super::pb::{CommandExit, CommandMessage, CommandOutput, command_message};
use super::workspace::Registry;

/// The first line of every file this module synthesizes (the generated client
/// sources carry their own encore_clientgen header).
const HEADER: &str = "Code generated by Encore. DO NOT EDIT.";

/// The marker `.gitignore` at the root of an owned `encore_gen` dir: keeps
/// the generated tree out of VCS and identifies the dir as ours.
const OWNED_GITIGNORE: &str = "# Code generated by Encore. DO NOT EDIT.\n*\n";

/// What one sync did. `warnings` are non-fatal problems (an unwritable file,
/// an unowned directory in the way); the run keeps going and the next clean
/// parse retries.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub written: usize,
    pub removed: usize,
    pub warnings: Vec<String>,
}

/// Generates the clients of `snapshot`'s consumers when its parse is clean
/// (no error diagnostics), as [`generate::generate`] does with the plugin
/// components. What cannot be generated is added to the snapshot's
/// diagnostics, with the files they point into, as the parser's own
/// problems are: the parse is then not clean, and `None` is returned, so
/// that nothing is written and the last good clients stay. Blocking: a
/// generator may wait for a component to install, and run it.
pub fn generate(snapshot: &mut super::parser::Snapshot) -> Option<Generated> {
    generate_with(snapshot, &generate::Components)
}

/// [`generate`] with the plugins `plugins` gives.
pub fn generate_with(
    snapshot: &mut super::parser::Snapshot,
    plugins: &dyn generate::PluginsFor,
) -> Option<Generated> {
    if snapshot
        .output
        .diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        return None;
    }
    let (generated, problems) = generate::generate(&snapshot.output, plugins);
    if problems.diagnostics.is_empty() {
        return Some(generated);
    }
    // The renderer finds a diagnostic's file by its id: the snapshot has the
    // session's every file when the parse has diagnostics of its own, and
    // otherwise none, which those of the configs fill in.
    for (id, file) in problems.files {
        let id = id as usize;
        if snapshot.files.len() <= id {
            snapshot.files.resize(
                id + 1,
                encore_parser::FileInput::new(
                    String::new(),
                    String::new(),
                    encore_parser::FileRole::EncoreService,
                ),
            );
        }
        if snapshot.files[id].path.is_empty() {
            snapshot.files[id] = file;
        }
    }
    snapshot.output.diagnostics.extend(problems.diagnostics);
    None
}

/// Syncs every consumer's generated clients under its root: each service's,
/// file frontend's and system test suite's. `generated` is what
/// [`generate`] made of `out`, a clean parse.
pub fn sync(out: &SessionOutput, generated: &Generated) -> SyncReport {
    sync_selected(out, generated, None)
}

/// Like [`sync`], restricted to the named consumer services and suites when
/// `only` is set; the others' (and all file frontends') directories are left
/// untouched — not even cleaned. Backs `encore gen clients --services`.
pub fn sync_selected(
    out: &SessionOutput,
    generated: &Generated,
    only: Option<&BTreeSet<String>>,
) -> SyncReport {
    let mut report = SyncReport::default();
    let clients = &generated.services;
    // Gateway clients by consuming frontend's name (a hosting service's name
    // when service-hosted).
    let gateways = &generated.frontends;

    for svc in &out.metadata.services {
        if only.is_some_and(|set| !set.contains(&svc.name)) {
            continue;
        }
        let root = Path::new(&svc.root_dir);
        let base = base_dir(root, svc.lang);
        // A service that changed language leaves its clients at the other
        // location; clean that up like any other stale owned dir.
        let stale_base = base_dir(root, other_placement(svc.lang));
        if stale_base != base {
            remove_owned(root, &stale_base, &mut report);
        }

        let sc = clients
            .get(svc.name.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let gw = gateways
            .get(svc.name.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        if sc.is_empty() && gw.is_empty() {
            // No dependencies and no consumed gateways (or nothing generated
            // on this clean parse): the service owns no generated code.
            remove_owned(root, &base, &mut report);
        } else {
            sync_consumer(root, &base, svc.lang, sc, gw, &mut report);
        }
    }

    // File-declared frontends: gateway clients only. The `--services`
    // selection names services, so a restricted sync leaves frontends alone.
    if only.is_none() {
        for fe in &out.metadata.frontends {
            let root = Path::new(&fe.root_dir);
            let base = base_dir(root, fe.lang);
            let gw = gateways
                .get(fe.name.as_str())
                .map(Vec::as_slice)
                .unwrap_or_default();
            if gw.is_empty() {
                remove_owned(root, &base, &mut report);
            } else {
                sync_consumer(root, &base, fe.lang, &[], gw, &mut report);
            }
        }
    }

    // System test suites: clients of the services, and of the gateways for
    // a TypeScript one. A suite has no clients but these, so one the parse
    // gives nothing owns no generated code.
    for suite in &out.suite_clients {
        if only.is_some_and(|set| !set.contains(&suite.suite)) {
            continue;
        }
        let root = Path::new(&suite.root_dir);
        let base = base_dir(root, suite.lang);
        let stale_base = base_dir(root, other_placement(suite.lang));
        if stale_base != base {
            remove_owned(root, &stale_base, &mut report);
        }
        let empty = generate::SuiteGenerated::default();
        let made = generated.suites.get(&suite.suite).unwrap_or(&empty);
        if made.clients.is_empty() && made.gateways.is_empty() {
            remove_owned(root, &base, &mut report);
        } else {
            sync_consumer(
                root,
                &base,
                suite.lang,
                &made.clients,
                &made.gateways,
                &mut report,
            );
        }
    }
    report
}

/// The consumer's generated-code root: inside `src/` for Rust (the clients
/// are modules of the consumer crate), at the service root otherwise.
fn base_dir(root: &Path, lang: ServiceLang) -> PathBuf {
    match lang {
        ServiceLang::Rust => root.join("src").join("encore_gen"),
        _ => root.join("encore_gen"),
    }
}

/// A language with the opposite placement, for stale-dir cleanup.
fn other_placement(lang: ServiceLang) -> ServiceLang {
    match lang {
        ServiceLang::Rust => ServiceLang::Go,
        _ => ServiceLang::Rust,
    }
}

/// Removes an owned directory when its generated code is no longer needed.
fn remove_owned(root: &Path, base: &Path, report: &mut SyncReport) {
    match tree::remove(root, base) {
        Ok(true) => report.removed += 1,
        Ok(false) => {}
        Err(e) => report
            .warnings
            .push(format!("failed to remove {}: {e}", base.display())),
    }
}

/// Mirrors one consumer's generated code into `base`: its
/// service-to-service clients (when it's a service with dependencies) and
/// its Gateway Clients (when it's, or hosts, a frontend with `gateways`).
fn sync_consumer(
    root: &Path,
    base: &Path,
    lang: ServiceLang,
    clients: &[Arc<Client>],
    gateways: &[GatewayFiles],
    report: &mut SyncReport,
) {
    // The desired tree, paths relative to `base`.
    let mut desired: BTreeMap<PathBuf, String> = BTreeMap::new();
    desired.insert(PathBuf::from(".gitignore"), OWNED_GITIGNORE.to_string());
    let clients_dir = PathBuf::from("clients");
    for client in clients {
        for file in &client.files {
            desired.insert(client_path(lang, &file.path), file.contents.clone());
        }
    }
    let gateway_dir = PathBuf::from("gateway");
    for gateway in gateways {
        for file in gateway.files.iter() {
            desired.insert(gateway_dir.join(&file.path), file.contents.clone());
        }
    }
    // Language scaffolding for the clients/ tree only when there is one —
    // a pure frontend consumer gets just its gateway files.
    if !clients.is_empty() {
        match lang {
            ServiceLang::Python => {
                desired.insert(PathBuf::from("__init__.py"), format!("# {HEADER}\n"));
                // A package per service called, named as its files' first
                // directory, which the clients package imports when first used.
                let packages: Vec<&str> = clients
                    .iter()
                    .flat_map(|c| c.files.iter())
                    .filter_map(|f| f.path.split_once('/').map(|(package, _)| package))
                    .collect();
                desired.insert(
                    clients_dir.join("__init__.py"),
                    format!(
                        "# {HEADER}\n{}",
                        encore_clientgen::python_clients_init(&packages)
                    ),
                );
            }
            ServiceLang::Rust => {
                desired.insert(
                    PathBuf::from("mod.rs"),
                    format!("// {HEADER}\n{}", encore_clientgen::rust_gen_mod()),
                );
                // A module per service called, named as its files' first
                // directory.
                let modules: Vec<&str> = clients
                    .iter()
                    .flat_map(|c| c.files.iter())
                    .filter_map(|f| f.path.split_once('/').map(|(module, _)| module))
                    .collect();
                desired.insert(
                    clients_dir.join("mod.rs"),
                    format!(
                        "// {HEADER}\n{}",
                        encore_clientgen::rust_clients_mod(&modules)
                    ),
                );
            }
            ServiceLang::TypeScript => {
                // A module per service called, named as its files' first
                // directory.
                let modules: Vec<&str> = clients
                    .iter()
                    .flat_map(|c| c.files.iter())
                    .filter_map(|f| f.path.split_once('/').map(|(module, _)| module))
                    .collect();
                desired.insert(
                    clients_dir.join("index.ts"),
                    format!(
                        "// {HEADER}\n{}",
                        encore_clientgen::typescript_clients_index(&modules)
                    ),
                );
            }
            ServiceLang::Go => {}
        }
    }

    // The files the clients share, once each. Generation made sure that the
    // clients giving one path give it alike, and that none is a client's own
    // file (`generate::Run::clients_of`); what else is here is kept.
    for file in clients.iter().flat_map(|c| c.shared.iter()) {
        match desired.entry(PathBuf::from(&file.path)) {
            Entry::Vacant(entry) => {
                entry.insert(file.contents.clone());
            }
            Entry::Occupied(entry) if *entry.get() == file.contents => {}
            Entry::Occupied(_) => report.warnings.push(format!(
                "{} conflicts with an Encore-managed file; skipping shared file",
                base.join(&file.path).display()
            )),
        }
    }

    if let Err(e) = tree::sync(root, base, &desired, report) {
        report
            .warnings
            .push(format!("failed to sync {}: {e}", base.display()));
    }
}

/// Where a file of a client's own (`path`, as clientgen names it) lands in a
/// `lang` consumer's `encore_gen`.
fn client_path(lang: ServiceLang, path: &str) -> PathBuf {
    let clients_dir = Path::new("clients");
    match lang {
        // One directory per package: every file in a Go dir must share one
        // package, and the file stem carries clientgen's Go-normalized
        // package name.
        ServiceLang::Go => clients_dir.join(stem(path)).join(path),
        _ => clients_dir.join(path),
    }
}

/// The file stem (name up to the first `.`), used as the Go package dir;
/// clientgen's file names carry the language-normalized package name.
fn stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.split('.').next().unwrap_or(name)
}

// --- The `encore gen clients` command --------------------------------------

/// What a generating command streams: `Builds.GenClients`, and
/// `Builds.GenOpenApi` ([`super::openapi`]).
pub type CommandStream = Pin<Box<dyn Stream<Item = Result<CommandMessage, Status>> + Send>>;

/// What regenerating clients streams (`Builds.GenClients`).
pub type GenClientsStream = CommandStream;

/// The output channel for a [`CommandStream`]; each message is one
/// [`CommandMessage`] relayed to the client. (A plain command stream — unlike
/// `build`, which streams the structured [`BuildMessage`](super::pb::BuildMessage).)
pub(crate) type Tx = mpsc::Sender<Result<CommandMessage, Status>>;

/// A stderr line, terminated with a newline.
pub(crate) async fn errline(tx: &Tx, line: impl Into<String>) {
    let text = format!("{}\n", line.into()).into_bytes();
    let _ = tx.send(Ok(out_msg(Vec::new(), text))).await;
}

pub(crate) fn out_msg(stdout: Vec<u8>, stderr: Vec<u8>) -> CommandMessage {
    CommandMessage {
        msg: Some(command_message::Msg::Output(CommandOutput {
            stdout,
            stderr,
        })),
    }
}

pub(crate) fn exit_msg(code: i32) -> CommandMessage {
    CommandMessage {
        msg: Some(command_message::Msg::Exit(CommandExit { code })),
    }
}

/// Runs `encore gen clients`: parse, evaluate the service selection, make
/// the selected consumers' SDK dependency this Encore's, as run/build/test
/// do (installing their packages in `env`), sync their clients, and stream a
/// summary. Unlike the best-effort syncs folded into run/build/test, the
/// user explicitly asked for generation here, so sync warnings fail the
/// command (exit 1).
pub fn start(
    workspaces: Arc<Registry>,
    app_root: PathBuf,
    service_set: svcset::Expr,
    color: bool,
    env: BTreeMap<String, String>,
) -> GenClientsStream {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let code = run(&workspaces, app_root, service_set, color, env, &tx).await;
        let _ = tx.send(Ok(exit_msg(code))).await;
    });
    Box::pin(ReceiverStream::new(rx))
}

async fn run(
    workspaces: &Arc<Registry>,
    app_root: PathBuf,
    service_set: svcset::Expr,
    color: bool,
    env: BTreeMap<String, String>,
    tx: &Tx,
) -> i32 {
    // The checkout's parse, its clients generated and rendered off the async
    // workers, as build does.
    let parsed = match workspaces.read(&app_root, Snapshot::of).await {
        Ok(mut snapshot) => {
            let app_root = app_root.clone();
            tokio::task::spawn_blocking(move || {
                anyhow::ensure!(
                    !snapshot.empty,
                    "no source files found in {}",
                    app_root.display()
                );
                let generated = generate(&mut snapshot);
                let rendered =
                    super::parser::render(&snapshot.output, snapshot.files, &app_root, color);
                Ok((snapshot.output, generated, rendered))
            })
            .await
            .context("parser task panicked")
            .and_then(|r| r)
        }
        Err(status) => Err(anyhow::anyhow!("{}", status.message())),
    };
    let (out, generated, rendered) = match parsed {
        Ok(parts) => parts,
        Err(e) => {
            errline(tx, format!("error: {e:#}")).await;
            return 1;
        }
    };
    let generated = match generated {
        Some(generated) if rendered.error_count == 0 => generated,
        _ => {
            let mut msg = rendered.diagnostics.join("\n");
            if let Some(footer) = &rendered.footer {
                msg.push_str(footer);
            }
            errline(tx, msg).await;
            return 1;
        }
    };

    // The selection names the *consumers* whose clients are regenerated.
    let names = match svcset::eval(&service_set, &rendered.meta.data) {
        Ok(names) => names,
        Err(e) => {
            errline(tx, format!("error: invalid service selection: {e}")).await;
            return 1;
        }
    };
    if names.is_empty() {
        errline(tx, "error: no services selected").await;
        return 1;
    }
    let selected: BTreeSet<String> = names.into_iter().collect();

    // The clients are this Encore's, so the SDK they import must be too: the
    // selected services' dependency on it is made this Encore's, as before
    // run, test and build; one on a newer SDK fails the command.
    let to_align: Vec<encore_parser::ir::Service> = out
        .metadata
        .services
        .iter()
        .filter(|svc| selected.contains(&svc.name))
        .cloned()
        .collect();
    let sdk = tokio::task::spawn_blocking(move || {
        crate::sdk_deps::align_services(&app_root, crate::sdk_deps::services(&to_align), Some(&env))
    })
    .await;
    match sdk {
        Ok(report) => {
            if !report.errors.is_empty() {
                for err in report.errors {
                    errline(tx, format!("error: {err}")).await;
                }
                return 1;
            }
        }
        Err(e) => {
            errline(tx, format!("error: SDK dependency task panicked: {e}")).await;
            return 1;
        }
    }

    let count = selected.len();
    let report =
        match tokio::task::spawn_blocking(move || sync_selected(&out, &generated, Some(&selected)))
            .await
        {
            Ok(report) => report,
            Err(e) => {
                errline(tx, format!("error: sync task panicked: {e}")).await;
                return 1;
            }
        };
    for w in &report.warnings {
        errline(tx, format!("generated clients: {w}")).await;
    }
    let line = format!(
        "generated clients for {count} service(s): {} file(s) written, {} removed\n",
        report.written, report.removed,
    );
    let _ = tx.send(Ok(out_msg(line.into_bytes(), Vec::new()))).await;
    if report.warnings.is_empty() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_parser::ParseSession;

    const USERS_OPENAPI: &str = r#"
openapi: 3.0.3
info: { title: Users, version: "1.0" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      responses: { "200": { description: ok } }
"#;

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn write_fixture(root: &Path) {
        write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}]} }"#,
        );
        write(root, "users/openapi.yaml", USERS_OPENAPI);
        for (dir, name, lang) in [
            ("gosvc", "gosvc", "go"),
            ("web", "web", "typescript"),
            ("pysvc", "pysvc", "python"),
            ("rustsvc", "rustsvc", "rust"),
        ] {
            write(
                root,
                &format!("{dir}/encore.service.json"),
                &format!(r#"{{ "name": "{name}", "lang": "{lang}", "clients": ["users"] }}"#),
            );
        }
    }

    /// The app's parse, which must be clean, and the clients generated for
    /// it.
    pub(super) fn clean(root: &Path) -> (SessionOutput, Generated) {
        let (snapshot, generated) = generated(root);
        let generated =
            generated.unwrap_or_else(|| panic!("not clean: {:#?}", snapshot.output.diagnostics));
        (snapshot.output, generated)
    }

    /// The app's parse, with the problems generating its clients had, and
    /// the clients when there were none.
    pub(super) fn generated(root: &Path) -> (Snapshot, Option<Generated>) {
        let session = ParseSession::seed(root.to_path_buf());
        let mut snapshot = Snapshot::of(&session);
        let generated = generate(&mut snapshot);
        (snapshot, generated)
    }

    fn sync_app(root: &Path) -> SyncReport {
        let (out, generated) = clean(root);
        sync(&out, &generated)
    }

    fn sync_only(root: &Path, only: &BTreeSet<String>) -> SyncReport {
        let (out, generated) = clean(root);
        sync_selected(&out, &generated, Some(only))
    }

    #[test]
    fn syncs_all_language_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_fixture(root);
        let report = sync_app(root);
        assert_eq!(report.warnings, Vec::<String>::new());
        assert!(report.written > 0);

        // Go: one package per dir, marker gitignore at the base.
        let go_base = root.join("gosvc/encore_gen");
        assert_eq!(
            std::fs::read_to_string(go_base.join(".gitignore")).unwrap(),
            OWNED_GITIGNORE
        );
        assert!(
            go_base
                .join("clients/usersopenapi/usersopenapi.go")
                .exists()
        );

        // TypeScript: a module per dependency, re-exported by the clients'
        // index.
        assert!(
            root.join("web/encore_gen/clients/users/openapi.ts")
                .exists()
        );
        assert!(root.join("web/encore_gen/clients/users/index.ts").exists());
        assert!(
            std::fs::read_to_string(root.join("web/encore_gen/clients/index.ts"))
                .unwrap()
                .contains("export * as users from \"./users/index.js\";")
        );

        // Python: a package per dependency, whose generated __init__.py
        // imports its modules, + __init__.py at both levels above.
        let py_base = root.join("pysvc/encore_gen");
        assert!(py_base.join("clients/users/openapi.py").exists());
        assert!(
            std::fs::read_to_string(py_base.join("clients/users/__init__.py"))
                .unwrap()
                .contains("def __getattr__")
        );
        assert!(py_base.join("__init__.py").exists());
        let clients_init = std::fs::read_to_string(py_base.join("clients/__init__.py")).unwrap();
        assert!(
            clients_init.contains("__all__ = [\"users\"]"),
            "{clients_init}"
        );

        // Rust: under src/, a module per dependency, whose generated mod.rs
        // declares its modules, + mod.rs at both levels above.
        let rs_base = root.join("rustsvc/src/encore_gen");
        assert!(rs_base.join("clients/users/openapi.rs").exists());
        assert!(
            std::fs::read_to_string(rs_base.join("clients/users/mod.rs"))
                .unwrap()
                .contains("pub mod openapi;")
        );
        let gen_mod = std::fs::read_to_string(rs_base.join("mod.rs")).unwrap();
        assert!(gen_mod.contains("pub mod clients;"), "{gen_mod}");
        assert!(gen_mod.contains("#![allow(warnings"), "{gen_mod}");
        assert!(
            std::fs::read_to_string(rs_base.join("clients/mod.rs"))
                .unwrap()
                .contains("pub mod users;")
        );

        // The target service consumes nothing: no dir of its own.
        assert!(!root.join("users/encore_gen").exists());

        // A second sync is a no-op (no spurious mtime churn).
        let report = sync_app(root);
        assert_eq!((report.written, report.removed), (0, 0));
        assert_eq!(report.warnings, Vec::<String>::new());
    }

    #[test]
    fn a_suite_gets_its_clients_and_loses_them_with_its_list() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_fixture(root);
        write(root, "edge/encore.gateway.json", r#"{ "name": "api" }"#);
        write(
            root,
            "e2e/encore.systest.json",
            r#"{ "lang": "typescript" }"#,
        );
        write(root, "gotests/encore.systest.json", r#"{ "lang": "go" }"#);

        let report = sync_app(root);
        assert_eq!(report.warnings, Vec::<String>::new());
        // Every service with an API, with no `clients` to list them.
        assert!(
            root.join("e2e/encore_gen/clients/users/openapi.ts")
                .exists()
        );
        assert!(
            root.join("gotests/encore_gen/clients/usersopenapi/usersopenapi.go")
                .exists()
        );

        // Restricted to a service, a suite is left as it is.
        write(
            root,
            "e2e/encore.systest.json",
            r#"{ "lang": "typescript", "clients": [], "gateways": [] }"#,
        );
        let only = BTreeSet::from(["gosvc".to_string()]);
        sync_only(root, &only);
        assert!(root.join("e2e/encore_gen").exists());

        // A suite that lists none owns no generated code.
        let report = sync_app(root);
        assert_eq!(report.warnings, Vec::<String>::new());
        assert!(!root.join("e2e/encore_gen").exists());
        assert!(root.join("gotests/encore_gen").exists());
    }

    #[test]
    fn dropping_the_dependency_removes_the_clients() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_fixture(root);
        sync_app(root);
        assert!(
            root.join("gosvc/encore_gen/clients/usersopenapi/usersopenapi.go")
                .exists()
        );

        write(
            root,
            "gosvc/encore.service.json",
            r#"{ "name": "gosvc", "lang": "go" }"#,
        );
        let report = sync_app(root);
        assert!(!root.join("gosvc/encore_gen").exists());
        assert!(report.removed > 0);
        // The other consumers are untouched.
        assert!(
            root.join("web/encore_gen/clients/users/openapi.ts")
                .exists()
        );
    }

    #[test]
    fn selection_restricts_the_sync_to_named_consumers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_fixture(root);

        // Only gosvc selected: nothing else is written.
        let only: BTreeSet<String> = ["gosvc".to_string()].into();
        let report = sync_only(root, &only);
        assert_eq!(report.warnings, Vec::<String>::new());
        assert!(
            root.join("gosvc/encore_gen/clients/usersopenapi/usersopenapi.go")
                .exists()
        );
        assert!(!root.join("web/encore_gen").exists());
        assert!(!root.join("pysvc/encore_gen").exists());

        // A stale dir outside the selection is left alone — even cleanup is
        // restricted to the selected consumers.
        sync_app(root); // materialize everyone
        write(
            root,
            "web/encore.service.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        );
        let report = sync_only(root, &only);
        assert_eq!((report.written, report.removed), (0, 0));
        assert!(
            root.join("web/encore_gen/clients/users/openapi.ts")
                .exists(),
            "unselected services must not be touched"
        );
        // A full sync then cleans it up.
        sync_app(root);
        assert!(!root.join("web/encore_gen").exists());
    }

    /// Drives the `encore gen clients` runner end-to-end (below the RPC
    /// surface): parse, svcset evaluation, filtered sync, streamed summary.
    #[tokio::test(flavor = "multi_thread")]
    async fn gen_clients_command_streams_and_writes() {
        use tokio_stream::StreamExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_fixture(root);

        let config = encore_lib::settings::ResolvedSettings::for_app(root).unwrap();
        let service_set = config.parse_service_set("gosvc").unwrap();
        let mut stream = start(
            Registry::for_tests(),
            root.to_path_buf(),
            service_set,
            false,
            std::env::vars().collect(),
        );

        let (mut stdout, mut code) = (Vec::new(), None);
        while let Some(msg) = stream.next().await {
            match msg.unwrap().msg {
                Some(super::super::pb::command_message::Msg::Output(out)) => {
                    stdout.extend(out.stdout);
                }
                Some(super::super::pb::command_message::Msg::Exit(exit)) => {
                    code = Some(exit.code);
                }
                None => {}
            }
        }
        assert_eq!(code, Some(0));
        let summary = String::from_utf8(stdout).unwrap();
        assert!(
            summary.contains("generated clients for 1 service(s)"),
            "{summary}"
        );
        assert!(
            root.join("gosvc/encore_gen/clients/usersopenapi/usersopenapi.go")
                .exists()
        );
        // The selection is what the command generates; the app's workspace,
        // whose parse it reads, keeps every consumer's clients current
        // besides, as it does for `encore run`.
    }

    /// An exposed operation, a file frontend, and a frontend-hosting service
    /// that also has a service dependency — its one `encore_gen` dir holds
    /// both `clients/` and `gateway/`.
    fn write_gateway_fixture(root: &Path) {
        write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
        write(root, "gateway/encore.gateway.json", r#"{ "name": "api" }"#);
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go", "api": {
                "specs": [{ "type": "openapi", "spec": "./openapi.yaml" }],
                "expose": [{ "gateway": "api", "path": "/users/{id}" }] } }"#,
        );
        write(root, "users/openapi.yaml", USERS_OPENAPI);
        write(
            root,
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
        );
        write(
            root,
            "dash/encore.service.json",
            r#"{ "name": "dash", "lang": "typescript",
                 "clients": ["users"],
                 "frontend": { "gateways": ["api"] } }"#,
        );
    }

    #[test]
    fn syncs_gateway_clients_into_frontend_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_gateway_fixture(root);
        let report = sync_app(root);
        assert_eq!(report.warnings, Vec::<String>::new());

        // The file frontend: gateway files only, marker at the base.
        let web_base = root.join("web/encore_gen");
        assert_eq!(
            std::fs::read_to_string(web_base.join(".gitignore")).unwrap(),
            OWNED_GITIGNORE
        );
        let api_ts = web_base.join("gateway/api.ts");
        assert!(api_ts.exists());
        assert!(
            std::fs::read_to_string(&api_ts)
                .unwrap()
                .contains("export namespace users")
        );
        assert!(!web_base.join("clients").exists());

        // The hosting service: clients/ and gateway/ share one owned dir.
        let dash_base = root.join("dash/encore_gen");
        assert!(dash_base.join("clients/users/openapi.ts").exists());
        assert!(dash_base.join("gateway/api.ts").exists());

        // A second sync is a no-op.
        let report = sync_app(root);
        assert_eq!((report.written, report.removed), (0, 0));
    }

    #[test]
    fn dropping_the_gateways_declaration_removes_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_gateway_fixture(root);
        sync_app(root);
        assert!(root.join("web/encore_gen/gateway/api.ts").exists());
        assert!(root.join("dash/encore_gen/gateway/api.ts").exists());

        // The file frontend stops consuming gateways: its dir goes away.
        write(
            root,
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        );
        // The hosting service keeps its dependency but drops the frontend
        // gateways: gateway/ vanishes, clients/ stays.
        write(
            root,
            "dash/encore.service.json",
            r#"{ "name": "dash", "lang": "typescript",
                 "clients": ["users"], "frontend": {} }"#,
        );
        let report = sync_app(root);
        assert!(report.removed > 0);
        assert!(!root.join("web/encore_gen").exists());
        assert!(!root.join("dash/encore_gen/gateway").exists());
        assert!(
            root.join("dash/encore_gen/clients/users/openapi.ts")
                .exists()
        );
    }

    #[test]
    fn unexposed_gateways_write_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_gateway_fixture(root);
        // Drop the expose rule: the gateway client is empty.
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go",
                 "api": { "specs": [{ "type": "openapi", "spec": "./openapi.yaml" }] } }"#,
        );
        let report = sync_app(root);
        assert_eq!(report.warnings, Vec::<String>::new());
        assert!(!root.join("web/encore_gen").exists());
        // dash still gets its s2s client; no gateway dir.
        assert!(
            root.join("dash/encore_gen/clients/users/openapi.ts")
                .exists()
        );
        assert!(!root.join("dash/encore_gen/gateway").exists());
    }

    #[test]
    fn never_touches_an_unowned_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_fixture(root);
        // A pre-existing user dir at the reserved location, without the marker.
        write(root, "web/encore_gen/notes.txt", "mine");

        let report = sync_app(root);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("web"));
        assert_eq!(
            std::fs::read_to_string(root.join("web/encore_gen/notes.txt")).unwrap(),
            "mine"
        );
        // The other consumers still sync.
        assert!(
            root.join("gosvc/encore_gen/clients/usersopenapi/usersopenapi.go")
                .exists()
        );
    }
}
