//! Judging the app by its policies: the policy model (`encore.policy.v1`)
//! built from the app's metadata, its policies evaluated against it by
//! `encore_policy`, and what they find reported beside the parse (see
//! [`policy_report`]), never as its diagnostics.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use encore_lib::policypb;
use encore_policy::eval::{ScopedPolicy, SubjectRef, evaluate, subject_id};

use crate::db::Db;
use crate::ir::{
    ApiEntry, ConfigScope, CronJobSchedule, EndpointEncoding, GatewayHost, MetricScope, Operation,
    PolicyEffect, PolicyFinding, PolicyFindingKind, PolicyRelated, PolicyReport, Resource,
    ResourceKind, ResourceRef, SecretScope, ServiceLang, SourceLocation, SourceRange, StorageClass,
};
use crate::queries::{
    Workspace, app_manifest, app_manifest_file, app_metadata, file_index, policy_files,
    positioned_policy_declarations, service_file_range,
};

/// What the app's policies make of it: each problem of a policy that can't
/// be read, then each policy a subject breaks, at the subject, in policy
/// order. Never diagnostics: policies don't fail the parse.
#[salsa::tracked(returns(ref))]
pub fn policy_report(db: &dyn Db, ws: Workspace) -> PolicyReport {
    let mut findings = Vec::new();
    for (file, domain) in policy_files(db, ws) {
        for (message, at) in &positioned_policy_declarations(db, file).problems {
            findings.push(PolicyFinding {
                kind: PolicyFindingKind::Invalid,
                policy: None,
                domain: domain.clone(),
                effect: PolicyEffect::Deny,
                subject: None,
                message: message.clone(),
                range: Some(*at),
                label: None,
                policy_range: None,
                related: Vec::new(),
            });
        }
    }
    let metadata = app_metadata(db, ws);
    if !metadata.policies.is_empty() {
        let model = build(db, ws);
        let ranges = crate::queries::app_policy_ranges(db, ws);
        let violations = judge(&model, &metadata.policies);
        let sources = if violations.iter().any(|v| !v.reasons.is_empty()) {
            crate::policy_sources::sources(
                db,
                ws,
                &model,
                &metadata,
                crate::usage::usage_records(db, ws),
                crate::usage::service_ref_records(db, ws),
            )
        } else {
            Default::default()
        };
        let files = crate::queries::files_by_id(db, ws);
        let text = |file_id: u32| files.get(&file_id).map(|f| f.text(db).as_str());
        for violation in violations {
            let declared = &metadata.policies[violation.policy];
            let place = ranges.get(violation.policy);
            let (mut related, site) = related(&violation.reasons, &sources, place, &text);
            let subject_at = model.anchors.get(&violation.subject).copied().flatten();
            let (range, label) = match (site, subject_at) {
                (Some((at, label)), _) => (Some(at), Some(label)),
                // No use in code decided it: the subject, as precisely as a
                // note in it says, which then says it there.
                (None, Some(subject)) => {
                    let inside = related.iter().position(|r| {
                        r.label.is_none()
                            && r.range.is_some_and(|r| {
                                r.file_id == subject.file_id
                                    && r.lo >= subject.lo
                                    && r.hi <= subject.hi
                            })
                    });
                    match inside {
                        Some(i) => {
                            let note = related.remove(i);
                            (note.range, Some(note.message))
                        }
                        None => (
                            Some(
                                crate::policy_sources::narrow(db, files, subject, &["name"])
                                    .unwrap_or(subject),
                            ),
                            None,
                        ),
                    }
                }
                (None, None) => (None, None),
            };
            findings.push(PolicyFinding {
                kind: PolicyFindingKind::Violation,
                policy: Some(declared.name.clone()),
                domain: declared.domain.clone(),
                effect: declared.effect,
                subject: Some(subject_id(&model.app, &violation.subject)),
                message: violation.message,
                // The use in code that decided it, if a reason traces to
                // one: the most specific place. Else the subject.
                range,
                label,
                policy_range: place.map(|p| p.at),
                related,
            });
        }
    }
    PolicyReport {
        findings,
        policies: metadata.policies.len() as u32,
    }
}

