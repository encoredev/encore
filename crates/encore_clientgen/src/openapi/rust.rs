//! The Rust OpenAPI backend: serde types, and a call per operation, sent
//! through the SDK's `encore::clients`. `oneOf`
//! unions map to `serde_json::Value` (an untagged enum guesses on
//! overlapping shapes; the honest type is the raw JSON).
//!
//! Each operation is a function of the module, calling the module's default
//! client, and a method of its `Client`: required parameters are its
//! arguments, optional ones methods of the call it returns.

use std::collections::{HashMap, HashSet};

use crate::emit::rust::{
    CALLING_DOC, CLIENT_METHODS, CallField, CallType, GENERATED, RESERVED_TYPES, RESERVED_VALUES,
    SERDE_JSON, call_field_names, call_op, call_type_name, type_ident, value_ident, write_call,
    write_client, write_derive, write_file_header, write_service, write_string_enum,
};
use crate::emit::{CodeWriter, NamePool, write_rust_doc};
use crate::{Context, Error, GeneratedFile};

use super::model::{
    Body, EnumValues, Field, Model, NamedKind, Operation, Param, ParamLocation, PathSeg, Response,
    Schema, SchemaKind,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let g = RustGen::new(model);
        let mut w = CodeWriter::new("    ");
        write_file_header(
            &mut w,
            cx,
            &format!(
                "Calls the {} service's {}.\n\n{CALLING_DOC}",
                cx.service_name,
                cx.kind.api(),
            ),
        );
        g.write_types(&mut w);
        write_service(&mut w, cx);
        let ops: Vec<OpCall> = model.operations.iter().map(|op| g.op_call(op)).collect();
        let client_ops: Vec<_> = ops
            .iter()
            .map(|c| call_op(&c.call_type(), c.op.doc.clone()))
            .collect();
        write_client(&mut w, cx, &client_ops);
        for c in &ops {
            write_call(&mut w, &c.call_type());
        }

        Ok(vec![GeneratedFile {
            path: cx.rust_path(),
            contents: w.finish().trim_end().to_string() + "\n",
        }])
    }
}

struct RustGen<'m> {
    model: &'m Model,
    /// Schema name → generated type name.
    type_names: HashMap<String, String>,
    /// Operation name → generated call type name.
    call_names: HashMap<String, String>,
    /// Operation name → generated function and method name.
    fn_names: HashMap<String, String>,
    /// `(type name, field name)` pairs whose bare reference participates in
    /// a reference cycle and therefore needs `Box` indirection.
    cyclic_fields: HashSet<(String, String)>,
}

/// One operation's call, ready to write.
struct OpCall<'m> {
    op: &'m Operation,
    name: String,
    function: String,
    fields: Vec<CallField>,
    output: String,
    send: Vec<String>,
}

impl OpCall<'_> {
    fn call_type(&self) -> CallType<'_> {
        CallType {
            name: &self.name,
            function: &self.function,
            fields: &self.fields,
            output: &self.output,
            send: &self.send,
        }
    }
}

