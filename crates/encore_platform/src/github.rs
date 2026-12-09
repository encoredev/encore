//! The GitHub account link, and the installations it reaches.
//!
//! Three permissions stand between an Encore account and a GitHub deploy, and
//! only one of them is Encore's:
//!
//! * the CLI's own token — `encore auth login`, already handled
//! * an **account link**: an OAuth grant giving Encore a user-scoped GitHub
//!   token, which is how the platform checks that *you* can see a repository
//! * an **App installation**: the `encoredev` GitHub App installed on an
//!   account and scoped to chosen repositories, which is what actually drives
//!   deploys
//!
//! The last two are collected in a single browser visit, and — this is the part
//! that decides how the CLI should behave — they belong to the **account, not
//! the app**. [`account_link`] hangs off `Me`, and `createApp` merely references
//! the ids it yields. So the browser is a one-time setup: every app created
//! afterwards needs no browser and no prompt.
//!
//! These live on GraphQL because they exist nowhere else. The REST GitHub
//! routes read a *legacy* per-user record and never yield an `accountLinkID`,
//! which `createApp` requires.

use serde::{Deserialize, Deserializer};

use crate::client::PlatformClient;
use crate::error::PlatformError;
use crate::secret::Secret;

/// A GitHub account connected to the Encore account.
#[derive(Debug, Clone, Deserialize)]
pub struct AccountLink {
    /// The link's id, which `createApp` and `connectGitHubRepo` both need.
    ///
    /// Never cache this across a browser flow: completing a link *deletes* the
    /// previous ones (the provider is built with `invalidatePrevious`), so a new
    /// flow leaves any id read beforehand pointing at nothing.
    pub id: String,
    /// The GitHub login the grant belongs to.
    #[serde(default)]
    pub username: String,
    /// Every place the App is installed that this link can see. Empty is a real
    /// state: the OAuth grant can exist while the App is installed nowhere, or
    /// while an organisation owner has yet to approve it.
    #[serde(default)]
    pub installations: Vec<Installation>,
}

/// One place the `encoredev` App is installed — a user, or an organisation.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Installation {
    /// GitHub's own installation id. A JSON *number* on the wire, unlike the
    /// account link's eid; read either way in case that changes.
    #[serde(deserialize_with = "number_or_string")]
    pub id: i64,
    /// The user or organisation the App is installed on. Also the owner of
    /// every repository below — `importGitHubRepo` looks a repository up as
    /// `accountName/repoName`, so a repository outside this account cannot be
    /// imported however it is named.
    pub account_name: String,
    /// Whether `account_name` is an organisation. Decides where a *created*
    /// repository goes: an org name is passed to GitHub, a user's is not.
    #[serde(default)]
    pub is_org: bool,
    /// The repositories this installation was granted, which is exactly the set
    /// an import can succeed for.
    #[serde(default)]
    pub repositories: Vec<Repository>,
}

impl Installation {
    /// The repository called `name` in this installation, if it was granted.
    pub fn repository(&self, name: &str) -> Option<&Repository> {
        self.repositories.iter().find(|repo| repo.name == name)
    }
}

/// A repository an installation can reach.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    #[serde(deserialize_with = "number_or_string")]
    pub id: i64,
    pub owner: String,
    pub name: String,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub default_branch: String,
}

impl Repository {
    /// `owner/name`, the way GitHub and everyone else writes it.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// A started account link: where to send the browser, and the id to wait for.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkAttempt {
    /// The id the completed link will carry — the same value, generated up
    /// front. So waiting means polling for a *known* id rather than diffing a
    /// list for something new.
    pub id: String,
    /// Where the browser goes. Not GitHub's OAuth screen but the App's
    /// *installation* page, which the platform substitutes so one visit grants
    /// the OAuth token and the repository access together.
    ///
    /// Renamed by hand: the schema spells it `redirectURL`, and `camelCase`
    /// would ask for `redirectUrl` — serde has no way to know which letters were
    /// an acronym. Every other field here happens to survive the conversion.
    #[serde(rename = "redirectURL")]
    pub redirect_url: String,
}

