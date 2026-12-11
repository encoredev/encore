//! The validation step of the query graph.
//!
//! In the old `tsparser` validation lived awkwardly in `src/app/mod.rs` as one
//! monolithic pass that re-ran over every resource on each parse. Here it is a
//! proper part of the salsa graph, split so that salsa only re-validates what
//! actually changed:
//!
//! - [`validate_resource`] — intrinsic, per-resource checks (naming rules, etc).
//!   Keyed on a single tracked [`Item`], so editing one resource re-validates
//!   only that resource, and a config-only edit that leaves the span-free
//!   summary unchanged re-validates nothing.
//! - [`validate_app`] — relational checks that need every resource at once
//!   (name uniqueness). Re-runs only when the set of resources, or their
//!   names/kinds, changes — not on cosmetic span churn.
//!
//! Both emit into the [`Diag`] accumulator. [`check`] is the root that drives
//! them (and, transitively via [`module_items`], the parse/walk diagnostics), so
//! the whole diagnostic set is collected by `check::accumulated::<Diag>`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use salsa::Accumulator;

use crate::db::Db;
use crate::ir::{ApiEntry, Diagnostic, ErrorCode, Resource, ResourceKind, ServiceApi, SourceRange};
use crate::queries::{
    Diag, FileRole, Item, SourceFile, Workspace, app_proto_includes, declared_gateways, frontend,
    module_items, resolve_migrations_dir, service, service_api, service_file_range,
};

/// Drive the whole validation subtree. Returns nothing; its purpose is to be the
/// accumulation root for [`Diag`].
#[salsa::tracked]
pub fn check(db: &dyn Db, ws: Workspace) {
    for file in ws.files(db) {
        for &item in module_items(db, ws, *file) {
            validate_resource(db, item);
            validate_migrations_dir(db, ws, *file, item);
        }
    }
    validate_app_manifest(db, ws);
    validate_app(db, ws);
    validate_services(db, ws);
    validate_service_apis(db, ws);
    validate_client_graphql(db, ws);
    validate_frontends(db, ws);
    validate_suites(db, ws);
    validate_gateways(db, ws);
    validate_expose(db, ws);
    validate_domains(db, ws);
    validate_secrets(db, ws);
    validate_config_secrets(db, ws);
    validate_configs(db, ws);
    crate::dotenv::validate_dotenv(db, ws);
    crate::context_fields::validate_context_fields(db, ws);
    validate_cron_jobs(db, ws);
    validate_metrics(db, ws);
    validate_pubsub_subscriptions(db, ws);
    validate_workers(db, ws);
    crate::usage::validate_usages(db, ws);
}

/// Validation of the app's frontends: name uniqueness, root nesting, and the
/// infra-free rule.
///
/// - **Duplicate names**: frontend names key the metadata's frontend map. A
///   service hosting a frontend (a `frontend` section in its
///   `encore.service.json`) contributes a frontend under the service's name,
///   so those participate too.
/// - **Names taken**: services, gateways and frontends are one namespace, so
///   that a name identifies one component. A frontend declared by an
///   `encore.frontend.json` may not take a service's name, nor a stock
///   gateway's. A service's own frontend and gateway take the service's
///   name, which is that component's.
/// - **Overlapping roots**: a frontend's root directory must not contain (or
///   be contained by) a service's root or another frontend's — the roots are
///   exclusive ownership boundaries for source attribution and restarts.
/// - **Infra-free**: declaring an infra resource under a frontend root is an
///   error. Frontends are deliberately infra-free (ADR 0002); server-side
///   code that needs backend resources must be a service hosting a frontend.
#[salsa::tracked]
pub fn validate_frontends(db: &dyn Db, ws: Workspace) {
    // File-declared frontends and frontend-hosting services, in workspace
    // (path-sorted) order so "previously defined here" is deterministic.
    let known_gateway_names = known_gateways(db, ws);
    let mut frontends: Vec<(crate::ir::Frontend, SourceFile)> = Vec::new();
    let mut service_roots: Vec<(String, String, SourceFile)> = Vec::new();
    let mut named: Vec<(String, SourceFile)> = Vec::new();
    for &file in ws.files(db) {
        if let Some(fe) = frontend(db, file) {
            named.push((fe.name.clone(), file));
            validate_frontend_gateways(db, file, &fe.name, &fe.gateways, &known_gateway_names);
            frontends.push((fe, file));
        }
        if let Some(svc) = service(db, file) {
            if let Some(fe) = &svc.frontend {
                named.push((svc.name.clone(), file));
                validate_frontend_gateways(db, file, &svc.name, &fe.gateways, &known_gateway_names);
            }
            service_roots.push((svc.name, svc.root_dir, file));
        }
    }

    // Duplicate frontend names.
    let mut seen: HashMap<&str, SourceFile> = HashMap::new();
    for (name, file) in &named {
        match seen.get(name.as_str()) {
            Some(&first) => {
                Diag(
                    Diagnostic::error(
                        ErrorCode::DuplicateFrontend,
                        format!("frontend \"{name}\" is already defined"),
                        Some(service_file_range(db, *file)),
                    )
                    .with_note(
                        "previously defined here",
                        Some(service_file_range(db, first)),
                        None,
                    ),
                )
                .accumulate(db);
            }
            None => {
                seen.insert(name, *file);
            }
        }
    }

    // A file-declared frontend named after a service or a stock gateway. A
    // service that hosts a frontend is a duplicate frontend already.
    let hosts_frontend: std::collections::HashSet<&str> = named
        .iter()
        .filter(|(_, file)| service(db, *file).is_some())
        .map(|(name, _)| name.as_str())
        .collect();
    let stock_gateways: Vec<(crate::ir::Gateway, SourceFile)> =
        crate::queries::declared_gateways(db, ws)
            .into_iter()
            .filter(|(gw, _)| gw.host == crate::ir::GatewayHost::Stock)
            .collect();
    for (fe, fe_file) in &frontends {
        let service = service_roots
            .iter()
            .find(|(name, _, _)| *name == fe.name && !hosts_frontend.contains(name.as_str()))
            .map(|(_, _, file)| ("service", *file));
        let gateway = stock_gateways
            .iter()
            .find(|(gw, _)| gw.name == fe.name)
            .map(|(_, file)| ("gateway", *file));
        let Some((kind, other)) = service.or(gateway) else {
            continue;
        };
        Diag(
            Diagnostic::error(
                ErrorCode::FrontendNameTaken,
                format!(
                    "frontend \"{}\" conflicts with a {kind} of the same name; services, gateways, \
                     and frontends share a single namespace, so rename one of them",
                    fe.name
                ),
                Some(service_file_range(db, *fe_file)),
            )
            .with_note(
                format!("the {kind} is defined here"),
                Some(service_file_range(db, other)),
                None,
            ),
        )
        .accumulate(db);
    }

    // Overlapping roots — see [`nested`].
    for (fe, fe_file) in &frontends {
        for (svc_name, svc_root, svc_file) in &service_roots {
            if nested(&fe.root_dir, svc_root) {
                Diag(
                    Diagnostic::error(
                        ErrorCode::OverlappingRoots,
                        format!(
                            "frontend \"{}\" and service \"{svc_name}\" have overlapping root directories; \
                            to serve a frontend from a service, add a \"frontend\" section to its encore.service.json",
                            fe.name
                        ),
                        Some(service_file_range(db, *fe_file)),
                    )
                    .with_note(
                        "the service is defined here",
                        Some(service_file_range(db, *svc_file)),
                        None,
                    ),
                )
                .accumulate(db);
            }
        }
    }
    for (i, (a, a_file)) in frontends.iter().enumerate() {
        for (b, _) in frontends.iter().skip(i + 1) {
            if nested(&a.root_dir, &b.root_dir) {
                Diag(Diagnostic::error(
                    ErrorCode::OverlappingRoots,
                    format!(
                        "frontends \"{}\" and \"{}\" have overlapping root directories",
                        a.name, b.name
                    ),
                    Some(service_file_range(db, *a_file)),
                ))
                .accumulate(db);
            }
        }
    }

    // Infra resources under a frontend root.
    for &file in ws.files(db) {
        let Some(fe_name) = owning_frontend(&frontends, file.path(db)) else {
            continue;
        };
        for &item in module_items(db, ws, file) {
            Diag(
                Diagnostic::error(
                    ErrorCode::FrontendInfraResource,
                    format!(
                        "infrastructure resources cannot be declared in frontend \"{fe_name}\"; \
                        host the frontend on a service instead by adding a \"frontend\" section to encore.service.json"
                    ),
                    Some(item.name_range(db)),
                )
                .with_context(item.context_range(db)),
            )
            .accumulate(db);
        }
    }
}

/// Validation of the app's system test suites: where they are, what they are
/// called, what they name, and the rule that they declare nothing.
///
/// - **Overlapping roots**: a suite's directory may not be in a service's
///   nor hold one: a service's files are all its own, and a suite's tests
///   run as none. Nor may it overlap a frontend's, whose files are the
///   browser's. Suites may nest in each other: a file is the innermost's.
/// - **Names taken**: `encore test` selects services and suites by name, so
///   a suite may not take another suite's name, nor a service's.
/// - **Unknown names**: `clients` and `start` name services, and `gateways`
///   gateways, of the app.
/// - **No infrastructure**: declaring a resource under a suite's directory
///   is an error. A suite is never deployed, so the resource could exist
///   only under test; a suite binds the app's resources with `named`.
#[salsa::tracked]
pub fn validate_suites(db: &dyn Db, ws: Workspace) {
    let suites: Vec<(crate::ir::Suite, SourceFile)> = ws
        .files(db)
        .iter()
        .filter_map(|&file| crate::queries::suite(db, ws, file).map(|s| (s, file)))
        .collect();
    if suites.is_empty() {
        return;
    }
    let services: Vec<(crate::ir::Service, SourceFile)> = ws
        .files(db)
        .iter()
        .filter_map(|&file| service(db, file).map(|s| (s, file)))
        .collect();
    let frontends: Vec<(crate::ir::Frontend, SourceFile)> = ws
        .files(db)
        .iter()
        .filter_map(|&file| frontend(db, file).map(|f| (f, file)))
        .collect();
    let known_gateway_names = known_gateways(db, ws);

    let mut seen: HashMap<&str, SourceFile> = HashMap::new();
    for (suite, file) in &suites {
        let at = Some(service_file_range(db, *file));

        // Overlapping roots — see [`nested`]. A hidden suite is in an
        // overlay, whose files are no service's.
        let overlapping = services
            .iter()
            .filter(|_| !suite.hidden)
            .find(|(svc, _)| nested(&suite.root_dir, &svc.root_dir))
            .map(|(svc, f)| ("service", svc.name.as_str(), *f))
            .or_else(|| {
                frontends
                    .iter()
                    .find(|(fe, _)| nested(&suite.root_dir, &fe.root_dir))
                    .map(|(fe, f)| ("frontend", fe.name.as_str(), *f))
            });
        if let Some((kind, name, other)) = overlapping {
            Diag(
                Diagnostic::error(
                    ErrorCode::OverlappingRoots,
                    format!(
                        "system test suite \"{}\" and {kind} \"{name}\" have overlapping root \
                         directories; a suite cannot be nested inside or wrap a {kind} directory, \
                         so place it in a sibling directory instead",
                        suite.name
                    ),
                    at,
                )
                .with_note(
                    format!("the {kind} is defined here"),
                    Some(service_file_range(db, other)),
                    None,
                ),
            )
            .accumulate(db);
        }

        // A name another suite has, or a service.
        let taken = seen
            .get(suite.name.as_str())
            .map(|first| ("suite", *first))
            .or_else(|| {
                services
                    .iter()
                    .find(|(svc, _)| svc.name == suite.name)
                    .map(|(_, f)| ("service", *f))
            });
        match taken {
            Some((kind, other)) => {
                Diag(
                    Diagnostic::error(
                        ErrorCode::DuplicateSuite,
                        format!(
                            "system test suite \"{}\" conflicts with {} {kind} of the same name; \
                             `encore test` selects services and suites by name, so rename one of them",
                            suite.name,
                            if kind == "suite" { "another" } else { "a" },
                        ),
                        at,
                    )
                    .with_note(
                        format!("the {kind} is defined here"),
                        Some(service_file_range(db, other)),
                        None,
                    ),
                )
                .accumulate(db);
            }
            None => {
                seen.insert(&suite.name, *file);
            }
        }

        // The services and gateways it names.
        let lists = [
            ("clients", suite.clients.as_deref().unwrap_or_default()),
            ("start", suite.start.as_slice()),
        ];
        for (key, names) in lists {
            for name in names {
                if !services.iter().any(|(svc, _)| svc.name == *name) {
                    Diag(Diagnostic::error(
                        ErrorCode::UnknownDependency,
                        format!(
                            "\"{key}\" names {name:?}, but no service with that name exists in \
                             the app"
                        ),
                        at,
                    ))
                    .accumulate(db);
                }
            }
        }
        for gateway in suite.gateways.as_deref().unwrap_or_default() {
            if !known_gateway_names.contains(gateway) {
                Diag(Diagnostic::error(
                    ErrorCode::UnknownGateway,
                    format!(
                        "system test suite \"{}\" names unknown gateway {gateway:?}; {}",
                        suite.name,
                        describe_gateways(&known_gateway_names),
                    ),
                    at,
                ))
                .accumulate(db);
            }
        }
    }

    // Resources declared under a suite's directory: the suites that are
    // (one whose root overlaps a service's is none, and is reported above).
    let placed = crate::queries::app_suites(db, ws);
    for &file in ws.files(db) {
        let Some(suite) = crate::queries::owning_suite(placed, file.path(db)) else {
            continue;
        };
        for &item in module_items(db, ws, file) {
            let named = named_spelling(file.role(db), item.kind(db));
            Diag(
                Diagnostic::error(
                    ErrorCode::SuiteInfraResource,
                    format!(
                        "infrastructure resources cannot be declared in system test suite \"{}\" \
                         because suites are never deployed. {named}",
                        suite.name
                    ),
                    Some(item.name_range(db)),
                )
                .with_context(item.context_range(db)),
            )
            .accumulate(db);
        }
    }
}

/// How code in a suite refers to a resource of `kind` a service declares, in
/// the file's language: with the kind's `named`, where it has one.
fn named_spelling(role: FileRole, kind: ResourceKind) -> String {
    let spelling = match (kind, role) {
        (ResourceKind::SqlDatabase, FileRole::Go) => Some("postgres.Named"),
        (ResourceKind::SqlDatabase, FileRole::Rust) => Some("Database::named"),
        (ResourceKind::SqlDatabase, _) => Some("Database.named"),
        (ResourceKind::ClickHouseDatabase, FileRole::Go) => Some("clickhouse.Named"),
        (ResourceKind::ClickHouseDatabase, FileRole::Rust) => Some("Database::named"),
        (ResourceKind::ClickHouseDatabase, _) => Some("Database.named"),
        (ResourceKind::Bucket, FileRole::Go) => Some("objects.Named"),
        (ResourceKind::Bucket, FileRole::Rust) => Some("Bucket::named"),
        (ResourceKind::Bucket, _) => Some("Bucket.named"),
        (ResourceKind::PubSubTopic, FileRole::Go) => Some("pubsub.Named"),
        (ResourceKind::PubSubTopic, FileRole::Rust) => Some("Topic::named"),
        (ResourceKind::PubSubTopic, _) => Some("Topic.named"),
        _ => None,
    };
    match spelling {
        Some(spelling) => format!(
            "Reference a resource declared by a service using `{spelling}`, or import its declaration"
        ),
        None => "Use resources declared by the app's services instead".to_string(),
    }
}

