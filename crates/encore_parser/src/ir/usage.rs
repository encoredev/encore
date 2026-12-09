//! Span-free, language-agnostic representation of resource usage (ADR 0004):
//! which service uses which resource, and for which operations.
//!
//! The pipeline, per file:
//!
//! 1. The language frontend resolves every reference to a **Bind** — a name
//!    bound to a resource, by its constructor or by `.named()` — and records
//!    its [`UseShape`]: a method call, a reference-creating call, an argument
//!    to an SDK function, or something else. That is a [`ResolvedUse`].
//! 2. A per-language table ([`crate::usage::UsageTables`]) turns each shape
//!    into the [`Operation`]s it performs, or into a diagnostic when the shape
//!    is not a usage the ADR allows (aliasing, a method value, …).
//! 3. The file's owning service claims the resulting [`UsageSite`]s.
//!
//! Everything here addresses source by [`NodeId`], so a whitespace edit leaves
//! it unchanged; [`UsageRecord`] is the positioned form, recovered from fresh
//! positions for the metadata's `recorded_at`.

use serde::Serialize;

use super::{NodeId, ResourceKind};

/// A resource as usage refers to it: its kind and name. Language-neutral, so a
/// `.named()` Bind in one language can refer to a resource another declares.
///
/// Subscriptions are named `<topic>.<subscription>`, the key the metadata uses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
pub struct ResourceRef {
    pub kind: ResourceKind,
    pub name: String,
}

/// A Bind that refers to an existing resource by name rather than creating
/// one: `objects.Named("uploads")`, `Bucket.named("uploads")`.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct NamedBind {
    /// The module-scope name the resource is bound to.
    pub bind_name: String,
    pub resource: ResourceRef,
    /// The `named` call, and the name literal inside it.
    pub node_id: NodeId,
    pub name_node_id: NodeId,
    /// What a Bind to a metric states of it, which its declaration must
    /// match. `None` for every other kind.
    pub metric: Option<NamedMetric>,
}

/// A metric as a `named` Bind states it: `CounterGroup::<Outcome>::named` is a
/// counter group labeled by `Outcome`. The scope is the declaration's.
#[derive(Debug, Clone, PartialEq, salsa::Update)]
pub struct NamedMetric {
    /// The kind; a histogram's buckets are its declaration's, so empty.
    pub kind: super::MetricKind,
    /// The label type of a group, as the Bind's file names it; `None` for a
    /// plain metric.
    pub label_type: Option<SymbolRef>,
}

// `kind` holds no buckets, so no NaN.
impl Eq for NamedMetric {}

/// Something a usage does to a resource. One enum across kinds; each maps to
/// its kind's own enum in the metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    // SQL databases. An SDK that does not distinguish reads from writes
    // records both for every database usage (ADR 0004).
    DatabaseRead,
    DatabaseWrite,
    DatabaseAdmin,
    // Buckets.
    ListObjects,
    ReadObjectContents,
    WriteObject,
    UpdateObjectMetadata,
    GetObjectMetadata,
    DeleteObject,
    // Writing or deleting an object only if it is still a given revision.
    WriteObjectIfMatch,
    DeleteObjectIfMatch,
    GetPublicUrl,
    SignedUploadUrl,
    SignedDownloadUrl,
    // Topics.
    Publish,
    // Subscriptions: implied by declaring one, in the declaring service.
    Receive,
    // Secrets: reading the value. The metadata records the read, not an
    // operation.
    ReadSecret,
    // Configs: reading the value. The metadata records the read, not an
    // operation.
    ReadConfig,
    // Metrics: recording to one. The metadata records it for a shared metric
    // only.
    RecordMetric,
    // Redis databases. A command called on the database records its family
    // and whether it reads or writes. `RedisRead` and `RedisWrite` cover every
    // family: what a usage records when its commands cannot be seen where it
    // is made — a handle to pass on, a transaction, a script.
    RedisRead,
    RedisWrite,
    RedisGenericRead,
    RedisGenericWrite,
    RedisStringRead,
    RedisStringWrite,
    RedisBitmapRead,
    RedisBitmapWrite,
    RedisHashRead,
    RedisHashWrite,
    RedisListRead,
    RedisListWrite,
    RedisSetRead,
    RedisSetWrite,
    RedisSortedSetRead,
    RedisSortedSetWrite,
    RedisGeoRead,
    RedisGeoWrite,
    RedisStreamRead,
    RedisStreamWrite,
    RedisSubscribe,
    RedisPublish,
    RedisHyperLogLogRead,
    RedisHyperLogLogWrite,
    // RedisJSON's `JSON.*` commands.
    RedisJsonRead,
    RedisJsonWrite,
    // ClickHouse databases: the same three levels as a SQL database's.
    #[serde(rename = "clickhouse_read")]
    ClickHouseRead,
    #[serde(rename = "clickhouse_write")]
    ClickHouseWrite,
    #[serde(rename = "clickhouse_admin")]
    ClickHouseAdmin,
}

