//! The TypeScript API Framework: endpoints declared as exported `api()`
//! values, described from the code (parser ADR 0010).
//!
//! ```ts
//! /** Get returns a user. */
//! export const get = api({ expose: true, method: "GET", path: "/users/:id" },
//!   async (p: GetParams): Promise<User> => { … });
//! ```
//!
//! [`analyze`] finds a service's endpoints in the modules of its directory
//! subtree, reads their options, works out where each field of their
//! requests and responses travels ([`encoding`]) and describes their types
//! as schemas ([`schema`]), in the model the Go analysis produces too
//! ([`encore_apimodel`]). [`codegen`] writes the entry Encore runs the
//! service with.
//!
//! Types come from declarations and annotations only (`encore_tstypes`
//! ADR 0001): a handler's request and response types are its parameter's and
//! return's annotations, or `api<Req, Resp>(…)`'s type arguments.

pub mod codegen;
pub mod encoding;
pub mod schema;
pub mod walk;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_stream;
#[cfg(test)]
mod tests_types;
#[cfg(test)]
mod tests_wire;

use std::collections::BTreeMap;
use std::sync::Arc;

use encore_apimodel::{
    Analysis, Diagnostic, Endpoint, Expose, Handler, Location, Program, ResponseEncoding, Stream,
    TsProgram,
};
use encore_tstypes::{Env, SourceFile, TsModule, TsWorkspace, TypeExpr, resolve_type_expr};

use crate::walk::{FoundEndpoint, StreamKind};

pub use encore_apimodel as model;

/// Every HTTP method an endpoint may answer, sorted.
pub const ALL_METHODS: [&str; 8] = [
    "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE",
];

/// The file names of a service's definition, in the order they are looked
/// for.
pub const DEFINITION_FILES: [&str; 4] = ["index.ts", "index.mts", "index.tsx", "index.js"];

/// A service whose code declares endpoints: its name, and the directory its
/// subtree is rooted at, as the TypeScript workspace names paths.
#[salsa::interned(debug)]
pub struct ServiceKey<'db> {
    #[returns(ref)]
    pub name: String,
    #[returns(ref)]
    pub dir: String,
}

/// Only the declarations and their locations feed service analysis. A
/// body-only edit can leave them unchanged, and the other modules need
/// no new syntax walk. Type resolution still tracks the semantic queries
/// in `analyze` independently.
#[salsa::tracked(returns(ref))]
fn declarations(db: &dyn salsa::Database, file: SourceFile) -> walk::Found {
    walk::walk(file.text(db))
}

/// The endpoints the service `key` declares in its subtree.
#[salsa::tracked(returns(ref))]
pub fn analyze<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    key: ServiceKey<'db>,
) -> Analysis {
    let service = key.name(db).as_str();
    let root = key.dir(db).trim_end_matches('/');
    let prefix = format!("{root}/");

    let mut lower = schema::Lowerer::new(db, ws, root);
    let mut out = Analysis::default();
    let mut program = TsProgram::default();
    let mut names: BTreeMap<String, String> = BTreeMap::new();

    for file in ws.files(db) {
        let path = file.path(db);
        if !path.starts_with(&prefix) {
            continue;
        }
        let rel = &path[prefix.len()..];
        // Dependencies and generated code are not the service's, nor are
        // the overlays the daemon adds under `.encore`.
        if rel
            .split('/')
            .any(|seg| seg == "node_modules" || seg == ".encore")
        {
            continue;
        }
        let file_id = file.file_id(db);
        let found = declarations(db, *file);
        let report = |out: &mut Analysis, (start, end): (u32, u32), message: String| {
            out.diagnostics.push(Diagnostic {
                location: Location {
                    file_id,
                    start,
                    end,
                },
                message,
            })
        };
        for (range, message) in &found.problems {
            report(&mut out, *range, message.clone());
        }

        if DEFINITION_FILES.contains(&rel) && program.definition.is_none() {
            program.definition = Some(path.to_string());
        }
        if let Some(svc) = &found.service {
            if !DEFINITION_FILES.contains(&rel) {
                report(
                    &mut out,
                    svc.range,
                    format!(
                        "service definition must be the default export of `index.ts`, not `{rel}`"
                    ),
                );
            } else if let Some(name) = svc.name.as_deref().filter(|n| *n != service) {
                report(
                    &mut out,
                    svc.range,
                    format!(
                        "`new Service({name:?})` does not match service {service:?} from \
                         `encore.service.json`; name it {service:?} or omit the name"
                    ),
                );
            }
        }

        if found.endpoints.is_empty() {
            continue;
        }
        let Some(module) = encore_tstypes::app_module(db, ws, Arc::clone(path)) else {
            continue;
        };
        let mut declared = false;
        for ep in &found.endpoints {
            if let Some(other) = names.get(&ep.name) {
                report(
                    &mut out,
                    ep.range,
                    format!(
                        "service {service:?} already has an endpoint named {:?} (in `{other}`)",
                        ep.name
                    ),
                );
                continue;
            }
            let mut problems = Vec::new();
            let endpoint =
                lower_endpoint(db, ws, module, &mut lower, service, rel, ep, &mut problems);
            lower.flush();
            problems.append(&mut lower.problems);
            match endpoint {
                Some(endpoint) if problems.is_empty() => {
                    names.insert(ep.name.clone(), rel.to_string());
                    out.locations.push(Location {
                        file_id,
                        start: ep.range.0,
                        end: ep.range.1,
                    });
                    out.api.endpoints.push(endpoint);
                    declared = true;
                }
                _ => {
                    for p in problems {
                        report(&mut out, ep.range, p);
                    }
                }
            }
        }
        if declared {
            program.modules.push(path.to_string());
        }
    }
    program.modules.sort();
    out.api.types = lower.declarations();
    out.api.program = Program::TypeScript(program);
    out
}

