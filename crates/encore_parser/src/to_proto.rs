//! Convert the parser's native [`AppMetadata`] into the meta v2 protobuf
//! ([`metapb::Data`] plus the app repo's [`metapb::RepoInfo`]), the format the
//! rest of the Encore v2 tooling speaks.
//!
//! This is a first cut that covers the subset the parser produces today
//! (milestone 1 = resource *creation* only, plus declared API specs). It is
//! intentionally lossy in ways that follow directly from what the parser does
//! not yet compute:
//!
//! - **No endpoints or auth handlers** — meta v2 has no place for them yet.
//!   Services are discovered (from `encore.service.json`) and their `api`
//!   entries populate `Service.api_specs` and the repo `TypeSet` (the lossless
//!   spec contents). What the endpoints expose does reach the proto, as each
//!   gateway's route table (`Gateway.routes`).
//! - **Source locations come beside the metadata** — `AppMetadata` is
//!   span-free, so the positions arrive as two separate inputs: the usage
//!   records ([`crate::usage::usage_records`]) give each `recorded_at`, and the
//!   [`Definitions`] ([`crate::definitions::definitions`]) each `defined_at`.
//!   Their spans land in the `source.v1.Index` beside the paths the metadata
//!   references (service/frontend roots, spec files, migrations). A config
//!   file's declaration (a service, frontend or gateway) spans the whole file.
//! - **Dependencies are usage** — each service a service names
//!   ([`crate::usage::service_ref_records`]) becomes a `ServiceUsage` entry:
//!   a `ServiceClient` record for each service its config lists in `clients`,
//!   recorded at the config, and a `BaseUrl` record at each URL lookup in its
//!   code. A frontend's or gateway's URL looked up in its code is a record in
//!   its `frontends` or `gateways`. Resource usage (ADR 0004) comes from the usage records, one record
//!   per usage site.
//! - **Environment variable reads are usage too** — each read whose name the
//!   code writes out ([`crate::env_vars::env_var_records`], ADR 0011) is a
//!   record in its owner's `env_vars`: a service's `ResourceUsage`, a
//!   file-declared frontend's `FrontendDef`, or the app's `unowned_env_vars`
//!   for code no service or frontend owns.
//! - **No schemas** (`schema.v2`) — topic payloads and secret value schemas
//!   are left unset.
//!
//! Where a resource's primary field lives *only* inside its `*Def` (the cron
//! schedule, whether a Redis database is persistent), we emit a `def` carrying
//! just that field (plus the doc comment) so the resource isn't stripped of
//! its defining trait.

use std::collections::{HashMap, HashSet};

use encore_lib::descriptor_set::EncodedDescriptorSet;
use encore_lib::source_index::IndexBuilder;
use encore_lib::sourcepb::SpanRef;
use encore_lib::{apipb, metapb};

use crate::AppMetadata;
use crate::ir::{
    ApiEntry, ComponentKind, ConfigScope, CronJobSchedule, Definitions, DeliveryGuarantee,
    EnvVarOwner, EnvVarRecord, GatewayHost, LifecycleRule, MetricKind, MetricScope, Operation,
    Resource, ResourceKind, SecretScope, Service, ServiceLang, ServiceOperation, ServiceRefRecord,
    SourceLocation, SpecContent, StorageClass, UsageRecord,
};

/// The meta v2 protos for one parsed application.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppProto {
    /// The application metadata.
    pub data: metapb::Data,
    /// The type and source information of the app's (single, local) repo,
    /// which every `PathRef` and `TypeSet` index in [`data`](Self::data)
    /// resolves against.
    pub repo: metapb::RepoInfo,
}

