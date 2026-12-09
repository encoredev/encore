//! A service's framework endpoints (ADRs 0010, 0023) as the meta proto's
//! `api.v1.EncoreApi`: typed HTTP encodings whose schemas are `schema.v2`
//! types, the named ones `TypeDef`s in the repo's `TypeSet`.
//!
//! This is the form the cloud dashboards read (they render the endpoints of
//! apps translated from v1 metadata from it), so the shapes follow that
//! translation: a body holding a whole named payload is a `Ref` to its
//! `TypeDef`, a pointer is a nullable schema, every field of a parameter
//! struct names its Go field when the wire name differs.

use std::collections::BTreeMap;

use encore_goapi as goapi;
use encore_lib::sourcepb::SpanRef;
use encore_lib::{apipb, schemapb};

/// Converts `api`, the framework endpoints of `service`, appending the named
/// types it refers to to `type_defs`. A `TypeDef`'s id is its position there,
/// which keeps ids unique across the repo. `defined_at` gives each endpoint's
/// location by name.
pub(crate) fn encore_api(
    api: &goapi::ServiceApi,
    type_defs: &mut Vec<schemapb::TypeDef>,
    defined_at: &mut dyn FnMut(&str) -> Option<SpanRef>,
) -> apipb::EncoreApi {
    let base = type_defs.len() as u32;
    let ids: BTreeMap<&goapi::TypeRef, u32> = api
        .types
        .iter()
        .enumerate()
        .map(|(i, t)| (&t.ty, base + i as u32))
        .collect();
    let cx = Cx { ids: &ids };
    for (i, t) in api.types.iter().enumerate() {
        type_defs.push(schemapb::TypeDef {
            id: base + i as u32,
            name: t.ty.name.clone(),
            schema: Some(cx.schema(&t.schema)),
            type_params: t
                .type_params
                .iter()
                .map(|name| schemapb::TypeParam { name: name.clone() })
                .collect(),
            doc: t.doc.clone().unwrap_or_default(),
        });
    }

    let endpoints = api
        .endpoints
        .iter()
        .map(|ep| apipb::Endpoint {
            name: ep.name.clone(),
            def: Some(apipb::EndpointDef {
                defined_at: defined_at(&ep.name),
                doc: ep.doc.clone(),
                sensitive: ep.sensitive,
                tags: Vec::new(),
                kv_tags: ep.tags.clone(),
                // Nothing authenticates a framework endpoint's callers yet:
                // whoever its gateway lets through may call it.
                allow_unauthenticated: true,
                handler: ep.handler.qualified(),
                body_limit: ep.body_limit,
                ..Default::default()
            }),
            encoding: Some(cx.encoding(ep)),
        })
        .collect();
    apipb::EncoreApi { endpoints }
}

struct Cx<'a> {
    ids: &'a BTreeMap<&'a goapi::TypeRef, u32>,
}