/// The set of gateway names a reference may name: the declared ones, as
/// Encore adds none of its own.
fn known_gateways(db: &dyn Db, ws: Workspace) -> HashSet<String> {
    declared_gateways(db, ws)
        .iter()
        .map(|(gw, _)| gw.name.clone())
        .collect()
}

/// Validation of the app's gateways: name uniqueness, root nesting, the
/// infra-free rule, and what a service hosting a gateway may declare.
///
/// Gateways have two hosts (ADR 0008). A stock gateway's root carries no
/// code — Encore's own pre-compiled gateway serves it — so it stays
/// infra-free, and owns its directory exclusively, as a service's root does,
/// but for sharing one with a service: having no code, it adds none there.
/// A service-hosted gateway is its Service's, root and infrastructure
/// included: the root checks are the Service's own, and only its name takes
/// part here.
///
/// - **Names**: gateway and service names are one namespace, so a stock
///   gateway may not take a service's name, nor another stock gateway's. A
///   service-hosted gateway takes its service's name, which no other
///   service has, so a clash involving one is always a stock gateway taking
///   a service's name.
/// - **Inbound requests**: a gateway service's process serves the gateway,
///   so it may not declare what needs a request of its own: an `api` array
///   here, and cron jobs in [`validate_cron_jobs`].
#[salsa::tracked]
pub fn validate_gateways(db: &dyn Db, ws: Workspace) {
    let gateways = declared_gateways(db, ws);
    if gateways.is_empty() {
        return;
    }
    let stock: Vec<&(crate::ir::Gateway, SourceFile)> = gateways
        .iter()
        .filter(|(gw, _)| gw.host == crate::ir::GatewayHost::Stock)
        .collect();
    let services: Vec<(crate::ir::Service, SourceFile)> = ws
        .files(db)
        .iter()
        .filter_map(|&file| service(db, file).map(|svc| (svc, file)))
        .collect();

    // Duplicate stock gateway names.
    let mut seen: HashMap<&str, SourceFile> = HashMap::new();
    for (gw, file) in &stock {
        match seen.get(gw.name.as_str()) {
            Some(&first) => {
                Diag(
                    Diagnostic::error(
                        ErrorCode::DuplicateGateway,
                        format!("gateway \"{}\" is already declared", gw.name),
                        Some(service_file_range(db, *file)),
                    )
                    .with_note(
                        "previously declared here",
                        Some(service_file_range(db, first)),
                        None,
                    ),
                )
                .accumulate(db);
            }
            None => {
                seen.insert(&gw.name, *file);
            }
        }
    }

    // A stock gateway named after a service. The name is an identity beyond
    // routing — it scopes the gateway's secrets and metrics, and it is the
    // caller a service sees when gateway code calls it — so one name cannot
    // be both.
    for (gw, gw_file) in &stock {
        let Some((svc, svc_file)) = services.iter().find(|(svc, _)| svc.name == gw.name) else {
            continue;
        };
        // A service hosting a gateway of the same name is two declarations
        // of one gateway; otherwise the stock gateway may have been meant to
        // be the service's.
        let fix = if svc.gateway.is_some() {
            format!(
                "service \"{}\" already hosts a gateway with that name, so remove one of them",
                svc.name
            )
        } else {
            "rename one, or host the gateway on the service by adding a \"gateway\" section to \
             its encore.service.json"
                .to_string()
        };
        Diag(
            Diagnostic::error(
                ErrorCode::GatewayNameTaken,
                format!(
                    "gateway \"{}\" conflicts with a service of the same name; {fix}",
                    gw.name
                ),
                Some(service_file_range(db, *gw_file)),
            )
            .with_note(
                "the service is defined here",
                Some(service_file_range(db, *svc_file)),
                None,
            ),
        )
        .accumulate(db);
    }

    // A gateway service declaring endpoints of its own.
    for (svc, file) in &services {
        if svc.gateway.is_none() || svc.api.is_empty() {
            continue;
        }
        Diag(Diagnostic::error(
            ErrorCode::GatewayServiceInbound,
            format!(
                "service \"{}\" hosts a gateway and cannot declare an \"api\"; declare endpoints \
                 in another service and expose them on the gateway instead",
                svc.name
            ),
            Some(service_file_range(db, *file)),
        ))
        .accumulate(db);
    }

    // Overlapping roots, against services, frontends, and other gateways.
    let nested = |a: &str, b: &str| {
        !a.is_empty()
            && !b.is_empty()
            && (Path::new(a).starts_with(b) || Path::new(b).starts_with(a))
    };
    for (gw, gw_file) in &stock {
        for &file in ws.files(db) {
            if let Some(svc) = service(db, file) {
                // A stock gateway has no code, so it may share a service's
                // directory: what lets an app whose one service is at its
                // root declare a gateway. Inside or around one, it may not.
                if nested(&gw.root_dir, &svc.root_dir) && gw.root_dir != svc.root_dir {
                    Diag(
                        Diagnostic::error(
                            ErrorCode::OverlappingRoots,
                            format!(
                                "gateway \"{}\" and service \"{}\" have overlapping root directories; \
                                 encore.gateway.json may sit in the same directory as a service, \
                                 but not in a parent or subdirectory of it",
                                gw.name, svc.name
                            ),
                            Some(service_file_range(db, *gw_file)),
                        )
                        .with_note(
                            "the service is defined here",
                            Some(service_file_range(db, file)),
                            None,
                        ),
                    )
                    .accumulate(db);
                }
            }
            if let Some(fe) = frontend(db, file)
                && nested(&gw.root_dir, &fe.root_dir)
            {
                Diag(
                    Diagnostic::error(
                        ErrorCode::OverlappingRoots,
                        format!(
                            "gateway \"{}\" and frontend \"{}\" have overlapping root directories",
                            gw.name, fe.name
                        ),
                        Some(service_file_range(db, *gw_file)),
                    )
                    .with_note(
                        "the frontend is defined here",
                        Some(service_file_range(db, file)),
                        None,
                    ),
                )
                .accumulate(db);
            }
        }
    }
    for (i, (a, a_file)) in stock.iter().enumerate() {
        for (b, _) in stock.iter().skip(i + 1) {
            if nested(&a.root_dir, &b.root_dir) {
                Diag(Diagnostic::error(
                    ErrorCode::OverlappingRoots,
                    format!(
                        "gateways \"{}\" and \"{}\" have overlapping root directories",
                        a.name, b.name
                    ),
                    Some(service_file_range(db, *a_file)),
                ))
                .accumulate(db);
            }
        }
    }

    // Infra resources under a stock gateway's root. A stock gateway is
    // infra-free: it is an edge, not a data tier, and staying resource-free is
    // what lets Encore serve it with its own pre-compiled gateway. A gateway
    // that needs infrastructure is a service hosting one, which declares it
    // as any service does. The files of a gateway sharing a service's
    // directory are the service's.
    let service_roots: HashSet<&str> = services
        .iter()
        .map(|(svc, _)| svc.root_dir.as_str())
        .collect();
    for &file in ws.files(db) {
        let path = file.path(db);
        let Some(gw_name) = stock
            .iter()
            .filter(|(gw, _)| !service_roots.contains(gw.root_dir.as_str()))
            .filter(|(gw, _)| !gw.root_dir.is_empty() && Path::new(path).starts_with(&gw.root_dir))
            // Most specific root wins, as for services.
            .max_by_key(|(gw, _)| gw.root_dir.len())
            .map(|(gw, _)| gw.name.clone())
        else {
            continue;
        };
        for &item in module_items(db, ws, file) {
            Diag(
                Diagnostic::error(
                    ErrorCode::GatewayInfraResource,
                    format!(
                        "infrastructure resources cannot be declared in stock gateway \"{gw_name}\"; \
                         declare the resource in a service, or host the gateway on a service with a \
                         \"gateway\" section in encore.service.json"
                    ),
                    Some(item.name_range(db)),
                )
                .with_context(item.context_range(db)),
            )
            .accumulate(db);
        }
    }
}

/// How the declaring language spells a shared secret, so the error names the
/// call the author would actually write.
/// Validation of the secrets configs read: a config's secret field reads a
/// secret of the config's own scope — a service's own config, that service's
/// own secret; a shared config, a shared secret; a global config, a global
/// secret — which the app must declare in code, as any secret it reads.
pub fn validate_config_secrets(db: &dyn Db, ws: Workspace) {
    let roots = crate::queries::service_roots(db, ws);
    // Every secret the app declares: its scope, name, and owning service,
    // mapped to whether all declarations of it are optional (`OptionalSecret`).
    let mut declared: HashMap<(crate::ir::SecretScope, String, Option<String>), bool> =
        HashMap::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::Secret(secret) = item.data(db) else {
                continue;
            };
            let owner = match secret.scope {
                crate::ir::SecretScope::Service => roots.owner(file.path(db)).map(str::to_string),
                _ => None,
            };
            declared
                .entry((secret.scope, item.name(db).clone(), owner))
                .and_modify(|opt| *opt = *opt && secret.optional)
                .or_insert(secret.optional);
        }
    }
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::Config(config) = item.data(db) else {
                continue;
            };
            let owner = roots.owner(file.path(db));
            let lowering = crate::config::config_lowering(db, ws, file, item);
            for site in &lowering.secret_sites {
                let wanted = match site.scope {
                    crate::ir::SecretScope::Service => {
                        // Reported as a config outside a service otherwise.
                        let Some(owner) = owner else { continue };
                        Some(owner.to_string())
                    }
                    _ => None,
                };
                if let Some(&decl_optional) =
                    declared.get(&(site.scope, site.name.clone(), wanted.clone()))
                {
                    if decl_optional && !site.optional {
                        let role = file.role(db);
                        Diag(Diagnostic::error(
                            ErrorCode::InvalidFieldValue,
                            format!(
                                "config \"{}\" references optional secret \"{}\" with a required \
                                 secret field; use {} for the field or declare the secret as required",
                                config.name,
                                site.name,
                                optional_secret_field_hint(role),
                            ),
                            Some(site.range),
                        ))
                        .accumulate(db);
                    }
                    continue;
                }
                let role = file.role(db);
                let (what, how) = match (site.scope, &wanted) {
                    (crate::ir::SecretScope::Service, Some(svc)) => (
                        format!(
                            "service-scoped secret \"{}\" in service \"{svc}\"",
                            site.name
                        ),
                        format!(
                            "declare it in service \"{svc}\" with {}",
                            service_secret_hint(role)
                        ),
                    ),
                    (crate::ir::SecretScope::Global, _) => (
                        format!("global secret \"{}\"", site.name),
                        format!("declare it with {}", global_secret_hint(role)),
                    ),
                    _ => (
                        format!("shared secret \"{}\"", site.name),
                        format!("declare it with {}", shared_secret_hint(role)),
                    ),
                };
                Diag(Diagnostic::error(
                    ErrorCode::UnknownNamedResource,
                    format!(
                        "config \"{}\" references undeclared {what}; {how}",
                        config.name
                    ),
                    Some(site.range),
                ))
                .accumulate(db);
            }
        }
    }
}

fn service_secret_hint(role: FileRole) -> &'static str {
    match role {
        FileRole::Go => "secrets.New",
        FileRole::TypeScript => "secret()",
        FileRole::Python => "secrets.Secret",
        FileRole::Rust => "secrets::Secret::new",
        _ => "a secret",
    }
}

fn optional_secret_field_hint(role: FileRole) -> &'static str {
    match role {
        FileRole::Go => "`secrets.OptionalSecret[T]`",
        FileRole::TypeScript => "`OptionalSecret<...>`",
        FileRole::Python => "`OptionalSecret[str]`",
        FileRole::Rust => "`OptionalSecret` (or `Option<Secret>`)",
        _ => "an optional secret type",
    }
}

fn global_secret_hint(role: FileRole) -> &'static str {
    match role {
        FileRole::Go => "secrets.New[string](name, secrets.Config{Scope: secrets.Global})",
        FileRole::TypeScript => "secret(name, { scope: \"global\" })",
        FileRole::Python => "secrets.Secret[str](name, scope=\"global\")",
        FileRole::Rust => "secrets::Secret::new(…).global()",
        _ => "a global secret",
    }
}

fn shared_secret_hint(role: FileRole) -> &'static str {
    match role {
        FileRole::Go => "secrets.New[string](name, secrets.Config{Scope: secrets.Shared})",
        FileRole::TypeScript => "secret(name, { scope: \"shared\" })",
        FileRole::Python => "secrets.Secret[str](name, scope=\"shared\")",
        FileRole::Rust => "secrets::Secret::new(…).shared()",
        _ => "a shared secret",
    }
}

/// How each language declares a shared config, for a diagnostic to name.
fn shared_config_hint(role: FileRole) -> &'static str {
    match role {
        FileRole::Go => "config.New[T](name, config.Options{Scope: config.Shared})",
        FileRole::TypeScript => "config(name, { scope: \"shared\" })",
        FileRole::Python => "config.Config[T](name, scope=\"shared\")",
        FileRole::Rust => "config::Config::new(…).shared()",
        _ => "a shared config",
    }
}

/// Validation of Pub/Sub subscriptions: every one is on a topic the app
/// declares.
///
/// The reference a subscription is written with is a *variable*, which
/// [`crate::queries::app_metadata`] resolves to the topic it holds. One that
/// resolves to nothing is reported here — otherwise the app starts, the
/// subscription is created against a topic nobody publishes to, and no message
/// is ever delivered.
///
/// The resolved names are what this reads, so it asks the metadata rather than
/// re-deriving them.
#[salsa::tracked]
pub fn validate_pubsub_subscriptions(db: &dyn Db, ws: Workspace) {
    let metadata = crate::queries::app_metadata(db, ws);
    // A resolved reference names the topic; an unresolved one still carries the
    // variable it was written as, so a binding that holds a topic counts as
    // naming it. What is left over is a reference to something that is not a
    // topic at all, which is the case worth reporting.
    let mut topics: HashSet<&str> = HashSet::new();
    for r in &metadata.resources {
        if let Resource::PubSubTopic(topic) = &r.resource {
            topics.insert(topic.name.as_str());
            if let Some(bind) = &r.bind_name {
                topics.insert(bind.as_str());
            }
        }
    }

    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            if item.kind(db) != ResourceKind::PubSubSubscription {
                continue;
            }
            // The item's own (unresolved) reference names the resolved topic
            // through the metadata, which is keyed by the same identity.
            let resolved = metadata.resources.iter().find_map(|r| match &r.resource {
                Resource::PubSubSubscription(sub)
                    if r.bind_name == *item.bind_name(db) && sub.name == *item.name(db) =>
                {
                    Some(sub.topic.clone())
                }
                _ => None,
            });
            let Some(topic) = resolved.flatten() else {
                continue;
            };
            if topics.contains(topic.as_str()) {
                continue;
            }
            Diag(
                Diagnostic::error(
                    ErrorCode::UnknownTopic,
                    format!(
                        "Pub/Sub subscription \"{}\" references unknown topic \"{topic}\"",
                        item.name(db),
                    ),
                    Some(item.name_range(db)),
                )
                .with_context(item.context_range(db)),
            )
            .accumulate(db);
        }
    }
}

