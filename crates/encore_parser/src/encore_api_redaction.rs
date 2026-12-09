//! Where the Sensitive Values of an endpoint written with Encore's API
//! framework sit (telemetry ADR 0009): the fields its request and response
//! types mark, Go's `encore:"sensitive"` and TypeScript's `@sensitive`, read
//! from the schemas its metadata records, so a local run and a deployed
//! image's metadata locate them alike.
//!
//! A field travelling in a JSON body is a Scrub Path into it. One travelling
//! as a path parameter, a header, a query parameter or a cookie is redacted
//! whole, as is any parameter whose type holds a Sensitive Value anywhere. An
//! endpoint answering several methods reads a field from the body for some
//! and from the query string for others: both are located.
//!
//! A named type that holds itself cannot be unrolled into finitely many
//! paths. Where a value re-enters a type that holds a Sensitive Value
//! anywhere, the path ends there, redacting the re-entering value whole:
//! over-redaction, never a leak. A body that cannot be read at all, one of a
//! type the metadata does not define or of a format with no schema, is
//! withheld.

use std::collections::HashSet;

use encore_lib::{apipb, schemapb};
use schemapb::schema::Schema as Kind;

use crate::ir::{JsonFieldPath, JsonStep, OpenApiRedaction};

/// How deep a schema is read. One nested deeper is not read at all.
const MAX_DEPTH: usize = 128;

/// How many Scrub Paths a body may have: a generic type naming its argument
/// twice doubles them with every use. A body with more is withheld.
const MAX_PATHS: usize = 1024;

/// Where `endpoint`'s Sensitive Values sit, its schemas' named types those of
/// `type_defs`. `None` for an endpoint with no schemas to mark them in: a raw
/// one, which reads its request itself.
pub(crate) fn redaction(
    endpoint: &apipb::Endpoint,
    type_defs: &[schemapb::TypeDef],
) -> Option<OpenApiRedaction> {
    let Some(apipb::endpoint::Encoding::TypedHttp(http)) = &endpoint.encoding else {
        return None;
    };
    let types = Types { defs: type_defs };
    let mut out = OpenApiRedaction::default();

    for segment in http.path.iter().flat_map(|p| &p.segments) {
        if segment
            .value_schema
            .as_ref()
            .is_some_and(|s| types.holds(s))
        {
            out.path_params.push(segment.value.clone());
        }
    }
    for request in &http.request {
        out.request_headers.extend(
            types
                .marked(&request.header)
                .map(|n| n.to_ascii_lowercase()),
        );
        out.query.extend(types.marked(&request.query));
        out.cookies.extend(types.marked(&request.cookie));
        if let Some(body) = &request.request {
            match types.body(body) {
                Ok(paths) => out.request_body.extend(paths),
                Err(Unreadable) => out.omit_request_body = true,
            }
            out.request_json = true;
        }
    }
    if let Some(response) = &http.response {
        out.response_headers.extend(
            types
                .marked(&response.header)
                .map(|n| n.to_ascii_lowercase()),
        );
        out.cookies.extend(types.marked(&response.cookie));
        if let Some(body) = &response.response {
            match types.body(body) {
                Ok(paths) => out.response_body = paths,
                Err(Unreadable) => out.omit_response_body = true,
            }
            out.response_json = true;
        }
    }

    for names in [
        &mut out.request_headers,
        &mut out.response_headers,
        &mut out.query,
        &mut out.path_params,
        &mut out.cookies,
    ] {
        names.sort();
        names.dedup();
    }
    JsonFieldPath::normalize(&mut out.request_body);
    JsonFieldPath::normalize(&mut out.response_body);
    Some(out)
}

/// The redaction of each of `api`'s endpoints, in their order, as
/// [`redaction`] reads it from the metadata they are rendered as: `None` for
/// one that locates nothing, and for a Sensitive Endpoint, which records no
/// values at all.
pub(crate) fn of_api(api: &encore_apimodel::ServiceApi) -> Vec<Option<OpenApiRedaction>> {
    let mut type_defs = Vec::new();
    let rendered = crate::encore_api_proto::encore_api(api, &mut type_defs, &mut |_| None);
    rendered
        .endpoints
        .iter()
        .zip(&api.endpoints)
        .map(|(endpoint, ep)| match ep.sensitive {
            true => None,
            false => redaction(endpoint, &type_defs).and_then(OpenApiRedaction::non_empty),
        })
        .collect()
}

