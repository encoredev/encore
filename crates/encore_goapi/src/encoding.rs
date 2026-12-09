//! Where each field of a request or response travels: the rules of the API
//! Framework's wire format (parser ADR 0023), which the Go runtime
//! (`framework.encore.dev/v2`, in `sdk/go-api`) follows too.
//!
//! - `path:"name"`, `header:"Name"`, `query:"name"` and `cookie:"name"` place
//!   a request field; a name of `-` drops it; a field takes at most one.
//! - An untagged field goes to the query string, snake_cased, for `GET`,
//!   `HEAD` and `DELETE`, and to the JSON body for every other method; so an
//!   endpoint answering both kinds has two encodings.
//! - A response field tagged `header:"Name"` is a header, one tagged
//!   `cookie:"name"` a cookie it sets (an `http.Cookie` with its options, or
//!   a value), and one tagged `encore:"httpstatus"` the response's status
//!   code; every other one is in the JSON body.
//! - A header named `X-Encore-…` is Encore's own, and no field's.
//! - Fields are found as `encoding/json/v2` finds them, embedded structs'
//!   promoted; `json:"-"` drops an untagged field.
//! - A path, header, query or cookie value is a string, a boolean, a number
//!   or a type with text methods (`time.Time`, a UUID), parsed from its text;
//!   a header or query value may also be a slice of one, repeated.

use encore_gotypes::{Basic, Ty, TyKind, underlying};

use crate::model::{Param, RequestEncoding, ResponseEncoding, Schema, SchemaKind};
use crate::schema::{Encoded, JsonField, Lowerer, encoded_by_methods, struct_fields, unalias};
use crate::tags::{EncoreTag, location_name, sensitive, snake_case};

/// The location tags a request field may carry.
const REQUEST_TAGS: [&str; 4] = ["path", "header", "query", "cookie"];

/// The methods whose untagged fields travel in the query string.
const QUERY_METHODS: [&str; 3] = ["DELETE", "GET", "HEAD"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loc {
    Path,
    Header,
    Query,
    Cookie,
    Body,
    /// The response's status code: `encore:"httpstatus"`.
    Status,
}

/// Whether a field's tag marks it the response's status code.
fn is_status(tag: Option<&str>) -> bool {
    EncoreTag::parse(tag).httpstatus
}

/// A payload's fields, placed.
struct Placement<'db> {
    placed: Vec<Placed<'db>>,
    /// Its embedded fallback, taking the body's other members.
    fallback: Option<Option<Ty<'db>>>,
    /// Whether the payload type encodes itself (`MarshalJSON`, or one
    /// promoted from an embedded type): its body is then the whole value, as
    /// its methods write and read it, and only its location-tagged fields
    /// travel elsewhere.
    self_encoded: bool,
}

/// A field placed by a location tag, or `None` for an untagged one.
struct Placed<'db> {
    field: JsonField<'db>,
    tagged: Option<(Loc, String)>,
}

/// The encodings of a request of struct type `req` for `methods`, one per
/// group that places an untagged field alike. `named` is whether `req` is a
/// named type, whose schema a body holding all of it can refer to.
pub(crate) fn request<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    req: Ty<'db>,
    methods: &[String],
    problems: &mut Vec<String>,
) -> Vec<RequestEncoding> {
    let Some(placement) = place(db, req, &REQUEST_TAGS, false, "the request", problems) else {
        return Vec::new();
    };
    let Placement {
        placed,
        fallback,
        self_encoded,
    } = placement;

    let (query_methods, body_methods): (Vec<String>, Vec<String>) = methods
        .iter()
        .cloned()
        .partition(|m| QUERY_METHODS.contains(&m.as_str()));

    let mut out = Vec::new();
    for (group, untagged) in [(query_methods, Loc::Query), (body_methods, Loc::Body)] {
        if group.is_empty() {
            continue;
        }
        let mut enc = RequestEncoding {
            methods: group,
            path: Vec::new(),
            header: Vec::new(),
            query: Vec::new(),
            cookie: Vec::new(),
            body: None,
        };
        let mut body_fields: Vec<&JsonField<'db>> = Vec::new();
        for p in &placed {
            let (loc, name) = match &p.tagged {
                Some((loc, name)) => (*loc, name.clone()),
                None if untagged == Loc::Query => (Loc::Query, snake_case(&p.field.go_name)),
                None => (Loc::Body, String::new()),
            };
            if loc == Loc::Body {
                body_fields.push(&p.field);
                continue;
            }
            let context = format!("the request field {}", p.field.go_name);
            check_param_type(db, p.field.ty, loc, &context, problems);
            if loc == Loc::Header {
                check_header_name(&name, &context, problems);
            }
            let param = Param {
                name,
                field: p.field.go_name.clone(),
                schema: lower
                    .lower(p.field.ty, &context)
                    .with_sensitivity(sensitive(p.field.tag.as_deref())),
                optional: loc != Loc::Path,
                doc: p.field.doc.clone(),
            };
            match loc {
                Loc::Path => enc.path.push(param),
                Loc::Header => enc.header.push(param),
                Loc::Query => enc.query.push(param),
                Loc::Cookie => enc.cookie.push(param),
                Loc::Body | Loc::Status => unreachable!(),
            }
        }
        enc.body = if self_encoded {
            (untagged == Loc::Body).then(|| lower.lower(req, "the request"))
        } else {
            body(
                lower,
                db,
                req,
                &body_fields,
                fallback,
                placed.len(),
                "the request",
            )
        };
        out.push(enc);
    }
    out
}