/// Reads an id that may arrive as a number or a string.
///
/// The platform's `GitHubInstallationID` marshals as a JSON number today while
/// its account-link ids are strings, and gqlgen's own unmarshaller accepts
/// either — so accepting either here costs one function and removes a way for
/// this to break silently on a platform change.
fn number_or_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        Number(i64),
        Text(String),
    }

    match Either::deserialize(deserializer)? {
        Either::Number(id) => Ok(id),
        Either::Text(text) => text.parse().map_err(serde::de::Error::custom),
    }
}

/// The GitHub account link, with everything needed to create or connect a
/// repository.
///
/// One round trip for the whole tree — link, installations, repositories —
/// because every one of them is needed to answer "can this app deploy from
/// GitHub, and from where".
///
/// `AccountLink` is a GraphQL *interface* whose only field is `id`, so the rest
/// comes from an inline fragment on the GitHub implementation.
const ACCOUNT_LINK: &str = r#"
query GitHubAccountLink {
  me {
    accountLinks(filter: { provider: GITHUB }) {
      ... on GitHubAccountLink {
        id
        username
        installations {
          id
          accountName
          isOrg
          repositories {
            id
            owner
            name
            private
            defaultBranch
          }
        }
      }
    }
  }
}
"#;

/// The same link, without the repositories.
///
/// Every field of the tree above costs the platform a GitHub round trip:
/// `installations` lists them for the user, and `repositories` is resolved *per
/// installation*, one call each. A poll that runs every few seconds for as long
/// as half an hour cannot afford that, and does not need it — waiting on a
/// browser only ever asks which accounts the App has reached.
const INSTALLED_ACCOUNTS: &str = r#"
query GitHubInstalledAccounts {
  me {
    accountLinks(filter: { provider: GITHUB }) {
      ... on GitHubAccountLink {
        id
        installations {
          id
          accountName
          isOrg
        }
      }
    }
  }
}
"#;

/// Starts a new account link, returning where to send the browser.
///
/// `clientData` is where a client round-trips its own state through the browser
/// redirect — the dashboard puts a `returnURL` there — and a CLI has no page to
/// return to, so it sends what it is instead.
///
/// It cannot be left out, though: with no client data the platform's
/// `BeginLinkDetails` builds a zero-value `pgtype.JSONB`, whose `Undefined`
/// status pgx refuses to encode, and the insert fails with "cannot encode
/// status undefined". Sending a marker is correct either way.
const BEGIN: &str = r#"
mutation BeginGitHubAccountLink {
  beginAccountLink(input: { provider: GITHUB, clientData: { source: "encore-cli" } }) {
    id
    redirectURL
  }
}
"#;

/// Sends the user back to widen what the App can reach.
///
/// Same destination as [`BEGIN`] — the platform overrides both to the App's
/// installation page — and the same reply shape. The difference is only which is
/// correct to call: this one for a link that exists but does not cover the
/// account or repository wanted.
///
/// Note that `input` is present *and* carries client data, and that both halves
/// matter. The argument is optional in the schema, but the resolver reads
/// `input.ClientData` without checking the pointer, so omitting it panics the
/// request — reported as `nil pointer dereference` against a mutation that is
/// perfectly valid. Absent `clientData` then fails at the insert; see [`BEGIN`].
const UPDATE_PERMISSIONS: &str = r#"
mutation UpdateGitHubPermissions {
  updateGitHubPermissions(input: { clientData: { source: "encore-cli" } }) {
    id
    redirectURL
  }
}
"#;

