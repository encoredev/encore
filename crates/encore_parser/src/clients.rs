//! Salsa queries computing what each consumer's clients are generated from
//! (ADR 0019): the surfaces of the services it calls.
//!
//! [`client_surface`] narrows a target service's parse output to the
//! client-facing surface (name + native spec contents), and
//! [`gateway_surface`] to what one gateway exposes of it, where. [`service_clients`],
//! [`suite_clients`] and [`gateway_clients`] resolve each service's
//! `clients` list, each system test suite's `clients` and `gateways`, and
//! each frontend's `gateways` into those surfaces, which
//! [`crate::session::SessionOutput`] surfaces.
//!
//! The parser stops there: the daemon turns the surfaces into files
//! (`encore_cli::daemon::clients`), with generators that may run programs
//! Encore installs, which a pure, salsa-cached query must not wait on. So
//! nothing here fails: a problem generating a client is the daemon's to
//! report, at the [`ir::Anchor`] each surface carries — the target's
//! `encore.service.json`, where the fix (the spec) is. Unknown dependency
//! names are skipped here; [`crate::validate`] diagnoses them.

use std::collections::BTreeMap;

use crate::db::Db;
use crate::ir::{self, ServiceLang};
use crate::queries::{SourceFile, Workspace, service, service_api, service_file_range};

/// The workspace's services keyed by name. Duplicate names (diagnosed by
/// validation) keep the first defining file in workspace order.
#[salsa::tracked(returns(ref))]
pub fn service_index(db: &dyn Db, ws: Workspace) -> BTreeMap<String, SourceFile> {
    let mut map = BTreeMap::new();
    for f in ws.files(db) {
        if let Some(svc) = service(db, *f) {
            map.entry(svc.name).or_insert(*f);
        }
    }
    map
}

