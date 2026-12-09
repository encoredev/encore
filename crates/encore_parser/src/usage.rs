//! Resource usage (ADR 0004): which service uses which resource, for which
//! operations, and where.
//!
//! ```text
//!   resolved_uses(ws, file)    per language: every reference to a Bind,
//!        │                     resolved to its resource and classified by
//!        │                     shape (span-free, by NodeId)
//!        ▼
//!   file_usages(ws, file)      shape → operations via the language's
//!        │                     UsageTables; the owning service; violations
//!        ├──► validate_file_usages   the violations, positioned
//!        ▼
//!   app_usage(ws)              per service: resource → operations. Span-free,
//!        │                     so it backdates under edits that move code
//!        ▼
//!   usage_records(ws)          the positioned records, for the metadata
//! ```
//!
//! A service named by another ([`ServiceRef`]) is a usage of that service: the
//! naming service depends on it. Its config names the services it calls
//! through generated clients (`clients`); its code names those whose URL
//! it looks up. Both take the same path, beside the resource usages: claimed
//! by the file's service in [`file_usages`], summed per service in
//! [`app_usage`], positioned in [`service_ref_records`].
//!
//! A usage is attributed to the service whose root contains its file — even
//! when another service imports that file (ADR 0004's clarifications).
//! Languages whose frontends do not resolve usages yet contribute nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use salsa::Accumulator;

use crate::db::Db;
use crate::ir::{
    ComponentKind, ConfigScope, ConfigSecretField, DiagDescriptor, Diagnostic, ErrorCode,
    MetricScope, NamedBind, Operation, ResolvedUse, Resource, ResourceKind, ResourceRef,
    ResourceUse, SdkName, ServiceOperation, ServiceRef, ServiceRefRecord, ServiceUsage, ServiceUse,
    SourceLocation, SourceRange, SuiteUsage, UsageRecord, UsageSite, UseShape,
};
use crate::queries::{
    Diag, FileRole, SourceFile, Workspace, app_services, module_items, positions, resolved_items,
    service_file_range, service_roots,
};

/// What a frontend reports for a component lookup (`encore::env::service`,
/// `encore.env.service`, `service` from `@encore.dev/sdk/env`, and
/// their frontend and gateway counterparts) whose argument is not the
/// name of the `kind` it looks up, written out.
pub(crate) fn url_not_literal(kind: ComponentKind) -> String {
    let kind = kind.noun();
    format!(
        "{kind} URL lookup requires a string literal for the {kind} name so Encore can \
         statically determine the target {kind}"
    )
}

/// What a frontend reports for a URL lookup of a `kind` that is not called.
pub(crate) fn url_not_called(kind: ComponentKind) -> String {
    let kind = kind.noun();
    format!(
        "{kind} URL lookup must be called directly with the {kind} name; it cannot be \
         stored or passed as a value"
    )
}

/// What [`file_usages`] reports for a URL lookup of a frontend or gateway
/// the app does not have: the names it has, since a name is spelled one way
/// (ADR 0017) and a near miss is the likeliest cause.
fn unknown_component(kind: ComponentKind, name: &str, known: &[String]) -> String {
    let noun = kind.noun();
    let known = match known {
        [] => format!("the app declares no {noun}s"),
        names => format!(
            "declared {noun}s are {}",
            names
                .iter()
                .map(|n| format!("{n:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    format!("no {noun} named {name:?} exists in the app; {known}")
}

/// What each usage shape means in one language's SDK: the tables the
/// classification reads. Keyed by the SDK's own declarations, so supporting a
/// new SDK form is a new row, not a new algorithm.
pub struct UsageTables {
    /// What to do instead of passing a Bind around as a value, as the SDK
    /// spells it: the end of the diagnostic for doing so.
    pub pass_on: &'static str,
    /// How the SDK spells taking a handle to a Redis database, for the
    /// diagnostic of a command family stored or passed on.
    pub handles: &'static str,
    /// A method of each kind's SDK type, and the operations calling it
    /// performs. For a kind whose usage is recorded, a method missing here is
    /// an error; for the others, any method records nothing.
    pub methods: &'static [(ResourceKind, &'static str, &'static [Operation])],
    /// A property of each kind's SDK type that may be read (a getter), and the
    /// operations reading it performs. Any other field access is an error.
    pub fields: &'static [(ResourceKind, &'static str, &'static [Operation])],
    /// A permission type (`module`, `name`) a reference can ask for, and the
    /// operations it grants.
    pub perms: &'static [(&'static str, &'static str, &'static [Operation])],
    /// An SDK function or constructor a Bind of `kind` may be passed to, and
    /// the operations that performs: `pubsub.NewSubscription(topic, …)` and
    /// `encoretest.SetSecret(secret, …)` none.
    pub sdk_args: &'static [(
        &'static str,
        &'static str,
        ResourceKind,
        &'static [Operation],
    )],
    /// A command family of a kind's SDK type (`DB.stream()`), with each of its
    /// commands and what calling one is granted. The family is a namespace,
    /// not a usage: only `bind.family().command(…)`, in one expression, says
    /// what it is used for.
    pub families: &'static [(ResourceKind, &'static str, &'static [FamilyCommand])],
    /// A method of a kind's SDK type that sends a Redis command the app names
    /// itself (`DB.command("OBJECT")`), granted what that command needs: see
    /// [`redis_command_ops`]. The name must be a string literal.
    pub commands: &'static [(ResourceKind, &'static str)],
}

