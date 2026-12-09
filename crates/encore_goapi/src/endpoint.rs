//! One endpoint: a route from a declarative `api.Service` tree (ADR 0023),
//! its handler adapter checked against the method's/function's signature, its
//! request and response lowered to wire encodings and schemas.

use std::collections::BTreeMap;

use encore_gotypes::items::{DeclSyntax, ParamSyntax, SignatureSyntax, TyExpr};
use encore_gotypes::ty::{Ty, TyCtx, lower_type_expr_in};
use encore_gotypes::{Basic, Def, FileScope, GoWorkspace, TyKind, def_type, file_scope};

use crate::Location;
use crate::model::{DEFAULT_BODY_LIMIT, Endpoint, Expose, GoHandler, Handler, Stream};
use crate::schema::Lowerer;
use crate::tree::API_PACKAGE;

const ALL_METHODS: [&str; 8] = [
    "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE",
];

/// Which way a stream's messages go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamKind {
    In,
    Out,
    InOut,
}

impl StreamKind {
    fn messages(self) -> usize {
        match self {
            StreamKind::In | StreamKind::Out => 1,
            StreamKind::InOut => 2,
        }
    }
}

/// Which `framework.encore.dev/v2/api` handler adapter wrapped the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdapterKind {
    Typed {
        has_req: bool,
        has_resp: bool,
        stateless: bool,
    },
    Raw {
        stateless: bool,
    },
    Stream {
        dir: StreamKind,
        has_req: bool,
        has_resp: bool,
        stateless: bool,
    },
}

impl AdapterKind {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        use AdapterKind::*;
        use StreamKind::*;
        Some(match name {
            "Handler" => Typed {
                has_req: true,
                has_resp: true,
                stateless: false,
            },
            "NoReq" => Typed {
                has_req: false,
                has_resp: true,
                stateless: false,
            },
            "NoResp" => Typed {
                has_req: true,
                has_resp: false,
                stateless: false,
            },
            "Void" => Typed {
                has_req: false,
                has_resp: false,
                stateless: false,
            },
            "Raw" => Raw { stateless: false },
            "HandleStreamIn" => Stream {
                dir: In,
                has_req: false,
                has_resp: false,
                stateless: false,
            },
            "HandleStreamInReq" => Stream {
                dir: In,
                has_req: true,
                has_resp: false,
                stateless: false,
            },
            "HandleStreamInResp" => Stream {
                dir: In,
                has_req: false,
                has_resp: true,
                stateless: false,
            },
            "HandleStreamInReqResp" => Stream {
                dir: In,
                has_req: true,
                has_resp: true,
                stateless: false,
            },
            "HandleStreamOut" => Stream {
                dir: Out,
                has_req: false,
                has_resp: false,
                stateless: false,
            },
            "HandleStreamOutReq" => Stream {
                dir: Out,
                has_req: true,
                has_resp: false,
                stateless: false,
            },
            "HandleStreamInOut" => Stream {
                dir: InOut,
                has_req: false,
                has_resp: false,
                stateless: false,
            },
            "HandleStreamInOutReq" => Stream {
                dir: InOut,
                has_req: true,
                has_resp: false,
                stateless: false,
            },

            "Func" => Typed {
                has_req: true,
                has_resp: true,
                stateless: true,
            },
            "FuncNoReq" => Typed {
                has_req: false,
                has_resp: true,
                stateless: true,
            },
            "FuncNoResp" => Typed {
                has_req: true,
                has_resp: false,
                stateless: true,
            },
            "FuncVoid" => Typed {
                has_req: false,
                has_resp: false,
                stateless: true,
            },
            "FuncRaw" => Raw { stateless: true },
            "FuncStreamIn" => Stream {
                dir: In,
                has_req: false,
                has_resp: false,
                stateless: true,
            },
            "FuncStreamInReq" => Stream {
                dir: In,
                has_req: true,
                has_resp: false,
                stateless: true,
            },
            "FuncStreamInResp" => Stream {
                dir: In,
                has_req: false,
                has_resp: true,
                stateless: true,
            },
            "FuncStreamInReqResp" => Stream {
                dir: In,
                has_req: true,
                has_resp: true,
                stateless: true,
            },
            "FuncStreamOut" => Stream {
                dir: Out,
                has_req: false,
                has_resp: false,
                stateless: true,
            },
            "FuncStreamOutReq" => Stream {
                dir: Out,
                has_req: true,
                has_resp: false,
                stateless: true,
            },
            "FuncStreamInOut" => Stream {
                dir: InOut,
                has_req: false,
                has_resp: false,
                stateless: true,
            },
            "FuncStreamInOutReq" => Stream {
                dir: InOut,
                has_req: true,
                has_resp: false,
                stateless: true,
            },
            _ => return None,
        })
    }

    pub(crate) fn stateless(self) -> bool {
        match self {
            AdapterKind::Typed { stateless, .. }
            | AdapterKind::Raw { stateless }
            | AdapterKind::Stream { stateless, .. } => stateless,
        }
    }

    fn is_raw(self) -> bool {
        matches!(self, AdapterKind::Raw { .. })
    }

    fn is_stream(self) -> bool {
        matches!(self, AdapterKind::Stream { .. })
    }
}

