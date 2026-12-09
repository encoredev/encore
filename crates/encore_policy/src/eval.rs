//! Judging an app by its policies: each policy's expressions, evaluated for
//! every subject of the kinds it names in its domain.
//!
//! The policy model is read into CEL values generically, by its descriptors.
//! An enum is its number, as `cel` holds enums, and its values are bound as
//! constants (`Access.WRITE`, `Resource.Kind.BUCKET`) so expressions name
//! them as the checker lets them.
//!
//! A policy that cannot be decided for a subject (an expression failing as it
//! runs) is reported as broken by that subject, never as kept: a policy fails
//! closed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use cel::common::ast::{CallExpr, EntryExpr, Expr, LiteralValue};
use cel::common::types::CelString;
use cel::objects::{Key, Map};
use cel::parser::Expression;
use cel::{Context, Env, ExecutionError, Value};
use encore_lib::policypb;
use prost_reflect::{DescriptorPool, DynamicMessage, MapKey, ReflectMessage, Value as Field};

use crate::declare::Policy;
use crate::schema::{PACKAGE, Schema, Subject, Ty, short_name, variables};
use crate::template::{Piece, parse};

/// One subject of an app: what a policy judges.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SubjectRef {
    /// By id.
    Domain(String),
    /// By name.
    Service(String),
    Frontend(String),
    Gateway(String),
    /// By `Resource.id`.
    Resource(String),
    /// By index into the App's list.
    Endpoint(usize),
    ResourceLink(usize),
    ServiceLink(usize),
    SubscriptionLink(usize),
    ExposureLink(usize),
}

impl SubjectRef {
    pub fn kind(&self) -> Subject {
        match self {
            SubjectRef::Domain(_) => Subject::Domain,
            SubjectRef::Service(_) => Subject::Service,
            SubjectRef::Frontend(_) => Subject::Frontend,
            SubjectRef::Gateway(_) => Subject::Gateway,
            SubjectRef::Resource(_) => Subject::Resource,
            SubjectRef::Endpoint(_) => Subject::Endpoint,
            SubjectRef::ResourceLink(_) => Subject::ResourceLink,
            SubjectRef::ServiceLink(_) => Subject::ServiceLink,
            SubjectRef::SubscriptionLink(_) => Subject::SubscriptionLink,
            SubjectRef::ExposureLink(_) => Subject::ExposureLink,
        }
    }
}

mod explain;
pub use explain::{EntityRef, Reason, Side, Source};

/// A policy a subject breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The index of the policy, in what [`evaluate`] was given.
    pub policy: usize,
    pub subject: SubjectRef,
    /// What the subject is told: the policy's message, its placeholders
    /// written, or why the policy could not be decided for it.
    pub message: String,
    /// Why: the fields that made its `require` false, then those that made
    /// its `match` true. None for a policy that could not be decided.
    pub reasons: Vec<Reason>,
}

/// A policy, and the id of the domain it belongs to: `""` for the app's own.
pub struct ScopedPolicy<'a> {
    pub policy: &'a Policy,
    pub domain: &'a str,
}

/// The environment policies are evaluated in: CEL's standard library and its
/// strings extension. What the checker accepts is what this provides.
pub fn env() -> Env {
    let mut env = Env::stdlib();
    env.add_extension(cel::extensions::strings)
        .expect("the strings extension adds to the standard library");
    env
}