/// A command of a family, and what calling it is granted.
pub type FamilyCommand = (&'static str, Grant);

/// What calling a family's command is granted.
#[derive(Debug, Clone, Copy)]
pub enum Grant {
    /// What the Redis command it sends is: see [`redis_ops`]. A subcommand is
    /// named with its container, as Redis's ACL rules do: `XGROUP|CREATE`.
    Redis(&'static str),
    /// These operations, for what Redis's categories can't say.
    Ops(&'static [Operation]),
}

impl Grant {
    pub fn operations(self) -> Vec<Operation> {
        match self {
            Grant::Redis(name) => match encore_redis_commands::lookup(name) {
                Some(command) => redis_ops(command),
                None => REDIS_UNKNOWN.to_vec(),
            },
            Grant::Ops(ops) => ops.to_vec(),
        }
    }
}

/// What a Redis command Encore doesn't know is granted, as a script is:
/// everything.
const REDIS_UNKNOWN: &[Operation] = &[Operation::RedisRead, Operation::RedisWrite];

/// The operations running a Redis command needs: a read or a write, as Redis
/// flags it, of each data type it is in the ACL category of. One of no data
/// type's category, a server command, is a read or a write of the whole
/// database. A container (`OBJECT`) needs what its subcommands, but for those
/// refused and HELP, do.
pub fn redis_ops(command: &encore_redis_commands::Command) -> Vec<Operation> {
    use encore_redis_commands::Acl;

    if !command.subcommands.is_empty() {
        let mut ops: Vec<Operation> = command
            .subcommands
            .iter()
            // HELP, which reads no data, would add a read to every container.
            .filter(|sub| sub.refusal.is_none() && sub.name != "HELP")
            .flat_map(redis_ops)
            .collect();
        ops.sort_unstable();
        ops.dedup();
        return ops;
    }
    let write = command.is_write();
    let pick = |read, written| if write { written } else { read };
    let families = [
        (
            Acl::KEYSPACE,
            Operation::RedisGenericRead,
            Operation::RedisGenericWrite,
        ),
        (
            Acl::STRING,
            Operation::RedisStringRead,
            Operation::RedisStringWrite,
        ),
        (
            Acl::BITMAP,
            Operation::RedisBitmapRead,
            Operation::RedisBitmapWrite,
        ),
        (
            Acl::HASH,
            Operation::RedisHashRead,
            Operation::RedisHashWrite,
        ),
        (
            Acl::LIST,
            Operation::RedisListRead,
            Operation::RedisListWrite,
        ),
        (Acl::SET, Operation::RedisSetRead, Operation::RedisSetWrite),
        (
            Acl::SORTEDSET,
            Operation::RedisSortedSetRead,
            Operation::RedisSortedSetWrite,
        ),
        (Acl::GEO, Operation::RedisGeoRead, Operation::RedisGeoWrite),
        (
            Acl::STREAM,
            Operation::RedisStreamRead,
            Operation::RedisStreamWrite,
        ),
        (
            Acl::HYPERLOGLOG,
            Operation::RedisHyperLogLogRead,
            Operation::RedisHyperLogLogWrite,
        ),
    ];
    let mut ops: Vec<Operation> = families
        .into_iter()
        .filter(|(category, _, _)| command.acl.contains(*category))
        .map(|(_, read, written)| pick(read, written))
        .collect();
    if ops.is_empty() {
        ops.push(Operation::RedisRead);
        if write {
            ops.push(Operation::RedisWrite);
        }
    }
    ops.sort_unstable();
    ops
}

/// The operations sending the Redis command `name` (in any case) needs, or
/// why an app may not send it: what a raw command names. One Encore doesn't
/// know, such as a module's, is granted everything.
pub fn redis_command_ops(name: &str) -> Result<Vec<Operation>, String> {
    if let Some(ops) = json_ops(name) {
        return Ok(ops.to_vec());
    }
    let Some(command) = encore_redis_commands::lookup(name) else {
        return Ok(REDIS_UNKNOWN.to_vec());
    };
    match command.refusal {
        // SORT is refused only with BY or GET, COPY only with DB, which the
        // name doesn't say.
        Some(refusal) if !refusal.depends_on_arguments() => Err(format!(
            "`{}` cannot be sent as a standalone command: {}",
            command.full_name(),
            refusal.reason()
        )),
        _ => Ok(redis_ops(command)),
    }
}

/// What a RedisJSON command (`JSON.GET`, in any case) needs: a JSON read for
/// the commands that only read, a JSON write for the others. `None` for a
/// command that isn't RedisJSON's, which the command table doesn't know.
pub fn json_ops(name: &str) -> Option<&'static [Operation]> {
    const READS: &[&str] = &[
        "ARRINDEX", "ARRLEN", "DEBUG", "GET", "MGET", "OBJKEYS", "OBJLEN", "RESP", "STRLEN", "TYPE",
    ];
    let (module, command) = name.split_once('.')?;
    if !module.eq_ignore_ascii_case("JSON") {
        return None;
    }
    Some(
        match READS.iter().any(|r| r.eq_ignore_ascii_case(command)) {
            true => &[Operation::RedisJsonRead],
            false => &[Operation::RedisJsonWrite],
        },
    )
}

impl UsageTables {
    /// The operations a permission type grants, if it is one.
    pub fn perm_ops(&self, perm: &SdkName) -> Option<&'static [Operation]> {
        self.perms
            .iter()
            .find(|(module, name, _)| *module == perm.module && *name == perm.name)
            .map(|(_, _, ops)| *ops)
    }

    /// What calling `method` on a Bind of `kind` is: a command the app names
    /// itself if `method` sends one, and a method call otherwise.
    pub fn command_shape(
        &self,
        kind: ResourceKind,
        method: &str,
        name: &Option<String>,
    ) -> UseShape {
        if self.commands.contains(&(kind, method)) {
            UseShape::Command {
                method: method.to_string(),
                name: name.clone(),
            }
        } else {
            UseShape::MethodCall(method.to_string())
        }
    }

    fn method_ops(&self, kind: ResourceKind, method: &str) -> Option<&'static [Operation]> {
        self.methods
            .iter()
            .find(|(k, m, _)| *k == kind && *m == method)
            .map(|(_, _, ops)| *ops)
    }

    /// The commands of `family`, if it is a command family of `kind`.
    pub fn family(&self, kind: ResourceKind, family: &str) -> Option<&'static [FamilyCommand]> {
        self.families
            .iter()
            .find(|(k, f, _)| *k == kind && *f == family)
            .map(|(_, _, commands)| *commands)
    }

    fn field_ops(&self, kind: ResourceKind, field: &str) -> Option<&'static [Operation]> {
        self.fields
            .iter()
            .find(|(k, f, _)| *k == kind && *f == field)
            .map(|(_, _, ops)| *ops)
    }

    fn sdk_arg_ops(&self, func: &SdkName, kind: ResourceKind) -> Option<&'static [Operation]> {
        self.sdk_args
            .iter()
            .find(|(module, name, k, _)| *module == func.module && *name == func.name && *k == kind)
            .map(|(_, _, _, ops)| *ops)
    }
}

/// Whether using a kind produces records in the metadata. Usages of the other
/// kinds follow the same rules but record nothing (ADR 0004).
fn records_usage(kind: ResourceKind) -> bool {
    matches!(
        kind,
        ResourceKind::SqlDatabase
            | ResourceKind::ClickHouseDatabase
            | ResourceKind::RedisDatabase
            | ResourceKind::Bucket
            | ResourceKind::PubSubTopic
            | ResourceKind::Secret
            | ResourceKind::Config
    )
}

/// How diagnostics name a kind.
fn noun(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::PubSubTopic => "topic",
        ResourceKind::PubSubSubscription => "subscription",
        ResourceKind::SqlDatabase => "database",
        ResourceKind::Bucket => "bucket",
        ResourceKind::CronJob => "cron job",
        ResourceKind::Secret => "secret",
        ResourceKind::Metric => "metric",
        ResourceKind::RedisDatabase => "Redis database",
        ResourceKind::Config => "config",
        ResourceKind::ContextField => "context field",
        ResourceKind::ClickHouseDatabase => "ClickHouse database",
    }
}