/// Convert parsed app metadata into the meta v2 [`metapb::Data`] and
/// [`metapb::RepoInfo`]. `usage` is the app's positioned usage records
/// ([`crate::usage::usage_records`], carried on
/// [`SessionOutput`](crate::SessionOutput)), which fill each service's
/// resource usage. `service_refs` ([`crate::usage::service_ref_records`],
/// likewise) are the services each service names in its config and code: the
/// services it depends on; with none, services record no dependencies.
/// `env_vars` ([`crate::env_vars::env_var_records`], likewise) are the
/// environment variables the app's code reads, by owner.
/// `definitions` ([`crate::definitions::definitions`], also on
/// `SessionOutput`) give each declaration's `defined_at`; with none, every
/// `defined_at` is unset.
pub fn app_metadata_to_proto(
    meta: &AppMetadata,
    usage: &[UsageRecord],
    service_refs: &[ServiceRefRecord],
    env_vars: &[EnvVarRecord],
    definitions: &Definitions,
) -> AppProto {
    let index = Index::new(meta, usage, service_refs, env_vars);
    let mut r = metapb::Resources::default();
    // Paths are interned into a shared, deduped table attached to the app's
    // repo; each reference is a `PathRef` into it (see `repo` below).
    let mut paths = IndexBuilder::new();

    // Spec content goes into the repo-level TypeSet; each service's ApiSpec
    // records reference it by index. Built before the services loop so the
    // Service messages can carry their api_specs.
    let mut type_set = apipb::TypeSet::default();

    let mut apis_by_service = std::collections::BTreeMap::new();
    for api in &meta.service_apis {
        let entries = index
            .services
            .get(api.service.as_str())
            .map(|s| s.api.as_slice())
            .unwrap_or_default();
        apis_by_service.insert(
            api.service.as_str(),
            service_api_to_proto(
                api,
                entries,
                &mut type_set,
                &mut paths,
                definitions.endpoints.get(&api.service),
            ),
        );
    }

    for svc in &meta.services {
        // Record the service's root dir as a `PathRef`. The build/run/test
        // strategy configs are CLI/daemon-only and deliberately stay out of the
        // proto (read from the native metadata instead).
        let root_dir = (!svc.root_dir.is_empty())
            .then(|| paths.intern(&svc.root_dir))
            .flatten();
        let api_specs = apis_by_service
            .remove(svc.name.as_str())
            .unwrap_or_default();
        r.services.insert(
            svc.name.clone(),
            metapb::Service {
                name: svc.name.clone(),
                api_specs,
                def: Some(metapb::ServiceDef {
                    defined_at: span_ref(&mut paths, definitions.services.get(&svc.name)),
                    language: service_lang(svc.lang) as i32,
                    root_dir,
                    resource_usage: Some(resource_usage(&index, &svc.name, &mut paths)),
                    doc: svc.doc.clone(),
                    dotenv: dotenv(meta, definitions, Some(&svc.name), &mut paths),
                    workers: svc.workers.iter().map(worker).collect(),
                    workers_only: !svc.has_main_process(),
                    domain: svc.domain.clone().unwrap_or_default(),
                    tags: svc.tags.clone(),
                }),
            },
        );
    }
    r.dotenv = dotenv(meta, definitions, None, &mut paths);

    for d in &meta.domains {
        r.domains.insert(
            d.id.clone(),
            metapb::Domain {
                id: d.id.clone(),
                name: d.name.clone(),
                parent: d.parent.clone().unwrap_or_default(),
                defined_at: span_ref(&mut paths, definitions.domains.get(&d.id)),
                root_dir: (!d.root_dir.is_empty())
                    .then(|| paths.intern(&d.root_dir))
                    .flatten(),
                doc: d.doc.clone(),
                tags: d.tags.clone(),
            },
        );
    }

    // Gateways: the stock ones and the service-hosted ones, which name their
    // service (whose own entry is above), so consumers enumerate one map for
    // every gateway. An app that declares none has none.
    for gw in &meta.gateways {
        r.gateways.insert(
            gw.name.clone(),
            metapb::Gateway {
                name: gw.name.clone(),
                cors: Some(gateway_cors(gw, &meta.service_apis)),
                routes: gateway_routes(meta, &gw.name),
                // The parser does not extract auth handlers yet.
                auth_handler: None,
                defined_at: span_ref(&mut paths, definitions.gateways.get(&gw.name)),
                service: match &gw.host {
                    GatewayHost::Stock => None,
                    GatewayHost::Service(service) => Some(service.clone()),
                },
                domain: gw.domain.clone().unwrap_or_default(),
                tags: gw.tags.clone(),
                paths: gateway_paths(gw),
                csrf: gw.csrf.as_ref().map(gateway_csrf),
                ..Default::default()
            },
        );
    }

    // Frontends: the file-declared ones plus one per frontend-hosting service
    // (the service's name/root/language, with a `service` host referencing
    // it), so deploy tooling enumerates one map for every web surface.
    for fe in &meta.frontends {
        let root_dir = (!fe.root_dir.is_empty())
            .then(|| paths.intern(&fe.root_dir))
            .flatten();
        r.frontends.insert(
            fe.name.clone(),
            metapb::Frontend {
                name: fe.name.clone(),
                def: Some(metapb::FrontendDef {
                    defined_at: span_ref(&mut paths, definitions.frontends.get(&fe.name)),
                    language: service_lang(fe.lang) as i32,
                    root_dir,
                    env_vars: env_var_usages(
                        index.env_vars.get(&EnvVarOwner::Frontend(fe.name.clone())),
                        &mut paths,
                    ),
                    domain: fe.domain.clone().unwrap_or_default(),
                    tags: fe.tags.clone(),
                    gateways: fe.gateways.clone(),
                    ..Default::default()
                }),
                // A file-declared frontend has no server-side code.
                host: Some(metapb::frontend::Host::Static(metapb::StaticHost {})),
            },
        );
    }
    for svc in &meta.services {
        let Some(section) = &svc.frontend else {
            continue;
        };
        let root_dir = (!svc.root_dir.is_empty())
            .then(|| paths.intern(&svc.root_dir))
            .flatten();
        r.frontends.insert(
            svc.name.clone(),
            metapb::Frontend {
                name: svc.name.clone(),
                // Declared by the `frontend` section of the service's file.
                def: Some(metapb::FrontendDef {
                    defined_at: span_ref(&mut paths, definitions.services.get(&svc.name)),
                    language: service_lang(svc.lang) as i32,
                    root_dir,
                    domain: svc.domain.clone().unwrap_or_default(),
                    tags: svc.tags.clone(),
                    gateways: section.gateways.clone(),
                    ..Default::default()
                }),
                host: Some(metapb::frontend::Host::Service(svc.name.clone())),
            },
        );
    }

    for (i, info) in meta.resources.iter().enumerate() {
        let defined_at = span_ref(&mut paths, definitions.resources.get(i));
        let doc = info.doc.clone();
        let domain = info.domain.clone().unwrap_or_default();
        let tags = info.resource.tags().clone();
        match &info.resource {
            Resource::PubSubTopic(t) => {
                r.pubsub_topics.insert(
                    t.name.clone(),
                    metapb::PubSubTopic {
                        name: t.name.clone(),
                        def: Some(metapb::PubSubTopicDef {
                            defined_at,
                            doc,
                            domain,
                            tags,
                        }),
                        delivery_guarantee: delivery_guarantee(t.delivery_guarantee) as i32,
                        ordered: t.ordered,
                        payload: info
                            .payload_schema
                            .clone()
                            .map(metapb::pub_sub_topic::Payload::Json),
                    },
                );
            }
            Resource::PubSubSubscription(s) => {
                // Validation reports unresolved expressions. Never emit a
                // subscription under an empty topic in partial metadata.
                let Some(topic) = s.topic.clone() else {
                    continue;
                };
                let key = format!("{topic}.{}", s.name);
                // The service a subscription delivers to is the one that
                // declares it, which the usage records as receiving from it.
                let def = metapb::PubSubSubscriptionDef {
                    service_name: index
                        .subscription_owners
                        .get(key.as_str())
                        .map(|&service| service.to_string())
                        .unwrap_or_default(),
                    defined_at,
                    doc,
                    worker: s.worker.clone(),
                    domain,
                    tags,
                };
                r.pubsub_subscriptions.insert(
                    key,
                    metapb::PubSubSubscription {
                        topic,
                        name: s.name.clone(),
                        ack_deadline: ms_to_ns(s.ack_deadline_ms),
                        message_retention: ms_to_ns(s.message_retention_ms),
                        retry_policy: Some(metapb::pub_sub_subscription::RetryPolicy {
                            min_backoff: ms_to_ns(s.min_retry_backoff_ms),
                            max_backoff: ms_to_ns(s.max_retry_backoff_ms),
                            max_attempts: s.max_attempts as i64,
                        }),
                        max_concurrency: s.max_concurrency.map(|c| c as i32),
                        filter: s.filter.as_deref().and_then(filter_proto),
                        def: Some(def),
                    },
                );
            }
            Resource::SqlDatabase(d) => {
                // Record each file of the migrations directory, as metadata
                // assembly listed it, as a `PathRef`, so the runtime can locate
                // and apply them. The bodies are read at migration time, not
                // embedded here.
                let migrations = d
                    .migrations
                    .iter()
                    .map(|m| metapb::DbMigration {
                        file: paths.intern(std::path::PathBuf::from(&m.path)),
                        number: m.number,
                        description: m.description.clone(),
                        is_up: m.is_up,
                        ..Default::default()
                    })
                    .collect();
                let layout = crate::migrations::Layout::from_source(d.migrations_source.as_deref());
                r.sql_databases.insert(
                    d.name.clone(),
                    metapb::SqlDatabase {
                        name: d.name.clone(),
                        def: Some(metapb::SqlDatabaseDef {
                            defined_at,
                            doc,
                            migrations,
                            allow_non_sequential_migrations: layout
                                .is_some_and(crate::migrations::Layout::non_sequential),
                            migrations_dir: d
                                .migrations_dir
                                .as_ref()
                                .and_then(|dir| paths.intern(std::path::PathBuf::from(dir))),
                            domain,
                            tags,
                        }),
                    },
                );
            }
            Resource::ClickHouseDatabase(d) => {
                // As a SQL database's: each migration file as a `PathRef`,
                // always in Encore's layout.
                let migrations = d
                    .migrations
                    .iter()
                    .map(|m| metapb::DbMigration {
                        file: paths.intern(std::path::PathBuf::from(&m.path)),
                        number: m.number,
                        description: m.description.clone(),
                        is_up: m.is_up,
                        ..Default::default()
                    })
                    .collect();
                r.clickhouse_databases.insert(
                    d.name.clone(),
                    metapb::ClickHouseDatabase {
                        name: d.name.clone(),
                        def: Some(metapb::ClickHouseDatabaseDef {
                            defined_at,
                            doc,
                            migrations,
                            migrations_dir: d
                                .migrations_dir
                                .as_ref()
                                .and_then(|dir| paths.intern(std::path::PathBuf::from(dir))),
                            domain,
                            tags,
                        }),
                    },
                );
            }
            Resource::Bucket(b) => {
                r.buckets.insert(
                    b.name.clone(),
                    metapb::Bucket {
                        name: b.name.clone(),
                        def: Some(metapb::BucketDef {
                            defined_at,
                            doc,
                            domain,
                            tags,
                        }),
                        versioned: b.versioned,
                        public: b.public,
                        storage_class: storage_class(b.storage_class) as i32,
                        lifecycle: b.lifecycle.iter().map(lifecycle_rule).collect(),
                        retention_days: b.retention_days,
                        object_retention: b.object_retention,
                    },
                );
            }
            Resource::CronJob(c) => {
                r.cron_jobs.insert(
                    c.name.clone(),
                    metapb::CronJob {
                        name: c.name.clone(),
                        // schedule / title live only inside the def.
                        def: Some(metapb::CronJobDef {
                            defined_at,
                            title: c.title.clone(),
                            doc,
                            schedule: cron_schedule(&c.schedule),
                            target_service: c.service_name.clone().unwrap_or_default(),
                            target_path: c.path.clone(),
                            domain,
                            tags,
                            run_in: (!c.run_in.is_unset()).then_some(metapb::CronJobRunIn {
                                local: c.run_in.local,
                            }),
                        }),
                    },
                );
            }
            Resource::Secret(s) => {
                // A service-scoped secret is keyed by service and name, since two
                // services may each declare one of the same name; a shared secret
                // is keyed by name alone. `service_name` is resolved during
                // metadata assembly and guaranteed present for a service-scoped
                // secret by `validate_secrets`.
                let (key, scope) = match (s.scope, s.service_name.as_deref()) {
                    (crate::ir::SecretScope::Service, Some(service)) => (
                        format!("{service}.{}", s.name),
                        metapb::secret::Scope::Local(metapb::secret::ServiceScope {
                            service: service.to_string(),
                        }),
                    ),
                    (crate::ir::SecretScope::Global, _) => (
                        s.name.clone(),
                        metapb::secret::Scope::Global(metapb::secret::GlobalScope {}),
                    ),
                    _ => (
                        s.name.clone(),
                        metapb::secret::Scope::Shared(metapb::secret::SharedScope {}),
                    ),
                };
                r.secrets.insert(
                    key,
                    metapb::Secret {
                        name: s.name.clone(),
                        def: Some(metapb::SecretDef {
                            defined_at,
                            // The doc comment, else a `description` option.
                            doc: doc.or_else(|| s.description.clone()),
                            domain,
                            tags,
                        }),
                        optional: s.optional,
                        required_in: s.required_in.as_deref().and_then(envset_proto),
                        scope: Some(scope),
                        ..Default::default()
                    },
                );
            }
            Resource::ContextField(f) => {
                r.context_fields.insert(
                    f.name.clone(),
                    metapb::ContextField {
                        name: f.name.clone(),
                        def: Some(metapb::ContextFieldDef {
                            defined_at,
                            doc,
                            domain,
                            tags,
                        }),
                        json_schema: f.json_schema.clone().unwrap_or_default(),
                        pubsub: f.pubsub,
                        trace: f.trace,
                    },
                );
            }
            Resource::Config(c) => {
                let Some((key, scope)) = config_key(c) else {
                    continue;
                };
                r.configs.insert(
                    key,
                    metapb::Config {
                        name: c.name.clone(),
                        def: Some(metapb::ConfigDef {
                            defined_at,
                            doc,
                            domain,
                            tags,
                        }),
                        json_schema: c.json_schema.clone().unwrap_or_default(),
                        scope: Some(scope),
                    },
                );
            }
            Resource::Metric(m) => {
                // Named and keyed by the exported instrument name: a
                // service-scoped metric's is `<service>.<name>`, so two
                // services may each declare one of the same name.
                // `service_name` is guaranteed present for one by
                // `validate_metrics`.
                let scope = match (m.scope, m.service_name.as_deref()) {
                    (MetricScope::Service, Some(service)) => {
                        metapb::metric::Scope::Service(metapb::metric::ServiceScope {
                            service: service.to_string(),
                        })
                    }
                    (MetricScope::Shared, _) => {
                        metapb::metric::Scope::Shared(metapb::metric::SharedScope {})
                    }
                    _ => metapb::metric::Scope::Global(metapb::metric::GlobalScope {}),
                };
                let name = m.exported_name();
                r.metrics.insert(
                    name.clone(),
                    metapb::Metric {
                        name,
                        // The doc comment, else a `description` option.
                        description: doc.or_else(|| m.description.clone()),
                        unit: m.unit.clone(),
                        labels: m
                            .labels
                            .iter()
                            .map(|l| metapb::metric::Label {
                                key: l.key.clone(),
                                description: l.description.clone(),
                            })
                            .collect(),
                        scope: Some(scope),
                        defined_at,
                        kind: Some(metric_kind(&m.kind)),
                        domain,
                        tags,
                    },
                );
            }
            Resource::RedisDatabase(d) => {
                r.redis_databases.insert(
                    d.name.clone(),
                    metapb::RedisDatabase {
                        name: d.name.clone(),
                        def: Some(metapb::RedisDatabaseDef {
                            defined_at,
                            doc,
                            persistent: d.persistent,
                            domain,
                            tags,
                        }),
                    },
                );
            }
        }
    }

    r.unowned_env_vars = env_var_usages(index.env_vars.get(&EnvVarOwner::Unowned), &mut paths);

    // The interned paths and the spec TypeSet belong to the app's repo, which
    // every `PathRef` (and ApiSpec index) in the metadata resolves against.
    let has_type_set = !type_set.openapi.is_empty()
        || !type_set.graphql.is_empty()
        || !type_set.protos.is_empty()
        || !type_set.type_defs.is_empty();
    let repo = metapb::RepoInfo {
        type_set: has_type_set.then_some(type_set),
        source_index: (!paths.is_empty()).then(|| paths.finish()),
    };

    AppProto {
        data: metapb::Data {
            resources: Some(r),
            ..Default::default()
        },
        repo,
    }
}