/// Validation of the app's cron jobs, in whichever language they are declared.
///
/// - A job that runs at an interval runs at the same times every day, laid
///   out from midnight, so the interval must divide the 24 hours of a day
///   evenly.
/// - A job requests its path of the service that declares it, so it must be
///   declared in one, and not in one hosting a gateway, whose process serves
///   the gateway rather than paths of its own (ADR 0008).
#[salsa::tracked]
pub fn validate_cron_jobs(db: &dyn Db, ws: Workspace) {
    // The minutes of a day.
    const DAY: u32 = 24 * 60;

    let services = crate::queries::app_services(db, ws);
    let roots = crate::queries::service_roots(db, ws);
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::CronJob(job) = item.data(db) else {
                continue;
            };
            if let crate::ir::CronJobSchedule::Every { minutes } = job.schedule
                && (minutes == 0 || !DAY.is_multiple_of(minutes))
            {
                // The nearest interval that does, and of two as near, the
                // longer.
                let nearest = (1..=DAY)
                    .rev()
                    .filter(|m| DAY.is_multiple_of(*m))
                    .min_by_key(|m| m.abs_diff(minutes))
                    .expect("1 divides the day");
                Diag(
                    Diagnostic::error(
                        ErrorCode::InvalidCronSchedule,
                        format!(
                            "cron job \"{}\" runs every {}, which does not evenly divide 24 \
                                 hours; try {}",
                            item.name(db),
                            format_minutes(minutes),
                            format_minutes(nearest),
                        ),
                        Some(item.name_range(db)),
                    )
                    .with_context(item.context_range(db)),
                )
                .accumulate(db);
            }
            if let Some(owner) = roots.owner(file.path(db)) {
                // A gateway service's process serves the gateway: there is
                // no path to request of it (ADR 0008).
                if services
                    .iter()
                    .any(|svc| svc.name == owner && svc.gateway.is_some())
                {
                    Diag(
                        Diagnostic::error(
                            ErrorCode::GatewayServiceInbound,
                            format!(
                                "cron job \"{}\" cannot be declared in gateway service \"{owner}\"; \
                                 declare the cron job in another service instead",
                                item.name(db),
                            ),
                            Some(item.name_range(db)),
                        )
                        .with_context(item.context_range(db)),
                    )
                    .accumulate(db);
                }
                continue;
            }
            Diag(
                Diagnostic::error(
                    ErrorCode::InvalidResourceBinding,
                    format!(
                        "cron job \"{}\" must be declared inside a service",
                        item.name(db),
                    ),
                    Some(item.name_range(db)),
                )
                .with_context(item.context_range(db)),
            )
            .accumulate(db);
        }
    }
}

/// Validation of which process of a service runs what (ADR 0014).
///
/// - A subscription's `worker` names a Worker of the service that declares
///   it, which consumes it (ENC0052).
/// - A service with no main process (`"run": "none"`) declares nothing only
///   a main process runs: a cron job, which calls a path the main process
///   serves, or a subscription without a `worker`, which the main process
///   consumes (ENC0053).
#[salsa::tracked]
pub fn validate_workers(db: &dyn Db, ws: Workspace) {
    let services = crate::queries::app_services(db, ws);
    let roots = crate::queries::service_roots(db, ws);
    for &file in ws.files(db) {
        let owner = roots
            .owner(file.path(db))
            .and_then(|name| services.iter().find(|svc| svc.name == name));
        for &item in module_items(db, ws, file) {
            let name = item.name(db);
            let (code, message) = match (item.data(db), owner) {
                (Resource::PubSubSubscription(sub), owner) => match (&sub.worker, owner) {
                    (Some(worker), Some(svc)) if svc.worker(worker).is_none() => (
                        ErrorCode::UnknownWorker,
                        format!(
                            "Pub/Sub subscription \"{name}\" references unknown Worker \"{worker}\" \
                             in service \"{}\"; {}",
                            svc.name,
                            describe_workers(svc),
                        ),
                    ),
                    (Some(worker), None) => (
                        ErrorCode::UnknownWorker,
                        format!(
                            "Pub/Sub subscription \"{name}\" references Worker \"{worker}\", but \
                             is declared outside any service; declare it inside the service that \
                             defines that Worker"
                        ),
                    ),
                    (None, Some(svc)) if !svc.has_main_process() => (
                        ErrorCode::MissingMainProcess,
                        format!(
                            "Pub/Sub subscription \"{name}\" requires a `worker` option because \
                             service \"{}\" has no main process (\"api\": false); {}",
                            svc.name,
                            describe_workers(svc),
                        ),
                    ),
                    _ => continue,
                },
                (Resource::CronJob(_), Some(svc)) if !svc.has_main_process() => (
                    ErrorCode::MissingMainProcess,
                    format!(
                        "cron job \"{name}\" cannot be declared in service \"{}\" because it has \
                         no main process (\"api\": false); declare the cron job in another service \
                         instead",
                        svc.name,
                    ),
                ),
                _ => continue,
            };
            Diag(
                Diagnostic::error(code, message, Some(item.name_range(db)))
                    .with_context(item.context_range(db)),
            )
            .accumulate(db);
        }
    }
}

/// A service's Workers, for an error message: the names a misspelled one
/// may have meant.
fn describe_workers(svc: &crate::ir::Service) -> String {
    let names: Vec<String> = svc
        .workers
        .iter()
        .map(|w| format!("{:?}", w.name))
        .collect();
    match names.as_slice() {
        [] => "it declares no Workers".to_string(),
        [one] => format!("its only Worker is {one}"),
        [rest @ .., last] => format!("its Workers are {} and {last}", rest.join(", ")),
    }
}

/// A number of minutes as a duration: `1h30m`.
fn format_minutes(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
    }
}

/// Validation of the app's metrics, whose scopes are a secret's.
///
/// - A service-scoped metric must be declared inside a service: only that
///   service records to it.
/// - A histogram's buckets are at most [`MAX_BUCKET_BOUNDARIES`], finite and
///   strictly increasing.
/// - Names are unique within their scope: per service for a service-scoped
///   metric, app-wide for shared and global ones together. A shared or global
///   metric is declared once, as a shared secret is, and other code imports
///   the declaration.
/// - A service-scoped metric cannot take the name of a shared or global one.
///   Unlike secrets, the scopes are one namespace where the metrics end up.
/// - A shared or global metric cannot take the exported name of a
///   service-scoped one, `<service>.<name>`.
/// - An exported name is no metric's Encore records, and at most 255
///   characters long.
#[salsa::tracked]
pub fn validate_metrics(db: &dyn Db, ws: Workspace) {
    use crate::ir::{MetricKind, MetricScope};

    let roots = crate::queries::service_roots(db, ws);
    // Keyed as secrets are: the owning service, or `None` for the app's.
    let mut seen: HashMap<(Option<String>, String), Item<'_>> = HashMap::new();
    let mut local: Vec<(Item<'_>, String)> = Vec::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::Metric(metric) = item.data(db) else {
                continue;
            };
            let buckets = match &metric.kind {
                MetricKind::Histogram { buckets } => validate_buckets(buckets),
                _ => Ok(()),
            };
            if let Err(msg) = buckets {
                Diag(
                    Diagnostic::error(
                        ErrorCode::InvalidFieldValue,
                        format!("invalid buckets for metric \"{}\": {msg}", item.name(db)),
                        Some(item.name_range(db)),
                    )
                    .with_context(item.context_range(db)),
                )
                .accumulate(db);
            }
            if let Some(target) = &metric.label_type {
                let invalid = label_type_error(db, ws, file, item.name(db), target);
                if let Some(message) = invalid {
                    Diag(
                        Diagnostic::error(
                            ErrorCode::InvalidConstructorArguments,
                            message,
                            Some(item.name_range(db)),
                        )
                        .with_context(item.context_range(db)),
                    )
                    .accumulate(db);
                }
            }
            let scope = match metric.scope {
                MetricScope::Shared | MetricScope::Global => None,
                MetricScope::Service => {
                    let owner = roots.owner(file.path(db));
                    let Some(owner) = owner else {
                        Diag(
                            Diagnostic::error(
                                ErrorCode::InvalidResourceBinding,
                                format!(
                                    "metric \"{}\" must be declared inside a service, or \
                                     configured with shared or global scope",
                                    item.name(db),
                                ),
                                Some(item.name_range(db)),
                            )
                            .with_context(item.context_range(db)),
                        )
                        .accumulate(db);
                        continue;
                    };
                    local.push((item, owner.to_string()));
                    Some(owner.to_string())
                }
            };

            if let Some(message) = exported_name_error(item.name(db), scope.as_deref()) {
                Diag(
                    Diagnostic::error(
                        ErrorCode::InvalidResourceName,
                        message,
                        Some(item.name_range(db)),
                    )
                    .with_context(item.context_range(db)),
                )
                .accumulate(db);
            }

            let key = (scope.clone(), item.name(db).clone());
            match seen.get(&key) {
                Some(first) => {
                    let where_ = match &scope {
                        Some(svc) => format!("in service \"{svc}\""),
                        None => "as a shared or global metric".to_string(),
                    };
                    duplicate_metric(
                        db,
                        item,
                        *first,
                        format!("metric \"{}\" is already defined {where_}", item.name(db)),
                    );
                }
                None => {
                    seen.insert(key, item);
                }
            }
        }
    }
    validate_named_metrics(db, ws);
    for (item, service) in local {
        if let Some(first) = seen.get(&(None, item.name(db).clone())) {
            duplicate_metric(
                db,
                item,
                *first,
                format!(
                    "metric \"{}\" is already defined as a shared or global metric",
                    item.name(db)
                ),
            );
        }
        let exported = format!("{service}.{}", item.name(db));
        if let Some(app_wide) = seen.get(&(None, exported.clone())) {
            let scope = match app_wide.data(db) {
                Resource::Metric(m) if m.scope == MetricScope::Shared => "shared",
                _ => "global",
            };
            Diag(
                Diagnostic::error(
                    ErrorCode::DuplicateResource,
                    format!(
                        "{scope} metric \"{exported}\" conflicts with the exported name of metric \
                         \"{}\" in service \"{service}\" (service metrics are exported as \
                         \"<service>.<name>\")",
                        item.name(db)
                    ),
                    Some(app_wide.name_range(db)),
                )
                .with_context(app_wide.context_range(db))
                .with_note(
                    format!(
                        "service \"{service}\"'s metric \"{}\" is declared here",
                        item.name(db)
                    ),
                    Some(item.name_range(db)),
                    Some(item.context_range(db)),
                ),
            )
            .accumulate(db);
        }
    }
}

/// The names of the metrics Encore records itself.
const BUILTIN_METRICS: &[&str] = &[
    encore_telemetry::semconv::metric::DB_CLIENT_OPERATION_DURATION,
    encore_telemetry::semconv::metric::ENCORE_PROCESS_CPU_TIME,
    encore_telemetry::semconv::metric::ENCORE_PROCESS_MEMORY_USAGE,
    encore_telemetry::semconv::metric::HTTP_SERVER_REQUEST_DURATION,
];

/// Why metric `name`, of `service` or of the app's, cannot be exported by
/// its name: `<service>.<name>` for a service's own.
fn exported_name_error(name: &str, service: Option<&str>) -> Option<String> {
    let Some(service) = service else {
        return BUILTIN_METRICS
            .contains(&name)
            .then(|| format!("metric \"{name}\" conflicts with a built-in Encore metric"));
    };
    let exported = format!("{service}.{name}");
    let why = if BUILTIN_METRICS.contains(&exported.as_str()) {
        "which conflicts with a built-in Encore metric".to_string()
    } else if name.len() <= MAX_INSTRUMENT_NAME_LENGTH
        && exported.len() > MAX_INSTRUMENT_NAME_LENGTH
    {
        // A longer `name` is the instrument-name rule's to report.
        format!("which exceeds the {MAX_INSTRUMENT_NAME_LENGTH}-character limit")
    } else {
        return None;
    };
    Some(format!(
        "metric \"{name}\" in service \"{service}\" is exported as \"{exported}\", {why}"
    ))
}

/// Reports `named` Binds to metrics that are not a shared or global metric of
/// the kind and labels they state, label values included. A Bind to a name the app declares
/// no metric of is [`crate::usage::validate_named_binds`]'s to report.
fn validate_named_metrics(db: &dyn Db, ws: Workspace) {
    use crate::ir::{LabelValue, MetricKind, MetricScope};

    let kind = |kind: &MetricKind| match kind {
        MetricKind::Counter => "counter",
        MetricKind::UpDownCounter => "up-down counter",
        MetricKind::Histogram { .. } => "histogram",
        MetricKind::Gauge => "gauge",
    };
    let describe = |k: &MetricKind, group: bool| {
        let group = if group { " group" } else { "" };
        format!("{}{group}", kind(k))
    };
    // Each name's first declaration, by whether it is a service's own.
    let mut declarations: HashMap<(bool, &String), (Item<'_>, SourceFile)> = HashMap::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            if let Resource::Metric(metric) = item.data(db) {
                let own = metric.scope == MetricScope::Service;
                declarations
                    .entry((own, item.name(db)))
                    .or_insert((item, file));
            }
        }
    }
    let roots = crate::queries::service_roots(db, ws);
    for &file in ws.files(db) {
        let binds = crate::usage::named_binds(db, ws, file);
        if binds.iter().all(|b| b.metric.is_none()) {
            continue;
        }
        let positions = crate::queries::positions(db, file);
        for bind in binds {
            let Some(named) = &bind.metric else {
                continue;
            };
            let name = &bind.resource.name;
            let range = positions.get(bind.name_node_id.0 as usize).map(|e| e.range);
            if let Some(target) = &named.label_type
                && let Some(message) = label_type_error(db, ws, file, name, target)
            {
                Diag(Diagnostic::error(
                    ErrorCode::InvalidConstructorArguments,
                    message,
                    range,
                ))
                .accumulate(db);
                continue;
            }
            let report = |message: String, declared: Item<'_>| {
                Diag(
                    Diagnostic::error(ErrorCode::UnknownNamedResource, message, range).with_note(
                        "declared here",
                        Some(declared.name_range(db)),
                        Some(declared.context_range(db)),
                    ),
                )
                .accumulate(db);
            };
            let Some(&(declared, declared_file)) = declarations.get(&(false, name)) else {
                if let Some(&(item, own_file)) = declarations.get(&(true, name)) {
                    let service = roots.owner(own_file.path(db)).unwrap_or("");
                    report(
                        format!(
                            "metric \"{name}\" belongs to service \"{service}\"; `named` can only \
                             bind shared or global metrics"
                        ),
                        item,
                    );
                }
                continue;
            };
            let Resource::Metric(metric) = declared.data(db) else {
                continue;
            };
            let group = metric.label_type.is_some();
            let stated = describe(&named.kind, named.label_type.is_some());
            let is = describe(&metric.kind, group);
            if stated != is {
                let scope = match metric.scope {
                    MetricScope::Shared => "shared",
                    MetricScope::Global => "global",
                    MetricScope::Service => "service",
                };
                report(
                    format!(
                        "metric \"{name}\" is bound by name as a {stated}, but was declared as a \
                         {scope} {is}"
                    ),
                    declared,
                );
                continue;
            }
            let (Some(target), Some(declared_target)) = (&named.label_type, &metric.label_type)
            else {
                continue;
            };
            let (Some(labels), Some(declared_labels)) = (
                sorted_metric_labels(db, ws, file, target),
                sorted_metric_labels(db, ws, declared_file, declared_target),
            ) else {
                continue;
            };
            let keys: Vec<&str> = labels.iter().map(|l| l.key.as_str()).collect();
            let declared_keys: Vec<&str> = declared_labels.iter().map(|l| l.key.as_str()).collect();
            if keys != declared_keys {
                report(
                    format!(
                        "metric \"{name}\" is bound by name with labels [{}], but was declared \
                         with [{}]",
                        keys.join(", "),
                        declared_keys.join(", ")
                    ),
                    declared,
                );
                continue;
            }
            let value = |v: LabelValue| match v {
                LabelValue::String => "a string",
                LabelValue::Int => "an integer",
                LabelValue::Bool => "a bool",
            };
            for (label, declared_label) in labels.iter().zip(&declared_labels) {
                let (Some(stated), Some(is)) = (label.value, declared_label.value) else {
                    continue;
                };
                if stated != is {
                    report(
                        format!(
                            "metric \"{name}\" is bound by name with label `{}` as {}, but was \
                             declared as {}",
                            label.key,
                            value(stated),
                            value(is)
                        ),
                        declared,
                    );
                }
            }
        }
    }
}