/// A violation's reasons as notes: first each part of the policy's
/// `require` that decided it, underlined where `place` has it written with
/// what it was, then where in the code or config each comes from. And the
/// first use in code the reasons trace to, with what it does there: what
/// the violation is reported at.
///
/// Why the policy's `match` holds is no note: a violation says it does. Its
/// reasons only find that use, when `require`'s trace to none: the write a
/// "who may write PCI data" policy matched on.
fn related<'a>(
    reasons: &[encore_policy::eval::Reason],
    sources: &crate::policy_sources::Sources,
    place: Option<&crate::queries::PolicyPlace>,
    text: &dyn Fn(u32) -> Option<&'a str>,
) -> (Vec<PolicyRelated>, Option<(SourceRange, String)>) {
    use encore_policy::eval::Side;
    let mut parts = Vec::new();
    let mut origins: Vec<(&encore_policy::eval::Reason, &crate::policy_sources::Origin)> =
        Vec::new();
    for reason in reasons {
        let found = reason
            .source
            .as_ref()
            .map(|s| sources.lookup(&s.entity, &s.field))
            .unwrap_or_default();
        origins.extend(found.iter().take(3).map(|o| (reason, o)));
        if reason.side == Side::Applies {
            continue;
        }
        let message = format!("`{}` is {}", reason.path, reason.value);
        let string_at = place.map(|p| p.require);
        // The characters that read it, in the file.
        let written = string_at.and_then(|at| {
            let (lo, hi) =
                encore_policy::written_range(text(at.file_id)?, (at.lo, at.hi), reason.span?)?;
            let code = text(at.file_id)?.get(lo as usize..hi as usize)?;
            Some((SourceRange::new(at.file_id, lo, hi), code))
        });
        parts.push(match written {
            Some((range, code)) => PolicyRelated {
                // Under `self.access`, its value is enough; under `op`,
                // which element of what it is isn't.
                label: Some(if code == reason.path {
                    reason.value.clone()
                } else {
                    format!("`{}` is {}", reason.path, reason.value)
                }),
                message,
                range: Some(range),
            },
            None => PolicyRelated {
                message,
                label: None,
                range: string_at,
            },
        });
    }

    let site = origins
        .iter()
        .filter(|(_, o)| o.site)
        .min_by_key(|(r, _)| r.side != Side::Breaks)
        .map(|(_, o)| (o.range, o.label.clone()));
    let mut related = parts;
    for (reason, origin) in origins {
        if reason.side == Side::Applies {
            continue;
        }
        let primary = site.as_ref().is_some_and(|(at, _)| *at == origin.range);
        let seen = related
            .iter()
            .any(|r| r.range == Some(origin.range) && r.message == origin.label);
        if !primary && !seen {
            related.push(PolicyRelated {
                message: origin.label.clone(),
                label: None,
                range: Some(origin.range),
            });
        }
    }
    (related, site)
}

/// Every policy a subject of `model` breaks.
fn judge(model: &Model, declared: &[crate::ir::Policy]) -> Vec<encore_policy::eval::Violation> {
    let policies: Vec<encore_policy::Policy> = declared.iter().map(as_checked).collect();
    let scoped: Vec<ScopedPolicy> = policies
        .iter()
        .zip(declared)
        .map(|(policy, declared)| ScopedPolicy {
            policy,
            domain: declared.domain.as_deref().unwrap_or(""),
        })
        .collect();
    evaluate(&model.app, &scoped)
}

/// The app's policies, each with where it is declared and how many subjects
/// break it: what `encore policy list` lists.
pub fn list(db: &dyn Db, ws: Workspace) -> Vec<(crate::ir::Policy, Option<SourceLocation>, u32)> {
    let metadata = app_metadata(db, ws);
    if metadata.policies.is_empty() {
        return Vec::new();
    }
    let model = build(db, ws);
    let mut broken = vec![0u32; metadata.policies.len()];
    for violation in judge(&model, &metadata.policies) {
        broken[violation.policy] += 1;
    }
    let ranges = crate::queries::app_policy_ranges(db, ws);
    let files = crate::queries::files_by_id(db, ws);
    metadata
        .policies
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let at = ranges.get(i).and_then(|r| {
                let file = *files.get(&r.at.file_id)?;
                Some(crate::usage::location(db, file, r.at))
            });
            (p.clone(), at, broken[i])
        })
        .collect()
}

/// Checks and evaluates one expression as a policy's would be, for the
/// subject `subject` names, if any, in the domain `domain`: what
/// `encore policy eval` shows.
pub fn eval(
    db: &dyn Db,
    ws: Workspace,
    expression: &str,
    subject: Option<&str>,
    domain: &str,
) -> Result<encore_policy::eval::Evaluated, String> {
    let model = build(db, ws);
    encore_policy::eval::eval_expression(&model.app, expression, subject, domain)
}

/// The checked policy an [`ir::Policy`](crate::ir::Policy) was read as.
fn as_checked(p: &crate::ir::Policy) -> encore_policy::Policy {
    encore_policy::Policy {
        name: p.name.clone(),
        subjects: p
            .subjects
            .iter()
            .filter_map(|s| encore_policy::Subject::named(s))
            .collect(),
        matches: p.matches.clone(),
        require: p.require.clone(),
        effect: match p.effect {
            PolicyEffect::Deny => encore_policy::Effect::Deny,
            PolicyEffect::Warn => encore_policy::Effect::Warn,
        },
        message: p.message.clone(),
        at: (0, 0),
        matches_at: None,
        require_at: (0, 0),
    }
}

/// The policy model of an app, and where each of its subjects is in the
/// source: what a violation is reported at.
pub struct Model {
    pub app: policypb::App,
    pub anchors: HashMap<SubjectRef, Option<SourceRange>>,
}

/// Builds the policy model from the app's metadata.
pub fn build(db: &dyn Db, ws: Workspace) -> Model {
    let metadata = app_metadata(db, ws);
    let definitions = crate::definitions::definitions(db, ws);
    let usage_records = crate::usage::usage_records(db, ws);
    let service_refs = crate::usage::service_ref_records(db, ws);
    let manifest = app_manifest_file(db, ws);
    let root_dir = manifest.and_then(|f| {
        std::path::Path::new(f.path(db))
            .parent()
            .map(|p| p.to_path_buf())
    });
    let b = Builder {
        db,
        ws,
        root_dir,
        domains: BTreeMap::new(),
    };
    b.run(metadata, definitions, usage_records, service_refs, manifest)
}