/// The operations one use performs — sorted, deduplicated, possibly none — or
/// the diagnostic explaining why it is not a usage the ADR allows.
pub fn classify(
    tables: &UsageTables,
    resolved: &ResolvedUse,
) -> Result<Vec<Operation>, (ErrorCode, String)> {
    let kind = resolved.resource.kind;
    let noun = noun(kind);
    // What a family's command is granted, which `ops` borrows.
    let granted: Vec<Operation>;
    let ops: &[Operation] = match &resolved.shape {
        UseShape::MethodCall(method) => match tables.method_ops(kind, method) {
            Some(ops) => ops,
            None if !records_usage(kind) => &[],
            None => {
                return Err((
                    ErrorCode::InvalidResourceUsage,
                    format!(
                        "`{method}` is not a {noun} operation Encore can grant permissions for"
                    ),
                ));
            }
        },
        UseShape::FamilyCall { family, command } => {
            let commands = tables.family(kind, family).unwrap_or_default();
            let Some(command) = command else {
                return Err((
                    ErrorCode::InvalidResourceUsage,
                    format!(
                        "a command must be called directly on `{family}` because Encore grants {noun} permissions per command; to pass it to other code, take a handle first with {}",
                        tables.handles
                    ),
                ));
            };
            match commands.iter().find(|(name, _)| name == command) {
                Some((_, grant)) => {
                    granted = grant.operations();
                    &granted
                }
                None => {
                    return Err((
                        ErrorCode::InvalidResourceUsage,
                        format!(
                            "`{command}` in the `{family}` family is not a {noun} command Encore can grant permissions for"
                        ),
                    ));
                }
            }
        }
        UseShape::Command { method, name } => {
            let Some(name) = name else {
                return Err((
                    ErrorCode::InvalidResourceUsage,
                    format!(
                        "the command passed to `{method}` must be a string literal so Encore can \
                         determine the required {noun} permissions"
                    ),
                ));
            };
            granted =
                redis_command_ops(name).map_err(|why| (ErrorCode::InvalidResourceUsage, why))?;
            &granted
        }
        UseShape::FieldAccess(name) => match tables.field_ops(kind, name) {
            Some(ops) => ops,
            None => {
                return Err((
                    ErrorCode::InvalidResourceUsage,
                    format!(
                        "`{name}` must be called directly; Encore grants {noun} permissions per \
                         method call, so method values and fields cannot be passed around"
                    ),
                ));
            }
        },
        UseShape::FieldWrite(name) => {
            return Err((
                ErrorCode::InvalidResourceUsage,
                format!(
                    "a {noun}'s `{name}` cannot be changed; resource configuration is read \
                     statically from its declaration"
                ),
            ));
        }
        // A reference to a kind without usage records grants nothing, and
        // names no permissions. A metric's is still a use of it: what it is
        // handed to records to it.
        UseShape::Ref(_) if !records_usage(kind) => {
            tables.method_ops(kind, "reference").unwrap_or_default()
        }
        UseShape::Call => match tables.method_ops(kind, "()") {
            Some(ops) => ops,
            None => {
                return Err((
                    ErrorCode::InvalidResourceUsage,
                    format!("a {noun} cannot be called"),
                ));
            }
        },
        UseShape::Ref(crate::ir::PermSet::Invalid(reason)) => {
            return Err((ErrorCode::InvalidResourceRef, reason.clone()));
        }
        UseShape::Ref(crate::ir::PermSet::Perms(perms)) => {
            let mut ops = BTreeSet::new();
            for perm in perms {
                let Some(granted) = tables.perm_ops(perm) else {
                    return Err((
                        ErrorCode::InvalidResourceRef,
                        format!(
                            "`{}` is not a valid resource reference permission",
                            perm.name
                        ),
                    ));
                };
                if granted.iter().any(|op| op.kind() != kind) {
                    return Err((
                        ErrorCode::InvalidResourceRef,
                        format!("`{}` is not a valid permission for a {noun}", perm.name),
                    ));
                }
                ops.extend(granted.iter().copied());
            }
            if ops.is_empty() {
                return Err((
                    ErrorCode::InvalidResourceRef,
                    "reference does not specify any permissions".to_string(),
                ));
            }
            return Ok(ops.into_iter().collect());
        }
        UseShape::SdkArg(func) => match tables.sdk_arg_ops(func, kind) {
            Some(ops) => ops,
            None => {
                return Err((
                    ErrorCode::InvalidResourceUsage,
                    format!("a {noun} cannot be passed to `{}`", func.name),
                ));
            }
        },
        UseShape::Other => {
            return Err((
                ErrorCode::InvalidResourceUsage,
                format!(
                    "a {noun} can only be used by calling its methods directly, not assigned or \
                     passed as a value; to pass it to other code, {}",
                    tables.pass_on
                ),
            ));
        }
    };
    let mut ops = ops.to_vec();
    ops.sort_unstable();
    ops.dedup();
    Ok(ops)
}

