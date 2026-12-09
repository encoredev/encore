//! Rollouts: starting one, finding them, and following one to its end.
//!
//! A rollout is the platform's whole deploy of one commit to one environment,
//! in three stages that run in order: a build, an infrastructure change
//! (provisioning what the commit needs), and the deploy itself. Each stage
//! appears on the rollout once it has been created, so a stage that is absent
//! has not started — or, for the infrastructure stage, was not needed.
//!
//! Statuses and conclusions are carried as the platform's strings rather than
//! enums: the platform adds values (an infrastructure change can be
//! `proposed`, awaiting approval), and a client that refused a value it did
//! not know would stop being able to show a rollout at all. The methods on
//! [`Rollout`] and [`Stage`] are what interpret them.

use serde::{Deserialize, Deserializer};

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;

/// Where the dashboard lives.
///
/// Not derived from the API base URL, which `$ENCORE_PLATFORM_API_URL` can
/// point elsewhere: the two are separate hosts with no rule relating them, so
/// guessing one from the other would produce a URL that goes nowhere.
pub const DASHBOARD: &str = "https://app.encore.dev";

/// The prefix the platform puts on a rollout id.
pub const ID_PREFIX: &str = "roll_";

/// A rollout, as the platform describes it.
///
/// Deliberately partial: the platform sends more than this, and everything not
/// read here is ignored rather than refused.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Rollout {
    /// The rollout's id, `roll_`-prefixed.
    pub id: String,
    /// The environment it is rolling out to. Worth reading back rather than
    /// echoing the request, because `@primary` resolves here.
    #[serde(rename = "env_name")]
    pub env: String,
    /// The full SHA being rolled out.
    #[serde(default, deserialize_with = "nullable")]
    pub commit: String,
    /// What the platform knows about the commit, when it could look it up.
    #[serde(default)]
    pub commit_info: Option<CommitInfo>,
    /// `pending`, `queued`, `running` or `completed`.
    #[serde(default, deserialize_with = "nullable")]
    pub status: String,
    /// `success`, `failure` or `canceled` once completed; `pending` before.
    #[serde(default, deserialize_with = "nullable")]
    pub conclusion: String,
    /// Why it concluded as it did: `build_failed`, `superseded`, … — `none`
    /// for a rollout that simply succeeded.
    #[serde(default, deserialize_with = "nullable")]
    pub conclusion_reason: String,
    /// What kind of rollout: `update` for a deploy, or `undeploy`,
    /// `env_sync`, `env_delete`.
    #[serde(default, rename = "type", deserialize_with = "nullable")]
    pub kind: String,
    /// RFC 3339 timestamps, each absent until the rollout gets that far.
    #[serde(default)]
    pub queued_at: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    /// Somebody asked for it to stop, and it has not stopped yet.
    #[serde(default)]
    pub cancel_requested: bool,
    /// The build stage, once it has been created.
    #[serde(default)]
    pub build: Option<Stage>,
    /// The infrastructure stage, once it has been created.
    #[serde(default)]
    pub infra: Option<Stage>,
    /// The deploy stage, once it has been created.
    #[serde(default)]
    pub deploy: Option<Stage>,
    /// Just-in-time access grants the rollout is blocked on.
    #[serde(default, deserialize_with = "nullable")]
    pub awaiting_jit: Vec<AwaitingGrant>,
}

/// What is known about a rollout's commit.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CommitInfo {
    /// The whole commit message.
    #[serde(default, deserialize_with = "nullable")]
    pub message: String,
    #[serde(default, deserialize_with = "nullable")]
    pub author_name: String,
}

impl CommitInfo {
    /// The message's first line, which is what a listing has room for.
    pub fn subject(&self) -> &str {
        self.message.lines().next().unwrap_or_default().trim()
    }
}