struct Builder<'a> {
    db: &'a dyn Db,
    ws: Workspace,
    root_dir: Option<std::path::PathBuf>,
    domains: BTreeMap<String, policypb::Domain>,
}

impl Builder<'_> {
    fn run(
        mut self,
        metadata: crate::AppMetadata,
        definitions: &crate::ir::Definitions,
        usage_records: &[crate::ir::UsageRecord],
        service_refs: &[crate::ir::ServiceRefRecord],
        manifest: Option<crate::queries::SourceFile>,
    ) -> Model {
        let mut app = policypb::App::default();
        let mut anchors: HashMap<SubjectRef, Option<SourceRange>> = HashMap::new();

        // Domains: the root, then each declared one, outer ones first (an id
        // sorts after the ids of the domains it is in).
        let root = policypb::Domain {
            ancestry: vec![String::new()],
            ..Default::default()
        };
        self.domains.insert(String::new(), root);
        anchors.insert(
            SubjectRef::Domain(String::new()),
            manifest.map(|f| service_file_range(self.db, f)),
        );
        let mut declared: Vec<&crate::ir::Domain> = metadata.domains.iter().collect();
        declared.sort_by(|a, b| a.id.cmp(&b.id));
        for d in declared {
            let parent_id = d.parent.clone().unwrap_or_default();
            let parent = self.domains[&parent_id].clone();
            let mut ancestry = parent.ancestry.clone();
            ancestry.push(d.id.clone());
            let mut effective_tags = parent.effective_tags.clone();
            effective_tags.extend(d.tags.clone());
            let location = definitions.domains.get(&d.id);
            anchors.insert(SubjectRef::Domain(d.id.clone()), self.range(location));
            self.domains.insert(
                d.id.clone(),
                policypb::Domain {
                    id: d.id.clone(),
                    name: d.name.clone(),
                    parent: Some(parent_id),
                    ancestry,
                    depth: parent.depth + 1,
                    tags: d.tags.clone(),
                    effective_tags,
                    doc: d.doc.clone(),
                    location: location.map(|l| self.location(l)),
                },
            );
        }
        app.domains = self.domains.clone();

        // Endpoints, by service, for the services' gateways and the
        // endpoints' own subjects.
        let mut endpoints_by_service: BTreeMap<
            String,
            Vec<(policypb::Endpoint, Option<SourceRange>)>,
        > = BTreeMap::new();
        for api in &metadata.service_apis {
            let Some(svc) = metadata.services.iter().find(|s| s.name == api.service) else {
                continue;
            };
            let framework = definitions.endpoints.get(&svc.name);
            for spec in &api.specs {
                for e in &spec.endpoints {
                    let protocol = match svc.api.get(e.spec_index as usize) {
                        Some(ApiEntry::OpenApi(_)) => policypb::endpoint::Protocol::Http,
                        Some(ApiEntry::GraphQl(_)) => policypb::endpoint::Protocol::Graphql,
                        Some(ApiEntry::Grpc(_)) => policypb::endpoint::Protocol::Grpc,
                        Some(ApiEntry::Http(_)) => policypb::endpoint::Protocol::Passthrough,
                        Some(ApiEntry::Encore(_)) => policypb::endpoint::Protocol::Framework,
                        None => policypb::endpoint::Protocol::Unspecified,
                    };
                    let (methods, path) = match &e.encoding {
                        EndpointEncoding::RawHttp { methods, path } => {
                            (methods.clone(), path.to_template())
                        }
                        EndpointEncoding::Grpc { path, .. } => (Vec::new(), path.clone()),
                        EndpointEncoding::GraphQl { path } => (
                            crate::ir::GRAPHQL_METHODS
                                .iter()
                                .map(|m| m.to_string())
                                .collect(),
                            path.to_template(),
                        ),
                        EndpointEncoding::Http { prefix, methods } => {
                            (methods.clone(), prefix.clone())
                        }
                    };
                    let location = framework
                        .and_then(|f| f.get(&e.name))
                        .or_else(|| definitions.services.get(&svc.name));
                    let mut gateways = e.exposed_on.clone();
                    gateways.sort();
                    gateways.dedup();
                    endpoints_by_service
                        .entry(svc.name.clone())
                        .or_default()
                        .push((
                            policypb::Endpoint {
                                service: None,
                                name: e.name.clone(),
                                protocol: protocol as i32,
                                methods,
                                path,
                                gateways,
                                sensitive: e.sensitive,
                                has_sensitive_values: e.redaction.is_some(),
                                location: location.map(|l| self.location(l)),
                                tags: e.kv_tags.clone(),
                                effective_tags: BTreeMap::new(),
                            },
                            self.range(location),
                        ));
                }
            }
        }

        // The frontends and gateways each service looks up the URL of.
        let links = |kind| -> BTreeMap<&str, BTreeSet<String>> {
            let mut out: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
            for r in service_refs.iter().filter(|r| r.kind == kind) {
                out.entry(r.service.as_str())
                    .or_default()
                    .insert(r.target.clone());
            }
            out
        };
        let mut frontend_urls = links(crate::ir::ComponentKind::Frontend);
        let mut gateway_urls = links(crate::ir::ComponentKind::Gateway);

        // Services.
        for svc in &metadata.services {
            let domain = self.domain(svc.domain.as_deref());
            let gateways: BTreeSet<String> = endpoints_by_service
                .get(&svc.name)
                .into_iter()
                .flatten()
                .flat_map(|(e, _)| e.gateways.iter().cloned())
                .collect();
            let location = definitions.services.get(&svc.name);
            anchors.insert(SubjectRef::Service(svc.name.clone()), self.range(location));
            app.services.insert(
                svc.name.clone(),
                policypb::Service {
                    name: svc.name.clone(),
                    language: language(svc.lang) as i32,
                    effective_tags: merged(&domain, &svc.tags),
                    domain: Some(domain),
                    tags: svc.tags.clone(),
                    doc: svc.doc.clone(),
                    location: location.map(|l| self.location(l)),
                    root_dir: self.relative(&svc.root_dir),
                    serves_traffic: svc.has_main_process(),
                    workers: svc.workers.iter().map(|w| w.name.clone()).collect(),
                    hosts_frontend: svc.frontend.is_some(),
                    hosts_gateway: svc.gateway.is_some(),
                    gateways: gateways.into_iter().collect(),
                    frontend_urls: frontend_urls
                        .remove(svc.name.as_str())
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                    gateway_urls: gateway_urls
                        .remove(svc.name.as_str())
                        .unwrap_or_default()
                        .into_iter()
                        .collect(),
                },
            );
        }

        // Endpoints, now their services are known.
        for (service, endpoints) in endpoints_by_service {
            let svc = app.services.get(&service).cloned();
            for (mut e, at) in endpoints {
                let mut effective = svc
                    .as_ref()
                    .map(|s| s.effective_tags.clone())
                    .unwrap_or_default();
                effective.extend(e.tags.clone());
                e.effective_tags = effective;
                e.service = svc.clone();
                anchors.insert(SubjectRef::Endpoint(app.endpoints.len()), at);
                app.endpoints.push(e);
            }
        }

        // Frontends: the file-declared ones and the service-hosted ones.
        for fe in &metadata.frontends {
            let domain = self.domain(fe.domain.as_deref());
            let location = definitions.frontends.get(&fe.name);
            anchors.insert(SubjectRef::Frontend(fe.name.clone()), self.range(location));
            app.frontends.insert(
                fe.name.clone(),
                policypb::Frontend {
                    name: fe.name.clone(),
                    language: language(fe.lang) as i32,
                    service: None,
                    effective_tags: merged(&domain, &fe.tags),
                    domain: Some(domain),
                    tags: fe.tags.clone(),
                    doc: None,
                    location: location.map(|l| self.location(l)),
                    root_dir: self.relative(&fe.root_dir),
                    gateways: fe.gateways.clone(),
                },
            );
        }
        for svc in metadata.services.iter().filter(|s| s.frontend.is_some()) {
            let domain = self.domain(svc.domain.as_deref());
            let location = definitions.services.get(&svc.name);
            anchors.insert(SubjectRef::Frontend(svc.name.clone()), self.range(location));
            app.frontends.insert(
                svc.name.clone(),
                policypb::Frontend {
                    name: svc.name.clone(),
                    language: language(svc.lang) as i32,
                    service: Some(svc.name.clone()),
                    effective_tags: merged(&domain, &svc.tags),
                    domain: Some(domain),
                    tags: svc.tags.clone(),
                    doc: svc.doc.clone(),
                    location: location.map(|l| self.location(l)),
                    root_dir: self.relative(&svc.root_dir),
                    gateways: svc
                        .frontend
                        .as_ref()
                        .map(|f| f.gateways.clone())
                        .unwrap_or_default(),
                },
            );
        }

        // Gateways: the declared ones, as Encore adds none of its own.
        for gw in &metadata.gateways {
            let domain = self.domain(gw.domain.as_deref());
            let location = definitions.gateways.get(&gw.name);
            anchors.insert(SubjectRef::Gateway(gw.name.clone()), self.range(location));
            let cors = gw.cors_policy().cloned().unwrap_or_default();
            app.gateways.insert(
                gw.name.clone(),
                policypb::Gateway {
                    name: gw.name.clone(),
                    service: match &gw.host {
                        GatewayHost::Stock => None,
                        GatewayHost::Service(service) => Some(service.clone()),
                    },
                    effective_tags: merged(&domain, &gw.tags),
                    domain: Some(domain),
                    tags: gw.tags.clone(),
                    origins_with_credentials: cors.allow_origins_with_credentials,
                    origins_without_credentials: cors
                        .allow_origins_without_credentials
                        .unwrap_or_default(),
                    cors_disabled: gw.cors_off(),
                    location: location.map(|l| self.location(l)),
                },
            );
        }

        // Resources.
        let roots = crate::queries::ServiceRoots::new(&metadata.services);
        for (i, info) in metadata.resources.iter().enumerate() {
            let location = definitions.resources.get(i);
            let Some((kind, key, details)) = resource_parts(&info.resource, location, &roots)
            else {
                continue;
            };
            let id = format!("{}:{key}", kind_prefix(kind));
            let domain = self.domain(info.domain.as_deref());
            let tags = info.resource.tags().clone();
            anchors.insert(SubjectRef::Resource(id.clone()), self.range(location));
            app.resources.insert(
                id.clone(),
                policypb::Resource {
                    id,
                    kind: kind as i32,
                    name: resource_name(&info.resource),
                    effective_tags: merged(&domain, &tags),
                    domain: Some(domain),
                    tags,
                    doc: info.doc.clone(),
                    location: location.map(|l| self.location(l)),
                    details: Some(details),
                },
            );
        }

        // Resource links: each service's uses of each resource, together.
        let mut uses: BTreeMap<(String, String), Uses> = BTreeMap::new();
        for record in usage_records {
            let Some(id) = resource_id(&record.resource, &record.service, &metadata) else {
                continue;
            };
            if !app.resources.contains_key(&id) {
                continue;
            }
            let entry = uses.entry((record.service.clone(), id)).or_default();
            entry
                .0
                .extend(record.operations.iter().map(|o| operation(*o) as i32));
            entry.1.push(&record.location);
        }
        for ((service, id), (operations, locations)) in uses {
            let (Some(svc), Some(resource)) = (app.services.get(&service), app.resources.get(&id))
            else {
                continue;
            };
            let access = operations
                .iter()
                .map(|o| access(*o))
                .max()
                .unwrap_or(policypb::Access::Unspecified);
            let crossing = self.crossing(svc.domain.as_ref(), resource.domain.as_ref());
            anchors.insert(
                SubjectRef::ResourceLink(app.resource_links.len()),
                self.range(locations.first().copied()),
            );
            app.resource_links.push(policypb::ResourceLink {
                service: Some(svc.clone()),
                resource: Some(resource.clone()),
                operations: operations.into_iter().collect(),
                access: access as i32,
                locations: locations.iter().map(|l| self.location(l)).collect(),
                crossing: Some(crossing),
            });
        }

        // Service links: each service naming another, in its config or code.
        let mut calls: BTreeMap<(String, String), Vec<&SourceLocation>> = BTreeMap::new();
        for r in service_refs {
            if r.kind == crate::ir::ComponentKind::Service && r.service != r.target {
                calls
                    .entry((r.service.clone(), r.target.clone()))
                    .or_default()
                    .push(&r.location);
            }
        }
        for ((caller, callee), locations) in calls {
            let (Some(caller), Some(callee)) =
                (app.services.get(&caller), app.services.get(&callee))
            else {
                continue;
            };
            let crossing = self.crossing(caller.domain.as_ref(), callee.domain.as_ref());
            anchors.insert(
                SubjectRef::ServiceLink(app.service_links.len()),
                self.range(locations.first().copied()),
            );
            app.service_links.push(policypb::ServiceLink {
                caller: Some(caller.clone()),
                callee: Some(callee.clone()),
                locations: locations.iter().map(|l| self.location(l)).collect(),
                crossing: Some(crossing),
            });
        }

        // Subscription links: each subscription's service, to its topic.
        let subscriptions: Vec<policypb::Resource> = app
            .resources
            .values()
            .filter(|r| {
                matches!(
                    r.details,
                    Some(policypb::resource::Details::PubsubSubscription(_))
                )
            })
            .cloned()
            .collect();
        for sub in subscriptions {
            let Some(policypb::resource::Details::PubsubSubscription(details)) = &sub.details
            else {
                continue;
            };
            let (Some(svc), Some(topic)) = (
                app.services.get(&details.service),
                app.resources.get(&details.topic),
            ) else {
                continue;
            };
            let crossing = self.crossing(svc.domain.as_ref(), topic.domain.as_ref());
            anchors.insert(
                SubjectRef::SubscriptionLink(app.subscription_links.len()),
                anchors
                    .get(&SubjectRef::Resource(sub.id.clone()))
                    .copied()
                    .flatten(),
            );
            app.subscription_links.push(policypb::SubscriptionLink {
                service: Some(svc.clone()),
                subscription: Some(sub.clone()),
                topic: Some(topic.clone()),
                crossing: Some(crossing),
            });
        }

        // Exposure links: each gateway exposing each endpoint.
        for (i, e) in app.endpoints.iter().enumerate() {
            for name in &e.gateways {
                let Some(gw) = app.gateways.get(name) else {
                    continue;
                };
                let to = e.service.as_ref().and_then(|s| s.domain.as_ref());
                let crossing = self.crossing(gw.domain.as_ref(), to);
                anchors.insert(
                    SubjectRef::ExposureLink(app.exposure_links.len()),
                    anchors.get(&SubjectRef::Endpoint(i)).copied().flatten(),
                );
                app.exposure_links.push(policypb::ExposureLink {
                    gateway: Some(gw.clone()),
                    endpoint: Some(e.clone()),
                    crossing: Some(crossing),
                });
            }
        }

        app.features = app_manifest(self.db, self.ws)
            .map(|m| m.features)
            .unwrap_or_default();
        Model { app, anchors }
    }

    /// The domain `id` names, the root without one.
    fn domain(&self, id: Option<&str>) -> policypb::Domain {
        self.domains
            .get(id.unwrap_or(""))
            .or_else(|| self.domains.get(""))
            .cloned()
            .unwrap_or_default()
    }

    /// The domain boundaries between the domains `from` and `to` are in.
    fn crossing(
        &self,
        from: Option<&policypb::Domain>,
        to: Option<&policypb::Domain>,
    ) -> policypb::Crossing {
        let root = vec![String::new()];
        let from = from.map_or(&root, |d| &d.ancestry);
        let to = to.map_or(&root, |d| &d.ancestry);
        let shared = from
            .iter()
            .zip(to)
            .take_while(|(a, b)| a == b)
            .count()
            .max(1);
        let common = self.domain(Some(&from[shared - 1]));
        let exits = from[shared..]
            .iter()
            .rev()
            .map(|id| self.domain(Some(id)))
            .collect();
        let enters = to[shared..]
            .iter()
            .map(|id| self.domain(Some(id)))
            .collect();
        policypb::Crossing {
            common: Some(common),
            exits,
            enters,
        }
    }

    /// `path`, relative to the app root and `/`-separated, so a policy reads
    /// it the same on every platform. A Windows path's `\` separators become
    /// `/`; elsewhere a `\` is part of a name, and stays.
    fn relative(&self, path: &str) -> String {
        let relative = match &self.root_dir {
            Some(root) => std::path::Path::new(path)
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| path.to_string()),
            None => path.to_string(),
        };
        if cfg!(windows) {
            relative.replace('\\', "/")
        } else {
            relative
        }
    }

    fn location(&self, l: &SourceLocation) -> policypb::Location {
        policypb::Location {
            file: self.relative(&l.path),
            line: l.line_start,
            column: l.column_start,
        }
    }

    /// The byte range a location covers, to report at.
    fn range(&self, l: Option<&SourceLocation>) -> Option<SourceRange> {
        location_range(self.db, self.ws, l?)
    }
}