/// A schema that cannot be read: its body is withheld.
struct Unreadable;

/// The named types an endpoint's schemas refer to.
struct Types<'a> {
    defs: &'a [schemapb::TypeDef],
}

/// Where a named type is used: what its parameters stand for there.
struct Site<'a> {
    args: &'a [schemapb::Schema],
    /// Where the type using it is used in turn, which its arguments' own
    /// parameters are read at.
    outer: Option<&'a Site<'a>>,
    /// The named types being read where it is used.
    open: &'a [u32],
}

impl<'a> Types<'a> {
    /// A type's id is its position, as the parser numbers them.
    fn def(&self, id: u32) -> Option<&'a schemapb::TypeDef> {
        self.defs
            .get(id as usize)
            .filter(|d| d.id == id)
            .or_else(|| self.defs.iter().find(|d| d.id == id))
    }

    /// The names of `params`' fields that hold a Sensitive Value.
    fn marked<'p>(
        &'p self,
        params: &'p Option<schemapb::Struct>,
    ) -> impl Iterator<Item = String> + 'p {
        params
            .iter()
            .flat_map(|p| &p.fields)
            .filter(|f| f.schema.as_ref().is_none_or(|s| self.holds(s)))
            .map(|f| f.name.clone())
    }

    /// The Scrub Paths into `body`.
    fn body(&self, body: &apipb::HttpBody) -> Result<Vec<JsonFieldPath>, Unreadable> {
        use apipb::http_body::Body;
        match &body.body {
            None => Ok(Vec::new()),
            Some(Body::Json(schema)) => {
                let mut walk = Walk {
                    types: self,
                    steps: Vec::new(),
                    paths: Vec::new(),
                };
                walk.visit(schema, None, &[], 0)?;
                Ok(walk.paths)
            }
            // A stream's messages are WebSocket frames, which are not
            // recorded.
            Some(Body::Stream(_)) => Ok(Vec::new()),
            // The framework writes neither; what they hold is unknown.
            Some(Body::ProtoPath(_) | Body::Bytes(_)) => Err(Unreadable),
        }
    }

    /// Whether `schema` holds a Sensitive Value anywhere, or cannot be read.
    fn holds(&self, schema: &schemapb::Schema) -> bool {
        self.holds_at(schema, Scope::Use(None), &mut HashSet::new(), 0)
    }

    /// `seen` is the named types whose definitions were read already.
    fn holds_at(
        &self,
        schema: &schemapb::Schema,
        scope: Scope<'_>,
        seen: &mut HashSet<u32>,
        depth: usize,
    ) -> bool {
        if schema.sensitive || depth > MAX_DEPTH {
            return true;
        }
        let mut holds = |s: Option<&schemapb::Schema>| match s {
            Some(s) => self.holds_at(s, scope, seen, depth + 1),
            None => true,
        };
        match &schema.schema {
            None => true,
            Some(Kind::Struct(object)) => {
                object.fields.iter().any(|f| holds(f.schema.as_ref()))
                    || object.additional.as_deref().is_some_and(|a| holds(Some(a)))
            }
            Some(Kind::Array(array)) => holds(array.items.as_deref()),
            Some(Kind::Map(map)) => holds(map.key.as_deref()) || holds(map.value.as_deref()),
            Some(Kind::AnyOf(union)) => union.schemas.iter().any(|m| holds(Some(m))),
            Some(Kind::Ref(r)) => {
                if r.type_args.iter().any(|a| holds(Some(a))) {
                    return true;
                }
                match self.def(r.type_id) {
                    // Its arguments were read here, whatever it does with
                    // them.
                    Some(def) if seen.insert(r.type_id) => match &def.schema {
                        Some(s) => self.holds_at(s, Scope::Definition, seen, depth + 1),
                        None => true,
                    },
                    Some(_) => false,
                    None => true,
                }
            }
            Some(Kind::TypeParamRef(index)) => match scope {
                Scope::Definition => false,
                Scope::Use(site) => {
                    match site.and_then(|s| Some((s.args.get(*index as usize)?, s))) {
                        Some((arg, site)) => {
                            self.holds_at(arg, Scope::Use(site.outer), seen, depth + 1)
                        }
                        None => true,
                    }
                }
            },
            Some(
                Kind::String(_)
                | Kind::Bool(_)
                | Kind::Int(_)
                | Kind::Float(_)
                | Kind::Bytes(_)
                | Kind::Any(_)
                | Kind::Null(_)
                | Kind::Decimal(_)
                | Kind::Literal(_),
            ) => false,
        }
    }
}