/// The resolved Go method, interface method, or function serving a route.
pub(crate) enum ResolvedHandler<'db> {
    Method {
        receiver_def: Def<'db>,
        pointer: bool,
        method_def: Def<'db>,
        sig: Ty<'db>,
    },
    InterfaceMethod {
        receiver_def: Def<'db>,
        declaring_iface: Def<'db>,
        method_name: String,
        sig: Ty<'db>,
        sig_syntax: SignatureSyntax,
        doc: Option<String>,
    },
    Func {
        def: Def<'db>,
    },
}

/// One route extracted from an `api.Service` tree.
pub(crate) struct RouteDecl<'db> {
    pub location: Location,
    pub full_path: String,
    pub explicit_methods: Option<Vec<String>>,
    pub name_override: Option<String>,
    pub doc_override: Option<String>,
    pub expose: Vec<String>,
    pub tags: BTreeMap<String, String>,
    pub sensitive: bool,
    /// `None` = default (`DEFAULT_BODY_LIMIT`); `Some(None)` = unlimited (`NoBodyLimit`);
    /// `Some(Some(n))` = explicit byte limit.
    pub body_limit: Option<Option<u64>>,
    /// Whether `BodyLimit` was explicitly set to a non-zero value on the `api.Route`
    /// literal itself (rather than inherited from `api.Service` or `api.Group`).
    pub route_body_limit: bool,
    pub adapter: AdapterKind,
    pub handler: ResolvedHandler<'db>,
}

/// Context shared across all endpoints in a service.
pub(crate) struct Cx<'a, 'db> {
    pub db: &'db dyn salsa::Database,
    pub ws: GoWorkspace,
    pub lower: &'a mut Lowerer<'db>,
}