/// Why the label type `target` of metric `metric`, seen from `file`, is no
/// label type of the file's language.
fn label_type_error(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    metric: &str,
    target: &crate::ir::SymbolRef,
) -> Option<String> {
    match file.role(db) {
        FileRole::TypeScript => crate::ts::labels::metric_labels(db, ws, file, target)
            .err()
            .map(|why| format!("invalid label type for metric \"{metric}\": {why}")),
        FileRole::Go => crate::go::labels::metric_labels(db, ws, file, target)
            .err()
            .map(|why| {
                format!(
                    "the label type of metric \"{metric}\" must be a struct whose fields \
                     are strings, bools and integers: {why}"
                )
            }),
        FileRole::Python => match crate::py::labels::metric_labels(db, ws, file, target) {
            None => Some(unresolved_label_type(db, ws, file, metric, target)),
            Some(labels) => {
                let (crate::ir::SymbolRef::Local(name) | crate::ir::SymbolRef::Import { name, .. }) =
                    target;
                crate::py::labels::duplicate_key(&labels, name)
                    .map(|why| format!("invalid label type for metric \"{metric}\": {why}"))
            }
        },
        _ => crate::queries::metric_labels(db, ws, file, target)
            .is_none()
            .then(|| unresolved_label_type(db, ws, file, metric, target)),
    }
}

/// The labels of the label type `target` names, seen from `file`, sorted by
/// key; `None` if it names none.
fn sorted_metric_labels(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &crate::ir::SymbolRef,
) -> Option<Vec<crate::ir::MetricLabel>> {
    let mut labels = crate::queries::metric_labels(db, ws, file, target)?;
    labels.sort_by(|a, b| a.key.cmp(&b.key));
    Some(labels)
}

fn duplicate_metric<'db>(db: &'db dyn Db, item: Item<'db>, first: Item<'db>, message: String) {
    Diag(
        Diagnostic::error(
            ErrorCode::DuplicateResource,
            message,
            Some(item.name_range(db)),
        )
        .with_context(item.context_range(db))
        .with_note(
            "previously defined here",
            Some(first.name_range(db)),
            Some(first.context_range(db)),
        ),
    )
    .accumulate(db);
}

/// Validation of the app's secrets.
///
/// A secret is scoped to the service that declares it unless it is declared
/// shared, which decides both checks here:
///
/// - a service-scoped secret must be declared inside a service, since the
///   service is half of its identity (its value is stored per service);
/// - names are unique within their scope — per service for service-scoped
///   secrets, app-wide for shared ones. Two services may therefore both declare
///   `APIKey` and hold different values, which is the point of the default.
///
/// A name has one scope across the app: a name declared shared or global
/// cannot also be declared service-scoped, in any service.
///
/// A `named` Bind to a secret (Python's `Secret[str].named("Name")`)
/// declares nothing: it reads the shared secret declared elsewhere, so it must
/// name one. A Bind to a name the app declares no secret of is
/// [`crate::usage::validate_named_binds`]'s to report.
///
/// This needs every service's root directory at once to answer the
/// file-location question, so it lives here rather than in the per-item checks
/// (which is why [`uniqueness_scope`] returns `None` for secrets).
#[salsa::tracked]
pub fn validate_secrets(db: &dyn Db, ws: Workspace) {
    let roots = crate::queries::service_roots(db, ws);
    // Keyed by the secret's scope (the owning service, or `None` for shared) and
    // its name, so the same name in two services does not collide.
    let mut seen: HashMap<(Option<String>, String), Item<'_>> = HashMap::new();
    // The service-scoped secrets, checked against the app-wide names once
    // every secret has been seen.
    let mut local = Vec::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            if item.kind(db) != ResourceKind::Secret {
                continue;
            }
            let Resource::Secret(secret) = item.data(db) else {
                continue;
            };
            if !crate::secrets::is_secret_name(item.name(db)) {
                Diag(
                    Diagnostic::error(
                        ErrorCode::InvalidResourceName,
                        format!(
                            "invalid secret name '{}': must be an identifier — a letter or \
                             underscore, then letters, digits and underscores.",
                            item.name(db),
                        ),
                        Some(item.name_range(db)),
                    )
                    .with_context(item.context_range(db)),
                )
                .accumulate(db);
            }
            let scope = match secret.scope {
                crate::ir::SecretScope::Shared | crate::ir::SecretScope::Global => None,
                crate::ir::SecretScope::Service => {
                    let owner = roots.owner(file.path(db));
                    let Some(owner) = owner else {
                        Diag(
                            Diagnostic::error(
                                ErrorCode::SecretOutsideService,
                                format!(
                                    "secret \"{}\" must be declared inside a service, \
                                     or declared shared with {}",
                                    item.name(db),
                                    shared_secret_hint(file.role(db)),
                                ),
                                Some(item.name_range(db)),
                            )
                            .with_context(item.context_range(db)),
                        )
                        .accumulate(db);
                        continue;
                    };
                    local.push((item, owner.to_string()));
                    Some(owner.to_string())
                }
            };

            let key = (scope.clone(), item.name(db).clone());
            match seen.get(&key) {
                Some(first) => {
                    let name = item.name(db);
                    let where_ = match &scope {
                        Some(svc) => format!("in service \"{svc}\""),
                        None => "as a shared secret".to_string(),
                    };
                    let both_shared = [item, *first].iter().all(|i| {
                        matches!(i.data(db), Resource::Secret(s)
                            if s.scope == crate::ir::SecretScope::Shared)
                    });
                    let hint = match shared_secret_ref_hint(file.role(db), name) {
                        Some(named) if both_shared => {
                            format!("; declare it once, and bind it elsewhere with {named}")
                        }
                        _ => String::new(),
                    };
                    Diag(
                        Diagnostic::error(
                            ErrorCode::DuplicateResource,
                            format!("secret \"{name}\" is already defined {where_}{hint}"),
                            Some(item.name_range(db)),
                        )
                        .with_context(item.context_range(db))
                        .with_note(
                            "previously defined here",
                            Some(first.name_range(db)),
                            Some(first.context_range(db)),
                        ),
                    )
                    .accumulate(db);
                }
                None => {
                    seen.insert(key, item);
                }
            }
        }
    }
    for (item, service) in &local {
        let Some(app_wide) = seen.get(&(None, item.name(db).clone())) else {
            continue;
        };
        let scope = match app_wide.data(db) {
            Resource::Secret(s) if s.scope == crate::ir::SecretScope::Global => "global",
            _ => "shared",
        };
        Diag(
            Diagnostic::error(
                ErrorCode::DuplicateResource,
                format!(
                    "secret \"{name}\" in service \"{service}\" conflicts with a {scope} secret \
                     of the same name; a secret name cannot have multiple scopes across the app",
                    name = item.name(db),
                ),
                Some(item.name_range(db)),
            )
            .with_context(item.context_range(db))
            .with_note(
                format!("the {scope} secret is defined here"),
                Some(app_wide.name_range(db)),
                Some(app_wide.context_range(db)),
            ),
        )
        .accumulate(db);
    }
    for &file in ws.files(db) {
        let binds = crate::usage::named_binds(db, ws, file);
        for bind in binds {
            if bind.resource.kind != ResourceKind::Secret {
                continue;
            }
            let name = &bind.resource.name;
            let (message, declared) = match seen.get(&(None, name.clone())) {
                Some(&app_wide) => match app_wide.data(db) {
                    Resource::Secret(s) if s.scope == crate::ir::SecretScope::Global => (
                        format!(
                            "secret \"{name}\" has global scope, but `named` can only bind shared \
                             secrets; change its scope to shared"
                        ),
                        app_wide,
                    ),
                    _ => continue,
                },
                None => match local.iter().find(|(item, _)| item.name(db) == name) {
                    Some((item, service)) => (
                        format!(
                            "secret \"{name}\" belongs to service \"{service}\"; `named` can only \
                             bind shared secrets"
                        ),
                        *item,
                    ),
                    None => continue,
                },
            };
            let positions = crate::queries::positions(db, file);
            let range = positions.get(bind.name_node_id.0 as usize).map(|e| e.range);
            Diag(
                Diagnostic::error(ErrorCode::UnknownNamedResource, message, range).with_note(
                    "declared here",
                    Some(declared.name_range(db)),
                    Some(declared.context_range(db)),
                ),
            )
            .accumulate(db);
        }
    }
}

/// How a language binds the shared secret `name` declared elsewhere, for a
/// diagnostic to name; `None` for one that has no such form, whose services
/// share a shared secret's declaration instead.
fn shared_secret_ref_hint(role: FileRole, name: &str) -> Option<String> {
    match role {
        FileRole::Python => Some(format!("`Secret[str].named(\"{name}\")`")),
        _ => None,
    }
}

/// Validation of configs: identifier names, a service-scoped config declared
/// inside a service, one declaration per scope and name, and one scope per name
/// across the app — the rules secrets follow. Also derives each config's schema
/// from its type, which reports what the type cannot describe.
///
/// A name has one scope across the app, as a secret's has: a name declared
/// shared or global cannot also be declared service-scoped, in any service.
/// Several services may each declare their own config of one name. So the
/// configs a service is given have distinct names, and the runtime looks one
/// up by its name alone.
#[salsa::tracked]
pub fn validate_configs(db: &dyn Db, ws: Workspace) {
    let roots = crate::queries::service_roots(db, ws);
    let mut seen: HashMap<(Option<String>, String), Item<'_>> = HashMap::new();
    // Each service-scoped config, with its service.
    let mut local: Vec<(Item<'_>, String)> = Vec::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            if item.kind(db) != ResourceKind::Config {
                continue;
            }
            let Resource::Config(config) = item.data(db) else {
                continue;
            };
            let _ = crate::config::config_lowering(db, ws, file, item);
            if !crate::secrets::is_secret_name(item.name(db)) {
                Diag(
                    Diagnostic::error(
                        ErrorCode::InvalidResourceName,
                        format!(
                            "invalid config name '{}': must be an identifier — a letter or \
                             underscore, then letters, digits and underscores.",
                            item.name(db),
                        ),
                        Some(item.name_range(db)),
                    )
                    .with_context(item.context_range(db)),
                )
                .accumulate(db);
            }
            let scope = match config.scope {
                crate::ir::ConfigScope::Shared | crate::ir::ConfigScope::Global => None,
                crate::ir::ConfigScope::Service => {
                    let Some(owner) = roots.owner(file.path(db)) else {
                        Diag(
                            Diagnostic::error(
                                ErrorCode::ConfigOutsideService,
                                format!(
                                    "config \"{}\" must be declared inside a service, or \
                                     declared shared with {}",
                                    item.name(db),
                                    shared_config_hint(file.role(db)),
                                ),
                                Some(item.name_range(db)),
                            )
                            .with_context(item.context_range(db)),
                        )
                        .accumulate(db);
                        continue;
                    };
                    Some(owner.to_string())
                }
            };
            let key = (scope.clone(), item.name(db).clone());
            match seen.get(&key) {
                Some(first) => {
                    let where_ = match &scope {
                        Some(svc) => format!("in service \"{svc}\""),
                        None => "as a shared or global config".to_string(),
                    };
                    Diag(
                        Diagnostic::error(
                            ErrorCode::DuplicateResource,
                            format!("config \"{}\" is already defined {where_}", item.name(db)),
                            Some(item.name_range(db)),
                        )
                        .with_context(item.context_range(db))
                        .with_note(
                            "previously defined here",
                            Some(first.name_range(db)),
                            Some(first.context_range(db)),
                        ),
                    )
                    .accumulate(db);
                }
                None => {
                    if let Some(svc) = &scope {
                        local.push((item, svc.clone()));
                    }
                    seen.insert(key, item);
                }
            }
        }
    }
    for (item, service) in &local {
        let Some(app_wide) = seen.get(&(None, item.name(db).clone())) else {
            continue;
        };
        let scope = match app_wide.data(db) {
            Resource::Config(c) if c.scope == crate::ir::ConfigScope::Global => "global",
            _ => "shared",
        };
        Diag(
            Diagnostic::error(
                ErrorCode::DuplicateResource,
                format!(
                    "config \"{name}\" in service \"{service}\" conflicts with a {scope} config \
                     of the same name; a config name cannot have multiple scopes across the app",
                    name = item.name(db),
                ),
                Some(item.name_range(db)),
            )
            .with_context(item.context_range(db))
            .with_note(
                format!("the {scope} config is defined here"),
                Some(app_wide.name_range(db)),
                Some(app_wide.context_range(db)),
            ),
        )
        .accumulate(db);
    }
}

