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
                    &sdk_guide(&langs),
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

/// Keep full examples available to docs_get and the installed search index
/// without loading them into every project's agent instructions.
fn sdk_guide(languages: &[Lang]) -> String {
    let mut guide = include_str!("developer/guides/common.md").to_owned();
    for lang in languages {
        guide.push('\n');
        guide.push_str(match lang {
            Lang::Go => include_str!("developer/guides/go.md"),
            Lang::Typescript => include_str!("developer/guides/ts.md"),
            Lang::Python => include_str!("developer/guides/py.md"),
            Lang::Rust => include_str!("developer/guides/rs.md"),
        });
    }
    guide.replace("\r\n", "\n")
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
        json!({"name":"docs_get","description":"Read the SDK guidance bundled with the installed Encore v2 CLI. Optionally select a language or pass app to detect its languages. Pass an exact ENC diagnostic code for its explanation and any example for the selected language (default TypeScript).","inputSchema":{"type":"object","properties":{"code":{"type":"string","pattern":"^ENC[0-9]{4}$"},"language":{"type":"string","enum":["typescript","go","rust","python"]}}},"annotations":read}),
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
    fn oversized_guidance_points_to_complete_language_guides() {
        let combined = sdk_guide(Lang::value_variants());
        let response = guide_response(LONG_VERSION, &combined, Lang::value_variants().len());
        assert!(response.contains("one language at a time"));
        for &lang in Lang::value_variants() {
            let guide = sdk_guide(&[lang]);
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
