//! A tiny CLI for exercising the parser against real codebases.
//!
//! ```text
//! encore-parse [--session] [--trace[=queries]] <path> [<path> ...]
//! ```
//!
//! Each `<path>` is a directory (walked for source files, skipping
//! `node_modules`, VCS, and build output) or a single file. Everything found is
//! parsed as one app, and the discovered resources plus any diagnostics are
//! printed. Intentionally minimal — a manual smoke-test harness, not the real
//! `tsparser-encore` builder protocol. To explain an error code, use the
//! user-facing CLI: `encore explain ENC####`.
//!
//! `--session` parses the way the daemon does instead: a [`ParseSession`]
//! seeded from one app root, which also lists the app's Go dependencies with
//! `go list` and reads its embeds, migrations and config files.
//!
//! `--trace` prints how long each phase of the parse took, to stderr. It needs
//! a build with the `tracing` feature
//! (`cargo run --release -p encore-parser --features tracing --bin encore-parse`).
//! `--trace=queries` adds a row per salsa query, which slows the parse down
//! somewhat, so read its times as relative.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use encore_parser::discover::discover_files;
use encore_parser::render::{DiagnosticRenderer, explain_footer};
use encore_parser::{Database, ParseSession, app_metadata_to_proto, build_workspace};

/// A span over one of this CLI's own steps (`()` without `tracing`).
#[cfg(feature = "tracing")]
macro_rules! span {
    ($name:literal) => {
        tracing::info_span!(target: "encore_parser", $name).entered()
    };
}

#[cfg(not(feature = "tracing"))]
macro_rules! span {
    ($name:literal) => {
        ()
    };
}

/// What `--trace` asked for.
#[derive(Clone, Copy, PartialEq)]
enum Trace {
    Off,
    Phases,
    Queries,
}

fn main() -> ExitCode {
    let mut session = false;
    let mut trace = Trace::Off;
    let mut roots: Vec<PathBuf> = Vec::new();
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--session" => session = true,
            "--trace" => trace = Trace::Phases,
            "--trace=queries" => trace = Trace::Queries,
            _ if arg.starts_with("--") => {
                eprintln!("unknown flag {arg}");
                return ExitCode::FAILURE;
            }
            _ => roots.push(PathBuf::from(arg)),
        }
    }
    if roots.is_empty() || (session && roots.len() != 1) {
        eprintln!("usage: encore-parse [--session] [--trace[=queries]] <path> [<path> ...]");
        eprintln!("       (--session takes one app root)");
        return ExitCode::FAILURE;
    }

    let summary = match install_trace(trace) {
        Ok(summary) => summary,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let started = std::time::Instant::now();
    let code = if session {
        parse_session(&roots[0])
    } else {
        parse_files(&roots)
    };
    if let Some(summary) = summary {
        eprintln!("\n== timings ({:.0?} in all) ==", started.elapsed());
        eprint!("{}", summary.render(40));
    }
    code
}

/// Parses `root` through a [`ParseSession`], the daemon's way.
fn parse_session(root: &std::path::Path) -> ExitCode {
    // The session lists Go dependencies in a workspace written outside the
    // app, so module paths must not be relative to the current directory.
    let root = match std::path::absolute(root) {
        Ok(root) => root,
        Err(err) => {
            eprintln!("{}: {err}", root.display());
            return ExitCode::FAILURE;
        }
    };
    let session = ParseSession::seed(root);
    if session.is_empty() {
        eprintln!("no source files found");
        return ExitCode::FAILURE;
    }
    let out = session.output();
    for warning in &out.warnings {
        eprintln!("warning: {warning}");
    }
    let files = session.files_by_id();
    println!("parsed {} file(s)\n", session_file_count(&files));
    report(
        &out.metadata,
        &out.usage_records,
        &out.service_refs,
        &out.env_vars,
        &out.definitions,
        &out.diagnostics,
        &files,
    )
}

fn session_file_count(files: &[encore_parser::FileInput]) -> usize {
    files.iter().filter(|f| !f.path.is_empty()).count()
}