impl Cx<'_> {
    fn encoding(&self, ep: &goapi::Endpoint) -> apipb::endpoint::Encoding {
        use apipb::endpoint::Encoding;
        // The path parameters' types, from the request (every encoding has
        // the same ones).
        let param_types: BTreeMap<&str, &goapi::Schema> = ep
            .request
            .first()
            .map(|e| {
                e.path
                    .iter()
                    .map(|p| (p.name.as_str(), &p.schema))
                    .collect()
            })
            .unwrap_or_default();
        let path = apipb::Path {
            segments: ep
                .path
                .segments
                .iter()
                .map(|s| match s {
                    goapi::Segment::Literal(l) => apipb::PathSegment {
                        r#type: apipb::path_segment::SegmentType::Literal as i32,
                        value: l.clone(),
                        value_schema: None,
                    },
                    goapi::Segment::Param(p) => apipb::PathSegment {
                        r#type: apipb::path_segment::SegmentType::Param as i32,
                        value: p.clone(),
                        value_schema: param_types.get(p.as_str()).map(|s| self.schema(s)),
                    },
                    goapi::Segment::Wildcard(p) => apipb::PathSegment {
                        r#type: apipb::path_segment::SegmentType::Wildcard as i32,
                        value: p.clone(),
                        value_schema: param_types.get(p.as_str()).map(|s| self.schema(s)),
                    },
                })
                .collect(),
        };
        if ep.raw {
            return Encoding::RawHttp(apipb::RawHttpEncoding {
                http_methods: ep.methods.clone(),
                path: Some(path),
            });
        }
        let mut request: Vec<apipb::HttpRequestEncoding> = ep
            .request
            .iter()
            .map(|r| apipb::HttpRequestEncoding {
                methods: r.methods.clone(),
                header: self.params(&r.header),
                query: self.params(&r.query),
                cookie: self.params(&r.cookie),
                request: r.body.as_ref().map(|b| self.body(b)),
            })
            .collect();
        let incoming = ep.stream.as_ref().and_then(|s| s.incoming.as_ref());
        // An endpoint without a request still answers its methods.
        if request.is_empty() {
            request.push(apipb::HttpRequestEncoding {
                methods: ep.methods.clone(),
                ..Default::default()
            });
        }
        // A stream's request is its handshake's parameters, and its messages.
        if let Some(incoming) = incoming {
            for r in &mut request {
                r.request = Some(self.stream(incoming));
            }
        }
        let outgoing = ep.stream.as_ref().and_then(|s| s.outgoing.as_ref());
        let response = ep.response.as_ref().map(|r| apipb::HttpResponseEncoding {
            header: self.params(&r.header),
            cookie: self.params(&r.cookie),
            http_status: r
                .status
                .as_ref()
                .map(|name| apipb::HttpStatus { name: name.clone() }),
            response: match outgoing {
                Some(outgoing) => Some(self.stream(outgoing)),
                None => r.body.as_ref().map(|b| self.body(b)),
            },
        });
        Encoding::TypedHttp(apipb::TypedHttpEncoding {
            path: Some(path),
            request,
            response,
        })
    }

    fn body(&self, schema: &goapi::Schema) -> apipb::HttpBody {
        apipb::HttpBody {
            body: Some(apipb::http_body::Body::Json(self.schema(schema))),
        }
    }

    /// The messages of a stream, each of them `schema`.
    fn stream(&self, schema: &goapi::Schema) -> apipb::HttpBody {
        apipb::HttpBody {
            body: Some(apipb::http_body::Body::Stream(self.schema(schema))),
        }
    }

    /// Parameters as the struct the meta proto keeps each location's in;
    /// `None` when there are none.
    fn params(&self, params: &[goapi::Param]) -> Option<schemapb::Struct> {
        (!params.is_empty()).then(|| schemapb::Struct {
            fields: params
                .iter()
                .map(|p| schemapb::Field {
                    name: p.name.clone(),
                    schema: Some(self.field_schema(&p.schema, p.doc.as_deref())),
                    optional: p.optional,
                    src_name: (p.field != p.name).then(|| p.field.clone()),
                })
                .collect(),
            additional_properties: false,
            additional: None,
        })
    }

    /// A field's schema, its doc comment the description, as the platform's
    /// API descriptions read a field's doc.
    fn field_schema(&self, s: &goapi::Schema, doc: Option<&str>) -> schemapb::Schema {
        schemapb::Schema {
            description: doc.unwrap_or_default().to_string(),
            ..self.schema(s)
        }
    }

    fn schema(&self, s: &goapi::Schema) -> schemapb::Schema {
        use goapi::SchemaKind as K;
        use schemapb::schema::Schema as S;
        let kind = match &s.kind {
            K::String(format) => S::String(schemapb::String {
                format: match format {
                    goapi::StringFormat::Plain => schemapb::string::Format::Plain,
                    goapi::StringFormat::DateTime => schemapb::string::Format::DateTime,
                    goapi::StringFormat::Uuid => schemapb::string::Format::Uuid,
                } as i32,
            }),
            K::Bool => S::Bool(schemapb::Bool {}),
            K::Int {
                bits,
                unsigned,
                stringified,
            } => S::Int(schemapb::Int {
                width: match bits {
                    8 => schemapb::int::IntWidth::Width8,
                    16 => schemapb::int::IntWidth::Width16,
                    32 => schemapb::int::IntWidth::Width32,
                    _ => schemapb::int::IntWidth::Width64,
                } as i32,
                unsigned: *unsigned,
                stringified: *stringified,
            }),
            K::Float { bits, stringified } => S::Float(schemapb::Float {
                width: match bits {
                    32 => schemapb::float::FloatWidth::Width32,
                    _ => schemapb::float::FloatWidth::Width64,
                } as i32,
                stringified: *stringified,
            }),
            K::Bytes { len } => S::Bytes(schemapb::Bytes { length: *len }),
            K::Any => S::Any(schemapb::Any {}),
            K::Struct { fields, additional } => S::Struct(Box::new(schemapb::Struct {
                fields: fields
                    .iter()
                    .map(|f| schemapb::Field {
                        name: f.name.clone(),
                        schema: Some(self.field_schema(&f.schema, f.doc.as_deref())),
                        optional: f.optional,
                        src_name: (f.field != f.name).then(|| f.field.clone()),
                    })
                    .collect(),
                additional_properties: additional.is_some(),
                additional: additional.as_ref().map(|a| Box::new(self.schema(a))),
            })),
            K::Array { items, len } => S::Array(Box::new(schemapb::Array {
                items: Some(Box::new(self.schema(items))),
                length: *len,
            })),
            K::Map { key, value } => S::Map(Box::new(schemapb::Map {
                key: Some(Box::new(self.schema(key))),
                value: Some(Box::new(self.schema(value))),
            })),
            K::Ref { ty, args } => match self.ids.get(ty) {
                Some(&type_id) => S::Ref(schemapb::Ref {
                    type_id,
                    type_args: args.iter().map(|a| self.schema(a)).collect(),
                }),
                // Every referred type is declared; should one not be, any
                // value is what is known of it.
                None => S::Any(schemapb::Any {}),
            },
            K::TypeParam(index) => S::TypeParamRef(*index),
            K::Literal(literal) => S::Literal(schemapb::Literal {
                value: Some(match literal {
                    goapi::Literal::Str(s) => schemapb::literal::Value::Str(s.clone()),
                    goapi::Literal::Bool(b) => schemapb::literal::Value::Boolean(*b),
                    goapi::Literal::Number(n) => match n.parse::<i64>() {
                        Ok(i) => schemapb::literal::Value::Int(i),
                        Err(_) => schemapb::literal::Value::Float(n.parse().unwrap_or_default()),
                    },
                }),
            }),
            K::Union(members) => S::AnyOf(schemapb::AnyOf {
                schemas: members.iter().map(|m| self.schema(m)).collect(),
            }),
        };
        schemapb::Schema {
            schema: Some(kind),
            nullable: s.nullable,
            sensitive: s.sensitive,
            validation: validation(&s.rules),
            ..Default::default()
        }
    }
}

