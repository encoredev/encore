//! Service templates, for `encore service new`.
//!
//! The platform serves them from the public `encoredev/examples` repository's
//! `services/` directory, and matches them against what the user asks for. No
//! account is needed: both endpoints answer without a token, and take one only
//! so a logged-in user's searches are attributed to them.

use serde::{Deserialize, Serialize};

use crate::client::PlatformClient;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;

/// How much of a description a search uses, in characters, after collapsing
/// whitespace: the platform cuts a longer one to its first `MAX_QUERY_LEN`.
pub const MAX_QUERY_LEN: usize = 100;

/// A template, without its files.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ServiceTemplate {
    /// The template's id: its directory in the examples repository.
    pub id: String,
    pub title: String,
    pub description: String,
    /// The language, as spelled in `encore.service.json`: `go`, `typescript`,
    /// `rust` or `python`.
    pub lang: String,
    /// Which section of the picker it is listed in: `integration`,
    /// `framework` or `demo`.
    #[serde(default)]
    pub category: String,
    /// The framework it is built on, empty for none.
    #[serde(default)]
    pub framework: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// The templates a search found, best first.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchResults {
    #[serde(default)]
    pub templates: Vec<ServiceTemplate>,
    /// How they were matched: `jev`, `text`, or `none` for a listing.
    #[serde(default)]
    pub ranker: String,
}

/// One file of a template.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TemplateFile {
    /// Slash-separated, relative to the service's directory.
    pub path: String,
    /// Still holding the `{{name}}` and `{{ident}}` placeholders.
    pub contents: String,
    #[serde(default)]
    pub executable: bool,
}

/// A template with its files.
#[derive(Debug, Clone, Deserialize)]
pub struct FetchedTemplate {
    pub template: ServiceTemplate,
    #[serde(default)]
    pub files: Vec<TemplateFile>,
}

/// Finds the templates best matching `query`, a description of what the
/// service should do. An empty query lists every template. `lang` and
/// `category` limit the results to one language and one category.
pub async fn search(
    client: &PlatformClient,
    token: Option<&Secret>,
    query: &str,
    lang: Option<&str>,
    category: Option<&str>,
) -> Result<SearchResults, PlatformError> {
    // Built in a block: the serializer is not `Send`, and must not live
    // across the request's await.
    let params = {
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        if !query.is_empty() {
            params.append_pair("q", query);
        }
        if let Some(lang) = lang {
            params.append_pair("lang", lang);
        }
        if let Some(category) = category {
            params.append_pair("category", category);
        }
        params.finish()
    };

    let path = if params.is_empty() {
        "/service-templates".to_owned()
    } else {
        format!("/service-templates?{params}")
    };
    client.get(&path, token).await
}

/// Fetches a template and its files.
pub async fn fetch(
    client: &PlatformClient,
    token: Option<&Secret>,
    id: &str,
) -> Result<FetchedTemplate, PlatformError> {
    let path = format!("/service-templates/{}", path_segment(id));
    client.get(&path, token).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::serve;

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, crate::test_server::Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    #[tokio::test]
    async fn searches_with_the_query_and_language() {
        let wire = r#"{"ok":true,"data":{"ranker":"jev","templates":[
            {"id":"go-todo-api","title":"Todo REST API","description":"Todos.","lang":"go","category":"demo","tags":["rest"]}]}}"#;
        let (client, fake) = client(vec![(200, wire)]).await;

        let results = search(&client, None, "a todo & list api", Some("go"), Some("demo"))
            .await
            .unwrap();
        assert_eq!(results.ranker, "jev");
        assert_eq!(
            results.templates,
            vec![ServiceTemplate {
                id: "go-todo-api".into(),
                title: "Todo REST API".into(),
                description: "Todos.".into(),
                lang: "go".into(),
                category: "demo".into(),
                framework: String::new(),
                tags: vec!["rest".into()],
            }]
        );

        let seen = &fake.requests()[0];
        assert_eq!(seen.path, "/service-templates");
        assert_eq!(seen.query, "q=a+todo+%26+list+api&lang=go&category=demo");
        // Logged out, it sends no token at all.
        assert!(seen.headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn an_empty_query_lists_everything() {
        let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{"ranker":"none"}}"#)]).await;
        let results = search(
            &client,
            Some(&Secret::new("tok".to_string())),
            "",
            None,
            None,
        )
        .await
        .unwrap();
        assert!(results.templates.is_empty());

        let seen = &fake.requests()[0];
        assert_eq!(seen.query, "");
        assert_eq!(seen.headers["authorization"], "Bearer tok");
    }

    #[tokio::test]
    async fn reports_the_platforms_refusal() {
        let wire = r#"{"ok":false,"error":{"code":"unknown_lang",
            "detailed_error":"Unknown language \"cobol\": use go, typescript, rust or python."}}"#;
        let (client, _) = client(vec![(400, wire)]).await;
        let err = search(&client, None, "x", Some("cobol"), None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("unknown_lang"));
        assert!(err.to_string().contains("use go, typescript"), "{err}");
    }

    #[tokio::test]
    async fn fetches_a_template_with_its_files() {
        let wire = r##"{"ok":true,"data":{
            "template":{"id":"go-todo-api","title":"T","description":"D","lang":"go","tags":[]},
            "files":[{"path":"main.go","contents":"package main"},
                     {"path":"run.sh","contents":"#!/bin/sh","executable":true}]}}"##;
        let (client, fake) = client(vec![(200, wire)]).await;

        let fetched = fetch(&client, None, "go-todo-api").await.unwrap();
        assert_eq!(fetched.template.id, "go-todo-api");
        assert_eq!(
            fetched.files,
            vec![
                TemplateFile {
                    path: "main.go".into(),
                    contents: "package main".into(),
                    executable: false
                },
                TemplateFile {
                    path: "run.sh".into(),
                    contents: "#!/bin/sh".into(),
                    executable: true
                },
            ]
        );
        assert_eq!(fake.requests()[0].path, "/service-templates/go-todo-api");
    }
}
