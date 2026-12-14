//! Ranked sections from the public index maintained by the Encore documentation site.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{MAX_TEXT, pretty, text};

const ENDPOINT: &str = "https://r7dahi8gel-dsn.algolia.net/1/indexes/encore_docs_v2/query";
// Public search-only credential also distributed with the v1 CLI.
const PUBLIC_SEARCH_KEY: &str = "85bf0533142cccdbbc6b9deb92b19fdf";

pub(super) fn tool() -> Value {
    json!({
        "name":"docs_search",
        "description":"Search the published Encore documentation for v2. Returns ranked matching sections with excerpts and links. Language filters include shared guidance. If the published index is missing, searches the installed SDK guides and diagnostic explanations and returns docs_get arguments.",
        "inputSchema":{"type":"object","required":["query"],"properties":{
            "query":{"type":"string","minLength":1},
            "language":{"type":"string","enum":["typescript","go","python","rust"]}
        }},
        "annotations":{"readOnlyHint":true,"openWorldHint":true}
    })
}

pub(super) async fn run(args: &Map<String, Value>) -> Result<String, String> {
    let query = text(args, "query").ok_or("provide a search query")?;
    let query = query.trim();
    if query.is_empty() {
        return Err("provide a non-empty search query".into());
    }
    let lang = match text(args, "language").as_deref() {
        None => None,
        Some("typescript") => Some("ts"),
        Some("go") => Some("go"),
        Some("python") => Some("py"),
        Some("rust") => Some("rs"),
        Some(other) => return Err(format!("unknown documentation language {other:?}")),
    };
    search(ENDPOINT, query, lang).await
}

#[derive(Deserialize)]
struct SearchResponse {
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    #[serde(default)]
    versions: Vec<String>,
    lang: String,
    path: String,
    #[serde(rename = "sectionHeadingID")]
    heading: Option<String>,
    page_title: String,
    section_title: String,
    plaintext_content: String,
}