/// The encoding of a response of struct type `resp`.
pub(crate) fn response<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    resp: Ty<'db>,
    problems: &mut Vec<String>,
) -> ResponseEncoding {
    let mut enc = ResponseEncoding {
        header: Vec::new(),
        cookie: Vec::new(),
        status: None,
        body: None,
    };
    let Some(Placement {
        placed,
        fallback,
        self_encoded,
    }) = place(
        db,
        resp,
        &["header", "cookie"],
        true,
        "the response",
        problems,
    )
    else {
        return enc;
    };
    // A response takes no other location: say so rather than silently
    // putting the field in the body.
    for p in &placed {
        for key in ["path", "query"] {
            if location_name(p.field.tag.as_deref(), key).is_some() {
                problems.push(format!(
                    "response field `{}` cannot be tagged {key:?}; response fields can only \
                     be headers, cookies, status codes, or body fields",
                    p.field.go_name
                ));
            }
        }
    }
    let mut body_fields = Vec::new();
    for p in &placed {
        let context = format!("the response field {}", p.field.go_name);
        match &p.tagged {
            Some((Loc::Status, _)) => {
                check_status_type(db, p.field.ty, &context, problems);
                if let Some(other) = &enc.status {
                    problems.push(format!(
                        "response fields `{other}` and `{}` are both marked as the status code; \
                         only one is allowed",
                        p.field.go_name
                    ));
                }
                enc.status = Some(p.field.go_name.clone());
            }
            Some((Loc::Cookie, name)) => {
                let schema = if is_http_cookie(db, p.field.ty) {
                    // The cookie with its options: its value is a string.
                    crate::model::Schema::new(SchemaKind::String(crate::model::StringFormat::Plain))
                } else {
                    check_param_type(db, p.field.ty, Loc::Cookie, &context, problems);
                    lower.lower(p.field.ty, &context)
                };
                enc.cookie.push(Param {
                    name: name.clone(),
                    field: p.field.go_name.clone(),
                    schema: schema.with_sensitivity(sensitive(p.field.tag.as_deref())),
                    optional: true,
                    doc: p.field.doc.clone(),
                });
            }
            Some((_, name)) => {
                check_param_type(db, p.field.ty, Loc::Header, &context, problems);
                check_header_name(name, &context, problems);
                enc.header.push(Param {
                    name: name.clone(),
                    field: p.field.go_name.clone(),
                    schema: lower
                        .lower(p.field.ty, &context)
                        .with_sensitivity(sensitive(p.field.tag.as_deref())),
                    optional: true,
                    doc: p.field.doc.clone(),
                });
            }
            None => body_fields.push(&p.field),
        }
    }
    enc.body = if self_encoded {
        Some(lower.lower(resp, "the response"))
    } else {
        body(
            lower,
            db,
            resp,
            &body_fields,
            fallback,
            placed.len(),
            "the response",
        )
    };
    enc
}