/// The policies `app` breaks: one violation per policy and subject, in policy
/// order, then subject order.
pub fn evaluate(app: &policypb::App, policies: &[ScopedPolicy]) -> Vec<Violation> {
    let env = Arc::new(env());
    let app_value = message_value(&dynamic(app, "App"));
    let subjects = subjects(app, &app_value);
    let reaches = Arc::new(reaches_table(app, &app_value));
    let constants = enum_constants();
    let mut violations = Vec::new();
    for (index, scoped) in policies.iter().enumerate() {
        let policy = scoped.policy;
        let root = root_context(&env, app, &app_value, scoped.domain, &constants, &reaches);

        let vars = variables(&policy.subjects);
        let compiled = (
            policy
                .matches
                .as_deref()
                .map(|m| prepare_checked(m, &vars))
                .transpose(),
            prepare_checked(&policy.require, &vars),
        );
        let (matches, require) = match compiled {
            (Ok(matches), Ok(require)) => (matches, require),
            (Err(e), _) | (_, Err(e)) => {
                // The checker parsed these when the policy was read.
                for subject in subjects
                    .iter()
                    .filter(|s| policy.subjects.contains(&s.kind()))
                {
                    violations.push(Violation {
                        policy: index,
                        subject: subject.subject.clone(),
                        message: format!("failed to compile policy: {e}"),
                        reasons: Vec::new(),
                    });
                }
                continue;
            }
        };
        let message = Message::compile(policy);

        for subject in &subjects {
            if !policy.subjects.contains(&subject.kind()) || !subject.in_domain(scoped.domain) {
                continue;
            }
            let mut ctx = root.new_inner_scope();
            ctx.add_variable_from_value("self", subject.value.clone());
            let decided = |result: Result<Value, ExecutionError>, what: &str| match result {
                Ok(Value::Bool(b)) => Ok(b),
                Ok(other) => Err(format!(
                    "failed to evaluate policy: \"{what}\" returned {}, expected bool",
                    other.type_of()
                )),
                Err(ExecutionError::NoSuchKey(key)) => Err(format!(
                    "failed to evaluate policy: \"{what}\" accessed missing key `{key}`; \
                     check for it first with `has()` or `in`"
                )),
                Err(e) => Err(format!("failed to evaluate policy: \"{what}\" failed: {e}")),
            };
            if let Some((matches, _)) = &matches {
                match decided(ctx.resolve(matches), "match") {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(why) => {
                        violations.push(Violation {
                            policy: index,
                            subject: subject.subject.clone(),
                            message: why,
                            reasons: Vec::new(),
                        });
                        continue;
                    }
                }
            }
            let (require_expr, require_checked) = &require;
            let (message, reasons) = match decided(ctx.resolve(require_expr), "require") {
                Ok(true) => continue,
                Ok(false) => {
                    let self_ty = Ty::Message(subject.kind().message());
                    let mut reasons = explain::explain(
                        &ctx,
                        Side::Breaks,
                        explain::Part {
                            expression: require_expr,
                            checked: require_checked,
                            source: &policy.require,
                        },
                        false,
                        &vars,
                        self_ty.clone(),
                    );
                    if let (Some((matches, checked)), Some(source)) =
                        (&matches, policy.matches.as_deref())
                    {
                        reasons.extend(explain::explain(
                            &ctx,
                            Side::Applies,
                            explain::Part {
                                expression: matches,
                                checked,
                                source,
                            },
                            true,
                            &vars,
                            self_ty,
                        ));
                    }
                    let label = subject_label(app, &subject.subject);
                    (message.render(&ctx, &label), reasons)
                }
                Err(why) => (why, Vec::new()),
            };
            violations.push(Violation {
                policy: index,
                subject: subject.subject.clone(),
                message,
                reasons,
            });
        }
    }
    violations
}

/// The context every expression of a policy of the domain `domain` runs in:
/// `app`, `domain`, the enum constants and the host functions. A subject's
/// own scope binds `self` beneath it.
fn root_context(
    env: &Arc<Env>,
    app: &policypb::App,
    app_value: &Value,
    domain: &str,
    constants: &[(String, Value)],
    reaches: &Arc<HashMap<String, Value>>,
) -> Context<'static, 'static> {
    let domain = app
        .domains
        .get(domain)
        .map(|d| message_value(&dynamic(d, "Domain")))
        .unwrap_or(Value::Null);
    let mut root = Context::with_env(env.clone());
    root.add_variable_from_value("app", app_value.clone());
    root.add_variable_from_value("domain", domain);
    for (name, value) in constants {
        root.add_variable_from_value(name.clone(), value.clone());
    }
    add_host_functions(&mut root, reaches.clone());
    root
}

/// What [`eval_expression`] made of an expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Evaluated {
    /// Its value as JSON, enum values by name.
    pub value: serde_json::Value,
    /// What the checker makes of it: "bool", "Resource".
    pub ty: String,
}

/// Checks and evaluates one expression as a policy's would be, with `self`
/// bound to the subject `subject` names (see [`subject_id`]), if any, and
/// `domain` to the domain of that id.
pub fn eval_expression(
    app: &policypb::App,
    source: &str,
    subject: Option<&str>,
    domain: &str,
) -> Result<Evaluated, String> {
    if !app.domains.contains_key(domain) {
        return Err(format!("no domain named {domain:?}"));
    }
    let subject = subject
        .map(|id| {
            find_subject(app, id).ok_or_else(|| {
                format!(
                    "no subject {id:?}; write subjects as `kind:name`, such as \
                     \"service:billing\" or \"resource_link:reports->postgres_database:ledger\""
                )
            })
        })
        .transpose()?;
    let mut vars = variables(&subject.iter().map(SubjectRef::kind).collect::<Vec<_>>());
    if subject.is_none() {
        vars.remove("self");
    }
    let (expression, ty) = prepare_typed(source, &vars)?;

    let env = Arc::new(env());
    let app_value = message_value(&dynamic(app, "App"));
    let reaches = Arc::new(reaches_table(app, &app_value));
    let constants = enum_constants();
    let root = root_context(&env, app, &app_value, domain, &constants, &reaches);
    let mut ctx = root.new_inner_scope();
    if let Some(subject) = &subject {
        let value = subjects(app, &app_value)
            .into_iter()
            .find(|s| &s.subject == subject)
            .map(|s| s.value)
            .unwrap_or(Value::Null);
        ctx.add_variable_from_value("self", value);
    }
    let value = ctx.resolve(&expression).map_err(|e| e.to_string())?;
    Ok(Evaluated {
        value: to_json(&value, &ty),
        ty: ty.to_string(),
    })
}

