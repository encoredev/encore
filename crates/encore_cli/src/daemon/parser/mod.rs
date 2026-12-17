//! The application parser.
//!
//! Bridges the daemon to the `encore_parser` crate: an incremental
//! [`ParseSession`] holds the app's source files (and ignore rules) in a
//! long-lived salsa database, and [`render`] turns a session's
//! [`SessionOutput`] into the metadata proto ([`encore_lib::metapb`]) plus
//! rustc-style diagnostics for the client. A checkout's [`Parse`] owns the
//! session and its file watcher, so a file change re-parses incrementally,
//! once for every run of the checkout and every read of it (workspace ADR
//! 0010).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use encore_parser::ir::{PolicyFindingKind, PolicyReport, Severity};

use crate::daemon::pb::{RunPolicyFinding, RunPolicyRelated, RunPolicyReport, run_policy_finding};
use encore_parser::render::{DiagnosticRenderer, explain_footer};
use encore_parser::{AppProto, FileInput, ParseSession, SessionOutput};

mod parse;
pub(crate) mod watch;

pub use parse::{Follower, Options, PARSE_IDLE, Parse, Revision, Update};

/// What a [`ParseSession`] has parsed, taken from it as it is: for work on
/// the parse that need not hold the session, such as rendering or
/// generating clients, off the task that owns it.
#[derive(Clone)]
pub struct Snapshot {
    /// Whether the app has no source files.
    pub empty: bool,
    pub output: SessionOutput,
    /// Client generation may append diagnostics after the parser returns.
    parser_diagnostics: usize,
    /// The files diagnostics and policy findings point into, by `file_id`
    /// (see [`render`]): empty when there are neither, which is the common
    /// case, and what saves copying every file's text.
    pub files: Vec<FileInput>,
    /// The app's own Go modules (see [`ParseSession::go_modules`]).
    pub go_modules: Vec<PathBuf>,
}

impl Snapshot {
    /// Diagnostics from parsing alone, before any client generation errors.
    pub fn parser_diagnostics(&self) -> &[encore_parser::ir::Diagnostic] {
        &self.output.diagnostics[..self.parser_diagnostics]
    }

    pub fn of(session: &ParseSession) -> Self {
        let output = session.output();
        let files = session.diagnostic_files(&output);
        Self {
            empty: session.is_empty(),
            parser_diagnostics: output.diagnostics.len(),
            output,
            files,
            go_modules: session.go_modules(),
        }
    }
}

/// The outcome of parsing the application.
#[derive(Debug, Clone)]
pub struct ParseOutput {
    /// The app metadata, filled with the discovered infrastructure resources.
    pub meta: Arc<AppProto>,
    /// The number of resources in `meta`.
    pub resource_count: usize,
    /// Rendered (rustc-style) diagnostics, one entry per diagnostic. Colored
    /// with ANSI escapes when the run requested color.
    pub diagnostics: Vec<String>,
    /// The "try `encore explain ENC####`" trailer, present when there were any
    /// diagnostics.
    pub footer: Option<String>,
    /// How many of `diagnostics` are errors. Non-zero means the app is invalid
    /// and `meta` must not be used to run it.
    pub error_count: usize,
    /// Warnings from file discovery (e.g. unreadable files).
    pub warnings: Vec<String>,
    /// What the app's policies make of it: reported beside the parse, never
    /// counted in `error_count`, since policies don't fail the parse.
    pub policy: RunPolicyReport,
    /// What is wrong in each overlay the parse has (see
    /// [`Parse::overlay`]), by its directory: not the app's, and not in
    /// `diagnostics` or `error_count`. An overlay with nothing wrong is
    /// absent.
    pub overlays: BTreeMap<PathBuf, OverlayOutput>,
}

/// What is wrong in an overlay (see [`ParseOutput::overlays`]).
#[derive(Debug, Clone, Default)]
pub struct OverlayOutput {
    /// Rendered as [`ParseOutput::diagnostics`] are, with paths relative to
    /// the overlay.
    pub diagnostics: Vec<String>,
    pub footer: Option<String>,
    pub error_count: usize,
}

impl OverlayOutput {
    /// The diagnostics and explain-footer as one message.
    pub fn error_message(&self) -> String {
        let mut msg = self.diagnostics.join("\n");
        if let Some(footer) = &self.footer {
            if !msg.ends_with('\n') {
                msg.push('\n');
            }
            msg.push_str(footer.trim_start_matches('\n'));
        }
        msg
    }
}

impl ParseOutput {
    /// The diagnostics and explain-footer as one message, for an error that
    /// tells a tool's caller why the app can't be used as it is.
    pub fn error_message(&self) -> String {
        let mut msg = self.diagnostics.join("\n");
        if let Some(footer) = &self.footer {
            msg.push_str(footer);
        }
        msg
    }
}

