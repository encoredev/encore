//! `encore secret` — the values an app's `secret` declarations resolve to.
//!
//! Secrets are configured in two places:
//!
//! * **Encore Cloud** holds the values deployed environments use, shared with
//!   everyone who can see the app. `--type` and `--env` write there.
//! * **User secrets**, in `secrets.user.toml`, hold the values *this machine*
//!   uses, and nothing uploads them. `--user` writes there, and is the default
//!   target: the direction that can affect other people is the one you have to
//!   name, because typing a production value into your own working copy is
//!   recoverable where the reverse is an incident.
//!
//! `set` and `unset` take the same target flags and read them with the same
//! code, so the pair is symmetric: whatever one wrote, the other removes.
//!
//! # Which secret a name means
//!
//! A name selects exactly one key and nothing is inferred from the app: a bare
//! `SigningKey` is the app-wide secret, and a service's own is written
//! `users.SigningKey` or `--service users SigningKey`. The app's declarations
//! are then used to *check* the key, never to choose it, so the same command
//! means the same thing whatever the app happens to declare — and whichever
//! CLI runs it. `set` refuses a key nothing declares as undefined, which is
//! where a bare name that only a service declares gets pointed at `--service`.
//! `unset` removes whatever is stored and says the same only when nothing was.
//!
//! Only the cloud half needs an account, which is why the family is not filed
//! under `encore platform`: `secret list` is useful without one, and `secret set
//! --user` works on a plane.

pub mod list;
pub mod set;
mod target;
pub mod unset;

use std::path::{Path, PathBuf};

use clap::Subcommand;
use encore_lib::manifest::ManifestError;
use encore_lib::paths::RootError;
use encore_lib::secrets_user::{self, Scope};
use encore_parser::ParseSession;
use encore_parser::ir::SecretScope;
use encore_parser::secrets::{SecretDecl, is_secret_name};
use encore_parser::service::is_reserved_component_name;
use encore_parser::services::{ServicesError, service_names};
use encore_platform::secrets::{self as cloud_secrets, Coverage, SecretKey, Targets};
use encore_platform::{AuthError, PlatformError, Secret};

use crate::located::Located;
use crate::report::{Hint, Out, Streams, listed, no_such, no_such_env};
use crate::session::Session;
use crate::term::Answer;

/// The `encore secret` subcommands.
///
/// Declared in alphabetical order because clap lists them in declaration order,
/// so this is what `encore secret --help` shows. Keep new ones in place rather
/// than appending them.
#[derive(Subcommand)]
pub enum SecretCommands {
    /// Remove a secret value from Encore Cloud by ID
    ///
    /// Legacy alias for `unset --group`, kept for compatibility with older scripts.
    #[command(hide = true)]
    Delete(unset::Delete),

    /// List secrets
    ///
    /// Show which secrets have values on the Encore Platform and on this machine.
    /// Secret values are never printed.
    #[command(alias = "ls")]
    List(list::List),

    /// Set a secret value
    ///
    /// Writes to this machine's user secrets by default. Pass --type or --env
    /// to set a value on the Encore Platform instead. Reads the value from stdin or
    /// prompts without echoing in an interactive terminal.
    Set(set::Set),

    /// Remove a secret value
    ///
    /// Mirrors `set` with the same target flags: whatever `set --type dev`
    /// wrote, `unset --type dev` removes. Removes this machine's user secret
    /// by default.
    Unset(unset::Unset),
}

/// Runs an `encore secret` subcommand.
pub fn run(cmd: SecretCommands) -> anyhow::Result<()> {
    match cmd {
        SecretCommands::Delete(args) => unset::run_delete(args),
        SecretCommands::List(args) => list::run(args),
        SecretCommands::Set(args) => set::run(args),
        SecretCommands::Unset(args) => unset::run(args),
    }
}

