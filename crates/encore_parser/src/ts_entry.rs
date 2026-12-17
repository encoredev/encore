//! The entry Encore generates for a TypeScript service (ADR 0010): it
//! declares its endpoints with the API framework, and the entry imports them
//! all and serves them. `encore run` runs it unless the service configures a
//! `run` command; `encore build` bundles it unless the service names its own
//! entrypoints.

use crate::ir::{
    ApiEntry, BuildConfig, Domain, RunConfig, Service, ServiceApi, ServiceLang, SpecContent, Tags,
};

/// The directory under the nearest `node_modules` the entries are written
/// to, one directory per service.
pub const ENTRY_DIR: &str = ".encore";
/// The entry's file name.
pub const ENTRY_FILE: &str = "entry.ts";

/// Computes a service's effective tags (`domain ancestry -> svc.tags`),
/// outermost domain first so inner domains and the service override outer ones.
pub fn effective_service_tags(domains: &[Domain], svc: &Service) -> Tags {
    let by_id: std::collections::HashMap<&str, &Domain> =
        domains.iter().map(|d| (d.id.as_str(), d)).collect();
    let mut chain = Vec::new();
    let mut cur = svc.domain.as_deref();
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = cur {
        if !seen.insert(id) {
            break;
        }
        let Some(domain) = by_id.get(id).copied() else {
            break;
        };
        chain.push(domain);
        cur = domain.parent.as_deref();
    }
    let mut out = Tags::new();
    for domain in chain.into_iter().rev() {
        out.extend(domain.tags.clone());
    }
    out.extend(svc.tags.clone());
    out
}

/// Whether the service has an entry to generate. The CLI needs to know
/// before it looks for the node_modules directory to write it into.
pub fn has_generated_entry(svc: &Service, api: &ServiceApi) -> bool {
    framework_api(svc, api).is_some()
}

fn framework_api<'a>(
    svc: &Service,
    api: &'a ServiceApi,
) -> Option<&'a encore_apimodel::ServiceApi> {
    if svc.lang != ServiceLang::TypeScript
        || !svc.api.iter().any(|e| matches!(e, ApiEntry::Encore(_)))
    {
        return None;
    }
    api.specs.iter().find_map(|spec| match &spec.content {
        Some(SpecContent::Encore(framework)) => Some(framework),
        _ => None,
    })
}

/// The source of the entry Encore generates for `svc`, whose parsed API is
/// `api`, to be written into `entry_dir` (absolute); `None` when it gets
/// none. `Some(Err)` says why one cannot be generated.
pub fn generated_entry(
    svc: &Service,
    api: &ServiceApi,
    domains: &[Domain],
    entry_dir: &str,
) -> Option<Result<String, String>> {
    let framework = framework_api(svc, api)?;
    let exposed = api
        .specs
        .iter()
        .flat_map(|spec| &spec.endpoints)
        .filter(|ep| !ep.exposed_on.is_empty())
        .map(|ep| ep.name.as_str())
        .collect();
    let service_tags = effective_service_tags(domains, svc);
    // The program names its modules as the TypeScript workspace does.
    Some(encore_tsapi::codegen::entry(
        &svc.name,
        &crate::ts_workspace::ts_path(&svc.root_dir),
        framework,
        &crate::ts_workspace::ts_path(entry_dir),
        &exposed,
        &service_tags,
    ))
}

/// Whether `encore run` runs `svc`'s generated entry: it configures no
/// command of its own.
pub fn runs_entry(svc: &Service) -> bool {
    matches!(&svc.run, RunConfig::Custom(c) if c.cmd.is_empty())
}

/// Whether `encore build` bundles `svc`'s generated entry: it names no
/// entrypoints of its own.
pub fn builds_entry(svc: &Service) -> bool {
    matches!(&svc.build, BuildConfig::TypeScript(b) if b.entrypoints.is_empty())
}