/// A value as JSON, read by its type: an enum value by its name, wherever
/// in the value it is.
fn to_json(value: &Value, ty: &Ty) -> serde_json::Value {
    use serde_json::Value as J;
    let schema = Schema::policy();
    match (value, ty) {
        (Value::Int(_), Ty::Enum(_)) => J::String(write(value, ty)),
        (Value::Map(map), _) => {
            let field_ty = |key: &str| -> Ty {
                match ty {
                    Ty::Message(name) => schema
                        .messages
                        .get(name)
                        .and_then(|m| m.fields.get(key))
                        .cloned()
                        .unwrap_or(Ty::Dyn),
                    Ty::Map(_, v) => (**v).clone(),
                    _ => Ty::Dyn,
                }
            };
            let mut entries: Vec<(String, J)> = map
                .map
                .iter()
                .map(|(k, v)| {
                    let key = match k {
                        Key::String(s) => s.to_string(),
                        Key::Int(n) => n.to_string(),
                        Key::Uint(n) => n.to_string(),
                        Key::Bool(b) => b.to_string(),
                    };
                    let json = to_json(v, &field_ty(&key));
                    (key, json)
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            J::Object(entries.into_iter().collect())
        }
        (Value::List(items), _) => {
            let elem = match ty {
                Ty::List(elem) => (**elem).clone(),
                _ => Ty::Dyn,
            };
            J::Array(items.iter().map(|i| to_json(i, &elem)).collect())
        }
        (Value::String(s), _) => J::String(s.to_string()),
        (Value::Int(n), _) => J::from(*n),
        (Value::UInt(n), _) => J::from(*n),
        (Value::Float(f), _) => J::from(*f),
        (Value::Bool(b), _) => J::Bool(*b),
        (Value::Null, _) => J::Null,
        (other, _) => J::String(write(other, ty)),
    }
}

/// How a report names a subject, and `encore policy eval --subject` takes it:
/// its kind, then what tells it apart. `domain:billing/payments` (`domain:`
/// for the root), `service:billing`, `frontend:web`, `gateway:api`,
/// `resource:postgres_database:ledger`, `endpoint:billing.Get`, and for a link
/// its two ends: `resource_link:reports->postgres_database:ledger`,
/// `service_link:reports->billing`, `subscription_link:archiver->pubsub_topic:orders`,
/// `exposure_link:api->billing.Get`.
pub fn subject_id(app: &policypb::App, subject: &SubjectRef) -> String {
    let endpoint = |e: &policypb::Endpoint| {
        format!(
            "{}.{}",
            e.service.as_ref().map_or("", |s| s.name.as_str()),
            e.name
        )
    };
    let name = |s: &Option<policypb::Service>| s.as_ref().map_or(String::new(), |s| s.name.clone());
    let id = |r: &Option<policypb::Resource>| r.as_ref().map_or(String::new(), |r| r.id.clone());
    match subject {
        SubjectRef::Domain(id) => format!("domain:{id}"),
        SubjectRef::Service(n) => format!("service:{n}"),
        SubjectRef::Frontend(n) => format!("frontend:{n}"),
        SubjectRef::Gateway(n) => format!("gateway:{n}"),
        SubjectRef::Resource(r) => format!("resource:{r}"),
        SubjectRef::Endpoint(i) => {
            format!(
                "endpoint:{}",
                app.endpoints.get(*i).map(endpoint).unwrap_or_default()
            )
        }
        SubjectRef::ResourceLink(i) => app.resource_links.get(*i).map_or(String::new(), |l| {
            format!("resource_link:{}->{}", name(&l.service), id(&l.resource))
        }),
        SubjectRef::ServiceLink(i) => app.service_links.get(*i).map_or(String::new(), |l| {
            format!("service_link:{}->{}", name(&l.caller), name(&l.callee))
        }),
        SubjectRef::SubscriptionLink(i) => {
            app.subscription_links.get(*i).map_or(String::new(), |l| {
                format!("subscription_link:{}->{}", name(&l.service), id(&l.topic))
            })
        }
        SubjectRef::ExposureLink(i) => app.exposure_links.get(*i).map_or(String::new(), |l| {
            format!(
                "exposure_link:{}->{}",
                l.gateway.as_ref().map_or("", |g| g.name.as_str()),
                l.endpoint.as_ref().map(endpoint).unwrap_or_default()
            )
        }),
    }
}

/// How a message names a subject, in words: `service reports`, `database
/// ledger`, `reports using database ledger`, `reports calling billing`,
/// `archiver subscribing to topic orders`, `endpoint billing.Get`,
/// `billing.Get exposed on gateway api`, `domain billing/payments`, and
/// `the app` for the root domain.
pub fn subject_label(app: &policypb::App, subject: &SubjectRef) -> String {
    let endpoint = |e: &policypb::Endpoint| {
        format!(
            "{}.{}",
            e.service.as_ref().map_or("", |s| s.name.as_str()),
            e.name
        )
    };
    let name = |s: &Option<policypb::Service>| s.as_ref().map_or(String::new(), |s| s.name.clone());
    let resource =
        |r: &Option<policypb::Resource>| r.as_ref().map_or(String::new(), resource_label);
    match subject {
        SubjectRef::Domain(id) if id.is_empty() => "the app".to_string(),
        SubjectRef::Domain(id) => format!("domain {id}"),
        SubjectRef::Service(n) => format!("service {n}"),
        SubjectRef::Frontend(n) => format!("frontend {n}"),
        SubjectRef::Gateway(n) => format!("gateway {n}"),
        SubjectRef::Resource(id) => app
            .resources
            .get(id)
            .map_or_else(|| id.clone(), resource_label),
        SubjectRef::Endpoint(i) => app
            .endpoints
            .get(*i)
            .map_or(String::new(), |e| format!("endpoint {}", endpoint(e))),
        SubjectRef::ResourceLink(i) => app.resource_links.get(*i).map_or(String::new(), |l| {
            format!("{} using {}", name(&l.service), resource(&l.resource))
        }),
        SubjectRef::ServiceLink(i) => app.service_links.get(*i).map_or(String::new(), |l| {
            format!("{} calling {}", name(&l.caller), name(&l.callee))
        }),
        SubjectRef::SubscriptionLink(i) => {
            app.subscription_links.get(*i).map_or(String::new(), |l| {
                format!("{} subscribing to {}", name(&l.service), resource(&l.topic))
            })
        }
        SubjectRef::ExposureLink(i) => app.exposure_links.get(*i).map_or(String::new(), |l| {
            format!(
                "{} exposed on gateway {}",
                l.endpoint.as_ref().map(endpoint).unwrap_or_default(),
                l.gateway.as_ref().map_or("", |g| g.name.as_str()),
            )
        }),
    }
}

/// A resource in words: its kind, then its name. `database ledger`.
pub fn resource_label(resource: &policypb::Resource) -> String {
    format!("{} {}", kind_word(resource.kind()), resource.name)
}

/// A resource's kind in words: `database`, `topic`.
fn kind_word(kind: policypb::resource::Kind) -> &'static str {
    use policypb::resource::Kind;
    match kind {
        Kind::PostgresDatabase => "database",
        Kind::ClickhouseDatabase => "ClickHouse database",
        Kind::Bucket => "bucket",
        Kind::PubsubTopic => "topic",
        Kind::PubsubSubscription => "subscription",
        Kind::RedisDatabase => "Redis database",
        Kind::CronJob => "cron job",
        Kind::Secret => "secret",
        Kind::Config => "config",
        Kind::Metric => "metric",
        Kind::ContextField => "context field",
        Kind::Unspecified => "resource",
    }
}

/// The subject `id` names (see [`subject_id`]).
pub fn find_subject(app: &policypb::App, id: &str) -> Option<SubjectRef> {
    all_subjects(app)
        .into_iter()
        .find(|s| subject_id(app, s) == id)
}

/// Every subject of `app`, in the order [`evaluate`] judges them.
pub fn all_subjects(app: &policypb::App) -> Vec<SubjectRef> {
    let mut out: Vec<SubjectRef> = Vec::new();
    out.extend(app.domains.keys().cloned().map(SubjectRef::Domain));
    out.extend(app.services.keys().cloned().map(SubjectRef::Service));
    out.extend(app.frontends.keys().cloned().map(SubjectRef::Frontend));
    out.extend(app.gateways.keys().cloned().map(SubjectRef::Gateway));
    out.extend(app.resources.keys().cloned().map(SubjectRef::Resource));
    out.extend((0..app.endpoints.len()).map(SubjectRef::Endpoint));
    out.extend((0..app.resource_links.len()).map(SubjectRef::ResourceLink));
    out.extend((0..app.service_links.len()).map(SubjectRef::ServiceLink));
    out.extend((0..app.subscription_links.len()).map(SubjectRef::SubscriptionLink));
    out.extend((0..app.exposure_links.len()).map(SubjectRef::ExposureLink));
    out
}

/// A subject, as a value, with the domains it is in: its own, or for a link
/// those of both its ends, each as its ancestry.
struct Judged {
    subject: SubjectRef,
    value: Value,
    homes: Vec<Vec<String>>,
}

impl Judged {
    fn kind(&self) -> Subject {
        self.subject.kind()
    }

    /// Whether a policy of the domain `id` judges it: the root's judges
    /// everything, another's what it, or a link with an end in it, is in.
    fn in_domain(&self, id: &str) -> bool {
        id.is_empty()
            || self
                .homes
                .iter()
                .any(|ancestry| ancestry.iter().any(|a| a == id))
    }
}

/// Every subject of `app`, in a stable order, with its value read out of
/// `app_value`.
fn subjects(app: &policypb::App, app_value: &Value) -> Vec<Judged> {
    let field = |name: &str| map_get(app_value, name).cloned().unwrap_or(Value::Null);
    let keyed = |name: &str, key: &str| map_get(&field(name), key).cloned().unwrap_or(Value::Null);
    let listed = |name: &str, i: usize| match field(name) {
        Value::List(items) => items.get(i).cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let home = |d: &Option<policypb::Domain>| {
        d.as_ref()
            .map(|d| d.ancestry.clone())
            .unwrap_or_else(|| vec![String::new()])
    };
    let service_home =
        |s: &Option<policypb::Service>| home(&s.as_ref().and_then(|s| s.domain.clone()));

    let mut out = Vec::new();
    for (id, d) in sorted(&app.domains) {
        out.push(Judged {
            subject: SubjectRef::Domain(id.clone()),
            value: keyed("domains", id),
            homes: vec![d.ancestry.clone()],
        });
    }
    for (name, s) in sorted(&app.services) {
        out.push(Judged {
            subject: SubjectRef::Service(name.clone()),
            value: keyed("services", name),
            homes: vec![home(&s.domain)],
        });
    }
    for (name, f) in sorted(&app.frontends) {
        out.push(Judged {
            subject: SubjectRef::Frontend(name.clone()),
            value: keyed("frontends", name),
            homes: vec![home(&f.domain)],
        });
    }
    for (name, g) in sorted(&app.gateways) {
        out.push(Judged {
            subject: SubjectRef::Gateway(name.clone()),
            value: keyed("gateways", name),
            homes: vec![home(&g.domain)],
        });
    }
    for (id, r) in sorted(&app.resources) {
        out.push(Judged {
            subject: SubjectRef::Resource(id.clone()),
            value: keyed("resources", id),
            homes: vec![home(&r.domain)],
        });
    }
    for (i, e) in app.endpoints.iter().enumerate() {
        out.push(Judged {
            subject: SubjectRef::Endpoint(i),
            value: listed("endpoints", i),
            homes: vec![service_home(&e.service)],
        });
    }
    for (i, l) in app.resource_links.iter().enumerate() {
        out.push(Judged {
            subject: SubjectRef::ResourceLink(i),
            value: listed("resource_links", i),
            homes: vec![
                service_home(&l.service),
                home(&l.resource.as_ref().and_then(|r| r.domain.clone())),
            ],
        });
    }
    for (i, l) in app.service_links.iter().enumerate() {
        out.push(Judged {
            subject: SubjectRef::ServiceLink(i),
            value: listed("service_links", i),
            homes: vec![service_home(&l.caller), service_home(&l.callee)],
        });
    }
    for (i, l) in app.subscription_links.iter().enumerate() {
        out.push(Judged {
            subject: SubjectRef::SubscriptionLink(i),
            value: listed("subscription_links", i),
            homes: vec![
                service_home(&l.service),
                home(&l.topic.as_ref().and_then(|r| r.domain.clone())),
            ],
        });
    }
    for (i, l) in app.exposure_links.iter().enumerate() {
        out.push(Judged {
            subject: SubjectRef::ExposureLink(i),
            value: listed("exposure_links", i),
            homes: vec![
                home(&l.gateway.as_ref().and_then(|g| g.domain.clone())),
                service_home(&l.endpoint.as_ref().and_then(|e| e.service.clone())),
            ],
        });
    }
    out
}

fn sorted<V>(map: &std::collections::BTreeMap<String, V>) -> impl Iterator<Item = (&String, &V)> {
    map.iter()
}

fn map_get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Map(map) => map.map.get(&Key::String(Arc::new(key.to_string()))),
        _ => None,
    }
}