/// Renders the app's gateway set for an error message, so a typo'd name is
/// answered with the names that *do* exist rather than a bare rejection.
fn describe_gateways(known: &HashSet<String>) -> String {
    let mut names: Vec<&str> = known.iter().map(String::as_str).collect();
    names.sort();
    match names.len() {
        0 => "the app declares no gateways".to_string(),
        1 => format!("the only gateway is {:?}", names[0]),
        _ => format!(
            "the app's gateways are {}",
            names
                .iter()
                .map(|n| format!("{n:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Where the value at `keys` (a key, then a key in its value, and so on) is
/// written in the config file `file`; the whole file when it isn't found.
fn config_value_range(db: &dyn Db, file: SourceFile, keys: &[&str]) -> SourceRange {
    let text = file.text(db);
    let (mut lo, mut hi) = (0u32, text.len() as u32);
    for key in keys {
        let Some((start, end)) = text
            .get(lo as usize..hi as usize)
            .and_then(|object| crate::service::value_range(object, key))
        else {
            return service_file_range(db, file);
        };
        (lo, hi) = (lo + start, lo + end);
    }
    SourceRange::new(file.file_id(db), lo, hi)
}

/// Gateway names in a frontend's `gateways` list must exist in the app, as
/// those expose rules name must ([`validate_expose`]).
fn validate_frontend_gateways(
    db: &dyn Db,
    file: SourceFile,
    frontend: &str,
    gateways: &[String],
    known: &HashSet<String>,
) {
    for gateway in gateways {
        if !known.contains(gateway) {
            Diag(Diagnostic::error(
                ErrorCode::UnknownGateway,
                format!(
                    "frontend \"{frontend}\" consumes unknown gateway {gateway:?}; {}",
                    describe_gateways(known),
                ),
                Some(service_file_range(db, file)),
            ))
            .accumulate(db);
        }
    }
}

/// The name of the frontend whose `root_dir` contains `path`, if any.
fn owning_frontend<'a>(
    frontends: &'a [(crate::ir::Frontend, SourceFile)],
    path: &str,
) -> Option<&'a str> {
    let p = Path::new(path);
    frontends
        .iter()
        .find(|(fe, _)| !fe.root_dir.is_empty() && p.starts_with(&fe.root_dir))
        .map(|(fe, _)| fe.name.as_str())
}

/// Validates that a SQL or ClickHouse database's configured `migrations`
/// directory is inside the directory that declares the database, and exists
/// on disk. Omitting `migrations` is valid (the database simply has no
/// migrations); pointing it outside, or at a directory that does not exist, is
/// an error. The first is checked here, for every language, rather than by
/// each frontend.
///
/// Whether it exists is the workspace's listing of the directory (see
/// [`crate::migrations`]), not the filesystem, so this stays a pure query. A
/// directory that was never listed is not known to be missing, and passes.
fn validate_migrations_dir<'db>(db: &'db dyn Db, ws: Workspace, file: SourceFile, item: Item<'db>) {
    if !matches!(
        item.kind(db),
        ResourceKind::SqlDatabase | ResourceKind::ClickHouseDatabase
    ) {
        return;
    }
    // A ClickHouse database's migrations are in Encore's layout, with no
    // source; its directory is checked as a SQL database's is.
    let (label, name, migrations_path, source) = match item.data(db) {
        Resource::SqlDatabase(sql) => (
            "SQL database",
            &sql.name,
            sql.migrations_path.as_deref(),
            sql.migrations_source.as_deref(),
        ),
        Resource::ClickHouseDatabase(ch) => (
            "ClickHouse database",
            &ch.name,
            ch.migrations_path.as_deref(),
            None,
        ),
        _ => return,
    };
    // Only validate when a migrations directory was configured.
    let Some(migrations_path) = migrations_path else {
        return;
    };
    if let Some(source) = source
        && crate::migrations::Layout::from_source(Some(source)).is_none()
    {
        Diag(
            Diagnostic::error(
                ErrorCode::InvalidConfig,
                format!(
                    "unknown migrations source {source:?} for {label} \"{name}\"; use one of \
                         {}, or omit it for Encore's default {{version}}_{{name}}.up.sql format",
                    crate::migrations::SOURCES
                        .iter()
                        .map(|s| format!("{s:?}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                Some(item.name_range(db)),
            )
            .with_context(item.context_range(db)),
        )
        .accumulate(db);
        return;
    }
    let Some(dir) = resolve_migrations_dir(file.path(db), migrations_path) else {
        Diag(
            Diagnostic::error(
                ErrorCode::MissingMigrationsDir,
                format!(
                    "migrations directory {migrations_path:?} for {label} \"{name}\" is outside \
                     the directory declaring the database; use a relative path inside that directory"
                ),
                Some(item.name_range(db)),
            )
            .with_context(item.context_range(db)),
        )
        .accumulate(db);
        return;
    };
    let missing = ws
        .migrations(db)
        .iter()
        .any(|listed| listed.dir == dir && listed.migrations.is_none());
    if missing {
        Diag(
            Diagnostic::error(
                ErrorCode::MissingMigrationsDir,
                format!(
                    "migrations directory {migrations_path:?} does not exist for {label} \"{name}\""
                ),
                Some(item.name_range(db)),
            )
            .with_context(item.context_range(db)),
        )
        .accumulate(db);
    }
}

/// Intrinsic validation of a single resource, in isolation.
///
/// Reads only the resource's span-free fields for the *decision*; `item.name_range`
/// is read solely to position a diagnostic, and only when one is emitted — so a
/// valid resource records no dependency on its own span and never re-validates
/// on span churn.
#[salsa::tracked]
pub fn validate_resource<'db>(db: &'db dyn Db, item: Item<'db>) {
    // Every language reads tags as written; the rules are checked here, the
    // same for all of them.
    if let Err(msg) = crate::tags::check(item.data(db).tags()) {
        Diag(
            Diagnostic::error(ErrorCode::InvalidTags, msg, Some(item.context_range(db)))
                .with_context(item.context_range(db)),
        )
        .accumulate(db);
    }
    let Some((convention, reserved_prefixes, label)) = name_rule(item.kind(db)) else {
        return;
    };
    let name = item.name(db);
    let result = match convention {
        NameConvention::Resource => validate_resource_name(name, reserved_prefixes),
        NameConvention::Topic => validate_topic_name(name, reserved_prefixes),
        NameConvention::Kebab => validate_kebab_case_name(name, reserved_prefixes),
        NameConvention::Instrument => validate_instrument_name(name),
    };
    if let Err(msg) = result {
        Diag(Diagnostic::error(
            ErrorCode::InvalidResourceName,
            format!("invalid {label} name '{name}': {msg}."),
            Some(item.name_range(db)),
        ))
        .accumulate(db);
    }
}

/// The naming convention a resource kind's name must follow, the prefixes it
/// reserves, and a human label for diagnostics — or `None` for kinds whose
/// primary name isn't a user-chosen resource name (secrets are named after env
/// vars).
fn name_rule(
    kind: ResourceKind,
) -> Option<(NameConvention, &'static [&'static str], &'static str)> {
    use NameConvention::{Instrument, Kebab, Resource, Topic};
    Some(match kind {
        ResourceKind::PubSubTopic => (Topic, &[], "topic"),
        ResourceKind::PubSubSubscription => (Resource, &[], "subscription"),
        ResourceKind::Bucket => (Resource, &[], "bucket"),
        ResourceKind::CronJob => (Resource, &[], "cron job"),
        ResourceKind::RedisDatabase => (Resource, &[], "Redis database"),
        // The `encore_` prefix is reserved for system databases, and so its
        // spelling with `-`, which a deployment may map to it.
        ResourceKind::SqlDatabase => (Resource, &["encore_", "encore-"], "database"),
        // As a SQL database's.
        ResourceKind::ClickHouseDatabase => {
            (Resource, &["encore_", "encore-"], "ClickHouse database")
        }
        ResourceKind::Metric => (Instrument, &[], "metric"),
        // It names a header, `x-encore-meta-ctx-<name>`, and a Pub/Sub
        // attribute; proxies drop a header with `_`. The `encore-` prefix is
        // reserved for the fields Encore declares itself, as the id of the
        // test a request is made for.
        ResourceKind::ContextField => (Kebab, &["encore-"], "context field"),
        // Identifiers, like secrets: checked in [`validate_configs`].
        ResourceKind::Secret | ResourceKind::Config => return None,
    })
}

/// Which characters a resource name may use.
#[derive(Clone, Copy)]
enum NameConvention {
    /// Lowercase letters, digits, `-` and `_`, e.g. `process-orders` or
    /// `orders_db` (parser ADR 0017). A resource's name is never a hostname,
    /// so both separators are allowed; a deployment maps one to the other
    /// where a cloud takes only one of them, which is why two of a kind may
    /// not differ only in them ([`validate_app`]).
    Resource,
    /// A [`Resource`](Self::Resource) name that also admits periods, e.g.
    /// `site.added`.
    ///
    /// Topics alone use this. A topic's name is an *event* name, and dotted
    /// event names are the established convention for them (`site.added`,
    /// `order.shipped`); every broker Encore targets accepts periods in a topic
    /// name, so there is nothing downstream to protect against.
    Topic,
    /// Lowercase words separated by hyphens, e.g. `tenant-id`: a context
    /// field's, which names a header.
    Kebab,
    /// An OTel instrument name, e.g. `http.server.request.duration`: a metric's
    /// name is its instrument's.
    Instrument,
}

/// Cross-resource validation: a resource name must be unique within its scope,
/// counting `-` and `_` as one character.
///
/// Most kinds are unique app-wide; subscriptions are unique per topic. This
/// reads each item's identity (`kind`/`name`) and, for subscriptions, its
/// span-free `data` — never `name_range` except to position a duplicate's
/// diagnostic (and the matching "previously defined here" note). Adding/
/// removing/renaming a resource re-runs it; a config-only or cosmetic edit does
/// not. Note: when a duplicate *does* exist, the first definition's `name_range`
/// is read to place the note, so a cosmetic edit shifting that span re-runs this
/// query — acceptable, since it only happens while an error is outstanding.
#[salsa::tracked]
pub fn validate_app<'db>(db: &'db dyn Db, ws: Workspace) {
    let mut seen: HashMap<(ResourceKind, String, String), Item<'db>> = HashMap::new();
    for file in ws.files(db) {
        for &item in module_items(db, ws, *file) {
            let Some(scope) = uniqueness_scope(db, item) else {
                continue;
            };
            // `-` and `_` are one character here: a deployment maps one to
            // the other where a cloud takes only one of them (ADR 0017).
            let key = (item.kind(db), scope, item.name(db).replace('-', "_"));
            match seen.get(&key) {
                Some(first) => {
                    Diag(
                        Diagnostic::error(
                            ErrorCode::DuplicateResource,
                            duplicate_message(db, item, first.name(db), file.role(db)),
                            Some(item.name_range(db)),
                        )
                        .with_context(item.context_range(db))
                        .with_note(
                            "previously defined here",
                            Some(first.name_range(db)),
                            Some(first.context_range(db)),
                        ),
                    )
                    .accumulate(db);
                }
                None => {
                    seen.insert(key, item);
                }
            }
        }
    }
}

/// Reports a malformed `encore.app.json`.
///
/// Its own query, and the only place the failure is reported, so that the
/// message is accumulated exactly once however many readers the manifest has.
/// [`crate::queries::app_manifest`] stays silent for the same reason: a reader
/// would otherwise have to know whether someone else had already said it.
///
/// This reports the raw serde message: it names the key and the position, which
/// is the actionable part.
/// The experimental features there were, as encore.app.json's `features`
/// named them, that are now available to every app: naming one is a warning,
/// not an error, so apps that still do keep parsing (ADR 0015).
const STABILIZED_FEATURES: [&str; 2] = ["workers", "clickhouse"];

#[salsa::tracked]
pub fn validate_app_manifest(db: &dyn Db, ws: Workspace) {
    let Some(file) = crate::queries::app_manifest_file(db, ws) else {
        return;
    };
    if let Err(e) = encore_lib::manifest::AppManifest::parse(file.text(db)) {
        let at = crate::queries::json_error_offset(file.text(db), &e);
        Diag(Diagnostic::error(
            ErrorCode::InvalidConfig,
            format!("invalid encore.app.json: {e}"),
            Some(SourceRange::new(file.file_id(db), at, at)),
        ))
        .accumulate(db);
        return;
    }
    // Experimental features it opts into (ADR 0015). There are none left:
    // those that were are available to every app, and naming one does
    // nothing.
    let text = file.text(db);
    let manifest = encore_lib::manifest::AppManifest::parse(text).unwrap_or_default();
    let standard = encore_lib::manifest::hujson::standardize(text);
    let ranges = feature_ranges(&standard);
    for (i, name) in manifest.features.iter().enumerate() {
        let quoted = format!("\"{name}\"");
        let (lo, hi) = ranges.get(i).copied().unwrap_or((0, 0));
        let range = Some(SourceRange::new(file.file_id(db), lo, hi));
        let diagnostic = if STABILIZED_FEATURES.contains(&name.as_str()) {
            Diagnostic::warning(
                ErrorCode::DeprecatedConfig,
                format!(
                    "{quoted} in encore.app.json's `features` has no effect: it is no longer \
                     experimental and is available to every app; remove it"
                ),
                range,
            )
        } else {
            Diagnostic::error(
                ErrorCode::InvalidConfig,
                format!(
                    "unknown experimental feature {quoted} in encore.app.json; there are no \
                     experimental features"
                ),
                range,
            )
        };
        Diag(diagnostic).accumulate(db);
    }
    // Encore v1's app-wide CORS policy, which nothing reads.
    let has_global_cors = serde_json::from_str::<serde_json::Value>(&standard)
        .ok()
        .is_some_and(|v| v.get("global_cors").is_some());
    if has_global_cors {
        let at = text.find("\"global_cors\"").unwrap_or(0) as u32;
        Diag(Diagnostic::warning(
            ErrorCode::DeprecatedConfig,
            "`global_cors` is deprecated and has no effect; configure CORS in each gateway's \
             `cors` section in encore.gateway.json or in the service's `gateway` section instead",
            Some(SourceRange::new(
                file.file_id(db),
                at,
                at + "\"global_cors\"".len() as u32,
            )),
        ))
        .accumulate(db);
    }
}

/// The byte range of each entry of `features` in an encore.app.json's
/// `standard` text (comments blanked, so offsets are the file's), in order.
/// Empty when it has no `features` array.
fn feature_ranges(standard: &str) -> Vec<(u32, u32)> {
    let Some((lo, hi)) = crate::service::value_range(standard, "features") else {
        return Vec::new();
    };
    let array = &standard[lo as usize..hi as usize];
    let Ok(entries) = serde_json::from_str::<Vec<&serde_json::value::RawValue>>(array) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .map(|entry| {
            // Each raw entry borrows from `array`, so its offset is where it is
            // written.
            let start = lo as usize + (entry.get().as_ptr() as usize - array.as_ptr() as usize);
            (start as u32, (start + entry.get().len()) as u32)
        })
        .collect()
}

/// Cross-file validation: service names must be unique across the app.
///
/// Calls [`service`] on every file (it no-ops for non-service files), which also
/// pulls each into this query's subtree so the parse diagnostics it accumulates
/// are collected alongside these. The second and later definitions of a name are
/// flagged, with a note pointing back at the first. Adding/removing/renaming a
/// service re-runs this; editing a service's file without changing its parsed
/// name does not.
#[salsa::tracked]
pub fn validate_services(db: &dyn Db, ws: Workspace) {
    let mut seen: HashMap<String, SourceFile> = HashMap::new();
    // (name, root_dir, file), for the nesting check below.
    let mut roots: Vec<(String, String, SourceFile)> = Vec::new();
    for &file in ws.files(db) {
        let Some(svc) = service(db, file) else {
            continue;
        };
        roots.push((svc.name.clone(), svc.root_dir.clone(), file));
        match seen.get(&svc.name) {
            Some(&first) => {
                Diag(
                    Diagnostic::error(
                        ErrorCode::DuplicateService,
                        format!("service \"{}\" is already defined", svc.name),
                        Some(service_file_range(db, file)),
                    )
                    .with_note(
                        "previously defined here",
                        Some(service_file_range(db, first)),
                        None,
                    ),
                )
                .accumulate(db);
            }
            None => {
                seen.insert(svc.name, file);
            }
        }
    }

    // A directory belongs to exactly one service. Nesting two of them leaves
    // every question about a file inside the inner one with two answers — which
    // service owns it, which service's endpoint names it shares, which build it
    // is part of.
    for (i, (a_name, a_root, a_file)) in roots.iter().enumerate() {
        for (b_name, b_root, b_file) in roots.iter().skip(i + 1) {
            if !nested(a_root, b_root) {
                continue;
            }
            Diag(
                Diagnostic::error(
                    ErrorCode::OverlappingRoots,
                    format!(
                        "services \"{a_name}\" and \"{b_name}\" have overlapping root \
                         directories; exactly one service may claim a directory"
                    ),
                    Some(service_file_range(db, *b_file)),
                )
                .with_note(
                    "the other service is defined here",
                    Some(service_file_range(db, *a_file)),
                    None,
                ),
            )
            .accumulate(db);
        }
    }
}

/// Validation of the app's domains: a domain is not inside a service, whose
/// files are all that service's, and no two domains in the same domain (or
/// in none) have the same name, which would give them the same id.
#[salsa::tracked]
pub fn validate_domains(db: &dyn Db, ws: Workspace) {
    let services = crate::queries::app_services(db, ws);
    let mut declared = Vec::new();
    for &file in ws.files(db) {
        let Some(domain) = crate::queries::domain(db, file) else {
            continue;
        };
        if let Some(svc) = crate::queries::inside_service(services, &domain.root_dir) {
            Diag(Diagnostic::error(
                ErrorCode::InvalidDomain,
                format!(
                    "domain \"{}\" cannot be declared inside the directory of service \"{}\"; \
                     move encore.domain.json to the service's root directory or above it",
                    domain.name, svc.name
                ),
                Some(service_file_range(db, file)),
            ))
            .accumulate(db);
            continue;
        }
        declared.push((domain, file));
    }
    // Two domains clash when their names match and the innermost other
    // domain around each is the same one.
    let mut seen: HashMap<(Option<String>, String), SourceFile> = HashMap::new();
    for (domain, file) in &declared {
        let parent = crate::queries::innermost_domain(
            declared.iter().map(|(d, _)| d),
            &domain.root_dir,
            false,
        )
        .map(|p| p.root_dir.clone());
        match seen.get(&(parent.clone(), domain.name.clone())) {
            Some(&first) => {
                Diag(
                    Diagnostic::error(
                        ErrorCode::DuplicateDomain,
                        format!(
                            "domain \"{}\" is already declared {}",
                            domain.name,
                            if parent.is_some() {
                                "in the same domain"
                            } else {
                                "at the top level"
                            }
                        ),
                        Some(service_file_range(db, *file)),
                    )
                    .with_note(
                        "previously declared here",
                        Some(service_file_range(db, first)),
                        None,
                    ),
                )
                .accumulate(db);
            }
            None => {
                seen.insert((parent, domain.name.clone()), *file);
            }
        }
    }
}

/// Whether one root directory contains the other (or they are the same).
///
/// Empty roots are skipped: a config file with no parent directory has no
/// directory to compare, and treating it as the app root would make it overlap
/// with everything.
fn nested(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && (Path::new(a).starts_with(b) || Path::new(b).starts_with(a))
}

/// Validation of the services' `api` config: missing spec files (filesystem,
/// like [`validate_migrations_dir`]), duplicate endpoint names, and route
/// conflicts. (Unknown names in `clients` are reported by the usage analysis,
/// [`crate::usage::file_usages`].)
#[salsa::tracked]
pub fn validate_service_apis(db: &dyn Db, ws: Workspace) {
    // What the existence checks below find on the disk, so that they run
    // again when it changes.
    let _ = ws.spec_dirs(db);
    for &file in ws.files(db) {
        let Some(svc) = service(db, file) else {
            continue;
        };
        let anchor = service_file_range(db, file);

        validate_api_files(db, file, &svc);
        validate_api_names(db, anchor, &svc);
        crate::queries::framework_diagnostics(db, ws, file);
        if let Some(api) = service_api(db, ws, file) {
            validate_endpoints(db, anchor, &svc, &api);
        }
    }

    // App-level include roots must exist as directories.
    if let Some(manifest) = ws
        .files(db)
        .iter()
        .find(|f| f.role(db) == FileRole::AppManifest)
    {
        let anchor = SourceRange::new(manifest.file_id(db), 0, manifest.text(db).len() as u32);
        for dir in app_proto_includes(db, ws) {
            if !std::path::Path::new(dir).is_dir() {
                Diag(Diagnostic::error(
                    ErrorCode::MissingApiSpecFile,
                    format!("\"api\".\"protos\" include root {dir:?} is not a directory"),
                    Some(anchor),
                ))
                .accumulate(db);
            }
        }
    }
}

/// Validates consumer-declared GraphQL query configs (`clients[].graphql` and
/// `gateways[].graphql`) across services, suites, and frontends:
/// - Target service/gateway actually declares the referenced GraphQL API(s)
/// - Shorthand string/array is unambiguous (exactly one GraphQL API)
/// - Every pattern matches at least one `.graphql` file in the workspace
#[salsa::tracked]
fn validate_client_graphql(db: &dyn Db, ws: Workspace) {
    let services_idx = crate::clients::service_index(db, ws);

    let known_gws = known_gateways(db, ws);
    for &file in ws.files(db) {
        if let Some(svc) = service(db, file) {
            let anchor = service_file_range(db, file);
            for (target_name, cfg) in &svc.client_graphql {
                validate_service_graphql_cfg(
                    db,
                    ws,
                    &svc.root_dir,
                    anchor,
                    target_name,
                    cfg,
                    services_idx,
                );
            }
            if let Some(fe) = &svc.frontend {
                for (gw_name, cfg) in &fe.gateway_graphql {
                    validate_gateway_graphql_cfg(
                        db,
                        ws,
                        &svc.root_dir,
                        anchor,
                        gw_name,
                        cfg,
                        &known_gws,
                    );
                }
            }
        }
        if let Some(fe) = frontend(db, file) {
            let anchor = service_file_range(db, file);
            for (gw_name, cfg) in &fe.gateway_graphql {
                validate_gateway_graphql_cfg(
                    db,
                    ws,
                    &fe.root_dir,
                    anchor,
                    gw_name,
                    cfg,
                    &known_gws,
                );
            }
        }
    }

    for (suite, file) in crate::queries::app_suites(db, ws) {
        let anchor = service_file_range(db, *file);
        for (target_name, cfg) in &suite.client_graphql {
            validate_service_graphql_cfg(
                db,
                ws,
                &suite.root_dir,
                anchor,
                target_name,
                cfg,
                services_idx,
            );
        }
        for (gw_name, cfg) in &suite.gateway_graphql {
            validate_gateway_graphql_cfg(db, ws, &suite.root_dir, anchor, gw_name, cfg, &known_gws);
        }
    }
}

fn validate_service_graphql_cfg(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    anchor: SourceRange,
    target_name: &str,
    cfg: &crate::ir::ClientGraphQl,
    services_idx: &std::collections::BTreeMap<String, SourceFile>,
) {
    let Some(&target_file) = services_idx.get(target_name) else {
        return; // Unknown service is already diagnosed by usage/suite validation.
    };
    let Some(target_svc) = service(db, target_file) else {
        return;
    };
    let gql_apis: Vec<&str> = target_svc
        .api
        .iter()
        .filter_map(|e| match e {
            ApiEntry::GraphQl(g) => Some(g.name.as_str()),
            _ => None,
        })
        .collect();
    validate_client_graphql_against_apis(
        db,
        ws,
        consumer_root,
        anchor,
        target_name,
        &gql_apis,
        cfg,
    );
}

fn validate_gateway_graphql_cfg(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    anchor: SourceRange,
    gw_name: &str,
    cfg: &crate::ir::GatewayGraphQl,
    known_gws: &HashSet<String>,
) {
    if !known_gws.contains(gw_name) {
        return; // Unknown gateway is already diagnosed by gateway validation.
    }
    let surface = crate::clients::gateway_surfaces(db, ws, gw_name.to_string());
    match cfg {
        crate::ir::GatewayGraphQl::Single(patterns) => {
            let mut gql_apis: Vec<String> = Vec::new();
            for target in &surface.services {
                for spec in &target.surface.specs {
                    if matches!(spec.content, crate::ir::SpecContent::GraphQl { .. }) {
                        gql_apis.push(format!("{}.{}", target.surface.service, spec.name));
                    }
                }
            }
            if gql_apis.is_empty() {
                Diag(Diagnostic::error(
                    ErrorCode::MissingApiSpecFile,
                    format!(
                        "\"gateways\" entry for {gw_name:?} configures \"graphql\" queries, but gateway {gw_name:?} exposes no GraphQL API"
                    ),
                    Some(anchor),
                ))
                .accumulate(db);
                return;
            }
            if gql_apis.len() > 1 {
                Diag(Diagnostic::error(
                    ErrorCode::MissingApiSpecFile,
                    format!(
                        "\"gateways\" entry for {gw_name:?} uses shorthand \"graphql\", but gateway {gw_name:?} exposes multiple GraphQL APIs ({}); key \"graphql\" by service name",
                        gql_apis.join(", ")
                    ),
                    Some(anchor),
                ))
                .accumulate(db);
                return;
            }
            check_query_patterns(db, ws, consumer_root, anchor, patterns);
        }
        crate::ir::GatewayGraphQl::ByService(by_service) => {
            for (svc_name, client_cfg) in by_service {
                let Some(target) = surface
                    .services
                    .iter()
                    .find(|t| t.surface.service == *svc_name)
                else {
                    Diag(Diagnostic::error(
                        ErrorCode::MissingApiSpecFile,
                        format!(
                            "\"gateways\" entry for {gw_name:?} configures \"graphql\" for service {svc_name:?}, which is not exposed on gateway {gw_name:?}"
                        ),
                        Some(anchor),
                    ))
                    .accumulate(db);
                    continue;
                };
                let gql_apis: Vec<&str> = target
                    .surface
                    .specs
                    .iter()
                    .filter(|s| matches!(s.content, crate::ir::SpecContent::GraphQl { .. }))
                    .map(|s| s.name.as_str())
                    .collect();
                validate_client_graphql_against_apis(
                    db,
                    ws,
                    consumer_root,
                    anchor,
                    svc_name,
                    &gql_apis,
                    client_cfg,
                );
            }
        }
    }
}

fn validate_client_graphql_against_apis(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    anchor: SourceRange,
    target_name: &str,
    gql_apis: &[&str],
    cfg: &crate::ir::ClientGraphQl,
) {
    match cfg {
        crate::ir::ClientGraphQl::Single(patterns) => {
            if gql_apis.is_empty() {
                Diag(Diagnostic::error(
                    ErrorCode::MissingApiSpecFile,
                    format!(
                        "\"clients\" entry for {target_name:?} configures \"graphql\" queries, but service {target_name:?} declares no GraphQL API"
                    ),
                    Some(anchor),
                ))
                .accumulate(db);
                return;
            }
            if gql_apis.len() > 1 {
                Diag(Diagnostic::error(
                    ErrorCode::MissingApiSpecFile,
                    format!(
                        "\"clients\" entry for {target_name:?} uses shorthand \"graphql\", but service {target_name:?} declares multiple GraphQL APIs ({}); key \"graphql\" by API name",
                        gql_apis.join(", ")
                    ),
                    Some(anchor),
                ))
                .accumulate(db);
                return;
            }
            check_query_patterns(db, ws, consumer_root, anchor, patterns);
        }
        crate::ir::ClientGraphQl::ByApi(by_api) => {
            for (api_name, patterns) in by_api {
                if !gql_apis.contains(&api_name.as_str()) {
                    Diag(Diagnostic::error(
                        ErrorCode::MissingApiSpecFile,
                        format!(
                            "\"clients\" entry for {target_name:?} configures \"graphql\" for API {api_name:?}, but service {target_name:?} has no GraphQL API named {api_name:?}"
                        ),
                        Some(anchor),
                    ))
                    .accumulate(db);
                    continue;
                }
                check_query_patterns(db, ws, consumer_root, anchor, patterns);
            }
        }
    }
}

fn check_query_patterns(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    anchor: SourceRange,
    patterns: &[String],
) {
    for pat in patterns {
        if !crate::graphql_queries::pattern_has_matches(db, ws, consumer_root, pat) {
            let kind = if crate::graphql_queries::is_glob(pat) {
                "GraphQL query glob"
            } else {
                "GraphQL query path"
            };
            Diag(Diagnostic::error(
                ErrorCode::MissingApiSpecFile,
                format!("{kind} {pat:?} matched no .graphql files"),
                Some(anchor),
            ))
            .accumulate(db);
        }
    }
}

/// Filesystem existence checks for a service's `api` entries. Deliberately a
/// plain (untracked) helper: the files' existence is not a salsa input, so
/// this re-runs whenever `check` does. Content problems are pure-query diagnostics; only "does it exist" is
/// answered here (discovery quietly skips missing references, so the pure
/// side cannot distinguish missing from not-ingested).
fn validate_api_files(db: &dyn Db, file: SourceFile, svc: &crate::ir::Service) {
    let root = std::path::Path::new(&svc.root_dir);
    let anchor = service_file_range(db, file);
    let missing = |index: usize, field: &str, rel: &str, what: &str| {
        Diag(Diagnostic::error(
            ErrorCode::MissingApiSpecFile,
            format!("\"api\".\"specs\"[{index}].{field}: {what} {rel:?} does not exist (resolved relative to the service root)"),
            Some(anchor),
        ))
        .accumulate(db);
    };
    for (i, entry) in svc.api.iter().enumerate() {
        match entry {
            ApiEntry::OpenApi(e) => {
                if !crate::discover::resolve_spec_path(root, &e.spec).is_file() {
                    missing(i, "spec", &e.spec, "spec file");
                }
            }
            ApiEntry::GraphQl(e) => {
                if !crate::discover::resolve_spec_path(root, &e.schema).is_file() {
                    missing(i, "schema", &e.schema, "schema file");
                }
            }
            // No document, so no file to look for.
            ApiEntry::Http(_) | ApiEntry::Encore(_) => {}
            ApiEntry::Grpc(e) => {
                let dir = crate::discover::resolve_spec_path(root, &e.protos);
                if !dir.is_dir() {
                    missing(i, "protos", &e.protos, "protos directory");
                } else if !has_proto_file(&dir) {
                    Diag(Diagnostic::error(
                        ErrorCode::MissingApiSpecFile,
                        format!(
                            "\"api\".\"specs\"[{i}].protos: no .proto files found under {:?}",
                            e.protos
                        ),
                        Some(anchor),
                    ))
                    .accumulate(db);
                }
            }
        }
    }
}

/// A referenced API spec directory as last looked at: see
/// [`Workspace::spec_dirs`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct SpecDirState {
    /// Its absolute path.
    pub dir: String,
    /// Whether it is a directory.
    pub is_dir: bool,
    /// Whether a `.proto` file is under it.
    pub has_protos: bool,
}

impl SpecDirState {
    /// Looks at `dir` on the disk.
    pub fn look(dir: &std::path::Path) -> Self {
        let is_dir = dir.is_dir();
        Self {
            dir: dir.to_string_lossy().into_owned(),
            is_dir,
            has_protos: is_dir && has_proto_file(dir),
        }
    }
}

/// A service's `api` entries must have distinct names: the services that
/// depend on it get a client per entry, named after it. One diagnostic per
/// entry whose name an earlier entry has.
fn validate_api_names(db: &dyn Db, anchor: SourceRange, svc: &crate::ir::Service) {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (i, entry) in svc.api.iter().enumerate() {
        let Some(name) = entry.name() else {
            continue;
        };
        let Some(&prev) = seen.get(name) else {
            seen.insert(name, i);
            continue;
        };
        // Two entries of one type without a `name` are the likely way here:
        // say what such an entry is called.
        let by_type = |e: &ApiEntry| !matches!(e, ApiEntry::Http(_)) && e.kind() == name;
        let why = if by_type(&svc.api[prev]) && by_type(entry) {
            " (an entry without a \"name\" is named after its type)"
        } else {
            ""
        };
        Diag(Diagnostic::error(
            ErrorCode::DuplicateApiName,
            format!(
                "\"api\".\"specs\"[{prev}] and \"api\".\"specs\"[{i}] in service \"{}\" both have \
                 the name {name:?}{why}; API spec names must be unique within a service, so set a \
                 distinct \"name\" on one of them",
                svc.name,
            ),
            Some(anchor),
        ))
        .accumulate(db);
    }
}

/// Whether any `.proto` file exists under `dir` (recursively).
fn has_proto_file(dir: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(ft)
                if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("proto") =>
            {
                return true;
            }
            Ok(ft) if ft.is_dir() && has_proto_file(&path) => return true,
            _ => {}
        }
    }
    false
}