#[derive(Debug, Deserialize)]
struct MeQuery {
    me: MeAccountLinks,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MeAccountLinks {
    #[serde(default)]
    account_links: Vec<AccountLink>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BeginQuery {
    begin_account_link: LinkAttempt,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateQuery {
    update_git_hub_permissions: LinkAttempt,
}

/// The GitHub account linked to this Encore account, if there is one.
///
/// `None` means the browser flow has never been completed. At most one exists:
/// completing a link deletes the previous ones, so the first is the only one.
pub async fn account_link(
    client: &PlatformClient,
    token: &Secret,
) -> Result<Option<AccountLink>, PlatformError> {
    let reply: MeQuery = client
        .graphql(
            "GitHubAccountLink",
            ACCOUNT_LINK,
            serde_json::json!({}),
            token,
        )
        .await?;
    Ok(reply.me.account_links.into_iter().next())
}

/// Which accounts the Encore GitHub App has been installed on.
///
/// Deliberately not an [`AccountLink`]: the repositories are missing rather than
/// empty, and the two are indistinguishable once inside one. Anything deciding
/// what to create or adopt must read the full link — this answers one question,
/// which is whether the browser trip has landed yet.
#[derive(Debug, Clone)]
pub struct InstalledAccounts {
    /// The link the accounts belong to. Reading it here is only ever a check
    /// that *a* link exists; see [`AccountLink::id`] for why it must not be
    /// carried across a browser flow.
    pub link_id: String,
    /// The user or organisation names, in the platform's order.
    pub accounts: Vec<String>,
}

impl InstalledAccounts {
    /// Whether the App has reached `account`.
    pub fn reaches(&self, account: &str) -> bool {
        self.accounts.iter().any(|name| name == account)
    }
}

/// The accounts the App is installed on, if the link exists at all.
///
/// The polling counterpart to [`account_link`] — see the `INSTALLED_ACCOUNTS`
/// query for why a poll must not ask for the whole tree.
pub async fn installed_accounts(
    client: &PlatformClient,
    token: &Secret,
) -> Result<Option<InstalledAccounts>, PlatformError> {
    let reply: MeQuery = client
        .graphql(
            "GitHubInstalledAccounts",
            INSTALLED_ACCOUNTS,
            serde_json::json!({}),
            token,
        )
        .await?;

    Ok(reply
        .me
        .account_links
        .into_iter()
        .next()
        .map(|link| InstalledAccounts {
            link_id: link.id,
            accounts: link
                .installations
                .into_iter()
                .map(|inst| inst.account_name)
                .collect(),
        }))
}

/// Starts a GitHub account link.
///
/// Only call this when [`account_link`] returned `None`, or when an existing
/// link cannot reach the repository wanted. Completing one **deletes the
/// account's previous GitHub links**, so starting a flow that was not needed is
/// destructive rather than merely slow.
pub async fn begin_account_link(
    client: &PlatformClient,
    token: &Secret,
) -> Result<LinkAttempt, PlatformError> {
    let reply: BeginQuery = client
        .graphql(
            "BeginGitHubAccountLink",
            BEGIN,
            serde_json::json!({}),
            token,
        )
        .await?;
    Ok(reply.begin_account_link)
}

/// Sends the user back to GitHub to widen what the App can reach.
///
/// For a link that exists but does not reach far enough — the App installed on
/// some accounts but not the one wanted, or granted some repositories but not
/// this one. [`begin_account_link`] is for having no link at all; calling that
/// here would throw away a working grant, since completing one deletes the
/// previous.
///
/// The link that comes back afterwards has a **new id**, so re-read it with
/// [`account_link`] rather than reusing what was read before.
pub async fn update_permissions(
    client: &PlatformClient,
    token: &Secret,
) -> Result<LinkAttempt, PlatformError> {
    let reply: UpdateQuery = client
        .graphql(
            "UpdateGitHubPermissions",
            UPDATE_PERMISSIONS,
            serde_json::json!({}),
            token,
        )
        .await?;
    Ok(reply.update_git_hub_permissions)
}

/// What to do about a GitHub repository while creating the app.
#[derive(Debug, Clone, Copy)]
pub enum NewRepo<'a> {
    /// Create one, empty. Nothing deploys until the first push.
    ///
    /// Note what this input does **not** carry: `appRootDir`. The platform
    /// records `.` for a repository it creates, whatever the app's real layout,
    /// so an app living in a subdirectory has to be corrected afterwards with
    /// [`crate::app::set_app_root`]. That is a limit of
    /// `CreateAppCreateGitHubRepoInput`, not a choice made here.
    Create {
        name: &'a str,
        /// Private unless this is set, matching the platform's own default of
        /// `private := !public`.
        public: bool,
    },
    /// Adopt one that exists.
    ///
    /// Deploys immediately: the resolver reads the default branch's head and
    /// creates a rollout, so a caller should have said so first.
    Adopt {
        name: &'a str,
        /// Where `encore.app.json` sits relative to the repository root. This is the
        /// only path by which an app in a subdirectory can be GitHub-connected.
        app_root_dir: &'a str,
    },
}

/// Which installation to act through, and what to do there.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// From [`AccountLink::id`]. Must be read *after* any browser flow: a
    /// completed link deletes its predecessors.
    pub account_link: &'a str,
    pub installation: i64,
    pub repo: NewRepo<'a>,
    /// The id of the organization to create the app in, from
    /// [`crate::org::list`]; `None` for the account's personal one.
    pub org: Option<&'a str>,
}

/// Creates an app and connects it to GitHub in one operation.
///
/// One mutation rather than create-then-connect, and that is worth having: there
/// is no window in which the app exists but is connected to nothing — the state
/// the plain REST path has to guard against with a name pre-flight.
///
/// The returned [`App`](crate::App) carries only what GraphQL exposes — `slug`,
/// `eid`, `name` — plus the app root that was sent. `main_branch` is not selectable
/// here and comes back `None`.
pub async fn create_app(
    client: &PlatformClient,
    token: &Secret,
    name: &str,
    target: &Target<'_>,
) -> Result<crate::app::App, PlatformError> {
    let repo_input = match target.repo {
        NewRepo::Create {
            name: repo_name,
            public,
        } => serde_json::json!({
            "createGitHubRepo": {
                "accountLinkID": target.account_link,
                "installationID": target.installation,
                "repoName": repo_name,
                "public": public,
            }
        }),
        NewRepo::Adopt {
            name: repo_name,
            app_root_dir,
        } => serde_json::json!({
            "importGitHubRepo": {
                "accountLinkID": target.account_link,
                "installationID": target.installation,
                "repoName": repo_name,
                "appRootDir": app_root_dir,
            }
        }),
    };

    let mut input = serde_json::Map::new();
    input.insert("name".to_owned(), serde_json::json!(name));
    if let Some(org) = target.org {
        input.insert("orgID".to_owned(), serde_json::json!(org));
    }
    if let serde_json::Value::Object(repo) = repo_input {
        input.extend(repo);
    }

    let reply: CreateApp = client
        .graphql(
            "CreateAppWithGitHub",
            CREATE_APP,
            serde_json::json!({ "input": input }),
            token,
        )
        .await?;

    let app_root_relpath = match target.repo {
        NewRepo::Adopt { app_root_dir, .. } => app_root_dir.to_owned(),
        // The platform records `.` for a created repository; see `NewRepo`.
        NewRepo::Create { .. } => ".".to_owned(),
    };

    Ok(crate::app::App {
        slug: reply.create_app.slug,
        eid: reply.create_app.id,
        name: reply.create_app.name,
        app_root_relpath,
        ..Default::default()
    })
}

/// Only the three fields the GraphQL `App` type offers that anything here needs.
const CREATE_APP: &str = r#"
mutation CreateAppWithGitHub($input: CreateAppInput!) {
  createApp(input: $input) {
    id
    name
    slug
  }
}
"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateApp {
    create_app: CreatedApp,
}