/// What `reaches(service)` returns, by service name: the resources the service
/// uses, and those of the services it calls and of the services subscribing
/// to the topics it publishes to, transitively.
fn reaches_table(app: &policypb::App, app_value: &Value) -> HashMap<String, Value> {
    let mut uses: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut publishes: HashMap<&str, Vec<&str>> = HashMap::new();
    for link in &app.resource_links {
        let (Some(service), Some(resource)) = (&link.service, &link.resource) else {
            continue;
        };
        uses.entry(&service.name).or_default().push(&resource.id);
        let publish = policypb::Operation::TopicPublish as i32;
        if link.operations.contains(&publish) {
            publishes
                .entry(&service.name)
                .or_default()
                .push(&resource.id);
        }
    }
    let mut calls: HashMap<&str, Vec<&str>> = HashMap::new();
    for link in &app.service_links {
        if let (Some(caller), Some(callee)) = (&link.caller, &link.callee) {
            calls.entry(&caller.name).or_default().push(&callee.name);
        }
    }
    let mut subscribers: HashMap<&str, Vec<&str>> = HashMap::new();
    for link in &app.subscription_links {
        if let (Some(service), Some(topic)) = (&link.service, &link.topic) {
            subscribers
                .entry(&topic.id)
                .or_default()
                .push(&service.name);
        }
    }
    let resources = map_get(app_value, "resources");
    let mut table = HashMap::new();
    for start in app.services.keys() {
        let mut seen_services: HashSet<&str> = HashSet::new();
        let mut reached: std::collections::BTreeSet<&str> = Default::default();
        let mut queue = vec![start.as_str()];
        while let Some(service) = queue.pop() {
            if !seen_services.insert(service) {
                continue;
            }
            reached.extend(uses.get(service).into_iter().flatten().copied());
            queue.extend(calls.get(service).into_iter().flatten().copied());
            for topic in publishes.get(service).into_iter().flatten() {
                queue.extend(subscribers.get(topic).into_iter().flatten().copied());
            }
        }
        let values: Vec<Value> = reached
            .into_iter()
            .filter_map(|id| resources.and_then(|r| map_get(r, id)).cloned())
            .collect();
        table.insert(start.clone(), Value::List(Arc::new(values)));
    }
    table
}