/// Every reference in `file` to a Bind, resolved and classified by shape, with
/// the tables that give its shapes meaning. Empty for a language whose frontend
/// does not resolve usages yet.
fn resolved_uses(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> (&[ResolvedUse], Option<&'static UsageTables>) {
    match file.role(db) {
        FileRole::Go => (
            crate::go::usage::go_resolved_uses(db, ws, file),
            Some(&crate::go::usage::GO_TABLES),
        ),
        FileRole::TypeScript => (
            crate::ts::uses::ts_resolved_uses(db, ws, file),
            Some(&crate::ts::uses::TS_TABLES),
        ),
        FileRole::Python => (
            crate::py::uses::py_resolved_uses(db, ws, file),
            Some(&crate::py::uses::PY_TABLES),
        ),
        FileRole::Rust => (
            crate::rs::uses::rs_resolved_uses(db, ws, file),
            Some(&crate::rs::uses::RS_TABLES),
        ),
        _ => (&[], None),
    }
}

/// The span-free result of a file's walk.
pub(crate) fn walk_result(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> &crate::queries::StructuralResult {
    match file.role(db) {
        FileRole::Go => crate::go::queries::go_resolved_items(db, ws, file),
        _ => resolved_items(db, file),
    }
}

/// The `named` Binds a file declares.
pub fn named_binds(db: &dyn Db, ws: Workspace, file: SourceFile) -> &[NamedBind] {
    &walk_result(db, ws, file).named_binds
}

/// One file's usages: its owning service, the sites that perform operations,
/// the other services it names, and the references the ADR does not allow.
/// A service's config is one of its files: it names its `clients`.
#[derive(Debug, Clone, Default, PartialEq, salsa::Update)]
pub struct FileUsages {
    pub service: Option<String>,
    /// The system test suite the file is test code of, for a file of no
    /// service's. A suite's code may use any resource and name any service:
    /// what it uses grants nothing, so there is no one to grant it to.
    pub suite: Option<String>,
    pub sites: Vec<UsageSite>,
    /// The services other than its own that the file names, and the
    /// frontends and gateways whose URL it looks up: each one its service
    /// depends on. A name that is not one of the app's is left out, and
    /// reported.
    pub service_refs: Vec<ServiceRef>,
    pub diagnostics: Vec<DiagDescriptor>,
}

/// Classifies a file's resolved uses into [`UsageSite`]s and diagnostics.
/// Span-free: it re-runs when the uses change, and backdates when a changed
/// file's usages come out the same.
#[salsa::tracked(returns(ref))]
pub fn file_usages(db: &dyn Db, ws: Workspace, file: SourceFile) -> FileUsages {
    let config = file.role(db) == FileRole::EncoreService;
    let (uses, tables) = resolved_uses(db, ws, file);
    if tables.is_none() && !config {
        return FileUsages::default();
    }
    let services = app_services(db, ws);
    let roots = service_roots(db, ws);
    let service = roots.owner(file.path(db)).map(str::to_string);
    let suite = match service {
        Some(_) => None,
        None => crate::queries::owning_suite(crate::queries::app_suites(db, ws), file.path(db))
            .map(|suite| suite.name.clone()),
    };

    let mut out = FileUsages {
        service,
        suite,
        ..Default::default()
    };
    let service_refs = if config {
        named_clients(file.text(db))
    } else {
        walk_result(db, ws, file).service_refs.clone()
    };
    for service_ref in service_refs {
        let name = &service_ref.service;
        let Some(own) = out.service.as_ref().or(out.suite.as_ref()) else {
            let noun = service_ref.kind.noun();
            out.diagnostics.push(DiagDescriptor {
                code: ErrorCode::InvalidServiceRef,
                message: format!(
                    "{noun} \"{name}\" cannot be referenced outside any service; move this \
                     reference inside a service so Encore can record the dependency"
                ),
                node_id: service_ref.node_id,
            });
            continue;
        };
        // A frontend or gateway is named by its URL lookup alone. Its name
        // is taken as written: there is no other spelling of it (ADR 0017).
        let known = match service_ref.kind {
            ComponentKind::Service => None,
            ComponentKind::Frontend => Some(crate::queries::app_frontend_names(db, ws)),
            ComponentKind::Gateway => Some(crate::queries::app_gateway_names(db, ws)),
        };
        if let Some(known) = known {
            if known.iter().any(|n| n == name) {
                out.service_refs.push(service_ref);
            } else {
                out.diagnostics.push(DiagDescriptor {
                    code: ErrorCode::UnknownDependency,
                    message: unknown_component(service_ref.kind, name, known),
                    node_id: service_ref.name_node_id,
                });
            }
            continue;
        }
        if !services.iter().any(|s| s.name == *name) {
            let message = match service_ref.operation {
                ServiceOperation::Client => format!(
                    "\"clients\" names {name:?}, but no service with that name exists in \
                     the app"
                ),
                ServiceOperation::BaseUrl => {
                    format!("no service named \"{name}\" exists in the app")
                }
            };
            out.diagnostics.push(DiagDescriptor {
                code: ErrorCode::UnknownDependency,
                message,
                node_id: service_ref.name_node_id,
            });
            continue;
        }
        // A service reaching itself depends on nothing. (A config listing
        // itself is a config error.) A suite is no service, so every service
        // it names is another.
        if out.suite.is_some() || name != own {
            out.service_refs.push(service_ref);
        }
    }
    let Some(tables) = tables else {
        return out;
    };
    for resolved in uses {
        // A Request Context field grants nothing, so Encore has nothing to
        // resolve from how it is used: it may be passed around and used from
        // anywhere, as a gateway Middleware passes it to its request. Only
        // its declaration is tracked (ADR 0009).
        if resolved.resource.kind == ResourceKind::ContextField {
            continue;
        }
        match classify(tables, resolved) {
            Ok(ops) if ops.is_empty() => {}
            Ok(ops) => {
                // A global metric may be recorded to from anywhere, so where a
                // metric is used is checked against its scope instead: see
                // [`validate_metric_usages`].
                let anywhere = resolved.resource.kind == ResourceKind::Metric;
                if out.service.is_none() && out.suite.is_none() && !anywhere {
                    out.diagnostics.push(DiagDescriptor {
                        code: ErrorCode::ResourceUsedOutsideService,
                        message: format!(
                            "{} \"{}\" is used outside any service; move this usage inside a \
                             service so Encore knows which service to grant permissions to",
                            noun(resolved.resource.kind),
                            resolved.resource.name
                        ),
                        node_id: Some(resolved.node_id),
                    });
                    continue;
                }
                out.sites.push(UsageSite {
                    resource: resolved.resource.clone(),
                    bound_in: resolved.bound_in.clone(),
                    operations: ops,
                    node_id: resolved.node_id,
                });
            }
            Err((code, message)) => out.diagnostics.push(DiagDescriptor {
                code,
                message,
                node_id: Some(resolved.node_id),
            }),
        }
    }
    out
}

/// The services a config lists in `clients`, as [`ServiceRef`]s: its
/// service uses a generated client for each.
fn named_clients(text: &str) -> Vec<ServiceRef> {
    crate::service::clients(text)
        .into_iter()
        .map(|service| ServiceRef {
            service,
            kind: ComponentKind::Service,
            operation: ServiceOperation::Client,
            node_id: None,
            name_node_id: None,
        })
        .collect()
}

/// Reports a file's usage violations at their current positions. Per file, so
/// a position shift in one file re-positions only its own diagnostics.
#[salsa::tracked]
pub fn validate_file_usages(db: &dyn Db, ws: Workspace, file: SourceFile) {
    let usages = file_usages(db, ws, file);
    if usages.diagnostics.is_empty() {
        return;
    }
    let positions = positions(db, file);
    // A config has no finer span than the whole file.
    let config = (file.role(db) == FileRole::EncoreService).then(|| service_file_range(db, file));
    for d in &usages.diagnostics {
        let range = d
            .node_id
            .and_then(|id| positions.get(id.0 as usize))
            .map(|e| e.range)
            .or(config);
        Diag(Diagnostic::error(d.code, d.message.clone(), range)).accumulate(db);
    }
}

/// Reports `named` Binds to resources the app does not declare.
#[salsa::tracked]
pub fn validate_named_binds(db: &dyn Db, ws: Workspace) {
    let declared = declared_resources(db, ws);
    for &file in ws.files(db) {
        let binds = named_binds(db, ws, file);
        if binds.is_empty() {
            continue;
        }
        let positions = positions(db, file);
        for bind in binds {
            if declared.contains(&bind.resource) {
                continue;
            }
            let range = positions.get(bind.name_node_id.0 as usize).map(|e| e.range);
            Diag(Diagnostic::error(
                ErrorCode::UnknownNamedResource,
                format!(
                    "no {} named \"{}\" is declared in this app",
                    noun(bind.resource.kind),
                    bind.resource.name
                ),
                range,
            ))
            .accumulate(db);
        }
    }
}

/// Every resource the app declares, by kind and name.
#[salsa::tracked(returns(ref))]
fn declared_resources(db: &dyn Db, ws: Workspace) -> HashSet<ResourceRef> {
    let mut out = HashSet::new();
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            out.insert(ResourceRef {
                kind: item.kind(db),
                name: item.name(db).clone(),
            });
        }
    }
    out
}

/// Who may record to each metric the app declares: by name, every
/// declaration's scope and, for a service-scoped one, its owner.
#[salsa::tracked(returns(ref))]
fn metric_scopes(
    db: &dyn Db,
    ws: Workspace,
) -> BTreeMap<String, Vec<(MetricScope, Option<String>)>> {
    let roots = service_roots(db, ws);
    let mut out: BTreeMap<String, Vec<_>> = BTreeMap::new();
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            let Resource::Metric(metric) = item.data(db) else {
                continue;
            };
            let owner = match metric.scope {
                MetricScope::Service => roots.owner(file.path(db)).map(str::to_string),
                MetricScope::Shared | MetricScope::Global => None,
            };
            out.entry(item.name(db).clone())
                .or_default()
                .push((metric.scope, owner));
        }
    }
    out
}

/// Reports recordings to a metric from where its scope does not reach: a
/// service's own metric from another service, or a shared one from outside
/// every service, where there is no service to record as using it.
#[salsa::tracked]
pub fn validate_metric_usages(db: &dyn Db, ws: Workspace, file: SourceFile) {
    let usages = file_usages(db, ws, file);
    // A suite's tests run as the whole app: every metric is theirs to use.
    if usages.suite.is_some()
        || !usages
            .sites
            .iter()
            .any(|site| site.resource.kind == ResourceKind::Metric)
    {
        return;
    }
    let scopes = metric_scopes(db, ws);
    let positions = positions(db, file);
    for site in &usages.sites {
        if site.resource.kind != ResourceKind::Metric {
            continue;
        }
        let name = &site.resource.name;
        let Some(declared) = scopes.get(name) else {
            continue;
        };
        let has = |scope| declared.iter().any(|(s, _)| *s == scope);
        let own = usages.service.is_some()
            && declared
                .iter()
                .any(|(scope, owner)| *scope == MetricScope::Service && *owner == usages.service);
        let message = if has(MetricScope::Global) || own {
            continue;
        } else if has(MetricScope::Shared) {
            if usages.service.is_some() {
                continue;
            }
            format!(
                "metric \"{name}\" cannot be recorded outside any service; shared metrics track \
                 which services use them — declare it with global scope to record to it from \
                 outside a service"
            )
        } else {
            // Declared outside any service, it has no owner: that is reported
            // where it is declared.
            let Some(owner) = declared.iter().find_map(|(_, owner)| owner.as_deref()) else {
                continue;
            };
            format!(
                "metric \"{name}\" belongs to service \"{owner}\"; only that service can \
                 record to it — declare it with shared scope to allow other services to use it"
            )
        };
        let range = positions.get(site.node_id.0 as usize).map(|e| e.range);
        Diag(Diagnostic::error(
            ErrorCode::InvalidResourceUsage,
            message,
            range,
        ))
        .accumulate(db);
    }
}