/// The byte range a location covers, to report at.
pub(crate) fn location_range(
    db: &dyn Db,
    ws: Workspace,
    l: &SourceLocation,
) -> Option<SourceRange> {
    let file = *file_index(db, ws).get(&l.path)?;
    let starts = crate::usage::line_starts(db, file);
    let offset = |line: u32, column: u32| -> Option<u32> {
        Some(starts.get(line.checked_sub(1)? as usize)? + column.checked_sub(1)?)
    };
    Some(SourceRange::new(
        file.file_id(db),
        offset(l.line_start, l.column_start)?,
        offset(l.line_end, l.column_end)?,
    ))
}

/// A service's uses of one resource: their operations, by number, and where
/// each is.
type Uses<'a> = (BTreeSet<i32>, Vec<&'a SourceLocation>);

/// The domain's effective tags, then `own`: its own win.
fn merged(domain: &policypb::Domain, own: &crate::ir::Tags) -> BTreeMap<String, String> {
    let mut tags = domain.effective_tags.clone();
    tags.extend(own.clone());
    tags
}

fn language(lang: ServiceLang) -> policypb::service::Language {
    match lang {
        ServiceLang::Go => policypb::service::Language::Go,
        ServiceLang::TypeScript => policypb::service::Language::Typescript,
        ServiceLang::Rust => policypb::service::Language::Rust,
        ServiceLang::Python => policypb::service::Language::Python,
    }
}

