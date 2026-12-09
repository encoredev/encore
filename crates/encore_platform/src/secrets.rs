//! An app's secrets on the platform: where a value applies, and setting one.
//!
//! Entirely GraphQL. The REST secret routes still exist but read the abandoned
//! first-generation tables for any app on the current implementation, so they
//! report an app's secrets as empty; `POST /apps/{app}/secrets` is the one REST
//! write that is current, and it can only set every environment type at once.
//! GraphQL is the only interface that can express *which* environments a value
//! is for, which is the whole point of the command.
//!
//! # Nothing here reads a value back
//!
//! Deliberately. A secret's plaintext is reachable — `decryptSecretValue` — but
//! every call to it is a KMS decrypt and two audit records, and the platform's
//! KMS quota is a shared, contended resource. Listing therefore asks only for
//! metadata: which keys exist, and which environments each value covers. That
//! is what a person needs to see, and it costs no cryptographic operations at
//! all.

use serde::{Deserialize, Serialize};

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::error::PlatformError;
use crate::secret::Secret;

/// The key Encore Cloud stores a secret's values under: its name for an
/// app-wide secret, and `<service>.<name>` for a service's own — the key the
/// app's metadata gives it, and how the CLI writes it.
///
/// The platform's format, from its `appsecret2` package. Several services may
/// each have their own secret of one name, so the service is part of the key.
/// Neither a secret name nor a service name has a dot, so a key has one exactly
/// when it is a service's own secret.
pub fn key(service: Option<&str>, name: &str) -> String {
    match service {
        Some(service) => format!("{service}.{name}"),
        None => name.to_owned(),
    }
}

/// The service whose own secret `key` is, if any, and the secret's name: the
/// inverse of [`key`]. Any other key, `sqldb::<database>` included, names
/// itself.
pub fn split_key(key: &str) -> (Option<&str>, &str) {
    if key.starts_with(crate::secret_values::INFRA_PREFIX) {
        return (None, key);
    }
    key.split_once('.')
        .filter(|(service, name)| !service.is_empty() && !name.is_empty())
        .map_or((None, key), |(service, name)| (Some(service), name))
}

/// An environment type a secret value can be selected for.
///
/// These four spellings are the platform's selector vocabulary, which is *not*
/// the same as its environment-type vocabulary: an environment's own type is
/// `persistent` or `ephemeral` where a selector says `development` or
/// `preview`. Only the selector spellings appear here, since that is all this
/// module sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EnvType {
    Production,
    Development,
    Preview,
    /// Not an environment at all — a pseudo-environment for values that reach
    /// developers' own machines, and the tests the platform runs during a
    /// build.
    Local,
}

impl EnvType {
    /// Every type, in the order a listing should show them.
    pub const ALL: [EnvType; 4] = [
        EnvType::Production,
        EnvType::Development,
        EnvType::Preview,
        EnvType::Local,
    ];

    /// The selector spelling the platform expects.
    pub fn as_str(self) -> &'static str {
        match self {
            EnvType::Production => "production",
            EnvType::Development => "development",
            EnvType::Preview => "preview",
            EnvType::Local => "local",
        }
    }

    /// Parses a name a person might type, including the abbreviations the Go
    /// CLI accepted — those are in released scripts and documentation, so they
    /// keep working.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "production" | "prod" => Some(EnvType::Production),
            "development" | "dev" => Some(EnvType::Development),
            "preview" | "pr" | "ephemeral" => Some(EnvType::Preview),
            "local" => Some(EnvType::Local),
            _ => None,
        }
    }
}