/// A schema's rules as the meta proto's validation expression: every one of
/// them.
fn validation(rules: &[goapi::Rule]) -> Option<schemapb::ValidationExpr> {
    use schemapb::validation_expr::{And, Expr};
    match rules {
        [] => None,
        [one] => Some(validation_rule(one)),
        many => Some(schemapb::ValidationExpr {
            expr: Some(Expr::And(And {
                exprs: many.iter().map(validation_rule).collect(),
            })),
        }),
    }
}

fn validation_rule(r: &goapi::Rule) -> schemapb::ValidationExpr {
    use schemapb::validation_expr::{And, Expr, Or};
    use schemapb::validation_rule::{Is, Rule as R};
    let rule = match r {
        goapi::Rule::Min(n) => R::MinVal(n.parse().unwrap_or_default()),
        goapi::Rule::Max(n) => R::MaxVal(n.parse().unwrap_or_default()),
        goapi::Rule::MinLen(n) => R::MinLen(*n),
        goapi::Rule::MaxLen(n) => R::MaxLen(*n),
        goapi::Rule::StartsWith(s) => R::StartsWith(s.clone()),
        goapi::Rule::EndsWith(s) => R::EndsWith(s.clone()),
        goapi::Rule::MatchesRegexp(s) => R::MatchesRegexp(s.clone()),
        goapi::Rule::IsEmail => R::Is(Is::Email as i32),
        goapi::Rule::IsUrl => R::Is(Is::Url as i32),
        // Any of the alternatives, each every rule of it.
        goapi::Rule::AnyOf(alternatives) => {
            return schemapb::ValidationExpr {
                expr: Some(Expr::Or(Or {
                    exprs: alternatives
                        .iter()
                        .map(|rules| {
                            validation(rules).unwrap_or(schemapb::ValidationExpr {
                                expr: Some(Expr::And(And { exprs: Vec::new() })),
                            })
                        })
                        .collect(),
                })),
            };
        }
    };
    schemapb::ValidationExpr {
        expr: Some(Expr::Rule(schemapb::ValidationRule { rule: Some(rule) })),
    }
}
