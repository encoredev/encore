//! Span-free, language-agnostic representation of Encore infrastructure
//! resources. Both the TypeScript and (future) Go frontends produce these.
//!
//! These types are intentionally stripped of source spans, parser AST types, and
//! resolved object references — that resolution is out of scope for milestone 1
//! and would couple the summary IR to a particular language's AST.

use serde::Serialize;

use super::NodeId;

/// Tags: the key/value classification a domain, a service, a frontend, a
/// gateway or a resource declares (`data: "pci"`), for policies to read.
/// Sorted by key.
pub type Tags = std::collections::BTreeMap<String, String>;

/// The kind of an infrastructure resource. Used (together with the resource
/// name and a disambiguator) as the stable identity of a [`ResourceSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    PubSubTopic,
    PubSubSubscription,
    SqlDatabase,
    Bucket,
    CronJob,
    Secret,
    Metric,
    RedisDatabase,
    Config,
    ContextField,
    #[serde(rename = "clickhouse_database")]
    ClickHouseDatabase,
}

/// One discovered resource, as produced by a language frontend's module walk.
///
/// The identity of a resource — `(kind, name, disambiguator)` — never includes
/// byte offsets (mirroring rust-analyzer's `AstIdMap`), so inserting lines above
/// a resource doesn't change its identity. This summary is entirely span-free:
/// the node ids point at expressions from which the salsa layer recovers the
/// source range and doc comment *positionally* (via the freshly-parsed module),
/// so span churn never invalidates the summary itself.
#[derive(Debug, Clone, PartialEq, salsa::Update)]
pub struct ResourceSummary {
    pub kind: ResourceKind,
    /// The resource's primary name (resource name / secret name),
    /// or the bind name when the resource itself is unnamed.
    pub name: String,
    /// Tie-breaker for multiple resources sharing the same `(kind, name)`.
    pub disambiguator: u32,
    /// The identifier the resource is bound to, if any.
    pub bind_name: Option<String>,
    /// The span-free resource data (doc comments are recovered positionally).
    pub data: Resource,
    /// The constructor expression's stable id; the doc comment is recovered from
    /// its position later.
    pub node_id: NodeId,
    /// The name literal's stable id (e.g. the `"my-bucket"` argument); resolved
    /// to the range that name-level diagnostics (duplicate, invalid name) point
    /// at. Falls back to `node_id` when the name has no dedicated expression.
    pub name_node_id: NodeId,
}

/// A discovered infrastructure resource.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Resource {
    PubSubTopic(Topic),
    PubSubSubscription(Subscription),
    SqlDatabase(SqlDatabase),
    Bucket(Bucket),
    CronJob(CronJob),
    Secret(Secret),
    Metric(Metric),
    RedisDatabase(RedisDatabase),
    Config(Config),
    ContextField(ContextField),
    #[serde(rename = "clickhouse_database")]
    ClickHouseDatabase(ClickHouseDatabase),
}

impl Resource {
    /// The resource's tags, whatever its kind.
    pub fn tags(&self) -> &Tags {
        match self {
            Resource::PubSubTopic(r) => &r.tags,
            Resource::PubSubSubscription(r) => &r.tags,
            Resource::SqlDatabase(r) => &r.tags,
            Resource::Bucket(r) => &r.tags,
            Resource::CronJob(r) => &r.tags,
            Resource::Secret(r) => &r.tags,
            Resource::Metric(r) => &r.tags,
            Resource::RedisDatabase(r) => &r.tags,
            Resource::Config(r) => &r.tags,
            Resource::ContextField(r) => &r.tags,
            Resource::ClickHouseDatabase(r) => &r.tags,
        }
    }

