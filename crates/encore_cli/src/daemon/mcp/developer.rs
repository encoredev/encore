//! The guidance and diagnostic operations exposed by this installation of Encore.

use std::path::PathBuf;

mod search;

use clap::ValueEnum;
use serde_json::{Map, Value, json};

use super::{MAX_TEXT, Tools, pretty, said, text};
use crate::service::Lang;

impl Tools {
    pub(super) async fn developer_tool(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        match name {
            "docs_get" if args.contains_key("code") => {
                if args.contains_key("topic") {
                    return Err("provide either a topic or an ENC code".into());
                }
                let code = text(args, "code").ok_or("provide the ENC error code")?;
                let code = encore_parser::ir::ErrorCode::from_code(&code)
                    .ok_or_else(|| format!("unknown error code {code:?}"))?;
                let language = text(args, "language").unwrap_or_else(|| "typescript".into());
                let lang = match Lang::from_str(&language, false)? {
                    Lang::Typescript => encore_parser::ir::Lang::TypeScript,
                    Lang::Go => encore_parser::ir::Lang::Go,
                    Lang::Rust => encore_parser::ir::Lang::Rust,
                    Lang::Python => encore_parser::ir::Lang::Python,
                };
                Ok(encore_parser::render::explain_markdown(code, lang))
            }
            "docs_get" => {
                let topic = guide_topic(args)?;
                let root = self.checkout.as_ref().map(|c| PathBuf::from(&c.root));
                let langs = text(args, "language")
                    .map(|name| Lang::from_str(&name, false))
                    .transpose()?
                    .into_iter()
                    .collect::<Vec<_>>();
                let langs = tokio::task::spawn_blocking(move || {
                    crate::app::llm_rules::covered(root.as_deref(), &langs)
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
                Ok(guide_response(
                    &crate::version::VERSION,
                    &sdk_guide(&langs, topic),
                    langs.len(),
                ))
            }
            "docs_search" => search::run(args).await,
            "components_list" => {
                let root = PathBuf::from(self.app_root()?);
                let result = self
                    .api
                    .list_components(encore_daemon_api::ListComponentsRequest {
                        prefix: text(args, "prefix").unwrap_or_default(),
                        platform: text(args, "platform").unwrap_or_default(),
                        workspace: crate::daemon::api::workspace_at(&root),
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?;
                Ok(pretty(
                    &serde_json::to_value(result).map_err(|e| e.to_string())?,
                ))
            }
            "components_install" => {
                let mut argv = vec!["component".into(), "add".into()];
                if let Some(platform) = text(args, "platform") {
                    argv.push(format!("--platform={platform}"));
                }
                if let Some(names) = args.get("names") {
                    let names: Vec<String> =
                        serde_json::from_value(names.clone()).map_err(|e| e.to_string())?;
                    argv.push("--".into());
                    argv.extend(names);
                }
                self.cli_job("install", argv, args).await
            }
            _ => unreachable!("registered developer tool"),
        }
    }
}

// Use the suffix of the matching encoredev/skills skill. Only advertise
// topics for which the installed CLI has its own offline reference.
const TOPICS: &[&str] = &[
    "api",
    "auth",
    "bucket",
    "clickhouse",
    "config",
    "cron",
    "database",
    "frontend",
    "gateway",
    "observability",
    "pubsub",
    "redis",
    "run",
    "secret",
    "service",
    "testing",
    "worker",
];

fn guide_topic(args: &Map<String, Value>) -> Result<Option<&str>, String> {
    match args.get("topic") {
        None => Ok(None),
        Some(Value::String(topic)) if TOPICS.contains(&topic.as_str()) => Ok(Some(topic)),
        Some(_) => Err(format!(
            "choose a documentation topic: {}",
            TOPICS.join(", ")
        )),
    }
}

fn guide_source(lang: Option<Lang>) -> String {
    match lang {
        None => include_str!("developer/guides/common.md"),
        Some(Lang::Go) => include_str!("developer/guides/go.md"),
        Some(Lang::Typescript) => include_str!("developer/guides/ts.md"),
        Some(Lang::Python) => include_str!("developer/guides/py.md"),
        Some(Lang::Rust) => include_str!("developer/guides/rs.md"),
    }
    .replace("\r\n", "\n")
}

/// The language heading, then (space-separated topics, Markdown) pairs.
/// A passage can serve several tasks, down to one row of a resource table.
fn passages(source: &str) -> (&str, impl Iterator<Item = (&str, &str)>) {
    let mut parts = source.split("<!-- topics: ");
    let heading = parts.next().unwrap();
    (
        heading,
        parts.map(|part| part.split_once(" -->\n").expect("closed SDK topic marker")),
    )
}

fn sdk_guide(languages: &[Lang], topic: Option<&str>) -> String {
    let mut guide = String::new();
    for lang in std::iter::once(None).chain(languages.iter().copied().map(Some)) {
        let source = guide_source(lang);
        let (heading, parts) = passages(&source);
        let mut section = String::new();
        for (topics, body) in parts {
            if let Some(topic) = topic {
                if !topics.split_whitespace().any(|name| name == topic) {
                    continue;
                }
                // Restore paragraph breaks across skipped passages, keeping
                // a selected table row directly under its column headings.
                if !section.is_empty() && !body.starts_with('|') {
                    section.truncate(section.trim_end().len());
                    section.push_str("\n\n");
                }
            }
            section.push_str(body);
        }
        if !section.is_empty() {
            if !guide.is_empty() {
                guide.push('\n');
            }
            guide.push_str(heading);
            guide.push_str(&section);
        }
    }
    guide
}

/// `docs_get`'s answer: `guide`, covering `languages` languages, under the
/// CLI's `version`.
///
/// Only the guide counts against [`MAX_TEXT`], so whether it fits does not
/// depend on how long the release's version string is; the header adds a few
/// dozen bytes. A guide for several languages that does not fit is replaced by
/// advice to ask for one at a time. A single language's guide is answered
/// whole: `oversized_guidance_points_to_complete_language_guides` keeps each
/// one within the limit.
fn guide_response(version: &str, guide: &str, languages: usize) -> String {
    if guide.len() > MAX_TEXT && languages > 1 {
        return format!(
            "Encore {version}\n\nThe combined SDK guidance exceeds the response limit. Call docs_get with one language at a time (go, typescript, python, or rust)."
        );
    }
    format!("Encore {version}\n\n{guide}")
}

pub(super) fn tools() -> Vec<Value> {
    let read = json!({"readOnlyHint":true,"openWorldHint":false});
    let string = json!({"type":"string"});
    let wait = json!({"type":"integer","minimum":0,"maximum":300,"description":"Seconds to wait. Use job to poll or cancel work that continues."});
    vec![
        json!({
            "name":"docs_get",
            "description":"For task instructions prefer the installed encore-<topic> skill and its language reference. For an offline SDK lookup matching this Encore v2 CLI, pass topic (e.g. database for Postgres) and language, or app to detect languages. Omit topic for the full guide. For a diagnostic pass an exact ENC code instead of topic (default TypeScript).",
            "inputSchema":{"type":"object","properties":{
                "topic":{"type":"string","enum":TOPICS},
                "code":{"type":"string","pattern":"^ENC[0-9]{4}$"},
                "language":{"type":"string","enum":["typescript","go","rust","python"]}
            }},
            "annotations":read
        }),
        search::tool(),
        json!({"name":"components_list","description":"List version-matched Encore components with installation status, active downloads, and whether the app needs them. Optionally select platform or component name prefix.","inputSchema":{"type":"object","properties":{"platform":string,"prefix":string}},"annotations":read}),
        json!({"name":"components_install","description":"Install named Encore components for a target platform or all components needed by the app when names is omitted. Returns a job ID for downloads.","inputSchema":{"type":"object","properties":{"names":{"type":"array","items":string},"platform":string,"wait_seconds":wait}},"annotations":{"readOnlyHint":false,"destructiveHint":false,"openWorldHint":true}}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A longer version string than any release has: a nightly with a build ID.
    const LONG_VERSION: &str = "2.0.10-nightly.20261210.1234";

    #[test]
    fn every_topic_has_a_focused_reference() {
        for lang in std::iter::once(None).chain(Lang::value_variants().iter().copied().map(Some)) {
            let source = guide_source(lang);
            for (topics, body) in passages(&source).1 {
                assert!(!topics.is_empty() && !body.trim().is_empty());
                for name in topics.split_whitespace() {
                    assert!(TOPICS.contains(&name), "unknown topic {name}");
                }
            }
        }
        for &topic in TOPICS {
            for &lang in Lang::value_variants() {
                let guide = sdk_guide(&[lang], Some(topic));
                assert!(
                    !guide.is_empty() && !guide.contains("<!--"),
                    "{topic} {lang:?}"
                );
                assert!(guide.len() < MAX_TEXT / 2, "{topic} {lang:?}");
                if !matches!(topic, "run" | "frontend") {
                    let source = guide_source(Some(lang));
                    assert!(guide.contains(passages(&source).0), "{topic} {lang:?}");
                }
            }
            assert!(sdk_guide(Lang::value_variants(), Some(topic)).len() <= MAX_TEXT);
        }
    }

    #[test]
    fn a_topic_selects_shared_rules_and_only_its_own_table_rows() {
        let guide = sdk_guide(&[Lang::Typescript], Some("redis"));
        assert!(guide.contains("module/package scope"));
        assert!(guide.contains("|---|---|---|\n| `Database` / `storage/redis`"));
        assert!(guide.contains("cache.string.get(key).text()"));
        assert!(!guide.contains("CronJob"));
        assert!(!guide.contains("## Frontends"));
        let frontend = sdk_guide(Lang::value_variants(), Some("frontend"));
        assert!(frontend.contains("encore.frontend.json"));
        assert!(!frontend.contains("## Go"));
    }

    #[test]
    fn oversized_guidance_points_to_complete_language_guides() {
        let combined = sdk_guide(Lang::value_variants(), None);
        let response = guide_response(LONG_VERSION, &combined, Lang::value_variants().len());
        assert!(response.contains("one language at a time"));
        for &lang in Lang::value_variants() {
            let guide = sdk_guide(&[lang], None);
            // A guide over the limit is a bug in the guide, not something
            // docs_get can work around: trim the SDK guide.
            assert!(
                guide.len() <= MAX_TEXT,
                "the {lang:?} guide is {} bytes, over docs_get's limit of {MAX_TEXT}",
                guide.len()
            );
            let response = guide_response(LONG_VERSION, &guide, 1);
            assert_eq!(response, format!("Encore {LONG_VERSION}\n\n{guide}"));
        }
    }

    #[test]
    fn only_a_guide_for_several_languages_is_refused() {
        let fits = "x".repeat(MAX_TEXT);
        for version in ["2.0.6", "2.0.6-dev", LONG_VERSION] {
            assert!(guide_response(version, &fits, 4).ends_with(&fits));
        }
        let over = "x".repeat(MAX_TEXT + 1);
        assert!(guide_response(LONG_VERSION, &over, 1).ends_with(&over));
        assert!(guide_response(LONG_VERSION, &over, 2).contains("one language at a time"));
    }
}