/// A value of a parameter, as the call's sending code has it.
#[derive(Clone, Copy)]
enum Value<'a> {
    /// The field itself, as `self.limit`.
    Place(&'a str),
    /// A reference to it, as a loop's `v`.
    Ref(&'a str),
}

impl<'m> RustGen<'m> {
    fn new(model: &'m Model) -> Self {
        // One pool for the type namespace: the module's own types, schema
        // types, and calls. Schema types go first, being the ones callers
        // name.
        let mut types = NamePool::new();
        for reserved in RESERVED_TYPES {
            types.reserve(*reserved);
        }
        let mut type_names = HashMap::new();
        for name in model.schemas.keys() {
            type_names.insert(name.clone(), types.unique(&type_ident(name)));
        }

        let mut fns = NamePool::new();
        for reserved in CLIENT_METHODS.iter().chain(RESERVED_VALUES) {
            fns.reserve(*reserved);
        }
        let mut call_names = HashMap::new();
        let mut fn_names = HashMap::new();
        for op in &model.operations {
            fn_names.insert(op.name.clone(), fns.unique(&value_ident(&op.name)));
            call_names.insert(op.name.clone(), call_type_name(&mut types, &op.name));
        }

        RustGen {
            model,
            type_names,
            call_names,
            fn_names,
            cyclic_fields: cyclic_fields(model),
        }
    }

    fn type_name(&self, schema_name: &str) -> String {
        self.type_names
            .get(schema_name)
            .cloned()
            .unwrap_or_else(|| type_ident(schema_name))
    }

    /// The Rust type for a use-site schema, without optionality (see
    /// [`Self::field_type`]).
    fn rust_type(&self, s: &Schema) -> String {
        match &s.kind {
            SchemaKind::Ref(name) => self.type_name(name),
            SchemaKind::Array(inner) => format!("Vec<{}>", self.rust_type(inner)),
            SchemaKind::Map(inner) => format!(
                "::std::collections::HashMap<String, {}>",
                self.rust_type(inner)
            ),
            SchemaKind::OneOf(_) | SchemaKind::Any => format!("{SERDE_JSON}::Value"),
            SchemaKind::Bool => "bool".into(),
            SchemaKind::Int32 => "i32".into(),
            SchemaKind::Int64 => "i64".into(),
            SchemaKind::Uint64 => "u64".into(),
            SchemaKind::Float => "f64".into(),
            // date-time and base64 bytes stay as their wire form: strings.
            SchemaKind::Str | SchemaKind::DateTime | SchemaKind::Bytes => "String".into(),
            SchemaKind::InlineObject(_) | SchemaKind::InlineEnum(_) | SchemaKind::AllOf(_) => {
                format!("{SERDE_JSON}::Value")
            }
        }
    }

    /// The field type inside a named object: `Option<T>` when optional or
    /// nullable, with `Box` indirection when the field participates in a
    /// reference cycle (`Option` provides no indirection, so the struct
    /// would otherwise be infinitely sized).
    fn object_field_type(&self, schema_name: &str, f: &Field) -> String {
        let mut base = self.rust_type(&f.schema);
        if self
            .cyclic_fields
            .contains(&(schema_name.to_string(), f.name.clone()))
        {
            base = format!("Box<{base}>");
        }
        if !f.required || f.schema.nullable {
            format!("Option<{base}>")
        } else {
            base
        }
    }

    fn write_types(&self, w: &mut CodeWriter) {
        for (name, named) in &self.model.schemas {
            let rust_name = self.type_name(name);
            if let Some(doc) = &named.doc {
                write_rust_doc(w, doc);
            }
            match &named.kind {
                NamedKind::Object(o) => {
                    write_derive(w, &["Debug", "Clone", "PartialEq"], true, true);
                    w.open(format!("pub struct {rust_name} {{"));
                    let field_names = object_field_names(o.fields.iter().map(|f| f.name.as_str()));
                    for (f, field_name) in o.fields.iter().zip(&field_names) {
                        if let Some(doc) = &f.doc {
                            write_rust_doc(w, doc);
                        }
                        let mut attrs: Vec<String> = Vec::new();
                        if field_name.trim_start_matches("r#") != f.name {
                            attrs.push(format!("rename = {:?}", f.name));
                        }
                        if !f.required {
                            // Optional: absent on the wire is fine both ways.
                            attrs.push("default".into());
                            attrs.push("skip_serializing_if = \"Option::is_none\"".into());
                        } else if f.schema.nullable {
                            // Required but nullable: always serialize (as null).
                            attrs.push("default".into());
                        }
                        if !attrs.is_empty() {
                            w.line(format!("#[serde({})]", attrs.join(", ")));
                        }
                        let ty = self.object_field_type(name, f);
                        w.line(format!("pub {field_name}: {ty},"));
                    }
                    w.close("}");
                }
                NamedKind::Enum(EnumValues::Strings(values)) => {
                    let variants: Vec<(&str, Option<&str>)> =
                        values.iter().map(|v| (v.as_str(), None)).collect();
                    write_string_enum(w, &rust_name, &variants);
                }
                NamedKind::Enum(EnumValues::Integers { base, .. }) => {
                    w.line(format!("pub type {rust_name} = {};", self.rust_type(base)));
                }
                NamedKind::Alias(inner) => {
                    w.line(format!("pub type {rust_name} = {};", self.rust_type(inner)));
                }
            }
            w.blank();
        }
    }

    /// The call of `op`: its arguments, from its path and required
    /// parameters and its body, its optional parameters, and how it is sent.
    fn op_call(&self, op: &'m Operation) -> OpCall<'m> {
        let path_params = op.path_params();
        let qh = op.query_and_header_params();
        // The call's arguments in order: path parameters as the path has
        // them, then query and header ones as the spec does, then the body.
        let params: Vec<&Param> = path_params.iter().chain(&qh).copied().collect();
        let field_names = call_field_names(
            params
                .iter()
                .map(|p| p.name.as_str())
                .chain(op.request_body.as_ref().map(|_| "body")),
        );
        let mut fields: Vec<CallField> = params
            .iter()
            .zip(&field_names)
            .map(|(p, name)| CallField {
                name: name.clone(),
                ty: if p.required && p.schema.nullable {
                    format!("Option<{}>", self.rust_type(&p.schema))
                } else {
                    self.rust_type(&p.schema)
                },
                doc: p.doc.clone(),
                optional: !p.required,
            })
            .collect();
        let body_field = op.request_body.as_ref().map(|body| {
            let name = field_names.last().expect("the body has a name").clone();
            fields.push(CallField {
                name: name.clone(),
                ty: match body {
                    Body::Json(s) => self.rust_type(s),
                    Body::Raw { .. } => "Vec<u8>".to_string(),
                },
                doc: None,
                optional: false,
            });
            name
        });
        let field_of = |p: &Param| -> &str {
            let i = params
                .iter()
                .position(|q| std::ptr::eq(*q, p))
                .expect("a parameter of the call");
            &field_names[i]
        };

        let mut send = Vec::new();
        // The path, with each parameter's segment encoded.
        let mut fmt = String::new();
        let mut fmt_args = Vec::new();
        for seg in &op.path {
            match seg {
                PathSeg::Literal(s) => {
                    fmt.push('/');
                    fmt.push_str(&s.replace('{', "{{").replace('}', "}}"));
                }
                PathSeg::Param(name) | PathSeg::Wildcard(name) => {
                    // A wildcard's slashes are the path's.
                    let slashes = match seg {
                        PathSeg::Wildcard(_) => ".replace(\"%2F\", \"/\")",
                        _ => "",
                    };
                    fmt.push_str("/{}");
                    match path_params.iter().find(|p| &p.name == name) {
                        Some(p) => {
                            let place = format!("self.{}", field_of(p));
                            fmt_args.push(format!(
                                "{GENERATED}::http::encode_path({}){slashes}",
                                self.str_of(Value::Place(&place), &p.schema)
                            ));
                        }
                        // A template without its parameter: as the spec has it.
                        None => fmt.push_str(&format!("{{{{{name}}}}}")),
                    }
                }
            }
        }
        if op.path.is_empty() {
            fmt.push('/');
        }
        let path = if fmt_args.is_empty() {
            format!("{:?}", fmt.replace("{{", "{").replace("}}", "}"))
        } else {
            send.push(format!(
                "let path = format!({fmt:?}, {});",
                fmt_args.join(", ")
            ));
            "&path".to_string()
        };

        let mut changes = Vec::new();
        for p in &qh {
            self.write_param(&mut changes, p, field_of(p));
        }
        match (&op.request_body, &body_field) {
            (Some(Body::Json(_)), Some(name)) => {
                changes.push(format!("let call = call.json(&self.{name});"));
            }
            (Some(Body::Raw { content_type }), Some(name)) => {
                changes.push(format!(
                    "let call = call.body({content_type:?}, self.{name});"
                ));
            }
            _ => {}
        }
        let mutable = changes.iter().any(|c| !c.starts_with("let call"));
        send.push(format!(
            "let {}call = {GENERATED}::http::Call::new(&SERVICE, &self.client.settings, &self.settings, ::encore::clients::reqwest::Method::{}, {path});",
            if mutable { "mut " } else { "" },
            op.method,
        ));
        if mutable {
            // Each change reassigns.
            send.extend(
                changes
                    .into_iter()
                    .map(|c| c.replacen("let call = ", "call = ", 1)),
            );
        } else {
            send.extend(changes);
        }
        let (output, answer) = match &op.response {
            Response::Json(s) => (self.rust_type(s), "json_answer"),
            Response::Raw | Response::Sse(_) => ("Vec<u8>".to_string(), "bytes_answer"),
            Response::Unit => ("()".to_string(), "empty_answer"),
        };
        send.push(format!("call.{answer}().await"));

        OpCall {
            op,
            name: self.call_names[&op.name].clone(),
            function: self.fn_names[&op.name].clone(),
            fields,
            output,
            send,
        }
    }

    /// Writes how a query or header parameter goes on the call: each change
    /// a statement `let call = ..;`, or a block reassigning `call`.
    fn write_param(&self, out: &mut Vec<String>, p: &Param, field: &str) {
        let method = match p.location {
            ParamLocation::Header => "header",
            _ => "query",
        };
        let place = format!("self.{field}");
        let optional = !p.required || p.schema.nullable;
        if let (SchemaKind::Array(inner), ParamLocation::Query) = (&p.schema.kind, p.location) {
            // Repeated, once per value.
            let iter = if optional {
                format!("{place}.iter().flatten()")
            } else {
                format!("&{place}")
            };
            out.push(format!("for v in {iter} {{"));
            out.push(format!(
                "    call = call.query({:?}, {});",
                p.name,
                self.str_of(Value::Ref("v"), inner)
            ));
            out.push("}".to_string());
            return;
        }
        if optional {
            out.push(format!("if let Some(v) = &{place} {{"));
            out.push(format!(
                "    call = call.{method}({:?}, {});",
                p.name,
                self.str_of(Value::Ref("v"), &p.schema)
            ));
            out.push("}".to_string());
        } else {
            out.push(format!(
                "let call = call.{method}({:?}, {});",
                p.name,
                self.str_of(Value::Place(&place), &p.schema)
            ));
        }
    }

    /// An expression of `value` as a `&str`, as its parameter is sent.
    fn str_of(&self, value: Value<'_>, s: &Schema) -> String {
        let (place, reference) = match value {
            Value::Place(p) => (p.to_string(), format!("&{p}")),
            Value::Ref(r) => (r.to_string(), r.to_string()),
        };
        match &s.kind {
            SchemaKind::Str | SchemaKind::DateTime | SchemaKind::Bytes => reference,
            SchemaKind::Int32
            | SchemaKind::Int64
            | SchemaKind::Uint64
            | SchemaKind::Float
            | SchemaKind::Bool => {
                format!("&{place}.to_string()")
            }
            SchemaKind::Ref(name) => match self.model.schemas.get(name).map(|n| &n.kind) {
                Some(NamedKind::Enum(EnumValues::Strings(_))) => format!("{place}.as_str()"),
                Some(NamedKind::Enum(EnumValues::Integers { .. })) => {
                    format!("&{place}.to_string()")
                }
                Some(NamedKind::Alias(inner)) => self.str_of(value, inner),
                _ => format!("&{GENERATED}::http::json_text({reference})"),
            },
            _ => format!("&{GENERATED}::http::json_text({reference})"),
        }
    }
}

/// The field names of an object's wire names: snake-cased, keyword-escaped,
/// and unique (`userId` and `user_id` are both `user_id`).
fn object_field_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut pool = NamePool::new();
    names.map(|n| pool.unique(&value_ident(n))).collect()
}

/// The `(type name, field name)` pairs that need `Box`: a bare reference
/// (one that passes through no Vec/HashMap on the way) to a type that can
/// reach the containing type back through bare references.
fn cyclic_fields(model: &Model) -> HashSet<(String, String)> {
    let mut edges: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for (name, named) in &model.schemas {
        if let NamedKind::Object(o) = &named.kind {
            for f in &o.fields {
                if let Some(target) = bare_ref_target(model, &f.schema) {
                    edges
                        .entry(name.as_str())
                        .or_default()
                        .push((f.name.as_str(), target));
                }
            }
        }
    }
    let mut cyclic = HashSet::new();
    for (name, fields) in &edges {
        for (field, target) in fields {
            if reaches(&edges, target, name) {
                cyclic.insert((name.to_string(), field.to_string()));
            }
        }
    }
    cyclic
}

/// The named object type `s` refers to without heap indirection (following
/// aliases), if any. Vec and HashMap already indirect; enums cannot cycle.
fn bare_ref_target<'m>(model: &'m Model, s: &Schema) -> Option<&'m str> {
    let mut s: &Schema = s;
    let mut seen: HashSet<&str> = HashSet::new();
    loop {
        match &s.kind {
            SchemaKind::Ref(name) => {
                let (key, named) = model.schemas.get_key_value(name)?;
                if !seen.insert(key.as_str()) {
                    return None; // A degenerate alias-only cycle.
                }
                match &named.kind {
                    NamedKind::Object(_) => return Some(key.as_str()),
                    NamedKind::Alias(inner) => s = inner,
                    NamedKind::Enum(_) => return None,
                }
            }
            _ => return None,
        }
    }
}

/// Whether `from` can reach `to` following the bare-reference edges.
fn reaches<'a>(edges: &HashMap<&'a str, Vec<(&'a str, &'a str)>>, from: &'a str, to: &str) -> bool {
    let mut stack = vec![from];
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(n) = stack.pop() {
        if n == to {
            return true;
        }
        if seen.insert(n)
            && let Some(next) = edges.get(n)
        {
            stack.extend(next.iter().map(|(_, target)| *target));
        }
    }
    false
}