/// A config's declaration: its scope, its owner if it is a service's own, and
/// the file declaring it.
type ConfigDecl = (ConfigScope, Option<String>, String);

/// Who may read each config the app declares: by name, every declaration's
/// scope and, for a service-scoped one, its owner.
#[salsa::tracked(returns(ref))]
fn config_scopes(db: &dyn Db, ws: Workspace) -> BTreeMap<String, Vec<ConfigDecl>> {
    let roots = service_roots(db, ws);
    let mut out: BTreeMap<String, Vec<_>> = BTreeMap::new();
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            let Resource::Config(config) = item.data(db) else {
                continue;
            };
            let owner = match config.scope {
                ConfigScope::Service => roots.owner(file.path(db)).map(str::to_string),
                ConfigScope::Shared | ConfigScope::Global => None,
            };
            out.entry(item.name(db).clone()).or_default().push((
                config.scope,
                owner,
                file.path(db).clone(),
            ));
        }
    }
    out
}

/// Which of a config's declarations (`declared`) a read through a Bind in
/// `bound_in` is of: the one that file declares, which a reference to the
/// declaration resolves to. Configs of different scopes may share a name, so
/// the name alone does not say. A `named` Bind states the name alone, so its
/// read may be of any.
fn declarations_read<'a>(declared: &'a [ConfigDecl], bound_in: &str) -> &'a [ConfigDecl] {
    match declared.iter().position(|(_, _, path)| path == bound_in) {
        Some(i) => &declared[i..=i],
        None => declared,
    }
}

/// Reports reads of a config from where its scope does not reach: a
/// service's own config from another service, which has no value for it, or
/// a shared one from outside every service, where there is no service to
/// record as using it. And a system test suite's read of a config that
/// several services each have their own of.
#[salsa::tracked]
pub fn validate_config_usages(db: &dyn Db, ws: Workspace, file: SourceFile) {
    let usages = file_usages(db, ws, file);
    if !usages
        .sites
        .iter()
        .any(|site| site.resource.kind == ResourceKind::Config)
    {
        return;
    }
    let scopes = config_scopes(db, ws);
    let positions = positions(db, file);
    // A suite's tests run as the whole app, which has a value for every
    // config. Its process reads a config by name, as every process does,
    // and is no service: for a name two services each have their own
    // config of, nothing says whose value it would get.
    if let Some(suite) = &usages.suite {
        for site in &usages.sites {
            if site.resource.kind != ResourceKind::Config || site.operations.is_empty() {
                continue;
            }
            let name = &site.resource.name;
            let mut owners: Vec<&str> = scopes
                .get(name)
                .into_iter()
                .flatten()
                .filter(|(scope, _, _)| *scope == ConfigScope::Service)
                .filter_map(|(_, owner, _)| owner.as_deref())
                .collect();
            owners.sort_unstable();
            owners.dedup();
            let [first, second, ..] = owners[..] else {
                continue;
            };
            let range = positions.get(site.node_id.0 as usize).map(|e| e.range);
            Diag(Diagnostic::error(
                ErrorCode::InvalidResourceUsage,
                format!(
                    "config \"{name}\" is read in system test suite \"{suite}\", which is \
                     ambiguous because services \"{first}\" and \"{second}\" each declare their \
                     own config with that name; rename one of them or declare a single shared \
                     config instead"
                ),
                range,
            ))
            .accumulate(db);
        }
        return;
    }
    for site in &usages.sites {
        if site.resource.kind != ResourceKind::Config || site.operations.is_empty() {
            continue;
        }
        let name = &site.resource.name;
        let Some(declared) = scopes.get(name) else {
            continue;
        };
        let declared = declarations_read(declared, &site.bound_in);
        let has = |scope| declared.iter().any(|(s, _, _)| *s == scope);
        let own = usages.service.is_some()
            && declared.iter().any(|(scope, owner, _)| {
                *scope == ConfigScope::Service && *owner == usages.service
            });
        let message = if has(ConfigScope::Global) || own {
            continue;
        } else if has(ConfigScope::Shared) {
            if usages.service.is_some() {
                continue;
            }
            format!(
                "config \"{name}\" cannot be read outside any service; shared configs track \
                 which services read them — declare it with global scope to read it from outside \
                 a service"
            )
        } else {
            let Some(owner) = declared.iter().find_map(|(_, owner, _)| owner.as_deref()) else {
                continue;
            };
            format!(
                "config \"{name}\" belongs to service \"{owner}\"; only that service can \
                 read it — declare it with shared scope to allow other services to read it"
            )
        };
        let range = positions.get(site.node_id.0 as usize).map(|e| e.range);
        Diag(Diagnostic::error(
            ErrorCode::InvalidResourceUsage,
            message,
            range,
        ))
        .accumulate(db);
    }
}

/// The secret fields of each config that reading grants: keyed as a service
/// resolves a config it reads by name, `(Some(owner), name)` for a service's
/// own, `(None, name)` for a shared one. A field reads a secret of its
/// config's own scope, so a global config's read global secrets, which every
/// service is given: reading one grants nothing, and it is left out.
#[salsa::tracked(returns(ref))]
pub fn config_secret_fields(
    db: &dyn Db,
    ws: Workspace,
) -> BTreeMap<(Option<String>, String), Vec<ConfigSecretField>> {
    let roots = service_roots(db, ws);
    let mut out = BTreeMap::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::Config(config) = item.data(db) else {
                continue;
            };
            if config.scope == ConfigScope::Global {
                continue;
            }
            let fields = crate::config::config_schema(db, ws, file, item).secret_fields;
            if fields.is_empty() {
                continue;
            }
            let owner = match config.scope {
                ConfigScope::Service => roots.owner(file.path(db)).map(str::to_string),
                _ => None,
            };
            out.insert((owner, item.name(db).clone()), fields);
        }
    }
    out
}

/// The secrets reading config `name` from `service`, through a Bind in
/// `bound_in`, reads: the secret fields of the config the read is of (see
/// [`declarations_read`]), or — when that is not one — of the service's own
/// config of that name, or else of the shared one. A global config's are left
/// out: reading a global secret is nothing to grant.
fn secrets_read_with_config(
    db: &dyn Db,
    ws: Workspace,
    service: &str,
    name: &str,
    bound_in: &str,
) -> Vec<ResourceRef> {
    let fields = config_secret_fields(db, ws);
    let read = config_scopes(db, ws)
        .get(name)
        .map(|declared| declarations_read(declared, bound_in));
    let found = match read {
        Some([(_, owner, _)]) => fields.get(&(owner.clone(), name.to_string())),
        _ => fields
            .get(&(Some(service.to_string()), name.to_string()))
            .or_else(|| fields.get(&(None, name.to_string()))),
    };
    found
        .into_iter()
        .flatten()
        .map(|f| ResourceRef {
            kind: ResourceKind::Secret,
            name: f.name.clone(),
        })
        .collect()
}