/// The pure spec-derived checks: endpoint names must be unique within the
/// service (they key the metadata endpoint map), and routes must not overlap.
///
/// Route conflicts use a per-HTTP-method `matchit` router — the same technique
/// as the legacy tsparser (`tsparser/src/app/mod.rs`): `matchit`'s insert-time
/// `Conflict` error *is* the overlap analysis, including parameter-shape
/// collisions like `/users/{id}` vs `/users/{name}`. All of a service's specs
/// feed the same routers, so cross-spec conflicts (an OpenAPI operation on
/// `POST /graphql` vs a GraphQL mount) are caught too.
/// The path the gateway's own endpoints are under: `/__encore/healthz`, and
/// Pub/Sub pushes at `/__encore/pubsub/push/<rid>`.
const RESERVED_PREFIX: &str = "/__encore";

fn validate_endpoints(
    db: &dyn Db,
    anchor: SourceRange,
    svc: &crate::ir::Service,
    api: &ServiceApi,
) {
    // Whether an entry's one endpoint is named by the entry, whose name
    // [`validate_api_names`] already checks.
    let named_by_entry = |spec_index: u32| {
        matches!(
            svc.api.get(spec_index as usize),
            Some(ApiEntry::GraphQl(_) | ApiEntry::Http(_))
        )
    };
    // Duplicate names and tag validation.
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for spec in &api.specs {
        for ep in &spec.endpoints {
            if let Err(msg) = crate::tags::check(&ep.kv_tags) {
                Diag(Diagnostic::error(
                    ErrorCode::InvalidTags,
                    format!("endpoint {:?} of service {:?}: {msg}", ep.name, api.service),
                    Some(anchor),
                ))
                .accumulate(db);
            }
            match seen.get(ep.name.as_str()) {
                Some(prev) if named_by_entry(*prev) && named_by_entry(ep.spec_index) => {}
                Some(prev) => {
                    let places = if *prev == ep.spec_index {
                        format!("twice by \"api\".\"specs\"[{}]", ep.spec_index)
                    } else {
                        format!(
                            "by both \"api\".\"specs\"[{prev}] and \"api\".\"specs\"[{}]",
                            ep.spec_index
                        )
                    };
                    Diag(Diagnostic::error(
                        ErrorCode::DuplicateEndpoint,
                        format!(
                            "endpoint name {:?} is used {places} of service \"{}\"; endpoint names must be unique within a service",
                            ep.name, api.service
                        ),
                        Some(anchor),
                    ))
                    .accumulate(db);
                }
                None => {
                    seen.insert(&ep.name, ep.spec_index);
                }
            }
        }
    }

    // Routes under the gateway's own: it answers those itself, before
    // routing, so an endpoint there would never be reached. A catch-all
    // above them, such as a passthrough on `/`, is still fine: it gets every
    // other path.
    for spec in &api.specs {
        for ep in &spec.endpoints {
            let route = ep.encoding.route().template;
            if route == RESERVED_PREFIX || route.starts_with(&format!("{RESERVED_PREFIX}/")) {
                Diag(Diagnostic::error(
                    ErrorCode::ReservedRoute,
                    format!(
                        "endpoint {:?} in service \"{}\" uses reserved path prefix \
                         {RESERVED_PREFIX} ({route}); choose a different path",
                        ep.name, api.service
                    ),
                    Some(anchor),
                ))
                .accumulate(db);
            }
        }
    }

    // Route conflicts, per method.
    let mut routers: HashMap<&str, matchit::Router<String>> = HashMap::new();
    for spec in &api.specs {
        for ep in &spec.endpoints {
            let claimed = ep.encoding.route();
            let route = claimed.template;
            let normalized = crate::ir::normalize_template(&route);
            for method in claimed.methods {
                let router = routers.entry(method).or_default();
                if let Err(err) = router.insert(&normalized, ep.name.clone()) {
                    let message = match &err {
                        matchit::InsertError::Conflict { with } => {
                            let prev = router
                                .at(with)
                                .map(|m| m.value.as_str())
                                .unwrap_or("another endpoint");
                            format!(
                                "endpoints {prev:?} and {:?} of service \"{}\" have conflicting routes ({method} {route})",
                                ep.name, api.service
                            )
                        }
                        _ => format!(
                            "endpoint {:?} of service \"{}\": invalid route {method} {route}: {err}",
                            ep.name, api.service
                        ),
                    };
                    Diag(Diagnostic::error(
                        ErrorCode::ConflictingRoutes,
                        message,
                        Some(anchor),
                    ))
                    .accumulate(db);
                }
            }
        }
    }
}