/// The client-facing surface of the service defined in `file`: the parsed
/// native spec contents plus the config details generation needs. `None`
/// when the file defines no service or the service declares no spec a
/// client is generated for.
#[salsa::tracked]
pub fn client_surface(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<ir::ClientSurface> {
    let svc = service(db, file)?;
    let api = service_api(db, ws, file)?;
    let mut specs = Vec::new();
    // Two entries of one name are diagnosed by validation; the first keeps
    // it.
    let mut names = std::collections::BTreeSet::new();
    for (i, out) in api.specs.iter().enumerate() {
        let Some(content) = &out.content else {
            continue; // Failed spec; diagnosed at parse.
        };
        // Framework endpoints are no `api` entry's, and have a name of their
        // own. An entry of that name is the daemon's to report, as any two
        // clients that would be one file.
        if let ir::SpecContent::Encore(framework) = content {
            if let Some(json) = crate::apispec::framework::document(framework) {
                specs.push(ir::ClientSpec {
                    spec_index: i as u32,
                    name: ir::FRAMEWORK_API.to_string(),
                    content: ir::SpecContent::OpenApi {
                        json,
                        file: String::new(),
                    },
                    framework: true,
                    graphql_path: None,
                    graphql_documents: Vec::new(),
                    grpc_methods: None,
                });
            }
            continue;
        }
        let entry = svc.api.get(i);
        let graphql_path = match entry {
            Some(ir::ApiEntry::GraphQl(e)) => Some(e.path.clone()),
            _ => None,
        };
        let Some(name) = entry.and_then(ir::ApiEntry::name) else {
            continue; // Not an `api` list entry; none is but Encore's.
        };
        if !names.insert(name.to_string()) {
            continue;
        }
        specs.push(ir::ClientSpec {
            spec_index: i as u32,
            name: name.to_string(),
            content: content.clone(),
            framework: false,
            graphql_path,
            graphql_documents: Vec::new(),
            grpc_methods: None,
        });
    }
    if specs.is_empty() {
        return None;
    }
    Some(ir::ClientSurface {
        service: api.service,
        specs,
    })
}

/// Where a problem generating a client of, or for, the service or suite
/// declared in `file` is reported: the whole config file.
fn anchor(db: &dyn Db, file: SourceFile) -> ir::Anchor {
    ir::Anchor {
        range: service_file_range(db, file),
        path: file.path(db).clone(),
        text: file.text(db).clone(),
    }
}

/// The client of the service defined in `file`, as a consumer has it.
fn client_target(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<ir::ClientTarget> {
    Some(ir::ClientTarget {
        surface: client_surface(db, ws, file)?,
        anchor: anchor(db, file),
    })
}

/// The clients of every service with a `clients` list: per service it lists
/// that has a [`client_surface`], that surface, generated in the consumer's
/// language. A listed service is a usage of it with a
/// [`ir::ServiceOperation::Client`], from the consumer's config.
#[salsa::tracked]
pub fn service_clients(db: &dyn Db, ws: Workspace) -> Vec<ir::ServiceClients> {
    let index = service_index(db, ws);
    let mut out = Vec::new();
    for file in ws.files(db) {
        let Some(svc) = service(db, *file) else {
            continue;
        };
        let deps: Vec<&str> = crate::usage::file_usages(db, ws, *file)
            .service_refs
            .iter()
            .filter(|r| r.operation == ir::ServiceOperation::Client)
            .map(|r| r.service.as_str())
            .collect();
        if deps.is_empty() {
            continue;
        }
        let mut client_targets = targets(db, ws, index, deps.into_iter());
        attach_client_graphql(
            db,
            ws,
            &svc.root_dir,
            &svc.client_graphql,
            &mut client_targets,
        );
        out.push(ir::ServiceClients {
            go_gen_import_path: go_gen_import_path(db, ws, svc.lang, &svc.root_dir),
            service: svc.name,
            lang: svc.lang,
            anchor: anchor(db, *file),
            clients: client_targets,
        });
    }
    out
}

/// The import path of the `encore_gen` directory of a `lang` consumer in
/// `root_dir`, when it is Go: the path of the innermost module of the
/// workspace holding it (its `go.mod`'s `module`), joined with where the
/// consumer is in the module.
fn go_gen_import_path(
    db: &dyn Db,
    ws: Workspace,
    lang: ServiceLang,
    root_dir: &str,
) -> Option<String> {
    if lang != ServiceLang::Go {
        return None;
    }
    let root = std::path::Path::new(root_dir);
    let (rel, go_mod) = ws
        .files(db)
        .iter()
        .filter(|f| f.role(db) == crate::queries::FileRole::GoMod)
        .filter_map(|f| {
            let dir = std::path::Path::new(f.path(db)).parent()?;
            Some((root.strip_prefix(dir).ok()?, *f))
        })
        .min_by_key(|(rel, _)| rel.components().count())?;
    let module = crate::go_workspace::parse_module_path(go_mod.text(db))?;
    let mut path = module;
    for part in rel.components() {
        path.push('/');
        path.push_str(&part.as_os_str().to_string_lossy());
    }
    path.push_str("/encore_gen");
    Some(path)
}

/// The clients of each of `deps` that names a service with a surface.
fn targets<'a>(
    db: &dyn Db,
    ws: Workspace,
    index: &BTreeMap<String, SourceFile>,
    deps: impl Iterator<Item = &'a str>,
) -> Vec<ir::ClientTarget> {
    deps.filter_map(|dep| {
        // An unknown name is diagnosed where the names are checked.
        let target = index.get(dep)?;
        client_target(db, ws, *target)
    })
    .collect()
}

/// The clients of every system test suite: per service its `clients` lists
/// — every service, when it lists none — the service's surface, in the
/// suite's language, and for a TypeScript suite the Gateway Client of each
/// of its `gateways`, likewise, generated as a suite's. What the daemon
/// generates into the suite's root, as it does a service's.
#[salsa::tracked]
pub fn suite_clients(db: &dyn Db, ws: Workspace) -> Vec<ir::SuiteClients> {
    let index = service_index(db, ws);
    crate::queries::app_suites(db, ws)
        .iter()
        .map(|(suite, file)| {
            let deps: Vec<&str> = match &suite.clients {
                Some(names) => names.iter().map(String::as_str).collect(),
                None => index.keys().map(String::as_str).collect(),
            };
            // Gateway Clients are TypeScript.
            let gateways: Vec<String> = match (suite.lang, &suite.gateways) {
                (ServiceLang::TypeScript, Some(names)) => names.clone(),
                (ServiceLang::TypeScript, None) => {
                    let mut names: Vec<String> = crate::queries::declared_gateways(db, ws)
                        .into_iter()
                        .map(|(gw, _)| gw.name)
                        .collect();
                    names.sort();
                    names.dedup();
                    names
                }
                _ => Vec::new(),
            };
            let mut client_targets = targets(db, ws, index, deps.into_iter());
            attach_client_graphql(
                db,
                ws,
                &suite.root_dir,
                &suite.client_graphql,
                &mut client_targets,
            );
            let mut gw_surfaces: Vec<ir::GatewaySurface> = gateways
                .into_iter()
                .map(|g| gateway_surfaces(db, ws, g))
                .collect();
            attach_gateway_graphql(
                db,
                ws,
                &suite.root_dir,
                &suite.gateway_graphql,
                &mut gw_surfaces,
            );
            ir::SuiteClients {
                suite: suite.name.clone(),
                root_dir: suite.root_dir.clone(),
                lang: suite.lang,
                anchor: anchor(db, *file),
                clients: client_targets,
                go_gen_import_path: go_gen_import_path(db, ws, suite.lang, &suite.root_dir),
                gateways: gw_surfaces,
            }
        })
        .collect()
}

/// The surface of one service as `gateway` sees it: [`client_surface`]
/// narrowed to the endpoints exposed on the gateway, each where the gateway
/// takes its requests (parser ADR 0020). An OpenAPI document keeps only
/// those operations, at the gateway's paths; a GraphQL entry its path on
/// the gateway; a gRPC entry lists the methods exposed. An endpoint whose
/// place on the gateway can't be told ([`ir::Exposed::path`]) is left out.
/// `None` when the service contributes nothing the gateway could serve.
#[salsa::tracked]
pub fn gateway_surface(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    gateway: String,
) -> Option<ir::ClientSurface> {
    let surface = client_surface(db, ws, file)?;
    let api = service_api(db, ws, file)?;
    let specs: Vec<ir::ClientSpec> = surface
        .specs
        .into_iter()
        .filter_map(|mut spec| {
            let endpoints = &api.specs.get(spec.spec_index as usize)?.endpoints;
            // Each endpoint exposed on the gateway, by name, with where.
            let exposed: BTreeMap<&str, &str> = endpoints
                .iter()
                .filter_map(|ep| {
                    let at = ep.exposed.iter().find(|e| e.gateway == gateway)?;
                    Some((ep.name.as_str(), at.path.as_deref()?))
                })
                .collect();
            if exposed.is_empty() {
                return None;
            }
            match &mut spec.content {
                ir::SpecContent::OpenApi { json, .. } => {
                    *json = exposed_openapi(json, &exposed)?;
                }
                ir::SpecContent::GraphQl { .. } => {
                    spec.graphql_path = exposed.values().next().map(|p| p.to_string());
                }
                ir::SpecContent::Grpc { .. } => {
                    spec.grpc_methods = Some(exposed.keys().map(|m| m.to_string()).collect());
                }
                ir::SpecContent::Encore(_) => return None,
            }
            Some(spec)
        })
        .collect();
    if specs.is_empty() {
        return None;
    }
    Some(ir::ClientSurface {
        service: surface.service,
        specs,
    })
}

/// `json`, a canonical OpenAPI document, with only the operations named in
/// `exposed` (by `operationId`), each under the path it maps it to. `None`
/// when none is left.
pub(crate) fn exposed_openapi(json: &str, exposed: &BTreeMap<&str, &str>) -> Option<String> {
    let mut doc: serde_json::Value = serde_json::from_str(json).ok()?;
    let paths = doc.get_mut("paths")?.as_object_mut()?;
    let mut kept: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    for (template, item) in std::mem::take(paths) {
        let serde_json::Value::Object(item) = item else {
            continue;
        };
        if !template.starts_with('/') {
            continue;
        }
        // What applies to every operation of the path item.
        let shared: serde_json::Map<String, serde_json::Value> = item
            .iter()
            .filter(|(k, _)| !crate::apispec::openapi::METHODS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (method, op) in item {
            if !crate::apispec::openapi::METHODS.contains(&method.as_str()) {
                continue;
            }
            let Some(at) = op
                .get("operationId")
                .and_then(|id| id.as_str())
                .and_then(|id| exposed.get(id))
            else {
                continue;
            };
            let entry = kept
                .entry(at.to_string())
                .or_insert_with(|| serde_json::Value::Object(shared.clone()));
            if let Some(entry) = entry.as_object_mut() {
                entry.insert(method, op);
            }
        }
    }
    if kept.is_empty() {
        return None;
    }
    *paths = kept;
    serde_json::to_string(&doc).ok()
}

/// What `gateway`'s client is generated from: every service's
/// [`gateway_surface`]. Keyed by gateway alone — every frontend and suite
/// consuming the gateway shares this value. An unknown gateway name has an
/// empty one ([`crate::validate`] diagnoses the name itself).
#[salsa::tracked]
pub fn gateway_surfaces(db: &dyn Db, ws: Workspace, gateway: String) -> ir::GatewaySurface {
    let services = service_index(db, ws)
        .values()
        .filter_map(|file| {
            Some(ir::ClientTarget {
                surface: gateway_surface(db, ws, *file, gateway.clone())?,
                anchor: anchor(db, *file),
            })
        })
        .collect();
    ir::GatewaySurface { gateway, services }
}

/// The Gateway Clients of every frontend with a `gateways` declaration:
/// what the daemon generates into each frontend root. Consumers are the
/// file-declared frontends and the frontend-hosting services.
#[salsa::tracked]
pub fn gateway_clients(db: &dyn Db, ws: Workspace) -> Vec<ir::FrontendGatewayClients> {
    struct GatewayConsumer {
        frontend: String,
        root_dir: String,
        gateways: Vec<String>,
        gateway_graphql: BTreeMap<String, ir::GatewayGraphQl>,
    }
    let mut consumers: Vec<GatewayConsumer> = Vec::new();
    for file in ws.files(db) {
        if let Some(fe) = crate::queries::frontend(db, *file)
            && !fe.gateways.is_empty()
        {
            consumers.push(GatewayConsumer {
                frontend: fe.name,
                root_dir: fe.root_dir,
                gateways: fe.gateways,
                gateway_graphql: fe.gateway_graphql,
            });
        }
        if let Some(svc) = service(db, *file)
            && let Some(fe) = &svc.frontend
            && !fe.gateways.is_empty()
        {
            consumers.push(GatewayConsumer {
                frontend: svc.name,
                root_dir: svc.root_dir,
                gateways: fe.gateways.clone(),
                gateway_graphql: fe.gateway_graphql.clone(),
            });
        }
    }
    consumers.sort_by(|a, b| {
        (&a.frontend, &a.root_dir, &a.gateways).cmp(&(&b.frontend, &b.root_dir, &b.gateways))
    });

    consumers
        .into_iter()
        .map(|c| {
            let mut gw_surfaces: Vec<ir::GatewaySurface> = c
                .gateways
                .into_iter()
                .map(|g| gateway_surfaces(db, ws, g))
                .collect();
            attach_gateway_graphql(db, ws, &c.root_dir, &c.gateway_graphql, &mut gw_surfaces);
            ir::FrontendGatewayClients {
                frontend: c.frontend,
                root_dir: c.root_dir,
                gateways: gw_surfaces,
            }
        })
        .collect()
}

fn attach_client_graphql(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    graphql_map: &BTreeMap<String, ir::ClientGraphQl>,
    targets: &mut [ir::ClientTarget],
) {
    if graphql_map.is_empty() {
        return;
    }
    for target in targets {
        let Some(cfg) = graphql_map.get(&target.surface.service) else {
            continue;
        };
        attach_to_specs(db, ws, consumer_root, cfg, &mut target.surface.specs);
    }
}

fn attach_to_specs(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    cfg: &ir::ClientGraphQl,
    specs: &mut [ir::ClientSpec],
) {
    match cfg {
        ir::ClientGraphQl::Single(patterns) => {
            let gql_indices: Vec<usize> = specs
                .iter()
                .enumerate()
                .filter(|(_, s)| matches!(s.content, ir::SpecContent::GraphQl { .. }))
                .map(|(i, _)| i)
                .collect();
            if gql_indices.len() == 1 {
                specs[gql_indices[0]].graphql_documents =
                    crate::graphql_queries::match_workspace_documents(
                        db,
                        ws,
                        consumer_root,
                        patterns,
                    );
            }
        }
        ir::ClientGraphQl::ByApi(by_api) => {
            for spec in specs {
                if !matches!(spec.content, ir::SpecContent::GraphQl { .. }) {
                    continue;
                }
                if let Some(patterns) = by_api.get(&spec.name) {
                    spec.graphql_documents = crate::graphql_queries::match_workspace_documents(
                        db,
                        ws,
                        consumer_root,
                        patterns,
                    );
                }
            }
        }
    }
}

fn attach_gateway_graphql(
    db: &dyn Db,
    ws: Workspace,
    consumer_root: &str,
    graphql_map: &BTreeMap<String, ir::GatewayGraphQl>,
    gateways: &mut [ir::GatewaySurface],
) {
    if graphql_map.is_empty() {
        return;
    }
    for gw in gateways {
        let Some(cfg) = graphql_map.get(&gw.gateway) else {
            continue;
        };
        match cfg {
            ir::GatewayGraphQl::Single(patterns) => {
                let mut gql_locs: Vec<(usize, usize)> = Vec::new();
                for (si, target) in gw.services.iter().enumerate() {
                    for (spi, spec) in target.surface.specs.iter().enumerate() {
                        if matches!(spec.content, ir::SpecContent::GraphQl { .. }) {
                            gql_locs.push((si, spi));
                        }
                    }
                }
                if gql_locs.len() == 1 {
                    let (si, spi) = gql_locs[0];
                    gw.services[si].surface.specs[spi].graphql_documents =
                        crate::graphql_queries::match_workspace_documents(
                            db,
                            ws,
                            consumer_root,
                            patterns,
                        );
                }
            }
            ir::GatewayGraphQl::ByService(by_service) => {
                attach_client_graphql(db, ws, consumer_root, by_service, &mut gw.services);
            }
        }
    }
}
