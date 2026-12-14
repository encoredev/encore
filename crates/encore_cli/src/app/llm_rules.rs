//! Agent instructions embedded in the CLI, selected for the application's languages.
//! No daemon, build toolchain, or network connection is needed to install them.

use std::borrow::Cow;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Subcommand;
use encore_lib::settings::LlmRules;

use crate::service::Lang;

const LANGUAGES: &[Lang] = &[Lang::Go, Lang::Typescript, Lang::Python, Lang::Rust];

#[derive(Subcommand)]
pub enum Commands {
    /// Install agent instruction files for this app
    Init {
        /// Agent or editor to configure (repeatable)
        ///
        /// Uses the saved `bootstrap.llm-rules` setting if omitted, or prompts on an
        /// interactive terminal.
        #[arg(short = 'r', long, value_name = "TOOL")]
        llm_rules: Vec<String>,
        /// Language instructions to include (repeatable)
        ///
        /// Defaults to languages detected from service and dependency manifests, or all
        /// supported languages in an empty app.
        #[arg(long, value_enum)]
        lang: Vec<Lang>,
        /// Overwrite existing instruction files instead of preserving them
        #[arg(long)]
        force: bool,
    },
}

pub fn run(cmd: Commands) -> anyhow::Result<()> {
    let Commands::Init {
        llm_rules,
        lang,
        force,
    } = cmd;
    let cwd = std::env::current_dir().context("get current directory")?;
    let (root, _) = encore_lib::paths::find_app_root(&cwd)?;
    let ask = super::prompt::asking();
    let settings = super::settings_for(&root);
    let (tools, remember) = match super::resolve_llm_rules(&llm_rules, &settings, ask.as_ref()) {
        Ok(choice) => choice,
        Err(err) => crate::report::fail(&err),
    };
    let done = write_with(&root, &tools, &lang, force)?;
    let mut outcome = crate::report::Outcome::new("Agent instructions".to_string());
    if done.is_empty() {
        outcome.report.push_str(
            ": no tools selected; pass --llm-rules with agentsmd, cursor, claudecode, vscode, or zed",
        );
    }
    for entry in done {
        let verb = match &entry {
            Wrote::Created(_) => "wrote",
            Wrote::Updated(_) => "updated",
            Wrote::Skipped(_) => "skipped (use --force to replace)",
        };
        outcome
            .report
            .push_str(&format!("\n  {verb}: {}", entry.path()));
    }
    super::remember_llm_rules(remember, &tools, &mut outcome);
    println!("{}", outcome.report);
    for warning in outcome.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

/// The instructions published for `lang`, as the CLI was built from them: with
/// CRLF line endings when built from a Windows checkout that converts them.
fn embedded(lang: Lang) -> &'static str {
    match lang {
        Lang::Go => include_str!("../../../../go_llm_instructions.txt"),
        Lang::Typescript => include_str!("../../../../ts_llm_instructions.txt"),
        Lang::Python => include_str!("../../../../py_llm_instructions.txt"),
        Lang::Rust => include_str!("../../../../rs_llm_instructions.txt"),
    }
}

/// The heading that starts `lang`'s own section of its instructions.
fn marker(lang: Lang) -> &'static str {
    match lang {
        Lang::Go => "\n## Go\n",
        Lang::Typescript => "\n## TypeScript\n",
        Lang::Python => "\n## Python\n",
        Lang::Rust => "\n## Rust\n",
    }
}

/// `text` with LF line endings, so that every build writes the same files and
/// finds the LF section markers.
fn lf(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Keep shared guidance once and append each selected language in a stable order.
fn body(languages: &[Lang]) -> String {
    body_from(languages, embedded)
}

/// Project instructions and MCP guides cover the requested languages, falling
/// back to the app's languages, then to all supported languages.
pub(crate) fn covered(app_root: Option<&Path>, languages: &[Lang]) -> io::Result<Vec<Lang>> {
    if !languages.is_empty() {
        return Ok(languages.to_vec());
    }
    match app_root {
        Some(root) => detect_languages(root),
        None => Ok(LANGUAGES.to_vec()),
    }
}

fn body_from<'a>(languages: &[Lang], embedded: impl Fn(Lang) -> &'a str) -> String {
    let go = lf(embedded(Lang::Go));
    let mut text = go
        .split_once(marker(Lang::Go))
        .expect("Go instructions have a language section")
        .0
        .to_string();
    for &lang in LANGUAGES.iter().filter(|lang| languages.contains(lang)) {
        let instructions = lf(embedded(lang));
        let marker = marker(lang);
        let (_, section) = instructions
            .split_once(marker)
            .expect("instructions have a language section");
        text.push_str(marker);
        text.push_str(section);
    }
    text
}