/// Route conflicts *across* services, per gateway.
///
/// [`validate_service_apis`] catches two endpoints of the same service
/// colliding. This catches the other half: two services both exposing
/// `GET /users/{id}` on the `api` gateway. The gateway routes by method and
/// path alone — that is the point of it, so a caller's URL need not name a
/// service — which means one route can belong to exactly one service.
///
/// Scoped per gateway, because that is the unit that has to decide: the same
/// route on `api` and on `admin` is fine, since neither table sees the other.
/// Endpoints exposed on no gateway are unreachable and cannot collide.
#[salsa::tracked]
pub fn validate_expose(db: &dyn Db, ws: Workspace) {
    /// One route a rule gives a gateway, as the gateway will see it.
    struct Claim {
        service: String,
        src: String,
        dst: String,
        /// Where the rule is: its file, and the list it is in.
        file: SourceFile,
        keys: &'static [&'static str],
    }

    let gateways: HashMap<String, (crate::ir::Gateway, SourceFile)> = declared_gateways(db, ws)
        .into_iter()
        .map(|(gw, file)| (gw.name.clone(), (gw, file)))
        .collect();
    let known: HashSet<String> = gateways.keys().cloned().collect();
    let services = crate::clients::service_index(db, ws);
    let at = |file: SourceFile, keys: &[&str]| match keys {
        [] => service_file_range(db, file),
        keys => config_value_range(db, file, keys),
    };
    let error = |code: ErrorCode, message: String, file: SourceFile, keys: &[&str]| {
        Diag(
            Diagnostic::error(code, message, Some(at(file, keys)))
                .with_context(service_file_range(db, file)),
        )
        .accumulate(db);
    };

    // A bare `expose` on a framework endpoint names no gateway, and an app
    // has no default to put it on.
    for (name, &file) in services.iter() {
        let Some(api) = crate::queries::framework_api(db, ws, file) else {
            continue;
        };
        if let Some(ep) = api
            .endpoints
            .iter()
            .find(|ep| ep.expose == encore_apimodel::Expose::Default)
        {
            let fix = match service(db, file).map(|s| s.lang) {
                Some(crate::ir::ServiceLang::Go) => {
                    "name its gateways in `Expose`, as `Expose: []string{\"api\"}`, or"
                }
                _ => "remove `expose: true` and",
            };
            error(
                ErrorCode::DefaultGateway,
                format!(
                    "endpoint {:?} of service \"{name}\" is exposed without naming a gateway \
                     (apps have no default gateway); {fix} route it in \"api\".\"expose\", \
                     e.g. {{ \"gateway\": \"api\", \"path\": {:?} }}",
                    ep.name,
                    crate::queries::framework_template_of(ep),
                ),
                file,
                &[],
            );
        }
    }

    // A framework endpoint's `expose=` routes its template for its methods,
    // but the service picks the endpoint a request reaches: a private one the
    // template also takes would answer the gateway's requests (`/items/admin`
    // under an exposed `/items/{id}`, as `/items/%61dmin` too, which no
    // gateway route could tell apart). One a config rule on the gateway
    // routes whole is exposed already.
    let rules = crate::queries::declared_rules(db, ws);
    for (name, &file) in services.iter() {
        let Some(api) = crate::queries::framework_api(db, ws, file) else {
            continue;
        };
        let exposes = |ep: &encore_apimodel::Endpoint, gateway: &str| match &ep.expose {
            encore_apimodel::Expose::Gateways(names) => names.iter().any(|g| g == gateway),
            _ => false,
        };
        for ep in &api.endpoints {
            let encore_apimodel::Expose::Gateways(gateways) = &ep.expose else {
                continue;
            };
            let template = crate::queries::framework_template_of(ep);
            let methods = crate::queries::framework_methods(ep);
            for gateway in gateways {
                let routed_by_config = |path: &str| {
                    rules.iter().any(|r| {
                        r.methods.is_empty()
                            && &r.gateway == gateway
                            && &r.service == name
                            && match &r.route {
                                crate::ir::ExposeRoute::Path(dst)
                                | crate::ir::ExposeRoute::Rewrite { dst, .. } => {
                                    crate::expose::includes(dst, path)
                                }
                                crate::ir::ExposeRoute::Grpc(_) => false,
                            }
                    })
                };
                for other in &api.endpoints {
                    let other_template = crate::queries::framework_template_of(other);
                    if exposes(other, gateway)
                        || !crate::expose::methods_meet(
                            &methods,
                            &crate::queries::framework_methods(other),
                        )
                        || !crate::expose::overlap(&template, &other_template)
                        || (crate::expose::includes(&other_template, &template)
                            && !crate::expose::includes(&template, &other_template))
                        || routed_by_config(&other_template)
                    {
                        continue;
                    }
                    error(
                        ErrorCode::InvalidExposeRule,
                        format!(
                            "endpoint {:?} of service \"{name}\" is private, but gateway \
                             {gateway:?} would send it requests: endpoint {:?} exposes {} \
                             {template} there, which takes {other_template} too; expose {:?} \
                             on {gateway:?} as well, or give it a path {:?} doesn't match",
                            other.name,
                            ep.name,
                            ep.methods.join(","),
                            other.name,
                            ep.name,
                        ),
                        file,
                        &[],
                    );
                }
            }
        }
    }

    // Each rule: what it names, and the routes it gives its gateway.
    let mut claims: BTreeMap<String, Vec<Claim>> = BTreeMap::new();
    for rule in rules {
        if !known.contains(&rule.gateway) {
            error(
                ErrorCode::UnknownGateway,
                format!(
                    "an expose rule of service \"{}\" names unknown gateway {:?}; {}",
                    rule.service,
                    rule.gateway,
                    describe_gateways(&known),
                ),
                rule.file,
                rule.keys,
            );
            continue;
        }
        let Some(&svc_file) = services.get(&rule.service) else {
            let mut names: Vec<&str> = services.keys().map(String::as_str).collect();
            names.sort_unstable();
            error(
                ErrorCode::InvalidExposeRule,
                format!(
                    "gateway \"{}\" exposes unknown service {:?}{}",
                    rule.gateway,
                    rule.service,
                    match did_you_mean(&rule.service, names.iter().copied()) {
                        Some(near) => format!(" (did you mean {near:?}?)"),
                        None => String::new(),
                    }
                ),
                rule.file,
                rule.keys,
            );
            continue;
        };
        let mut claim = |src: &str, dst: &str| {
            claims.entry(rule.gateway.clone()).or_default().push(Claim {
                service: rule.service.clone(),
                src: src.to_string(),
                dst: dst.to_string(),
                file: rule.file,
                keys: rule.keys,
            })
        };
        match &rule.route {
            crate::ir::ExposeRoute::Path(path) => claim(path, path),
            crate::ir::ExposeRoute::Rewrite { src, dst } => claim(src, dst),
            crate::ir::ExposeRoute::Grpc(names) => {
                let methods = crate::queries::grpc_methods(db, ws, svc_file);
                for name in names {
                    match crate::expose::grpc_paths(&methods, name) {
                        Ok(paths) => {
                            for path in paths {
                                claim(&path, &path);
                            }
                        }
                        Err(miss) => error(
                            ErrorCode::InvalidExposeRule,
                            grpc_miss_message(name, &methods, miss),
                            rule.file,
                            rule.keys,
                        ),
                    }
                }
            }
        }
    }

    // Per gateway: one table holds every route, and matchit decides what
    // two routes can't share. Parameter names are not part of a route.
    for (gateway, claims) in &claims {
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut router: matchit::Router<usize> = matchit::Router::new();
        for (i, claim) in claims.iter().enumerate() {
            let template = crate::ir::normalize_template(&claim.src);
            if let Some(&j) = seen.get(&template) {
                let first = &claims[j];
                let same = first.service == claim.service
                    && crate::ir::normalize_template(&first.dst)
                        == crate::ir::normalize_template(&claim.dst);
                if !same {
                    report_route_conflict(db, gateway, first, claim, |c| {
                        (
                            c.service.as_str(),
                            c.src.as_str(),
                            c.dst.as_str(),
                            c.file,
                            c.keys,
                        )
                    });
                }
                continue;
            }
            seen.insert(template.clone(), i);
            if let Err(matchit::InsertError::Conflict { with }) = router.insert(template, i)
                && let Ok(m) = router.at(&with)
            {
                report_route_conflict(db, gateway, &claims[*m.value], claim, |c| {
                    (
                        c.service.as_str(),
                        c.src.as_str(),
                        c.dst.as_str(),
                        c.file,
                        c.keys,
                    )
                });
            }
        }
    }

    // What each route reaches on its service: a `dst` no route the service
    // declares takes is likely a mistake; a rewrite to a gRPC method breaks
    // its clients, which address it by its path.
    for (gateway, claims) in &claims {
        for claim in claims {
            let Some(&file) = services.get(&claim.service) else {
                continue;
            };
            let Some(api) = crate::queries::service_api_unexposed(db, ws, file) else {
                continue;
            };
            let routes: Vec<(&str, String, bool)> = api
                .specs
                .iter()
                .flat_map(|spec| &spec.endpoints)
                .flat_map(|ep| {
                    let grpc = matches!(ep.encoding, crate::ir::EndpointEncoding::Grpc { .. });
                    ep.encoding
                        .route()
                        .router_paths()
                        .into_iter()
                        .map(move |t| (ep.name.as_str(), t, grpc))
                })
                .collect();
            if claim.src != claim.dst
                && let Some((name, _, _)) = routes
                    .iter()
                    .find(|(_, t, grpc)| *grpc && crate::expose::overlap(&claim.dst, t))
            {
                error(
                    ErrorCode::InvalidExposeRule,
                    format!(
                        "expose rule on gateway {gateway:?} rewrites {:?} to {:?}, which \
                             reaches gRPC method {name:?} of service \"{}\"; gRPC methods cannot \
                             be rewritten, so expose it with {{ \"grpc\": [{name:?}] }} instead",
                        claim.src, claim.dst, claim.service
                    ),
                    claim.file,
                    claim.keys,
                );
                continue;
            }
            let reaches = routes
                .iter()
                .any(|(_, t, _)| crate::expose::overlap(&claim.dst, t));
            if !reaches && !api.specs.is_empty() {
                Diag(
                    Diagnostic::warning(
                        ErrorCode::InvalidExposeRule,
                        format!(
                            "expose rule on gateway {gateway:?} routes {:?} to {:?} on service \
                             \"{}\", which has no matching route",
                            claim.src, claim.dst, claim.service
                        ),
                        Some(at(claim.file, claim.keys)),
                    )
                    .with_context(service_file_range(db, claim.file)),
                )
                .accumulate(db);
            }
        }
    }

    // An endpoint a gateway's client can't place: its route is reached only
    // in part, or through a rewrite whose `src` binds what its `dst` drops.
    for (name, &file) in services.iter() {
        let Some(api) = service_api(db, ws, file) else {
            continue;
        };
        for ep in api.specs.iter().flat_map(|spec| &spec.endpoints) {
            for exposed in ep.exposed.iter().filter(|e| e.path.is_none()) {
                let consumed = gateways
                    .get(&exposed.gateway)
                    .is_some_and(|(gw, _)| !gw.frontends.is_empty());
                if !consumed {
                    continue;
                }
                Diag(Diagnostic::warning(
                    ErrorCode::InvalidExposeRule,
                    format!(
                        "endpoint {:?} of service \"{name}\" is exposed on gateway {:?}, but its \
                         public path cannot be determined from its expose rules, so it will be \
                         omitted from the generated client; use a rule whose \"dst\" matches the \
                         full endpoint path and preserves all parameters bound by \"src\"",
                        ep.name, exposed.gateway
                    ),
                    Some(service_file_range(db, file)),
                ))
                .accumulate(db);
            }
        }
    }
}