/// A service's resource usage: the services it depends on, and one record per
/// usage site of each resource it uses, in source order.
fn resource_usage(index: &Index, service: &str, paths: &mut IndexBuilder) -> metapb::ResourceUsage {
    let mut out = metapb::ResourceUsage {
        services: service_usages(index, service, paths),
        frontends: link_usages(index, service, ComponentKind::Frontend, paths)
            .into_iter()
            .map(|(frontend, recorded_at)| metapb::FrontendUsage {
                frontend,
                records: recorded_at
                    .into_iter()
                    .map(|recorded_at| metapb::frontend_usage::Record { recorded_at })
                    .collect(),
            })
            .collect(),
        gateways: link_usages(index, service, ComponentKind::Gateway, paths)
            .into_iter()
            .map(|(gateway, recorded_at)| metapb::GatewayUsage {
                gateway,
                records: recorded_at
                    .into_iter()
                    .map(|recorded_at| metapb::gateway_usage::Record { recorded_at })
                    .collect(),
            })
            .collect(),
        env_vars: env_var_usages(
            index
                .env_vars
                .get(&EnvVarOwner::Service(service.to_string())),
            paths,
        ),
        ..Default::default()
    };

    // Records grouped per resource, the resources in order of first use.
    let mut order: Vec<&crate::ir::ResourceRef> = Vec::new();
    let mut by_resource: HashMap<&crate::ir::ResourceRef, Vec<&UsageRecord>> = HashMap::new();
    let records = index
        .usage
        .get(service)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for &record in records {
        by_resource
            .entry(&record.resource)
            .or_insert_with(|| {
                order.push(&record.resource);
                Vec::new()
            })
            .push(record);
    }

    for resource in order {
        let records = &by_resource[resource];
        let mut at = |record: &UsageRecord| span_ref(paths, Some(&record.location));
        let name = resource.name.clone();
        match resource.kind {
            ResourceKind::SqlDatabase => {
                use metapb::sql_database_usage::{Operation as Op, Record};
                out.sql_databases.push(metapb::SqlDatabaseUsage {
                    database: name,
                    records: records
                        .iter()
                        .map(|r| Record {
                            recorded_at: at(r),
                            operations: r
                                .operations
                                .iter()
                                .filter_map(|op| match op {
                                    Operation::DatabaseRead => Some(Op::ReadAccess as i32),
                                    Operation::DatabaseWrite => Some(Op::WriteAccess as i32),
                                    Operation::DatabaseAdmin => Some(Op::AdminAccess as i32),
                                    _ => None,
                                })
                                .collect(),
                        })
                        .collect(),
                });
            }
            ResourceKind::ClickHouseDatabase => {
                use metapb::click_house_database_usage::{Operation as Op, Record};
                out.clickhouse_databases
                    .push(metapb::ClickHouseDatabaseUsage {
                        database: name,
                        records: records
                            .iter()
                            .map(|r| Record {
                                recorded_at: at(r),
                                operations: r
                                    .operations
                                    .iter()
                                    .filter_map(|op| match op {
                                        Operation::ClickHouseRead => Some(Op::ReadAccess as i32),
                                        Operation::ClickHouseWrite => Some(Op::WriteAccess as i32),
                                        Operation::ClickHouseAdmin => Some(Op::AdminAccess as i32),
                                        _ => None,
                                    })
                                    .collect(),
                            })
                            .collect(),
                    });
            }
            ResourceKind::Bucket => {
                use metapb::bucket_usage::{Operation as Op, Record};
                out.buckets.push(metapb::BucketUsage {
                    bucket: name,
                    records: records
                        .iter()
                        .map(|r| Record {
                            recorded_at: at(r),
                            operations: r
                                .operations
                                .iter()
                                .filter_map(|op| {
                                    Some(match op {
                                        Operation::ListObjects => Op::ListObjects,
                                        Operation::ReadObjectContents => Op::ReadObjectContents,
                                        Operation::WriteObject => Op::WriteObject,
                                        Operation::UpdateObjectMetadata => Op::UpdateObjectMetadata,
                                        Operation::GetObjectMetadata => Op::GetObjectMetadata,
                                        Operation::DeleteObject => Op::DeleteObject,
                                        Operation::WriteObjectIfMatch => Op::WriteObjectIfMatch,
                                        Operation::DeleteObjectIfMatch => Op::DeleteObjectIfMatch,
                                        Operation::GetPublicUrl => Op::GetPublicUrl,
                                        Operation::SignedUploadUrl => Op::SignedUploadUrl,
                                        Operation::SignedDownloadUrl => Op::SignedDownloadUrl,
                                        _ => return None,
                                    } as i32)
                                })
                                .collect(),
                        })
                        .collect(),
                });
            }
            ResourceKind::PubSubTopic => {
                use metapb::pub_sub_topic_usage::{Operation as Op, Record};
                out.pubsub_topics.push(metapb::PubSubTopicUsage {
                    topic: name,
                    records: records
                        .iter()
                        .map(|r| Record {
                            recorded_at: at(r),
                            operations: vec![Op::Publish as i32],
                        })
                        .collect(),
                });
            }
            ResourceKind::PubSubSubscription => {
                use metapb::pub_sub_subscription_usage::{Operation as Op, Record};
                // Named `<topic>.<subscription>`, the metadata's own key.
                let Some((topic, subscription)) = name.split_once('.') else {
                    continue;
                };
                out.pubsub_subscriptions
                    .push(metapb::PubSubSubscriptionUsage {
                        topic: topic.to_string(),
                        subscription: subscription.to_string(),
                        records: records
                            .iter()
                            .map(|r| Record {
                                recorded_at: at(r),
                                operations: vec![Op::Receive as i32],
                            })
                            .collect(),
                    });
            }
            ResourceKind::Secret => {
                use metapb::secret_usage::Record;
                // Keyed as `Resources.secrets` is: the service's own
                // service-scoped secret of that name if it declares one, else
                // the shared one.
                let own = index.service_secrets.contains(&(service, name.as_str()));
                // A global secret is provided to every service: reading it is
                // nothing to grant, so nothing to record.
                if !own && index.global_secrets.contains(name.as_str()) {
                    continue;
                }
                let key = if own {
                    format!("{service}.{name}")
                } else {
                    name
                };
                out.secrets.push(metapb::SecretUsage {
                    secret: key,
                    records: records
                        .iter()
                        .map(|r| Record { recorded_at: at(r) })
                        .collect(),
                });
            }
            ResourceKind::Config => {
                use metapb::config_usage::Record;
                // Keyed as `Resources.configs` is: the service's own config
                // of that name if it declares one, else the shared one.
                let own = index.service_configs.contains(&(service, name.as_str()));
                // A global config is provided to every service: nothing to
                // record.
                if !own && index.global_configs.contains(name.as_str()) {
                    continue;
                }
                let key = if own {
                    format!("{service}.{name}")
                } else {
                    name
                };
                out.configs.push(metapb::ConfigUsage {
                    config: key,
                    records: records
                        .iter()
                        .map(|r| Record { recorded_at: at(r) })
                        .collect(),
                });
            }
            ResourceKind::RedisDatabase => {
                use metapb::redis_database_usage::{Operation as Op, Record};
                out.redis_databases.push(metapb::RedisDatabaseUsage {
                    database: name,
                    records: records
                        .iter()
                        .map(|r| Record {
                            recorded_at: at(r),
                            operations: r
                                .operations
                                .iter()
                                .filter_map(|op| {
                                    Some(match op {
                                        Operation::RedisRead => Op::Read,
                                        Operation::RedisWrite => Op::Write,
                                        Operation::RedisGenericRead => Op::GenericRead,
                                        Operation::RedisGenericWrite => Op::GenericWrite,
                                        Operation::RedisStringRead => Op::StringRead,
                                        Operation::RedisStringWrite => Op::StringWrite,
                                        Operation::RedisBitmapRead => Op::BitmapRead,
                                        Operation::RedisBitmapWrite => Op::BitmapWrite,
                                        Operation::RedisHashRead => Op::HashRead,
                                        Operation::RedisHashWrite => Op::HashWrite,
                                        Operation::RedisListRead => Op::ListRead,
                                        Operation::RedisListWrite => Op::ListWrite,
                                        Operation::RedisSetRead => Op::SetRead,
                                        Operation::RedisSetWrite => Op::SetWrite,
                                        Operation::RedisSortedSetRead => Op::SortedSetRead,
                                        Operation::RedisSortedSetWrite => Op::SortedSetWrite,
                                        Operation::RedisGeoRead => Op::GeoRead,
                                        Operation::RedisGeoWrite => Op::GeoWrite,
                                        Operation::RedisStreamRead => Op::StreamRead,
                                        Operation::RedisStreamWrite => Op::StreamWrite,
                                        Operation::RedisSubscribe => Op::PubsubSubscribe,
                                        Operation::RedisPublish => Op::PubsubPublish,
                                        Operation::RedisHyperLogLogRead => Op::HyperloglogRead,
                                        Operation::RedisHyperLogLogWrite => Op::HyperloglogWrite,
                                        Operation::RedisJsonRead => Op::JsonRead,
                                        Operation::RedisJsonWrite => Op::JsonWrite,
                                        _ => return None,
                                    } as i32)
                                })
                                .collect(),
                        })
                        .collect(),
                });
            }
            ResourceKind::Metric => {
                use metapb::metric_usage::Record;
                // Only a shared metric's recordings are usages: a service's
                // own are its alone, and a global one is everyone's.
                let shared = index.shared_metrics.contains(name.as_str());
                let own = index.service_metrics.contains(&(service, name.as_str()));
                if !shared || own {
                    continue;
                }
                out.metrics.push(metapb::MetricUsage {
                    metric: name,
                    records: records
                        .iter()
                        .map(|r| Record { recorded_at: at(r) })
                        .collect(),
                });
            }
            // No usage record in the metadata.
            ResourceKind::CronJob | ResourceKind::ContextField => {}
        }
    }
    out
}