fn kind_prefix(kind: policypb::resource::Kind) -> &'static str {
    use policypb::resource::Kind;
    match kind {
        Kind::Unspecified => "unspecified",
        Kind::PostgresDatabase => "postgres_database",
        Kind::ClickhouseDatabase => "clickhouse_database",
        Kind::Bucket => "bucket",
        Kind::PubsubTopic => "pubsub_topic",
        Kind::PubsubSubscription => "pubsub_subscription",
        Kind::RedisDatabase => "redis_database",
        Kind::CronJob => "cron_job",
        Kind::Secret => "secret",
        Kind::Config => "config",
        Kind::Metric => "metric",
        Kind::ContextField => "context_field",
    }
}

/// A resource's name as declared.
fn resource_name(r: &Resource) -> String {
    match r {
        Resource::PubSubTopic(t) => t.name.clone(),
        Resource::PubSubSubscription(s) => s.name.clone(),
        Resource::SqlDatabase(d) => d.name.clone(),
        Resource::ClickHouseDatabase(d) => d.name.clone(),
        Resource::Bucket(b) => b.name.clone(),
        Resource::CronJob(c) => c.name.clone(),
        Resource::Secret(s) => s.name.clone(),
        Resource::Metric(m) => m.name.clone(),
        Resource::RedisDatabase(d) => d.name.clone(),
        Resource::Config(c) => c.name.clone(),
        Resource::ContextField(f) => f.name.clone(),
    }
}