/// The endpoint `ep` declares, in the module at `rel` (relative to the
/// service's root), or `None` with what keeps it from being one in
/// `problems`.
#[allow(clippy::too_many_arguments)]
fn lower_endpoint<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    lower: &mut schema::Lowerer<'db>,
    service: &str,
    rel: &str,
    ep: &FoundEndpoint,
    problems: &mut Vec<String>,
) -> Option<Endpoint> {
    if !ep.exported {
        problems.push(format!(
            "endpoint `{}` must be exported so Encore can import and serve it",
            ep.name
        ));
    }
    if ep.options.auth.is_some() {
        problems.push(
            "`auth` is from the legacy framework; authenticate callers in gateway middleware \
             using Request Context"
                .into(),
        );
    }
    // A stream is connected to with a WebSocket handshake, a GET without a
    // body, so it has neither to say, as in v1.
    if let Some(stream) = ep.stream {
        for (option, given) in [
            ("method", ep.options.method.is_some()),
            ("bodyLimit", ep.options.bodyLimit.is_some()),
        ] {
            if given {
                problems.push(format!(
                    "`{option}` cannot be set on `{}(…)`: a stream is a GET without a body",
                    stream.function()
                ));
            }
        }
    }
    // As v1's: bytes, or null for no limit; 2 MiB unless given, raw
    // endpoints included.
    let body_limit = match &ep.options.bodyLimit {
        _ if ep.stream.is_some() => None,
        None => Some(encore_apimodel::DEFAULT_BODY_LIMIT),
        Some(encore_litparser::Nullable::Null) => None,
        Some(encore_litparser::Nullable::Present(n)) => Some(*n),
    };

    let mut methods: Vec<String> = match &ep.options.method {
        Some(encore_litparser::Either::Left(one)) => vec![one.clone()],
        Some(encore_litparser::Either::Right(many)) => many.clone(),
        None => Vec::new(),
    };
    let declared_methods = !methods.is_empty();
    let mut expanded = Vec::new();
    for m in methods.drain(..) {
        let m = m.to_ascii_uppercase();
        if m == "*" {
            expanded.extend(ALL_METHODS.iter().map(|m| m.to_string()));
        } else if ALL_METHODS.contains(&m.as_str()) {
            expanded.push(m);
        } else {
            problems.push(format!("unknown HTTP method {m:?}"));
        }
    }
    let resolve =
        |expr: &encore_tstypes::TypeExpr| resolve_type_expr(db, ws, module, expr, &Env::default());

    let streamed = match ep.stream {
        Some(kind) => Some(stream_types(kind, ep).map_err(|p| problems.push(p)).ok()?),
        None => None,
    };
    let (req, resp) = if let Some(types) = &streamed {
        (types.handshake.map(resolve), types.response.map(resolve))
    } else if ep.raw {
        (None, None)
    } else {
        if ep.params.len() > 1 {
            problems.push(format!(
                "handler `{}` takes at most one parameter (the request)",
                ep.name
            ));
        }
        let req_expr = ep
            .type_args
            .first()
            .or_else(|| ep.params.first().and_then(|p| p.as_ref()));
        if ep.type_args.is_empty() && ep.params.first().is_some_and(|p| p.is_none()) {
            problems.push(format!(
                "request parameter of `{}` needs a type annotation, or specify \
                 `api<Request, Response>(…)`",
                ep.name
            ));
        }
        let resp_expr = ep.type_args.get(1).or(ep.returns.as_ref());
        (req_expr.map(resolve), resp_expr.map(resolve))
    };

    let mut methods = if streamed.is_some() {
        vec!["GET".to_string()]
    } else if declared_methods {
        expanded
    } else if ep.raw {
        ALL_METHODS.iter().map(|m| m.to_string()).collect()
    } else if req.is_some() {
        vec!["POST".to_string()]
    } else {
        vec!["GET".to_string(), "POST".to_string()]
    };
    methods.sort();
    methods.dedup();

    let path = match encore_apimodel::path::parse(
        &ep.options
            .path
            .clone()
            .unwrap_or_else(|| format!("/{service}.{}", ep.name)),
    ) {
        Ok(p) => p,
        Err(e) => {
            problems.push(e);
            return None;
        }
    };

    let (request, response) = if ep.raw {
        (Vec::new(), None)
    } else {
        let request = match req {
            Some(req) => encoding::request(lower, db, ws, req, &methods, &path, problems),
            None => {
                if path.params().next().is_some() {
                    problems.push(format!(
                        "path `{}` has parameters, so handler `{}` needs a request type \
                         with a matching field for each",
                        path.template(),
                        ep.name
                    ));
                }
                Vec::new()
            }
        };
        let response = match resp {
            // A stream's response is its last message, all of it.
            Some(resp) if streamed.is_some() => ResponseEncoding {
                body: encoding::stream_response(lower, db, ws, resp, problems),
                ..ResponseEncoding::empty()
            },
            Some(resp) => encoding::response(lower, db, ws, resp, problems),
            None => ResponseEncoding::empty(),
        };
        (request, Some(response))
    };

    let stream = streamed.map(|types| Stream {
        incoming: types.incoming.map(|t| {
            let t = resolve(t);
            encoding::message(lower, db, ws, t, "the incoming message", problems)
        }),
        outgoing: types.outgoing.map(|t| {
            let t = resolve(t);
            encoding::message(lower, db, ws, t, "the outgoing message", problems)
        }),
    });

    Some(Endpoint {
        name: ep.name.clone(),
        handler: Handler::TypeScript {
            module: rel.to_string(),
            export: ep.name.clone(),
        },
        doc: ep.doc.clone(),
        raw: ep.raw,
        sensitive: ep.options.sensitive.unwrap_or(false),
        expose: if ep.options.expose.unwrap_or(false) {
            Expose::Default
        } else {
            Expose::None
        },
        tags: ep.options.tags.clone(),
        path,
        methods,
        request,
        response,
        body_limit,
        stream,
    })
}

