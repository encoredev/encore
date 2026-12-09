//! App templates, for `encore app new`.
//!
//! The platform serves them from the public `encoredev/examples` repository's
//! `apps/` directory. Like service templates, both endpoints answer without a
//! token, and take one only so a logged-in user's requests are attributed to
//! them.

use serde::{Deserialize, Serialize};

use crate::client::PlatformClient;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;
use crate::service_templates::TemplateFile;

/// An app template, without its files.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AppTemplate {
    /// The template's id: its directory in the examples repository.
    pub id: String,
    pub title: String,
    pub description: String,
    /// The languages of its services, as spelled in `encore.service.json`,
    /// the main one first.
    pub langs: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Listing {
    #[serde(default)]
    templates: Vec<AppTemplate>,
}

/// An app template with its files, paths relative to the app's root.
#[derive(Debug, Clone, Deserialize)]
pub struct FetchedAppTemplate {
    pub template: AppTemplate,
    #[serde(default)]
    pub files: Vec<TemplateFile>,
}

/// Lists the app templates, by id. `lang` limits them to those with a service
/// in that language.
pub async fn list(
    client: &PlatformClient,
    token: Option<&Secret>,
    lang: Option<&str>,
) -> Result<Vec<AppTemplate>, PlatformError> {
    let path = match lang {
        Some(lang) => {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("lang", lang)
                .finish();
            format!("/app-templates?{query}")
        }
        None => "/app-templates".to_owned(),
    };
    let listing: Listing = client.get(&path, token).await?;
    Ok(listing.templates)
}

/// Fetches an app template and its files.
pub async fn fetch(
    client: &PlatformClient,
    token: Option<&Secret>,
    id: &str,
) -> Result<FetchedAppTemplate, PlatformError> {
    let path = format!("/app-templates/{}", path_segment(id));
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
    async fn lists_with_the_language() {
        let wire = r#"{"ok":true,"data":{"templates":[
            {"id":"uptime","title":"Uptime Monitor","description":"Sites.","langs":["typescript","go"],"tags":["cron"]}]}}"#;
        let (client, fake) = client(vec![(200, wire)]).await;

        let templates = list(&client, None, Some("go")).await.unwrap();
        assert_eq!(
            templates,
            vec![AppTemplate {
                id: "uptime".into(),
                title: "Uptime Monitor".into(),
                description: "Sites.".into(),
                langs: vec!["typescript".into(), "go".into()],
                tags: vec!["cron".into()],
            }]
        );

        let seen = &fake.requests()[0];
        assert_eq!(seen.path, "/app-templates");
        assert_eq!(seen.query, "lang=go");
        assert!(seen.headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn lists_everything_without_a_language() {
        let (client, fake) = client(vec![(200, r#"{"ok":true,"data":{}}"#)]).await;
        let templates = list(&client, Some(&Secret::new("tok".to_string())), None)
            .await
            .unwrap();
        assert!(templates.is_empty());

        let seen = &fake.requests()[0];
        assert_eq!(seen.query, "");
        assert_eq!(seen.headers["authorization"], "Bearer tok");
    }

    #[tokio::test]
    async fn fetches_a_template() {
        let wire = r#"{"ok":true,"data":{
            "template":{"id":"uptime","title":"T","description":"D","langs":["go"]},
            "files":[{"path":"gateway/encore.gateway.json","contents":"{}"}]}}"#;
        let (client, fake) = client(vec![(200, wire)]).await;

        let fetched = fetch(&client, None, "uptime").await.unwrap();
        assert_eq!(fetched.template.id, "uptime");
        assert_eq!(fetched.files[0].path, "gateway/encore.gateway.json");
        assert_eq!(fake.requests()[0].path, "/app-templates/uptime");
    }

    #[tokio::test]
    async fn reports_an_unknown_template() {
        let wire = r#"{"ok":false,"error":{"code":"template_not_found","detailed_error":"No app template \"nope\"."}}"#;
        let (client, _) = client(vec![(404, wire)]).await;
        let err = fetch(&client, None, "nope").await.unwrap_err();
        assert_eq!(err.code(), Some("template_not_found"));
    }
}