fn scope(service: Option<&str>, shared: bool) -> (policypb::resource::Scope, Option<String>) {
    use policypb::resource::Scope;
    match service {
        Some(service) => (Scope::Service, Some(service.to_string())),
        None if shared => (Scope::Shared, None),
        None => (Scope::Global, None),
    }
}

/// A resource's kind, the key the metadata keeps it under, and its details.
/// `None` for one the metadata leaves out (a scoped one with no owner).
fn resource_parts(
    r: &Resource,
    location: Option<&SourceLocation>,
    roots: &crate::queries::ServiceRoots,
) -> Option<(
    policypb::resource::Kind,
    String,
    policypb::resource::Details,
)> {
    use policypb::resource::{self as pr, Details, Kind};
    Some(match r {
        Resource::SqlDatabase(d) => (
            Kind::PostgresDatabase,
            d.name.clone(),
            Details::PostgresDatabase(pr::PostgresDatabase {}),
        ),
        Resource::ClickHouseDatabase(d) => (
            Kind::ClickhouseDatabase,
            d.name.clone(),
            Details::ClickhouseDatabase(pr::ClickHouseDatabase {}),
        ),
        Resource::Bucket(b) => (
            Kind::Bucket,
            b.name.clone(),
            Details::Bucket(pr::Bucket {
                public: b.public,
                versioned: b.versioned,
                storage_class: match b.storage_class {
                    StorageClass::Standard => pr::bucket::StorageClass::Standard,
                    StorageClass::Infrequent => pr::bucket::StorageClass::Infrequent,
                    StorageClass::Cold => pr::bucket::StorageClass::Cold,
                    StorageClass::Auto => pr::bucket::StorageClass::Auto,
                } as i32,
                lifecycle: b
                    .lifecycle
                    .iter()
                    .map(|rule| pr::bucket::LifecycleRule {
                        prefix: rule.prefix.clone(),
                        move_to_infrequent_after_days: rule.move_to_infrequent_after_days,
                        move_to_cold_after_days: rule.move_to_cold_after_days,
                        delete_after_days: rule.delete_after_days,
                        delete_noncurrent_after_days: rule.delete_noncurrent_after_days,
                        keep_noncurrent_versions: rule.keep_noncurrent_versions,
                    })
                    .collect(),
                retention_days: b.retention_days,
                object_retention: b.object_retention,
            }),
        ),
        Resource::PubSubTopic(t) => (
            Kind::PubsubTopic,
            t.name.clone(),
            Details::PubsubTopic(pr::PubSubTopic {
                ordered: t.ordered,
                exactly_once: t.delivery_guarantee == crate::ir::DeliveryGuarantee::ExactlyOnce,
            }),
        ),
        Resource::PubSubSubscription(s) => {
            let topic = s.topic.clone().unwrap_or_default();
            let service = location
                .and_then(|l| roots.owner(&l.path))
                .unwrap_or_default()
                .to_string();
            (
                Kind::PubsubSubscription,
                format!("{topic}.{}", s.name),
                Details::PubsubSubscription(pr::PubSubSubscription {
                    topic: format!("pubsub_topic:{topic}"),
                    service,
                    worker: s.worker.clone(),
                    filtered: s.filter.is_some(),
                    message_retention: Some(duration_ms(s.message_retention_ms)),
                    max_attempts: s.max_attempts as i32,
                }),
            )
        }
        Resource::RedisDatabase(d) => (
            Kind::RedisDatabase,
            d.name.clone(),
            Details::RedisDatabase(pr::RedisDatabase {
                persistent: d.persistent,
            }),
        ),
        Resource::CronJob(c) => (
            Kind::CronJob,
            c.name.clone(),
            Details::CronJob(pr::CronJob {
                service: c.service_name.clone().unwrap_or_default(),
                schedule: match &c.schedule {
                    CronJobSchedule::Every { minutes } => format!("every:{minutes}"),
                    CronJobSchedule::Cron { expr } => format!("schedule:{expr}"),
                },
                path: c.path.clone(),
            }),
        ),
        Resource::Secret(s) => {
            let service = match s.scope {
                SecretScope::Service => Some(s.service_name.as_deref()?),
                _ => None,
            };
            let (scope, service) = scope(service, s.scope == SecretScope::Shared);
            let key = match &service {
                Some(svc) => format!("{svc}.{}", s.name),
                None => s.name.clone(),
            };
            (
                Kind::Secret,
                key,
                Details::Secret(pr::Scoped {
                    scope: scope as i32,
                    service,
                }),
            )
        }
        Resource::Config(c) => {
            let service = match c.scope {
                ConfigScope::Service => Some(c.service_name.as_deref()?),
                _ => None,
            };
            let (scope, service) = scope(service, c.scope == ConfigScope::Shared);
            let key = match &service {
                Some(svc) => format!("{svc}.{}", c.name),
                None => c.name.clone(),
            };
            (
                Kind::Config,
                key,
                Details::Config(pr::Scoped {
                    scope: scope as i32,
                    service,
                }),
            )
        }
        Resource::Metric(m) => {
            let service = match m.scope {
                MetricScope::Service => Some(m.service_name.as_deref()?),
                _ => None,
            };
            let (scope, service) = scope(service, m.scope == MetricScope::Shared);
            (
                Kind::Metric,
                m.exported_name(),
                Details::Metric(pr::Metric {
                    scope: scope as i32,
                    service,
                    labels: m.labels.iter().map(|l| l.key.clone()).collect(),
                }),
            )
        }
        Resource::ContextField(f) => (
            Kind::ContextField,
            f.name.clone(),
            Details::ContextField(pr::ContextField {
                travels_on_pubsub: f.pubsub,
                traced: f.trace,
            }),
        ),
    })
}

