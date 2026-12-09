//! Where each field of a request or response travels (ADR 0010): the Go
//! framework's rules in TypeScript's terms.
//!
//! - A request field named like a path parameter is that parameter.
//! - `Header<…>`, `Query<…>` and `Cookie<…>` place a field, under the name
//!   the marker gives or the field's own.
//! - An untagged field goes to the query string, named as written, for GET,
//!   HEAD and DELETE, and to the JSON body otherwise.
//! - A response field typed `Header<…>` is a header; the rest is the body.

use encore_apimodel::{
    Literal, Param, Path, RequestEncoding, ResponseEncoding, Schema, SchemaKind, StringFormat,
    StructField,
};
use encore_tstypes::{Basic, ObjectTy, TsWorkspace, Ty, TyKind, concrete};

use crate::schema::{Lowerer, WireMarker};

/// The methods whose untagged fields travel in the query string.
const QUERY_METHODS: [&str; 3] = ["DELETE", "GET", "HEAD"];

/// One field of a payload, its marker peeled off.
struct Placed {
    field: String,
    /// The marker's name for it, or its own.
    wire: String,
    schema: Schema,
    optional: bool,
    doc: Option<String>,
    marker: Option<WireMarker>,
    /// The text form its type has, for a parameter.
    text: TextForm,
}

/// The fields of a payload, and the index signature beside them
/// (`[key: string]: V`, `Record<string, V>`): members a JSON body alone can
/// carry.
struct Payload<'db> {
    fields: Vec<Placed>,
    index: Option<(Ty<'db>, Ty<'db>)>,
}

/// Whether a type has a text form a parameter can travel in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TextForm {
    /// A string, number, boolean or `Date`, or literals or a union of them.
    Scalar,
    /// An array of those.
    List,
    /// Neither: an object, a tuple, a map.
    None,
}

/// The text form of `t`, read from the type itself, through the names a
/// schema only refers to.
fn text_form<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, t: Ty<'db>) -> TextForm {
    fn scalar<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, t: Ty<'db>, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        match concrete(db, ws, t).kind(db) {
            TyKind::Basic(b) => !matches!(b, Basic::Object | Basic::Symbol | Basic::Never),
            TyKind::Literal(_) => true,
            TyKind::Union(parts) => parts.iter().all(|p| scalar(db, ws, *p, depth + 1)),
            // A scalar with validation markers: `string & MinLen<1>`.
            TyKind::Intersection(parts) => parts.iter().any(|p| {
                !matches!(concrete(db, ws, *p).kind(db), TyKind::Object(_))
                    && scalar(db, ws, *p, depth + 1)
            }),
            // What the layer cannot see is for the runtime to check.
            TyKind::Unresolved { .. } | TyKind::Param { .. } => true,
            _ => false,
        }
    }
    match concrete(db, ws, t).kind(db) {
        TyKind::Array(elem) if scalar(db, ws, elem, 0) => TextForm::List,
        TyKind::Array(_) => TextForm::None,
        _ if scalar(db, ws, t, 0) => TextForm::Scalar,
        _ => TextForm::None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Loc {
    Path,
    Header,
    Query,
    Cookie,
}

/// The fields of payload type `ty`, or `None` (reported) when it is not an
/// object type.
fn place<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    ty: Ty<'db>,
    what: &str,
    problems: &mut Vec<String>,
) -> Option<Payload<'db>> {
    let expanded = concrete(db, ws, ty);
    let TyKind::Object(obj) = expanded.kind(db) else {
        problems.push(format!(
            "{what} must be an object type (an interface or type literal)"
        ));
        return None;
    };
    let mut out = Vec::with_capacity(obj.fields.len());
    for field in &obj.fields {
        let context = format!("{what} field {}", field.name);
        let (ft, undefined) = lower.member(field.typ, &context);
        let (marker, name) = match &ft.marker {
            Some((m, name)) => (Some(*m), name.clone()),
            None => (None, None),
        };
        out.push(Placed {
            field: field.name.to_string(),
            wire: name.unwrap_or_else(|| field.name.to_string()),
            schema: ft.schema.with_sensitivity(field.sensitive),
            optional: field.optional || undefined,
            doc: field.doc.as_deref().map(str::to_string),
            marker,
            text: text_form(db, ws, ft.typ),
        });
    }
    Some(Payload {
        fields: out,
        index: obj.index,
    })
}