/// A stream's types, as its call's type arguments and its handler give them.
struct StreamTypes<'a> {
    handshake: Option<&'a TypeExpr>,
    incoming: Option<&'a TypeExpr>,
    outgoing: Option<&'a TypeExpr>,
    /// What a stream that only takes messages answers with, if anything.
    response: Option<&'a TypeExpr>,
}

/// The types of stream `ep`: v1's forms, whose handshake comes first and may
/// be left out, as a handler that only takes the stream does.
fn stream_types<'a>(kind: StreamKind, ep: &'a FoundEndpoint) -> Result<StreamTypes<'a>, String> {
    let function = kind.function();
    let usage = match kind {
        StreamKind::In => {
            "<Incoming>, <Incoming, Response>, <Handshake, Incoming> or \
                           <Handshake, Incoming, Response>"
        }
        StreamKind::Out => "<Outgoing> or <Handshake, Outgoing>",
        StreamKind::InOut => "<Incoming, Outgoing> or <Handshake, Incoming, Outgoing>",
    };
    let args = ep.type_args.as_slice();
    let takes_both = ep.params.len() == 2;
    let (handshake, rest) = match (kind, args) {
        (StreamKind::In, [_]) | (StreamKind::Out, [_]) | (StreamKind::InOut, [_, _]) => {
            (None, args)
        }
        // The handshake and the messages, or the messages and the response:
        // whether the handler takes the handshake says which.
        (StreamKind::In, [first, rest @ ..]) if rest.len() == 1 => {
            if !ep.inline {
                return Err(format!(
                    "`{function}` with two type arguments needs its handler written in the \
                     call, whose parameters say whether the first is the handshake; write it \
                     there, or give all of <Handshake, Incoming, Response>"
                ));
            }
            if takes_both {
                (Some(first), rest)
            } else {
                (None, args)
            }
        }
        (StreamKind::In, [first, rest @ ..]) if rest.len() == 2 => (Some(first), rest),
        (StreamKind::Out, [first, rest @ ..]) if rest.len() == 1 => (Some(first), rest),
        (StreamKind::InOut, [first, rest @ ..]) if rest.len() == 2 => (Some(first), rest),
        _ => {
            return Err(format!(
                "`{function}` takes {usage} as its type arguments, not {} of them",
                args.len()
            ));
        }
    };
    if ep.params.len() > 2 || (handshake.is_none() && takes_both) {
        return Err(format!(
            "handler `{}` takes {} parameters, but `{function}` was given the types for {}: its \
             type arguments are {usage}",
            ep.name,
            ep.params.len(),
            if handshake.is_some() {
                "a handshake and a stream"
            } else {
                "a stream alone"
            }
        ));
    }
    Ok(match kind {
        StreamKind::In => StreamTypes {
            handshake,
            incoming: rest.first(),
            outgoing: None,
            response: rest.get(1).or(ep.returns.as_ref()),
        },
        StreamKind::Out => StreamTypes {
            handshake,
            incoming: None,
            outgoing: rest.first(),
            response: None,
        },
        StreamKind::InOut => StreamTypes {
            handshake,
            incoming: rest.first(),
            outgoing: rest.get(1),
            response: None,
        },
    })
}