/// The schema of a message of type `ty`, all of which is in the message: a
/// field placed elsewhere has nowhere to travel.
pub(crate) fn message<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    what: &str,
    problems: &mut Vec<String>,
) -> Schema {
    let payload = match unalias(db, ty).kind(db) {
        TyKind::Pointer(inner) => inner,
        _ => ty,
    };
    if matches!(underlying(db, payload).kind(db), TyKind::Struct(_)) {
        let has_location = |tag: Option<&str>| {
            is_status(tag) || REQUEST_TAGS.iter().any(|k| location_name(tag, k).is_some())
        };
        for field in struct_fields(db, payload, has_location).fields {
            if has_location(field.tag.as_deref()) {
                problems.push(format!(
                    "{what} field `{}` is tagged to travel outside the message; a stream's \
                     messages are JSON, so only its handshake may have such fields",
                    field.go_name
                ));
            }
        }
    }
    lower.lower(ty, what)
}

/// The fields of payload `ty` with the location each tag gives, and its
/// embedded fallback, or `None` when it is not a struct. `tags` are the
/// location tags allowed.
fn place<'db>(
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    tags: &[&str],
    status: bool,
    what: &str,
    problems: &mut Vec<String>,
) -> Option<Placement<'db>> {
    match underlying(db, ty).kind(db) {
        TyKind::Struct(_) => {}
        // A type the analysis cannot see: nothing to describe, and nothing to
        // complain about either.
        TyKind::Invalid(_) => {
            return Some(Placement {
                placed: Vec::new(),
                fallback: None,
                self_encoded: false,
            });
        }
        _ => {
            problems.push(format!("{what} must be a struct"));
            return None;
        }
    }
    let has_location =
        |tag: Option<&str>| is_status(tag) || tags.iter().any(|k| location_name(tag, k).is_some());
    let found = struct_fields(db, ty, has_location);
    let self_encoded = encoded_by_methods(db, ty).is_some();
    // Named as the type's declaration names it, so that a problem the
    // declaration reports too is reported once.
    let context = match ty.kind(db) {
        TyKind::Named { def, .. } => format!("type {}", def.key(db).name),
        _ => what.to_string(),
    };
    // A type that encodes itself is not encoded field by field, so what the
    // fields' JSON would be does not matter.
    for p in found.problems.iter().filter(|_| !self_encoded) {
        let p = format!("{context}: {p}");
        if !problems.contains(&p) {
            problems.push(p);
        }
    }
    let mut out = Vec::new();
    for field in found.fields {
        if is_status(field.tag.as_deref()) {
            if !status {
                problems.push(format!(
                    "field `{}` is tagged `encore:\"httpstatus\"`, which is only valid on \
                     response fields",
                    field.go_name
                ));
            } else if tags
                .iter()
                .any(|k| location_name(field.tag.as_deref(), k).is_some())
            {
                problems.push(format!(
                    "field `{}` cannot be both the status code and tagged with a location",
                    field.go_name
                ));
            } else {
                out.push(Placed {
                    tagged: Some((Loc::Status, String::new())),
                    field,
                });
            }
            continue;
        }
        let given: Vec<(&str, String)> = tags
            .iter()
            .filter_map(|k| location_name(field.tag.as_deref(), k).map(|n| (*k, n)))
            .collect();
        let tagged = match given.as_slice() {
            [] => {
                // `json:"-"` kept the field only for a location tag it lacks,
                // and a type that encodes itself writes its untagged fields
                // as it likes.
                if field.json.skips() || self_encoded {
                    continue;
                }
                None
            }
            [(key, name)] => {
                if name == "-" {
                    continue;
                }
                if name.is_empty() {
                    problems.push(format!(
                        "the field {} is tagged {key:?} with no name",
                        field.go_name
                    ));
                    continue;
                }
                let loc = match *key {
                    "path" => Loc::Path,
                    "header" => Loc::Header,
                    "query" => Loc::Query,
                    _ => Loc::Cookie,
                };
                Some((loc, name.clone()))
            }
            [(first, _), (second, _), ..] => {
                problems.push(format!(
                    "field `{}` cannot be tagged both {first:?} and {second:?}",
                    field.go_name
                ));
                continue;
            }
        };
        out.push(Placed { field, tagged });
    }
    Some(Placement {
        placed: out,
        fallback: found.fallback,
        self_encoded,
    })
}