impl Operation {
    /// The kind of resource this operation applies to.
    pub fn kind(self) -> ResourceKind {
        match self {
            Operation::DatabaseRead | Operation::DatabaseWrite | Operation::DatabaseAdmin => {
                ResourceKind::SqlDatabase
            }
            Operation::ListObjects
            | Operation::ReadObjectContents
            | Operation::WriteObject
            | Operation::UpdateObjectMetadata
            | Operation::GetObjectMetadata
            | Operation::DeleteObject
            | Operation::WriteObjectIfMatch
            | Operation::DeleteObjectIfMatch
            | Operation::GetPublicUrl
            | Operation::SignedUploadUrl
            | Operation::SignedDownloadUrl => ResourceKind::Bucket,
            Operation::Publish => ResourceKind::PubSubTopic,
            Operation::Receive => ResourceKind::PubSubSubscription,
            Operation::ReadSecret => ResourceKind::Secret,
            Operation::ReadConfig => ResourceKind::Config,
            Operation::RecordMetric => ResourceKind::Metric,
            Operation::RedisRead
            | Operation::RedisWrite
            | Operation::RedisGenericRead
            | Operation::RedisGenericWrite
            | Operation::RedisStringRead
            | Operation::RedisStringWrite
            | Operation::RedisBitmapRead
            | Operation::RedisBitmapWrite
            | Operation::RedisHashRead
            | Operation::RedisHashWrite
            | Operation::RedisListRead
            | Operation::RedisListWrite
            | Operation::RedisSetRead
            | Operation::RedisSetWrite
            | Operation::RedisSortedSetRead
            | Operation::RedisSortedSetWrite
            | Operation::RedisGeoRead
            | Operation::RedisGeoWrite
            | Operation::RedisStreamRead
            | Operation::RedisStreamWrite
            | Operation::RedisSubscribe
            | Operation::RedisPublish
            | Operation::RedisHyperLogLogRead
            | Operation::RedisHyperLogLogWrite
            | Operation::RedisJsonRead
            | Operation::RedisJsonWrite => ResourceKind::RedisDatabase,
            Operation::ClickHouseRead | Operation::ClickHouseWrite | Operation::ClickHouseAdmin => {
                ResourceKind::ClickHouseDatabase
            }
        }
    }
}

/// A declaration in an Infra SDK, by identity: the module (Go import path, npm
/// specifier, Python module, Rust path) and the name it declares there. How
/// SDK functions and permission types are recognized, so a table entry never
/// depends on how the app spelled the import.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub struct SdkName {
    pub module: String,
    pub name: String,
}

impl SdkName {
    pub fn new(module: impl Into<String>, name: impl Into<String>) -> Self {
        SdkName {
            module: module.into(),
            name: name.into(),
        }
    }
}

/// The permission set a reference asks for (`bucket.ref<Uploader & Lister>()`,
/// `objects.BucketRef[objects.Uploader](bkt)`), expanded to SDK permission
/// types — or why it could not be.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum PermSet {
    Perms(Vec<SdkName>),
    Invalid(String),
}

/// How a Bind is referenced, by syntactic shape.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum UseShape {
    /// `bind.method(...)`.
    MethodCall(String),
    /// `bind.family().command(...)`: a command of one of the kind's command
    /// families (a Redis database's `string()`, `stream()`, …). `command` is
    /// `None` when the family is not called on directly — stored, or passed
    /// on — which leaves nothing to tell what it is used for.
    FamilyCall {
        family: String,
        command: Option<String>,
    },
    /// `bind.name` not called: a field, or a method value (which the ADR
    /// rejects: a method must be called for its operation to be known).
    FieldAccess(String),
    /// `bind.name` written: assigned, incremented, or addressed (`&bind.name`)
    /// so it can be written through. Only Go's fields can be: a TypeScript
    /// cron job's are `readonly`.
    FieldWrite(String),
    /// `bind(...)`: calling the Bind itself (a TypeScript secret).
    Call,
    /// `bind.command("NAME")`: a command the app names itself, of a kind
    /// whose [`UsageTables::commands`](crate::usage::UsageTables::commands)
    /// has `method`. `name` is `None` when it isn't a string literal.
    Command {
        method: String,
        name: Option<String>,
    },
    /// A reference: the SDK's `ref` form, with the permissions it asks for.
    Ref(PermSet),
    /// Passed to an SDK function or constructor (`pubsub.NewSubscription`,
    /// `encoretest.SetSecret`).
    SdkArg(SdkName),
    /// Anything else: aliased, passed as a plain value, returned, a computed
    /// member. Never a usage the ADR allows.
    Other,
}