async fn search(endpoint: &str, query: &str, lang: Option<&str>) -> Result<String, String> {
    let mut filters = vec![vec!["versions:v2".to_owned()]];
    if let Some(lang) = lang {
        filters.push(vec![format!("lang:{lang}"), "lang:all".into()]);
    }
    let client = encore_platform::tls::http_client()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let request = json!({
        "query": query,
        "facetFilters": filters,
        "hitsPerPage": 10,
        "attributesToRetrieve": ["versions","lang","path","sectionHeadingID","pageTitle","sectionTitle","plaintextContent"],
        "attributesToHighlight": []
    });
    let response = client
        .post(endpoint)
        .header("X-Algolia-Application-Id", "R7DAHI8GEL")
        .header("X-Algolia-API-Key", PUBLIC_SEARCH_KEY)
        .json(&request)
        .send()
        .await
        .map_err(|e| format!("search Encore documentation: {e}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return installed_results(query, lang);
    }
    let response: SearchResponse = response
        .error_for_status()
        .map_err(|e| format!("search Encore documentation: {e}"))?
        .json()
        .await
        .map_err(|e| format!("read documentation search results: {e}"))?;
    let mut results = Vec::new();
    for hit in response.hits {
        if hit.versions != ["v2"] || lang.is_some_and(|l| hit.lang != l && hit.lang != "all") {
            continue;
        }
        let Ok(mut url) = url::Url::parse(&format!("https://encore.dev{}", hit.path)) else {
            continue;
        };
        let path = url.path();
        if url.origin().ascii_serialization() != "https://encore.dev"
            || !(path == "/docs" || path.starts_with("/docs/"))
            || path == "/docs/v1"
            || path.starts_with("/docs/v1/")
        {
            continue;
        }
        url.set_fragment(hit.heading.as_deref());
        results.push(json!({
            "title":hit.page_title,"section":hit.section_title,"url":url.as_str(),"language":hit.lang,
            "excerpt":hit.plaintext_content.chars().take(1000).collect::<String>()
        }));
    }
    Ok(render_results(results, "published"))
}

/// Search passages the CLI can actually return with docs_get. Keep the
/// published index authoritative when it exists, even for an empty result.
fn installed_results(query: &str, language: Option<&str>) -> Result<String, String> {
    use crate::service::Lang;
    use encore_parser::ir::{ErrorCode, Lang as ParserLang};
    let languages = [
        ("ts", "typescript", Lang::Typescript, ParserLang::TypeScript),
        ("go", "go", Lang::Go, ParserLang::Go),
        ("py", "python", Lang::Python, ParserLang::Python),
        ("rs", "rust", Lang::Rust, ParserLang::Rust),
    ];
    let selected: Vec<_> = languages
        .iter()
        .filter(|(short, ..)| language.is_none_or(|l| *short == l))
        .collect();
    let terms = query.to_lowercase();
    let terms: Vec<_> = terms.split_whitespace().collect();
    let mut ranked = Vec::new();
    let mut add = |title: &str, passage: &str, lang: &str, get: Value| {
        let Some(score) = passage_score(&terms, title, passage) else {
            return;
        };
        let hit = json!({
            "title": title,
            "language": lang,
            "excerpt": passage.chars().take(1000).collect::<String>(),
            "docs_get": get,
        });
        ranked.push((score, hit));
    };
    let guides = std::iter::once(("all", None)).chain(
        selected
            .iter()
            .map(|(_, name, lang, _)| (*name, Some(*lang))),
    );
    for (name, lang) in guides {
        let source = super::guide_source(lang);
        let (heading, parts) = super::passages(&source);
        let mut title = heading.strip_prefix("## ").unwrap_or("Encore v2").trim();
        for (topics, body) in parts {
            let mut names = topics.split_whitespace();
            let first = names.next().unwrap();
            let topic = names.find(|name| terms.contains(name)).unwrap_or(first);
            let mut get = json!({"topic":topic});
            if lang.is_some() {
                get["language"] = json!(name);
            } else if let [only] = selected.as_slice() {
                get["language"] = json!(only.1);
            }
            for paragraph in body.split("\n\n") {
                let paragraph = paragraph.trim_end();
                if let Some(heading) = paragraph
                    .strip_prefix("## ")
                    .or_else(|| paragraph.strip_prefix("### "))
                {
                    title = heading.trim();
                } else if !paragraph.is_empty() {
                    add(title, paragraph, name, get.clone());
                }
            }
        }
    }
    for &code in ErrorCode::ALL {
        let title = format!("{} · {}", code.as_str(), code.title());
        let mut common = false;
        for (_, name, _, parser) in &selected {
            if !code.langs().contains(parser) {
                continue;
            }
            let get = json!({"code":code.as_str(),"language":name});
            if !common {
                add(&title, code.common_explanation(), name, get.clone());
                common = true;
            }
            if let Some(extra) = code.lang_explanation(*parser) {
                add(&title, extra, name, get);
            }
        }
    }
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let results = ranked.into_iter().map(|(_, hit)| hit).take(10).collect();
    Ok(render_results(results, "installed"))
}

fn passage_score(terms: &[&str], title: &str, passage: &str) -> Option<(usize, usize)> {
    let heading = title.to_lowercase();
    let body = passage.to_lowercase();
    if !terms
        .iter()
        .all(|term| heading.contains(term) || body.contains(term))
    {
        return None;
    }
    let title_matches = terms.iter().filter(|term| heading.contains(**term)).count();
    let body_matches: usize = terms.iter().map(|term| body.matches(term).count()).sum();
    Some((title_matches, body_matches))
}

fn render_results(mut results: Vec<Value>, source: &str) -> String {
    let mut truncated = false;
    loop {
        let mut response = json!({"version":"v2", "source":source, "results":results});
        if truncated {
            response["truncated"] = json!(true);
        }
        let output = pretty(&response);
        if output.len() <= MAX_TEXT {
            return output;
        }
        results.pop();
        truncated = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};

    #[tokio::test]
    async fn missing_index_searches_installed_guidance_and_diagnostics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route("/", post(|| async { axum::http::StatusCode::NOT_FOUND }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = format!("http://{addr}/");
        for (q, lang) in [
            ("redis", Some("rs")),
            ("ENC0053", None),
            ("unknownxyz", None),
        ] {
            let answer: Value =
                serde_json::from_str(&search(&endpoint, q, lang).await.unwrap()).unwrap();
            assert_eq!(answer["source"], "installed");
            let hits = answer["results"].as_array().unwrap();
            assert_eq!(hits.is_empty(), q == "unknownxyz");
            assert!(hits.iter().all(|hit| hit["docs_get"].is_object()));
            if q == "redis" {
                assert!(
                    hits.iter()
                        .all(|h| matches!(h["language"].as_str(), Some("rust" | "all")))
                );
            }
            if q == "ENC0053" {
                assert_eq!(hits[0]["docs_get"]["code"], "ENC0053");
            }
        }
        server.abort();
    }

    #[test]
    fn installed_hits_link_to_the_matching_topic_and_language() {
        for (query, topic) in [("CACHE.string", "redis"), ("idempotent", "pubsub")] {
            let answer: Value =
                serde_json::from_str(&installed_results(query, Some("rs")).unwrap()).unwrap();
            let hit = answer["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|hit| hit["docs_get"]["topic"] == topic)
                .unwrap();
            assert_eq!(hit["docs_get"]["language"], "rust");
            let guide = super::super::sdk_guide(&[crate::service::Lang::Rust], Some(topic));
            assert!(guide.contains(hit["excerpt"].as_str().unwrap()));
        }
    }

    #[test]
    fn installed_framework_sections_retain_their_language() {
        for (short, name, query) in [
            ("go", "go", "framework.encore.dev/v2/api"),
            ("ts", "typescript", "@encore.dev/framework"),
        ] {
            let result: Value =
                serde_json::from_str(&installed_results(query, Some(short)).unwrap()).unwrap();
            assert!(
                result["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|hit| hit["title"] == "Encore API Framework"
                        && hit["language"] == name
                        && hit["docs_get"]["language"] == name)
            );
        }
    }

    #[test]
    fn installed_search_scores_body_relevance_for_hits_with_the_same_title() {
        let terms = ["service", "manifest"];
        let single = passage_score(&terms, "Configuration", "See the service manifest.").unwrap();
        let repeated = passage_score(
            &terms,
            "Configuration",
            "A service manifest overrides the app manifest.",
        )
        .unwrap();
        assert!(repeated > single);
        assert!(passage_score(&terms, "Configuration", "See the manifest.").is_none());
    }

    #[test]
    fn oversized_search_keeps_the_highest_ranked_whole_hits() {
        let rows: Vec<_> = (0..10)
            .map(|rank| json!({"rank": rank, "excerpt": "🦀".repeat(1000)}))
            .collect();
        let output = render_results(rows.clone(), "published");
        assert!(output.len() <= MAX_TEXT);
        let response: Value = serde_json::from_str(&output).unwrap();
        let shown = response["results"].as_array().unwrap();
        assert!(!shown.is_empty() && shown.len() < rows.len());
        assert_eq!(shown[..], rows[..shown.len()]);
        assert_eq!(response["truncated"], true);
    }

    #[tokio::test]
    async fn filters_the_public_index_and_returns_only_versioned_sections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn respond(Json(request): Json<Value>) -> Json<Value> {
            assert_eq!(request["query"], "SQL pools");
            assert_eq!(
                request["facetFilters"],
                json!([["versions:v2"], ["lang:go", "lang:all"]])
            );
            let mut hits = vec![];
            for (lang, versions, path) in [
                ("go", json!(["v2"]), "/docs/databases"),
                ("go", json!(["v2"]), "/docs/v1/databases"),
                ("go", json!(["v2"]), "/docs/v1"),
                ("go", json!(["v2"]), "/docs/go/../v1/sql"),
                ("go", json!(["v2"]), ".example.org/docs"),
                ("all", json!(["v1", "v2"]), "/docs/mixed-record"),
                ("all", json!(["v2"]), "/docs"),
                ("ts", json!(["v2"]), "/docs/ts"),
                ("go", json!(["v1"]), "/docs/v1/databases"),
                ("go", Value::Null, "/docs/databases"),
            ] {
                let mut hit = json!({
                    "pageTitle":"SQL", "sectionTitle":"Pools", "sectionHeadingID":"pools",
                    "lang":lang, "path":path, "plaintextContent":"Configure the pool size."
                });
                if !versions.is_null() {
                    hit["versions"] = versions;
                }
                hits.push(hit);
            }
            Json(json!({"hits": hits}))
        }
        let routes = Router::new().route("/1/indexes/encore_docs_v2/query", post(respond));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let result = search(
            &format!("http://{addr}/1/indexes/encore_docs_v2/query"),
            "SQL pools",
            Some("go"),
        )
        .await
        .unwrap();
        server.abort();
        let result: Value = serde_json::from_str(&result).unwrap();
        let rows = result["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["url"], "https://encore.dev/docs/databases#pools");
        assert_eq!(rows[0]["language"], "go");
        assert_eq!(rows[1]["language"], "all");
    }
}
