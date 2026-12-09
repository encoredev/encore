//! Settings schema for re-mapping infrastructure resources to external
//! providers.
//!
//! By default `encore run` backs every infrastructure resource with a local
//! emulator. The `[resources.<kind>]` tables let a developer point an individual
//! resource — addressed by its Encore name — at a real provider instead, using a
//! *resource URI* whose scheme identifies the provider:
//!
//! ```toml
//! [resources.objects]                       # object-storage buckets
//! foo    = "gs://my-foo"                     # GCS bucket "my-foo"
//! images = "s3://my-images?region=us-west-2" # S3 (AWS default cred chain)
//!
//! [resources.postgres]                       # postgres databases
//! users  = "postgres://db.example.com:5432/users_prod?user=app&password=$DB_PASS"
//!
//! [resources.pubsub]                         # pub/sub topics
//! orders   = "nsq://localhost:4150"           # an nsqd, or several: "nsq://a:4150,b:4150"
//! audit    = "nsqlookupd://localhost:4161"    # the nsqds an nsqlookupd knows of
//! payments = "nsq://localhost:4150?topic=payments_v2"
//! ```
//!
//! Query-string options carry provider settings; an option value of the form
//! `$NAME` or `${NAME}` is an environment-variable reference. Secret options
//! (`secret_access_key`, `password`) must be such a reference — inline literal
//! secrets are rejected. Custom S3-compatible providers (R2, MinIO, Tigris) are
//! expressed with `s3://bucket?region=...&endpoint=...`.
//!
//! This module only describes and validates the settings; turning a binding
//! into runtime-config provider settings lives in the daemon, which owns the
//! cluster assembly.

use std::collections::{BTreeMap, HashMap};

use super::pubsub::{NsqBroker, PubSubBrokerError, nsq_host, valid_nsq_name};
use super::{ResolvedSettings, SettingsGetError, SettingsResultExt};

/// A reference to a secret carried in an environment variable. Secret options
/// must be supplied this way so plaintext secrets never live in settings files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    /// The name of the environment variable holding the secret.
    pub env: String,
}

/// How a remapped object-storage bucket is backed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BucketBinding {
    /// A Google Cloud Storage bucket.
    Gcs {
        /// The physical bucket name in the provider.
        cloud_name: String,
        /// An endpoint override (for emulators or private deployments).
        endpoint: Option<String>,
        /// Whether to access the bucket anonymously (no credentials).
        anonymous: bool,
        /// An optional key prefix scoping all objects.
        key_prefix: Option<String>,
        /// The base URL public objects are reachable at, if any. Only an
        /// object's key is appended to it, so it includes any `key_prefix`.
        public_base_url: Option<String>,
    },
    /// An S3 (or S3-compatible) bucket.
    S3 {
        /// The physical bucket name in the provider.
        cloud_name: String,
        /// The region the bucket lives in (required).
        region: String,
        /// An endpoint override, used for S3-compatible providers.
        endpoint: Option<String>,
        /// An optional key prefix scoping all objects.
        key_prefix: Option<String>,
        /// The base URL public objects are reachable at, if any. Only an
        /// object's key is appended to it, so it includes any `key_prefix`.
        public_base_url: Option<String>,
        /// An explicit access key id (literal or `$ENV` reference). When unset
        /// the provider's default credential chain is used.
        access_key_id: Option<String>,
        /// An explicit secret access key (environment reference). When unset the
        /// provider's default credential chain is used.
        secret_access_key: Option<SecretRef>,
        /// Address the bucket by path rather than by host name, as MinIO and
        /// other S3-compatible servers behind a host-name endpoint need.
        force_path_style: bool,
    },
}

/// How a remapped SQL database is backed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlBinding {
    /// An external Postgres server.
    Postgres {
        /// The server to connect to (`host` or `host:port`).
        host: String,
        /// The physical database name on the server.
        database: String,
        /// The role to authenticate as (defaults to `postgres`).
        user: Option<String>,
        /// The role's password. When unset no password is sent.
        password: Option<SqlPassword>,
        /// The TLS mode to use (defaults to no TLS).
        sslmode: Option<SslMode>,
    },
}

/// Where a remapped SQL database's password comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum SqlPassword {
    /// An environment variable, which is all `[resources.postgres]` takes.
    Env(SecretRef),
    /// The password itself: Encore Cloud's external databases carry theirs
    /// in their connection strings.
    Value(String),
}