fn add_host_functions(ctx: &mut Context, reaches: Arc<HashMap<String, Value>>) {
    ctx.add_function(
        TAG,
        |tags: Value, key: Value| -> Result<Value, ExecutionError> {
            let Value::String(key) = key else {
                return Err(ExecutionError::function_error(
                    TAG,
                    "tag key must be a string",
                ));
            };
            Ok(map_get(&tags, &key)
                .cloned()
                .unwrap_or_else(|| Value::String(Arc::new(String::new()))))
        },
    )
    .expect("the tag read is no standard function");
    ctx.add_function(
        "within",
        |id: Value, domain: Value| -> Result<Value, ExecutionError> {
            let Value::String(id) = id else {
                return Err(ExecutionError::function_error(
                    "within",
                    "domain id must be a string",
                ));
            };
            match map_get(&domain, "ancestry") {
                Some(Value::List(ancestry)) => Ok(Value::Bool(
                    ancestry
                        .iter()
                        .any(|a| matches!(a, Value::String(s) if s == &id)),
                )),
                _ => Err(ExecutionError::function_error(
                    "within",
                    "expected a Domain",
                )),
            }
        },
    )
    .expect("`within` is no standard function");
    ctx.add_function(
        "glob",
        |pattern: Value, text: Value| -> Result<Value, ExecutionError> {
            match (pattern, text) {
                (Value::String(p), Value::String(t)) => Ok(Value::Bool(glob(&p, &t))),
                _ => Err(ExecutionError::function_error(
                    "glob",
                    "expected two strings",
                )),
            }
        },
    )
    .expect("`glob` is no standard function");
    ctx.add_function(
        "reaches",
        move |service: Value| -> Result<Value, ExecutionError> {
            match map_get(&service, "name") {
                Some(Value::String(name)) => Ok(reaches
                    .get(name.as_str())
                    .cloned()
                    .unwrap_or(Value::List(Arc::new(Vec::new())))),
                _ => Err(ExecutionError::function_error(
                    "reaches",
                    "expected a Service",
                )),
            }
        },
    )
    .expect("`reaches` is no standard function");
}