/// Analyzes one declarative route entry into an [`Endpoint`], or returns all
/// diagnostics found for it.
pub(crate) fn analyze<'db>(
    cx: &mut Cx<'_, 'db>,
    decl: &RouteDecl<'db>,
) -> Result<Endpoint, Vec<String>> {
    let db = cx.db;
    let mut problems = Vec::new();

    // Extract handler identity, doc comment, signature syntax, and resolved signature.
    let (go_handler, default_name, default_doc, scope_def, sig_syntax, sig_ty) = match &decl.handler
    {
        ResolvedHandler::Method {
            receiver_def,
            pointer,
            method_def,
            sig,
        } => {
            let DeclSyntax::Func(func) = &**method_def.syntax(db) else {
                return Err(vec!["could not read method declaration".into()]);
            };
            let pkg = receiver_def.package(db);
            let method_name = method_def.key(db).name.to_string();
            let handler = GoHandler {
                package: pkg_name_for_handler(db, pkg),
                receiver: receiver_def.key(db).name.to_string(),
                pointer: *pointer,
                method: method_name.clone(),
            };
            (
                handler,
                method_name,
                doc_text(method_def.doc(db).as_deref()),
                *method_def,
                func.sig.clone(),
                *sig,
            )
        }
        ResolvedHandler::InterfaceMethod {
            receiver_def,
            declaring_iface,
            method_name,
            sig,
            sig_syntax,
            doc,
        } => {
            let pkg = receiver_def.package(db);
            let handler = GoHandler {
                package: pkg_name_for_handler(db, pkg),
                receiver: receiver_def.key(db).name.to_string(),
                pointer: false,
                method: method_name.clone(),
            };
            (
                handler,
                method_name.clone(),
                doc_text(doc.as_deref()),
                *declaring_iface,
                sig_syntax.clone(),
                *sig,
            )
        }
        ResolvedHandler::Func { def } => {
            let DeclSyntax::Func(func) = &**def.syntax(db) else {
                return Err(vec!["could not read function declaration".into()]);
            };
            let pkg = def.package(db);
            let fn_name = def.key(db).name.to_string();
            let handler = GoHandler {
                package: pkg_name_for_handler(db, pkg),
                receiver: String::new(),
                pointer: false,
                method: fn_name.clone(),
            };
            (
                handler,
                fn_name,
                doc_text(def.doc(db).as_deref()),
                *def,
                func.sig.clone(),
                def_type(db, *def),
            )
        }
    };

    // Endpoint name.
    let name = match &decl.name_override {
        Some(n) if is_identifier(n) => n.clone(),
        Some(n) => {
            problems.push(format!(
                "endpoint name {n:?} must be an identifier (letters, digits, `_`)"
            ));
            default_name.clone()
        }
        None => default_name.clone(),
    };

    // Expose gateways.
    let mut gateways = Vec::new();
    for g in &decl.expose {
        let g = g.trim();
        if g.is_empty() {
            problems.push("empty gateway name in `Expose`".into());
        } else {
            gateways.push(g.to_string());
        }
    }
    gateways.sort();
    gateways.dedup();
    let expose = if gateways.is_empty() {
        Expose::None
    } else {
        Expose::Gateways(gateways)
    };

    // Path.
    let path = match crate::path::parse(&decl.full_path) {
        Ok(p) => p,
        Err(why) => {
            problems.push(why);
            crate::model::Path {
                segments: Vec::new(),
            }
        }
    };

    // Signature.
    let scope = file_scope(db, cx.ws, scope_def.package(db), scope_def.file(db));
    let TyKind::Signature(sig) = sig_ty.kind(db) else {
        return Err(vec!["could not read handler signature".into()]);
    };
    let shape = match signature(scope, scope_def, &sig_syntax, &sig, db) {
        Ok(shape) => shape,
        Err(why) => {
            problems.push(why);
            return Err(problems);
        }
    };

    // Verify adapter matches the resolved signature shape.
    check_adapter_shape(&default_name, decl.adapter, &shape, &mut problems);

    let raw = decl.adapter.is_raw() || matches!(shape, Shape::Raw);
    let streams = decl.adapter.is_stream() || matches!(shape, Shape::Stream { .. });
    let has_request = matches!(
        shape,
        Shape::Typed { req: Some(_), .. } | Shape::Stream { req: Some(_), .. }
    );

    // Body limit.
    if streams && decl.route_body_limit {
        problems.push(format!(
            "`BodyLimit` cannot be set on stream endpoint `{default_name}`: a stream is a \
             GET without a body"
        ));
    }
    let body_limit = match decl.body_limit {
        Some(limit) => limit,
        None => Some(DEFAULT_BODY_LIMIT),
    };

    // HTTP methods.
    let mut methods: Vec<String> = match &decl.explicit_methods {
        Some(list) => {
            let mut out = Vec::new();
            for m in list {
                let m = m.to_ascii_uppercase();
                if m == "*" {
                    out.extend(ALL_METHODS.iter().map(|m| m.to_string()));
                } else if ALL_METHODS.contains(&m.as_str()) {
                    out.push(m);
                } else {
                    problems.push(format!("unknown HTTP method {m:?}"));
                }
            }
            if streams && out.iter().any(|m| m != "GET") {
                problems.push(format!(
                    "stream endpoint `{default_name}` only supports `GET` (WebSocket handshake)"
                ));
            }
            out
        }
        None if streams => vec!["GET".into()],
        None if raw => ALL_METHODS.iter().map(|m| m.to_string()).collect(),
        None if has_request => vec!["POST".into()],
        None => vec!["GET".into(), "POST".into()],
    };
    methods.sort();
    methods.dedup();
    if methods.is_empty() && !raw {
        problems.push(format!(
            "endpoint `{name}` must specify at least one HTTP method"
        ));
    }

    // Encodings & schemas.
    let stream = match &shape {
        Shape::Stream {
            incoming, outgoing, ..
        } => {
            let mut message = |ty: &Option<Ty<'db>>, what| {
                ty.map(|ty| crate::encoding::message(cx.lower, db, ty, what, &mut problems))
            };
            Some(Stream {
                incoming: message(incoming, "the incoming message"),
                outgoing: message(outgoing, "the outgoing message"),
            })
        }
        _ => None,
    };
    let (request, response) = match shape {
        Shape::Raw => (Vec::new(), None),
        Shape::Typed { req, resp } | Shape::Stream { req, resp, .. } => {
            let resp = match resp {
                Some(resp) if streams => Some(crate::model::ResponseEncoding {
                    body: Some(crate::encoding::message(
                        cx.lower,
                        db,
                        resp,
                        "the response",
                        &mut problems,
                    )),
                    ..crate::model::ResponseEncoding::empty()
                }),
                Some(resp) => Some(crate::encoding::response(cx.lower, db, resp, &mut problems)),
                None => None,
            };
            let request = match req {
                Some(req) => crate::encoding::request(cx.lower, db, req, &methods, &mut problems),
                None => Vec::new(),
            };
            let response = Some(resp.unwrap_or_else(crate::model::ResponseEncoding::empty));

            // Every path parameter has one field, and every path field a parameter.
            let declared: Vec<&str> = path.params().collect();
            let fields: Vec<&crate::model::Param> = request
                .first()
                .map(|e| e.path.iter().collect())
                .unwrap_or_default();
            for p in &declared {
                if !fields.iter().any(|f| f.name == *p) {
                    problems.push(if has_request {
                        format!(
                            "the path parameter {{{p}}} has no request field; add one tagged \
                             `path:\"{p}\"`"
                        )
                    } else {
                        format!(
                            "the path parameter {{{p}}} needs a request struct with a field \
                             tagged `path:\"{p}\"`"
                        )
                    });
                }
            }
            for f in &fields {
                if path.is_wildcard(&f.name)
                    && !matches!(
                        f.schema.kind,
                        crate::model::SchemaKind::String(_) | crate::model::SchemaKind::Ref { .. }
                    )
                {
                    problems.push(format!(
                        "request field `{}` binds wildcard `{{*{}}}` and must be a string",
                        f.field, f.name
                    ));
                }
                if !declared.contains(&f.name.as_str()) {
                    problems.push(format!(
                        "the request field {} is tagged `path:\"{}\"`, but the path {} has \
                         no such parameter",
                        f.field,
                        f.name,
                        path.template()
                    ));
                }
            }
            (request, response)
        }
    };

    cx.lower.flush();
    problems.append(&mut cx.lower.problems);

    if !problems.is_empty() {
        return Err(problems);
    }

    Ok(Endpoint {
        name,
        handler: Handler::Go(go_handler),
        doc: decl.doc_override.clone().or(default_doc),
        raw,
        sensitive: decl.sensitive,
        expose,
        tags: decl.tags.clone(),
        path,
        methods,
        request,
        response,
        body_limit: if streams { None } else { body_limit },
        stream,
    })
}