#[derive(Debug, Deserialize)]
struct CreatedApp {
    /// The EID. The GraphQL `App.id` is `AppID`, not the legacy id the REST
    /// shape calls `id`.
    id: String,
    name: String,
    slug: String,
}

/// Which existing repository to point an existing app at.
#[derive(Debug, Clone, Copy)]
pub struct ConnectRepo<'a> {
    pub app_slug: &'a str,
    /// From [`AccountLink::id`], read after any browser flow.
    pub account_link: &'a str,
    pub installation: i64,
    /// Looked up as `<installation account>/<repo_name>`, so it must be a
    /// repository the installation was granted.
    pub repo_name: &'a str,
}

/// Points an app that already exists at a GitHub repository.
///
/// The counterpart to [`create_app`] for an app that is already linked, and
/// narrower in two ways worth knowing:
///
/// * It can only **adopt**. The resolver looks the repository up through the
///   installation client and fails if it is not there, so there is no
///   create-a-repository variant of this.
/// * It starts **no rollout**. `createApp`'s import path reads the default
///   branch's head and deploys it; this only changes where future pushes deploy
///   from, so it needs no warning about deploying something unasked.
///
/// It also leaves the app's recorded root alone, which is what lets an app in a
/// subdirectory reach GitHub this way — `createGitHubRepo` cannot.
pub async fn connect_repo(
    client: &PlatformClient,
    token: &Secret,
    repo: &ConnectRepo<'_>,
) -> Result<(), PlatformError> {
    let _: ConnectQuery = client
        .graphql(
            "ConnectGitHubRepo",
            CONNECT_REPO,
            serde_json::json!({
                "slug": repo.app_slug,
                "input": {
                    "accountLinkID": repo.account_link,
                    "installationID": repo.installation,
                    "repoName": repo.repo_name,
                },
            }),
            token,
        )
        .await?;
    Ok(())
}