/// Whether `text` matches `pattern`, where `*` is any run of characters and
/// `?` any one.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// The enums' values, bound by their names as written in expressions: a
/// top-level enum's under its name (`Access`), a nested one's under the
/// messages around it (`Resource` holds `Kind`).
fn enum_constants() -> Vec<(String, Value)> {
    #[derive(Default)]
    struct Node {
        values: BTreeMap<String, i64>,
        children: BTreeMap<String, Node>,
    }
    fn into_value(node: Node) -> Value {
        let mut map: HashMap<Key, Value> = HashMap::new();
        for (name, number) in node.values {
            map.insert(Key::String(Arc::new(name)), Value::Int(number));
        }
        for (name, child) in node.children {
            map.insert(Key::String(Arc::new(name)), into_value(child));
        }
        Value::Map(Map { map: Arc::new(map) })
    }
    let schema = Schema::policy();
    let mut root = Node::default();
    for (full, values) in &schema.enum_numbers {
        let mut node = &mut root;
        for segment in short_name(full).split('.') {
            node = node.children.entry(segment.to_string()).or_default();
        }
        node.values = values.iter().map(|(n, v)| (n.clone(), *v as i64)).collect();
    }
    root.children
        .into_iter()
        .map(|(name, node)| (name, into_value(node)))
        .collect()
}