fn check_adapter_shape(
    name: &str,
    adapter: AdapterKind,
    shape: &Shape<'_>,
    problems: &mut Vec<String>,
) {
    let ok = match (adapter, shape) {
        (AdapterKind::Raw { .. }, Shape::Raw) => true,
        (
            AdapterKind::Typed {
                has_req, has_resp, ..
            },
            Shape::Typed { req, resp },
        ) => req.is_some() == has_req && resp.is_some() == has_resp,
        (
            AdapterKind::Stream {
                dir,
                has_req,
                has_resp,
                ..
            },
            Shape::Stream {
                req,
                incoming,
                outgoing,
                resp,
            },
        ) => {
            let actual_dir = match (incoming.is_some(), outgoing.is_some()) {
                (true, true) => StreamKind::InOut,
                (true, false) => StreamKind::In,
                (false, true) => StreamKind::Out,
                (false, false) => return,
            };
            actual_dir == dir && req.is_some() == has_req && resp.is_some() == has_resp
        }
        _ => false,
    };
    if !ok {
        problems.push(format!(
            "handler `{name}` signature does not match the chosen `api` adapter"
        ));
    }
}

fn pkg_name_for_handler<'db>(
    db: &'db dyn salsa::Database,
    pkg: encore_gotypes::Package<'db>,
) -> String {
    if &**pkg.name(db) == "main" {
        "main".to_string()
    } else {
        pkg.import_path(db).to_string()
    }
}