/// A name as its own file sees it — before resolution decides whether it is a
/// Bind, for the frontends that resolve across files after the walk.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub enum SymbolRef {
    /// A module-scope binding of the file itself.
    Local(String),
    /// A name imported from another module: the specifier as written, and the
    /// name it exports (`default` for a default import; the member, for a
    /// namespace import's `ns.name`).
    Import { specifier: String, name: String },
}

/// A permission type as written in a reference's type argument
/// (`Uploader & Lister`, `objects.Downloader`), before it is resolved.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum PermExpr {
    /// A type name, possibly qualified by a namespace import. The Rust walk
    /// resolves paths through the file's `use`s as it goes, so a Rust
    /// qualifier is the SDK module itself (`encore::objects::perms`).
    Name {
        qualifier: Option<String>,
        name: String,
    },
    /// `A & B`: every permission of each part.
    Intersection(Vec<PermExpr>),
    /// Any other type syntax, which cannot name permissions.
    Unsupported,
}

/// How a name that may be a Bind is referenced — a [`UseShape`] before the
/// reference's permission types are resolved.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum CandidateShape {
    MethodCall(String),
    /// `bind.first(...).then(...)`: a method called on the result of another.
    /// Recorded by shape alone; whether `first` is a command family is the
    /// kind's to say, once the target is resolved.
    MethodChain {
        first: String,
        then: String,
    },
    /// `bind.field.method(...)`: a method called on a property.
    FieldMethodCall {
        field: String,
        method: String,
    },
    FieldAccess(String),
    Call,
    /// `bind.command("NAME")`, or Go's `bind.Command("NAME")`, alone or at the
    /// head of a chain: the method, and the name when it is a string literal.
    /// Recorded by shape alone; whether it is a command the app names itself
    /// is the kind's to say.
    Command {
        method: String,
        name: Option<String>,
    },
    /// A reference-making call (`ref`, Rust's `reference`), with its type
    /// argument (`None` when it has none).
    Ref(Option<PermExpr>),
    SdkArg(SdkName),
    Other,
}

/// A reference, in one file, to a name that may be a Bind.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct UsageCandidate {
    pub target: SymbolRef,
    pub shape: CandidateShape,
    pub node_id: NodeId,
}

/// A reference to a Bind, resolved to the resource it names.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ResolvedUse {
    pub resource: ResourceRef,
    /// The file whose Bind the reference resolved to, as the workspace names
    /// it: the file declaring the resource, unless the Bind is `named`.
    pub bound_in: String,
    pub shape: UseShape,
    /// The whole usage expression (`db.Query(...)`, `topic.ref<P>()`): where
    /// its record points.
    pub node_id: NodeId,
}

/// One usage in a file: a resource and the operations performed on it.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct UsageSite {
    pub resource: ResourceRef,
    /// The file whose Bind it uses: see [`ResolvedUse::bound_in`].
    pub bound_in: String,
    /// Sorted, deduplicated. Never empty: a usage that performs nothing is not
    /// a site.
    pub operations: Vec<Operation>,
    pub node_id: NodeId,
}

/// What a service does with another it depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum ServiceOperation {
    /// Calls it through a generated client: its config lists the service in
    /// `clients`.
    Client,
    /// Looks it up in code (`encore::env::service("users")` in Rust,
    /// `encore.env.service("users")` in Python, `service("users")` in
    /// TypeScript, `env.Service("users")` in Go), or makes a client for it
    /// there, and makes its own requests to its URL.
    BaseUrl,
}

/// What kind of component a [`ServiceRef`] names.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update,
)]
#[serde(rename_all = "snake_case")]
pub enum ComponentKind {
    /// One of the app's services.
    #[default]
    Service,
    /// One of its frontends: an `encore.frontend.json` frontend, or the one a
    /// service hosts, which has the service's name. Its URL is looked up in
    /// code (`encore::env::frontend("web")`).
    Frontend,
    /// One of its gateways: stock or hosted by a service. Its URL is looked
    /// up in code (`encore::env::gateway("api")`).
    Gateway,
}