/// The body of a payload `ty` whose body fields are `fields`, out of `total`:
/// its own type when they are all of it and it is named, a struct of them
/// otherwise, and `None` when there are none.
#[allow(clippy::too_many_arguments)]
fn body<'db>(
    lower: &mut Lowerer<'db>,
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    fields: &[&JsonField<'db>],
    fallback: Option<Option<Ty<'db>>>,
    total: usize,
    what: &str,
) -> Option<Schema> {
    if fields.is_empty() && fallback.is_none() {
        return None;
    }
    if fields.len() == total && matches!(ty.kind(db), TyKind::Named { .. }) {
        return Some(lower.lower(ty, what));
    }
    let members = fields.iter().map(|f| lower.struct_field(f, what)).collect();
    let additional = fallback.map(|value| {
        Box::new(match value {
            Some(v) => lower.lower(v, &format!("{what}, its embedded map")),
            None => Schema::any(),
        })
    });
    Some(Schema::new(SchemaKind::Struct {
        fields: members,
        additional,
    }))
}

/// Checks that a parameter's type has a text form the runtime can parse: a
/// string, a boolean or a number, or for a header or query parameter a slice
/// of one, repeated.
fn check_param_type<'db>(
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    loc: Loc,
    context: &str,
    problems: &mut Vec<String>,
) {
    let scalar = |t: Ty<'db>| match underlying(db, unalias(db, t)).kind(db) {
        _ if encoded_by_methods(db, t) == Some(Encoded::Text) => true,
        // An RFC 3339 timestamp; a UUID has text methods.
        _ if is_time(db, t) => true,
        TyKind::Basic(b) => !matches!(
            b,
            Basic::Complex64
                | Basic::Complex128
                | Basic::Error
                | Basic::Any
                | Basic::Comparable
                | Basic::Uintptr
        ),
        TyKind::Invalid(_) => true,
        _ => false,
    };
    if scalar(ty) {
        return;
    }
    // A type with JSON methods says nothing of a text form.
    if matches!(loc, Loc::Header | Loc::Query)
        && encoded_by_methods(db, ty).is_none()
        && let TyKind::Slice(elem) = underlying(db, unalias(db, ty)).kind(db)
        && scalar(elem)
    {
        return;
    }
    let allowed = match loc {
        Loc::Header | Loc::Query => {
            "a string, a boolean, a number, a type with text methods (like time.Time), or a \
             slice of one"
        }
        _ => "a string, a boolean, a number or a type with text methods (like time.Time)",
    };
    let place = match loc {
        Loc::Path => "path parameter",
        Loc::Header => "header",
        Loc::Query => "query parameter",
        Loc::Cookie => "cookie",
        Loc::Body => "body field",
        Loc::Status => "status code",
    };
    problems.push(format!("{context} is a {place}, which must be {allowed}"));
}

fn is_time<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> bool {
    match unalias(db, t).kind(db) {
        TyKind::Named { def, .. } => {
            &**def.package(db).import_path(db) == "time" && &*def.key(db).name == "Time"
        }
        _ => false,
    }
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

/// Checks that the status code field is an integer, as v1 took it.
fn check_status_type<'db>(
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    context: &str,
    problems: &mut Vec<String>,
) {
    let ok = matches!(
        underlying(db, unalias(db, ty)).kind(db),
        TyKind::Basic(
            Basic::Int
                | Basic::Int16
                | Basic::Int32
                | Basic::Int64
                | Basic::Uint
                | Basic::Uint16
                | Basic::Uint32
                | Basic::Uint64
        ) | TyKind::Invalid(_)
    );
    if !ok {
        problems.push(format!(
            "{context} is the status code, which must be an integer of at least 16 bits"
        ));
    }
}

/// Whether `ty` is `net/http`'s `Cookie`, or a pointer to one: a cookie
/// with its options.
fn is_http_cookie<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> bool {
    let ty = match unalias(db, ty).kind(db) {
        TyKind::Pointer(inner) => unalias(db, inner),
        _ => ty,
    };
    match ty.kind(db) {
        TyKind::Named { def, .. } => {
            &**def.package(db).import_path(db) == "net/http" && &*def.key(db).name == "Cookie"
        }
        _ => false,
    }
}