fn duration_ms(ms: u64) -> prost_types::Duration {
    prost_types::Duration {
        seconds: (ms / 1000) as i64,
        nanos: ((ms % 1000) * 1_000_000) as i32,
    }
}

/// The id of the resource a usage names, from the service using it: a name
/// its service scopes is that service's own.
pub(crate) fn resource_id(
    r: &ResourceRef,
    service: &str,
    metadata: &crate::AppMetadata,
) -> Option<String> {
    let owned = |kind: ResourceKind| {
        metadata.resources.iter().any(|info| {
            info.resource.kind() == kind
                && resource_name(&info.resource) == r.name
                && match &info.resource {
                    Resource::Secret(s) => s.service_name.as_deref() == Some(service),
                    Resource::Config(c) => c.service_name.as_deref() == Some(service),
                    Resource::Metric(m) => m.service_name.as_deref() == Some(service),
                    _ => false,
                }
        })
    };
    let (prefix, key) = match r.kind {
        ResourceKind::SqlDatabase => ("postgres_database", r.name.clone()),
        ResourceKind::ClickHouseDatabase => ("clickhouse_database", r.name.clone()),
        ResourceKind::Bucket => ("bucket", r.name.clone()),
        ResourceKind::PubSubTopic => ("pubsub_topic", r.name.clone()),
        ResourceKind::PubSubSubscription => ("pubsub_subscription", r.name.clone()),
        ResourceKind::RedisDatabase => ("redis_database", r.name.clone()),
        ResourceKind::CronJob => ("cron_job", r.name.clone()),
        ResourceKind::ContextField => ("context_field", r.name.clone()),
        ResourceKind::Secret | ResourceKind::Config | ResourceKind::Metric => {
            let prefix = match r.kind {
                ResourceKind::Secret => "secret",
                ResourceKind::Config => "config",
                _ => "metric",
            };
            let key = if owned(r.kind) {
                format!("{service}.{}", r.name)
            } else {
                r.name.clone()
            };
            (prefix, key)
        }
    };
    Some(format!("{prefix}:{key}"))
}

