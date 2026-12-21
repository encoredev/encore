//! Ranked sections from the public index maintained by the Encore documentation site.

use std::time::Duration;

use crate::service::Lang;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{project::Project, rank, valid_section};

const ENDPOINT: &str = "https://r7dahi8gel-dsn.algolia.net/1/indexes";
const INDEX: &str = "encore_docs_v2_cli";
const SITE_INDEX: &str = "encore_docs_v2";
// Public search-only credential also distributed with the v1 CLI.
const PUBLIC_SEARCH_KEY: &str = "85bf0533142cccdbbc6b9deb92b19fdf";

pub(crate) async fn run(
    query: &str,
    language: Option<Lang>,
    dir: Option<&std::path::Path>,
) -> Result<Value, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("provide a non-empty search query".into());
    }
    let dir = dir.map(std::path::Path::to_path_buf);
    let mut hints = tokio::task::spawn_blocking(move || {
        dir.as_deref().map(Project::detect).unwrap_or_default()
    })
    .await
    .map_err(|e| e.to_string())?;
    if language.is_some() && language != hints.lang {
        hints.packages.clear();
    }
    let lang = language.or(hints.lang).map(|lang| match lang {
        Lang::Typescript => "ts",
        Lang::Go => "go",
        Lang::Python => "py",
        Lang::Rust => "rs",
    });
    let index = match std::env::var("ENCORE_DOCS_EVAL_INDEX") {
        Ok(index) if index == "encore_docs_v2_cli_staging" => index,
        Ok(index)
            if index
                .strip_prefix("encore_docs_v2_eval_")
                .is_some_and(|id| {
                    (6..=32).contains(&id.len())
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                }) =>
        {
            index
        }
        Ok(_) => return Err("Invalid ENCORE_DOCS_EVAL_INDEX".into()),
        Err(_) => INDEX.to_owned(),
    };
    search(ENDPOINT, &index, query, lang, &hints.packages).await
}

#[derive(Deserialize)]
struct SearchResponse {
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Hit {
    #[serde(default)]
    pub(super) versions: Vec<String>,
    pub(super) lang: String,
    pub(super) path: String,
    #[serde(rename = "sectionHeadingID")]
    pub(super) heading: Option<String>,
    pub(super) page_title: String,
    pub(super) section_title: String,
    pub(super) plaintext_content: String,
    #[serde(default)]
    pub(super) page_subtitle: String,
    #[serde(default)]
    pub(super) resource: String,
    #[serde(default)]
    pub(super) topics: Vec<String>,
    #[serde(default)]
    pub(super) symbols: Vec<String>,
    // Only a member's own reference record has a qualified symbol. The
    // plural field also includes incidental mentions in guides and examples.
    pub(super) symbol: Option<String>,
    #[serde(default)]
    pub(super) frameworks: Vec<String>,
    #[serde(default)]
    pub(super) has_code_example: bool,
    #[serde(default)]
    pub(super) example: Option<String>,
    #[serde(default)]
    pub(super) kind: String,
}

fn member_name(query: &str) -> Option<&str> {
    let name = query.trim_matches('`');
    let name = name.strip_suffix("()").unwrap_or(name);
    let (owner, member) = name.split_once("::").or_else(|| name.split_once('.'))?;
    [owner, member]
        .iter()
        .all(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$'))
        })
        .then_some(name)
}

