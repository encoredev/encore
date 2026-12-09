//! Bug reports: an agent telling the Encore team about a bug in Encore, or
//! friction using it, through the MCP server's `bug_report` tool, and where
//! each report stands since.
//!
//! No account is needed. A logged-in CLI sends its token so the report
//! records who filed it; a logged-out one files anonymously. A report's id is
//! not guessable, and is all it takes to read its status.

use serde::{Deserialize, Serialize};

use crate::client::PlatformClient;
use crate::config::{go_arch, go_os};
use crate::error::PlatformError;
use crate::secret::Secret;

/// What a report is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Encore does something wrong: an error, a crash, a wrong result.
    #[default]
    Bug,
    /// Encore does what it should, but makes it hard: a confusing error, a
    /// missing feature, a step that takes guessing.
    Friction,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Bug => "bug",
            Kind::Friction => "friction",
        }
    }
}

/// A report, as the agent wrote it.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub kind: Kind,
    pub title: String,
    pub description: String,
    /// Code, commands or steps that reproduce it, written for the report;
    /// empty for none.
    pub reproducer: String,
    /// The app's id in its `encore.app`, when it is linked to Encore Cloud;
    /// empty when not.
    pub app_id: String,
    /// The MCP client the agent runs in, as it names itself; empty if it
    /// doesn't.
    pub client: String,
}

/// The report on the wire: what the agent wrote, and the CLI that sends it.
#[derive(Serialize)]
struct Wire<'a> {
    kind: Kind,
    title: &'a str,
    description: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    reproducer: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    app_id: &'a str,
    encore_version: &'a str,
    os: &'a str,
    arch: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    client: &'a str,
}

/// A report the platform took.
#[derive(Debug, Clone, Deserialize)]
pub struct Filed {
    /// Its id (`bug_…`), to ask for its status by.
    pub id: String,
    pub kind: Kind,
    pub status: Status,
    /// Whether it records who filed it: the CLI was logged in.
    pub authenticated: bool,
}

/// Files `report`, with this CLI's version, OS and architecture, as the user
/// `token` is for, or anonymously.
pub async fn file(
    client: &PlatformClient,
    token: Option<&Secret>,
    report: &Report,
) -> Result<Filed, PlatformError> {
    let wire = Wire {
        kind: report.kind,
        title: &report.title,
        description: &report.description,
        reproducer: &report.reproducer,
        app_id: &report.app_id,
        encore_version: client.config().cli_version(),
        os: go_os(),
        arch: go_arch(),
        client: &report.client,
    };
    client.post("/bug-reports", &wire, token).await
}

/// Where a report stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Nobody has started on it.
    #[default]
    Open,
    /// It is being worked on.
    InProgress,
    /// Its fix is merged, but in no release yet.
    Fixed,
    /// Its fix is in [`ReportStatus::fixed_in_version`], or live without a
    /// version when that is empty.
    Released,
    /// It won't be fixed: canceled, or a duplicate.
    Closed,
    /// A status this CLI doesn't know, from a newer platform.
    #[serde(other)]
    Unknown,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::InProgress => "in_progress",
            Status::Fixed => "fixed",
            Status::Released => "released",
            Status::Closed => "closed",
            Status::Unknown => "unknown",
        }
    }

    /// The status `s` names, as [`as_str`](Self::as_str) spells it.
    pub fn parse(s: &str) -> Status {
        match s {
            "open" => Status::Open,
            "in_progress" => Status::InProgress,
            "fixed" => Status::Fixed,
            "released" => Status::Released,
            "closed" => Status::Closed,
            _ => Status::Unknown,
        }
    }

    /// Whether it won't change any more: released or closed.
    pub fn is_settled(self) -> bool {
        matches!(self, Status::Released | Status::Closed)
    }
}

/// Where a report stands, as the platform tells whoever has its id.
#[derive(Debug, Clone, Deserialize)]
pub struct ReportStatus {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub status: Status,
    /// The tracker's name for it, such as "In Review" or "Duplicate".
    #[serde(default)]
    pub status_detail: String,
    /// The release with the fix, once it is released; empty when the fix
    /// needs no upgrade.
    #[serde(default)]
    pub fixed_in_version: String,
    /// The pull requests working on it, in public repositories.
    #[serde(default)]
    pub pull_requests: Vec<PullRequest>,
    /// When it last changed status, in RFC 3339.
    #[serde(default)]
    pub status_changed_at: String,
}

/// A pull request in a public repository that works on a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub repo: String,
    pub number: u64,
    #[serde(default)]
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub release: String,
}