/// A policy's message, ready to be written for each subject.
struct Message {
    pieces: Vec<Piece>,
    programs: HashMap<usize, (Expression, Ty)>,
}

impl Message {
    fn compile(policy: &Policy) -> Message {
        let pieces = policy
            .message
            .as_deref()
            .and_then(|m| parse(m).ok())
            .unwrap_or_default();
        let vars = variables(&policy.subjects);
        let mut programs = HashMap::new();
        for (i, piece) in pieces.iter().enumerate() {
            if let Piece::Placeholder { source, .. } = piece
                && let Ok((expression, ty)) = prepare_typed(source, &vars)
            {
                programs.insert(i, (expression, ty));
            }
        }
        Message { pieces, programs }
    }

    /// The message for the subject `ctx` binds, which `label` names; a
    /// placeholder that fails is written as it is in the policy. Without a
    /// message, the subject is all there is to say.
    fn render(&self, ctx: &Context, label: &str) -> String {
        if self.pieces.is_empty() {
            return label.to_string();
        }
        let mut out = String::new();
        for (i, piece) in self.pieces.iter().enumerate() {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Placeholder { source, .. } => {
                    let written = self.programs.get(&i).and_then(|(expression, ty)| {
                        Some(write(&ctx.resolve(expression).ok()?, ty))
                    });
                    match written {
                        Some(text) => out.push_str(&text),
                        None => out.push_str(&format!("{{{source}}}")),
                    }
                }
            }
        }
        out
    }
}

/// An expression, parsed and checked, as the evaluator runs it: each read of
/// a tag made a read that gives the empty string for a tag the subject
/// lacks, rather than CEL's missing-key error. `has(self.tags.data)` still
/// tells whether it has the tag.
fn prepare_typed(source: &str, vars: &BTreeMap<String, Ty>) -> Result<(Expression, Ty), String> {
    prepare_checked(source, vars).map(|(expression, checked)| (expression, checked.ty))
}

/// [`prepare`], with what the checker made of each part.
fn prepare_checked(
    source: &str,
    vars: &BTreeMap<String, Ty>,
) -> Result<(Expression, crate::check::Checked), String> {
    let problems = |p: Vec<crate::check::ExprProblem>| {
        p.into_iter()
            .map(|p| p.message)
            .collect::<Vec<_>>()
            .join("; ")
    };
    let program = crate::check::compile(source).map_err(problems)?;
    let checked = crate::check::check_program(&program, vars).map_err(problems)?;
    let mut expression = program.expression().clone();
    read_tags(&mut expression, &checked.tag_reads);
    Ok((expression, checked))
}

/// The function a read of a tag is made: the tag's value, or the empty
/// string. Its name is none a policy can write.
const TAG: &str = "@tag";

/// Makes each part of `e` that `reads` names, a read of a tag, a call of
/// [`TAG`].
fn read_tags(e: &mut Expression, reads: &HashSet<u64>) {
    match &mut e.expr {
        Expr::Select(select) => read_tags(&mut select.operand, reads),
        Expr::Call(call) => {
            if let Some(target) = &mut call.target {
                read_tags(target, reads);
            }
            for arg in &mut call.args {
                read_tags(arg, reads);
            }
        }
        Expr::Comprehension(c) => {
            for part in [
                &mut c.iter_range,
                &mut c.accu_init,
                &mut c.loop_cond,
                &mut c.loop_step,
                &mut c.result,
            ] {
                read_tags(part, reads);
            }
        }
        Expr::List(list) => {
            for element in &mut list.elements {
                read_tags(element, reads);
            }
        }
        Expr::Map(map) => {
            for entry in &mut map.entries {
                if let EntryExpr::MapEntry(entry) = &mut entry.expr {
                    read_tags(&mut entry.key, reads);
                    read_tags(&mut entry.value, reads);
                }
            }
        }
        Expr::Struct(_) | Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => {}
    }
    if !reads.contains(&e.id) {
        return;
    }
    let args = match std::mem::take(&mut e.expr) {
        Expr::Select(select) => vec![
            *select.operand,
            Expression {
                id: 0,
                expr: Expr::Literal(LiteralValue::String(CelString::from(select.field))),
            },
        ],
        Expr::Call(call) => call.args,
        other => {
            e.expr = other;
            return;
        }
    };
    e.expr = Expr::Call(CallExpr {
        func_name: TAG.to_string(),
        target: None,
        args,
    });
}