/// Read only manifests, honoring the same ignore files as application discovery.
fn detect_languages(root: &Path) -> io::Result<Vec<Lang>> {
    let mut services = Vec::new();
    let mut dependencies = Vec::new();
    let mut walker = ignore::WalkBuilder::new(root);
    walker
        .hidden(false)
        .parents(false)
        .git_global(false)
        .require_git(false)
        .ignore(false)
        .add_custom_ignore_filename(".encoreignore")
        .filter_entry(|entry| {
            if !entry.file_type().is_some_and(|kind| kind.is_dir()) || entry.depth() == 0 {
                return true;
            }
            !encore_parser::discover::is_skipped_dir(entry.path())
                && entry.file_name() != "vendor"
                && !entry.path().join("encore.app.json").exists()
        });
    for entry in walker.build() {
        let entry = entry.map_err(io::Error::other)?;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name().to_str().unwrap_or_default();
        if name == "encore.service.json" {
            let text = std::fs::read_to_string(entry.path())?;
            let manifest: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {err}", entry.path().display()),
                )
            })?;
            let lang = match manifest.get("lang").and_then(|value| value.as_str()) {
                Some("go") => Lang::Go,
                Some("typescript") => Lang::Typescript,
                Some("python") => Lang::Python,
                Some("rust") => Lang::Rust,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "{}: unsupported or missing service language {other:?}; pass --lang explicitly",
                            entry.path().display()
                        ),
                    ));
                }
            };
            services.push(lang);
        } else {
            let lang = match name {
                "go.mod" => Lang::Go,
                "package.json" => Lang::Typescript,
                "pyproject.toml" | "requirements.txt" | "setup.py" => Lang::Python,
                "Cargo.toml" => Lang::Rust,
                _ => continue,
            };
            dependencies.push(lang);
        }
    }
    let found = if services.is_empty() {
        dependencies
    } else {
        services
    };
    Ok(LANGUAGES
        .iter()
        .copied()
        .filter(|lang| found.is_empty() || found.contains(lang))
        .collect())
}

/// The Cursor rules file needs YAML front matter to be applied at all.
///
/// <https://cursor.com/docs/context/rules>
const CURSOR_FRONT_MATTER: &str = "\
---
description: Encore rules
globs:
alwaysApply: true
---
";

/// What writing the rules for one tool did.
#[derive(Debug, PartialEq, Eq)]
pub enum Wrote {
    /// The file was created.
    Created(String),
    /// An existing instruction file was explicitly replaced.
    Updated(String),
    /// A file was already there, so it was left exactly as it was.
    Skipped(String),
}

impl Wrote {
    /// The path, relative to the app root.
    pub fn path(&self) -> &str {
        match self {
            Wrote::Created(path) | Wrote::Updated(path) | Wrote::Skipped(path) => path,
        }
    }
}

/// The file each tool reads its project instructions from, relative to the app
/// root.
///
/// Paths match the Go CLI's so that an app bootstrapped by either one looks the
/// same, with each tool's own documentation as the source.
fn instruction_file(tool: LlmRules, instructions: &str) -> Option<(PathBuf, String)> {
    let (path, body) = match tool {
        LlmRules::None => return None,
        // https://agents.md/
        LlmRules::AgentsMd => ("AGENTS.md".into(), instructions.to_string()),
        // Cursor reads every `.mdc` under `.cursor/rules`.
        LlmRules::Cursor => (
            Path::new(".cursor").join("rules").join("encore.mdc"),
            format!("{CURSOR_FRONT_MATTER}{instructions}"),
        ),
        // https://code.claude.com/docs/en/settings
        LlmRules::ClaudeCode => (
            Path::new(".claude").join("CLAUDE.md"),
            instructions.to_string(),
        ),
        // https://docs.github.com/en/copilot/how-tos/configure-custom-instructions
        LlmRules::VsCode => (
            Path::new(".github").join("copilot-instructions.md"),
            instructions.to_string(),
        ),
        // https://zed.dev/docs/ai/rules
        LlmRules::Zed => (".rules".into(), instructions.to_string()),
    };
    Some((path, body))
}