impl std::fmt::Display for EnvType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a secret group's value applies to.
///
/// The union is tagged by `__typename`, which the query has to ask for
/// explicitly — GraphQL does not send it otherwise, and without it there is
/// nothing to tell the two shapes apart.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "__typename")]
pub enum Selector {
    /// Every environment of a type.
    #[serde(rename = "SecretSelectorEnvType")]
    EnvType {
        /// The platform's spelling. Kept as sent rather than parsed into
        /// [`EnvType`]: a type this CLI does not know about should still be
        /// shown rather than refused.
        kind: String,
    },
    /// One named environment, which overrides the value its type would get.
    #[serde(rename = "SecretSelectorSpecificEnv")]
    SpecificEnv { env: EnvRef },
}

impl Selector {
    /// The selector in the platform's own notation, as `secret list` shows it
    /// and as a conflict report names it.
    pub fn label(&self) -> String {
        match self {
            Selector::EnvType { kind } => format!("type:{kind}"),
            Selector::SpecificEnv { env } => format!("env:{}", env.name),
        }
    }
}

/// An environment, named and identified.
#[derive(Debug, Clone, Deserialize)]
pub struct EnvRef {
    pub id: String,
    pub name: String,
}

/// One secret group: a value, and the environments it applies to.
///
/// The value itself is absent by design — see the module documentation.
#[derive(Debug, Clone, Deserialize)]
pub struct Group {
    pub id: String,
    /// The group's version, for the optimistic-concurrency check on a write.
    pub etag: String,
    /// Set on a group left over from the retired archive feature. The platform
    /// no longer resolves such a group in any environment, so a listing has to
    /// say so rather than showing it as live.
    #[serde(default, rename = "archivedAt")]
    pub archived_at: Option<String>,
    #[serde(default)]
    pub selector: Vec<Selector>,
}

impl Group {
    /// Whether the platform still resolves this group anywhere.
    pub fn is_live(&self) -> bool {
        self.archived_at.is_none()
    }

    /// The group's selectors as a sorted set of labels.
    ///
    /// Sorted because a selector list is a set — the platform stores it as one,
    /// and two groups covering the same environments in a different order are
    /// the same group. This is what makes them comparable.
    pub fn selector_set(&self) -> Vec<String> {
        let mut labels: Vec<String> = self.selector.iter().map(Selector::label).collect();
        labels.sort();
        labels
    }
}

/// A secret, by name, and every group holding a value for it.
#[derive(Debug, Clone, Deserialize)]
pub struct SecretKey {
    pub key: String,
    #[serde(default)]
    pub groups: Vec<Group>,
}

impl SecretKey {
    /// Whether any live group holds a value for this key.
    pub fn has_any_value(&self) -> bool {
        self.groups.iter().any(Group::is_live)
    }

    /// Whether a live group covers `env_type`.
    pub fn covers(&self, env_type: EnvType) -> bool {
        self.groups.iter().filter(|g| g.is_live()).any(|group| {
            group.selector.iter().any(|selector| {
                matches!(selector, Selector::EnvType { kind } if kind == env_type.as_str())
            })
        })
    }

