//! An app's environments, as far as this CLI needs them.
//!
//! [`list`] is what `encore env list` shows. The other two questions are asked
//! only to explain a failure — which is why neither is on any command's happy
//! path.
//!
//! [`get`] answers whether an environment has anything running. The log stream
//! endpoint reports every failure it cannot classify as a bare `internal` with
//! no detail (see [`crate::logs`]), and "this environment has never been
//! deployed to" is the commonest of those, so the state has to be fetched
//! separately to tell the two apart.
//!
//! [`names`] answers what environments there are, for a message suggesting what
//! a mistyped one probably meant.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;

/// An environment as the platform describes it.
///
/// Deliberately partial: the platform sends a large record here — routes,
/// frontend domains, metrics integrations — and decoding fields nothing reads
/// would only create things to keep in step.
#[derive(Debug, Clone, Deserialize)]
pub struct Env {
    /// The environment's name, which the wire calls `slug`.
    #[serde(rename = "slug")]
    pub name: String,
    pub state: EnvState,
    /// Where the environment runs: `encore`, `gcp`, `aws`, `azure` or
    /// `local-k8s`. `encore` means Encore Cloud's own infrastructure, which the
    /// account holder has no direct access to.
    #[serde(default)]
    pub cloud: String,
}

/// The value [`Env::cloud`] takes for an environment on Encore Cloud's own
/// infrastructure, as opposed to one deployed into the user's cloud account.
pub const ENCORE_CLOUD: &str = "encore";

/// What the environment is doing.
#[derive(Debug, Clone, Deserialize)]
pub struct EnvState {
    #[serde(rename = "type")]
    pub kind: StateKind,
}

/// The states the platform reports, from its own `StateType` constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateKind {
    /// Something is deployed and running.
    Ready,
    Deploying,
    DeployFailed,
    Building,
    BuildFailed,
    /// Nothing has been deployed, or nothing is left running.
    Inactive,
    Deleted,
    Paused,
    /// A state this client does not know. An unrecognized value is not an error
    /// here: the platform may add states, and treating a new one as a decode
    /// failure would turn a diagnostic aid into a second failure.
    #[serde(other)]
    Unknown,
}

impl StateKind {
    /// Whether there is a running deployment — which is where logs come from.
    ///
    /// [`Unknown`](StateKind::Unknown) counts as running, so that a state this
    /// client has not heard of never produces a confident claim that nothing is
    /// deployed.
    pub fn is_running(self) -> bool {
        matches!(self, StateKind::Ready | StateKind::Unknown)
    }

    /// Why there is nothing running, as a clause to put after an environment's
    /// name — "staging has never been deployed to".
    ///
    /// Worth distinguishing because the states call for different things: a
    /// deploy in flight wants waiting out, a failed one wants looking at, and a
    /// paused one wants resuming. `None` for the two states that *are* running,
    /// which have no such clause to offer.
    pub fn describe(self) -> Option<&'static str> {
        match self {
            StateKind::Ready | StateKind::Unknown => None,
            StateKind::Inactive => Some("has never been deployed to"),
            StateKind::Deploying => Some("is still being deployed to"),
            StateKind::Building => Some("is still building"),
            StateKind::DeployFailed => Some("has no running deploy — the last one failed"),
            StateKind::BuildFailed => Some("has no running deploy — the last build failed"),
            StateKind::Paused => Some("is paused"),
            StateKind::Deleted => Some("has been deleted"),
        }
    }
}

/// Looks up one environment of an app.
///
/// `env` is a name, an environment id, or [`logs::PRIMARY_ENV`](crate::logs::PRIMARY_ENV).
pub async fn get(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    env: &str,
) -> Result<Env, PlatformError> {
    let path = format!("/apps/{}/envs/{}", check_app_id(app)?, path_segment(env));
    client.get(&path, Some(token)).await
}