/// Turns a [`ParseSession`]'s output into a [`ParseOutput`]: the metadata proto
/// plus rustc-style diagnostics for the client.
///
/// `files` must be the session's files indexed by `file_id` (the renderer
/// indexes them by a diagnostic's `file_id`); `app_root` is used only to
/// relativize the paths shown in diagnostics. The metadata itself keeps the
/// absolute paths the session parsed with, so a service's `root_dir` — used as
/// its working directory at launch — stays absolute.
pub fn render(
    out: &SessionOutput,
    files: Vec<FileInput>,
    app_root: &Path,
    color: bool,
) -> ParseOutput {
    let meta = Arc::new(encore_parser::app_metadata_to_proto(
        &out.metadata,
        &out.usage_records,
        &out.service_refs,
        &out.env_vars,
        &out.definitions,
    ));
    render_with_meta(out, files, app_root, color, meta)
}

/// Render diagnostics using the metadata already prepared for this output.
fn render_with_meta(
    out: &SessionOutput,
    files: Vec<FileInput>,
    app_root: &Path,
    color: bool,
    meta: Arc<AppProto>,
) -> ParseOutput {
    // Diagnostics display app-relative paths. Relativize a copy of the file
    // list for rendering only; the renderer indexes files by `file_id`, so the
    // slot positions must be preserved.
    let display_files = relative_files(files.clone(), app_root);

    // Rendering happens here in the daemon; the CLI told us whether its terminal
    // can show color via `color`.
    let renderer = if color {
        DiagnosticRenderer::styled()
    } else {
        DiagnosticRenderer::plain()
    };
    let rendered = out
        .diagnostics
        .iter()
        .map(|d| renderer.render(d, &display_files))
        .collect();
    let error_count = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    let policy = policy_report(&out.policy, &display_files, &renderer);
    let overlays = out
        .overlay_diagnostics
        .iter()
        .map(|(dir, diagnostics)| {
            let files = relative_files(files.clone(), dir);
            let output = OverlayOutput {
                diagnostics: diagnostics
                    .iter()
                    .map(|d| renderer.render(d, &files))
                    .collect(),
                footer: explain_footer(diagnostics),
                error_count: diagnostics
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .count(),
            };
            (dir.clone(), output)
        })
        .collect();

    ParseOutput {
        resource_count: out.metadata.resources.len(),
        meta,
        diagnostics: rendered,
        footer: explain_footer(&out.diagnostics),
        error_count,
        warnings: out.warnings.clone(),
        policy,
        overlays,
    }
}

/// A parse's policy report as a run reports it: each finding with where it
/// is, relative to the app root, and rendered with its source by `renderer`.
/// `files` are the session's, by `file_id`, with app-relative paths (see
/// [`render`]).
pub fn policy_report(
    report: &PolicyReport,
    files: &[FileInput],
    renderer: &DiagnosticRenderer,
) -> RunPolicyReport {
    let findings = report
        .findings
        .iter()
        .map(|f| {
            let place = |range: Option<encore_parser::ir::SourceRange>| {
                range
                    .and_then(|r| {
                        let file = files.get(r.file_id as usize)?;
                        let before = file.text.get(..r.lo as usize)?;
                        Some((file.path.clone(), before.matches('\n').count() as u32 + 1))
                    })
                    .unwrap_or_default()
            };
            let (file, line) = place(f.range);
            RunPolicyFinding {
                kind: match f.kind {
                    PolicyFindingKind::Invalid => run_policy_finding::Kind::Invalid,
                    PolicyFindingKind::Violation => run_policy_finding::Kind::Violation,
                } as i32,
                blocking: f.blocking(),
                policy: f.policy.clone().unwrap_or_default(),
                domain: f.domain.clone().unwrap_or_default(),
                subject: f.subject.clone().unwrap_or_default(),
                message: f.message.clone(),
                rendered: renderer.render(&f.diagnostic(), files),
                file,
                line,
                label: f.label.clone().unwrap_or_default(),
                related: f
                    .related
                    .iter()
                    .map(|r| {
                        let (file, line) = place(r.range);
                        RunPolicyRelated {
                            message: r.message.clone(),
                            file,
                            line,
                        }
                    })
                    .collect(),
            }
        })
        .collect();
    RunPolicyReport {
        findings,
        policies: report.policies,
    }
}