    /// The names of the individual environments a live group singles out.
    pub fn specific_envs(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .groups
            .iter()
            .filter(|g| g.is_live())
            .flat_map(|group| &group.selector)
            .filter_map(|selector| match selector {
                Selector::SpecificEnv { env } => Some(env.name.as_str()),
                Selector::EnvType { .. } => None,
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }
}

/// The selector fragment every query here shares.
///
/// `env { id name }` is what lets a listing print an environment's name instead
/// of its id, and lets `set --env` resolve a name without a second request.
const SELECTOR_FIELDS: &str = r#"
    selector {
      __typename
      ... on SecretSelectorEnvType { kind }
      ... on SecretSelectorSpecificEnv { env { id name } }
    }
"#;

/// What `list` asks for.
///
/// `keys: null` means every secret. Note what is *not* requested: `versions`
/// and `latestVersion`. `latestVersion` is a non-null field that errors when a
/// group has no live version, and a field error on a non-null field inside
/// `[SecretGroup!]!` would take the entire listing down with it — too much to
/// risk for a version count.
fn list_query() -> String {
    format!(
        r#"
query ListSecrets($slug: String!, $keys: [String!]) {{
  app(slug: $slug) {{
    secrets(keys: $keys) {{
      key
      groups {{
        id
        etag
        archivedAt
        {SELECTOR_FIELDS}
      }}
    }}
  }}
}}
"#
    )
}

/// What `set` needs before it can write: the app's platform id, the groups that
/// already hold this key, and — only when a name has to be resolved — the app's
/// environments.
///
/// `@include` keeps that last part off the wire when `set` was given only
/// environment *types*, which is the common case. The Go CLI fetched the
/// environment list unconditionally on every `secret set`.
fn targets_query() -> String {
    format!(
        r#"
query SecretTargets($slug: String!, $key: String!, $withEnvs: Boolean!) {{
  app(slug: $slug) {{
    id
    envs @include(if: $withEnvs) {{ id name }}
    secrets(keys: [$key]) {{
      key
      groups {{
        id
        etag
        archivedAt
        {SELECTOR_FIELDS}
      }}
    }}
  }}
}}
"#
    )
}

#[derive(Debug, Deserialize)]
struct AppReply<T> {
    app: T,
}

#[derive(Debug, Deserialize)]
struct SecretsField {
    secrets: Vec<SecretKey>,
}

/// Lists an app's secrets and where each one applies.
///
/// `keys` empty means every secret. Costs no KMS operations — only metadata is
/// requested.
pub async fn list(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    keys: &[String],
) -> Result<Vec<SecretKey>, PlatformError> {
    let variables = serde_json::json!({
        "slug": check_app_id(app)?,
        // Null rather than an empty list: an empty `keys` filter would match
        // nothing, where the intent is to match everything.
        "keys": if keys.is_empty() { None } else { Some(keys) },
    });

    let reply: AppReply<SecretsField> = client
        .graphql("ListSecrets", &list_query(), variables, token)
        .await?;
    Ok(reply.app.secrets)
}

/// What `set` resolved about the app before writing.
#[derive(Debug, Clone)]
pub struct Targets {
    /// The app's platform id, which is what the create mutation takes — not the
    /// slug the rest of the CLI calls an app id.
    pub app_id: String,
    /// The app's environments, if they were asked for.
    pub envs: Vec<EnvRef>,
    /// The groups already holding a value for this key.
    pub groups: Vec<Group>,
}

impl Targets {
    /// The id of the environment named `name`.
    pub fn env_id(&self, name: &str) -> Option<&str> {
        self.envs
            .iter()
            .find(|env| env.name == name)
            .map(|env| env.id.as_str())
    }

    /// Every environment name, for suggesting one after a typo.
    ///
    /// Owned, because the caller is building an error that outlives this.
    pub fn env_names(&self) -> Vec<String> {
        self.envs.iter().map(|env| env.name.clone()).collect()
    }

    /// The live group whose selectors are exactly `wanted`.
    ///
    /// An exact set match, because that is the only case where adding a version
    /// to an existing group does what the person asked for. A group that
    /// merely overlaps covers environments they did not name, and setting a
    /// value on it would change those too; the platform rejects the attempt to
    /// create a second group over the same environments, which is how that
    /// becomes a conflict report rather than a silent surprise.
    ///
    /// Archived groups are excluded — the platform resolves nothing through
    /// them, so a new version added to one would be invisible.
    pub fn matching_group(&self, wanted: &[String]) -> Option<&Group> {
        self.groups
            .iter()
            .filter(|group| group.is_live())
            .find(|group| group.selector_set() == wanted)
    }
}

#[derive(Debug, Deserialize)]
struct TargetsReply {
    id: String,
    #[serde(default)]
    envs: Vec<EnvRef>,
    #[serde(default)]
    secrets: Vec<SecretKey>,
}

/// Resolves what `set` needs to know: the app's platform id, the groups holding
/// `key`, and the app's environments when `with_envs` is set.
pub async fn targets(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    key: &str,
    with_envs: bool,
) -> Result<Targets, PlatformError> {
    let variables = serde_json::json!({
        "slug": check_app_id(app)?,
        "key": key,
        "withEnvs": with_envs,
    });

    let reply: AppReply<TargetsReply> = client
        .graphql("SecretTargets", &targets_query(), variables, token)
        .await?;

    Ok(Targets {
        app_id: reply.app.id,
        envs: reply.app.envs,
        // The filter is by key, so at most one entry comes back; a key with no
        // value yet returns none at all.
        groups: reply
            .app
            .secrets
            .into_iter()
            .find(|secret| secret.key == key)
            .map(|secret| secret.groups)
            .unwrap_or_default(),
    })
}

/// The environments a new group's value is for.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Coverage {
    /// Selector spellings, e.g. `development`.
    #[serde(rename = "envTypes")]
    pub env_types: Vec<String>,
    /// Environment ids.
    #[serde(rename = "envIDs")]
    pub env_ids: Vec<String>,
}

const CREATE_GROUP: &str = r#"
mutation CreateSecretGroup($input: CreateSecretGroups!) {
  createSecretGroups(input: $input) { id }
}
"#;

/// Creates a group holding `value` for everything `coverage` names.
///
/// `app_id` is the platform id from [`Targets::app_id`], not the app slug.
pub async fn create_group(
    client: &PlatformClient,
    token: &Secret,
    app_id: &str,
    key: &str,
    value: &Secret,
    coverage: &Coverage,
) -> Result<(), PlatformError> {
    let variables = serde_json::json!({
        "input": {
            "appID": app_id,
            "key": key,
            // One entry: this CLI sets one value for one set of environments.
            // The mutation takes several so a single transaction can seed an
            // app, which is what app creation uses it for.
            "entries": [{
                "plaintextValue": value.expose(),
                // Deprecated: a secret is documented where its code declares
                // it. Sent empty because platforms before
                // encoredev/platform#2873 require it.
                "description": "",
                "envTypes": coverage.env_types,
                "envIDs": coverage.env_ids,
            }],
        },
    });

    // The reply is the created groups; nothing here needs them.
    let _: serde_json::Value = client
        .graphql("CreateSecretGroup", CREATE_GROUP, variables, token)
        .await?;
    Ok(())
}

const CREATE_VERSION: &str = r#"
mutation CreateSecretVersion($input: CreateSecretVersion!) {
  createSecretVersion(input: $input) { id }
}
"#;

/// Adds a new value to an existing group, replacing what it held.
///
/// `etag` is the one read alongside the group: if the group changed in between,
/// the platform refuses rather than writing a value over a group that may no
/// longer cover what the caller thought.
pub async fn create_version(
    client: &PlatformClient,
    token: &Secret,
    group_id: &str,
    value: &Secret,
    etag: &str,
) -> Result<(), PlatformError> {
    let variables = serde_json::json!({
        "input": {
            "groupID": group_id,
            "plaintextValue": value.expose(),
            "etag": etag,
        },
    });

    let _: serde_json::Value = client
        .graphql("CreateSecretVersion", CREATE_VERSION, variables, token)
        .await?;
    Ok(())
}

const DESTROY_GROUP: &str = r#"
mutation DestroySecretGroup($input: UpdateSecretGroup!) {
  updateSecretGroup(input: $input) { id }
}
"#;

/// Destroys a group: the value's ciphertext is erased and the group stops
/// applying anywhere.
///
/// This is what the platform means by deleting a secret — there is no `destroy`
/// mutation, and archiving was retired. The reply asks only for the id, because
/// a destroyed group has no live version and the `latestVersion` field would
/// error.
pub async fn destroy_group(
    client: &PlatformClient,
    token: &Secret,
    group_id: &str,
) -> Result<(), PlatformError> {
    let variables = serde_json::json!({
        "input": {
            "id": group_id,
            "delete": true,
        },
    });

    let _: serde_json::Value = client
        .graphql("DestroySecretGroup", DESTROY_GROUP, variables, token)
        .await?;
    Ok(())
}

/// The prefix every secret group id carries.
pub const GROUP_ID_PREFIX: &str = "secgrp_";

/// A refusal because the environments asked for are already covered.
///
/// The platform allows only one live group per key per selector, since two
/// values for one environment would have no defined winner. This is the payload
/// it attaches to the refusal, naming the groups in the way.
#[derive(Debug, Clone, Deserialize)]
pub struct Conflict {
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(default, rename = "Conflicts")]
    pub groups: Vec<ConflictingGroup>,
}

