//! The Go API Framework: endpoints declared in a package-level `api.Service`
//! tree (parser ADR 0023).
//!
//! ```go
//! var API = api.Service[*Service]{
//!     Routes: api.Routes[*Service]{
//!         "GET /users/{id}": {Expose: []string{"api"}, Handle: api.Handler((*Service).Get)},
//!     },
//! }
//! ```
//!
//! [`analyze`] locates the single `api.Service` (or `api.Stateless`) variable
//! in the service's directory subtree, walks its `Routes` and `Groups`
//! (supporting both explicit Go 1.27 composite literals and Go 1.28 elided
//! `{...}` literals), checks each handler against its adapter, works out where
//! each field of its requests and responses travels ([`encoding`]), and
//! describes their types as schemas ([`schema`]).

pub mod encoding;
pub mod endpoint;
pub use encore_apimodel::path;
pub mod schema;
pub mod tags;
mod tree;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_json;
#[cfg(test)]
mod tests_stream;

use std::collections::BTreeMap;

use encore_gotypes::{Def, FileOrigin, GoWorkspace, PkgVariant, app_packages, package_defs};

/// The API framework's model, which this analysis produces.
pub use encore_apimodel as model;
pub use encore_apimodel::*;

/// A service whose code declares endpoints: its name, and the directory its
/// subtree is rooted at, as the Go workspace names paths.
#[salsa::interned(debug)]
pub struct ServiceKey<'db> {
    #[returns(ref)]
    pub name: String,
    #[returns(ref)]
    pub dir: String,
}

/// The endpoints the service `key` declares in its subtree.
#[salsa::tracked(returns(ref))]
pub fn analyze<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    key: ServiceKey<'db>,
) -> Analysis {
    let service = key.name(db).as_str();
    let root = key.dir(db).trim_end_matches('/');

    let mut packages: Vec<_> = app_packages(db, ws)
        .iter()
        .copied()
        .filter(|p| p.variant(db) == PkgVariant::Normal)
        .filter(|p| {
            let dir = p.dir(db);
            // The overlays the daemon adds under `.encore` are not the
            // service's.
            &**dir == root
                || dir.strip_prefix(root).is_some_and(|rest| {
                    rest.starts_with('/') && !rest.split('/').any(|seg| seg == ".encore")
                })
        })
        .collect();
    packages.sort_by(|a, b| a.import_path(db).cmp(b.import_path(db)));

    let mut out = Analysis::default();

    // Report legacy `//encore:*` directives with clear migration guidance.
    for &pkg in &packages {
        for &def in package_defs(db, pkg) {
            let pragmas = def.directives(db);
            if pragmas.is_empty() {
                continue;
            }
            let Some(loc) = location(db, def) else {
                continue;
            };
            for raw in pragmas {
                let Some(rest) = raw.strip_prefix("encore:") else {
                    continue;
                };
                let name = rest.split_whitespace().next().unwrap_or("");
                let message = match name {
                    "api" => "`//encore:api` directives have been replaced by declarative \
                        `api.Service` trees (ADR 0023); declare a package-level \
                        `var API = api.Service[...]{ ... }` and bind it in `main` with \
                        `encore.Run(API.Bind(svc))`"
                        .to_string(),
                    "service" | "authhandler" | "middleware" => format!(
                        "`//encore:{name}` is from the legacy framework; declare services in \
                         `encore.service.json` and initialize dependencies in `main`"
                    ),
                    "" => "//encore: must be followed by a directive name".to_string(),
                    other => format!("unknown directive //encore:{other}"),
                };
                out.diagnostics.push(Diagnostic {
                    location: loc,
                    message,
                });
            }
        }
    }

    let found = tree::find_services(db, ws, &packages);
    if found.is_empty() {
        if out.diagnostics.is_empty()
            && let Some(loc) = first_app_file_location(db, &packages)
        {
            out.diagnostics.push(Diagnostic {
                location: loc,
                message: format!(
                    "service {service:?} has type `encore-api` but declares no `api.Service` \
                     variable in its packages"
                ),
            });
        }
        return out;
    }

    if found.len() > 1 {
        let first = &found[0].name;
        for extra in &found[1..] {
            out.diagnostics.push(Diagnostic {
                location: extra.location,
                message: format!(
                    "service {service:?} declares more than one `api.Service` (already declared \
                     as `{first}`); declare one `api.Service` per service and use `api.Group` for \
                     sub-routers"
                ),
            });
        }
    }

    let routes = tree::extract_routes(db, ws, &found[0], &mut out.diagnostics);

    let mut lower = schema::Lowerer::new(db);
    let mut names: BTreeMap<String, Location> = BTreeMap::new();
    for decl in &routes {
        let mut cx = endpoint::Cx {
            db,
            ws,
            lower: &mut lower,
        };
        match endpoint::analyze(&mut cx, decl) {
            Ok(ep) => {
                if names.contains_key(&ep.name) {
                    out.diagnostics.push(Diagnostic {
                        location: decl.location,
                        message: format!(
                            "service {service:?} already has an endpoint named {:?}; \
                             set `Name` on the route to disambiguate",
                            ep.name
                        ),
                    });
                    continue;
                }
                names.insert(ep.name.clone(), decl.location);
                out.locations.push(decl.location);
                out.api.endpoints.push(ep);
            }
            Err(problems) => {
                for message in problems {
                    out.diagnostics.push(Diagnostic {
                        location: decl.location,
                        message,
                    });
                }
            }
        }
    }

    out.api.types = lower.declarations();
    out.api.program = Program::None;
    out
}

/// Where `def` is declared, if it is in a file of the app.
pub(crate) fn location<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> Option<Location> {
    let FileOrigin::App(sf) = def.file(db).origin(db) else {
        return None;
    };
    let range = def.name_range(db);
    Some(Location {
        file_id: sf.file_id(db),
        start: range.start,
        end: range.end,
    })
}

fn first_app_file_location<'db>(
    db: &'db dyn salsa::Database,
    packages: &[encore_gotypes::Package<'db>],
) -> Option<Location> {
    for &pkg in packages {
        for &file in pkg.files(db) {
            if let FileOrigin::App(sf) = file.origin(db) {
                return Some(Location {
                    file_id: sf.file_id(db),
                    start: 0,
                    end: 0,
                });
            }
        }
    }
    None
}