pub(crate) fn doc_text(doc: Option<&str>) -> Option<String> {
    let lines: Vec<&str> = doc?
        .lines()
        .filter(|line| !is_pragma(line))
        .map(|line| line.strip_prefix(' ').unwrap_or(line).trim_end())
        .collect();
    let trimmed = lines.join("\n");
    let trimmed = trimmed.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn is_pragma(line: &str) -> bool {
    let Some((name, _)) = line.split_once(':') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

enum Shape<'db> {
    Raw,
    Typed {
        req: Option<Ty<'db>>,
        resp: Option<Ty<'db>>,
    },
    Stream {
        req: Option<Ty<'db>>,
        incoming: Option<Ty<'db>>,
        outgoing: Option<Ty<'db>>,
        resp: Option<Ty<'db>>,
    },
}

const STREAM_SHAPES: &str = "func(ctx context.Context[, handshake *Handshake], stream S) error, \
                             where S is *api.StreamIn[In], *api.StreamOut[Out] or \
                             *api.StreamInOut[In, Out]; with a *api.StreamIn[In] it may return \
                             (*Response, error)";

const TYPED_SHAPES: &str = "func(ctx context.Context[, req *Request]) ([*Response,] error)";

fn signature<'db>(
    scope: &FileScope<'db>,
    scope_def: Def<'db>,
    sig_syntax: &SignatureSyntax,
    sig: &encore_gotypes::Signature<'db>,
    db: &'db dyn salsa::Database,
) -> Result<Shape<'db>, String> {
    let params = &sig_syntax.params;
    let results = &sig_syntax.results;
    if sig_syntax.variadic {
        return Err(format!(
            "invalid endpoint signature; expected {TYPED_SHAPES}"
        ));
    }

    // Raw: func(w http.ResponseWriter, req *http.Request).
    if params.len() == 2
        && is_qualified(scope, &params[0].ty, "net/http", "ResponseWriter")
        && matches!(&params[1].ty, TyExpr::Pointer(inner) if is_qualified(scope, inner, "net/http", "Request"))
    {
        if !results.is_empty() {
            return Err("raw endpoints must not have a return value".into());
        }
        return Ok(Shape::Raw);
    }

    let first_is_ctx = params
        .first()
        .is_some_and(|p| is_qualified(scope, &p.ty, "context", "Context"));

    let stream = params.last().and_then(|p| stream_param(scope, &p.ty));
    if let Some((kind, args)) = stream {
        let invalid = || format!("invalid stream endpoint signature; expected {STREAM_SHAPES}");
        let pointer = matches!(params.last().map(|p| &p.ty), Some(TyExpr::Pointer(_)));
        if !first_is_ctx
            || !pointer
            || !matches!(params.len(), 2 | 3)
            || args.len() != kind.messages()
        {
            return Err(invalid());
        }
        let req = match params.len() {
            3 => Some(pointee(
                &params[1],
                sig.params.get(1).copied(),
                db,
                "handshake",
            )?),
            _ => None,
        };
        let resp = match results.as_slice() {
            [e] if returns_error(e, sig.results.first().copied(), db) => None,
            [r, e]
                if kind == StreamKind::In && returns_error(e, sig.results.get(1).copied(), db) =>
            {
                Some(pointee(r, sig.results.first().copied(), db, "response")?)
            }
            _ => return Err(invalid()),
        };
        let mut args = args
            .iter()
            .map(|arg| lower_type_expr_in(db, TyCtx::of(db, scope_def), &[], arg));
        let incoming = (kind != StreamKind::Out).then(|| args.next()).flatten();
        let outgoing = (kind != StreamKind::In).then(|| args.next()).flatten();
        return Ok(Shape::Stream {
            req,
            incoming,
            outgoing,
            resp,
        });
    }
    if !first_is_ctx || params.len() > 2 {
        return Err(format!(
            "invalid endpoint signature; expected {TYPED_SHAPES}"
        ));
    }
    let req = match params.get(1) {
        None => None,
        Some(p) => Some(pointee(p, sig.params.get(1).copied(), db, "request")?),
    };
    let resp = match results.as_slice() {
        [e] if returns_error(e, sig.results.first().copied(), db) => None,
        [r, e] if returns_error(e, sig.results.get(1).copied(), db) => {
            Some(pointee(r, sig.results.first().copied(), db, "response")?)
        }
        _ => {
            return Err(format!(
                "invalid endpoint signature; expected {TYPED_SHAPES}"
            ));
        }
    };
    Ok(Shape::Typed { req, resp })
}