/// What went wrong working with secrets.
///
/// One enum for the family: the commands share their failures almost entirely,
/// and four near-identical enums would drift.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    #[error(transparent)]
    Platform(#[from] PlatformError),

    #[error(transparent)]
    UserFile(#[from] secrets_user::Error),

    #[error("this app is not linked to the Encore Platform")]
    NotLinked,

    #[error("no environment specified for {name}")]
    NoDestination { name: String },

    #[error("--user sets a local user secret and cannot be combined with {other}")]
    UserWithCloud { other: String },

    #[error(
        "{written} specifies service {qualifier:?}, which conflicts with --service {service:?}"
    )]
    ServiceTwice {
        written: String,
        qualifier: String,
        service: String,
    },

    /// A service named with a name no component may have (parser ADR 0017):
    /// in `secrets.user.toml`, `[shared]` is the app-wide secrets' table, so
    /// a service named that would read and write those.
    #[error("service name {service:?} is reserved")]
    ReservedService { service: String },

    /// A key the app does not declare. `detail` says what it does declare
    /// instead, which is the useful half.
    #[error("undefined secret: {detail}")]
    Undefined {
        detail: String,
        hint: String,
        /// Whether the name is declared, only not under this key — in a
        /// service, say, when the app-wide one was named.
        elsewhere: bool,
    },

    /// The app has errors, so a key missing from its declarations may only be
    /// declared somewhere that could not be read.
    #[error(
        "{key} is not among the app's declared secrets, and the app has errors so the list may be incomplete"
    )]
    Unchecked { key: String },

    #[error("no secret name provided and no interactive terminal is available")]
    NameRequired,

    #[error("{flag} requires a secret name")]
    NameRequiredFor { flag: &'static str },

    #[error("{id} does not match any secret value in this app")]
    NoSuchGroup { id: String },

    #[error("{}", missing_values(*count))]
    Missing { count: usize },

    #[error("{}", no_such("this app has no service named", service, found))]
    NoSuchService {
        service: String,
        /// The services that were found, named in the message.
        found: Vec<String>,
    },

    /// A service configuration that does not parse, met while checking
    /// `--service`.
    #[error("cannot verify --service because {path} failed to parse: {reason}")]
    BadServiceConfig { path: String, reason: String },

    /// The app's services could not be established, so there is nothing to
    /// check `--service` against.
    #[error("cannot verify --service: {reason}")]
    ServicesUnknown { reason: String },

    #[error("{value:?} is not a valid environment type")]
    NoSuchType { value: String },

    #[error("{}", no_such_env(app, env, found))]
    NoSuchEnv {
        app: String,
        env: String,
        /// The app's environments, named in the message.
        found: Vec<String>,
    },

    #[error("{name:?} is not a valid secret name")]
    UnusableName { name: String },

    #[error("{id:?} is not a valid secret group ID")]
    NotAGroupId { id: String },

    #[error("{id} does not belong to secret {name}")]
    NotThisSecrets { id: String, name: String },

    #[error("removing {id} requires confirmation, but no interactive terminal is available")]
    NeedsYes { id: String },

    #[error("{name} has no user secret value{scope}")]
    NoUserValue { name: String, scope: String },

    #[error("{}", no_cloud_value(name, covering, holders))]
    NoCloudValue {
        name: String,
        /// The selectors that were named.
        covering: Vec<String>,
        /// Live groups covering part of what was named, already rendered.
        holders: Vec<String>,
    },

    #[error("{key} already has a value covering {}", listed(covering))]
    Conflict {
        key: String,
        covering: Vec<String>,
        /// The groups in the way, rendered for the hint.
        groups: Vec<String>,
    },

    #[error("{key} changed on the Encore Platform while this value was being set")]
    Stale { key: String },

    /// Everything that is not this command's own failure.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Hint for SecretError {
    fn hint(&self) -> Option<&str> {
        match self {
            // Deliberately not mentioning `--user` here: this is also
            // reached by `--group` and by a `set` that named the cloud on
            // purpose, where a user secret is not an alternative to anything.
            SecretError::NotLinked => {
                Some("run `encore platform link` to connect this app to the Encore Platform")
            }
            SecretError::NoDestination { .. } => {
                Some("pass --type or --env to specify target environments")
            }
            SecretError::UserWithCloud { .. } => {
                Some("set local user secrets and Encore Platform secrets in separate commands")
            }
            SecretError::ServiceTwice { .. } => {
                Some("specify the service once, either as service.Name or with --service")
            }
            SecretError::ReservedService { .. } => Some("omit --service for an app-wide secret"),
            SecretError::Undefined { hint, .. } => Some(hint),
            SecretError::NoSuchService { .. } => {
                Some("specify the service that declares this secret")
            }
            SecretError::BadServiceConfig { .. }
            | SecretError::ServicesUnknown { .. }
            | SecretError::Unchecked { .. } => Some(
                "run `encore check` to see app errors, or pass --undeclared to skip validation",
            ),
            SecretError::NameRequired => {
                Some("specify a secret name, e.g. `encore secret set <name>`")
            }
            SecretError::NameRequiredFor { .. } => Some(
                "without a secret name, `encore secret set` prompts for missing local user secrets",
            ),
            SecretError::NoSuchGroup { .. } => {
                Some("run `encore secret list <name>` to view secret group IDs")
            }
            SecretError::Missing { .. } => Some(
                "run `encore secret set` to set a value (use --type or --env for the Encore Platform)",
            ),
            SecretError::NoSuchType { .. } => {
                Some("valid environment types are: prod, dev, preview, local")
            }
            SecretError::NoSuchEnv { .. } => Some(
                "run `encore secret list` to see environments with values, or check the Platform Dashboard",
            ),
            SecretError::UnusableName { .. } => Some(
                "secret names must be valid identifiers (letters, digits, underscores; starting with a letter or underscore), or `service.Name` for a service secret",
            ),
            SecretError::NotAGroupId { .. } => {
                Some("group IDs start with `secgrp_` and are shown by `encore secret list <name>`")
            }
            // The likely mistake is an id copied from the wrong secret's
            // listing, so the fix is to look it up under the right name.
            SecretError::NotThisSecrets { .. } => {
                Some("run `encore secret list <name>` to see group IDs for that secret")
            }
            SecretError::NeedsYes { .. } => Some("pass --yes to remove it without prompting"),
            SecretError::NoUserValue { .. } => {
                Some("run `encore secret list --user` to view secrets set on this machine")
            }
            SecretError::NoCloudValue { holders, .. } => {
                if holders.is_empty() {
                    Some("run `encore secret list <name>` to see which environments have values")
                } else {
                    // Removing a group covers everything it selects, so the
                    // whole set has to be named — or the group named by id.
                    Some(
                        "specify every environment the value covers, or remove it by ID with --group",
                    )
                }
            }
            SecretError::Conflict { .. } => Some(
                "each environment can have only one value; update the existing group or remove it first with `encore secret unset --group`",
            ),
            SecretError::Stale { .. } => Some("run the command again"),
            SecretError::Root(err) => err.hint(),
            SecretError::Auth(err) => err.hint(),
            SecretError::Platform(err) => err.hint(),
            SecretError::Manifest(_) | SecretError::UserFile(_) | SecretError::Other(_) => None,
        }
    }
}

/// Where an app's secrets live on the platform.
///
/// A trait so the commands can be tested without a network: what is interesting
/// here is which requests get made and what is done with the answers.
pub(crate) trait Platform {
    /// Every secret and where its values apply. `keys` empty means all of them.
    fn list(&self, app: &str, keys: &[String]) -> Result<Vec<SecretKey>, PlatformError>;

    /// What `set` needs before writing. `with_envs` asks for the app's
    /// environments, which is only needed to resolve a name.
    fn targets(&self, app: &str, key: &str, with_envs: bool) -> Result<Targets, PlatformError>;

    /// Creates a group holding a value for everything `coverage` names.
    fn create_group(
        &self,
        app_id: &str,
        key: &str,
        value: &Secret,
        coverage: &Coverage,
    ) -> Result<(), PlatformError>;