/// Reports two routes of `gateway` that can't share its table: `b`, at its
/// rule, with a note at `a`'s. `parts` reads a route's service, `src`, `dst`
/// and where its rule is.
fn report_route_conflict<T>(
    db: &dyn Db,
    gateway: &str,
    a: &T,
    b: &T,
    parts: impl Fn(&T) -> (&str, &str, &str, SourceFile, &'static [&'static str]),
) {
    let (a_service, a_src, a_dst, a_file, a_keys) = parts(a);
    let (b_service, b_src, b_dst, b_file, b_keys) = parts(b);
    let target = |service: &str, src: &str, dst: &str| match src == dst {
        true => format!("service \"{service}\""),
        false => format!("service \"{service}\" at {dst:?}"),
    };
    let range = |file: SourceFile, keys: &[&str]| match keys {
        [] => service_file_range(db, file),
        keys => config_value_range(db, file, keys),
    };
    let message = if crate::ir::normalize_template(a_src) == crate::ir::normalize_template(b_src) {
        format!(
            "gateway {gateway:?} routes {b_src:?} to {} and to {}; each gateway path must map to \
             a single target",
            target(a_service, a_src, a_dst),
            target(b_service, b_src, b_dst),
        )
    } else {
        format!(
            "gateway {gateway:?} has ambiguous routes {a_src:?} (to {}) and {b_src:?} (to {}); \
             they match the same requests with equal specificity",
            target(a_service, a_src, a_dst),
            target(b_service, b_src, b_dst),
        )
    };
    Diag(
        Diagnostic::error(
            ErrorCode::ConflictingGatewayRoutes,
            message,
            Some(range(b_file, b_keys)),
        )
        .with_note(
            "the other route is declared here",
            Some(range(a_file, a_keys)),
            None,
        ),
    )
    .accumulate(db);
}

/// What to say of a `grpc` rule's `name`, which names no method among
/// `methods`, those the service's `grpc` specs serve.
fn grpc_miss_message(
    name: &str,
    methods: &[crate::expose::GrpcMethod],
    miss: crate::expose::GrpcMiss,
) -> String {
    let mut services: Vec<&str> = methods
        .iter()
        .map(|m| crate::expose::grpc_service(&m.name))
        .collect();
    services.sort_unstable();
    services.dedup();
    match miss {
        crate::expose::GrpcMiss::NoMethod { service } => {
            let mut names: Vec<&str> = methods
                .iter()
                .filter(|m| crate::expose::grpc_service(&m.name) == service)
                .filter_map(|m| m.name.rsplit_once('.').map(|(_, method)| method))
                .collect();
            names.sort_unstable();
            format!(
                "gRPC method {name:?} not found in the service's gRPC protos: make sure it is \
                 listed in \"api\".\"specs\" ({service} has {})",
                names.join(", ")
            )
        }
        crate::expose::GrpcMiss::Unknown => {
            let hint = match did_you_mean(name, services.iter().copied()) {
                Some(near) => format!(" (did you mean {near:?}?)"),
                None if services.is_empty() => {
                    " (the service serves no gRPC service: add a \"grpc\" entry)".to_string()
                }
                None => String::new(),
            };
            format!(
                "gRPC service {name:?} not found in the service's gRPC protos: make sure it is \
                 listed in \"api\".\"specs\"{hint}"
            )
        }
    }
}

/// The Levenshtein distance between `a` and `b`, by character.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// The candidate closest to `name`, when one is close enough to be a typo.
fn did_you_mean<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    candidates
        .map(|c| (edit_distance(name, c), c))
        .filter(|(d, c)| *d <= (name.len().max(c.len()) / 3).max(2))
        .min()
        .map(|(_, c)| c)
}

/// The scope within which a resource's name must be unique, or `None` if the
/// kind has no app-wide uniqueness rule (secrets, metrics). The empty
/// string is the app-global scope; subscriptions are scoped to their topic.
fn uniqueness_scope<'db>(db: &'db dyn Db, item: Item<'db>) -> Option<String> {
    match item.kind(db) {
        ResourceKind::PubSubTopic
        | ResourceKind::SqlDatabase
        // Unique among ClickHouse databases: one may share a Postgres
        // database's name, since the kind is part of the key.
        | ResourceKind::ClickHouseDatabase
        | ResourceKind::Bucket
        | ResourceKind::CronJob
        | ResourceKind::RedisDatabase
        // App-wide: a field is one value of the request, however many
        // services read it.
        | ResourceKind::ContextField => Some(String::new()),
        ResourceKind::PubSubSubscription => {
            // Read `data` (not `range`) only for the kind that needs the topic.
            match item.data(db) {
                // The resolved declaration when the frontend supplied one —
                // two variables naming one topic are one topic — falling back
                // to the reference's spelling.
                Resource::PubSubSubscription(sub) => Some(
                    sub.topic_target
                        .as_ref()
                        .map(|t| format!("{}::{}", t.package, t.name))
                        .or_else(|| sub.topic.clone())
                        .unwrap_or_default(),
                ),
                _ => Some(String::new()),
            }
        }
        // Unique within their scope, which for a service-scoped secret is the
        // owning service — a file-location question, so it is checked in
        // [`validate_secrets`], not here. A metric's scopes are the same:
        // [`validate_metrics`].
        // A config's scopes are a secret's: [`validate_configs`].
        ResourceKind::Secret | ResourceKind::Metric | ResourceKind::Config => None,
    }
}

/// What a duplicate `item`, declared in a file of `role`, reports: that its
/// name is taken — by `first`, the name declared before it, which may differ
/// from it in `-` against `_` — and, for a kind the language can bind by name,
/// how to use the one already declared instead.
fn duplicate_message<'db>(db: &'db dyn Db, item: Item<'db>, first: &str, role: FileRole) -> String {
    let name = item.name(db);
    let (what, scope) = match item.kind(db) {
        ResourceKind::PubSubTopic => ("PubSub topic", ""),
        ResourceKind::PubSubSubscription => ("PubSub subscription", " on this topic"),
        ResourceKind::SqlDatabase => ("SQL database", ""),
        ResourceKind::ClickHouseDatabase => ("ClickHouse database", ""),
        ResourceKind::Bucket => ("bucket", ""),
        ResourceKind::CronJob => ("cron job", ""),
        ResourceKind::RedisDatabase => ("Redis database", ""),
        ResourceKind::ContextField => ("context field", ""),
        ResourceKind::Secret | ResourceKind::Metric | ResourceKind::Config => ("resource", ""),
    };
    let taken = if name == first {
        format!("{what} \"{name}\" is already defined{scope}")
    } else {
        format!(
            "{what} \"{name}\" conflicts with \"{first}\" (already defined{scope}); `-` and `_` \
             are treated as equivalent in resource names"
        )
    };
    let ordered = matches!(item.data(db), Resource::PubSubTopic(t) if t.ordered);
    match named_hint(item.kind(db), ordered, role) {
        Some(named) => {
            format!("{taken}; declare it once, and bind it elsewhere with `{named}(\"{first}\")`")
        }
        None => taken,
    }
}

/// How a language binds a resource of `kind` declared elsewhere, by name: the
/// callee of its `named` form, if it has one.
fn named_hint(kind: ResourceKind, ordered: bool, role: FileRole) -> Option<&'static str> {
    use ResourceKind::*;
    Some(match (role, kind) {
        (FileRole::Go, PubSubTopic) if ordered => "pubsub.NamedOrdered[Msg]",
        (FileRole::Go, PubSubTopic) => "pubsub.Named[Msg]",
        (FileRole::Go, SqlDatabase) => "postgres.Named",
        (FileRole::Go, RedisDatabase) => "redis.Named",
        (FileRole::Go, ClickHouseDatabase) => "clickhouse.Named",
        (FileRole::Go, Bucket) => "objects.Named",
        (FileRole::Go, ContextField) => "reqctx.Named[T]",
        (FileRole::TypeScript, PubSubTopic) if ordered => "OrderedTopic.named<Msg>",
        (FileRole::TypeScript, PubSubTopic) => "Topic.named<Msg>",
        (FileRole::TypeScript, SqlDatabase | RedisDatabase | ClickHouseDatabase) => {
            "Database.named"
        }
        (FileRole::TypeScript, Bucket) => "Bucket.named",
        (FileRole::TypeScript, ContextField) => "Field.named<T>",
        (FileRole::Python, PubSubTopic) if ordered => "OrderedTopic.named",
        (FileRole::Python, PubSubTopic) => "Topic.named",
        (FileRole::Python, SqlDatabase | ClickHouseDatabase) => "Database.named",
        (FileRole::Python, Bucket) => "Bucket.named",
        (FileRole::Python, ContextField) => "reqctx.Field[T].named",
        (FileRole::Rust, PubSubTopic) if ordered => "OrderedTopic::named",
        (FileRole::Rust, PubSubTopic) => "Topic::named",
        (FileRole::Rust, SqlDatabase | RedisDatabase | ClickHouseDatabase) => "Database::named",
        (FileRole::Rust, Bucket) => "Bucket::named",
        (FileRole::Rust, ContextField) => "Field::named",
        _ => return None,
    })
}

/// Validates a resource name (parser ADR 0017): lowercase letters, digits,
/// `-` and `_` — the rule for databases, subscriptions, buckets, cron jobs and
/// Redis databases. Lives in the (language-agnostic) validation step because
/// the rule is the same for every language.
pub fn validate_resource_name(name: &str, reserved_prefixes: &[&str]) -> Result<(), String> {
    validate_name(name, &['-', '_'], "'-' and '_'", reserved_prefixes)
}

/// The longest OTel instrument name.
const MAX_INSTRUMENT_NAME_LENGTH: usize = 255;

/// Validates an OTel instrument name: 1–255 characters, an ASCII letter
/// followed by ASCII letters, digits, `_`, `.`, `-` and `/`.
pub fn validate_instrument_name(name: &str) -> Result<(), String> {
    const MAX_LENGTH: usize = MAX_INSTRUMENT_NAME_LENGTH;

    if name.is_empty() || name.len() > MAX_LENGTH {
        return Err(format!(
            "name must be between 1 and {MAX_LENGTH} characters long (got {})",
            name.len()
        ));
    }
    let first = name.chars().next().unwrap();
    if !first.is_ascii_alphabetic() {
        return Err(format!("name must start with a letter (got '{first}')"));
    }
    for (i, c) in name.chars().enumerate() {
        if !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.' | '-' | '/') {
            return Err(format!(
                "name must only contain letters, digits, '_', '.', '-' and '/' (got '{c}' at position {i})"
            ));
        }
    }
    Ok(())
}

/// Why a metric group's label type names no label type of its language, and
/// how to fix it: the files declaring one of that name, if any.
fn unresolved_label_type(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    metric: &str,
    target: &crate::ir::SymbolRef,
) -> String {
    let name = match target {
        crate::ir::SymbolRef::Local(name) | crate::ir::SymbolRef::Import { name, .. } => name,
    };
    if file.role(db) == FileRole::Python {
        let found = crate::py::labels::label_type_files(db, ws, name);
        let fix = match found.as_slice() {
            [] => format!("declare `{name}` as a class deriving from `TypedDict`, or a dataclass"),
            files => format!(
                "a label type `{name}` is declared in {}: import it in the metric's module",
                files.join(", ")
            ),
        };
        return format!(
            "label type `{name}` for metric \"{metric}\" is not a TypedDict or dataclass in \
             scope; {fix}"
        );
    }
    let by_hand = crate::rs::labels::hand_label_type_files(db, ws, name);
    if !by_hand.is_empty() {
        return format!(
            "label type `{name}` for metric \"{metric}\" implements `Labels` manually in {}; \
             use `#[derive(Labels)]` so Encore can inspect its fields",
            by_hand.join(", ")
        );
    }
    let found = crate::rs::labels::label_type_files(db, ws, name);
    let fix = match found.as_slice() {
        [] => format!("declare `{name}` as a struct with `#[derive(Labels)]`"),
        files => format!(
            "a `#[derive(Labels)]` struct `{name}` is declared in {}: import it or refer to it \
             by path",
            files.join(", ")
        ),
    };
    format!(
        "label type `{name}` for metric \"{metric}\" is not a `#[derive(Labels)]` struct in \
         scope; {fix}"
    )
}

/// The most bucket boundaries a histogram declares. The runtime's
/// `encore_telemetry::metrics::MAX_BOUNDARIES`, duplicated: the parser does
/// not depend on the runtime.
pub const MAX_BUCKET_BOUNDARIES: usize = 1000;

/// Validates a histogram's explicit bucket boundaries: at most
/// [`MAX_BUCKET_BOUNDARIES`], finite and strictly increasing.
pub fn validate_buckets(buckets: &[f64]) -> Result<(), String> {
    if buckets.len() > MAX_BUCKET_BOUNDARIES {
        return Err(format!(
            "at most {MAX_BUCKET_BOUNDARIES} bucket boundaries (got {})",
            buckets.len()
        ));
    }
    if let Some(b) = buckets.iter().find(|b| !b.is_finite()) {
        return Err(format!("bucket boundaries must be finite (got {b})"));
    }
    if let Some(w) = buckets.windows(2).find(|w| w[0] >= w[1]) {
        return Err(format!(
            "bucket boundaries must be strictly increasing (got {} then {})",
            w[0], w[1]
        ));
    }
    Ok(())
}

/// Validates that a name follows kebab-case conventions (lowercase letters,
/// digits, and hyphens) — the convention for context fields.
pub fn validate_kebab_case_name(name: &str, reserved_prefixes: &[&str]) -> Result<(), String> {
    validate_name(name, &['-'], "and hyphens", reserved_prefixes)
}

/// Validates a topic's name: a [resource name](validate_resource_name) that
/// may also contain periods. See [`NameConvention::Topic`] for why topics are
/// the kind that permits them.
pub fn validate_topic_name(name: &str, reserved_prefixes: &[&str]) -> Result<(), String> {
    validate_name(
        name,
        &['-', '_', '.'],
        "'-', '_' and '.'",
        reserved_prefixes,
    )
}

/// The shared body of the resource name validators, parameterized by the
/// permitted word `separators` (and the phrase `separator_word` naming them,
/// last in a list, in the error message): a 1–63 char name of lowercase
/// letters, digits, and those separators, starting with a letter and ending
/// with a letter or digit, not using a reserved prefix.
fn validate_name(
    name: &str,
    separators: &[char],
    separator_word: &str,
    reserved_prefixes: &[&str],
) -> Result<(), String> {
    const MAX_LENGTH: usize = 63;

    if name.is_empty() || name.len() > MAX_LENGTH {
        return Err(format!(
            "name must be between 1 and {} characters long (got {})",
            MAX_LENGTH,
            name.len()
        ));
    }

    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_lowercase() {
        return Err(format!(
            "name must start with a lowercase letter (got '{first}')"
        ));
    }

    if name.len() == 1 {
        return Ok(());
    }

    let last = name.chars().last().unwrap();
    if !last.is_ascii_lowercase() && !last.is_ascii_digit() {
        return Err(format!(
            "name must end with a lowercase letter or digit (got '{last}')"
        ));
    }

    for (i, c) in name.chars().enumerate() {
        if !c.is_ascii_lowercase() && !c.is_ascii_digit() && !separators.contains(&c) {
            return Err(format!(
                "name must only contain lowercase letters, numbers, {separator_word} (got '{c}' at position {i})"
            ));
        }
    }

    if let Some(prefix) = reserved_prefixes.iter().find(|p| name.starts_with(**p)) {
        return Err(format!(
            "name must not start with reserved prefix '{prefix}' (got '{name}')"
        ));
    }

    Ok(())
}