/// One group standing in the way, and which of its selectors overlap.
#[derive(Debug, Clone, Deserialize)]
pub struct ConflictingGroup {
    #[serde(rename = "GroupID")]
    pub group_id: String,
    #[serde(default, rename = "Conflicts")]
    pub selectors: Vec<String>,
}

impl Conflict {
    /// Reads the conflict payload out of a refusal, if that is what it is.
    ///
    /// The platform serializes its own Go struct here with no field tags, so
    /// the keys are Go field names — capitalized, and `Conflicts` at both
    /// levels meaning two different things.
    pub fn of(err: &PlatformError) -> Option<Self> {
        let PlatformError::GraphQl { errors, .. } = err else {
            return None;
        };
        errors.0.iter().find_map(|error| {
            let payload = error.extensions.get("conflict")?;
            serde_json::from_value(payload.clone()).ok()
        })
    }
}

/// Whether a refusal is the optimistic-concurrency check failing — the group
/// changed between reading its etag and writing to it.
///
/// Matched on the message because the platform sends no code for this one; the
/// only structured extension on a secret refusal is the conflict payload above.
pub fn is_stale_etag(err: &PlatformError) -> bool {
    let PlatformError::GraphQl { errors, .. } = err else {
        return false;
    };
    errors
        .0
        .iter()
        .any(|error| error.message.contains("etag mismatch"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphql::{GraphQlError, GraphQlErrors};

    #[test]
    fn a_service_own_secret_is_keyed_by_its_service() {
        assert_eq!(key(None, "SigningKey"), "SigningKey");
        assert_eq!(key(Some("users"), "SigningKey"), "users.SigningKey");
        for (stored, service, name) in [
            ("SigningKey", None, "SigningKey"),
            ("users.SigningKey", Some("users"), "SigningKey"),
            // Not a service's own secret.
            ("sqldb::orders", None, "sqldb::orders"),
            (".SigningKey", None, ".SigningKey"),
            ("users.", None, "users."),
        ] {
            assert_eq!(split_key(stored), (service, name), "{stored}");
        }
    }

    fn decode(json: &str) -> Vec<SecretKey> {
        let reply: AppReply<SecretsField> = serde_json::from_str(json).unwrap();
        reply.app.secrets
    }

    #[test]
    fn parses_every_name_the_go_cli_accepted() {
        for (input, expected) in [
            ("production", EnvType::Production),
            ("prod", EnvType::Production),
            ("development", EnvType::Development),
            ("dev", EnvType::Development),
            ("preview", EnvType::Preview),
            ("pr", EnvType::Preview),
            ("ephemeral", EnvType::Preview),
            ("local", EnvType::Local),
        ] {
            assert_eq!(EnvType::parse(input), Some(expected), "{input}");
        }
        assert_eq!(EnvType::parse("staging"), None);
        assert_eq!(EnvType::parse(""), None);
    }

    /// The selector spellings are what the platform matches, so a rename here
    /// would silently target the wrong environments.
    #[test]
    fn spells_selectors_the_way_the_platform_stores_them() {
        assert_eq!(EnvType::Production.as_str(), "production");
        assert_eq!(EnvType::Development.as_str(), "development");
        assert_eq!(EnvType::Preview.as_str(), "preview");
        assert_eq!(EnvType::Local.as_str(), "local");
    }

    /// A real reply, with both selector shapes.
    const WIRE: &str = r#"{"app":{"secrets":[
        {"key":"SigningKey","groups":[
            {"id":"secgrp_1","etag":"aa","archivedAt":null,
             "selector":[{"__typename":"SecretSelectorEnvType","kind":"production"}]},
            {"id":"secgrp_2","etag":"bb","archivedAt":null,
             "selector":[{"__typename":"SecretSelectorEnvType","kind":"development"},
                         {"__typename":"SecretSelectorEnvType","kind":"local"}]},
            {"id":"secgrp_3","etag":"cc","archivedAt":null,
             "selector":[{"__typename":"SecretSelectorSpecificEnv",
                          "env":{"id":"env_9","name":"staging"}}]}]}]}}"#;

    #[test]
    fn decodes_both_selector_shapes() {
        let secrets = decode(WIRE);
        assert_eq!(secrets.len(), 1);
        let secret = &secrets[0];
        assert!(secret.covers(EnvType::Production));
        assert!(secret.covers(EnvType::Development));
        assert!(secret.covers(EnvType::Local));
        assert!(!secret.covers(EnvType::Preview));
        assert_eq!(secret.specific_envs(), vec!["staging"]);
    }

    /// The union cannot be decoded without `__typename`, which is why every
    /// query here asks for it.
    #[test]
    fn a_selector_without_its_typename_is_refused() {
        let wire = r#"{"app":{"secrets":[{"key":"K","groups":[
            {"id":"secgrp_1","etag":"a","selector":[{"kind":"production"}]}]}]}}"#;
        let reply: Result<AppReply<SecretsField>, _> = serde_json::from_str(wire);
        assert!(reply.is_err());
    }

    /// An archived group is a leftover from a retired feature: the platform
    /// resolves nothing through it, so it must not count as a value.
    #[test]
    fn an_archived_group_holds_no_live_value() {
        let wire = r#"{"app":{"secrets":[{"key":"K","groups":[
            {"id":"secgrp_1","etag":"a","archivedAt":"2024-01-01T00:00:00Z",
             "selector":[{"__typename":"SecretSelectorEnvType","kind":"production"}]}]}]}}"#;
        let secret = &decode(wire)[0];
        assert!(!secret.has_any_value());
        assert!(!secret.covers(EnvType::Production));
        assert!(!secret.groups[0].is_live());
    }

    #[test]
    fn a_key_with_no_groups_covers_nothing() {
        let wire = r#"{"app":{"secrets":[{"key":"K","groups":[]}]}}"#;
        let secret = &decode(wire)[0];
        assert!(!secret.has_any_value());
        assert!(EnvType::ALL.iter().all(|t| !secret.covers(*t)));
        assert!(secret.specific_envs().is_empty());
    }

    /// Selector order is not meaningful, so the comparison that decides between
    /// adding a version and creating a group must not depend on it.
    #[test]
    fn a_selector_set_is_order_insensitive() {
        let secrets = decode(WIRE);
        let group = &secrets[0].groups[1];
        assert_eq!(group.selector_set(), vec!["type:development", "type:local"]);

        let targets = Targets {
            app_id: "app_1".into(),
            envs: vec![],
            groups: secrets[0].groups.clone(),
        };
        let wanted = vec!["type:local".to_owned(), "type:development".to_owned()];
        let mut sorted = wanted.clone();
        sorted.sort();
        assert_eq!(targets.matching_group(&sorted).unwrap().id, "secgrp_2");
    }

    /// A group covering more than was asked for is not a match: adding a version
    /// to it would change environments the person never named.
    #[test]
    fn an_overlapping_group_is_not_a_match() {
        let secrets = decode(WIRE);
        let targets = Targets {
            app_id: "app_1".into(),
            envs: vec![],
            groups: secrets[0].groups.clone(),
        };
        assert!(targets.matching_group(&["type:local".to_owned()]).is_none());
    }

    #[test]
    fn resolves_an_environment_name_to_its_id() {
        let targets = Targets {
            app_id: "app_1".into(),
            envs: vec![
                EnvRef {
                    id: "env_9".into(),
                    name: "staging".into(),
                },
                EnvRef {
                    id: "env_8".into(),
                    name: "prod".into(),
                },
            ],
            groups: vec![],
        };
        assert_eq!(targets.env_id("staging"), Some("env_9"));
        assert_eq!(targets.env_id("nope"), None);
        assert_eq!(targets.env_names(), vec!["staging", "prod"]);
    }

    /// The environment list is omitted from the reply when the query did not
    /// ask for it, so it must decode as absent rather than fail.
    #[test]
    fn decodes_a_reply_that_left_the_environments_out() {
        let wire = r#"{"app":{"id":"app_1","secrets":[]}}"#;
        let reply: AppReply<TargetsReply> = serde_json::from_str(wire).unwrap();
        assert_eq!(reply.app.id, "app_1");
        assert!(reply.app.envs.is_empty());
    }

    fn graphql_error(message: &str, extensions: serde_json::Value) -> PlatformError {
        let error: GraphQlError = serde_json::from_value(serde_json::json!({
            "message": message,
            "extensions": extensions,
        }))
        .unwrap();
        PlatformError::GraphQl {
            operation: "CreateSecretGroup".to_owned(),
            errors: GraphQlErrors(vec![error]),
        }
    }

    /// The platform serializes a Go struct with no JSON tags here, so the field
    /// names are capitalized and `Conflicts` means two different things at the
    /// two levels. Decoding it is the only way to name the groups in the way.
    #[test]
    fn reads_the_conflict_payload_the_platform_actually_sends() {
        let err = graphql_error(
            "secret group conflicts: [type:development]",
            serde_json::json!({"conflict": {
                "AppID": "app_1",
                "Key": "SigningKey",
                "Conflicts": [{"GroupID": "secgrp_2", "Conflicts": ["type:development"]}]
            }}),
        );

        let conflict = Conflict::of(&err).expect("a conflict payload");
        assert_eq!(conflict.key, "SigningKey");
        assert_eq!(conflict.groups.len(), 1);
        assert_eq!(conflict.groups[0].group_id, "secgrp_2");
        assert_eq!(conflict.groups[0].selectors, vec!["type:development"]);
    }

    #[test]
    fn an_unrelated_refusal_carries_no_conflict() {
        let err = graphql_error("something else", serde_json::json!({"code": "VALIDATION"}));
        assert!(Conflict::of(&err).is_none());
        assert!(!is_stale_etag(&err));
    }

    #[test]
    fn recognises_the_concurrent_modification_refusal() {
        let err = graphql_error(
            "validation error: field etag: conflict: concurrent modification detected (etag mismatch)",
            serde_json::json!({}),
        );
        assert!(is_stale_etag(&err));
        assert!(Conflict::of(&err).is_none());
    }

    /// Every query has to name the fields the decoders above require, and
    /// `__typename` is the one that is easy to drop.
    #[test]
    fn every_query_asks_for_the_union_tag() {
        for query in [list_query(), targets_query()] {
            assert!(query.contains("__typename"), "{query}");
            assert!(query.contains("SecretSelectorSpecificEnv"), "{query}");
            assert!(query.contains("env { id name }"), "{query}");
        }
    }

    /// The environment list is the expensive part of the `set` query and is
    /// only needed when a name has to be resolved.
    #[test]
    fn the_environment_list_is_conditional() {
        assert!(targets_query().contains("envs @include(if: $withEnvs)"));
    }
}