/// Writes the instruction files for `tools` into `app_root`.
///
/// Never overwrites. A file that is already there is reported as skipped and
/// left byte for byte as it was, including Cursor's — the Go CLI overwrites
/// `.cursor/rules/encore.mdc` unconditionally, on the reasoning that the file is
/// Encore's own, but a path inside somebody's repository is theirs to edit and
/// losing their edits silently is worse than an out-of-date file.
pub fn write(app_root: &Path, tools: &[LlmRules]) -> std::io::Result<Vec<Wrote>> {
    write_with(app_root, tools, &[], false)
}

fn write_with(
    app_root: &Path,
    tools: &[LlmRules],
    languages: &[Lang],
    force: bool,
) -> io::Result<Vec<Wrote>> {
    if tools.is_empty() || tools.contains(&LlmRules::None) {
        return Ok(Vec::new());
    }
    let instructions = body(&covered(Some(app_root), languages)?);
    let mut done = Vec::new();
    // Sorted and deduplicated so `--llm-rules cursor --llm-rules cursor` is one
    // file, and the report reads the same however the flags were ordered.
    let mut tools = tools.to_vec();
    tools.sort();
    tools.dedup();

    for tool in tools {
        let Some((relative, body)) = instruction_file(tool, &instructions) else {
            continue;
        };
        let path = app_root.join(&relative);
        let shown = relative.display().to_string();

        if let Some(parent) = relative.parent() {
            let mut dir = app_root.to_owned();
            for component in parent.components() {
                dir.push(component);
                super::reject_symlink(&dir)?;
            }
            std::fs::create_dir_all(dir)?;
        }
        // create_new prevents a racing writer from losing an existing file.
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        if force {
            // Never follow a symlink when explicitly replacing an existing file.
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                return Err(io::Error::other(format!(
                    "refusing to replace symlink {}",
                    path.display()
                )));
            }
            options.create(true).truncate(true);
        } else {
            options.create_new(true);
        }
        let existed = path.exists();
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(body.as_bytes())?;
                done.push(if existed {
                    Wrote::Updated(shown)
                } else {
                    Wrote::Created(shown)
                });
            }
            Err(err) if !force && err.kind() == io::ErrorKind::AlreadyExists => {
                done.push(Wrote::Skipped(shown))
            }
            Err(err) => return Err(err),
        }
    }
    Ok(done)
}