/// One stage of a rollout: its build, infrastructure change, or deploy.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Stage {
    /// The stage's own id. For the infrastructure stage this is the change
    /// id its log is read by.
    #[serde(default, deserialize_with = "id")]
    pub id: String,
    /// The slug a build's or deploy's log is read by. Empty for the
    /// infrastructure stage, which is read by its id.
    #[serde(default, deserialize_with = "nullable")]
    pub slug: String,
    /// `pending`, `queued`, `running` or `completed`; an infrastructure
    /// change can also be `proposed`, awaiting approval.
    #[serde(default, deserialize_with = "nullable")]
    pub status: String,
    /// `success`, `failure` or `canceled` once completed (an infrastructure
    /// change can also be `rejected`); `unknown` or empty before.
    #[serde(default, deserialize_with = "nullable")]
    pub conclusion: String,
    #[serde(default)]
    pub queued_at: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
}

/// A just-in-time access grant a rollout waits on.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AwaitingGrant {
    /// Where the grant can be approved, when the platform knows.
    #[serde(default)]
    pub approval_url: Option<String>,
}

/// How a rollout, or one of its stages, stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Not started yet.
    Waiting,
    /// An infrastructure change waiting for somebody to approve it.
    AwaitingApproval,
    Running,
    Succeeded,
    Failed,
    Canceled,
}

impl Progress {
    /// Reads a status and conclusion pair. A completed one whose conclusion is
    /// not recognised counts as failed: claiming success for it would be the
    /// worse mistake.
    fn of(status: &str, conclusion: &str) -> Self {
        match status {
            "completed" => match conclusion {
                "success" => Progress::Succeeded,
                "canceled" => Progress::Canceled,
                _ => Progress::Failed,
            },
            "running" => Progress::Running,
            "proposed" => Progress::AwaitingApproval,
            _ => Progress::Waiting,
        }
    }

    /// Whether nothing more will happen.
    pub fn is_finished(self) -> bool {
        matches!(
            self,
            Progress::Succeeded | Progress::Failed | Progress::Canceled
        )
    }
}

impl Rollout {
    /// The id as the dashboard's URLs spell it, without the `roll_` prefix.
    pub fn short_id(&self) -> &str {
        self.id.strip_prefix(ID_PREFIX).unwrap_or(&self.id)
    }

    /// Where to watch this rollout: its page in the dashboard, under its
    /// environment, as `git push encore` links to it.
    pub fn url(&self, app: &str) -> String {
        format!(
            "{DASHBOARD}/{}/envs/{}/deploys/{}",
            path_segment(app),
            path_segment(&self.env),
            path_segment(self.short_id())
        )
    }

    /// How the rollout as a whole stands.
    pub fn progress(&self) -> Progress {
        Progress::of(&self.status, &self.conclusion)
    }

    /// Its stages that exist, in the order they run.
    pub fn stages(&self) -> impl Iterator<Item = (StageKind, &Stage)> {
        [
            (StageKind::Build, self.build.as_ref()),
            (StageKind::Infra, self.infra.as_ref()),
            (StageKind::Deploy, self.deploy.as_ref()),
        ]
        .into_iter()
        // An infrastructure stage the platform has nothing behind arrives as
        // `{}`, not as `null`: Go leaves out an embedded nil pointer's fields.
        .filter_map(|(kind, stage)| stage.filter(|s| !s.id.is_empty()).map(|s| (kind, s)))
    }

    /// The commit, abbreviated as git would show it.
    pub fn short_commit(&self) -> &str {
        self.commit.get(..7).unwrap_or(&self.commit)
    }
}

impl Stage {
    pub fn progress(&self) -> Progress {
        Progress::of(&self.status, &self.conclusion)
    }
}

/// Which stage of a rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StageKind {
    Build,
    Infra,
    Deploy,
}

impl StageKind {
    /// The stage's name, as the dashboard labels it.
    pub fn label(self) -> &'static str {
        match self {
            StageKind::Build => "build",
            StageKind::Infra => "infrastructure",
            StageKind::Deploy => "deploy",
        }
    }
}

