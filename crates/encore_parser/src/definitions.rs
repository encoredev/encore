//! The app's positioned declarations ([`Definitions`]): where each resource,
//! service, frontend, gateway and domain the metadata describes is declared, for the
//! metadata's `defined_at`.

use crate::db::Db;
use crate::ir::Definitions;
use crate::queries::{
    Workspace, files_by_id, framework_locations, frontend, gateway, module_items, service,
    service_file_range,
};
use crate::usage::location;

/// Where the app's declarations are. Walks the files as
/// [`app_metadata`](crate::queries::app_metadata) does, so its `resources`
/// line up with the metadata's.
#[salsa::tracked(returns(ref))]
pub fn definitions(db: &dyn Db, ws: Workspace) -> Definitions {
    let mut out = Definitions::default();
    for &file in ws.files(db) {
        // A config file has no finer span than the whole file.
        let whole_file = || location(db, file, service_file_range(db, file));
        if let Some(svc) = service(db, file) {
            // A service-hosted gateway is declared by the service's file.
            if svc.gateway.is_some() {
                out.gateways.insert(svc.name.clone(), whole_file());
            }
            let endpoints = framework_locations(db, ws, file);
            if !endpoints.is_empty() {
                let files = files_by_id(db, ws);
                let located = endpoints
                    .iter()
                    .filter_map(|(name, range)| {
                        let source = *files.get(&range.file_id)?;
                        Some((name.clone(), location(db, source, *range)))
                    })
                    .collect();
                out.endpoints.insert(svc.name.clone(), located);
            }
            out.services.insert(svc.name, whole_file());
        }
        if let Some(fe) = frontend(db, file) {
            out.frontends.insert(fe.name, whole_file());
        }
        if let Some(gw) = gateway(db, file) {
            out.gateways.insert(gw.name, whole_file());
        }
    }
    for (domain, file) in crate::queries::app_domains(db, ws) {
        out.domains.insert(
            domain.id.clone(),
            location(db, *file, service_file_range(db, *file)),
        );
    }
    for &file in ws.files(db) {
        for item in module_items(db, ws, file) {
            out.resources
                .push(location(db, file, item.context_range(db)));
        }
    }
    out.dotenv = crate::dotenv::dotenv_locations(db, ws);
    out
}