    pub fn kind(&self) -> ResourceKind {
        match self {
            Resource::PubSubTopic(_) => ResourceKind::PubSubTopic,
            Resource::PubSubSubscription(_) => ResourceKind::PubSubSubscription,
            Resource::SqlDatabase(_) => ResourceKind::SqlDatabase,
            Resource::Bucket(_) => ResourceKind::Bucket,
            Resource::CronJob(_) => ResourceKind::CronJob,
            Resource::Secret(_) => ResourceKind::Secret,
            Resource::Metric(_) => ResourceKind::Metric,
            Resource::RedisDatabase(_) => ResourceKind::RedisDatabase,
            Resource::Config(_) => ResourceKind::Config,
            Resource::ContextField(_) => ResourceKind::ContextField,
            Resource::ClickHouseDatabase(_) => ResourceKind::ClickHouseDatabase,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "kebab-case")]
pub enum DeliveryGuarantee {
    AtLeastOnce,
    ExactlyOnce,
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Topic {
    pub name: String,
    pub delivery_guarantee: DeliveryGuarantee,
    /// Each message is published with an ordering key, and the messages
    /// sharing a key are delivered in the order they were published.
    pub ordered: bool,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// A resolved reference to another resource's declaring variable: which
/// package declares it, and the variable's name.
///
/// Produced by the Go frontend, whose discovery is package-aware; the other
/// frontends leave references textual for now (`None` here), preserving
/// their behavior.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct ResourceTarget {
    /// The declaring package's import path.
    pub package: String,
    /// The package-level variable's name.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Subscription {
    pub name: String,
    /// The referenced topic, as written (`Orders`, `other.Orders`).
    pub topic: Option<String>,
    /// The referenced topic's declaration, when the frontend resolved it.
    pub topic_target: Option<ResourceTarget>,
    pub ack_deadline_ms: u64,
    pub message_retention_ms: u64,
    pub min_retry_backoff_ms: u64,
    pub max_retry_backoff_ms: u64,
    /// How many times a message is delivered, the first time included, before
    /// it is dead-lettered: in [`MAX_ATTEMPTS`].
    pub max_attempts: u32,
    pub max_concurrency: Option<u32>,
    /// The subscription's filter as written, which the frontend has checked
    /// parses: it receives only the messages it matches. `None` receives
    /// them all.
    pub filter: Option<String>,
    /// The Worker of the owning service that consumes it (ADR 0014), as
    /// written: its `worker` option. `None`: the service's main process.
    /// Checked against the owner's Workers in [`crate::validate`].
    pub worker: Option<String>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// The metadata encodes subscription durations as signed nanoseconds.
pub(crate) const MAX_SUBSCRIPTION_DURATION_MS: u64 = i64::MAX as u64 / 1_000_000;

/// Checks a subscription's filter, as written, is one both clouds can take:
/// the diagnostic's message if not.
pub fn check_subscription_filter(source: &str) -> Result<(), String> {
    encore_pubsub_filter::Filter::parse(source)
        .map(|_| ())
        .map_err(|err| format!("invalid filter: {err}"))
}

/// Checks an environment set expression, as written: the diagnostic's message
/// if it does not parse.
pub fn check_envset(source: &str) -> Result<(), String> {
    encore_envset::EnvSet::parse(source)
        .map(|_| ())
        .map_err(|err| format!("invalid environment set: {err}"))
}

/// The attempts a subscription can allow: at most what every cloud can be
/// told, GCP Pub/Sub's 100 being the lowest maximum. Its minimum is 5, which it
/// takes a lower number as.
pub const MAX_ATTEMPTS: std::ops::RangeInclusive<u32> = 1..=100;

/// The attempts of a subscription that does not say.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 100;

/// `n`, as a subscription's written concurrency, when it is at least 1 and
/// within the `int32` it is in the metadata.
pub fn check_max_concurrency(n: i64) -> Option<u32> {
    let n = i32::try_from(n).ok().filter(|&n| n > 0)?;
    u32::try_from(n).ok()
}

/// `n`, as a subscription's written attempts, when it is in [`MAX_ATTEMPTS`].
pub fn check_max_attempts(n: i64) -> Option<u32> {
    u32::try_from(n).ok().filter(|n| MAX_ATTEMPTS.contains(n))
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct SqlDatabase {
    pub name: String,
    /// The configured migrations directory, relative to the defining file.
    pub migrations_path: Option<String>,
    pub migrations_source: Option<String>,
    /// The migrations directory resolved against the defining file's directory
    /// (absolute on disk). Computed during metadata assembly, where the file's
    /// path is known; `None` when no `migrations_path` was configured.
    pub migrations_dir: Option<String>,
    /// The migrations in `migrations_dir`, lowest version first and a
    /// version's up file before its down, as the directory was last listed
    /// (see [`crate::migrations`]). Filled during metadata assembly; empty
    /// when there is no directory or nothing in it is named as a migration.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub migrations: Vec<SqlMigration>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// A ClickHouse database: a database on the app's ClickHouse server, with
/// its own migrations, in Encore's layout only.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct ClickHouseDatabase {
    pub name: String,
    /// The configured migrations directory, relative to the defining file.
    pub migrations_path: Option<String>,
    /// The migrations directory resolved against the defining file's
    /// directory, as a SQL database's is.
    pub migrations_dir: Option<String>,
    /// The migrations in `migrations_dir`, as a SQL database's are, always
    /// in Encore's `{n}_{desc}.up.sql` layout.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub migrations: Vec<SqlMigration>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// One file of a database's migrations directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct SqlMigration {
    /// The file's absolute path.
    pub path: String,
    pub number: u64,
    pub description: String,
    /// Whether it applies the migration (`.up.`), rather than reverting it.
    pub is_up: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Bucket {
    pub name: String,
    pub versioned: bool,
    pub public: bool,
    /// The class an upload gets when it names none.
    pub storage_class: StorageClass,
    /// In declaration order, as [`super::WrittenBucket::check`] passed them.
    pub lifecycle: Vec<LifecycleRule>,
    /// Every object is kept at least this many days after it was written.
    pub retention_days: Option<u32>,
    /// Objects may carry their own retain-until time.
    pub object_retention: bool,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// A bucket's storage class. `Standard` doubles as "not declared".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum StorageClass {
    #[default]
    Standard,
    Infrequent,
    Cold,
    /// The bucket only; never an upload's.
    Auto,
}

/// An optional prefix and at least one action. Days count from when an
/// object was written, or for the noncurrent fields, from when it was
/// replaced or removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct LifecycleRule {
    pub prefix: Option<String>,
    pub move_to_infrequent_after_days: Option<u32>,
    pub move_to_cold_after_days: Option<u32>,
    pub delete_after_days: Option<u32>,
    pub delete_noncurrent_after_days: Option<u32>,
    pub keep_noncurrent_versions: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct CronJob {
    pub name: String,
    pub title: Option<String>,
    /// The path the job requests of its service.
    pub path: String,
    /// The service the job requests its path of: the one whose directory
    /// holds the declaration. Resolved during metadata assembly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    pub schedule: CronJobSchedule,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
    /// Its `run_in` option, as written.
    #[serde(skip_serializing_if = "CronRunIn::is_unset")]
    pub run_in: CronRunIn,
}

/// A cron job's `run_in` option: the kinds of environment it is scheduled
/// in. A kind it does not name has its default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct CronRunIn {
    /// On a developer's machine, during a session of the app. Unset is
    /// false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
}

impl CronRunIn {
    /// Whether the declaration names no kind of environment.
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CronJobSchedule {
    /// Every N minutes.
    Every { minutes: u32 },
    /// A 5-field cron expression.
    Cron { expr: String },
}

/// Who a secret belongs to, which decides both its value and its namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum SecretScope {
    /// Scoped to the service that declares it: two services may each declare a
    /// secret of the same name and hold different values in them. This is the
    /// default, so that adding a secret to one service cannot collide with — or
    /// silently reuse — a name another service already took.
    Service,
    /// Shared by the whole app: one value, readable from any service. Declaring
    /// one is a deliberate act, because it couples the services that read it.
    Shared,
    /// One value for the whole app, like a shared secret, but provided to every
    /// service without being granted: reading it is not a usage.
    Global,
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Secret {
    pub name: String,
    pub scope: SecretScope,
    /// The service that declares this secret, for [`SecretScope::Service`].
    ///
    /// Computed during metadata assembly: the span-free walk never sees the
    /// defining file's path, and the owning service is a file-location
    /// question. Always `None` for a shared secret,
    /// and `None` for a service-scoped one declared outside any service — which
    /// [`crate::validate`] rejects.
    pub service_name: Option<String>,
    /// The declaration's `description` option: what the secret is, who owns
    /// it, how to rotate it. The metadata's doc is the declaration's doc
    /// comment, else this — the one way to document a secret in a language
    /// with no doc comment on an assignment, as Python has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the secret is declared optional (`OptionalSecret`), meaning it
    /// may be left unset in environments not matched by `required_in` and reads
    /// as absent when unset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// For an optional secret (`optional == true`), the envset expression of
    /// environments in which the secret is still required to be set for deploys
    /// (validated with [`encore_envset::EnvSet::parse`]). `None` means optional
    /// in every environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_in: Option<String>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// The OTel instrument a metric is.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    Counter,
    UpDownCounter,
    Histogram {
        /// Advisory explicit bucket boundaries, as declared.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        buckets: Vec<f64>,
    },
    Gauge,
}

/// One field of a metric group's label type, recorded as an attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct MetricLabel {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What its values are; `None` when its type does not say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<LabelValue>,
}

/// What a label's values are, across languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum LabelValue {
    String,
    Int,
    Bool,
}

/// Who a metric belongs to: the same three scopes a secret has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum MetricScope {
    /// Local to the service that declares it, and only that service records to
    /// it: two services may each declare a metric of the same name.
    Service,
    /// Shared by the whole app: any service may record to it, and each that
    /// does is recorded as using it.
    Shared,
    /// One metric for the whole app, which any code may record to. Recording
    /// to it is not a usage.
    Global,
}

#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Metric {
    pub name: String,
    /// Serialized as `metric_kind`: `kind` is the [`Resource`] tag.
    #[serde(rename = "metric_kind")]
    pub kind: MetricKind,
    /// A group's label type's fields; empty for a plain metric.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<MetricLabel>,
    /// A group's label type as its declaring file names it, for a frontend
    /// that resolves it to `labels` across files during metadata assembly.
    #[serde(skip)]
    pub label_type: Option<super::SymbolRef>,
    pub scope: MetricScope,
    /// The service that declares this metric, for [`MetricScope::Service`].
    /// Computed during metadata assembly, as a secret's is: `None` for a
    /// service-scoped metric declared outside any service, which
    /// [`crate::validate`] rejects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// What the metric is measured in, where the declaration says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// A `description` option. A doc comment, where there is one, takes its
    /// place in the metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

impl Metric {
    /// The instrument name the metric is exported under: a service-scoped
    /// metric's is `<service>.<name>`, a shared or global one's its name.
    pub fn exported_name(&self) -> String {
        match (self.scope, &self.service_name) {
            (MetricScope::Service, Some(service)) => format!("{service}.{}", self.name),
            _ => self.name.clone(),
        }
    }
}

/// A Redis database: a resource of its own, with no cluster above it and no
/// keyspaces below it.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct RedisDatabase {
    pub name: String,
    /// Whether the data must survive a restart. Without it the database is a
    /// cache.
    pub persistent: bool,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// Who a config belongs to: the same three scopes a secret has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum ConfigScope {
    /// The declaring service's own: two services may each declare a config of
    /// the same name and hold different values in them.
    Service,
    /// One value for the whole app; each service that reads it is recorded as
    /// using it.
    Shared,
    /// One value for the whole app, provided to every service: reading it is
    /// not a usage.
    Global,
}

/// A config: a typed value a service reads, written in its own
/// `<name>.config.toml` (or `.json`).
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct Config {
    pub name: String,
    pub scope: ConfigScope,
    /// The value's type as the declaration writes it (`Checkout` in
    /// `Config<Checkout>`), unresolved; `None` when it names none, which the
    /// frontend reports.
    #[serde(skip)]
    pub value_type: Option<TypeExpr>,
    /// The service that declares this config, for [`ConfigScope::Service`].
    /// Computed during metadata assembly, as a secret's is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// The JSON Schema of the value, derived from its type during metadata
    /// assembly. `None` when the type cannot be described, which is reported
    /// where it is declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_schema: Option<String>,
    /// The fields of the type that read a secret, each a declaration of that
    /// secret. Computed with the schema.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub secret_fields: Vec<ConfigSecretField>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// A Request Context field (ADR 0009): a typed value that travels with a
/// request through the app, set by gateway middleware or by a service for the
/// calls it makes, and read by the services the request reaches.
///
/// Fields are app-wide, like a global secret: declared once anywhere in the
/// app — in a service, or in a package outside every service — with a
/// kebab-case name unique in the app, and referenced elsewhere, in any
/// language, by name.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct ContextField {
    pub name: String,
    /// Whether the field also travels on Pub/Sub messages published with it
    /// set, to the context of the handlers receiving them.
    pub pubsub: bool,
    /// Whether the value is put on the request's spans, as an attribute.
    pub trace: bool,
    /// The JSON Schema of the value, derived from the declared type during
    /// metadata assembly, in the form a config's is. `None` when the type
    /// cannot be described, which is reported where it is declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_schema: Option<String>,
    /// Its `tags` option: the key/value classification policies read, as
    /// written. [`crate::tags::check`] says whether they follow the rules.
    #[serde(skip_serializing_if = "Tags::is_empty")]
    pub tags: Tags,
}

/// A field of a config's type that reads a secret rather than holding a value:
/// `#[config(secret = "StripeKey")] api_key: Secret`. The secret has the
/// config's own scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct ConfigSecretField {
    /// The secret's name. Its scope is the config's own.
    pub name: String,
    /// Where the field is in the value, as a dotted path (`stripe.api_key`).
    pub field: String,
}

/// A type as source writes it, before any name in it is resolved: a path with
/// its generic arguments (`Vec<Promo>`, `crate::types::Checkout`), or one of
/// the few other shapes a config type could take.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub enum TypeExpr {
    Path {
        segments: Vec<String>,
        args: Vec<TypeExpr>,
    },
    Tuple(Vec<TypeExpr>),
    Array(Box<TypeExpr>),
    Reference(Box<TypeExpr>),
    /// Anything else, as written: refused wherever a config meets it.
    Other(String),
}

impl std::fmt::Display for TypeExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TypeExpr::Path { segments, args } => {
                f.write_str(&segments.join("::"))?;
                if !args.is_empty() {
                    f.write_str("<")?;
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        write!(f, "{a}")?;
                    }
                    f.write_str(">")?;
                }
                Ok(())
            }
            TypeExpr::Tuple(items) => {
                f.write_str("(")?;
                for (i, a) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{a}")?;
                }
                f.write_str(")")
            }
            TypeExpr::Array(inner) => write!(f, "[{inner}; _]"),
            TypeExpr::Reference(inner) => write!(f, "&{inner}"),
            TypeExpr::Other(text) => f.write_str(text),
        }
    }
}