/// Parses the files found under `roots` as one app, with no toolchain facts.
fn parse_files(roots: &[PathBuf]) -> ExitCode {
    let discovery = {
        let _span = span!("discover");
        discover_files(roots)
    };
    for warning in &discovery.warnings {
        eprintln!("warning: {warning}");
    }
    if discovery.files.is_empty() {
        eprintln!("no source files found");
        return ExitCode::FAILURE;
    }

    println!("parsing {} file(s)\n", discovery.files.len());

    // The discovered files stay around so diagnostic ranges (keyed by file_id =
    // index) can be rendered against their paths and texts.
    let mut db = Database::new();
    let ws = {
        let _span = span!("build_workspace");
        build_workspace(&mut db, discovery.files.clone())
    };
    // The files came off the disk, so their databases' migrations do too.
    {
        let _span = span!("migrations");
        encore_parser::migrations::refresh(&mut db, ws);
    }
    let (metadata, usage, service_refs, env_vars, definitions, diagnostics) = {
        let _span = span!("output");
        (
            encore_parser::queries::app_metadata(&db, ws),
            encore_parser::usage::usage_records(&db, ws),
            encore_parser::usage::service_ref_records(&db, ws),
            encore_parser::env_vars::env_var_records(&db, ws),
            encore_parser::definitions::definitions(&db, ws),
            encore_parser::queries::diagnostics(&db, ws),
        )
    };
    report(
        &metadata,
        usage,
        service_refs,
        env_vars,
        definitions,
        &diagnostics,
        &discovery.files,
    )
}

/// Prints a parse's services, resources, meta proto and diagnostics.
fn report(
    metadata: &encore_parser::AppMetadata,
    usage: &[encore_parser::ir::UsageRecord],
    service_refs: &[encore_parser::ir::ServiceRefRecord],
    env_vars: &[encore_parser::ir::EnvVarRecord],
    definitions: &encore_parser::ir::Definitions,
    diagnostics: &[encore_parser::ir::Diagnostic],
    files: &[encore_parser::FileInput],
) -> ExitCode {
    println!("== services ({}) ==", metadata.services.len());
    for s in &metadata.services {
        println!("{s:#?}");
    }

    println!("\n== resources ({}) ==", metadata.resources.len());
    for r in &metadata.resources {
        println!("{r:#?}");
    }

    // Exercise the meta v2 proto conversion end-to-end.
    println!("\n== meta v2 proto ==");
    println!(
        "{:#?}",
        app_metadata_to_proto(metadata, usage, service_refs, env_vars, definitions)
    );

    println!("\n== diagnostics ({}) ==", diagnostics.len());
    let renderer = if std::io::stdout().is_terminal() {
        DiagnosticRenderer::styled()
    } else {
        DiagnosticRenderer::plain()
    };
    for d in diagnostics {
        println!("{}\n", renderer.render(d, files));
    }
    if let Some(footer) = explain_footer(diagnostics) {
        println!("{footer}");
    }

    // Non-zero exit if anything failed to parse/validate, so this is usable in
    // scripts that diff behaviour across codebases.
    if diagnostics.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Installs the timing subscriber `--trace` asked for.
#[cfg(feature = "tracing")]
fn install_trace(trace: Trace) -> Result<Option<encore_parser::trace::Summary>, String> {
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;

    if trace == Trace::Off {
        return Ok(None);
    }
    let summary = encore_parser::trace::Summary::new();
    let queries = trace == Trace::Queries;
    // Spans only, no events. Salsa asks `enabled!` before opening its `fetch`
    // span, and that check is neither a span nor an event.
    let filter = tracing_subscriber::filter::filter_fn(move |meta| {
        if meta.target().starts_with("encore_parser") {
            meta.is_span()
        } else {
            queries && meta.target().starts_with("salsa") && !meta.is_event()
        }
    });
    let subscriber = tracing_subscriber::registry().with(summary.clone().with_filter(filter));
    tracing::subscriber::set_global_default(subscriber).map_err(|err| err.to_string())?;
    Ok(Some(summary))
}

#[cfg(not(feature = "tracing"))]
fn install_trace(trace: Trace) -> Result<Option<NoSummary>, String> {
    if trace == Trace::Off {
        Ok(None)
    } else {
        Err("--trace needs a build with the `tracing` feature: \
             cargo build --release -p encore-parser --features tracing --bin encore-parse"
            .to_string())
    }
}

#[cfg(not(feature = "tracing"))]
struct NoSummary;

#[cfg(not(feature = "tracing"))]
impl NoSummary {
    fn render(&self, _limit: usize) -> String {
        String::new()
    }
}