/// Interns `location` as a span in `paths`; `None` without one.
fn span_ref(paths: &mut IndexBuilder, location: Option<&SourceLocation>) -> Option<SpanRef> {
    let l = location?;
    paths.intern_span(
        &l.path,
        encore_lib::source_index::Span {
            line_start: l.line_start,
            column_start: l.column_start,
            line_end: l.line_end,
            column_end: l.column_end,
        },
    )
}

/// What the conversion looks up by name, indexed once, so that converting an
/// app takes time in proportion to its size rather than to the product of
/// its services, resources and usage records.
struct Index<'a> {
    /// The services by name.
    services: HashMap<&'a str, &'a Service>,
    /// Each service's usage records, in source order.
    usage: HashMap<&'a str, Vec<&'a UsageRecord>>,
    /// The services each service names, in its config and code.
    service_refs: HashMap<&'a str, Vec<&'a ServiceRefRecord>>,
    /// The environment variables read, by whose code reads them, in source
    /// order.
    env_vars: HashMap<EnvVarOwner, Vec<&'a EnvVarRecord>>,
    /// The service each subscription is delivered to, keyed
    /// `<topic>.<subscription>`: the one that declares it, which the usage
    /// records as receiving from it.
    subscription_owners: HashMap<&'a str, &'a str>,
    /// Service-scoped secrets, as `(service, name)`.
    service_secrets: HashSet<(&'a str, &'a str)>,
    /// The names of global secrets.
    global_secrets: HashSet<&'a str>,
    /// Service-scoped metrics, as `(service, name)`.
    service_metrics: HashSet<(&'a str, &'a str)>,
    /// The names of shared metrics.
    shared_metrics: HashSet<&'a str>,
    /// Service-scoped configs, as `(service, name)`.
    service_configs: HashSet<(&'a str, &'a str)>,
    /// The names of global configs.
    global_configs: HashSet<&'a str>,
}