const CONNECT_REPO: &str = r#"
mutation ConnectGitHubRepo($slug: String!, $input: AppConnectGitHubRepoInput!) {
  app(slug: $slug) {
    connectGitHubRepo(input: $input)
  }
}
"#;

/// The reply is a bare `true`; a refusal arrives as a GraphQL error instead, so
/// nothing here needs reading beyond "it decoded".
#[derive(Debug, Deserialize)]
struct ConnectQuery {
    #[allow(dead_code)]
    app: ConnectResult,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectResult {
    #[allow(dead_code)]
    connect_git_hub_repo: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlatformConfig;
    use crate::test_server::{Fake, serve};

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    fn token() -> Secret {
        Secret::new("tok".to_owned())
    }

    const LINKED: &str = r#"{"data":{"me":{"accountLinks":[{
        "id":"acl_00tt2knrirfk1b3j4i5g",
        "username":"fredr",
        "installations":[{
            "id":42,
            "accountName":"fredr",
            "isOrg":false,
            "repositories":[
                {"id":7,"owner":"fredr","name":"shop","private":true,"defaultBranch":"main"},
                {"id":8,"owner":"fredr","name":"uptime","private":false,"defaultBranch":"trunk"}
            ]
        },{
            "id":99,
            "accountName":"encoredev",
            "isOrg":true,
            "repositories":[]
        }]
    }]}}}"#;

    #[tokio::test]
    async fn one_round_trip_returns_the_whole_tree() {
        // Link, installations and repositories together: every part is needed to
        // answer "can this app deploy from GitHub, and from where".
        let (client, fake) = client(vec![(200, LINKED)]).await;

        let link = account_link(&client, &token()).await.unwrap().unwrap();

        assert_eq!(link.id, "acl_00tt2knrirfk1b3j4i5g");
        assert_eq!(link.username, "fredr");
        assert_eq!(link.installations.len(), 2);

        let personal = &link.installations[0];
        assert_eq!(personal.id, 42);
        assert_eq!(personal.account_name, "fredr");
        assert!(!personal.is_org);
        assert_eq!(personal.repositories[0].full_name(), "fredr/shop");
        assert!(personal.repositories[0].private);
        assert_eq!(personal.repositories[1].default_branch, "trunk");

        // An organisation with the App installed but no repositories granted —
        // a real state, and one that must not read as an error.
        let org = &link.installations[1];
        assert!(org.is_org);
        assert!(org.repositories.is_empty());

        assert_eq!(fake.requests()[0].path, "/graphql");
    }

    #[tokio::test]
    async fn no_link_at_all_is_not_an_error() {
        // The state before the browser flow has ever run, and the thing the CLI
        // branches on — so it is an `Option`, not a failure.
        let (client, _) = client(vec![(200, r#"{"data":{"me":{"accountLinks":[]}}}"#)]).await;
        assert!(account_link(&client, &token()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_query_asks_for_the_github_provider_and_the_fragment() {
        // `AccountLink` is an interface carrying only `id`, so without the inline
        // fragment everything else comes back missing rather than erroring.
        let (client, fake) = client(vec![(200, LINKED)]).await;
        account_link(&client, &token()).await.unwrap();

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        let query = body["query"].as_str().unwrap();
        assert!(query.contains("provider: GITHUB"), "{query}");
        assert!(query.contains("... on GitHubAccountLink"), "{query}");
        assert_eq!(body["operationName"], "GitHubAccountLink");
    }

    #[tokio::test]
    async fn an_installation_can_be_asked_for_one_repository() {
        let (client, _) = client(vec![(200, LINKED)]).await;
        let link = account_link(&client, &token()).await.unwrap().unwrap();

        let personal = &link.installations[0];
        assert_eq!(personal.repository("shop").unwrap().id, 7);
        // Not granted is the same answer as not existing: either way an import
        // of it would fail.
        assert!(personal.repository("secret-thing").is_none());
    }

    #[tokio::test]
    async fn an_id_is_read_whether_it_arrives_as_a_number_or_a_string() {
        // A number today. Accepting both means a platform that switches does not
        // take the CLI down with it.
        let quoted = r#"{"data":{"me":{"accountLinks":[{
            "id":"acl_1","username":"fredr",
            "installations":[{"id":"42","accountName":"fredr","isOrg":false,
                "repositories":[{"id":"7","owner":"fredr","name":"shop"}]}]
        }]}}}"#;
        let (client, _) = client(vec![(200, quoted)]).await;

        let link = account_link(&client, &token()).await.unwrap().unwrap();

        assert_eq!(link.installations[0].id, 42);
        assert_eq!(link.installations[0].repositories[0].id, 7);
    }

    #[tokio::test]
    async fn beginning_a_link_yields_the_url_and_the_id_to_wait_for() {
        let body = r#"{"data":{"beginAccountLink":{
            "id":"acl_00tt2knrirfk1b3j4i5g",
            "redirectURL":"https://github.com/apps/encoredev/installations/new?state=acl_00tt2knrirfk1b3j4i5g"
        }}}"#;
        let (client, fake) = client(vec![(200, body)]).await;

        let attempt = begin_account_link(&client, &token()).await.unwrap();

        // The id is generated up front and is what the finished link will carry,
        // so waiting is polling for a known id rather than diffing a list.
        assert_eq!(attempt.id, "acl_00tt2knrirfk1b3j4i5g");
        assert!(attempt.redirect_url.contains(&attempt.id), "{attempt:?}");
        // The App installation page, not GitHub's OAuth screen: one visit grants
        // the token and the repository access together.
        assert!(
            attempt
                .redirect_url
                .contains("/apps/encoredev/installations/new"),
            "{attempt:?}"
        );

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert_eq!(body["operationName"], "BeginGitHubAccountLink");
    }

    const CREATED: &str = r#"{"data":{"createApp":{
        "id":"app_00shop","name":"shop","slug":"shop-a4b2"}}}"#;

    #[tokio::test]
    async fn creating_a_repository_sends_the_create_input() {
        let (client, fake) = client(vec![(200, CREATED)]).await;

        let app = create_app(
            &client,
            &token(),
            "shop",
            &Target {
                account_link: "acl_1",
                installation: 42,
                repo: NewRepo::Create {
                    name: "shop",
                    public: false,
                },
                org: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(app.slug, "shop-a4b2");
        // The GraphQL `App.id` is the EID, not the legacy id REST calls `id`.
        assert_eq!(app.eid, "app_00shop");
        // A created repository always roots the app at `.`; the input carries no
        // way to say otherwise.
        assert_eq!(app.app_root_relpath, ".");

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        let input = &body["variables"]["input"];
        assert_eq!(input["name"], "shop");
        assert_eq!(input["createGitHubRepo"]["accountLinkID"], "acl_1");
        assert_eq!(input["createGitHubRepo"]["installationID"], 42);
        assert_eq!(input["createGitHubRepo"]["repoName"], "shop");
        assert_eq!(input["createGitHubRepo"]["public"], false);
        // One or the other, never both — the schema says so in a comment and the
        // resolver branches on which is present.
        assert!(input["importGitHubRepo"].is_null(), "{input}");
        // Left out, so the platform picks the personal organization.
        assert!(input.get("orgID").is_none(), "{input}");
    }

    #[tokio::test]
    async fn adopting_a_repository_sends_the_import_input_and_the_app_root() {
        let (client, fake) = client(vec![(200, CREATED)]).await;

        let app = create_app(
            &client,
            &token(),
            "api",
            &Target {
                account_link: "acl_1",
                installation: 99,
                repo: NewRepo::Adopt {
                    name: "monorepo",
                    app_root_dir: "services/api",
                },
                org: Some("org_acme"),
            },
        )
        .await
        .unwrap();

        // The only path by which an app in a subdirectory can be connected.
        assert_eq!(app.app_root_relpath, "services/api");

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        let input = &body["variables"]["input"];
        assert_eq!(input["importGitHubRepo"]["repoName"], "monorepo");
        assert_eq!(input["importGitHubRepo"]["appRootDir"], "services/api");
        assert_eq!(input["importGitHubRepo"]["installationID"], 99);
        assert!(input["createGitHubRepo"].is_null(), "{input}");
        assert_eq!(input["orgID"], "org_acme");
    }

    #[tokio::test]
    async fn a_repository_that_already_exists_is_reported_by_its_code() {
        // The one refusal a caller can act on, so it must be recognizable
        // without reading the prose.
        let body = r#"{"errors":[{"message":"Repository already exists",
            "path":["createApp"],"extensions":{"code":"REPOSITORY_ALREADY_EXISTS"}}]}"#;
        let (client, _) = client(vec![(200, body)]).await;

        let err = create_app(
            &client,
            &token(),
            "shop",
            &Target {
                account_link: "acl_1",
                installation: 42,
                repo: NewRepo::Create {
                    name: "shop",
                    public: false,
                },
                org: None,
            },
        )
        .await
        .unwrap_err();

        let PlatformError::GraphQl { errors, .. } = &err else {
            panic!("{err:?}");
        };
        assert!(errors.has_code("REPOSITORY_ALREADY_EXISTS"), "{errors:?}");
    }

    #[tokio::test]
    async fn widening_sends_an_empty_input_rather_than_none() {
        // A regression guard on the shape, not the meaning. The argument is
        // optional in the schema and the resolver dereferences it anyway, so
        // leaving it out panics the platform — and a stand-in cannot reproduce
        // that, which is why the assertion is on what goes out.
        let body = r#"{"data":{"updateGitHubPermissions":{
            "id":"acl_wider","redirectURL":"https://github.com/apps/encoredev/installations/new"}}}"#;
        let (client, fake) = client(vec![(200, body)]).await;

        let attempt = update_permissions(&client, &token()).await.unwrap();
        assert_eq!(attempt.id, "acl_wider");

        let sent: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        let query = sent["query"].as_str().unwrap();
        assert!(
            query.contains("clientData:"),
            "the input must carry client data: {query}"
        );
    }

    #[test]
    fn both_link_mutations_send_client_data() {
        // Neither is optional in practice. `BeginLinkDetails` is shared by both,
        // and it cannot write an attempt without client data — so a first-time
        // link is as affected as widening one, even though only the second is
        // reached by an account that already has a link.
        for query in [BEGIN, UPDATE_PERMISSIONS] {
            assert!(query.contains("clientData:"), "{query}");
            assert!(query.contains("encore-cli"), "{query}");
        }
    }

    #[tokio::test]
    async fn connecting_an_existing_app_names_the_app_and_the_repository() {
        let (client, fake) = client(vec![(
            200,
            r#"{"data":{"app":{"connectGitHubRepo":true}}}"#,
        )])
        .await;

        connect_repo(
            &client,
            &token(),
            &ConnectRepo {
                app_slug: "shop-a4b2",
                account_link: "acl_1",
                installation: 42,
                repo_name: "shop",
            },
        )
        .await
        .unwrap();

        let sent: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert_eq!(sent["operationName"], "ConnectGitHubRepo");
        assert_eq!(sent["variables"]["slug"], "shop-a4b2");
        assert_eq!(sent["variables"]["input"]["repoName"], "shop");
        assert_eq!(sent["variables"]["input"]["installationID"], 42);
    }

    #[tokio::test]
    async fn a_repository_the_installation_cannot_reach_is_a_refusal() {
        // The resolver looks it up through the installation client, so this is
        // the failure for a repository that is not granted — and it is the
        // reason there is no create variant of this mutation.
        let body = r#"{"errors":[{"message":"unable to find repository: 404"}]}"#;
        let (client, _) = client(vec![(200, body)]).await;

        let err = connect_repo(
            &client,
            &token(),
            &ConnectRepo {
                app_slug: "shop-a4b2",
                account_link: "acl_1",
                installation: 42,
                repo_name: "nope",
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(err, PlatformError::GraphQl { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn a_refused_query_is_a_refusal_despite_the_200() {
        let body = r#"{"errors":[{"message":"not authenticated",
            "extensions":{"code":"PERMISSION"}}]}"#;
        let (client, _) = client(vec![(200, body)]).await;

        let err = account_link(&client, &token()).await.unwrap_err();

        assert!(matches!(err, PlatformError::GraphQl { .. }), "{err:?}");
    }
}