impl ComponentKind {
    /// The kind, as a message names it: `"service"`.
    pub fn noun(self) -> &'static str {
        match self {
            ComponentKind::Service => "service",
            ComponentKind::Frontend => "frontend",
            ComponentKind::Gateway => "gateway",
        }
    }

    /// Whether it is [`ComponentKind::Service`]: for `skip_serializing_if`.
    pub fn is_service(&self) -> bool {
        *self == ComponentKind::Service
    }
}

/// A service, frontend or gateway named by a service: a service in its
/// config's `clients`, or any of the three by a URL lookup in its code. The
/// service whose file it is depends on the component named.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ServiceRef {
    /// The component named: a service unless `kind` says otherwise.
    pub service: String,
    pub kind: ComponentKind,
    /// [`ServiceOperation::BaseUrl`] for a frontend's or gateway's URL.
    pub operation: ServiceOperation,
    /// The call, and the name literal inside it. `None` for a config's
    /// dependency: a config has no finer span than the whole file.
    pub node_id: Option<NodeId>,
    pub name_node_id: Option<NodeId>,
}

/// The resources one service uses and the operations it performs on each —
/// the span-free permission set, which a whitespace edit never changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ServiceUsage {
    pub service: String,
    /// Sorted by resource.
    pub resources: Vec<ResourceUse>,
    /// The other services it depends on ([`ServiceRef`]), from its config
    /// and its code. Sorted by service.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ServiceUse>,
    /// The frontends whose URL its code looks up, sorted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub frontends: Vec<String>,
    /// The gateways whose URL its code looks up, sorted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gateways: Vec<String>,
}

/// One service another depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ServiceUse {
    pub service: String,
    /// Sorted, deduplicated: the union over every [`ServiceRef`].
    pub operations: Vec<ServiceOperation>,
}

/// One resource a service uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ResourceUse {
    pub resource: ResourceRef,
    /// Sorted, deduplicated: the union over every usage site.
    pub operations: Vec<Operation>,
}

/// A usage site with its source position: the metadata's usage record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct UsageRecord {
    pub service: String,
    pub resource: ResourceRef,
    pub operations: Vec<Operation>,
    pub location: SourceLocation,
}

/// A variable an `.env` file sets (ADR 0012): for the whole app at the app
/// root, for a service at its root. Its `.env.local`'s value over its
/// `.env`'s, `$NAME` resolved within the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct DotEnvVar {
    /// The service whose root holds the files; `None` for the app root's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub name: String,
    pub value: DotEnvValue,
}

/// A value an `.env` file gives a variable: text, with the value of a secret
/// wherever the file writes `${secret:<name>}` ([`encore_lib::dotenv::Value`]).
/// Its `Update` is derived: the value is owned and `'static`, so salsa
/// compares it whole.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
#[serde(transparent)]
pub struct DotEnvValue(pub encore_lib::dotenv::Value);

impl std::ops::Deref for DotEnvValue {
    type Target = encore_lib::dotenv::Value;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A read of an environment variable whose name the code writes out
/// (`os.Getenv("PORT")`, `process.env.PORT`), found in a file's walk. A read
/// with a computed name is not one. Reads grant nothing, so finding them is
/// best effort and never an error (ADR 0011).
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct EnvRead {
    pub name: String,
    /// Read when the code is compiled (Rust's `env!`), not when it runs.
    pub at_build: bool,
    /// The read: the call, member access or macro.
    pub node_id: NodeId,
}

/// Whose code reads an environment variable: the service or the
/// file-declared frontend whose root holds the file, or neither (shared
/// library code, which any service may run).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
#[serde(rename_all = "snake_case")]
pub enum EnvVarOwner {
    Service(String),
    Frontend(String),
    Unowned,
}

/// An [`EnvRead`] with its owner and source position: the metadata's record
/// of where code reads an environment variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct EnvVarRecord {
    pub owner: EnvVarOwner,
    pub name: String,
    pub at_build: bool,
    pub location: SourceLocation,
}

/// A [`ServiceRef`] with its source position: the metadata's record of a
/// service's dependency on another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ServiceRefRecord {
    /// The service that names the other.
    pub service: String,
    /// The component named: a service unless `kind` says otherwise.
    pub target: String,
    #[serde(skip_serializing_if = "ComponentKind::is_service")]
    pub kind: ComponentKind,
    pub operation: ServiceOperation,
    /// The call, or the whole config for a config's dependency.
    pub location: SourceLocation,
}

/// A source position as the metadata carries it: a file and a line/column
/// range, 1-based, columns counted in bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct SourceLocation {
    pub path: String,
    pub line_start: u32,
    pub column_start: u32,
    pub line_end: u32,
    pub column_end: u32,
}