/// Current public routes of an environment, also available on the list endpoint.
pub async fn listed(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    env: &str,
) -> Result<Listed, PlatformError> {
    let path = format!("/apps/{}/envs/{}", check_app_id(app)?, path_segment(env));
    client.get(&path, Some(token)).await
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct StaticFrontend {
    pub name: String,
    /// Absent until the route is provisioned.
    #[serde(default)]
    pub url: String,
}

/// An environment as [`list`] reports it.
///
/// Every field but the name is defaulted rather than required, as [`names`]
/// decodes only the name: a field missing from one record must not cost the
/// whole listing.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Listed {
    /// The platform's id for it, `env_…`.
    #[serde(default)]
    pub id: String,
    /// Its name, which the wire calls `slug`.
    #[serde(rename = "slug")]
    pub name: String,
    /// `production`, `persistent` or `ephemeral` (a preview environment).
    #[serde(default, rename = "type")]
    pub kind: String,
    /// Where it runs: see [`Env::cloud`].
    #[serde(default)]
    pub cloud: String,
    /// What it is doing, as the platform names its states: `ready`,
    /// `deploying`, `deploy_failed`, …. Kept as the platform's word rather
    /// than a [`StateKind`], so that a state this client has not heard of is
    /// still shown as what it is.
    #[serde(default, deserialize_with = "state_name")]
    pub state: String,
    /// The host it serves the app at over HTTPS, without the scheme, which
    /// the platform strips; empty when it has none yet.
    #[serde(default, rename = "primary_route")]
    pub route: String,
    #[serde(default)]
    pub static_frontends: Vec<StaticFrontend>,
    #[serde(default)]
    pub gateway_urls: BTreeMap<String, String>,
}

/// Reads `{"type": "ready", …}` as `"ready"`.
fn state_name<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct State {
        #[serde(default, rename = "type")]
        kind: String,
    }
    Ok(Option::<State>::deserialize(deserializer)?
        .map(|state| state.kind)
        .unwrap_or_default())
}

/// Every environment an app has, production first and the rest by name, as
/// the platform orders them.
pub async fn list(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
) -> Result<Vec<Listed>, PlatformError> {
    let path = format!("/apps/{}/envs", check_app_id(app)?);
    client.get(&path, Some(token)).await
}