impl<'a> Index<'a> {
    fn new(
        meta: &'a AppMetadata,
        usage: &'a [UsageRecord],
        service_refs: &'a [ServiceRefRecord],
        env_vars: &'a [EnvVarRecord],
    ) -> Self {
        let mut index = Index {
            services: meta.services.iter().map(|s| (s.name.as_str(), s)).collect(),
            usage: HashMap::new(),
            service_refs: HashMap::new(),
            env_vars: HashMap::new(),
            subscription_owners: HashMap::new(),
            service_secrets: HashSet::new(),
            global_secrets: HashSet::new(),
            service_metrics: HashSet::new(),
            shared_metrics: HashSet::new(),
            service_configs: HashSet::new(),
            global_configs: HashSet::new(),
        };
        for record in env_vars {
            index
                .env_vars
                .entry(record.owner.clone())
                .or_default()
                .push(record);
        }
        for service_ref in service_refs {
            index
                .service_refs
                .entry(service_ref.service.as_str())
                .or_default()
                .push(service_ref);
        }
        for record in usage {
            index
                .usage
                .entry(record.service.as_str())
                .or_default()
                .push(record);
            if record.resource.kind == ResourceKind::PubSubSubscription {
                index
                    .subscription_owners
                    .entry(record.resource.name.as_str())
                    .or_insert(record.service.as_str());
            }
        }
        for info in &meta.resources {
            match &info.resource {
                Resource::Secret(s) => match (s.scope, s.service_name.as_deref()) {
                    (SecretScope::Service, Some(service)) => {
                        index.service_secrets.insert((service, s.name.as_str()));
                    }
                    (SecretScope::Global, _) => {
                        index.global_secrets.insert(s.name.as_str());
                    }
                    _ => {}
                },
                Resource::Config(c) => match (c.scope, c.service_name.as_deref()) {
                    (ConfigScope::Service, Some(service)) => {
                        index.service_configs.insert((service, c.name.as_str()));
                    }
                    (ConfigScope::Global, _) => {
                        index.global_configs.insert(c.name.as_str());
                    }
                    _ => {}
                },
                Resource::Metric(m) => match (m.scope, m.service_name.as_deref()) {
                    (MetricScope::Service, Some(service)) => {
                        index.service_metrics.insert((service, m.name.as_str()));
                    }
                    (MetricScope::Shared, _) => {
                        index.shared_metrics.insert(m.name.as_str());
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        index
    }
}

/// What `gateway` exposes: its route table, so the metadata records exactly
/// what the gateway routes.
/// The CORS policy of the gateway `gateway`: the one it declares, or the
/// default one for a gateway that declares none, with the headers of the
/// endpoints `apis` expose on it, as the policy says to add them. One whose
/// CORS is off says so, and nothing else.
fn gateway_cors(gw: &crate::ir::Gateway, apis: &[crate::ir::ServiceApi]) -> metapb::GatewayCors {
    let gateway = gw.name.as_str();
    let default = crate::ir::GatewayCors::default();
    let c = match gw.cors.as_ref() {
        Some(crate::ir::Cors::Off) => {
            return metapb::GatewayCors {
                disabled: true,
                ..Default::default()
            };
        }
        Some(crate::ir::Cors::On(policy)) => policy,
        None => &default,
    };
    let endpoints = crate::cors_headers::endpoint_headers(apis, gateway);
    metapb::GatewayCors {
        disabled: false,
        // Never set: the gateway logs its CORS decisions at the level its
        // log filter says (`encore_gateway::cors`).
        debug: false,
        allow_headers: c.allow_headers.clone(),
        expose_headers: c.expose_headers.clone(),
        allow_origins_without_credentials: c
            .allow_origins_without_credentials
            .clone()
            .unwrap_or_default(),
        allow_origins_with_credentials: c.allow_origins_with_credentials.clone(),
        static_allowed_headers: match c.auto_allow_headers {
            true => endpoints.request.into_iter().collect(),
            false => Vec::new(),
        },
        static_exposed_headers: match c.auto_expose_headers {
            true => endpoints.response.into_iter().collect(),
            false => Vec::new(),
        },
        // `unsafe_allow_all_origins_with_credentials` is never set now
        // (gateway ADR 0006).
        ..Default::default()
    }
}

fn gateway_csrf(csrf: &crate::ir::Csrf) -> metapb::GatewayCsrf {
    match csrf {
        crate::ir::Csrf::Off => metapb::GatewayCsrf {
            disabled: true,
            ..Default::default()
        },
        crate::ir::Csrf::On(settings) => metapb::GatewayCsrf {
            disabled: false,
            trusted_origins: settings.trusted_origins.clone(),
            insecure_bypass_patterns: settings.insecure_bypass_patterns.clone(),
        },
    }
}

fn gateway_paths(gw: &crate::ir::Gateway) -> Option<metapb::GatewayPaths> {
    let paths = gw.paths?;
    let action = |a: crate::ir::PathAction| match a {
        crate::ir::PathAction::Reject => metapb::gateway_paths::Action::Reject as i32,
        crate::ir::PathAction::Normalize => metapb::gateway_paths::Action::Normalize as i32,
    };
    Some(metapb::GatewayPaths {
        encoded_slashes: action(paths.encoded_slashes),
        duplicate_slashes: action(paths.duplicate_slashes),
    })
}

fn gateway_routes(meta: &crate::queries::AppMetadata, gateway: &str) -> Vec<metapb::GatewayRoute> {
    meta.routes_of(gateway)
        .map(|r| metapb::GatewayRoute {
            path: r.src.clone(),
            methods: r.methods.clone(),
            service: r.service.clone(),
            service_path: if r.dst == r.src {
                String::new()
            } else {
                r.dst.clone()
            },
        })
        .collect()
}

/// The services `service` depends on, one entry per service: a record at
/// each place it names one — its config, for a client of each of its
/// `clients` (located at the config, which has no finer span), then its
/// code, for each base URL it looks up.
fn service_usages(
    index: &Index,
    service: &str,
    paths: &mut IndexBuilder,
) -> Vec<metapb::ServiceUsage> {
    use metapb::service_usage::{Operation, Record, operation};

    let mut refs: Vec<&ServiceRefRecord> = index
        .service_refs
        .get(service)
        .into_iter()
        .flatten()
        .filter(|r| r.kind == ComponentKind::Service)
        .copied()
        .collect();
    refs.sort_by_key(|r| r.operation);
    let mut out: Vec<metapb::ServiceUsage> = Vec::new();
    for service_ref in refs {
        let op = match service_ref.operation {
            ServiceOperation::Client => operation::Type::ServiceClient(operation::ServiceClient {}),
            ServiceOperation::BaseUrl => operation::Type::BaseUrl(operation::BaseUrl {}),
        };
        let record = Record {
            recorded_at: span_ref(paths, Some(&service_ref.location)),
            operations: vec![Operation { r#type: Some(op) }],
        };
        match out.iter_mut().find(|u| u.service == service_ref.target) {
            Some(usage) => usage.records.push(record),
            None => out.push(metapb::ServiceUsage {
                service: service_ref.target.clone(),
                records: vec![record],
            }),
        }
    }
    out
}

/// The frontends or gateways (`kind`) whose URL `service` looks up, each with
/// where it does, in order of first lookup.
fn link_usages(
    index: &Index,
    service: &str,
    kind: ComponentKind,
    paths: &mut IndexBuilder,
) -> Vec<(String, Vec<Option<SpanRef>>)> {
    let mut out: Vec<(String, Vec<Option<SpanRef>>)> = Vec::new();
    let refs = index.service_refs.get(service).into_iter().flatten();
    for r in refs.filter(|r| r.kind == kind) {
        let at = span_ref(paths, Some(&r.location));
        match out.iter_mut().find(|(name, _)| *name == r.target) {
            Some((_, records)) => records.push(at),
            None => out.push((r.target.clone(), vec![at])),
        }
    }
    out
}

/// The variables the `.env` files of `service` set, or the app root's for
/// `None`, each with the line that set it.
fn dotenv(
    meta: &AppMetadata,
    definitions: &Definitions,
    service: Option<&str>,
    paths: &mut IndexBuilder,
) -> Vec<metapb::DotEnvVar> {
    meta.dotenv
        .iter()
        .enumerate()
        .filter(|(_, var)| var.service.as_deref() == service)
        .map(|(i, var)| {
            let (value, template) = var.value.to_meta();
            metapb::DotEnvVar {
                name: var.name.clone(),
                value,
                defined_at: span_ref(paths, definitions.dotenv.get(i)),
                template,
            }
        })
        .collect()
}

/// One owner's environment variable reads: an entry per variable, in order
/// of first read, with a record at each read.
fn env_var_usages(
    records: Option<&Vec<&EnvVarRecord>>,
    paths: &mut IndexBuilder,
) -> Vec<metapb::EnvVarUsage> {
    let mut out: Vec<metapb::EnvVarUsage> = Vec::new();
    for record in records.map(Vec::as_slice).unwrap_or_default() {
        let at = metapb::env_var_usage::Record {
            recorded_at: span_ref(paths, Some(&record.location)),
            at_build: record.at_build,
        };
        match out.iter_mut().find(|u| u.name == record.name) {
            Some(usage) => usage.records.push(at),
            None => out.push(metapb::EnvVarUsage {
                name: record.name.clone(),
                records: vec![at],
            }),
        }
    }
    out
}

/// Converts one service's parsed specs into its `ApiSpec` records (one per
/// config entry, config order — a failed entry keeps its position as an empty
/// record so indices stay aligned), pushing spec content into the repo
/// `TypeSet`. `endpoint_locations` are where the service's framework
/// endpoints are declared, by name.
fn service_api_to_proto(
    api: &crate::ir::ServiceApi,
    entries: &[ApiEntry],
    type_set: &mut apipb::TypeSet,
    paths: &mut IndexBuilder,
    endpoint_locations: Option<&std::collections::BTreeMap<String, SourceLocation>>,
) -> Vec<apipb::ApiSpec> {
    use apipb::api_spec::Spec;

    let mut api_specs = Vec::with_capacity(api.specs.len());
    for (i, spec) in api.specs.iter().enumerate() {
        let record = match &spec.content {
            Some(SpecContent::Encore(framework)) => {
                let mut defined_at =
                    |name: &str| span_ref(paths, endpoint_locations.and_then(|l| l.get(name)));
                Some(Spec::Encore(crate::encore_api_proto::encore_api(
                    framework,
                    &mut type_set.type_defs,
                    &mut defined_at,
                )))
            }
            Some(SpecContent::OpenApi { json, file }) => {
                let index = type_set.openapi.len() as u32;
                type_set.openapi.push(apipb::OpenApiSpec {
                    spec: json.clone(),
                    file: paths.intern(file),
                });
                Some(Spec::Openapi(apipb::OpenApiApi { index }))
            }
            Some(SpecContent::GraphQl { sdl, file }) => {
                let index = type_set.graphql.len() as u32;
                type_set.graphql.push(apipb::GraphQlSchema {
                    schema: sdl.clone(),
                    file: paths.intern(file),
                });
                // Mount path and endpoint name live on the declaration, not
                // the schema content; they come from the config entry.
                let (path, name, sensitive) = match entries.get(i) {
                    Some(ApiEntry::GraphQl(e)) => (e.path.clone(), e.name.clone(), e.sensitive),
                    _ => Default::default(),
                };
                Some(Spec::Graphql(apipb::GraphQlApi {
                    index,
                    path,
                    name,
                    sensitive,
                }))
            }
            Some(SpecContent::Grpc {
                descriptor_set,
                root_dir,
                services,
            }) => {
                let index = type_set.protos.len() as u32;
                type_set.protos.push(apipb::ProtoDescriptors {
                    files: Some(EncodedDescriptorSet(
                        crate::apispec::grpc::without_source_info(descriptor_set),
                    )),
                    root_dir: paths.intern(root_dir),
                });
                Some(Spec::Grpc(apipb::GrpcApi {
                    index,
                    services: services.clone(),
                }))
            }
            None => match entries.get(i) {
                // A passthrough has no document; the declaration is all
                // there is.
                Some(ApiEntry::Http(e)) => Some(Spec::Http(apipb::HttpApi {
                    prefix: e.prefix.clone(),
                    methods: e.methods.clone(),
                    name: e.name.clone(),
                    sensitive: e.sensitive,
                })),
                // Missing or unparseable spec: keep the entry's position
                // (indices are the declaration identity) with nothing set.
                _ => None,
            },
        };
        api_specs.push(apipb::ApiSpec { spec: record });
    }
    api_specs
}

/// A service's Worker, as the proto describes it: no entrypoint or command,
/// which only the CLI reads.
fn worker(w: &crate::ir::Worker) -> metapb::Worker {
    metapb::Worker {
        name: w.name.clone(),
        doc: w.doc.clone(),
        instances: match w.instances {
            crate::ir::WorkerInstances::Any => metapb::worker::Instances::Any,
            crate::ir::WorkerInstances::One => metapb::worker::Instances::One,
        } as i32,
        shutdown_timeout: w
            .shutdown_timeout_ms
            .map(|ms| (ms as i64).saturating_mul(1_000_000)),
    }
}

fn service_lang(lang: ServiceLang) -> metapb::Lang {
    match lang {
        ServiceLang::TypeScript => metapb::Lang::Typescript,
        ServiceLang::Go => metapb::Lang::Go,
        ServiceLang::Rust => metapb::Lang::Rust,
        ServiceLang::Python => metapb::Lang::Python,
    }
}

fn storage_class(class: StorageClass) -> metapb::bucket::StorageClass {
    match class {
        StorageClass::Standard => metapb::bucket::StorageClass::Standard,
        StorageClass::Infrequent => metapb::bucket::StorageClass::Infrequent,
        StorageClass::Cold => metapb::bucket::StorageClass::Cold,
        StorageClass::Auto => metapb::bucket::StorageClass::Auto,
    }
}

fn lifecycle_rule(rule: &LifecycleRule) -> metapb::bucket::LifecycleRule {
    metapb::bucket::LifecycleRule {
        prefix: rule.prefix.clone(),
        move_to_infrequent_after_days: rule.move_to_infrequent_after_days,
        move_to_cold_after_days: rule.move_to_cold_after_days,
        delete_after_days: rule.delete_after_days,
        delete_noncurrent_after_days: rule.delete_noncurrent_after_days,
        keep_noncurrent_versions: rule.keep_noncurrent_versions,
    }
}

fn delivery_guarantee(g: DeliveryGuarantee) -> metapb::pub_sub_topic::DeliveryGuarantee {
    match g {
        DeliveryGuarantee::AtLeastOnce => metapb::pub_sub_topic::DeliveryGuarantee::AtLeastOnce,
        DeliveryGuarantee::ExactlyOnce => metapb::pub_sub_topic::DeliveryGuarantee::ExactlyOnce,
    }
}

/// Map the parser's metric kinds onto the proto's. Group-ness is not a kind:
/// a group is a metric with `labels`.
fn metric_kind(kind: &MetricKind) -> metapb::metric::Kind {
    use metapb::metric::{self as pb, Kind as Pb};
    match kind {
        MetricKind::Counter => Pb::Counter(pb::Counter {}),
        MetricKind::UpDownCounter => Pb::UpDownCounter(pb::UpDownCounter {}),
        MetricKind::Histogram { buckets } => Pb::Histogram(pb::Histogram {
            buckets: buckets.clone(),
        }),
        MetricKind::Gauge => Pb::Gauge(pb::Gauge {}),
    }
}

/// Format a cron schedule the way the meta v2 `CronJobDef.schedule` string
/// expects — matching the legacy parser (`v2/parser/infra/crons/cron.go`):
/// `"every:<minutes>"` or `"schedule:<expr>"`.
fn cron_schedule(s: &CronJobSchedule) -> String {
    match s {
        CronJobSchedule::Every { minutes } => format!("every:{minutes}"),
        CronJobSchedule::Cron { expr } => format!("schedule:{expr}"),
    }
}

/// A subscription's filter, as written, as the metadata has it: `None` if it
/// does not parse, which the frontend has reported.
pub fn filter_proto(source: &str) -> Option<metapb::PubSubFilter> {
    use encore_pubsub_filter::{Condition, Expr, Filter};
    use metapb::pub_sub_filter as pb;

    fn expr(e: &Expr) -> pb::Expr {
        let exprs = |es: &[Expr]| es.iter().map(expr).collect();
        let expr = match e {
            Expr::AllOf(es) => pb::expr::Expr::AllOf(pb::AllOf { exprs: exprs(es) }),
            Expr::AnyOf(es) => pb::expr::Expr::AnyOf(pb::AnyOf { exprs: exprs(es) }),
            Expr::Test(t) => pb::expr::Expr::Test(pb::Test {
                attribute: t.attribute.clone(),
                negated: t.negated,
                condition: Some(match &t.condition {
                    Condition::Present => pb::test::Condition::Present(()),
                    Condition::In(values) => pb::test::Condition::Values(pb::Values {
                        values: values.clone(),
                    }),
                    Condition::HasPrefix(prefix) => pb::test::Condition::Prefix(prefix.clone()),
                }),
            }),
        };
        pb::Expr { expr: Some(expr) }
    }

    let filter = Filter::parse(source).ok()?;
    Some(metapb::PubSubFilter {
        source: source.to_string(),
        expr: Some(expr(filter.expr())),
    })
}

/// An environment set expression, as written, as the metadata has it: `None`
/// if it does not parse, which the frontend has reported.
pub fn envset_proto(source: &str) -> Option<metapb::EnvSet> {
    use encore_envset::{CloudProvider, EnvSet, EnvType, Expr};
    use metapb::env_set as pb;

    fn expr(e: &Expr) -> pb::Expr {
        let exprs = |es: &[Expr]| es.iter().map(expr).collect();
        let kind = match e {
            Expr::All => pb::expr::Expr::All(()),
            Expr::None => pb::expr::Expr::None(()),
            Expr::Union(es) => pb::expr::Expr::Union(pb::List { exprs: exprs(es) }),
            Expr::Intersect(es) => pb::expr::Expr::Intersect(pb::List { exprs: exprs(es) }),
            Expr::Diff(l, r) => pb::expr::Expr::Diff(Box::new(pb::Diff {
                left: Some(Box::new(expr(l))),
                right: Some(Box::new(expr(r))),
            })),
            Expr::Complement(inner) => pb::expr::Expr::Complement(Box::new(expr(inner))),
            Expr::Type(t) => pb::expr::Expr::Type(match t {
                EnvType::Production => pb::EnvType::Production as i32,
                EnvType::Development => pb::EnvType::Development as i32,
                EnvType::Preview => pb::EnvType::Preview as i32,
                EnvType::Local => pb::EnvType::Local as i32,
                EnvType::Test => pb::EnvType::Test as i32,
            }),
            Expr::Name(n) => pb::expr::Expr::Name(n.clone()),
            Expr::NameGlob(g) => pb::expr::Expr::NameGlob(g.clone()),
            Expr::Cloud(c) => pb::expr::Expr::Cloud(match c {
                CloudProvider::Aws => pb::CloudProvider::Aws as i32,
                CloudProvider::Gcp => pb::CloudProvider::Gcp as i32,
                CloudProvider::Azure => pb::CloudProvider::Azure as i32,
                CloudProvider::Encore => pb::CloudProvider::Encore as i32,
                CloudProvider::Local => pb::CloudProvider::Local as i32,
            }),
            Expr::Region(r) => pb::expr::Expr::Region(r.clone()),
            Expr::RegionGlob(g) => pb::expr::Expr::RegionGlob(g.clone()),
        };
        pb::Expr { expr: Some(kind) }
    }

    let parsed = EnvSet::parse(source).ok()?;
    Some(metapb::EnvSet {
        source: source.to_string(),
        expr: Some(expr(parsed.expr())),
    })
}

/// The environment set whose tree the metadata holds, as [`envset_proto`] made
/// it: `None` if the tree is missing a part.
pub fn envset_from_proto(env_set: &metapb::EnvSet) -> Option<encore_envset::EnvSet> {
    use encore_envset::{CloudProvider, EnvSet, EnvType, Expr};
    use metapb::env_set as pb;

    fn expr(e: &pb::Expr) -> Option<Expr> {
        let exprs = |es: &[pb::Expr]| es.iter().map(expr).collect::<Option<Vec<_>>>();
        Some(match e.expr.as_ref()? {
            pb::expr::Expr::All(()) => Expr::All,
            pb::expr::Expr::None(()) => Expr::None,
            pb::expr::Expr::Union(list) => Expr::Union(exprs(&list.exprs)?),
            pb::expr::Expr::Intersect(list) => Expr::Intersect(exprs(&list.exprs)?),
            pb::expr::Expr::Diff(diff) => Expr::Diff(
                Box::new(expr(diff.left.as_deref()?)?),
                Box::new(expr(diff.right.as_deref()?)?),
            ),
            pb::expr::Expr::Complement(inner) => Expr::Complement(Box::new(expr(inner)?)),
            pb::expr::Expr::Type(t) => Expr::Type(match pb::EnvType::try_from(*t).ok()? {
                pb::EnvType::Production => EnvType::Production,
                pb::EnvType::Development => EnvType::Development,
                pb::EnvType::Preview => EnvType::Preview,
                pb::EnvType::Local => EnvType::Local,
                pb::EnvType::Test => EnvType::Test,
                pb::EnvType::Unspecified => return None,
            }),
            pb::expr::Expr::Name(n) => Expr::Name(n.clone()),
            pb::expr::Expr::NameGlob(g) => Expr::NameGlob(g.clone()),
            pb::expr::Expr::Cloud(c) => {
                Expr::Cloud(match pb::CloudProvider::try_from(*c).ok()? {
                    pb::CloudProvider::Aws => CloudProvider::Aws,
                    pb::CloudProvider::Gcp => CloudProvider::Gcp,
                    pb::CloudProvider::Azure => CloudProvider::Azure,
                    pb::CloudProvider::Encore => CloudProvider::Encore,
                    pb::CloudProvider::Local => CloudProvider::Local,
                    pb::CloudProvider::Unspecified => return None,
                })
            }
            pb::expr::Expr::Region(r) => Expr::Region(r.clone()),
            pb::expr::Expr::RegionGlob(g) => Expr::RegionGlob(g.clone()),
        })
    }

    let parsed = expr(env_set.expr.as_ref()?)?;
    Some(EnvSet::from_expr(env_set.source.clone(), parsed))
}

/// The filter whose tree the metadata holds, as [`filter_proto`] made it:
/// `None` if the tree is missing a part. Evaluating a filter takes this, not
/// its source, which may be in a syntax filters are no longer written in.
pub fn filter_from_proto(filter: &metapb::PubSubFilter) -> Option<encore_pubsub_filter::Filter> {
    use encore_pubsub_filter::{Condition, Expr, Filter, Test};
    use metapb::pub_sub_filter as pb;

    fn expr(e: &pb::Expr) -> Option<Expr> {
        let exprs = |es: &[pb::Expr]| es.iter().map(expr).collect::<Option<Vec<_>>>();
        Some(match e.expr.as_ref()? {
            pb::expr::Expr::AllOf(all) => Expr::AllOf(exprs(&all.exprs)?),
            pb::expr::Expr::AnyOf(any) => Expr::AnyOf(exprs(&any.exprs)?),
            pb::expr::Expr::Test(t) => Expr::Test(Test {
                attribute: t.attribute.clone(),
                negated: t.negated,
                condition: match t.condition.as_ref()? {
                    pb::test::Condition::Present(()) => Condition::Present,
                    pb::test::Condition::Values(v) => Condition::In(v.values.clone()),
                    pb::test::Condition::Prefix(p) => Condition::HasPrefix(p.clone()),
                },
            }),
        })
    }

    expr(filter.expr.as_ref()?).map(Filter::from_expr)
}

/// The parser stores durations in milliseconds; the proto fields are nanoseconds.
fn ms_to_ns(ms: u64) -> i64 {
    (ms as i64).saturating_mul(1_000_000)
}

/// A config's key in `Resources.configs`, and its scope: keyed as a secret is,
/// by service and name for a service's own. `None` for a service-scoped config
/// outside any service, which validation reports.
fn config_key(c: &crate::ir::Config) -> Option<(String, metapb::config::Scope)> {
    Some(match (c.scope, c.service_name.as_deref()) {
        (ConfigScope::Service, Some(service)) => (
            format!("{service}.{}", c.name),
            metapb::config::Scope::Local(metapb::config::ServiceScope {
                service: service.to_string(),
            }),
        ),
        (ConfigScope::Service, None) => return None,
        (ConfigScope::Shared, _) => (
            c.name.clone(),
            metapb::config::Scope::Shared(metapb::config::SharedScope {}),
        ),
        (ConfigScope::Global, _) => (
            c.name.clone(),
            metapb::config::Scope::Global(metapb::config::GlobalScope {}),
        ),
    })
}