/// What a type parameter stands for where a schema is read.
#[derive(Clone, Copy)]
enum Scope<'a> {
    /// A use of a type: its site's arguments.
    Use(Option<&'a Site<'a>>),
    /// A type's own definition, whatever it is used with: nothing, its
    /// arguments being read where they are given.
    Definition,
}

/// The Scrub Paths into one JSON body.
struct Walk<'a> {
    types: &'a Types<'a>,
    /// The path to the value being read.
    steps: Vec<JsonStep>,
    paths: Vec<JsonFieldPath>,
}

impl Walk<'_> {
    fn mark(&mut self) {
        self.paths.push(JsonFieldPath {
            steps: self.steps.clone(),
        });
    }

    /// Reads the value under `step`.
    fn under(
        &mut self,
        step: JsonStep,
        schema: Option<&schemapb::Schema>,
        site: Option<&Site<'_>>,
        open: &[u32],
        depth: usize,
    ) -> Result<(), Unreadable> {
        self.steps.push(step);
        self.visit(schema.ok_or(Unreadable)?, site, open, depth + 1)?;
        self.steps.pop();
        Ok(())
    }

    /// Reads `schema`, used at `site`, with the named types `open` being
    /// read around it.
    fn visit(
        &mut self,
        schema: &schemapb::Schema,
        site: Option<&Site<'_>>,
        open: &[u32],
        depth: usize,
    ) -> Result<(), Unreadable> {
        if depth > MAX_DEPTH || self.paths.len() > MAX_PATHS {
            return Err(Unreadable);
        }
        if schema.sensitive {
            self.mark();
            return Ok(());
        }
        match schema.schema.as_ref().ok_or(Unreadable)? {
            Kind::Struct(object) => {
                for field in &object.fields {
                    let step = JsonStep::Key(field.name.clone());
                    self.under(step, field.schema.as_ref(), site, open, depth)?;
                }
                // Every other member's value: a path into it reaches the
                // listed members too, redacting more of them at most.
                if let Some(additional) = object.additional.as_deref() {
                    self.under(JsonStep::AnyKey, Some(additional), site, open, depth)?;
                }
            }
            Kind::Array(array) => self.under(
                JsonStep::AnyIndex,
                array.items.as_deref(),
                site,
                open,
                depth,
            )?,
            Kind::Map(map) => {
                let key = map.key.as_deref().ok_or(Unreadable)?;
                let scope = Scope::Use(site);
                if self.types.holds_at(key, scope, &mut HashSet::new(), depth) {
                    self.steps.push(JsonStep::MapKey);
                    self.mark();
                    self.steps.pop();
                }
                self.under(JsonStep::AnyKey, map.value.as_deref(), site, open, depth)?;
            }
            // Every alternative's, at the same place.
            Kind::AnyOf(union) => {
                for member in &union.schemas {
                    self.visit(member, site, open, depth + 1)?;
                }
            }
            Kind::Ref(r) => {
                if open.contains(&r.type_id) {
                    let scope = Scope::Use(site);
                    if self
                        .types
                        .holds_at(schema, scope, &mut HashSet::new(), depth)
                    {
                        self.mark();
                    }
                    return Ok(());
                }
                let def = self.types.def(r.type_id).ok_or(Unreadable)?;
                let mut inside = open.to_vec();
                inside.push(r.type_id);
                let here = Site {
                    args: &r.type_args,
                    outer: site,
                    open,
                };
                let body = def.schema.as_ref().ok_or(Unreadable)?;
                self.visit(body, Some(&here), &inside, depth + 1)?;
            }
            // The argument, as where it was given reads it.
            Kind::TypeParamRef(index) => {
                let site = site.ok_or(Unreadable)?;
                let arg = site.args.get(*index as usize).ok_or(Unreadable)?;
                self.visit(arg, site.outer, site.open, depth + 1)?;
            }
            Kind::String(_)
            | Kind::Bool(_)
            | Kind::Int(_)
            | Kind::Float(_)
            | Kind::Bytes(_)
            | Kind::Any(_)
            | Kind::Null(_)
            | Kind::Decimal(_)
            | Kind::Literal(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_redaction::{array, field, map, object, scalar};
    use schemapb::Schema;

    fn string() -> Schema {
        scalar(Kind::String(Default::default()))
    }

    fn sensitive(mut schema: Schema) -> Schema {
        schema.sensitive = true;
        schema
    }

    fn named(type_id: u32, type_args: Vec<Schema>) -> Schema {
        scalar(Kind::Ref(schemapb::Ref { type_id, type_args }))
    }

    fn def(id: u32, schema: Schema) -> schemapb::TypeDef {
        schemapb::TypeDef {
            id,
            schema: Some(schema),
            ..Default::default()
        }
    }

    fn params(fields: Vec<schemapb::Field>) -> Option<schemapb::Struct> {
        Some(schemapb::Struct {
            fields,
            ..Default::default()
        })
    }

    fn json(schema: Schema) -> Option<apipb::HttpBody> {
        Some(apipb::HttpBody {
            body: Some(apipb::http_body::Body::Json(schema)),
        })
    }

    fn typed(http: apipb::TypedHttpEncoding) -> apipb::Endpoint {
        apipb::Endpoint {
            name: "Ep".into(),
            def: None,
            encoding: Some(apipb::endpoint::Encoding::TypedHttp(http)),
        }
    }

    /// An endpoint taking `body` and answering with nothing.
    fn taking(body: Schema) -> apipb::Endpoint {
        typed(apipb::TypedHttpEncoding {
            request: vec![apipb::HttpRequestEncoding {
                methods: vec!["POST".into()],
                request: json(body),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    /// The Scrub Paths into the request body of an endpoint taking `body`,
    /// as `a.b`; `*` any key, `#` every member name, `[]` every element.
    fn request_paths(body: Schema, defs: &[schemapb::TypeDef]) -> Vec<String> {
        let r = redaction(&taking(body), defs).unwrap();
        assert!(!r.omit_request_body, "withheld");
        r.request_body
            .iter()
            .map(|p| {
                p.steps
                    .iter()
                    .map(|s| match s {
                        JsonStep::Key(k) => k.as_str(),
                        JsonStep::AnyKey => "*",
                        JsonStep::MapKey => "#",
                        JsonStep::AnyIndex => "[]",
                    })
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .collect()
    }

    #[test]
    fn a_marked_field_is_a_path_into_the_body() {
        let body = object(vec![
            field("email", string(), false),
            field("password", sensitive(string()), false),
            field(
                "cards",
                array(object(vec![
                    field("number", sensitive(string()), false),
                    field("brand", string(), false),
                ])),
                false,
            ),
            field("notes", map(sensitive(string())), false),
            field(
                "labels",
                scalar(Kind::Map(Box::new(schemapb::Map {
                    key: Some(Box::new(sensitive(string()))),
                    value: Some(Box::new(string())),
                }))),
                false,
            ),
            // What a marked value holds is not looked into.
            field(
                "profile",
                sensitive(object(vec![field("ssn", sensitive(string()), false)])),
                false,
            ),
        ]);
        assert_eq!(
            request_paths(body, &[]),
            [
                "cards.[].number",
                "labels.#",
                "notes.*",
                "password",
                "profile"
            ]
        );
    }

    #[test]
    fn nothing_marked_locates_nothing() {
        let r = redaction(&taking(object(vec![field("name", string(), false)])), &[]).unwrap();
        assert_eq!(
            r,
            OpenApiRedaction {
                request_json: true,
                ..Default::default()
            }
        );
        assert!(r.non_empty().is_none());
    }

    #[test]
    fn every_alternative_of_a_union_is_read() {
        let body = scalar(Kind::AnyOf(schemapb::AnyOf {
            schemas: vec![
                object(vec![field("card", sensitive(string()), false)]),
                object(vec![field("iban", sensitive(string()), false)]),
                string(),
            ],
        }));
        assert_eq!(request_paths(body, &[]), ["card", "iban"]);
    }

    #[test]
    fn the_members_a_struct_does_not_list_are_read_as_any_key() {
        let body = scalar(Kind::Struct(Box::new(schemapb::Struct {
            fields: vec![field("id", string(), false)],
            additional_properties: true,
            additional: Some(Box::new(object(vec![field(
                "token",
                sensitive(string()),
                false,
            )]))),
        })));
        assert_eq!(request_paths(body, &[]), ["*.token"]);
    }

    #[test]
    fn a_named_type_is_read_where_it_is_used() {
        // 0: User, 1: Page<T> { items: T[], next: string }.
        let defs = [
            def(
                0,
                object(vec![
                    field("id", string(), false),
                    field("name", sensitive(string()), false),
                ]),
            ),
            def(
                1,
                object(vec![
                    field("items", array(scalar(Kind::TypeParamRef(0))), false),
                    field("next", string(), false),
                ]),
            ),
        ];
        assert_eq!(request_paths(named(0, vec![]), &defs), ["name"]);
        assert_eq!(
            request_paths(named(1, vec![named(0, vec![])]), &defs),
            ["items.[].name"]
        );
        // A page of pages is not a type holding itself.
        assert_eq!(
            request_paths(named(1, vec![named(1, vec![named(0, vec![])])]), &defs),
            ["items.[].items.[].name"]
        );
        // A marked use of a type is the whole of it.
        let body = object(vec![field("owner", sensitive(named(0, vec![])), false)]);
        assert_eq!(request_paths(body, &defs), ["owner"]);
        // An argument marked where it is given.
        assert_eq!(
            request_paths(named(1, vec![sensitive(string())]), &defs),
            ["items.[]"]
        );
    }

    #[test]
    fn a_type_holding_itself_ends_the_path_where_it_is_reentered() {
        // 0: Node { value (marked), children: Node[] }; 1: Tree { name,
        // parent: Tree | null }; 2: Grow<T> { next: Grow<T[]>, secret (marked) }.
        let defs = [
            def(
                0,
                object(vec![
                    field("value", sensitive(string()), false),
                    field("children", array(named(0, vec![])), false),
                ]),
            ),
            def(
                1,
                object(vec![
                    field("name", string(), false),
                    field("parent", named(1, vec![]), true),
                ]),
            ),
            def(
                2,
                object(vec![
                    field(
                        "next",
                        named(2, vec![array(scalar(Kind::TypeParamRef(0)))]),
                        true,
                    ),
                    field("secret", sensitive(string()), false),
                ]),
            ),
        ];
        // The children are redacted whole: over-redaction, never a leak.
        assert_eq!(
            request_paths(named(0, vec![]), &defs),
            ["children.[]", "value"]
        );
        // Nothing marked in it: nothing to redact, however deep.
        assert!(request_paths(named(1, vec![]), &defs).is_empty());
        // One whose arguments never end.
        assert_eq!(
            request_paths(named(2, vec![string()]), &defs),
            ["next", "secret"]
        );
    }

    #[test]
    fn a_body_that_cannot_be_read_is_withheld() {
        let withheld = |endpoint: &apipb::Endpoint, defs: &[schemapb::TypeDef]| {
            let r = redaction(endpoint, defs).unwrap();
            assert!(r.request_body.is_empty());
            r.omit_request_body
        };
        // A type the metadata does not define.
        let body = object(vec![field("user", named(7, vec![]), false)]);
        assert!(withheld(&taking(body), &[]));
        // A parameter with nothing given for it.
        assert!(withheld(&taking(scalar(Kind::TypeParamRef(0))), &[]));
        // A schema of no kind.
        assert!(withheld(&taking(Schema::default()), &[]));
        // A format the framework does not write.
        let bytes = typed(apipb::TypedHttpEncoding {
            request: vec![apipb::HttpRequestEncoding {
                request: Some(apipb::HttpBody {
                    body: Some(apipb::http_body::Body::Bytes(Default::default())),
                }),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(withheld(&bytes, &[]));
        // More paths than one body may have.
        let wide = object(
            (0..=MAX_PATHS + 1)
                .map(|i| field(format!("f{i}"), sensitive(string()), false))
                .collect(),
        );
        assert!(withheld(&taking(wide), &[]));
        // Read, it is not.
        assert!(!withheld(&taking(string()), &[]));
    }

    #[test]
    fn parameters_holding_a_sensitive_value_are_redacted_whole() {
        // 0: Filter { token (marked) }.
        let defs = [def(
            0,
            object(vec![field("token", sensitive(string()), false)]),
        )];
        let segment = |ty, value: &str, schema: Option<Schema>| apipb::PathSegment {
            r#type: ty as i32,
            value: value.into(),
            value_schema: schema,
        };
        use apipb::path_segment::SegmentType;
        let endpoint = typed(apipb::TypedHttpEncoding {
            path: Some(apipb::Path {
                segments: vec![
                    segment(SegmentType::Literal, "accounts", None),
                    segment(SegmentType::Param, "account", Some(sensitive(string()))),
                    segment(SegmentType::Param, "id", Some(string())),
                    segment(SegmentType::Wildcard, "rest", Some(sensitive(string()))),
                ],
            }),
            request: vec![
                // A GET reads from the query string what a POST reads from
                // its body.
                apipb::HttpRequestEncoding {
                    methods: vec!["GET".into()],
                    header: params(vec![
                        field("X-Api-Key", sensitive(string()), false),
                        field("Accept-Language", string(), true),
                    ]),
                    query: params(vec![
                        field("otp", sensitive(string()), false),
                        field("page", string(), true),
                        field("filter", array(named(0, vec![])), true),
                        // A type the metadata does not define.
                        field("unknown", named(9, vec![]), true),
                    ]),
                    cookie: params(vec![field("session", sensitive(string()), false)]),
                    request: None,
                },
                apipb::HttpRequestEncoding {
                    methods: vec!["POST".into()],
                    header: params(vec![field("x-api-key", sensitive(string()), false)]),
                    request: json(object(vec![field("otp", sensitive(string()), false)])),
                    ..Default::default()
                },
            ],
            response: Some(apipb::HttpResponseEncoding {
                header: params(vec![field("X-Next-Token", sensitive(string()), false)]),
                cookie: params(vec![
                    field("refresh", sensitive(string()), false),
                    field("theme", string(), false),
                ]),
                http_status: None,
                response: json(named(0, vec![])),
            }),
        });
        let key = |name: &str| JsonFieldPath {
            steps: vec![JsonStep::Key(name.into())],
        };
        assert_eq!(
            redaction(&endpoint, &defs).unwrap(),
            OpenApiRedaction {
                request_body: vec![key("otp")],
                response_body: vec![key("token")],
                request_headers: vec!["x-api-key".into()],
                response_headers: vec!["x-next-token".into()],
                query: vec!["filter".into(), "otp".into(), "unknown".into()],
                path_params: vec!["account".into(), "rest".into()],
                cookies: vec!["refresh".into(), "session".into()],
                request_json: true,
                response_json: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn a_stream_and_a_raw_endpoint_have_no_body_to_locate_them_in() {
        let stream = typed(apipb::TypedHttpEncoding {
            request: vec![apipb::HttpRequestEncoding {
                methods: vec!["GET".into()],
                query: params(vec![field("token", sensitive(string()), false)]),
                request: Some(apipb::HttpBody {
                    body: Some(apipb::http_body::Body::Stream(object(vec![field(
                        "text",
                        sensitive(string()),
                        false,
                    )]))),
                }),
                ..Default::default()
            }],
            ..Default::default()
        });
        // Its handshake's parameters are still redacted.
        let r = redaction(&stream, &[]).unwrap();
        assert_eq!(r.query, ["token"]);
        assert!(r.request_body.is_empty() && !r.omit_request_body);

        let raw = apipb::Endpoint {
            name: "Raw".into(),
            def: None,
            encoding: Some(apipb::endpoint::Encoding::RawHttp(Default::default())),
        };
        assert!(redaction(&raw, &[]).is_none());
    }
}