fn returns_error<'db>(p: &ParamSyntax, ty: Option<Ty<'db>>, db: &'db dyn salsa::Database) -> bool {
    matches!(&p.ty, TyExpr::Name(n) if &**n == "error")
        && ty.is_some_and(|t| matches!(t.kind(db), TyKind::Basic(Basic::Error)))
}

fn stream_param<'e>(scope: &FileScope<'_>, ty: &'e TyExpr) -> Option<(StreamKind, &'e [TyExpr])> {
    let ty = match ty {
        TyExpr::Pointer(inner) => &**inner,
        _ => ty,
    };
    let (base, args) = match ty {
        TyExpr::Instantiate { base, args } => (&**base, args.as_slice()),
        other => (other, &[][..]),
    };
    [
        ("StreamIn", StreamKind::In),
        ("StreamOut", StreamKind::Out),
        ("StreamInOut", StreamKind::InOut),
    ]
    .into_iter()
    .find(|(name, _)| is_qualified(scope, base, API_PACKAGE, name))
    .map(|(_, kind)| (kind, args))
}

fn pointee<'db>(
    p: &ParamSyntax,
    ty: Option<Ty<'db>>,
    db: &'db dyn salsa::Database,
    what: &str,
) -> Result<Ty<'db>, String> {
    match (&p.ty, ty.map(|t| t.kind(db))) {
        (TyExpr::Pointer(_), Some(TyKind::Pointer(inner))) => Ok(inner),
        _ => Err(format!(
            "the {what} must be a pointer to a struct, as in {TYPED_SHAPES}"
        )),
    }
}

fn is_qualified(scope: &FileScope<'_>, ty: &TyExpr, path: &str, name: &str) -> bool {
    match ty {
        TyExpr::Qualified { pkg, name: n } => {
            &**n == name && scope.imports.get(pkg).is_some_and(|p| &**p == path)
        }
        _ => false,
    }
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