/// The encodings of a request of type `req` for `methods`, one per group
/// that places an untagged field alike. `path` is the endpoint's path, whose
/// parameters the request's fields of the same names fill.
pub(crate) fn request<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    req: Ty<'db>,
    methods: &[String],
    path: &Path,
    problems: &mut Vec<String>,
) -> Vec<RequestEncoding> {
    let Some(Payload { fields, index }) = place(lower, db, ws, req, "the request", problems) else {
        return Vec::new();
    };
    let params: Vec<&str> = path.params().collect();

    let (query_methods, body_methods): (Vec<String>, Vec<String>) = methods
        .iter()
        .cloned()
        .partition(|m| QUERY_METHODS.contains(&m.as_str()));
    let named = matches!(req.kind(db), TyKind::Named { .. });

    let mut out = Vec::new();
    for (group, untagged_query) in [(query_methods, true), (body_methods, false)] {
        if group.is_empty() {
            continue;
        }
        if untagged_query && index.is_some() {
            problems.push(format!(
                "the request has an index signature, members of any name, which only a JSON \
                 body can carry: a {} request has none",
                group.join(", ")
            ));
        }
        let mut enc = RequestEncoding {
            methods: group,
            path: Vec::new(),
            header: Vec::new(),
            query: Vec::new(),
            cookie: Vec::new(),
            body: None,
        };
        let mut body = Vec::new();
        for f in &fields {
            let loc = if params.contains(&f.field.as_str()) {
                if f.marker.is_some() {
                    problems.push(format!(
                        "request field `{}` is bound to path parameter `:{}` and cannot also \
                         be a header, query parameter, or cookie",
                        f.field, f.field
                    ));
                }
                Some(Loc::Path)
            } else {
                match f.marker {
                    Some(WireMarker::Header) => Some(Loc::Header),
                    Some(WireMarker::Query) => Some(Loc::Query),
                    Some(WireMarker::Cookie) => Some(Loc::Cookie),
                    Some(WireMarker::Status) => {
                        problems.push(format!(
                            "request field `{}` uses `HttpStatus`, which is only valid on \
                             response fields",
                            f.field
                        ));
                        continue;
                    }
                    None if untagged_query => Some(Loc::Query),
                    None => None,
                }
            };
            let Some(loc) = loc else {
                body.push(f);
                continue;
            };
            let context = format!("the request field {}", f.field);
            check_param(&f.schema, f.text, loc, &context, problems);
            if loc == Loc::Header {
                check_header_name(&f.wire, &context, problems);
            }
            // A wildcard takes the rest of the path: text.
            if loc == Loc::Path
                && path.is_wildcard(&f.field)
                && !matches!(f.schema.kind, SchemaKind::String(StringFormat::Plain))
            {
                problems.push(format!(
                    "{context} binds wildcard `{{*{}}}` and must be a string",
                    f.field
                ));
            }
            let param = Param {
                name: if loc == Loc::Path {
                    f.field.clone()
                } else {
                    f.wire.clone()
                },
                field: f.field.clone(),
                schema: f.schema.clone(),
                optional: loc != Loc::Path && f.optional,
                doc: f.doc.clone(),
            };
            match loc {
                Loc::Path => enc.path.push(param),
                Loc::Header => enc.header.push(param),
                Loc::Query => enc.query.push(param),
                Loc::Cookie => enc.cookie.push(param),
            }
        }
        // The path parameters in the order the path names them.
        enc.path.sort_by_key(|p| {
            params
                .iter()
                .position(|n| *n == p.field)
                .unwrap_or(usize::MAX)
        });
        let index = if untagged_query { None } else { index };
        enc.body = body_schema(lower, req, named, &body, fields.len(), index, "the request");
        out.push(enc);
    }

    for p in &params {
        if !fields.iter().any(|f| f.field == *p) {
            problems.push(format!(
                "the path parameter :{p} has no request field; add a field named {p}"
            ));
        }
    }
    out
}