    /// Replaces the value an existing group holds.
    fn create_version(
        &self,
        group_id: &str,
        value: &Secret,
        etag: &str,
    ) -> Result<(), PlatformError>;

    /// Destroys a group, erasing the value it held.
    fn destroy_group(&self, group_id: &str) -> Result<(), PlatformError>;
}

impl Platform for Session {
    fn list(&self, app: &str, keys: &[String]) -> Result<Vec<SecretKey>, PlatformError> {
        self.runtime
            .block_on(cloud_secrets::list(&self.client, &self.token, app, keys))
    }

    fn targets(&self, app: &str, key: &str, with_envs: bool) -> Result<Targets, PlatformError> {
        self.runtime.block_on(cloud_secrets::targets(
            &self.client,
            &self.token,
            app,
            key,
            with_envs,
        ))
    }

    fn create_group(
        &self,
        app_id: &str,
        key: &str,
        value: &Secret,
        coverage: &Coverage,
    ) -> Result<(), PlatformError> {
        self.runtime.block_on(cloud_secrets::create_group(
            &self.client,
            &self.token,
            app_id,
            key,
            value,
            coverage,
        ))
    }

    fn create_version(
        &self,
        group_id: &str,
        value: &Secret,
        etag: &str,
    ) -> Result<(), PlatformError> {
        self.runtime.block_on(cloud_secrets::create_version(
            &self.client,
            &self.token,
            group_id,
            value,
            etag,
        ))
    }

    fn destroy_group(&self, group_id: &str) -> Result<(), PlatformError> {
        self.runtime.block_on(cloud_secrets::destroy_group(
            &self.client,
            &self.token,
            group_id,
        ))
    }
}

impl Located {
    /// Checks a `--service` names a service this app has: a name no service
    /// has writes a value nothing reads, and the symptom arrives much later as
    /// a secret that is mysteriously unset.
    pub(crate) fn check_service(&self, service: Option<&str>) -> Result<(), SecretError> {
        let Some(service) = service else {
            return Ok(());
        };
        let names = service_names(&self.root).map_err(|err| match err {
            ServicesError::Malformed { path, reason } => SecretError::BadServiceConfig {
                // Named relative to the app root, like every diagnostic.
                path: path
                    .strip_prefix(&self.root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
                reason,
            },
            err => SecretError::ServicesUnknown {
                reason: err.to_string(),
            },
        })?;
        if names.contains(service) {
            return Ok(());
        }
        Err(SecretError::NoSuchService {
            service: service.to_owned(),
            found: names.into_iter().collect(),
        })
    }

    /// Checks `key` is one the app declares, unless told not to.
    ///
    /// The service is checked first and on its own: that needs only the
    /// service configs, and a mistyped service is a better answer than "that
    /// service declares no such secret".
    pub(crate) fn check_declared(&self, key: &Key, undeclared: bool) -> Result<(), SecretError> {
        if undeclared {
            return Ok(());
        }
        self.check_service(key.service.as_deref())?;
        self.declared().check(key)
    }

    /// Parses the app for its secret declarations.
    pub(crate) fn declared(&self) -> Declared {
        let found = ParseSession::seed(self.root.clone()).secret_declarations();
        Declared {
            root: self.root.clone(),
            declarations: found.declarations,
            complete: found.complete,
        }
    }

    /// Makes sure git will not commit the secrets file.
    ///
    /// Called when a value is written rather than when the app is created,
    /// because an app created before this rule existed — or by something other
    /// than `encore app init` — is exactly the one at risk. Returns whether the
    /// rule had to be added, so the caller can say so.
    pub(crate) fn ensure_ignored(&self) -> bool {
        match crate::app::gitignore::ensure_entries(&self.root, &[secrets_user::FILE]) {
            Ok(added) => !added.is_empty(),
            // Not worth failing a write that already succeeded: the value is
            // set, and a missing ignore rule is a warning's worth of harm.
            Err(err) => {
                tracing::debug!(?err, "could not update .gitignore");
                false
            }
        }
    }

    /// The app's cloud id, or the reason there is not one.
    pub(crate) fn linked(&self) -> Result<&str, SecretError> {
        self.app_id.as_deref().ok_or(SecretError::NotLinked)
    }
}

/// The one secret a command names: a name, and the service whose secret it is
/// when it is not the app's.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    /// `None` for the app-wide secret.
    pub(crate) service: Option<String>,
    pub(crate) name: String,
}

impl Key {
    /// Reads a key as it is written on the command line.
    ///
    /// `users.SigningKey` and `--service users SigningKey` are the same key.
    /// Split the way Encore Cloud splits its keys, at the first dot, so a name
    /// typed here and the key it is stored under mean the same secret. Neither
    /// half can hold a dot anyway: a service name is a DNS label and a secret
    /// name an identifier.
    pub(crate) fn of(written: &str, service: Option<&str>) -> Result<Self, SecretError> {
        // Leaves a key with an empty half whole, so the check below refuses it.
        let (qualifier, name) = cloud_secrets::split_key(written);
        if !is_secret_name(name) {
            return Err(SecretError::UnusableName {
                name: written.to_owned(),
            });
        }
        let service = match (qualifier, service) {
            (Some(qualifier), Some(service)) if qualifier != service => {
                return Err(SecretError::ServiceTwice {
                    written: written.to_owned(),
                    qualifier: qualifier.to_owned(),
                    service: service.to_owned(),
                });
            }
            (Some(qualifier), _) => Some(qualifier),
            (None, service) => service,
        };
        // Checked here, where every command reads its key, and not only with
        // the app's services: `--undeclared` skips those, and `unset` never
        // checks.
        if let Some(service) = service.filter(|s| is_reserved_component_name(s)) {
            return Err(SecretError::ReservedService {
                service: service.to_owned(),
            });
        }
        Ok(Key {
            service: service.map(str::to_owned),
            name: name.to_owned(),
        })
    }