/// `null` as the type's default — a Go nil slice or string pointer.
fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// An id, which some stages send as a number.
fn id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::String(id)) => id,
            Some(serde_json::Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        },
    )
}

/// What to deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source<'a> {
    /// One commit, named by its full 40-character SHA.
    Commit(&'a str),
    /// Whatever the branch points at now, resolved by the platform.
    Branch(&'a str),
    /// The commit the environment is running now: a redeploy. Refused, on the
    /// `deploy` field, when nothing is running there.
    Running,
}

/// How a rollout departs from an ordinary one. The default is an ordinary one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    /// Do not run the app's tests during the build.
    pub skip_tests: bool,
    /// Build from scratch rather than from cached artifacts.
    pub force_rebuild: bool,
    /// Restart and re-release everything deployed, even what has not changed.
    pub force_redeploy: bool,
}

/// Asks the platform to roll `source` out to one of `app`'s environments.
///
/// `env` is a name, an environment id, or [`logs::PRIMARY_ENV`](crate::logs::PRIMARY_ENV).
///
/// Both version fields are always sent, one of them empty or both for a
/// redeploy: the endpoint reads which one is populated, not which key is
/// present.
pub async fn start(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    env: &str,
    source: Source<'_>,
    overrides: &Overrides,
) -> Result<Rollout, PlatformError> {
    let (sha, branch) = match source {
        Source::Commit(sha) => (sha, ""),
        Source::Branch(branch) => ("", branch),
        Source::Running => ("", ""),
    };
    let path = format!(
        "/apps/{}/envs/{}/rollouts",
        check_app_id(app)?,
        path_segment(env)
    );
    let body = serde_json::json!({
        "sha": sha,
        "branch": branch,
        "latest_deploy": source == Source::Running,
        "skip_tests": overrides.skip_tests,
        "force_rebuild": overrides.force_rebuild,
        "force_redeploy": overrides.force_redeploy,
    });
    client.post(&path, &body, Some(token)).await
}

/// One rollout of `app`'s, by its id.
///
/// The id may be given with or without its `roll_` prefix, as the dashboard's
/// URLs spell it. No environment is needed: a rollout id names one rollout of
/// the app's, whichever environment it went to.
pub async fn get(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    id: &str,
) -> Result<Rollout, PlatformError> {
    let path = format!(
        "/apps/{}/rollouts/{}",
        check_app_id(app)?,
        path_segment(&full_id(id))
    );
    client.get(&path, Some(token)).await
}

/// An id with its `roll_` prefix, whether or not it came with one.
pub fn full_id(id: &str) -> String {
    if id.starts_with(ID_PREFIX) {
        id.to_owned()
    } else {
        format!("{ID_PREFIX}{id}")
    }
}

/// Which rollouts [`list`] asks for.
#[derive(Debug, Clone, Default)]
pub struct Query<'a> {
    /// Only those to this environment, by name.
    pub env: Option<&'a str>,
    /// Only those in this state.
    pub state: Option<StateFilter>,
    /// How many to a page; the platform allows 1 to 100.
    pub limit: u32,
    /// Which page, from 1.
    pub page: u32,
}

/// The states [`list`] can narrow to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateFilter {
    Running,
    Succeeded,
    Failed,
}

impl StateFilter {
    /// The platform's spelling.
    fn wire(self) -> &'static str {
        match self {
            StateFilter::Running => "running",
            StateFilter::Succeeded => "successful",
            StateFilter::Failed => "failed",
        }
    }
}

/// A page of rollouts, newest first.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Page {
    #[serde(default, deserialize_with = "nullable")]
    pub rollouts: Vec<Rollout>,
    /// How many match, across every page.
    #[serde(default)]
    pub total: u64,
}