/// The encoding of a response of type `resp`.
pub(crate) fn response<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    resp: Ty<'db>,
    problems: &mut Vec<String>,
) -> ResponseEncoding {
    let expanded = concrete(db, ws, resp);
    match expanded.kind(db) {
        // No body at all.
        TyKind::Basic(Basic::Void | Basic::Undefined) => return ResponseEncoding::empty(),
        // A bare value (`Promise<string>`, `Promise<User[]>`) is the body.
        TyKind::Object(_) => {}
        _ => {
            return ResponseEncoding {
                body: Some(lower.lower(resp, "the response")),
                ..ResponseEncoding::empty()
            };
        }
    }
    let mut enc = ResponseEncoding::empty();
    let Some(Payload { fields, index }) = place(lower, db, ws, resp, "the response", problems)
    else {
        return enc;
    };
    let mut body = Vec::new();
    for f in &fields {
        match f.marker {
            Some(WireMarker::Header) => {
                let context = format!("the response field {}", f.field);
                check_param(&f.schema, f.text, Loc::Header, &context, problems);
                check_header_name(&f.wire, &context, problems);
                enc.header.push(Param {
                    name: f.wire.clone(),
                    field: f.field.clone(),
                    schema: f.schema.clone(),
                    optional: true,
                    doc: f.doc.clone(),
                });
            }
            // A cookie the response sets: a value, or the cookie with its
            // options (`CookieWithOptions`).
            Some(WireMarker::Cookie) => {
                let context = format!("the response field {}", f.field);
                if !matches!(
                    f.schema.kind,
                    SchemaKind::Struct { .. } | SchemaKind::Ref { .. }
                ) {
                    check_param(&f.schema, f.text, Loc::Cookie, &context, problems);
                }
                enc.cookie.push(Param {
                    name: f.wire.clone(),
                    field: f.field.clone(),
                    schema: f.schema.clone(),
                    optional: true,
                    doc: f.doc.clone(),
                });
            }
            Some(WireMarker::Status) => {
                if let Some(other) = &enc.status {
                    problems.push(format!(
                        "response fields `{other}` and `{}` are both marked as `HttpStatus`; \
                         only one is allowed",
                        f.field
                    ));
                }
                enc.status = Some(f.field.clone());
            }
            Some(WireMarker::Query) => problems.push(format!(
                "response field `{}` cannot be a query parameter; response fields can only \
                 be headers, cookies, status codes, or body fields",
                f.field
            )),
            None => body.push(f),
        }
    }
    let named = matches!(resp.kind(db), TyKind::Named { .. });
    enc.body = body_schema(
        lower,
        resp,
        named,
        &body,
        fields.len(),
        index,
        "the response",
    );
    enc
}

/// The schema of a message of type `ty`, all of which is in the message: a
/// field a marker places elsewhere has nowhere to travel.
pub(crate) fn message<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    ty: Ty<'db>,
    what: &str,
    problems: &mut Vec<String>,
) -> Schema {
    if let TyKind::Object(obj) = concrete(db, ws, ty).kind(db) {
        for field in &obj.fields {
            let context = format!("{what} field {}", field.name);
            if lower.member(field.typ, &context).0.marker.is_some() {
                problems.push(format!(
                    "{what} field `{}` is marked to travel outside the message; a stream's \
                     messages are JSON, so only its handshake may have such fields",
                    field.name
                ));
            }
        }
    }
    lower.lower(ty, what)
}

/// The schema of a stream's response of type `ty`, its last message; `None`
/// when it returns nothing.
pub(crate) fn stream_response<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    ty: Ty<'db>,
    problems: &mut Vec<String>,
) -> Option<Schema> {
    match concrete(db, ws, ty).kind(db) {
        TyKind::Basic(Basic::Void | Basic::Undefined) => None,
        _ => Some(message(lower, db, ws, ty, "the response", problems)),
    }
}