/// A value as a message holds it.
fn write(value: &Value, ty: &Ty) -> String {
    match (value, ty) {
        (Value::Int(n), Ty::Enum(name)) => Schema::policy()
            .enum_numbers
            .get(name)
            .and_then(|values| values.iter().find(|(_, v)| *v as i64 == *n))
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| n.to_string()),
        (Value::List(items), _) => {
            let elem = match ty {
                Ty::List(elem) => (**elem).clone(),
                _ => Ty::Dyn,
            };
            items
                .iter()
                .map(|item| write(item, &elem))
                .collect::<Vec<_>>()
                .join(", ")
        }
        (Value::String(s), _) => s.to_string(),
        (Value::Int(n), _) => n.to_string(),
        (Value::UInt(n), _) => n.to_string(),
        (Value::Float(f), _) => f.to_string(),
        (Value::Bool(b), _) => b.to_string(),
        (Value::Duration(d), _) => format!("{}s", d.num_seconds()),
        (Value::Timestamp(t), _) => t.to_rfc3339(),
        (Value::Null, _) => "null".to_string(),
        (other, _) => format!("{other:?}"),
    }
}

/// The policy model's descriptors.
fn pool() -> &'static DescriptorPool {
    static POOL: OnceLock<DescriptorPool> = OnceLock::new();
    POOL.get_or_init(|| {
        DescriptorPool::decode(encore_lib::FILE_DESCRIPTOR_SET)
            .expect("encore_lib's descriptor set decodes")
    })
}

/// `message`, read by its descriptor, as the message `name` of the policy
/// package.
fn dynamic<M: prost::Message>(message: &M, name: &str) -> DynamicMessage {
    let descriptor = pool()
        .get_message_by_name(&format!("{PACKAGE}.{name}"))
        .expect("the policy model declares it");
    DynamicMessage::decode(descriptor, message.encode_to_vec().as_slice())
        .expect("a message decodes by its own descriptor")
}

/// A message as a CEL map. A member of a oneof, a proto3 `optional` field
/// included, is there only when it is set, so `has()` tells; every other
/// field is there, its default if unset.
fn message_value(message: &DynamicMessage) -> Value {
    if message.descriptor().full_name() == "google.protobuf.Duration" {
        let seconds = match message.get_field_by_name("seconds").as_deref() {
            Some(Field::I64(s)) => *s,
            _ => 0,
        };
        let nanos = match message.get_field_by_name("nanos").as_deref() {
            Some(Field::I32(n)) => *n,
            _ => 0,
        };
        return Value::Duration(
            chrono::Duration::seconds(seconds) + chrono::Duration::nanoseconds(nanos as i64),
        );
    }
    let mut map: HashMap<Key, Value> = HashMap::new();
    for field in message.descriptor().fields() {
        if field.containing_oneof().is_some() && !message.has_field(&field) {
            continue;
        }
        let value = field_value(&message.get_field(&field));
        map.insert(Key::String(Arc::new(field.name().to_string())), value);
    }
    Value::Map(Map { map: Arc::new(map) })
}

fn field_value(field: &Field) -> Value {
    match field {
        Field::Bool(b) => Value::Bool(*b),
        Field::I32(n) => Value::Int(*n as i64),
        Field::I64(n) => Value::Int(*n),
        Field::U32(n) => Value::UInt(*n as u64),
        Field::U64(n) => Value::UInt(*n),
        Field::F32(f) => Value::Float(*f as f64),
        Field::F64(f) => Value::Float(*f),
        Field::String(s) => Value::String(Arc::new(s.clone())),
        Field::Bytes(b) => Value::Bytes(Arc::new(b.to_vec())),
        Field::EnumNumber(n) => Value::Int(*n as i64),
        Field::Message(m) => message_value(m),
        Field::List(items) => Value::List(Arc::new(items.iter().map(field_value).collect())),
        Field::Map(entries) => {
            let map: HashMap<Key, Value> = entries
                .iter()
                .map(|(k, v)| {
                    let key = match k {
                        MapKey::Bool(b) => Key::Bool(*b),
                        MapKey::I32(n) => Key::Int(*n as i64),
                        MapKey::I64(n) => Key::Int(*n),
                        MapKey::U32(n) => Key::Uint(*n as u64),
                        MapKey::U64(n) => Key::Uint(*n),
                        MapKey::String(s) => Key::String(Arc::new(s.clone())),
                    };
                    (key, field_value(v))
                })
                .collect();
            Value::Map(Map { map: Arc::new(map) })
        }
    }
}

#[cfg(test)]
mod tests;