/// `files` with their paths relative to `app_root`, as diagnostics show
/// them; the slot positions, which `file_id`s index, kept.
pub fn relative_files(mut files: Vec<FileInput>, app_root: &Path) -> Vec<FileInput> {
    for file in &mut files {
        if !file.path.is_empty()
            && let Ok(rel) = Path::new(&file.path).strip_prefix(app_root)
        {
            file.path = rel.to_string_lossy().into_owned();
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{ParseOutput, render};
    use encore_parser::ParseSession;

    /// A parse of the app at `app_root` of its own, rendered.
    async fn parse(app_root: &Path, color: bool) -> anyhow::Result<ParseOutput> {
        let session = ParseSession::seed(app_root.to_path_buf());
        anyhow::ensure!(
            !session.is_empty(),
            "no source files found in {}",
            app_root.display()
        );
        Ok(render(
            &session.output(),
            session.files_by_id(),
            app_root,
            color,
        ))
    }

    #[test]
    fn parser_diagnostics_exclude_problems_added_during_client_generation() {
        use encore_parser::ir::{Diagnostic, ErrorCode};
        let dir = tempfile::tempdir().unwrap();
        let session = ParseSession::seed(dir.path().to_path_buf());
        let mut snapshot = super::Snapshot::of(&session);
        let original = snapshot.output.diagnostics.clone();
        snapshot.output.diagnostics.push(Diagnostic::error(
            ErrorCode::DuplicateResource,
            "client error",
            None,
        ));
        assert_eq!(snapshot.parser_diagnostics(), original);
    }

    /// A small app exercising discovery (nested dirs, skipped dirs), doc
    /// comments, and a couple of resource kinds end to end.
    #[tokio::test]
    async fn parses_an_app_directory_into_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        std::fs::create_dir(&users).unwrap();
        // The database's declared migrations directory must exist on disk.
        std::fs::create_dir(users.join("migrations")).unwrap();
        std::fs::write(
            users.join("db.ts"),
            r#"
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Bucket } from "@encore.dev/sdk/storage/objects";

/** The users database. */
export const db = new Database("users", { migrations: "./migrations" });

export const avatars = new Bucket("avatars", { versioned: true });
"#,
        )
        .unwrap();
        // node_modules must not be walked into.
        let nm = dir.path().join("node_modules");
        std::fs::create_dir(&nm).unwrap();
        std::fs::write(
            nm.join("dep.ts"),
            r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const decoy = new Bucket("decoy");
"#,
        )
        .unwrap();

        let out = parse(dir.path(), false).await.unwrap();
        assert_eq!(out.error_count, 0, "diagnostics: {:?}", out.diagnostics);
        assert_eq!(out.resource_count, 2);

        let resources = out.meta.data.resources.as_ref().expect("resources");
        assert!(resources.buckets.contains_key("avatars"));
        assert!(!resources.buckets.contains_key("decoy"));
        // The database is discovered; doc comments are not yet carried into the
        // proto for SQL databases (the milestone-1 conversion only emits a `def`
        // for resources whose defining trait lives there, e.g. cron/cache).
        assert!(resources.sql_databases.contains_key("users"));
    }

    /// Parse errors are rendered with app-relative paths and counted.
    #[tokio::test]
    async fn reports_diagnostics_with_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dup.ts"),
            r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const a = new Bucket("uploads");
export const b = new Bucket("uploads");
"#,
        )
        .unwrap();

        let out = parse(dir.path(), false).await.unwrap();
        assert_eq!(out.error_count, 1);
        assert_eq!(out.diagnostics.len(), 1);
        let rendered = &out.diagnostics[0];
        assert!(
            rendered.contains("already defined") && rendered.contains("dup.ts"),
            "unexpected rendering: {rendered}"
        );
        assert!(
            !rendered.contains(&dir.path().display().to_string()),
            "diagnostic should use app-relative paths: {rendered}"
        );
    }

    #[test]
    fn snapshot_keeps_both_sites_of_a_duplicate_and_skips_unrelated_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bucket = r#"import { Bucket } from "@encore.dev/sdk/storage/objects";
export const a = new Bucket("uploads");"#;
        std::fs::write(root.join("a.ts"), bucket).unwrap();
        std::fs::write(root.join("b.ts"), "export const b = 1;").unwrap();
        std::fs::write(root.join("c.ts"), bucket).unwrap();

        let session = ParseSession::seed(root.to_path_buf());
        let snapshot = super::Snapshot::of(&session);
        assert_eq!(snapshot.files.len(), 3);
        assert!(snapshot.files[1].path.is_empty());
        assert!(snapshot.files[1].text.is_empty());
        for color in [false, true] {
            let full = render(&snapshot.output, session.files_by_id(), root, color);
            let actual = render(&snapshot.output, snapshot.files.clone(), root, color);
            assert_eq!(actual.error_count, 1);
            assert_eq!(actual.diagnostics, full.diagnostics);
        }
    }

    #[tokio::test]
    async fn fails_when_no_source_files_exist() {
        let dir = tempfile::tempdir().unwrap();
        let err = parse(dir.path(), false).await.unwrap_err();
        assert!(err.to_string().contains("no source files"));
    }
}