/// The secrets a system test suite's read of config `name`, through a Bind in
/// `bound_in`, reads: the secret fields of each declaration the read may be
/// of (see [`declarations_read`]). A suite's process is no service and reads
/// a config by name, so that is every declaration of the name that is not
/// global, whose secrets every process is given.
fn secrets_read_with_config_by_suite(
    db: &dyn Db,
    ws: Workspace,
    name: &str,
    bound_in: &str,
) -> Vec<ResourceRef> {
    let fields = config_secret_fields(db, ws);
    let Some(declared) = config_scopes(db, ws).get(name) else {
        return Vec::new();
    };
    declarations_read(declared, bound_in)
        .iter()
        .filter(|(scope, _, _)| *scope != ConfigScope::Global)
        .filter_map(|(_, owner, _)| fields.get(&(owner.clone(), name.to_string())))
        .flatten()
        .map(|f| ResourceRef {
            kind: ResourceKind::Secret,
            name: f.name.clone(),
        })
        .collect()
}

/// The services that each declare a secret of their own under a name, by the
/// name: two services may, and hold different values in them.
#[salsa::tracked(returns(ref))]
fn own_secret_owners(db: &dyn Db, ws: Workspace) -> BTreeMap<String, Vec<String>> {
    let roots = service_roots(db, ws);
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            let Resource::Secret(secret) = item.data(db) else {
                continue;
            };
            if secret.scope != crate::ir::SecretScope::Service {
                continue;
            }
            let Some(owner) = roots.owner(file.path(db)) else {
                continue;
            };
            let owners = out.entry(item.name(db).clone()).or_default();
            if !owners.iter().any(|known| known == owner) {
                owners.push(owner.to_string());
            }
        }
    }
    for owners in out.values_mut() {
        owners.sort_unstable();
    }
    out
}

/// Reports a system test suite's use of a secret that several services each
/// have their own of. As with a config ([`validate_config_usages`]), the
/// suite's process reads a secret by name and is no service, so nothing
/// says whose value it would get. A secret a field of a config the suite
/// reads names is read the same way, and reported the same.
#[salsa::tracked]
pub fn validate_suite_secret_reads(db: &dyn Db, ws: Workspace, file: SourceFile) {
    let usages = file_usages(db, ws, file);
    let Some(suite) = &usages.suite else {
        return;
    };
    if !usages.sites.iter().any(|site| {
        matches!(
            site.resource.kind,
            ResourceKind::Secret | ResourceKind::Config
        )
    }) {
        return;
    }
    let owners = own_secret_owners(db, ws);
    let positions = positions(db, file);
    for site in &usages.sites {
        // The secrets the site uses: the one it names, or the ones the
        // fields of the config it reads name.
        let (secrets, config) = match site.resource.kind {
            ResourceKind::Secret => (vec![site.resource.name.clone()], None),
            ResourceKind::Config if site.operations.contains(&Operation::ReadConfig) => (
                secrets_read_with_config_by_suite(db, ws, &site.resource.name, &site.bound_in)
                    .into_iter()
                    .map(|secret| secret.name)
                    .collect(),
                Some(&site.resource.name),
            ),
            _ => continue,
        };
        for name in &secrets {
            let Some([first, second, ..]) = owners.get(name).map(Vec::as_slice) else {
                continue;
            };
            let used = match config {
                Some(config) => format!(
                    "config \"{config}\" is read in system test suite \"{suite}\", and its \
                     fields read secret \"{name}\""
                ),
                None => format!("secret \"{name}\" is used in system test suite \"{suite}\""),
            };
            let range = positions.get(site.node_id.0 as usize).map(|e| e.range);
            Diag(Diagnostic::error(
                ErrorCode::InvalidResourceUsage,
                format!(
                    "{used}, which is ambiguous because services \"{first}\" and \"{second}\" \
                     each declare their own secret with that name; rename one of them or declare a \
                     single shared secret instead"
                ),
                range,
            ))
            .accumulate(db);
        }
    }
}

/// Whether each bucket the app declares is public, by name.
#[salsa::tracked(returns(ref))]
fn bucket_publicity(db: &dyn Db, ws: Workspace) -> BTreeMap<String, bool> {
    let mut out = BTreeMap::new();
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            if let Resource::Bucket(bucket) = item.data(db) {
                out.insert(item.name(db).clone(), bucket.public);
            }
        }
    }
    out
}

/// Reports a public URL asked of a bucket that is not public — by a call, or
/// a reference asking for the permission — which has none to give.
#[salsa::tracked]
pub fn validate_bucket_usages(db: &dyn Db, ws: Workspace, file: SourceFile) {
    let usages = file_usages(db, ws, file);
    let asks = |site: &&UsageSite| {
        site.resource.kind == ResourceKind::Bucket
            && site.operations.contains(&Operation::GetPublicUrl)
    };
    if !usages.sites.iter().any(|site| asks(&site)) {
        return;
    }
    let publicity = bucket_publicity(db, ws);
    let positions = positions(db, file);
    for site in usages.sites.iter().filter(asks) {
        let name = &site.resource.name;
        // A bucket the app does not declare is reported elsewhere.
        if publicity.get(name) != Some(&false) {
            continue;
        }
        let range = positions.get(site.node_id.0 as usize).map(|e| e.range);
        Diag(Diagnostic::error(
            ErrorCode::InvalidResourceUsage,
            format!(
                "bucket \"{name}\" is not public, so its objects do not have public URLs; \
                 configure the bucket as public to generate public URLs"
            ),
            range,
        ))
        .accumulate(db);
    }
}

/// Drives the usage validation. Called from [`crate::validate::check`], the
/// single accumulation root.
pub fn validate_usages(db: &dyn Db, ws: Workspace) {
    for &file in ws.files(db) {
        validate_file_usages(db, ws, file);
        validate_metric_usages(db, ws, file);
        validate_config_usages(db, ws, file);
        validate_suite_secret_reads(db, ws, file);
        validate_bucket_usages(db, ws, file);
    }
    validate_named_binds(db, ws);
}