pub(crate) fn operation(op: Operation) -> policypb::Operation {
    use policypb::Operation as P;
    match op {
        Operation::DatabaseRead => P::PostgresRead,
        Operation::DatabaseWrite => P::PostgresWrite,
        Operation::DatabaseAdmin => P::PostgresAdmin,
        Operation::ClickHouseRead => P::ClickhouseRead,
        Operation::ClickHouseWrite => P::ClickhouseWrite,
        Operation::ClickHouseAdmin => P::ClickhouseAdmin,
        Operation::ListObjects => P::BucketList,
        Operation::ReadObjectContents => P::BucketRead,
        Operation::GetObjectMetadata => P::BucketGetMetadata,
        Operation::GetPublicUrl => P::BucketPublicUrl,
        Operation::SignedDownloadUrl => P::BucketSignedDownloadUrl,
        Operation::WriteObject | Operation::WriteObjectIfMatch => P::BucketWrite,
        Operation::UpdateObjectMetadata => P::BucketUpdateMetadata,
        Operation::DeleteObject | Operation::DeleteObjectIfMatch => P::BucketDelete,
        Operation::SignedUploadUrl => P::BucketSignedUploadUrl,
        Operation::Publish => P::TopicPublish,
        Operation::Receive => P::SubscriptionReceive,
        Operation::ReadSecret => P::SecretRead,
        Operation::ReadConfig => P::ConfigRead,
        Operation::RecordMetric => P::MetricRecord,
        Operation::RedisSubscribe => P::RedisSubscribe,
        Operation::RedisPublish => P::RedisPublish,
        Operation::RedisRead
        | Operation::RedisGenericRead
        | Operation::RedisStringRead
        | Operation::RedisBitmapRead
        | Operation::RedisHashRead
        | Operation::RedisListRead
        | Operation::RedisSetRead
        | Operation::RedisSortedSetRead
        | Operation::RedisGeoRead
        | Operation::RedisStreamRead
        | Operation::RedisHyperLogLogRead
        | Operation::RedisJsonRead => P::RedisRead,
        Operation::RedisWrite
        | Operation::RedisGenericWrite
        | Operation::RedisStringWrite
        | Operation::RedisBitmapWrite
        | Operation::RedisHashWrite
        | Operation::RedisListWrite
        | Operation::RedisSetWrite
        | Operation::RedisSortedSetWrite
        | Operation::RedisGeoWrite
        | Operation::RedisStreamWrite
        | Operation::RedisHyperLogLogWrite
        | Operation::RedisJsonWrite => P::RedisWrite,
    }
}

/// The access an operation needs, by its number.
pub(crate) fn access(op: i32) -> policypb::Access {
    use policypb::{Access, Operation as P};
    match P::try_from(op) {
        Ok(P::PostgresAdmin | P::ClickhouseAdmin) => Access::Admin,
        Ok(
            P::PostgresWrite
            | P::ClickhouseWrite
            | P::BucketWrite
            | P::BucketUpdateMetadata
            | P::BucketDelete
            | P::BucketSignedUploadUrl
            | P::TopicPublish
            | P::RedisWrite
            | P::RedisPublish
            | P::MetricRecord,
        ) => Access::Write,
        Ok(P::Unspecified) | Err(_) => Access::Unspecified,
        Ok(_) => Access::Read,
    }
}
