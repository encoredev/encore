//! The guidance and diagnostic operations exposed by this installation of Encore.

use std::path::PathBuf;

use crate::docs;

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
            "docs_get"
                if ["section", "sections", "code"]
                    .iter()
                    .filter(|k| args.contains_key(**k))
                    .count()
                    > 1 =>
            {
                Err("Choose one of section, sections or code".into())
            }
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
            "docs_get" if args.contains_key("section") || args.contains_key("sections") => {
                let ids = if let Some(ids) = args.get("sections") {
                    serde_json::from_value::<Vec<String>>(ids.clone())
                        .map_err(|_| "sections must be an array of section IDs")?
                } else {
                    vec![text(args, "section").ok_or("provide a section from docs_search")?]
                };
                let examples = args
                    .get("examples")
                    .map(|v| v.as_bool().ok_or("examples must be a boolean"))
                    .transpose()?
                    .unwrap_or(false);
                let page = args
                    .get("page")
                    .map(|v| {
                        v.as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .ok_or("page must be a positive integer")
                    })
                    .transpose()?
                    .unwrap_or(1);
                let compact = args
                    .get("compact")
                    .map(|v| v.as_bool().ok_or("compact must be a boolean"))
                    .transpose()?
                    .unwrap_or(false);
                let body = docs::get(&ids, examples, compact, page).await?;
                Ok(section_reply(&ids[0], body))
            }
            "docs_get" => {
                let root = self.checkout.as_ref().map(|c| PathBuf::from(&c.root));
                let langs = text(args, "language")
                    .map(|name| Lang::from_str(&name, false))
                    .transpose()?
                    .into_iter()
                    .collect::<Vec<_>>();
                tokio::task::spawn_blocking(move || {
                    crate::app::llm_rules::guidance(root.as_deref(), &langs)
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
            }
            "docs_search" => {
                let query = text(args, "query").ok_or("provide a search query")?;
                let lang = text(args, "language")
                    .map(|name| Lang::from_str(&name, false))
                    .transpose()?;
                let dir = text(args, "app").map(PathBuf::from);
                Ok(docs::search::run(&query, lang, dir.as_deref())
                    .await?
                    .to_string())
            }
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

// Only a single section can exceed the normal page budget, since the CLI
// keeps fenced examples intact. Link to it instead of splitting the code.
fn section_reply(id: &str, body: String) -> String {
    if body.len() <= MAX_TEXT {
        return body;
    }
    format!(
        "This section exceeds the MCP response limit. Open https://encore.dev/docs/{id} in a browser to read it in full."
    )
}

pub(super) fn tools() -> Vec<Value> {
    let read = json!({"readOnlyHint":true,"openWorldHint":false});
    let string = json!({"type":"string"});
    let wait = json!({"type":"integer","minimum":0,"maximum":300,"description":"Seconds to wait. Use job to poll or cancel work that continues."});
    vec![
        json!({"name":"docs_get","description":"Read one section or pass sections to read several IDs from docs_search together. Use compact to preview several sections, examples for code only or page to continue reading. Omit compact when paging. Alternatively pass an ENC code for a local explanation or only a language for a brief offline overview.","inputSchema":{"type":"object","properties":{"section":string,"sections":{"type":"array","minItems":1,"maxItems":docs::MAX_SECTIONS,"items":string},"examples":{"type":"boolean"},"compact":{"type":"boolean"},"page":{"type":"integer","minimum":1},"code":{"type":"string","pattern":"^ENC[0-9]{4}$"},"language":{"type":"string","enum":["typescript","go","rust","python"]}}},"annotations":{"readOnlyHint":true,"openWorldHint":true}}),
        json!({"name":"docs_search","description":"Search Encore v2 documentation. Pass app for local SDK hints or language to override detection. Pass a result's docs_get arguments to docs_get.","inputSchema":{"type":"object","required":["query"],"properties":{"query":{"type":"string","minLength":1},"language":{"type":"string","enum":["typescript","go","python","rust"]}}},"annotations":{"readOnlyHint":true,"openWorldHint":true}}),
        json!({"name":"components_list","description":"List version-matched Encore components with installation status, active downloads, and whether the app needs them. Optionally select platform or component name prefix.","inputSchema":{"type":"object","properties":{"platform":string,"prefix":string}},"annotations":read}),
        json!({"name":"components_install","description":"Install named Encore components for a target platform or all components needed by the app when names is omitted. Returns a job ID for downloads.","inputSchema":{"type":"object","properties":{"names":{"type":"array","items":string},"platform":string,"wait_seconds":wait}},"annotations":{"readOnlyHint":false,"destructiveHint":false,"openWorldHint":true}}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_doc_examples_link_to_the_section_instead_of_truncating_code() {
        let id = "py/primitives/pubsub#creating-a-topic";
        let exact = "x".repeat(MAX_TEXT);
        assert_eq!(section_reply(id, exact.clone()), exact);
        let large = format!("```py\n{}\n```", "å".repeat(MAX_TEXT / 2));
        let reply = section_reply(id, large);
        assert!(reply.len() <= MAX_TEXT);
        assert!(reply.contains(&format!("https://encore.dev/docs/{id}")));
        assert!(!reply.contains("```"));
    }
}