/// The tools as a listing, one per line, for a hint that names the options.
pub fn listing() -> String {
    let width = LlmRules::ALL
        .iter()
        .map(|r| r.as_str().len())
        .max()
        .unwrap_or(0);
    LlmRules::ALL
        .iter()
        .map(|r| {
            format!(
                "  {:<width$}  {}",
                r.as_str(),
                r.display_name(),
                width = width
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The instructions for `lang` as they are written.
    fn source(lang: Lang) -> Cow<'static, str> {
        lf(embedded(lang))
    }

    /// Every tool except `none`, which writes nothing by definition.
    fn writing_tools() -> Vec<LlmRules> {
        LlmRules::ALL
            .iter()
            .copied()
            .filter(|t| *t != LlmRules::None)
            .collect()
    }

    #[test]
    fn every_tool_but_none_has_a_file() {
        for tool in writing_tools() {
            assert!(
                instruction_file(tool, "test instructions").is_some(),
                "{tool}"
            );
        }
        assert!(instruction_file(LlmRules::None, "test instructions").is_none());
    }

    #[test]
    fn none_writes_nothing_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(write(tmp.path(), &[LlmRules::None]).unwrap(), vec![]);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn each_tool_writes_its_own_documented_path() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &writing_tools()).unwrap();

        for expected in [
            "AGENTS.md",
            ".cursor/rules/encore.mdc",
            ".claude/CLAUDE.md",
            ".github/copilot-instructions.md",
            ".rules",
        ] {
            let path: PathBuf = expected.split('/').collect();
            assert!(tmp.path().join(&path).is_file(), "{expected} not written");
        }
    }

    #[test]
    fn an_existing_file_is_never_overwritten() {
        // Including Cursor's, which the Go CLI replaces unconditionally.
        for tool in writing_tools() {
            let tmp = tempfile::tempdir().unwrap();
            let (relative, _) = instruction_file(tool, "test instructions").unwrap();
            let path = tmp.path().join(&relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "mine, hands off\n").unwrap();

            let done = write(tmp.path(), &[tool]).unwrap();

            assert!(
                matches!(done.as_slice(), [Wrote::Skipped(_)]),
                "{tool}: got {done:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "mine, hands off\n",
                "{tool} overwrote an existing file"
            );
        }
    }

    #[test]
    fn writing_twice_creates_then_skips() {
        let tmp = tempfile::tempdir().unwrap();
        let first = write(tmp.path(), &[LlmRules::AgentsMd]).unwrap();
        assert_eq!(first, vec![Wrote::Created("AGENTS.md".into())]);

        let second = write(tmp.path(), &[LlmRules::AgentsMd]).unwrap();
        assert_eq!(second, vec![Wrote::Skipped("AGENTS.md".into())]);
    }

    #[test]
    fn duplicate_tools_write_one_file() {
        let tmp = tempfile::tempdir().unwrap();
        let done = write(
            tmp.path(),
            &[LlmRules::Cursor, LlmRules::Cursor, LlmRules::Cursor],
        )
        .unwrap();
        assert_eq!(done.len(), 1, "got {done:?}");
    }

    #[test]
    fn cursor_gets_the_front_matter_that_makes_it_apply() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &[LlmRules::Cursor]).unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".cursor/rules/encore.mdc")).unwrap();
        assert!(text.starts_with("---\n"), "got {text:?}");
        assert!(text.contains("alwaysApply: true"), "got {text:?}");
        // The body follows the front matter rather than replacing it.
        assert!(text.contains("# Encore"), "got {text:?}");
    }

    #[test]
    fn no_mcp_configuration_is_written() {
        // Point to user-level setup without changing the project's MCP configuration.
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &writing_tools()).unwrap();

        for absent in [".mcp.json", ".cursor/mcp.json", ".vscode/mcp.json"] {
            let path: PathBuf = absent.split('/').collect();
            assert!(!tmp.path().join(&path).exists(), "{absent} was written");
        }
    }

    fn put(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn each_language_is_the_complete_published_file() {
        for &lang in LANGUAGES {
            // Also guards against silently dropping divergent shared guidance.
            assert_eq!(body(&[lang]), source(lang));
        }
    }

    #[test]
    fn empty_app_rules_stay_short_and_point_to_on_demand_help() {
        let tmp = tempfile::tempdir().unwrap();
        for file in write(tmp.path(), &writing_tools()).unwrap() {
            let path = file.path();
            let rules = std::fs::read_to_string(tmp.path().join(path)).unwrap();
            // An empty app includes every language. Even with editor-specific
            // front matter, the always-loaded instructions should fit in 2 KiB.
            assert!(rules.len() <= 2048, "{path}: {} bytes", rules.len());
            for pointer in [
                "npx skills add encoredev/skills",
                "encore mcp",
                "https://encore.dev/docs/ai-integration",
                "docs_search",
                "docs_get",
                "encore-getting-started",
                "https://encore.dev/docs/go",
                "https://encore.dev/docs/ts",
                "https://encore.dev/docs/py",
                "https://encore.dev/docs/rs",
                "encore service new",
            ] {
                assert!(rules.contains(pointer), "{path} missing {pointer}");
            }
        }
    }

    #[test]
    fn a_crlf_checkout_writes_the_same_lf_instructions() {
        // A Windows checkout with core.autocrlf embeds the files with CRLF.
        let crlf: Vec<(Lang, String)> = LANGUAGES
            .iter()
            .map(|&lang| (lang, source(lang).replace('\n', "\r\n")))
            .collect();
        let embedded = |lang: Lang| {
            let (_, text) = crlf.iter().find(|(l, _)| *l == lang).unwrap();
            text.as_str()
        };
        for &lang in LANGUAGES {
            assert!(!source(lang).contains('\r'), "{lang:?}");
            assert_eq!(body_from(&[lang], embedded), source(lang), "{lang:?}");
        }
        assert_eq!(body_from(LANGUAGES, embedded), body(LANGUAGES));
    }

    #[test]
    fn service_languages_take_precedence_over_dependency_manifests() {
        let tmp = tempfile::tempdir().unwrap();
        put(
            tmp.path(),
            "api/encore.service.json",
            r#"{"name":"api","lang":"python"}"#,
        );
        put(tmp.path(), "package.json", "{}");
        write(tmp.path(), &[LlmRules::AgentsMd]).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("AGENTS.md")).unwrap(),
            source(Lang::Python)
        );
    }

    #[test]
    fn mixed_apps_share_the_preamble_and_deduplicate_languages() {
        let tmp = tempfile::tempdir().unwrap();
        for (dir, lang) in [("a", "rust"), ("b", "python"), ("c", "rust")] {
            put(
                tmp.path(),
                &format!("{dir}/encore.service.json"),
                &format!(r#"{{"name":"{dir}","lang":"{lang}"}}"#),
            );
        }
        write(tmp.path(), &[LlmRules::AgentsMd]).unwrap();
        let text = std::fs::read_to_string(tmp.path().join("AGENTS.md")).unwrap();
        assert_eq!(text.matches("# Encore Cloud SDK").count(), 1);
        assert_eq!(text.matches("## Rust\n").count(), 1);
        assert_eq!(text.matches("## Python\n").count(), 1);
        assert!(!text.contains("## Go\n"));
        assert!(!text.contains("## TypeScript\n"));
    }

    #[test]
    fn discovery_ignores_dependencies_generated_files_and_nested_apps() {
        let tmp = tempfile::tempdir().unwrap();
        put(tmp.path(), "api/pyproject.toml", "");
        for dir in [
            "node_modules/pkg",
            "target/pkg",
            ".venv/pkg",
            "ignored",
            "custom-ignored",
            "other-app",
        ] {
            put(
                tmp.path(),
                &format!("{dir}/encore.service.json"),
                "invalid JSON that must not be read",
            );
        }
        put(tmp.path(), ".gitignore", "ignored/\n");
        put(tmp.path(), ".encoreignore", "custom-ignored/\n");
        put(tmp.path(), "other-app/encore.app.json", "{}");
        assert_eq!(detect_languages(tmp.path()).unwrap(), vec![Lang::Python]);
    }

    #[test]
    fn empty_apps_include_all_languages_and_dependency_manifests_infer_languages() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(detect_languages(tmp.path()).unwrap(), LANGUAGES);
        put(tmp.path(), "worker/Cargo.toml", "");
        assert_eq!(detect_languages(tmp.path()).unwrap(), vec![Lang::Rust]);
        put(tmp.path(), "api/go.mod", "");
        assert_eq!(
            detect_languages(tmp.path()).unwrap(),
            vec![Lang::Go, Lang::Rust]
        );
    }

    #[test]
    fn invalid_manifests_fail_before_writes_and_can_be_overridden() {
        for manifest in ["{", r#"{"lang":"unknown"}"#, "{}"] {
            let tmp = tempfile::tempdir().unwrap();
            put(tmp.path(), "encore.service.json", manifest);
            let err = write(tmp.path(), &[LlmRules::AgentsMd]).unwrap_err();
            assert!(err.to_string().contains("encore.service.json"));
            assert!(!tmp.path().join("AGENTS.md").exists());
            write_with(tmp.path(), &[LlmRules::AgentsMd], &[Lang::Rust], false).unwrap();
            assert_eq!(
                std::fs::read_to_string(tmp.path().join("AGENTS.md")).unwrap(),
                source(Lang::Rust)
            );
        }
    }

    #[test]
    fn force_replaces_existing_files_for_every_tool() {
        let tmp = tempfile::tempdir().unwrap();
        for tool in writing_tools() {
            let (relative, expected) = instruction_file(tool, &source(Lang::Python)).unwrap();
            let path = tmp.path().join(&relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "custom instructions").unwrap();
            let done = write_with(tmp.path(), &[tool], &[Lang::Python], true).unwrap();
            assert!(matches!(&done[..], [Wrote::Updated(_)]));
            assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn force_does_not_follow_an_existing_file_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(target.path(), "other file").unwrap();
        std::os::unix::fs::symlink(target.path(), tmp.path().join("AGENTS.md")).unwrap();
        assert!(write_with(tmp.path(), &[LlmRules::AgentsMd], &[Lang::Python], true).is_err());
        assert_eq!(
            std::fs::read_to_string(target.path()).unwrap(),
            "other file"
        );
    }

    #[test]
    fn the_listing_names_every_choice() {
        let listing = listing();
        for &tool in LlmRules::ALL {
            assert!(listing.contains(tool.as_str()), "{listing}");
            assert!(listing.contains(tool.display_name()), "{listing}");
        }
    }
}