// Algolia matches optional words throughout the document. Common English
// words can crowd out guides before the local ranker sees the candidates.
fn search_text(query: &str) -> String {
    let words = query
        .split_whitespace()
        .filter(|word| {
            !matches!(
                word.to_ascii_lowercase().as_str(),
                "in" | "a"
                    | "to"
                    | "the"
                    | "is"
                    | "how"
                    | "on"
                    | "and"
                    | "with"
                    | "at"
                    | "an"
                    | "by"
                    | "of"
                    | "my"
                    | "for"
                    | "from"
                    | "i"
                    | "do"
                    | "can"
                    | "using"
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    if words.is_empty() {
        query.to_owned()
    } else {
        words
    }
}

// Algolia's multi-query endpoint takes a URL-encoded parameter string per
// search. Arrays inside that string use JSON, including nested facet filters.
fn encoded_query(index: &str, params: &Value) -> Value {
    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in params.as_object().expect("query parameters") {
        if let Some(s) = value.as_str() {
            encoded.append_pair(name, s);
        } else {
            encoded.append_pair(name, &value.to_string());
        }
    }
    json!({"indexName": index, "params": encoded.finish()})
}

#[derive(Deserialize)]
struct Batch {
    results: [SearchResponse; 2],
}

async fn search(
    endpoint: &str,
    index: &str,
    query: &str,
    lang: Option<&str>,
    packages: &[&str],
) -> Result<Value, String> {
    let mut filters = vec![vec!["versions:v2".to_owned()]];
    if let Some(lang) = lang {
        filters.push(vec![format!("lang:{lang}"), "lang:all".into()]);
    }
    let client = encore_platform::tls::http_client()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let member = member_name(query);
    let text = member
        .map(str::to_owned)
        .unwrap_or_else(|| search_text(query));
    let mut general = json!({
        "query": text,
        "facetFilters": filters,
        // The parent already contains the full text. Don't let thousands
        // of member records crowd out guides before local ranking.
        "tagFilters": ["-sdk_member"],
        // Keep separate sections of the same page until after local ranking.
        "distinct": false,
        "hitsPerPage": 60,
        "optionalWords": text.split_whitespace().collect::<Vec<_>>(),
        "attributesToRetrieve": ["versions","lang","path","sectionHeadingID","pageTitle","sectionTitle","plaintextContent","pageSubtitle","kind","resource","topics","symbol","symbols","frameworks","hasCodeExample","example"],
        "attributesToHighlight": []
    });
    if let Some(lang) = lang {
        general["optionalFilters"] = json!([format!("lang:{lang}")]);
    }
    let mut focused = general.clone();
    focused["hitsPerPage"] = json!(20);
    if member.is_some() {
        // Reuse the second pass for declarations instead of guide metadata.
        focused["restrictSearchableAttributes"] = json!(["sectionTitle"]);
        focused["tagFilters"] = json!(["sdk_member"]);
        focused["optionalWords"] = json!([]);
    } else {
        focused["restrictSearchableAttributes"] = json!(["resource", "frameworks", "topics"]);
        let lower = text.to_lowercase();
        let terms = rank::terms(&lower);
        let resources = rank::resources(&terms);
        if !resources.is_empty() {
            // Search headings as well as resource tags. A long free-text query
            // can otherwise crowd an entire guide out of both candidate sets.
            let topic = rank::guide_query(&resources, &terms);
            focused["restrictSearchableAttributes"] = json!(["resource", "sectionTitle"]);
            focused["queryType"] = json!("prefixAll");
            focused["optionalWords"] = json!(topic.split_whitespace().collect::<Vec<_>>());
            focused["query"] = json!(topic);
        } else if terms.contains(&"bucket") && !terms.contains(&"storage") {
            // The metadata calls buckets "Object Storage".
            let topic = format!("{text} object storage");
            focused["optionalWords"] = json!(topic.split_whitespace().collect::<Vec<_>>());
            focused["query"] = json!(topic);
        }
    }
    let batch =
        json!({"requests":[encoded_query(index, &general), encoded_query(index, &focused)]});
    let post = |path: &str, request: &Value| {
        client
            .post(format!("{endpoint}/{path}"))
            .header("X-Algolia-Application-Id", "R7DAHI8GEL")
            .header("X-Algolia-API-Key", PUBLIC_SEARCH_KEY)
            .json(request)
            .send()
    };
    let trial = index != INDEX;
    let err = |e| format!("search Encore documentation: {e}");
    let response = post("*/queries", &batch).await.map_err(err)?;
    // Older deployments have only the website index. It doesn't support the
    // extra fields, so retry the original query there without the second pass.
    // Evaluation indexes must fail visibly instead of measuring a fallback.
    let hits = match response.status() {
        status @ (reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::BAD_REQUEST) if !trial => {
            if status == reqwest::StatusCode::BAD_REQUEST {
                let error: Value = response.json().await.map_err(err)?;
                if !error["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("restrictSearchableAttributes"))
                {
                    return Err("search Encore documentation: invalid request (400)".into());
                }
            }
            general["query"] = json!(query);
            general["optionalWords"] = json!(query.split_whitespace().collect::<Vec<_>>());
            let site = post(&format!("{SITE_INDEX}/query"), &general)
                .await
                .map_err(err)?;
            if site.status() == reqwest::StatusCode::NOT_FOUND {
                return installed_results(query, lang);
            }
            site.error_for_status()
                .map_err(err)?
                .json::<SearchResponse>()
                .await
                .map_err(err)?
                .hits
        }
        _ => {
            let Batch {
                results: [mut first, second],
            } = response
                .error_for_status()
                .map_err(err)?
                .json()
                .await
                .map_err(err)?;
            first.hits.extend(second.hits);
            first.hits
        }
    };
    // Score against the user's full query, then deduplicate by exact section.
    Ok(ranked(
        hits,
        query,
        lang,
        packages,
        if trial { "evaluation" } else { "published" },
    ))
}

fn ranked(
    mut hits: Vec<Hit>,
    query: &str,
    lang: Option<&str>,
    packages: &[&str],
    source: &str,
) -> Value {
    hits.retain(|h| h.versions == ["v2"] && lang.is_none_or(|l| h.lang == l || h.lang == "all"));
    // Keep Algolia's order for ties. Terms in the page title and a matching
    // SDK example are stronger signals than incidental mentions in prose.
    let lower = query.to_lowercase();
    let mut terms = rank::terms(&lower);
    let member = member_name(query);
    let mut resources = if member.is_none() {
        rank::resources(&terms)
    } else {
        Vec::new()
    };
    if resources.contains(&"databases") && !terms.contains(&"database") {
        terms.push("database");
    }
    let mut hits = hits
        .into_iter()
        .filter_map(|h| {
            // Topic queries already see the complete parent section. Keep
            // member records for direct lookups, ahead of any text match.
            let priority = if let Some(symbol) = h.symbol.as_deref() {
                let name = member?;
                if !name.eq_ignore_ascii_case(symbol) {
                    return None;
                }
                (true, name == symbol, 0)
            } else {
                (
                    false,
                    false,
                    h.score(&terms, lang, packages, !resources.is_empty())?,
                )
            };
            Some((priority, h))
        })
        .collect::<Vec<_>>();
    hits.sort_by_key(|(score, hit)| {
        let requested =
            !resources.is_empty() && hit.primitive().is_some_and(|r| resources.contains(&r));
        std::cmp::Reverse((requested, *score))
    });
    // Put the best section from each requested guide first. Break ties with
    // the existing order and fill any remaining slots from those guides.
    if !resources.is_empty() {
        let mut next = 0;
        for i in 0..hits.len() {
            if resources.is_empty() || next == 3 {
                break;
            }
            if let Some(name) = hits[i].1.primitive()
                && let Some(pos) = resources.iter().position(|&resource| resource == name)
            {
                resources.swap_remove(pos);
                hits[next..=i].rotate_right(1);
                next += 1;
            }
        }
    }
    let mut results = Vec::new();
    for (_, hit) in hits {
        let Some(id) = hit
            .path
            .strip_prefix("/docs/")
            .filter(|p| !p.is_empty())
            .or_else(|| (hit.path == "/docs").then_some("index"))
        else {
            continue;
        };
        let section = match hit.heading.as_deref() {
            Some(heading) if !heading.is_empty() => format!("{id}#{heading}"),
            _ => id.to_owned(),
        };
        if !valid_section(&section)
            || results
                .iter()
                .any(|r: &Value| r["docs_get"]["section"] == section)
        {
            continue;
        }
        let url = format!(
            "https://encore.dev{}{}",
            hit.path,
            hit.heading
                .as_ref()
                .map_or(String::new(), |v| format!("#{v}"))
        );
        results.push(json!({
            "title":hit.page_title,"section":hit.section_title,"url":url,"language":hit.lang,
            "excerpt":hit.excerpt(&terms),
            "docs_get":{"section":section}
        }));
        if results.len() == 3 {
            break;
        }
    }
    json!({"version":"v2","source":source,"results":results})
}

/// Search passages the CLI can actually return with docs_get. Keep the
/// published index authoritative when it exists, even for an empty result.
fn installed_results(query: &str, language: Option<&str>) -> Result<Value, String> {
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
            "excerpt": passage.chars().take(360).collect::<String>(),
            "docs_get": get,
        });
        ranked.push((score, hit));
    };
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
    let results: Vec<_> = ranked.into_iter().map(|(_, hit)| hit).take(3).collect();
    Ok(json!({"version":"v2", "source":"installed","results":results}))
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};

    #[tokio::test]
    async fn missing_index_searches_installed_diagnostics() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(|| async { axum::http::StatusCode::NOT_FOUND });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = format!("http://{addr}");
        let trial = "encore_docs_v2_eval_abcdef";
        assert!(
            search(&endpoint, trial, "ENC0053", None, &[])
                .await
                .is_err()
        );
        for (q, lang) in [("ENC0053", None), ("unknownxyz", None)] {
            let answer: Value = search(&endpoint, INDEX, q, lang, &[]).await.unwrap();
            assert_eq!(answer["source"], "installed");
            let hits = answer["results"].as_array().unwrap();
            assert_eq!(hits.is_empty(), q == "unknownxyz");
            assert!(hits.iter().all(|hit| hit["docs_get"].is_object()));
            if q == "ENC0053" {
                assert_eq!(hits[0]["docs_get"]["code"], "ENC0053");
            }
        }
        server.abort();
    }

    #[test]
    fn search_keeps_symbols_and_never_sends_an_empty_query() {
        assert_eq!(
            search_text("How do I use A+B & reqctx.FieldConfig?"),
            "use A+B & reqctx.FieldConfig?"
        );
        assert_eq!(search_text("to be"), "be");
        assert_eq!(search_text("on"), "on");
        let params = encoded_query(INDEX, &json!({"query":"a+b&c=/å"}));
        let decoded = url::form_urlencoded::parse(params["params"].as_str().unwrap().as_bytes())
            .next()
            .unwrap();
        assert_eq!(decoded.1, "a+b&c=/å");
    }

    #[tokio::test]
    async fn only_incompatible_production_settings_retry_the_original_search() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route(
                "/encore_docs_v2/query",
                post(|Json(q): Json<Value>| async move {
                    assert_eq!(q["query"], "how to create a database");
                    assert_eq!(
                        q["optionalWords"],
                        json!(["how", "to", "create", "a", "database"])
                    );
                    Json(json!({"hits":[]}))
                }),
            )
            .fallback(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"message":"invalid setting for restrictSearchableAttributes"})),
                )
            });
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let result = search(&endpoint, INDEX, "how to create a database", None, &[])
            .await
            .unwrap();
        assert_eq!(result["source"], "published");
        assert!(
            search(&endpoint, "encore_docs_v2_eval_abcdef", "foo", None, &[])
                .await
                .is_err()
        );
        server.abort();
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

    fn parse(q: &Value) -> Value {
        assert_eq!(q["indexName"], INDEX);
        let mut out = json!({});
        for (key, val) in url::form_urlencoded::parse(q["params"].as_str().unwrap().as_bytes()) {
            out[key.as_ref()] = serde_json::from_str(&val).unwrap_or_else(|_| json!(val));
        }
        out
    }

    #[tokio::test]
    async fn bucket_queries_expand_only_the_guide_pass() {
        async fn respond(Json(batch): Json<Value>) -> Json<Value> {
            let requests = batch["requests"].as_array().unwrap();
            assert_eq!(requests.len(), 2);
            let general = parse(&requests[0]);
            let guides = parse(&requests[1]);
            let original = "upload file Bucket";
            let expanded = "upload file Bucket object storage";
            for (request, text) in [(&general, original), (&guides, expanded)] {
                assert_eq!(request["query"], text);
                assert_eq!(
                    request["optionalWords"],
                    json!(text.split_whitespace().collect::<Vec<_>>())
                );
                assert_eq!(request["tagFilters"], json!(["-sdk_member"]));
            }
            Json(json!({"results":[{"hits":[]},{"hits":[]}]}))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(post(respond));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        search(
            &endpoint,
            INDEX,
            "upload a file to a Bucket",
            Some("rs"),
            &[],
        )
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn looks_up_qualified_members_without_crowding_out_guides() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn respond(Json(request): Json<Value>) -> Json<Value> {
            let general = parse(&request["requests"][0]);
            let members = parse(&request["requests"][1]);
            assert_eq!(general["tagFilters"], json!(["-sdk_member"]));
            assert_eq!(members["tagFilters"], json!(["sdk_member"]));
            assert_eq!(members["query"], "Bucket.upload");
            assert_eq!(
                members["restrictSearchableAttributes"],
                json!(["sectionTitle"])
            );
            assert_eq!(members["optionalWords"], json!([]));
            assert_eq!(
                members["facetFilters"],
                json!([["versions:v2"], ["lang:ts", "lang:all"]])
            );
            assert!(
                members["attributesToRetrieve"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("symbol"))
            );
            let guide = json!({
                "lang":"ts", "versions":["v2"], "path":"/docs/ts/primitives/object-storage",
                "pageTitle":"Bucket upload", "sectionTitle":"Bucket upload", "plaintextContent":"Bucket.upload"
            });
            let member = |name: &str, id: &str| {
                json!({
                    "lang":"ts", "versions":["v2"], "path":"/docs/ts/runtime/storage-objects",
                    "pageTitle":"storage/objects", "sectionTitle":name, "sectionHeadingID":id,
                    "symbol":name, "plaintextContent":"upload(name, data): Promise<ObjectAttrs>;\n\nUploads an object to the bucket."
                })
            };
            Json(json!({"results":[{"hits":[guide]},{"hits":[
                member("Bucket.uploadIfMatch","uploadifmatch"), member("Bucket.upload","upload-1")
            ]}]}))
        }
        let routes = Router::new().fallback(post(respond));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let result = search(
            &format!("http://{addr}/1/indexes"),
            INDEX,
            "`Bucket.upload()`",
            Some("ts"),
            &[],
        )
        .await
        .unwrap();
        server.abort();
        let rows = result["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]["docs_get"]["section"],
            "ts/runtime/storage-objects#upload-1"
        );
        assert!(rows[0]["excerpt"].as_str().unwrap().starts_with("upload("));
        assert_eq!(rows[1]["section"], "Bucket upload");
    }

    #[test]
    fn recognizes_only_direct_member_lookups() {
        for name in [
            "ListEntry.name",
            "Topic::publish",
            "Bucket.Upload",
            "Bucket.signed_upload_url",
        ] {
            assert_eq!(member_name(name), Some(name));
        }
        for query in [
            "upload",
            "encore.service.json",
            "how to use Bucket.upload",
            "Bucket.",
            "::name",
        ] {
            assert_eq!(member_name(query), None);
        }
    }

    #[tokio::test]
    async fn filters_the_public_index_and_returns_only_versioned_sections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn respond(Json(request): Json<Value>) -> Json<Value> {
            let requests = request["requests"].as_array().unwrap();
            assert_eq!(requests.len(), 2);
            let request = parse(&requests[0]);
            let mut guides = parse(&requests[1]);
            assert_eq!(request["query"], "SQL pools");
            assert_eq!(request["tagFilters"], json!(["-sdk_member"]));
            assert_eq!(request["hitsPerPage"], 60);
            assert_eq!(guides["hitsPerPage"], 20);
            assert_eq!(
                guides["restrictSearchableAttributes"],
                json!(["resource", "frameworks", "topics"])
            );
            guides
                .as_object_mut()
                .unwrap()
                .remove("restrictSearchableAttributes");
            guides["hitsPerPage"] = json!(60);
            assert_eq!(guides, request);
            assert_eq!(request["distinct"], false);
            assert_eq!(request["optionalWords"], json!(["SQL", "pools"]));
            assert_eq!(request["optionalFilters"], json!(["lang:go"]));
            assert_eq!(
                request["facetFilters"],
                json!([["versions:v2"], ["lang:go", "lang:all"]])
            );
            let mut hits = vec![];
            for (lang, versions, path) in [
                ("all", json!(["v2"]), "/docs"),
                ("go", json!(["v2"]), "/docs/databases"),
                ("go", json!(["v2"]), "/docs/databases"),
                ("go", json!(["v2"]), "/docs/v1/databases"),
                ("go", json!(["v2"]), "/docs/v1"),
                ("go", json!(["v2"]), "/docs/go/../v1/sql"),
                ("go", json!(["v2"]), ".example.org/docs"),
                ("all", json!(["v1", "v2"]), "/docs/mixed-record"),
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
            Json(json!({"results":[{"hits":[hits[0]]},{"hits":hits}]}))
        }
        let routes = Router::new().fallback(post(respond));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let result = search(
            &format!("http://{addr}/1/indexes"),
            INDEX,
            "how to SQL pools",
            Some("go"),
            &[],
        )
        .await
        .unwrap();
        server.abort();

        let rows = result["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["url"], "https://encore.dev/docs/databases#pools");
        assert_eq!(rows[0]["language"], "go");
        assert_eq!(rows[0]["docs_get"], json!({"section":"databases#pools"}));
        assert_eq!(rows[1]["language"], "all");
    }
}

#[cfg(test)]
mod ranking_tests {
    use super::*;
    fn hit(title: &str, header: &str, text: &str) -> Hit {
        let page = title.to_lowercase().replace(' ', "-");
        serde_json::from_value(json!({
            "versions":["v2"], "lang":"py", "path":format!("/docs/py/primitives/{page}"),
            "pageTitle":title, "sectionHeadingID":header, "sectionTitle":header, "plaintextContent":text
        })).unwrap()
    }

    #[test]
    fn mixed_queries_surface_each_guide_before_extra_sections() {
        let mut platform = hit(
            "Pub/Sub Topic Subscription SQLDatabase Migrations",
            "Pub/Sub Topics and Subscriptions",
            "PostgreSQL",
        );
        platform.path = "/docs/platform/migration/from-terraform".into();
        let sub = || {
            hit(
                "Pubsub",
                "subscribing-to-events",
                "Pub/Sub Topic Subscription SQLDatabase",
            )
        };
        let hits = vec![
            platform,
            sub(),
            sub(),
            hit(
                "Pubsub",
                "subscription-options",
                "PostgreSQL Topic Subscription",
            ),
            hit("Databases", "migrations", "schema"),
            hit("Object Storage", "uploading-files", "bucket"),
        ];
        let result = ranked(
            hits,
            "Pub/Sub topic subscription SQLDatabase migrations upload to a bucket",
            Some("py"),
            &[],
            "test",
        );
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        for id in [
            "py/primitives/pubsub#subscribing-to-events",
            "py/primitives/databases#migrations",
            "py/primitives/object-storage#uploading-files",
        ] {
            assert!(
                results.iter().any(|r| r["docs_get"]["section"] == id),
                "{result}"
            );
        }
    }

    #[test]
    fn mixed_guide_search_is_limited_to_distinct_application_resources() {
        for query in [
            "terraform pubsub postgres migrations",
            "import a bucket and pubsub topics",
            "redis pub/sub channels",
            "redis database cache",
            "clickhouse database migrations",
            "postgres sqldatabase migrations",
            "pubsub topic subscriptions",
        ] {
            assert!(rank::resources(&rank::terms(query)).is_empty(), "{query}");
        }
        let terms = rank::terms("pub/sub subscription postgres migrations");
        let resources = rank::resources(&terms);
        assert_eq!(resources, ["databases", "pubsub"]);
        assert_eq!(
            rank::guide_query(&resources, &terms),
            "databases pubsub migrations subscribing"
        );
    }

    #[test]
    fn storage_guides_follow_the_requested_operation() {
        for (query, expected) in [
            ("bucket upload", "uploading-objects"),
            ("upload a file to a bucket", "uploading-objects"),
            ("stream a file upload", "streaming-uploads"),
            ("streaming upload", "streaming-uploads"),
            ("delete a file from a bucket", "removing-objects"),
        ] {
            let hits = [
                "streaming-uploads",
                "creating-a-bucket",
                "uploading-objects",
                "removing-objects",
            ]
            .map(|heading| hit("Object Storage", heading, "bucket.upload(key, bytes)"));
            let result = ranked(hits.into(), query, Some("py"), &[], "test");
            assert_eq!(result["results"][0]["section"], expected, "{query}");
        }
    }

    #[test]
    fn a_named_sdk_type_survives_extra_resource_keywords() {
        let mut entry = hit(
            "Object Storage",
            "ListEntry",
            "A single entry yielded by Bucket.list. The name is the object key.",
        );
        entry.path = "/docs/py/runtime/storage-objects".into();
        let guide = hit(
            "Object Storage",
            "creating-a-bucket",
            "Use a bucket key name.",
        );
        let result = ranked(
            vec![guide, entry],
            "ListEntry key name bucket",
            Some("py"),
            &[],
            "test",
        );
        assert_eq!(result["results"][0]["section"], "ListEntry");
    }

    #[test]
    fn worker_declarations_and_deployment_have_different_intent() {
        for (query, expected) in [
            ("configure a background worker", "declaring-workers"),
            ("configure worker deployment", "deploying-workers"),
        ] {
            let hits = vec![
                hit("Workers", "deploying-workers", "background worker config"),
                hit("Workers", "declaring-workers", "background worker"),
            ];
            let result = ranked(hits, query, Some("py"), &[], "test");
            assert_eq!(result["results"][0]["section"], expected, "{query}");
        }
    }

    #[test]
    fn private_bucket_queries_do_not_promote_public_access_instructions() {
        for (query, expected) in [
            ("configure a private bucket", "bucket-configuration-options"),
            ("configure a public bucket", "configuring-public-buckets"),
        ] {
            let hits = vec![
                hit(
                    "Object Storage",
                    "configuring-public-buckets",
                    "bucket = Bucket(\"images\", public=True)",
                ),
                hit(
                    "Object Storage",
                    "bucket-configuration-options",
                    "Configure a bucket",
                ),
            ];
            let result = ranked(hits, query, Some("py"), &[], "test");
            assert_eq!(result["results"][0]["section"], expected, "{query}");
        }
    }

    #[test]
    fn excerpt_finds_a_late_keyword_and_keeps_unicode() {
        let h = hit(
            "Databases",
            "declaring",
            &format!("{} transaction", "Ä".repeat(900)),
        );
        let excerpt = h.excerpt(&["transaction"]);
        assert!(excerpt.contains("transaction"));
        assert!(excerpt.chars().count() <= 361);
    }
    #[test]
    fn wrong_framework_does_not_win_on_keyword_repetition() {
        let hits = vec![
            hit("Databases", "Django", "Postgres SQLDatabase migrations"),
            hit("Databases", "Migrations", "Postgres SQLDatabase"),
        ];
        let result = ranked(
            hits,
            "Postgres migrations FastAPI",
            Some("py"),
            &["django"],
            "test",
        );
        assert_eq!(result["results"][0]["section"], "Migrations");
    }
}