/// `app`'s rollouts, newest first, with their stages.
pub async fn list(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    query: &Query<'_>,
) -> Result<Page, PlatformError> {
    let mut qs = url::form_urlencoded::Serializer::new(String::new());
    if let Some(env) = query.env {
        qs.append_pair("env", env);
    }
    if let Some(state) = query.state {
        qs.append_pair("status", state.wire());
    }
    if query.limit > 0 {
        qs.append_pair("limit", &query.limit.to_string());
    }
    if query.page > 0 {
        qs.append_pair("page", &query.page.to_string());
    }
    let qs = qs.finish();
    let mut path = format!("/apps/{}/rollouts2", check_app_id(app)?);
    if !qs.is_empty() {
        path.push('?');
        path.push_str(&qs);
    }
    client.get(&path, Some(token)).await
}

/// The platform's answer to whether an app has been deployed.
#[derive(Debug, Deserialize)]
struct Deployed {
    deployed: bool,
}

/// Whether `app` has ever been deployed: any rollout to an environment other
/// than a preview one, whatever its outcome. One count on the platform's
/// side, so it is cheap enough to poll, unlike a [`list`].
pub async fn deployed(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
) -> Result<bool, PlatformError> {
    let path = format!("/apps/{}/deployed", check_app_id(app)?);
    let reply: Deployed = client.get(&path, Some(token)).await?;
    Ok(reply.deployed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rollout(id: &str, env: &str) -> Rollout {
        Rollout {
            id: id.to_owned(),
            env: env.to_owned(),
            ..Rollout::default()
        }
    }

    #[test]
    fn reads_what_the_platform_sends_back() {
        let wire = r#"{"id":"roll_00tt2knrirfk1b3j4i5g","env_name":"staging"}"#;
        let rollout: Rollout = serde_json::from_str(wire).unwrap();
        assert_eq!(rollout.id, "roll_00tt2knrirfk1b3j4i5g");
        assert_eq!(rollout.env, "staging");
    }

    /// The rest of the rollout record is ignored, not refused.
    #[test]
    fn ignores_everything_it_does_not_need() {
        let wire = r#"{"id":"roll_1","env_name":"prod","created_at":"2024-01-01T00:00:00Z",
            "status":"pending","pinned":false,"deploy_scope":{"services":["a"]},"builds":[]}"#;
        let rollout: Rollout = serde_json::from_str(wire).unwrap();
        assert_eq!(rollout.env, "prod");
    }

    /// A rollout as the detail endpoint sends it: stages present as far as the
    /// rollout has got, Go's nils as `null`, and an infrastructure stage with
    /// nothing behind it as `{}`.
    #[test]
    fn reads_a_rollout_with_its_stages() {
        let wire = r#"{"id":"roll_1","slug":"","env_name":"staging","status":"running",
            "conclusion":"pending","conclusion_reason":"none","type":"update",
            "commit":"0123456789abcdef0123456789abcdef01234567",
            "commit_info":{"message":"Fix the thing\n\nAt length.","author_name":"A"},
            "queued_at":"2026-11-17T10:00:00Z","started_at":null,"completed_at":null,
            "build":{"id":"bld_1","slug":"b1","status":"completed","conclusion":"success",
                "queued_at":null,"started_at":null,"completed_at":null},
            "infra":{},
            "deploy":{"id":"dep_1","slug":"d1","status":"running","conclusion":"unknown"},
            "awaiting_jit":null}"#;
        let rollout: Rollout = serde_json::from_str(wire).unwrap();
        assert_eq!(rollout.progress(), Progress::Running);
        assert_eq!(rollout.short_commit(), "0123456");
        assert_eq!(
            rollout.commit_info.as_ref().unwrap().subject(),
            "Fix the thing"
        );
        let stages: Vec<_> = rollout
            .stages()
            .map(|(kind, s)| (kind, s.progress()))
            .collect();
        assert_eq!(
            stages,
            [
                (StageKind::Build, Progress::Succeeded),
                (StageKind::Deploy, Progress::Running),
            ]
        );
        assert!(rollout.awaiting_jit.is_empty());
    }

    #[test]
    fn reads_how_a_rollout_ended() {
        let ended = |conclusion: &str| Progress::of("completed", conclusion);
        assert_eq!(ended("success"), Progress::Succeeded);
        assert_eq!(ended("canceled"), Progress::Canceled);
        assert_eq!(ended("failure"), Progress::Failed);
        assert_eq!(ended("rejected"), Progress::Failed);
        // Not something to call a success.
        assert_eq!(ended("something new"), Progress::Failed);
        assert_eq!(
            Progress::of("proposed", "unknown"),
            Progress::AwaitingApproval
        );
        assert_eq!(Progress::of("queued", "pending"), Progress::Waiting);
    }

    #[test]
    fn an_id_gets_its_prefix_once() {
        assert_eq!(full_id("00tt"), "roll_00tt");
        assert_eq!(full_id("roll_00tt"), "roll_00tt");
    }

    /// The dashboard's URLs omit the prefix the API includes.
    #[test]
    fn drops_the_id_prefix_for_the_url() {
        let rollout = rollout("roll_00tt2knrirfk1b3j4i5g", "staging");
        assert_eq!(rollout.short_id(), "00tt2knrirfk1b3j4i5g");
        assert_eq!(
            rollout.url("shop-a4b2"),
            "https://app.encore.dev/shop-a4b2/envs/staging/deploys/00tt2knrirfk1b3j4i5g"
        );
    }

    /// An id without the prefix is used as it is, rather than losing its first
    /// five characters to a blind slice.
    #[test]
    fn an_unprefixed_id_survives_intact() {
        assert_eq!(rollout("00tt2knr", "prod").short_id(), "00tt2knr");
    }

    /// `@primary` is resolved by the platform, so the URL names the environment
    /// that was actually deployed to and not the placeholder.
    #[test]
    fn the_url_names_the_environment_the_platform_resolved() {
        let rollout = rollout("roll_1", "prod");
        assert!(rollout.url("shop-a4b2").ends_with("/envs/prod/deploys/1"));
    }

    // -- the request -------------------------------------------------------

    use crate::config::PlatformConfig;
    use crate::test_server::{Fake, serve};

    const STARTED: &str = r#"{"ok":true,"data":{"id":"roll_1","env_name":"staging"}}"#;

    async fn client(replies: Vec<(u16, &str)>) -> (PlatformClient, Fake) {
        let (base, fake) = serve(replies).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        (client, fake)
    }

    fn token() -> Secret {
        Secret::new("tok".to_string())
    }

    #[tokio::test]
    async fn a_commit_is_sent_as_a_sha_with_an_empty_branch() {
        let (client, fake) = client(vec![(200, STARTED)]).await;
        let rollout = start(
            &client,
            &token(),
            "shop-a4b2",
            "staging",
            Source::Commit("0123456789abcdef0123456789abcdef01234567"),
            &Overrides::default(),
        )
        .await
        .unwrap();
        assert_eq!(rollout.env, "staging");

        let seen = &fake.requests()[0];
        assert_eq!(
            (seen.method.as_str(), seen.path.as_str()),
            ("POST", "/apps/shop-a4b2/envs/staging/rollouts")
        );
        // Both keys, always — the endpoint reads which one is populated.
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
        assert_eq!(body["sha"], "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(body["branch"], "");
    }

    #[tokio::test]
    async fn a_branch_is_sent_as_a_branch_with_an_empty_sha() {
        let (client, fake) = client(vec![(200, STARTED)]).await;
        start(
            &client,
            &token(),
            "shop-a4b2",
            "staging",
            Source::Branch("main"),
            &Overrides::default(),
        )
        .await
        .unwrap();

        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert_eq!(body["branch"], "main");
        assert_eq!(body["sha"], "");
    }

    /// `@primary` has to reach the platform intact: percent-encoding the `@`
    /// would make it a literal environment name, which no app has.
    #[tokio::test]
    async fn the_primary_placeholder_reaches_the_platform_unescaped() {
        let (client, fake) = client(vec![(200, STARTED)]).await;
        start(
            &client,
            &token(),
            "shop-a4b2",
            crate::logs::PRIMARY_ENV,
            Source::Branch("main"),
            &Overrides::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            fake.requests()[0].path,
            "/apps/shop-a4b2/envs/@primary/rollouts"
        );
    }

    /// A slug is checked before anything is sent, so a typo in `encore.app.json`
    /// does not become a request.
    #[tokio::test]
    async fn an_unusable_app_id_never_reaches_the_network() {
        let (client, fake) = client(vec![(200, STARTED)]).await;
        let err = start(
            &client,
            &token(),
            "../etc/passwd",
            "staging",
            Source::Branch("main"),
            &Overrides::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PlatformError::InvalidAppId { .. }));
        assert_eq!(fake.count(), 0);
    }

    #[tokio::test]
    async fn gets_a_rollout_by_either_spelling_of_its_id() {
        let (client, fake) = client(vec![(200, STARTED)]).await;
        get(&client, &token(), "shop-a4b2", "00tt").await.unwrap();
        get(&client, &token(), "shop-a4b2", "roll_00tt")
            .await
            .unwrap();
        let paths: Vec<_> = fake.requests().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            [
                "/apps/shop-a4b2/rollouts/roll_00tt",
                "/apps/shop-a4b2/rollouts/roll_00tt"
            ]
        );
    }

    #[tokio::test]
    async fn lists_with_only_the_filters_asked_for() {
        let page = r#"{"ok":true,"data":{"rollouts":[{"id":"roll_1","env_name":"staging"}],
            "total":1,"page":1,"page_size":20,"total_pages":1}}"#;
        let (client, fake) = client(vec![(200, page)]).await;
        let got = list(&client, &token(), "shop-a4b2", &Query::default())
            .await
            .unwrap();
        assert_eq!(got.rollouts[0].id, "roll_1");

        let query = Query {
            env: Some("pr 12"),
            state: Some(StateFilter::Succeeded),
            limit: 5,
            page: 2,
        };
        list(&client, &token(), "shop-a4b2", &query).await.unwrap();

        let seen = fake.requests();
        assert_eq!(seen[0].path, "/apps/shop-a4b2/rollouts2");
        assert_eq!(seen[0].query, "");
        assert_eq!(seen[1].query, "env=pr+12&status=successful&limit=5&page=2");
    }

    #[tokio::test]
    async fn asks_whether_an_app_has_been_deployed() {
        let (client, fake) = client(vec![
            (200, r#"{"ok":true,"data":{"deployed":true}}"#),
            (200, r#"{"ok":true,"data":{"deployed":false}}"#),
        ])
        .await;
        assert!(deployed(&client, &token(), "shop-a4b2").await.unwrap());
        assert!(!deployed(&client, &token(), "shop-a4b2").await.unwrap());
        assert_eq!(fake.requests()[0].path, "/apps/shop-a4b2/deployed");
    }

    /// Go encodes an empty page's slice as `null`.
    #[test]
    fn an_empty_page_is_empty() {
        let page: Page = serde_json::from_str(r#"{"rollouts":null,"total":0}"#).unwrap();
        assert!(page.rollouts.is_empty());
    }

    /// A redeploy names no version, and the overrides go as the platform's
    /// field names.
    #[tokio::test]
    async fn a_redeploy_and_its_overrides_are_sent_as_the_platform_names_them() {
        let (client, fake) = client(vec![(200, STARTED)]).await;
        let overrides = Overrides {
            skip_tests: true,
            force_rebuild: true,
            force_redeploy: true,
        };
        start(
            &client,
            &token(),
            "shop-a4b2",
            "staging",
            Source::Running,
            &overrides,
        )
        .await
        .unwrap();
        let body: serde_json::Value = serde_json::from_str(&fake.requests()[0].body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "sha": "", "branch": "", "latest_deploy": true,
                "skip_tests": true, "force_rebuild": true, "force_redeploy": true,
            })
        );
    }
}