/// The names of every environment an app has, for a message suggesting what a
/// mistyped one probably meant.
///
/// Decodes only the name rather than reusing [`Env`]: a required field missing
/// from any one record would turn a suggestion into a second failure.
pub async fn names(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
) -> Result<Vec<String>, PlatformError> {
    #[derive(Deserialize)]
    struct Named {
        #[serde(rename = "slug")]
        name: String,
    }

    let path = format!("/apps/{}/envs", check_app_id(app)?);
    let listed: Vec<Named> = client.get(&path, Some(token)).await?;
    Ok(listed.into_iter().map(|env| env.name).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(json: &str) -> StateKind {
        serde_json::from_str::<Env>(json).unwrap().state.kind
    }

    /// The record the platform sends carries far more than this; what is
    /// read is read, and a record missing all but its name still lists.
    #[test]
    fn lists_what_each_environment_record_says() {
        let listed: Vec<Listed> = serde_json::from_str(
            r#"[
                {"id":"env_1","slug":"production","type":"production","cloud":"gcp",
                 "state":{"type":"ready","running_commit":null},
                 "primary_route":"prod-shop-a4b2.encr.app","gateway_urls":{"api":"https://api.edge.test"},"static_frontends":[{"name":"web","url":"https://shop.example"}],"approve_infra":false},
                {"slug":"pr-12"}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            listed,
            [
                Listed {
                    id: "env_1".into(),
                    name: "production".into(),
                    kind: "production".into(),
                    cloud: "gcp".into(),
                    state: "ready".into(),
                    route: "prod-shop-a4b2.encr.app".into(),
                    gateway_urls: BTreeMap::from([("api".into(), "https://api.edge.test".into())]),
                    static_frontends: vec![StaticFrontend {
                        name: "web".into(),
                        url: "https://shop.example".into()
                    }],
                },
                Listed {
                    id: String::new(),
                    name: "pr-12".into(),
                    kind: String::new(),
                    cloud: String::new(),
                    state: String::new(),
                    route: String::new(),
                    static_frontends: vec![],
                    gateway_urls: BTreeMap::new(),
                },
            ]
        );
    }

    #[test]
    fn reads_the_states_the_platform_sends() {
        assert_eq!(
            state(r#"{"slug":"prod","state":{"type":"ready"}}"#),
            StateKind::Ready
        );
        assert_eq!(
            state(r#"{"slug":"staging","state":{"type":"inactive"}}"#),
            StateKind::Inactive
        );
        assert_eq!(
            state(r#"{"slug":"prod","state":{"type":"deploy_failed"}}"#),
            StateKind::DeployFailed
        );
    }

    /// A state added to the platform later must not become a decode error — the
    /// only caller is diagnosing someone else's failure, and failing there would
    /// replace a real message with a worse one.
    #[test]
    fn tolerates_a_state_it_has_not_heard_of() {
        let kind = state(r#"{"slug":"prod","state":{"type":"hibernating"}}"#);
        assert_eq!(kind, StateKind::Unknown);
        assert!(
            kind.is_running(),
            "an unknown state must not claim nothing is deployed"
        );
    }

    /// Every state that is not running has something to say, and the two that
    /// are running say nothing — so a caller can use the `Option` as the test.
    #[test]
    fn describes_exactly_the_states_that_are_not_running() {
        for kind in [
            StateKind::Ready,
            StateKind::Unknown,
            StateKind::Inactive,
            StateKind::Deploying,
            StateKind::Building,
            StateKind::DeployFailed,
            StateKind::BuildFailed,
            StateKind::Paused,
            StateKind::Deleted,
        ] {
            assert_eq!(
                kind.describe().is_none(),
                kind.is_running(),
                "{kind:?} disagrees with itself"
            );
        }
    }

    #[test]
    fn reads_where_the_environment_runs() {
        let env: Env =
            serde_json::from_str(r#"{"slug":"staging","state":{"type":"ready"},"cloud":"encore"}"#)
                .unwrap();
        assert_eq!(env.cloud, ENCORE_CLOUD);
    }

    #[test]
    fn only_a_ready_environment_is_running() {
        assert!(StateKind::Ready.is_running());
        for idle in [
            StateKind::Inactive,
            StateKind::Deploying,
            StateKind::Building,
            StateKind::BuildFailed,
            StateKind::DeployFailed,
            StateKind::Deleted,
            StateKind::Paused,
        ] {
            assert!(!idle.is_running(), "{idle:?} should not count as running");
        }
    }

    // -- listing names -----------------------------------------------------

    use crate::PlatformClient;
    use crate::config::PlatformConfig;
    use crate::test_server::serve;

    async fn client(replies: Vec<(u16, &str)>) -> PlatformClient {
        let (base, _) = serve(replies).await;
        PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap()
    }

    #[tokio::test]
    async fn lists_the_names_of_every_environment() {
        let wire = r#"{"ok":true,"data":[
            {"id":"env-1","slug":"prod"},{"id":"env-2","slug":"staging"}]}"#;
        let client = client(vec![(200, wire)]).await;
        let names = names(&client, &Secret::new("tok".to_string()), "shop-a4b2")
            .await
            .unwrap();
        assert_eq!(names, vec!["prod".to_owned(), "staging".to_owned()]);
    }

    /// A missing field must not lose the whole list: the caller is building a
    /// suggestion, and failing there would replace a real message with a worse
    /// one.
    #[tokio::test]
    async fn a_partial_record_still_yields_its_name() {
        let wire = r#"{"ok":true,"data":[{"slug":"prod"}]}"#;
        let client = client(vec![(200, wire)]).await;
        let names = names(&client, &Secret::new("tok".to_string()), "shop-a4b2")
            .await
            .unwrap();
        assert_eq!(names, vec!["prod".to_owned()]);
    }

    /// The extra fields the platform really sends are ignored, not refused.
    #[test]
    fn ignores_everything_it_does_not_need() {
        let wire = r#"{"id":"env-1","slug":"prod","type":"production","cloud":"gcp",
            "state":{"type":"ready","running_commit":null},"primary_route":"x.encr.app",
            "approve_infra":false,"icon":"","color":""}"#;
        assert_eq!(state(wire), StateKind::Ready);
    }
}