/// The topic each resource summary of a file's walk subscribes to, in the
/// walk's order: `None` for anything but a subscription, and for one whose
/// topic does not resolve. The topic is the Bind the constructor is passed —
/// declared, `named`, imported or re-exported — which the usage resolution
/// records as a use anchored at the subscription's own constructor. The
/// metadata names a subscription's topic from this too, so the two agree.
pub(crate) fn subscription_topics(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Vec<Option<ResourceRef>> {
    let summaries = &walk_result(db, ws, file).summaries;
    if !summaries
        .iter()
        .any(|s| matches!(s.data, Resource::PubSubSubscription(_)))
    {
        return vec![None; summaries.len()];
    }
    let (uses, _) = resolved_uses(db, ws, file);
    summaries
        .iter()
        .map(|summary| {
            let Resource::PubSubSubscription(_) = &summary.data else {
                return None;
            };
            uses.iter()
                .find(|u| {
                    u.node_id == summary.node_id
                        && u.resource.kind == ResourceKind::PubSubTopic
                        && matches!(u.shape, UseShape::SdkArg(_))
                })
                .map(|u| u.resource.clone())
        })
        .collect()
}

/// The subscriptions a file declares, each named by the topic it resolves to,
/// with its constructor — a subscription's declaring service receives from
/// it. A subscription whose topic does not resolve receives nothing, and is
/// diagnosed as an unknown topic by the subscription validation.
fn subscription_receives(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Vec<(ResourceRef, crate::ir::NodeId)> {
    let summaries = &walk_result(db, ws, file).summaries;
    let topics = subscription_topics(db, ws, file);
    summaries
        .iter()
        .zip(topics)
        .filter_map(|(summary, topic)| {
            let Resource::PubSubSubscription(sub) = &summary.data else {
                return None;
            };
            let topic = topic?;
            Some((
                ResourceRef {
                    kind: ResourceKind::PubSubSubscription,
                    name: format!("{}.{}", topic.name, sub.name),
                },
                summary.node_id,
            ))
        })
        .collect()
}

/// Every service's usage: the resources it uses and the operations it performs
/// on each. Span-free — it depends on what the code does, not where — so the
/// consumers of permissions do not re-run on edits that only move code.
#[salsa::tracked(returns(ref))]
pub fn app_usage(db: &dyn Db, ws: Workspace) -> Vec<ServiceUsage> {
    let roots = service_roots(db, ws);
    let mut by_service: BTreeMap<String, BTreeMap<ResourceRef, BTreeSet<Operation>>> =
        BTreeMap::new();
    let mut named: BTreeMap<String, BTreeMap<String, BTreeSet<ServiceOperation>>> = BTreeMap::new();
    // The frontends and gateways each service looks up the URL of.
    let mut linked: BTreeMap<(String, ComponentKind), BTreeSet<String>> = BTreeMap::new();
    for &file in ws.files(db) {
        let Some(service) = roots.owner(file.path(db)) else {
            continue;
        };
        let usages = file_usages(db, ws, file);
        for service_ref in &usages.service_refs {
            if service_ref.kind != ComponentKind::Service {
                linked
                    .entry((service.to_string(), service_ref.kind))
                    .or_default()
                    .insert(service_ref.service.clone());
                continue;
            }
            named
                .entry(service.to_string())
                .or_default()
                .entry(service_ref.service.clone())
                .or_default()
                .insert(service_ref.operation);
        }
        let resources = by_service.entry(service.to_string()).or_default();
        for site in &usages.sites {
            resources
                .entry(site.resource.clone())
                .or_default()
                .extend(site.operations.iter().copied());
            // Reading a config reads the secrets its fields name.
            if site.operations.contains(&Operation::ReadConfig) {
                for secret in
                    secrets_read_with_config(db, ws, service, &site.resource.name, &site.bound_in)
                {
                    resources
                        .entry(secret)
                        .or_default()
                        .insert(Operation::ReadSecret);
                }
            }
        }
        for (subscription, _) in subscription_receives(db, ws, file) {
            resources
                .entry(subscription)
                .or_default()
                .insert(Operation::Receive);
        }
    }
    // A service given an `.env` value reading a secret reads the secret.
    for (service, reads) in crate::dotenv::secret_reads(db, ws) {
        let resources = by_service.entry(service.clone()).or_default();
        for read in reads {
            resources
                .entry(ResourceRef {
                    kind: ResourceKind::Secret,
                    name: read.secret.clone(),
                })
                .or_default()
                .insert(Operation::ReadSecret);
        }
    }
    by_service
        .into_iter()
        .map(|(service, resources)| {
            let services = named.remove(&service).unwrap_or_default();
            let mut linked_to = |kind| {
                linked
                    .remove(&(service.clone(), kind))
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            };
            let frontends = linked_to(ComponentKind::Frontend);
            let gateways = linked_to(ComponentKind::Gateway);
            ServiceUsage {
                service,
                resources: resources
                    .into_iter()
                    .map(|(resource, ops)| ResourceUse {
                        resource,
                        operations: ops.into_iter().collect(),
                    })
                    .collect(),
                services: services
                    .into_iter()
                    .map(|(service, ops)| ServiceUse {
                        service,
                        operations: ops.into_iter().collect(),
                    })
                    .collect(),
                frontends,
                gateways,
            }
        })
        .filter(|usage| {
            !usage.resources.is_empty()
                || !usage.services.is_empty()
                || !usage.frontends.is_empty()
                || !usage.gateways.is_empty()
        })
        .collect()
}

/// What each system test suite uses of the app, in the suites' order: the
/// resources its code performs operations on, and the services it names in
/// code or has a client for. Kept apart from [`app_usage`]: a suite is
/// granted nothing, and what it uses says only what its tests can reach.
#[salsa::tracked(returns(ref))]
pub fn suite_usage(db: &dyn Db, ws: Workspace) -> Vec<SuiteUsage> {
    let suites = crate::queries::app_suites(db, ws);
    if suites.is_empty() {
        return Vec::new();
    }
    let services = app_services(db, ws);
    let mut resources: BTreeMap<&str, BTreeMap<ResourceRef, BTreeSet<Operation>>> = BTreeMap::new();
    let mut named: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for &file in ws.files(db) {
        let Some(suite) = crate::queries::owning_suite(suites, file.path(db)) else {
            continue;
        };
        let usages = file_usages(db, ws, file);
        // A file a service's root also holds is the service's.
        if usages.suite.is_none() {
            continue;
        }
        named.entry(&suite.name).or_default().extend(
            usages
                .service_refs
                .iter()
                .filter(|r| r.kind == ComponentKind::Service)
                .map(|r| r.service.clone()),
        );
        let used = resources.entry(&suite.name).or_default();
        for site in &usages.sites {
            used.entry(site.resource.clone())
                .or_default()
                .extend(site.operations.iter().copied());
            // Reading a config reads the secrets its fields name.
            if site.operations.contains(&Operation::ReadConfig) {
                for secret in
                    secrets_read_with_config_by_suite(db, ws, &site.resource.name, &site.bound_in)
                {
                    used.entry(secret)
                        .or_default()
                        .insert(Operation::ReadSecret);
                }
            }
        }
    }
    suites
        .iter()
        .map(|(suite, _)| {
            let mut services_named = named.remove(suite.name.as_str()).unwrap_or_default();
            // Its clients: the ones it lists that exist, or every service's.
            match &suite.clients {
                Some(clients) => services_named.extend(
                    clients
                        .iter()
                        .filter(|name| services.iter().any(|s| s.name == **name))
                        .cloned(),
                ),
                None => services_named.extend(services.iter().map(|s| s.name.clone())),
            }
            SuiteUsage {
                suite: suite.name.clone(),
                resources: resources
                    .remove(suite.name.as_str())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(resource, ops)| ResourceUse {
                        resource,
                        operations: ops.into_iter().collect(),
                    })
                    .collect(),
                services: services_named.into_iter().collect(),
            }
        })
        .collect()
}

/// Every usage record, positioned: one per usage site, plus one per declared
/// subscription (at its declaration). Re-runs whenever a file with usages
/// moves — cheaply — so that the permission-level [`app_usage`] need not.
#[salsa::tracked(returns(ref))]
pub fn usage_records(db: &dyn Db, ws: Workspace) -> Vec<UsageRecord> {
    let roots = service_roots(db, ws);
    let mut out = Vec::new();
    for &file in ws.files(db) {
        let Some(service) = roots.owner(file.path(db)).map(str::to_string) else {
            continue;
        };
        let usages = file_usages(db, ws, file);
        let receives = subscription_receives(db, ws, file);
        if usages.sites.is_empty() && receives.is_empty() {
            continue;
        }
        let positions = positions(db, file);
        for site in &usages.sites {
            let Some(entry) = positions.get(site.node_id.0 as usize) else {
                continue;
            };
            out.push(UsageRecord {
                service: service.clone(),
                resource: site.resource.clone(),
                operations: site.operations.clone(),
                location: location(db, file, entry.range),
            });
            if site.operations.contains(&Operation::ReadConfig) {
                for secret in
                    secrets_read_with_config(db, ws, &service, &site.resource.name, &site.bound_in)
                {
                    out.push(UsageRecord {
                        service: service.clone(),
                        resource: secret,
                        operations: vec![Operation::ReadSecret],
                        location: location(db, file, entry.range),
                    });
                }
            }
        }
        for (subscription, node_id) in receives {
            let Some(entry) = positions.get(node_id.0 as usize) else {
                continue;
            };
            out.push(UsageRecord {
                service: service.clone(),
                resource: subscription,
                operations: vec![Operation::Receive],
                location: location(db, file, entry.range),
            });
        }
    }
    // Recorded at the `.env` line that sets the value reading the secret.
    for (service, reads) in crate::dotenv::secret_reads(db, ws) {
        for read in reads {
            out.push(UsageRecord {
                service: service.clone(),
                resource: ResourceRef {
                    kind: ResourceKind::Secret,
                    name: read.secret.clone(),
                },
                operations: vec![Operation::ReadSecret],
                location: read.location.clone(),
            });
        }
    }
    out
}

/// Every service a service names, positioned: one record per [`ServiceRef`]
/// its files hold, in file order. A config's dependency is positioned at the
/// whole config.
#[salsa::tracked(returns(ref))]
pub fn service_ref_records(db: &dyn Db, ws: Workspace) -> Vec<ServiceRefRecord> {
    let mut out = Vec::new();
    for &file in ws.files(db) {
        let usages = file_usages(db, ws, file);
        let Some(service) = &usages.service else {
            continue;
        };
        if usages.service_refs.is_empty() {
            continue;
        }
        let positions = positions(db, file);
        for service_ref in &usages.service_refs {
            let range = match service_ref.node_id {
                Some(id) => match positions.get(id.0 as usize) {
                    Some(entry) => entry.range,
                    None => continue,
                },
                None => service_file_range(db, file),
            };
            out.push(ServiceRefRecord {
                service: service.clone(),
                target: service_ref.service.clone(),
                kind: service_ref.kind,
                operation: service_ref.operation,
                location: location(db, file, range),
            });
        }
    }
    out
}

/// The byte offset each line of a file starts at.
#[salsa::tracked(returns(ref))]
pub(crate) fn line_starts(db: &dyn Db, file: SourceFile) -> Vec<u32> {
    std::iter::once(0)
        .chain(
            file.text(db)
                .match_indices('\n')
                .map(|(idx, _)| idx as u32 + 1),
        )
        .collect()
}

/// A range in `file` as a 1-based line/column location.
pub(crate) fn location(db: &dyn Db, file: SourceFile, range: SourceRange) -> SourceLocation {
    let starts = line_starts(db, file);
    let line_col = |offset: u32| {
        let line = starts.partition_point(|&start| start <= offset).max(1);
        (line as u32, offset - starts[line - 1] + 1)
    };
    let (line_start, column_start) = line_col(range.lo);
    let (line_end, column_end) = line_col(range.hi);
    SourceLocation {
        path: file.path(db).clone(),
        line_start,
        column_start,
        line_end,
        column_end,
    }
}

/// The Redis command each family command of `tables` names, by `(family,
/// command)`: what an SDK's own table is checked against.
#[cfg(test)]
pub(crate) fn redis_wires(tables: &UsageTables) -> BTreeMap<(String, String), String> {
    tables
        .families
        .iter()
        .flat_map(|(_, family, commands)| {
            commands
                .iter()
                .filter_map(move |(name, grant)| match grant {
                    Grant::Redis(wire) => {
                        Some(((family.to_string(), name.to_string()), wire.to_string()))
                    }
                    Grant::Ops(_) => None,
                })
        })
        .collect()
}

/// The Redis command an SDK's source sends, from the name it quotes and what
/// follows the closing quote: `XINFO` then `.arg("STREAM")` is
/// `XINFO|STREAM`, as the command is a container.
#[cfg(test)]
pub(crate) fn sdk_wire(name: &str, rest: &str) -> String {
    let is_container =
        encore_redis_commands::lookup(name).is_some_and(|command| !command.subcommands.is_empty());
    let sub = rest
        .strip_prefix(".arg(")
        .and_then(|rest| rest.get(1..))
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
        });
    match sub {
        Some(sub) if is_container && !sub.is_empty() => format!("{name}|{sub}"),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every family command naming a Redis command names one Redis has.
    #[test]
    fn family_commands_name_redis_commands() {
        for tables in [
            &crate::go::usage::GO_TABLES,
            &crate::py::uses::PY_TABLES,
            &crate::rs::uses::RS_TABLES,
            &crate::ts::uses::TS_TABLES,
        ] {
            for ((family, command), wire) in redis_wires(tables) {
                assert!(
                    encore_redis_commands::lookup(&wire).is_some(),
                    "{family}.{command} names {wire}, which isn't a Redis command"
                );
            }
        }
    }

    #[test]
    fn redis_commands_are_granted_by_their_categories() {
        use Operation::*;
        let ops = |name| redis_command_ops(name).unwrap();
        assert_eq!(ops("get"), [RedisStringRead]);
        assert_eq!(ops("SET"), [RedisStringWrite]);
        assert_eq!(ops("TOUCH"), [RedisGenericRead]);
        assert_eq!(ops("GEORADIUS"), [RedisGeoWrite]);
        assert_eq!(ops("GEORADIUS_RO"), [RedisGeoRead]);
        assert_eq!(ops("BLPOP"), [RedisListWrite]);
        assert_eq!(ops("XREAD"), [RedisStreamRead]);
        assert_eq!(ops("XREADGROUP"), [RedisStreamWrite]);
        assert_eq!(
            ops("SORT"),
            [RedisListWrite, RedisSetWrite, RedisSortedSetWrite]
        );
        // Refused only with DB, which the name doesn't say.
        assert_eq!(ops("COPY"), [RedisGenericWrite]);
        // A container, by its subcommands.
        assert_eq!(ops("OBJECT"), [RedisGenericRead]);
        assert_eq!(ops("XINFO"), [RedisStreamRead]);
        assert_eq!(ops("XGROUP"), [RedisStreamWrite]);
        assert_eq!(ops("XGROUP|CREATE"), [RedisStreamWrite]);
        assert_eq!(ops("PFCOUNT"), [RedisHyperLogLogRead]);
        assert_eq!(ops("PFADD"), [RedisHyperLogLogWrite]);
        // Of no data type: the whole database's.
        assert_eq!(ops("PING"), [RedisRead]);
        // RedisJSON's, by its reads and writes.
        assert_eq!(ops("JSON.GET"), [RedisJsonRead]);
        assert_eq!(ops("json.set"), [RedisJsonWrite]);
        // Unknown, as another module's command: everything, as a script.
        assert_eq!(ops("FT.SEARCH"), [RedisRead, RedisWrite]);
    }

    #[test]
    fn refused_redis_commands_say_why() {
        for name in [
            "SELECT",
            "multi",
            "SUBSCRIBE",
            "EVAL",
            "KEYS",
            "CLIENT",
            "FLUSHALL",
            "INFO",
        ] {
            let err = redis_command_ops(name).unwrap_err();
            assert!(err.contains("cannot be sent"), "{name}: {err}");
        }
        assert_eq!(
            redis_command_ops("CLIENT|LIST").unwrap_err(),
            "`CLIENT|LIST` cannot be sent as a standalone command: it changes the state of a \
             connection other calls share"
        );
    }
}