/// Never shows a password itself, so that a binding can be logged.
impl std::fmt::Debug for SqlPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SqlPassword::Env(secret) => f.debug_tuple("Env").field(secret).finish(),
            SqlPassword::Value(_) => f.write_str("Value(..)"),
        }
    }
}

/// The TLS mode for an external SQL server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    /// Connect without TLS.
    Disable,
    /// Require TLS, without validating the server certificate chain or hostname
    /// (no CA is configured for local-dev convenience).
    Require,
}

impl SslMode {
    /// The mode `value` names: `disable` or `require`.
    pub fn from_name(value: &str) -> Option<Self> {
        match value {
            "disable" => Some(SslMode::Disable),
            "require" => Some(SslMode::Require),
            _ => None,
        }
    }

    fn parse(value: &str) -> Result<Self, UriError> {
        Self::from_name(value).ok_or_else(|| {
            UriError::Malformed(format!(
                "option \"sslmode\" must be \"disable\" or \"require\", got {value:?}"
            ))
        })
    }
}

/// How a remapped Pub/Sub topic is backed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PubSubBinding {
    /// An NSQ Encore doesn't run.
    Nsq {
        /// The nsqds to publish to and consume from (`host:port`), or the
        /// nsqlookupds that know of them (`http://host:port`).
        hosts: Vec<String>,
        /// The topic's name on the broker, when it isn't the Encore name.
        topic: Option<String>,
    },
}

/// The validated set of resource overrides, keyed by Encore resource name within
/// each kind. Empty when no `[resources.*]` tables are configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceBindings {
    /// Object-storage bucket overrides (`[resources.objects]`).
    pub objects: HashMap<String, BucketBinding>,
    /// Postgres database overrides (`[resources.postgres]`).
    pub postgres: HashMap<String, SqlBinding>,
    /// Pub/Sub topic overrides (`[resources.pubsub]`).
    pub pubsub: HashMap<String, PubSubBinding>,
    /// The NSQ every other topic is on, when `[pubsub] default-broker` names
    /// one.
    pub pubsub_broker: Option<NsqBroker>,
}

impl ResourceBindings {
    /// Whether no overrides are configured at all.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
            && self.postgres.is_empty()
            && self.pubsub.is_empty()
            && self.pubsub_broker.is_none()
    }

    /// Where topic `name` is, when it isn't on the run's own broker: where
    /// `[resources.pubsub]` remaps it, or else on the default broker.
    pub fn pubsub_topic(&self, name: &str) -> Option<RemappedTopic> {
        if let Some(PubSubBinding::Nsq { hosts, topic }) = self.pubsub.get(name) {
            return Some(RemappedTopic {
                hosts: hosts.clone(),
                topic: topic.clone().unwrap_or_else(|| name.to_string()),
                by: "[resources.pubsub]".to_string(),
            });
        }
        let broker = self.pubsub_broker.as_ref()?;
        Some(RemappedTopic {
            hosts: broker.hosts.clone(),
            topic: format!("{}{name}", broker.topic_prefix.as_deref().unwrap_or("")),
            by: format!("[pubsub] default-broker = {:?}", broker.name),
        })
    }
}

/// A topic on an NSQ Encore doesn't run, as [`ResourceBindings::pubsub_topic`]
/// resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemappedTopic {
    /// The nsqds (`host:port`) or nsqlookupds (`http://host:port`).
    pub hosts: Vec<String>,
    /// Its name on the broker.
    pub topic: String,
    /// The setting that puts it there, as a message names it.
    pub by: String,
}

impl RemappedTopic {
    /// Why its name on the broker can't be used, when NSQ doesn't take it:
    /// a topic prefix and an Encore name may together be too long.
    pub fn name_error(&self) -> Option<String> {
        (!valid_nsq_name(&self.topic)).then(|| {
            format!(
                "its name on the NSQ, {:?}, is not a name NSQ takes: 1 to 64 letters, digits, \
                 '.', '_' and '-'",
                self.topic
            )
        })
    }

    /// Where topic `name` is, as `[resources.pubsub]` takes it:
    /// `nsq://nsq-a:4150,nsq-b:4150`, with `?topic=` when its name there
    /// isn't `name`.
    pub fn uri(&self, name: &str) -> String {
        let lookupds: Option<Vec<&str>> = self
            .hosts
            .iter()
            .map(|host| host.strip_prefix("http://"))
            .collect();
        let hosts = match lookupds {
            Some(hosts) => format!("nsqlookupd://{}", hosts.join(",")),
            None => format!("nsq://{}", self.hosts.join(",")),
        };
        match self.topic == name {
            true => hosts,
            false => format!("{hosts}?topic={}", self.topic),
        }
    }
}