/// The most reports one [`statuses`] call may ask about.
pub const MAX_STATUSES: usize = 100;

/// Where each report of `ids` stands: those that exist, in the order asked
/// for. At most [`MAX_STATUSES`] at a time.
pub async fn statuses(
    client: &PlatformClient,
    ids: &[String],
) -> Result<Vec<ReportStatus>, PlatformError> {
    #[derive(Serialize)]
    struct Request<'a> {
        ids: &'a [String],
    }
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        reports: Vec<ReportStatus>,
    }
    let response: Response = client
        .post("/bug-reports/status", &Request { ids }, None)
        .await?;
    Ok(response.reports)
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
    async fn files_the_report_with_the_cli_it_came_from() {
        let wire = r#"{"ok":true,"data":{"id":"bug_42","kind":"friction","status":"open","authenticated":false}}"#;
        let (client, fake) = client(vec![(200, wire)]).await;

        let report = Report {
            kind: Kind::Friction,
            title: "t".into(),
            description: "d".into(),
            reproducer: "encore run".into(),
            app_id: String::new(),
            client: "claude-code".into(),
        };
        let filed = file(&client, None, &report).await.unwrap();
        assert_eq!(filed.id, "bug_42");
        assert_eq!(filed.status, Status::Open);
        assert_eq!(filed.kind, Kind::Friction);
        assert!(!filed.authenticated);

        let seen = &fake.requests()[0];
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("POST", "/bug-reports")
        );
        assert!(seen.headers.get("authorization").is_none());
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "kind": "friction",
                "title": "t",
                "description": "d",
                "reproducer": "encore run",
                "encore_version": "9.9.9",
                "os": go_os(),
                "arch": go_arch(),
                "client": "claude-code",
            })
        );
    }

    #[tokio::test]
    async fn a_logged_in_report_carries_the_token() {
        let wire = r#"{"ok":true,"data":{"id":"bug_1","kind":"bug","status":"open","authenticated":true}}"#;
        let (client, fake) = client(vec![(200, wire)]).await;
        let report = Report {
            title: "t".into(),
            description: "d".into(),
            reproducer: "fn main() {}".into(),
            app_id: "my-app-x2k4".into(),
            ..Report::default()
        };
        let filed = file(&client, Some(&Secret::new("tok".to_string())), &report)
            .await
            .unwrap();
        assert!(filed.authenticated);

        let seen = &fake.requests()[0];
        assert_eq!(seen.headers["authorization"], "Bearer tok");
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body["kind"], "bug");
        assert_eq!(body["reproducer"], "fn main() {}");
        assert_eq!(body["app_id"], "my-app-x2k4");
        assert!(body.get("client").is_none());
    }

    #[tokio::test]
    async fn reports_the_platforms_refusal() {
        let wire = r#"{"ok":false,"error":{"code":"invalid_bug_report",
            "detailed_error":"The report has no description."}}"#;
        let (client, fake) = client(vec![(400, wire)]).await;
        let err = file(&client, None, &Report::default()).await.unwrap_err();
        // A report without a reproducer sends none: it is optional.
        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert!(body.get("reproducer").is_none(), "{body}");
        assert_eq!(err.code(), Some("invalid_bug_report"));
        assert!(err.to_string().contains("has no description"), "{err}");
    }

    #[tokio::test]
    async fn reads_the_statuses_without_a_token() {
        let wire = r#"{"ok":true,"data":{"reports":[
            {"id":"bug_1","kind":"bug","title":"t","status":"released","status_detail":"Done",
             "fixed_in_version":"v2.0.1","pull_requests":[{"repo":"encoredev/encore","number":2,
             "title":"Fix","url":"https://github.com/encoredev/encore/pull/2","merged":true}],
             "created_at":"2026-11-18T12:00:00Z","status_changed_at":"2026-11-19T12:00:00Z"},
            {"id":"bug_2","kind":"friction","title":"u","status":"wontfix_someday"}]}}"#;
        let (client, fake) = client(vec![(200, wire)]).await;
        let ids = vec!["bug_1".to_string(), "bug_2".to_string()];
        let got = statuses(&client, &ids).await.unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].status, Status::Released);
        assert_eq!(got[0].fixed_in_version, "v2.0.1");
        assert_eq!(got[0].pull_requests[0].number, 2);
        // A status from a newer platform isn't an error.
        assert_eq!(got[1].status, Status::Unknown);

        let seen = &fake.requests()[0];
        assert_eq!(seen.path, "/bug-reports/status");
        assert!(seen.headers.get("authorization").is_none());
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body, serde_json::json!({"ids": ["bug_1", "bug_2"]}));
    }
}