    /// Where this key's value lives within `secrets.user.toml`.
    pub(crate) fn scope(&self) -> Scope {
        scope_of(self.service.as_deref())
    }

    /// The key Encore Cloud stores this secret's values under: the name, or
    /// `<service>.<name>` for a service's own — the same as it is written.
    pub(crate) fn cloud_key(&self) -> String {
        cloud_secrets::key(self.service.as_deref(), &self.name)
    }

    /// The secret a key on Encore Cloud holds values for.
    pub(crate) fn of_cloud(key: &str) -> Self {
        let (service, name) = cloud_secrets::split_key(key);
        Key {
            service: service.map(str::to_owned),
            name: name.to_owned(),
        }
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.service {
            Some(service) => write!(f, "{service}.{}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// A key is required wherever any of its declarations requires it.
#[derive(Debug, Clone)]
pub(crate) enum Requirement {
    Always,
    Optional(Vec<encore_envset::EnvSet>),
}

impl Requirement {
    pub(crate) fn add(&mut self, optional: bool, required_in: Option<&str>) {
        if !optional {
            *self = Self::Always;
        } else if let Self::Optional(sets) = self
            && let Some(expr) = required_in
        {
            match encore_envset::EnvSet::parse(expr) {
                Ok(set) => sets.push(set),
                // A malformed condition must not hide a missing value.
                Err(_) => *self = Self::Always,
            }
        }
    }

    fn matches(&self, name: &str, env_type: encore_envset::EnvType) -> bool {
        let env = encore_envset::EnvInfo { name, env_type };
        match self {
            Self::Always => true,
            Self::Optional(sets) => sets.iter().any(|set| set.matches(&env)),
        }
    }

    pub(crate) fn required_in_env(&self, name: &str, ty: Option<cloud_secrets::EnvType>) -> bool {
        match ty {
            Some(ty) => self.matches(name, envset_type(ty)),
            // For an unfamiliar platform kind, keep the known name and
            // conservatively consider every deployed type.
            None => encore_envset::EnvType::DEPLOYED
                .into_iter()
                .any(|ty| self.matches(name, ty)),
        }
    }

    /// Platform tests receive the same secret values as local runs.
    pub(crate) fn required_for_tests(&self) -> bool {
        self.matches("local", encore_envset::EnvType::Local)
            || self.matches("test", encore_envset::EnvType::Test)
    }

    pub(crate) fn may_match_type(
        &self,
        env_type: cloud_secrets::EnvType,
        covered_names: &[&str],
    ) -> bool {
        match self {
            Self::Always => true,
            Self::Optional(sets) => sets.iter().any(|set| {
                set.may_match_type_excluding_names(envset_type(env_type), covered_names)
            }),
        }
    }
}

fn envset_type(ty: cloud_secrets::EnvType) -> encore_envset::EnvType {
    match ty {
        cloud_secrets::EnvType::Production => encore_envset::EnvType::Production,
        cloud_secrets::EnvType::Development => encore_envset::EnvType::Development,
        cloud_secrets::EnvType::Preview => encore_envset::EnvType::Preview,
        cloud_secrets::EnvType::Local => encore_envset::EnvType::Local,
    }
}

/// The secrets an app declares, as far as it could be read.
pub(crate) struct Declared {
    root: PathBuf,
    declarations: Vec<SecretDecl>,
    /// Whether the app parsed cleanly, so the list is every declaration.
    pub(crate) complete: bool,
}

impl Declared {
    /// The key a declaration is read through.
    pub(crate) fn key_of(decl: &SecretDecl) -> Key {
        Key {
            service: match decl.scope {
                SecretScope::Service => decl.service.clone(),
                SecretScope::Shared | SecretScope::Global => None,
            },
            name: decl.name.clone(),
        }
    }

    /// Every key the app declares, sorted, each once.
    pub(crate) fn keys(&self) -> Vec<Key> {
        let mut keys: Vec<Key> = self
            .declarations
            .iter()
            // A service secret declared outside any service has no key; the
            // parser reports it.
            .filter(|decl| decl.scope != SecretScope::Service || decl.service.is_some())
            .map(Self::key_of)
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// Where `key` is declared, as `path:line` relative to the app root.
    pub(crate) fn places(&self, key: &Key) -> Vec<String> {
        self.declarations
            .iter()
            .filter(|decl| Self::key_of(decl) == *key)
            .map(|decl| self.place(decl))
            .collect()
    }

    /// What the declarations of `key` document about it: their doc comment, or
    /// `description` option, as the app's metadata carries it. The first found,
    /// when several declare it.
    pub(crate) fn doc(&self, key: &Key) -> Option<&str> {
        self.declarations
            .iter()
            .filter(|decl| Self::key_of(decl) == *key)
            .find_map(|decl| decl.doc.as_deref())
    }

    /// Whether `key` is declared as an optional secret (`OptionalSecret`).
    pub(crate) fn is_optional(&self, key: &Key) -> bool {
        let mut matches = self
            .declarations
            .iter()
            .filter(|decl| Self::key_of(decl) == *key)
            .peekable();
        matches.peek().is_some() && matches.all(|decl| decl.optional)
    }

    /// For an optional secret, the envset expression of environments where it
    /// is still required to be set, if any.
    pub(crate) fn required_in(&self, key: &Key) -> Option<&str> {
        self.declarations
            .iter()
            .filter(|decl| Self::key_of(decl) == *key)
            .find_map(|decl| decl.required_in.as_deref())
    }

    /// Whether `key` may still be required in an uncovered environment of the
    /// given platform environment type, given any specific environment names
    /// (`covered_names`) already covered by a live secret group. Conservatively
    /// treats selectors on unknown properties (such as `name(...)` for an
    /// uncovered name) as potentially matching, and fails closed if
    /// `required_in` cannot be parsed.
    pub(crate) fn required_in_env_type(
        &self,
        key: &Key,
        env_type: encore_platform::secrets::EnvType,
        covered_names: &[&str],
    ) -> bool {
        if !self.is_optional(key) {
            return true;
        }
        let mut requirement = Requirement::Optional(Vec::new());
        for decl in self
            .declarations
            .iter()
            .filter(|decl| Self::key_of(decl) == *key)
        {
            requirement.add(decl.optional, decl.required_in.as_deref());
        }
        requirement.may_match_type(env_type, covered_names)
    }

    fn place(&self, decl: &SecretDecl) -> String {
        let path = Path::new(&decl.path);
        let shown = path.strip_prefix(&self.root).unwrap_or(path);
        format!("{}:{}", shown.display(), decl.line)
    }

    /// Checks the app declares `key`.
    ///
    /// Nothing is inferred when it does not: a bare name that only a service
    /// declares is undefined, and the report says which service to name. The
    /// alternative — quietly meaning that service's secret — would make the
    /// same command write a different key depending on what the app declares.
    pub(crate) fn check(&self, key: &Key) -> Result<(), SecretError> {
        if self.keys().contains(key) {
            return Ok(());
        }
        if !self.complete {
            return Err(SecretError::Unchecked {
                key: key.to_string(),
            });
        }

        let name = &key.name;
        let same_name: Vec<&SecretDecl> = self
            .declarations
            .iter()
            .filter(|decl| decl.name == *name)
            .collect();
        let mut elsewhere: Vec<String> = same_name
            .iter()
            .filter_map(|decl| Self::key_of(decl).service)
            .collect();
        elsewhere.sort();
        elsewhere.dedup();
        let undeclared =
            "pass --undeclared to use a secret name not declared by the app".to_owned();

        let (detail, hint) = match &key.service {
            None => {
                let subject = "the app declares no app-wide secret named";
                match elsewhere.as_slice() {
                    [] => {
                        let known: Vec<String> = self
                            .keys()
                            .into_iter()
                            .filter(|known| known.service.is_none())
                            .map(|known| known.name)
                            .collect();
                        (no_such(subject, name, &known), undeclared.clone())
                    }
                    [service] => {
                        let at = same_name
                            .iter()
                            .find(|decl| decl.service.as_ref() == Some(service))
                            .map(|decl| format!(" ({})", self.place(decl)))
                            .unwrap_or_default();
                        (
                            format!(
                                "{subject} {name:?}, but the {service} service declares it as a service secret{at}"
                            ),
                            format!("pass --service {service} to target that service's secret"),
                        )
                    }
                    services => (
                        format!(
                            "{subject} {name:?}, but these services declare it as a service secret: {}",
                            listed(services)
                        ),
                        "pass --service to specify one of them".to_owned(),
                    ),
                }
            }
            Some(service) => {
                let subject = format!("the {service} service declares no secret named");
                let app_wide = same_name
                    .iter()
                    .find(|decl| Self::key_of(decl).service.is_none());
                if let Some(decl) = app_wide {
                    (
                        format!(
                            "{subject} {name:?}, but the app declares it app-wide ({})",
                            self.place(decl)
                        ),
                        "omit the service name to target the app-wide secret".to_owned(),
                    )
                } else if !elsewhere.is_empty() {
                    (
                        format!(
                            "{subject} {name:?}, but it is declared by {}",
                            listed(&elsewhere)
                        ),
                        "specify the service that declares it".to_owned(),
                    )
                } else {
                    let known: Vec<String> = self
                        .keys()
                        .into_iter()
                        .filter(|known| known.service.as_ref() == Some(service))
                        .map(|known| known.name)
                        .collect();
                    (no_such(&subject, name, &known), undeclared.clone())
                }
            }
        };
        Err(SecretError::Undefined {
            // The two reports that suggest `--undeclared` are the two where
            // the name is declared nowhere.
            elsewhere: hint != undeclared,
            detail,
            hint,
        })
    }
}

/// Says how many declared secrets `encore secret list --missing` found unset.
fn missing_values(count: usize) -> String {
    match count {
        1 => "1 declared secret is missing a value".to_owned(),
        count => format!("{count} declared secrets are missing values"),
    }
}

/// A path as short as it can be without becoming ambiguous.
///
/// Relative to where the command was run, which for a file at the app root is
/// just its name — and `../secrets.user.toml` from a service directory, which
/// is what a person would type. An absolute path is correct but long enough to
/// bury the rest of the sentence.
///
/// The choice is made on how far *up* the path reaches rather than on which
/// string is shorter: a length comparison would flip between the two forms
/// depending on where the app happens to live on disk, and the same command
/// should describe the same file the same way.
pub(crate) fn shown_path(path: &Path, cwd: &Path) -> String {
    /// Beyond this many `..` segments, counting them is worse than reading the
    /// whole path.
    const MAX_UP: usize = 3;

    match relative(path, cwd) {
        Some((relative, up)) if up <= MAX_UP => relative,
        _ => path.display().to_string(),
    }
}

/// `path` written relative to `cwd`, with the number of `..` segments it needed.
///
/// `None` when the two share no root at all — different drives on Windows, say —
/// and when they are the same path, which has no relative form.
fn relative(path: &Path, cwd: &Path) -> Option<(String, usize)> {
    let mut from = cwd.components().peekable();
    let mut to = path.components().peekable();

    // Drop the shared prefix; what remains is the difference in both directions.
    while from.peek().is_some() && from.peek() == to.peek() {
        from.next();
        to.next();
    }

    let up = from.count();
    let mut parts: Vec<std::ffi::OsString> =
        std::iter::repeat_n(std::ffi::OsStr::new("..").to_owned(), up).collect();
    parts.extend(to.map(|component| component.as_os_str().to_owned()));

    if parts.is_empty() {
        return None;
    }
    let joined: PathBuf = parts.iter().collect();
    Some((joined.display().to_string(), up))
}

/// Says why nothing on Encore Cloud matched, and what stood nearby.
///
/// The near-miss is the whole value of this message: a group covering more than
/// was named cannot be removed by naming part of it, and the way out is either
/// naming the rest or removing it by id.
fn no_cloud_value(name: &str, covering: &[String], holders: &[String]) -> String {
    if holders.is_empty() {
        return format!(
            "{name} has no value on the Encore Platform covering {}",
            listed(covering)
        );
    }
    format!(
        "{name} has no value on the Encore Platform covering exactly {} — {} covers part of it",
        listed(covering),
        listed(holders)
    )
}

/// The answer to "go ahead with this?".
///
/// Whether to go through with erasing a value.
///
/// A trait so the decision, and what follows from each answer, can be tested
/// without a terminal. Every `unset` that reaches Encore Cloud asks it, whether
/// the value was named by its environments or by its id.
pub(crate) trait Confirm {
    fn confirm(&self, prompt: &str) -> Answer;
}

/// Asks on the terminal, when there is one.
pub(crate) struct Terminal;

impl Confirm for Terminal {
    fn confirm(&self, prompt: &str) -> Answer {
        crate::term::confirm("erase the secret value", prompt)
    }
}

/// Where a user secret lives within `secrets.user.toml`.
pub(crate) fn scope_of(service: Option<&str>) -> Scope {
    match service {
        Some(name) => Scope::Service(name.to_owned()),
        None => Scope::Shared,
    }
}

/// Which services a user secret applies to, as a phrase in a sentence.
///
/// One wording for the whole family, so `set` and `unset` describe the same
/// value the same way.
pub(crate) fn applies_to(scope: &Scope) -> String {
    match scope {
        Scope::Shared => "for every service".to_owned(),
        Scope::Service(service) => format!("for the {service} service"),
    }
}

/// The same, as a clause to append to a sentence that reads correctly without
/// it — empty for a shared value, since "every service" is what a reader already
/// assumes and saying it would be the noise in the common case.
pub(crate) fn scoped(scope: &Scope) -> String {
    match scope {
        Scope::Shared => String::new(),
        Scope::Service(_) => format!(" {}", applies_to(scope)),
    }
}

/// Reads a secret value from the terminal or from stdin.
///
/// Trailing newlines are stripped, which is what makes `echo "$VALUE" |
/// encore secret set ...` do the obvious thing. The cost is that a value ending
/// in a genuine newline cannot be set this way.
pub(crate) fn read_value() -> Result<Secret, SecretError> {
    let raw = crate::term::read_secret("Enter secret value: ")
        .map_err(|err| SecretError::Other(err.into()))?;
    Ok(Secret::new(raw.trim_end_matches(['\r', '\n'])))
}

/// Turns a platform refusal into something this command can explain.
///
/// The conflict payload is the one worth unpacking: it is how a person discovers
/// that one value covers each environment, and the platform's own message names
/// selectors without saying which groups hold them.
pub(crate) fn refused(key: &str, err: PlatformError) -> SecretError {
    if let Some(conflict) = cloud_secrets::Conflict::of(&err) {
        let mut covering: Vec<String> = conflict
            .groups
            .iter()
            .flat_map(|group| group.selectors.clone())
            .collect();
        covering.sort();
        covering.dedup();
        return SecretError::Conflict {
            // As the command line writes it, not as the platform stores it.
            key: Key::of_cloud(&conflict.key).to_string(),
            covering,
            groups: conflict
                .groups
                .iter()
                .map(|group| group.group_id.clone())
                .collect(),
        };
    }
    if cloud_secrets::is_stale_etag(&err) {
        return SecretError::Stale {
            key: key.to_owned(),
        };
    }
    SecretError::Platform(err)
}

/// Fixtures the four command modules share.
#[cfg(test)]
pub(super) mod test_double {
    use encore_platform::secrets::{EnvRef, Group, Selector};

    /// The etag every fixture group carries; `set` sends it back on an update.
    pub(super) const ETAG: &str = "etag-1";

    /// A live group covering `selectors`.
    pub(super) fn group(id: &str, selectors: Vec<Selector>) -> Group {
        Group {
            id: id.to_owned(),
            etag: ETAG.to_owned(),
            archived_at: None,
            selector: selectors,
        }
    }

    pub(super) fn of_type(kind: &str) -> Selector {
        Selector::EnvType {
            kind: kind.to_owned(),
        }
    }

    pub(super) fn of_env(name: &str) -> Selector {
        Selector::SpecificEnv {
            env: EnvRef {
                id: format!("env_{name}"),
                name: name.to_owned(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `path`, written with `/`, as this platform spells it.
    fn native(path: &str) -> String {
        Path::new(path)
            .components()
            .collect::<PathBuf>()
            .display()
            .to_string()
    }

    #[test]
    fn shows_a_file_in_the_current_directory_by_name_alone() {
        assert_eq!(
            shown_path(Path::new("/app/secrets.user.toml"), Path::new("/app")),
            "secrets.user.toml"
        );
    }

    /// Run from a service directory, the app root's file is above you — and
    /// `../` is still what a person would type, where the absolute path buries
    /// the rest of the sentence.
    #[test]
    fn walks_up_to_a_file_above_the_current_directory() {
        assert_eq!(
            shown_path(
                Path::new("/app/secrets.user.toml"),
                Path::new("/app/services/users")
            ),
            native("../../secrets.user.toml")
        );
    }

    /// A path far enough away that counting `..` is worse than reading it.
    #[test]
    fn stops_walking_up_when_it_gets_silly() {
        let path = Path::new("/x/secrets.user.toml");
        let deep = Path::new("/a/b/c/d/e/f/g/h/i/j/k/l");
        assert_eq!(shown_path(path, deep), "/x/secrets.user.toml");
    }

    /// The same file described the same way regardless of where the app lives,
    /// which a shorter-string rule would not give.
    #[test]
    fn describes_the_same_file_the_same_way_wherever_the_app_lives() {
        for root in [
            "/app",
            "/home/someone/projects/encore-apps/v2/hellow-world-1",
        ] {
            let file = format!("{root}/secrets.user.toml");
            let cwd = format!("{root}/services/users");
            assert_eq!(
                shown_path(Path::new(&file), Path::new(&cwd)),
                native("../../secrets.user.toml"),
                "{root}"
            );
        }
    }

    #[test]
    fn falls_back_to_the_absolute_path_when_there_is_no_relation() {
        // Same path: no relative form exists, and the absolute one is right.
        let path = Path::new("/app");
        assert_eq!(shown_path(path, path), "/app");
    }

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("service-{i:03}")).collect()
    }

    #[test]
    fn the_near_miss_report_is_capped_too() {
        let holders = names(50);
        let covering = vec!["type:development".to_owned()];
        let message = no_cloud_value("SigningKey", &covering, &holders);
        assert!(message.contains("and 42 more"), "{message}");
        assert!(message.len() < 320, "{} chars: {message}", message.len());
    }

    /// An app root with `encore.app.json` holding `manifest`, plus `configs` as
    /// `(path, contents)`.
    fn app_with(manifest: &str, configs: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), manifest).unwrap();
        for (path, contents) in configs {
            let at = dir.path().join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, contents).unwrap();
        }
        dir
    }

    /// An app declaring one service, `users`.
    fn one_service_app() -> tempfile::TempDir {
        app_with(
            r#"{"id": "app"}"#,
            &[(
                "users/encore.service.json",
                r#"{"name": "users", "lang": "go"}"#,
            )],
        )
    }

    fn located(dir: &Path) -> Located {
        Located::find::<SecretError>(dir).unwrap()
    }

    #[test]
    fn accepts_a_service_the_app_declares() {
        let dir = one_service_app();
        located(dir.path()).check_service(Some("users")).unwrap();
    }

    /// The message names what is there, since the mistake is usually a typo.
    #[test]
    fn refuses_a_service_the_app_does_not_declare() {
        let dir = one_service_app();
        let err = located(dir.path())
            .check_service(Some("usres"))
            .unwrap_err();
        assert!(matches!(err, SecretError::NoSuchService { .. }));
        assert!(err.to_string().contains("users"), "{err}");
    }

    /// An app with no services is an answer — `Ok` of an empty set — so the
    /// name is refused, and "none were found" is a fact about the app.
    #[test]
    fn refuses_a_service_when_the_app_has_none() {
        let dir = app_with(r#"{"id": "app"}"#, &[]);
        let err = located(dir.path())
            .check_service(Some("users"))
            .unwrap_err();
        assert!(matches!(err, SecretError::NoSuchService { .. }));
        assert!(err.to_string().contains("none were found"), "{err}");
    }

    /// That file names the services, so no `--service` can be right while it
    /// is wrong.
    #[test]
    fn reports_a_service_configuration_that_does_not_parse() {
        let dir = app_with(
            r#"{"id": "app"}"#,
            &[("users/encore.service.json", "{ half-typed")],
        );
        let err = located(dir.path())
            .check_service(Some("users"))
            .unwrap_err();
        assert!(
            matches!(err, SecretError::BadServiceConfig { .. }),
            "{err:?}"
        );
        // Relative to the app root, so it can be opened.
        assert!(
            err.to_string()
                .contains(&native("users/encore.service.json")),
            "{err}"
        );
        assert!(err.hint().unwrap().contains("--undeclared"));
    }

    /// `--undeclared` writes the value without checking at all: neither an app
    /// whose services cannot be read nor a name nothing declares stops it.
    #[test]
    fn the_check_can_be_skipped() {
        let unreadable = app_with(
            r#"{"id": "app"}"#,
            &[("users/encore.service.json", "{ half-typed")],
        );
        located(unreadable.path())
            .check_declared(&key("users.SigningKey"), true)
            .unwrap();

        let known = one_service_app();
        located(known.path())
            .check_declared(&key("no-such-service.SigningKey"), true)
            .unwrap();
    }

    /// Without `--service` there is no name to check.
    #[test]
    fn checks_nothing_without_a_service() {
        let dir = one_service_app();
        located(dir.path()).check_service(None).unwrap();
    }

    fn key(written: &str) -> Key {
        Key::of(written, None).unwrap()
    }

    // -- which key a name means -------------------------------------------

    #[test]
    fn a_bare_name_is_the_app_wide_key() {
        assert_eq!(
            key("SigningKey"),
            Key {
                service: None,
                name: "SigningKey".to_owned()
            }
        );
    }

    /// The two spellings of a service's secret are one key.
    #[test]
    fn a_qualified_name_and_the_flag_are_the_same_key() {
        let flagged = Key::of("SigningKey", Some("users")).unwrap();
        assert_eq!(key("users.SigningKey"), flagged);
        assert_eq!(Key::of("users.SigningKey", Some("users")).unwrap(), flagged);
        assert_eq!(flagged.to_string(), "users.SigningKey");
        assert_eq!(flagged.scope(), Scope::Service("users".to_owned()));
    }

    /// The first dot separates, as on Encore Cloud: a second one leaves a name
    /// that is not an identifier.
    #[test]
    fn splits_at_the_first_dot() {
        let err = Key::of("eu.users.SigningKey", None).unwrap_err();
        assert!(matches!(err, SecretError::UnusableName { .. }), "{err}");
    }

    /// Whatever a key stored on Encore Cloud means, the same text typed on the
    /// command line means too.
    #[test]
    fn reads_a_name_the_way_encore_cloud_reads_its_key() {
        let key = key("users.SigningKey");
        assert_eq!(Key::of_cloud(&key.cloud_key()), key);
        assert_eq!(key.cloud_key(), "users.SigningKey");
    }

    /// No service can be named `shared` or `all`, and `[shared]` in
    /// `secrets.user.toml` is the app-wide secrets' table: a key naming such
    /// a service is refused however it is written, so no command, even with
    /// `--undeclared`, reads or writes the app-wide values as a service's.
    #[test]
    fn a_reserved_component_name_is_no_secret_s_service() {
        for (written, service) in [
            ("SigningKey", Some("shared")),
            ("shared.SigningKey", None),
            ("SigningKey", Some("all")),
            ("all.SigningKey", None),
        ] {
            let err = Key::of(written, service).unwrap_err();
            assert!(
                matches!(&err, SecretError::ReservedService { .. }),
                "{written:?} {service:?}: {err}"
            );
            assert!(err.hint().unwrap().contains("omit --service"));
        }
    }

    #[test]
    fn naming_two_different_services_is_refused() {
        let err = Key::of("users.SigningKey", Some("billing")).unwrap_err();
        assert!(matches!(err, SecretError::ServiceTwice { .. }), "{err}");
    }

    #[test]
    fn a_key_with_an_unusable_name_is_refused() {
        for written in [
            "",
            ".SigningKey",
            "users.",
            "users.has-a-dash",
            "has-a-dash",
        ] {
            let err = Key::of(written, None).unwrap_err();
            assert!(
                matches!(err, SecretError::UnusableName { .. }),
                "{written:?}: {err}"
            );
            assert!(err.hint().unwrap().contains("identifier"));
        }
    }

    // -- checking a key against the app -----------------------------------

    fn decl(name: &str, scope: SecretScope, service: Option<&str>, path: &str) -> SecretDecl {
        SecretDecl {
            name: name.to_owned(),
            scope,
            service: service.map(str::to_owned),
            path: format!("/app/{path}"),
            line: 12,
            doc: None,
            optional: false,
            required_in: None,
        }
    }

    fn declaring(declarations: Vec<SecretDecl>) -> Declared {
        Declared {
            root: PathBuf::from("/app"),
            declarations,
            complete: true,
        }
    }

    /// `ApiKey` app-wide, `Limits` global, and `SigningKey` in `users`.
    fn shop() -> Declared {
        declaring(vec![
            decl("ApiKey", SecretScope::Shared, None, "billing/src/pay.rs"),
            decl("Limits", SecretScope::Global, None, "web/src/lib.rs"),
            decl(
                "SigningKey",
                SecretScope::Service,
                Some("users"),
                "users/src/keys.rs",
            ),
        ])
    }

    #[test]
    fn accepts_the_keys_the_app_declares() {
        let app = shop();
        for written in ["ApiKey", "Limits", "users.SigningKey"] {
            app.check(&key(written))
                .unwrap_or_else(|err| panic!("{written}: {err}"));
        }
    }

    /// The case the design turns on: nothing is inferred from there being only
    /// one service that declares the name. It is undefined, and the report says
    /// what to pass.
    #[test]
    fn a_bare_name_only_a_service_declares_is_undefined() {
        let err = shop().check(&key("SigningKey")).unwrap_err();
        assert!(matches!(err, SecretError::Undefined { .. }), "{err:?}");
        let message = err.to_string();
        assert!(message.starts_with("undefined secret"), "{message}");
        assert!(message.contains("users/src/keys.rs:12"), "{message}");
        assert_eq!(
            err.hint().unwrap(),
            "pass --service users to target that service's secret"
        );
    }

    /// With several, there is no one service to suggest, so they are listed.
    #[test]
    fn a_bare_name_several_services_declare_lists_them() {
        let app = declaring(vec![
            decl(
                "SigningKey",
                SecretScope::Service,
                Some("users"),
                "users/k.rs",
            ),
            decl(
                "SigningKey",
                SecretScope::Service,
                Some("billing"),
                "billing/k.rs",
            ),
        ]);
        let err = app.check(&key("SigningKey")).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("billing, users"), "{message}");
        assert_eq!(err.hint().unwrap(), "pass --service to specify one of them");
    }

    /// A name declared both ways is two keys, and the bare name is one of them.
    #[test]
    fn a_name_declared_both_ways_is_two_keys() {
        let app = declaring(vec![
            decl("SigningKey", SecretScope::Shared, None, "web/k.rs"),
            decl(
                "SigningKey",
                SecretScope::Service,
                Some("users"),
                "users/k.rs",
            ),
        ]);
        app.check(&key("SigningKey")).unwrap();
        app.check(&key("users.SigningKey")).unwrap();
    }

    #[test]
    fn an_app_wide_name_given_a_service_is_undefined() {
        let err = shop().check(&key("users.ApiKey")).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("declares it app-wide"), "{message}");
        assert!(message.contains("billing/src/pay.rs:12"), "{message}");
        assert!(err.hint().unwrap().contains("omit the service"));
    }

    #[test]
    fn a_mistyped_name_is_answered_with_the_one_it_was_meant_to_be() {
        let err = shop().check(&key("ApiKye")).unwrap_err();
        assert!(
            err.to_string().contains(r#"did you mean "ApiKey"?"#),
            "{err}"
        );
        assert!(err.hint().unwrap().contains("--undeclared"));
    }

    /// An app with errors may declare the key somewhere that did not parse, so
    /// "undefined" would be a claim nobody can back.
    #[test]
    fn an_app_with_errors_cannot_call_a_key_undefined() {
        let mut app = shop();
        app.complete = false;
        let err = app.check(&key("Elsewhere")).unwrap_err();
        assert!(matches!(err, SecretError::Unchecked { .. }), "{err:?}");
        // What it did read is still good for a key it found.
        app.check(&key("ApiKey")).unwrap();
    }

    #[test]
    fn says_where_a_key_is_declared() {
        assert_eq!(
            shop().places(&key("users.SigningKey")),
            vec!["users/src/keys.rs:12"]
        );
    }

    /// The scope is what keeps a service's value out of the shared namespace.
    #[test]
    fn scopes_a_value_to_a_service_only_when_asked() {
        assert_eq!(scope_of(None), Scope::Shared);
        assert_eq!(scope_of(Some("users")), Scope::Service("users".to_owned()));
    }
}