/// An error parsing or validating the `[resources.*]` settings. Carries the
/// table kind and resource name so messages point at the offending entry.
#[derive(Debug, thiserror::Error)]
pub enum ResourceBindingError {
    /// A resource URI could not be parsed.
    #[error("[resources.{kind}] {name:?}: malformed resource URI {uri:?}: {reason}")]
    MalformedUri {
        kind: &'static str,
        name: String,
        uri: String,
        reason: String,
    },
    /// A resource URI uses a scheme not valid for its kind.
    #[error(
        "[resources.{kind}] {name:?}: URI {uri:?} uses unsupported scheme {scheme:?} (expected one of: {expected})"
    )]
    UnknownScheme {
        kind: &'static str,
        name: String,
        uri: String,
        scheme: String,
        expected: &'static str,
    },
    /// A required field is missing from a resource URI.
    #[error("[resources.{kind}] {name:?}: URI {uri:?} is missing required {field}")]
    MissingField {
        kind: &'static str,
        name: String,
        uri: String,
        field: &'static str,
    },
    /// A resource URI carries an option not recognized for its provider.
    #[error("[resources.{kind}] {name:?}: URI {uri:?} has unknown option {option:?}")]
    UnknownOption {
        kind: &'static str,
        name: String,
        uri: String,
        option: String,
    },
    /// A secret option was given an inline literal rather than an env reference.
    #[error(
        "[resources.{kind}] {name:?}: option {field:?} must be an environment-variable reference like \"$NAME\", not an inline value"
    )]
    InlineSecret {
        kind: &'static str,
        name: String,
        field: &'static str,
    },
    /// A database the app's team points elsewhere for local development on
    /// Encore Cloud, with a value that doesn't say where. `reason` doesn't
    /// carry the value, which holds a password.
    #[error(
        "database {name:?}: its external database for Local on the Encore Platform can't be followed: {reason}"
    )]
    CloudDatabase { name: String, reason: String },
    /// `[pubsub] default-broker` names a broker that can't be used.
    #[error(transparent)]
    PubSubBroker(#[from] PubSubBrokerError),
    /// A `[resources.*]` table could not be read (e.g. wrong value type).
    #[error(transparent)]
    Settings(#[from] SettingsGetError),
}

impl ResolvedSettings {
    /// The configured resource overrides, parsed and validated. Returns empty
    /// bindings when no `[resources.*]` tables are present.
    pub fn resource_bindings(&self) -> Result<ResourceBindings, ResourceBindingError> {
        let objects = self.parse_table("objects", parse_bucket)?;
        let postgres = self.parse_table("postgres", parse_sql)?;
        let pubsub = self.parse_table("pubsub", parse_pubsub)?;
        let pubsub_broker = self.pubsub_broker()?;
        Ok(ResourceBindings {
            objects,
            postgres,
            pubsub,
            pubsub_broker,
        })
    }

    /// Reads `resources.<kind>` as a name→URI table and parses each value with
    /// `parse`, attaching the kind and name to any error.
    fn parse_table<T>(
        &self,
        kind: &'static str,
        parse: fn(&str, &str) -> Result<T, UriError>,
    ) -> Result<HashMap<String, T>, ResourceBindingError> {
        let raw: HashMap<String, String> = self
            .stack()
            .get::<HashMap<String, String>>(&format!("resources.{kind}"))
            .optional()?
            .unwrap_or_default();
        let mut out = HashMap::with_capacity(raw.len());
        for (name, uri) in raw {
            let parsed = parse(&name, &uri).map_err(|e| e.at(kind, &name, &uri))?;
            out.insert(name, parsed);
        }
        Ok(out)
    }
}

/// A low-level URI parse error, free of which table/name it came from; promoted
/// to a [`ResourceBindingError`] by [`UriError::at`] once that context is known.
enum UriError {
    Malformed(String),
    UnknownScheme {
        scheme: String,
        expected: &'static str,
    },
    MissingField(&'static str),
    UnknownOption(String),
    InlineSecret(&'static str),
}

impl UriError {
    fn at(self, kind: &'static str, name: &str, uri: &str) -> ResourceBindingError {
        let name = name.to_string();
        let uri = uri.to_string();
        match self {
            UriError::Malformed(reason) => ResourceBindingError::MalformedUri {
                kind,
                name,
                uri,
                reason,
            },
            UriError::UnknownScheme { scheme, expected } => ResourceBindingError::UnknownScheme {
                kind,
                name,
                uri,
                scheme,
                expected,
            },
            UriError::MissingField(field) => ResourceBindingError::MissingField {
                kind,
                name,
                uri,
                field,
            },
            UriError::UnknownOption(option) => ResourceBindingError::UnknownOption {
                kind,
                name,
                uri,
                option,
            },
            UriError::InlineSecret(field) => {
                ResourceBindingError::InlineSecret { kind, name, field }
            }
        }
    }
}

/// The query-string options of a resource URI. Known keys are consumed with
/// [`take`](Self::take); [`finish`](Self::finish) then rejects any left over.
struct Options(BTreeMap<String, String>);

impl Options {
    fn parse(query: &str) -> Result<Self, UriError> {
        let mut map = BTreeMap::new();
        if !query.is_empty() {
            for pair in query.split('&') {
                let (key, value) = pair.split_once('=').ok_or_else(|| {
                    UriError::Malformed(format!("option {pair:?} is not in key=value form"))
                })?;
                if key.is_empty() {
                    return Err(UriError::Malformed(
                        "an option has an empty name".to_string(),
                    ));
                }
                map.insert(key.to_string(), value.to_string());
            }
        }
        Ok(Options(map))
    }

    fn take(&mut self, key: &str) -> Option<String> {
        self.0.remove(key)
    }

    fn take_bool(&mut self, key: &str) -> Result<Option<bool>, UriError> {
        match self.0.remove(key) {
            None => Ok(None),
            Some(value) => match value.as_str() {
                "true" => Ok(Some(true)),
                "false" => Ok(Some(false)),
                other => Err(UriError::Malformed(format!(
                    "option {key:?} must be \"true\" or \"false\", got {other:?}"
                ))),
            },
        }
    }

    /// A secret option: required to be an environment-variable reference.
    fn take_secret(&mut self, key: &'static str) -> Result<Option<SecretRef>, UriError> {
        match self.0.remove(key) {
            None => Ok(None),
            Some(value) => Ok(Some(parse_secret_ref(key, &value)?)),
        }
    }

    fn finish(self) -> Result<(), UriError> {
        if let Some((key, _)) = self.0.into_iter().next() {
            return Err(UriError::UnknownOption(key));
        }
        Ok(())
    }
}

/// Splits `scheme://body[?query]` into its scheme, body, and parsed options. The
/// scheme is matched on the *first* `://`, so an `endpoint=https://...` option
/// value is preserved intact.
fn split_uri(uri: &str) -> Result<(&str, &str, Options), UriError> {
    let (scheme, after) = uri
        .split_once("://")
        .ok_or_else(|| UriError::Malformed("expected a \"scheme://...\" URI".to_string()))?;
    if scheme.is_empty() {
        return Err(UriError::Malformed(
            "missing scheme before \"://\"".to_string(),
        ));
    }
    let (body, query) = after.split_once('?').unwrap_or((after, ""));
    Ok((scheme, body, Options::parse(query)?))
}

/// Parses a secret option value, requiring it to be an env reference (`$NAME` or
/// `${NAME}`) rather than an inline literal.
fn parse_secret_ref(field: &'static str, value: &str) -> Result<SecretRef, UriError> {
    let env = if let Some(rest) = value.strip_prefix("${") {
        rest.strip_suffix('}').ok_or_else(|| {
            UriError::Malformed(format!("option {field:?} has an unterminated \"${{...}}\""))
        })?
    } else if let Some(rest) = value.strip_prefix('$') {
        rest
    } else {
        return Err(UriError::InlineSecret(field));
    };
    if env.is_empty() {
        return Err(UriError::Malformed(format!(
            "option {field:?} has an empty environment-variable reference"
        )));
    }
    Ok(SecretRef {
        env: env.to_string(),
    })
}

fn parse_bucket(_name: &str, uri: &str) -> Result<BucketBinding, UriError> {
    let (scheme, body, mut opts) = split_uri(uri)?;
    let binding = match scheme {
        "gs" | "gcs" => {
            if body.is_empty() {
                return Err(UriError::MissingField("bucket name"));
            }
            let endpoint = opts.take("endpoint");
            let anonymous = opts.take_bool("anonymous")?.unwrap_or(false);
            let key_prefix = opts.take("key_prefix");
            let public_base_url = opts.take("public_base_url");
            opts.finish()?;
            BucketBinding::Gcs {
                cloud_name: body.to_string(),
                endpoint,
                anonymous,
                key_prefix,
                public_base_url,
            }
        }
        "s3" => {
            if body.is_empty() {
                return Err(UriError::MissingField("bucket name"));
            }
            let region = opts
                .take("region")
                .ok_or(UriError::MissingField("region"))?;
            let endpoint = opts.take("endpoint");
            let key_prefix = opts.take("key_prefix");
            let public_base_url = opts.take("public_base_url");
            let access_key_id = opts.take("access_key_id");
            let secret_access_key = opts.take_secret("secret_access_key")?;
            let force_path_style = opts.take_bool("force_path_style")?.unwrap_or(false);
            opts.finish()?;
            BucketBinding::S3 {
                cloud_name: body.to_string(),
                region,
                endpoint,
                key_prefix,
                public_base_url,
                access_key_id,
                secret_access_key,
                force_path_style,
            }
        }
        other => {
            return Err(UriError::UnknownScheme {
                scheme: other.to_string(),
                expected: "gs, s3",
            });
        }
    };
    Ok(binding)
}

fn parse_sql(_name: &str, uri: &str) -> Result<SqlBinding, UriError> {
    let (scheme, body, mut opts) = split_uri(uri)?;
    let binding = match scheme {
        "postgres" | "postgresql" => {
            let (host, database) = match body.split_once('/') {
                Some((host, database)) if !host.is_empty() && !database.is_empty() => {
                    (host.to_string(), database.to_string())
                }
                _ => {
                    return Err(UriError::Malformed(
                        "expected \"postgres://HOST[:PORT]/DBNAME\"".to_string(),
                    ));
                }
            };
            let user = opts.take("user");
            let password = opts.take_secret("password")?.map(SqlPassword::Env);
            let sslmode = match opts.take("sslmode") {
                Some(value) => Some(SslMode::parse(&value)?),
                None => None,
            };
            opts.finish()?;
            SqlBinding::Postgres {
                host,
                database,
                user,
                password,
                sslmode,
            }
        }
        other => {
            return Err(UriError::UnknownScheme {
                scheme: other.to_string(),
                expected: "postgres",
            });
        }
    };
    Ok(binding)
}

fn parse_pubsub(_name: &str, uri: &str) -> Result<PubSubBinding, UriError> {
    let (scheme, body, mut opts) = split_uri(uri)?;
    let lookupd = match scheme {
        "nsq" => false,
        "nsqlookupd" => true,
        other => {
            return Err(UriError::UnknownScheme {
                scheme: other.to_string(),
                expected: "nsq, nsqlookupd",
            });
        }
    };
    if body.is_empty() {
        return Err(UriError::MissingField("host"));
    }
    let hosts = body
        .split(',')
        .map(|addr| {
            let addr = addr.trim();
            if lookupd {
                nsq_host(&format!("http://{addr}"))
            } else {
                nsq_host(addr)
            }
            .ok_or_else(|| {
                UriError::Malformed(format!(
                    "{addr:?} is not a host, as in \"{scheme}://HOST[:PORT][,HOST[:PORT]...]\""
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let topic = opts.take("topic");
    if let Some(topic) = &topic
        && !valid_nsq_name(topic)
    {
        return Err(UriError::Malformed(format!(
            "option \"topic\" is {topic:?}, which NSQ doesn't take as a topic name: 1 to 64 \
             letters, digits, '.', '_' and '-'"
        )));
    }
    opts.finish()?;
    Ok(PubSubBinding::Nsq { hosts, topic })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{SettingsLayer, SettingsSource, StackedSettings};

    fn resolved(toml: &str) -> ResolvedSettings {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(SettingsLayer::parse(SettingsSource::App, toml).unwrap());
        ResolvedSettings::from_stack(stack)
    }

    fn bindings(toml: &str) -> ResourceBindings {
        resolved(toml).resource_bindings().unwrap()
    }

    #[test]
    fn no_tables_yields_empty_bindings() {
        let b = ResolvedSettings::from_stack(StackedSettings::with_defaults())
            .resource_bindings()
            .unwrap();
        assert!(b.is_empty());
    }

    #[test]
    fn gcs_bucket_basic() {
        let b = bindings("[resources.objects]\nfoo = \"gs://my-foo\"\n");
        assert_eq!(
            b.objects["foo"],
            BucketBinding::Gcs {
                cloud_name: "my-foo".to_string(),
                endpoint: None,
                anonymous: false,
                key_prefix: None,
                public_base_url: None,
            }
        );
    }

    #[test]
    fn s3_bucket_with_custom_endpoint_and_region() {
        // A custom S3-compatible provider (e.g. Cloudflare R2) via endpoint.
        let b = bindings(
            "[resources.objects]\n\
             backup = \"s3://bkt?region=auto&endpoint=https://acct.r2.cloudflarestorage.com&access_key_id=$R2_KEY&secret_access_key=$R2_SECRET\"\n",
        );
        assert_eq!(
            b.objects["backup"],
            BucketBinding::S3 {
                cloud_name: "bkt".to_string(),
                region: "auto".to_string(),
                endpoint: Some("https://acct.r2.cloudflarestorage.com".to_string()),
                key_prefix: None,
                public_base_url: None,
                access_key_id: Some("$R2_KEY".to_string()),
                secret_access_key: Some(SecretRef {
                    env: "R2_SECRET".to_string()
                }),
                force_path_style: false,
            }
        );
    }

    #[test]
    fn s3_bucket_with_path_style_addressing() {
        // MinIO behind a host name, such as a Docker Compose service's.
        let b = bindings(
            "[resources.objects]\n\
             files = \"s3://files?region=us-east-1&endpoint=http://minio:9000&force_path_style=true\"\n",
        );
        match &b.objects["files"] {
            BucketBinding::S3 {
                endpoint,
                force_path_style,
                ..
            } => {
                assert_eq!(endpoint.as_deref(), Some("http://minio:9000"));
                assert!(force_path_style);
            }
            other => panic!("expected S3, got {other:?}"),
        }

        let err =
            resolved("[resources.objects]\nfiles = \"s3://files?region=r&force_path_style=yes\"\n")
                .resource_bindings()
                .unwrap_err();
        assert!(
            matches!(err, ResourceBindingError::MalformedUri { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn s3_bucket_requires_region() {
        let err = resolved("[resources.objects]\nimages = \"s3://my-images\"\n")
            .resource_bindings()
            .unwrap_err();
        assert!(matches!(
            err,
            ResourceBindingError::MissingField {
                field: "region",
                ..
            }
        ));
    }

    #[test]
    fn inline_secret_is_rejected() {
        let err =
            resolved("[resources.objects]\nx = \"s3://b?region=r&secret_access_key=hunter2\"\n")
                .resource_bindings()
                .unwrap_err();
        assert!(matches!(
            err,
            ResourceBindingError::InlineSecret {
                field: "secret_access_key",
                ..
            }
        ));
    }

    #[test]
    fn braced_env_reference_parses() {
        let b = bindings(
            "[resources.objects]\nx = \"s3://b?region=r&secret_access_key=${MY_SECRET}\"\n",
        );
        match &b.objects["x"] {
            BucketBinding::S3 {
                secret_access_key: Some(s),
                ..
            } => assert_eq!(s.env, "MY_SECRET"),
            other => panic!("expected S3 with secret, got {other:?}"),
        }
    }

    #[test]
    fn unknown_scheme_for_objects() {
        let err = resolved("[resources.objects]\nx = \"ftp://nope\"\n")
            .resource_bindings()
            .unwrap_err();
        assert!(matches!(
            err,
            ResourceBindingError::UnknownScheme { scheme, .. } if scheme == "ftp"
        ));
    }

    #[test]
    fn unknown_option_is_rejected() {
        let err = resolved("[resources.objects]\nx = \"gs://b?bogus=1\"\n")
            .resource_bindings()
            .unwrap_err();
        assert!(matches!(
            err,
            ResourceBindingError::UnknownOption { option, .. } if option == "bogus"
        ));
    }

    #[test]
    fn a_postgres_database_takes_a_user_password_and_sslmode() {
        let b = bindings(
            "[resources.postgres]\nusers = \"postgres://db.example.com:5432/users_prod?user=app&password=$DB_PASS&sslmode=require\"\n",
        );
        assert_eq!(
            b.postgres["users"],
            SqlBinding::Postgres {
                host: "db.example.com:5432".to_string(),
                database: "users_prod".to_string(),
                user: Some("app".to_string()),
                password: Some(SqlPassword::Env(SecretRef {
                    env: "DB_PASS".to_string()
                })),
                sslmode: Some(SslMode::Require),
            }
        );
    }

    #[test]
    fn a_postgres_database_needs_its_name() {
        let err = resolved("[resources.postgres]\nusers = \"postgres://db.example.com:5432\"\n")
            .resource_bindings()
            .unwrap_err();
        assert!(matches!(err, ResourceBindingError::MalformedUri { .. }));
    }

    #[test]
    fn missing_scheme_is_malformed() {
        let err = resolved("[resources.objects]\nx = \"my-foo\"\n")
            .resource_bindings()
            .unwrap_err();
        assert!(matches!(err, ResourceBindingError::MalformedUri { .. }));
    }

    #[test]
    fn nsq_topics_take_hosts_and_a_topic_name() {
        let b = bindings(
            "[resources.pubsub]\n\
             orders = \"nsq://localhost:4150\"\n\
             signups = \"nsq://nsq-a,nsq-b:4250\"\n\
             audit = \"nsqlookupd://localhost\"\n\
             payments = \"nsq://localhost:4150?topic=payments_v2\"\n",
        );
        let nsq = |hosts: &[&str], topic: Option<&str>| PubSubBinding::Nsq {
            hosts: hosts.iter().map(|h| h.to_string()).collect(),
            topic: topic.map(str::to_string),
        };
        assert_eq!(b.pubsub["orders"], nsq(&["localhost:4150"], None));
        assert_eq!(
            b.pubsub["signups"],
            nsq(&["nsq-a:4150", "nsq-b:4250"], None)
        );
        assert_eq!(b.pubsub["audit"], nsq(&["http://localhost:4161"], None));
        assert_eq!(
            b.pubsub["payments"],
            nsq(&["localhost:4150"], Some("payments_v2"))
        );
    }

    #[test]
    fn a_pubsub_uri_that_doesnt_say_where_is_an_error() {
        let cases = [
            ("kafka://a", "unsupported scheme \"kafka\""),
            ("nsq://", "missing required host"),
            ("nsq://a,,b", "\"\" is not a host"),
            ("nsq://a?topic=bad%20name", "doesn't take as a topic name"),
            ("nsq://a?channel=c", "unknown option \"channel\""),
        ];
        for (uri, want) in cases {
            let err = resolved(&format!("[resources.pubsub]\nt = \"{uri}\"\n"))
                .resource_bindings()
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{uri}: {err}");
        }
    }

    #[test]
    fn a_topic_is_remapped_by_its_entry_before_the_default_broker() {
        let b = bindings(
            "[resources.pubsub]\norders = \"nsq://own:4150\"\n\
             [pubsub]\ndefault-broker = \"team\"\n\
             [pubsub.broker.team]\ntype = \"nsq\"\nhosts = [\"team:4150\"]\ntopic-prefix = \"app.\"\n",
        );
        assert_eq!(
            b.pubsub_topic("orders"),
            Some(RemappedTopic {
                hosts: vec!["own:4150".to_string()],
                topic: "orders".to_string(),
                by: "[resources.pubsub]".to_string(),
            })
        );
        assert_eq!(
            b.pubsub_topic("signups"),
            Some(RemappedTopic {
                hosts: vec!["team:4150".to_string()],
                topic: "app.signups".to_string(),
                by: "[pubsub] default-broker = \"team\"".to_string(),
            })
        );
        assert_eq!(bindings("").pubsub_topic("orders"), None);
        assert_eq!(
            b.pubsub_topic("orders").unwrap().uri("orders"),
            "nsq://own:4150"
        );
        assert_eq!(
            b.pubsub_topic("signups").unwrap().uri("signups"),
            "nsq://team:4150?topic=app.signups"
        );
        let lookupd = RemappedTopic {
            hosts: vec!["http://a:4161".to_string(), "http://b:4161".to_string()],
            topic: "t".to_string(),
            by: String::new(),
        };
        assert_eq!(lookupd.uri("t"), "nsqlookupd://a:4161,b:4161");
        assert_eq!(lookupd.name_error(), None);
        let long = RemappedTopic {
            topic: format!("app.{}", "t".repeat(61)),
            ..lookupd
        };
        assert!(
            long.name_error()
                .unwrap()
                .contains("is not a name NSQ takes")
        );
    }
}