/// The body of payload `ty` whose body fields are `fields`, out of `total`,
/// beside the index signature `index`: its own type when they are all of it
/// and it is named, an object of them otherwise (a map when the signature is
/// all there is), `None` when there is nothing.
fn body_schema<'db>(
    lower: &mut Lowerer<'db>,
    ty: Ty<'db>,
    named: bool,
    fields: &[&Placed],
    total: usize,
    index: Option<(Ty<'db>, Ty<'db>)>,
    what: &str,
) -> Option<Schema> {
    if fields.is_empty() && index.is_none() {
        return None;
    }
    if fields.len() == total && named {
        return Some(lower.lower(ty, what));
    }
    let Some(index) = index else {
        return Some(Schema::new(SchemaKind::object(members(fields))));
    };
    // The signature alone is a map; beside fields, what their other members
    // hold.
    let signature = lower.object(
        &ObjectTy {
            fields: Vec::new(),
            index: Some(index),
        },
        what,
    );
    if fields.is_empty() {
        return Some(signature);
    }
    let additional = match signature.kind {
        SchemaKind::Map { value, .. } => Some(value),
        _ => None,
    };
    Some(Schema::new(SchemaKind::Struct {
        fields: members(fields),
        additional,
    }))
}

fn members(fields: &[&Placed]) -> Vec<StructField> {
    fields
        .iter()
        .map(|f| StructField {
            name: f.field.clone(),
            field: f.field.clone(),
            schema: f.schema.clone(),
            optional: f.optional,
            doc: f.doc.clone(),
        })
        .collect()
}

/// Checks that a parameter's type has a text form the runtime can parse: a
/// string, a number, a boolean, a string literal (or a union of them) or a
/// `Date`, and for a header or query parameter an array of one. `text` is
/// what the type itself says, which decides for a schema that only names it.
fn check_param(schema: &Schema, text: TextForm, loc: Loc, what: &str, problems: &mut Vec<String>) {
    fn named(s: &Schema) -> bool {
        match &s.kind {
            SchemaKind::Ref { .. } => true,
            SchemaKind::Union(members) => members.iter().any(named),
            SchemaKind::Array { items, .. } => named(items),
            _ => false,
        }
    }
    fn scalar(s: &Schema) -> bool {
        match &s.kind {
            SchemaKind::String(StringFormat::Plain | StringFormat::DateTime)
            | SchemaKind::Float { .. }
            | SchemaKind::Int { .. }
            | SchemaKind::Bool
            | SchemaKind::Any => true,
            SchemaKind::Literal(Literal::Str(_) | Literal::Number(_) | Literal::Bool(_)) => true,
            SchemaKind::Union(members) => members.iter().all(scalar),
            _ => false,
        }
    }
    let lists = matches!(loc, Loc::Header | Loc::Query);
    if named(schema) {
        // A named type: an alias of a scalar is one, an interface is not.
        match text {
            TextForm::Scalar => return,
            TextForm::List if lists => return,
            _ => {}
        }
    } else {
        if scalar(schema) {
            return;
        }
        if lists
            && let SchemaKind::Array { items: elem, .. } = &schema.kind
            && scalar(elem)
        {
            return;
        }
    }
    let (place, allowed) = match loc {
        Loc::Path => ("path parameter", "a string, number, boolean or Date"),
        Loc::Cookie => ("cookie", "a string, number, boolean or Date"),
        Loc::Header => (
            "header",
            "a string, number, boolean or Date, or an array of one",
        ),
        Loc::Query => (
            "query parameter",
            "a string, number, boolean or Date, or an array of one",
        ),
    };
    problems.push(format!("{what} is a {place}, which must be {allowed}"));
}

/// Checks that a header name is not one of Encore's own, `X-Encore-…`,
/// which its gateways and runtimes set and read.
fn check_header_name(name: &str, context: &str, problems: &mut Vec<String>) {
    if name.to_ascii_lowercase().starts_with("x-encore-") {
        problems.push(format!(
            "{context} uses reserved header name {name:?}; `X-Encore-…` headers are reserved by Encore"
        ));
    }
}
