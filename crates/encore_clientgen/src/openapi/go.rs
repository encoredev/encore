//! The Go OpenAPI backend: a package of plain structs for `encoding/json/v2`,
//! with a function per operation taking ctx, the operation's input struct and
//! call options, sent through the Infra SDK's `sdk.encore.dev/v2/appruntime/clientrt`.
//! `oneOf` unions become `jsontext.Value` (Go has no sum types; callers
//! decode the variant they expect). Optional fields are nilable and tagged
//! `omitzero`, so only nil is left out: `omitempty` would also leave out a
//! pointer to `""` or to an object whose fields are all left out.

use std::collections::{BTreeSet, HashMap};

use crate::emit::golang::{
    Aligned, CLIENTRT, CLIENTS, FUNCTIONS_DOC, RESERVED, STREAMCLIENT, comment_lines, finish,
    type_ident, write_client_shell, write_file_header, write_imports, zero_value,
};
use crate::emit::{CodeWriter, NamePool, write_go_doc};
use crate::{Context, Error, GeneratedFile, SpecKind};

use super::model::{
    Body, EnumValues, Field, Model, NamedKind, Operation, ParamLocation, PathSeg, Response, Schema,
    SchemaKind, Stream,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        // One pool for the package namespace: the package's own names,
        // schema types, enum constants, operations and their inputs all
        // share it.
        let mut pool = NamePool::new();
        for name in RESERVED {
            pool.reserve(*name);
        }
        let mut type_names = HashMap::new();
        for name in model.schemas.keys() {
            type_names.insert(name.clone(), pool.unique(&type_ident(name)));
        }
        let ops: Vec<(String, String)> = model
            .operations
            .iter()
            .map(|op| {
                // An operation named like a type is prefixed with its
                // method: `GetUser`.
                let name = type_ident(&op.name);
                let func = if pool.is_taken(&name) {
                    pool.unique(&format!("{}{name}", type_ident(&op.method.to_lowercase())))
                } else {
                    pool.unique(&name)
                };
                let input = pool.unique(&format!("{func}Input"));
                (func, input)
            })
            .collect();

        let mut g = GoGen {
            model,
            imports: BTreeSet::new(),
            pool,
            type_names,
        };
        let mut body = CodeWriter::new("\t");
        write_client_shell(&mut body, cx);
        g.write_types(&mut body);
        for (op, (func, input)) in model.operations.iter().zip(&ops) {
            g.write_operation(&mut body, op, func, input);
        }

        let mut w = CodeWriter::new("\t");
        let kind = match cx.kind {
            SpecKind::Encore => "",
            kind => kind.display_name(),
        };
        write_file_header(&mut w, cx, kind, FUNCTIONS_DOC);
        w.blank();
        g.imports.insert("context");
        // A client of streams alone names nothing of it but its service.
        g.imports.insert(CLIENTRT);
        if model.has_streams() {
            g.imports.insert(STREAMCLIENT);
        }
        g.imports.insert(CLIENTS);
        write_imports(&mut w, &g.imports);
        w.raw(&body.finish());

        Ok(vec![GeneratedFile {
            path: cx.go_path(),
            contents: finish(w),
        }])
    }
}

struct GoGen<'m> {
    model: &'m Model,
    imports: BTreeSet<&'static str>,
    pool: NamePool,
    type_names: HashMap<String, String>,
}

/// One field of an operation's input: a parameter, or the body.
struct InputField {
    /// The field's Go name.
    name: String,
    /// The field's Go type.
    ty: String,
    doc: Option<String>,
    required: bool,
    /// What the field is.
    source: Source,
    schema: Schema,
}

enum Source {
    Param {
        wire: String,
        location: ParamLocation,
    },
    /// The wildcard, which may be empty.
    Wildcard {
        wire: String,
    },
    JsonBody,
    RawBody {
        content_type: String,
    },
}

impl GoGen<'_> {
    fn type_name(&self, schema_name: &str) -> String {
        self.type_names
            .get(schema_name)
            .cloned()
            .unwrap_or_else(|| type_ident(schema_name))
    }

    /// The Go type for a use-site schema, without optionality (see
    /// [`Self::field_type`]).
    fn go_type(&mut self, s: &Schema) -> String {
        match &s.kind {
            SchemaKind::Ref(name) => self.type_name(name),
            SchemaKind::Array(inner) => format!("[]{}", self.go_type(inner)),
            SchemaKind::Map(inner) => format!("map[string]{}", self.go_type(inner)),
            SchemaKind::OneOf(_) => {
                self.imports.insert("encoding/json/jsontext");
                "jsontext.Value".into()
            }
            SchemaKind::Bool => "bool".into(),
            SchemaKind::Int32 => "int".into(),
            SchemaKind::Int64 => "int64".into(),
            SchemaKind::Uint64 => "uint64".into(),
            SchemaKind::Float => "float64".into(),
            SchemaKind::Str => "string".into(),
            SchemaKind::DateTime => {
                self.imports.insert("time");
                "time.Time".into()
            }
            SchemaKind::Bytes => "[]byte".into(),
            // Transient kinds can't appear post-normalization; be defensive.
            SchemaKind::Any
            | SchemaKind::InlineObject(_)
            | SchemaKind::InlineEnum(_)
            | SchemaKind::AllOf(_) => "any".into(),
        }
    }

    /// Whether the Go type is already nilable, making a pointer wrapper for
    /// optional/nullable use redundant.
    fn is_nilable(&self, s: &Schema) -> bool {
        match &s.kind {
            SchemaKind::Array(_)
            | SchemaKind::Map(_)
            | SchemaKind::OneOf(_)
            | SchemaKind::Bytes
            | SchemaKind::Any => true,
            SchemaKind::Ref(name) => match self.model.schemas.get(name).map(|n| &n.kind) {
                Some(NamedKind::Alias(inner)) => self.is_nilable(inner),
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether the schema is a named object, which an answer returns by
    /// pointer.
    fn is_object(&self, s: &Schema) -> bool {
        match &s.kind {
            SchemaKind::Ref(name) => matches!(
                self.model.schemas.get(name).map(|n| &n.kind),
                Some(NamedKind::Object(_))
            ),
            _ => false,
        }
    }

    /// The Go type for a struct field or parameter: a pointer when the value
    /// is optional or nullable (unless already nilable).
    fn field_type(&mut self, s: &Schema, required: bool) -> String {
        let base = self.go_type(s);
        if (!required || s.nullable) && !self.is_nilable(s) {
            format!("*{base}")
        } else {
            base
        }
    }

    fn write_types(&mut self, w: &mut CodeWriter) {
        let model = self.model;
        for (name, named) in &model.schemas {
            let go_name = self.type_name(name);
            if let Some(doc) = &named.doc {
                write_go_doc(w, doc);
            }
            match &named.kind {
                NamedKind::Object(o) => {
                    w.open(format!("type {go_name} struct {{"));
                    // Field order follows the canonical (sorted-key) JSON
                    // document, so it is alphabetical by wire name.
                    let mut block = Aligned::new();
                    for f in &o.fields.clone() {
                        self.struct_field_row(&mut block, f);
                    }
                    block.emit(w);
                    w.close("}");
                }
                NamedKind::Enum(values) => {
                    let (base, members): (String, Vec<(String, String)>) = match values {
                        EnumValues::Strings(values) => (
                            "string".into(),
                            values
                                .iter()
                                .map(|v| (type_ident(v), serde_json::to_string(v).unwrap()))
                                .collect(),
                        ),
                        EnumValues::Integers { values, base } => (
                            self.go_type(base),
                            values
                                .iter()
                                .map(|v| {
                                    let suffix = if *v < 0 {
                                        format!("Neg{}", v.unsigned_abs())
                                    } else {
                                        v.to_string()
                                    };
                                    (suffix, v.to_string())
                                })
                                .collect(),
                        ),
                    };
                    w.line(format!("type {go_name} {base}"));
                    w.blank();
                    w.open("const (");
                    let mut block = Aligned::new();
                    for (suffix, literal) in members {
                        let const_name = self.pool.unique(&format!("{go_name}{suffix}"));
                        block.cells([const_name, go_name.clone(), format!("= {literal}")]);
                    }
                    block.emit(w);
                    w.close(")");
                }
                NamedKind::Alias(inner) => {
                    let target = self.go_type(&inner.clone());
                    w.line(format!("type {go_name} = {target}"));
                }
            }
            w.blank();
        }
    }

    fn struct_field_row(&mut self, block: &mut Aligned, f: &Field) {
        if let Some(doc) = &f.doc {
            comment_lines(block, doc);
        }
        let field_name = type_ident(&f.name);
        let ty = self.field_type(&f.schema, f.required);
        let tag = if f.required {
            format!("`json:{:?}`", f.name)
        } else {
            format!("`json:{:?}`", format!("{},omitzero", f.name))
        };
        block.cells([field_name, ty, tag]);
    }

    /// The fields of an operation's input: its path parameters in path
    /// order, its query and header parameters, then its body.
    fn input_fields(&mut self, op: &Operation) -> Vec<InputField> {
        let mut names = NamePool::new();
        names.reserve("Body");
        let mut fields = Vec::new();
        let params = op
            .path_params()
            .into_iter()
            .chain(op.query_and_header_params());
        for p in params.collect::<Vec<_>>() {
            // A path parameter is always required.
            let required = p.required || p.location == ParamLocation::Path;
            fields.push(InputField {
                name: names.unique(&type_ident(&p.name)),
                ty: self.field_type(&p.schema, required),
                doc: p.doc.clone(),
                required,
                source: match op.path.last() {
                    Some(PathSeg::Wildcard(name))
                        if *name == p.name && p.location == ParamLocation::Path =>
                    {
                        Source::Wildcard { wire: name.clone() }
                    }
                    _ => Source::Param {
                        wire: p.name.clone(),
                        location: p.location,
                    },
                },
                schema: p.schema.clone(),
            });
        }
        match &op.request_body {
            Some(Body::Json(s)) => {
                // A body the spec requires is sent whole, `{}` when its
                // fields are left zero; else only when set.
                fields.push(InputField {
                    name: "Body".into(),
                    ty: self.go_type(s),
                    doc: None,
                    required: true,
                    source: Source::JsonBody,
                    schema: s.clone(),
                });
            }
            Some(Body::Raw { content_type }) => {
                fields.push(InputField {
                    name: "Body".into(),
                    ty: "[]byte".into(),
                    doc: Some(format!("The body, sent as {content_type}.")),
                    required: true,
                    source: Source::RawBody {
                        content_type: content_type.clone(),
                    },
                    schema: Schema::any(),
                });
            }
            None => {}
        }
        fields
    }

    fn write_operation(&mut self, w: &mut CodeWriter, op: &Operation, func: &str, input: &str) {
        let fields = self.input_fields(op);

        let any_required = fields.iter().any(|f| f.required);
        w.line(format!("// {input} holds the parameters of [{func}]."));
        if !any_required {
            w.line("// A nil one sets none.");
        }
        if fields.is_empty() {
            w.line(format!("type {input} struct{{}}"));
        } else {
            w.open(format!("type {input} struct {{"));
        }
        let mut block = Aligned::new();
        for f in &fields {
            let mut doc = f.doc.clone().unwrap_or_default();
            if f.required
                && !matches!(
                    f.source,
                    Source::JsonBody | Source::RawBody { .. } | Source::Wildcard { .. }
                )
            {
                if !doc.is_empty() {
                    doc.push_str("\n\n");
                }
                doc.push_str("Required.");
            }
            if !doc.is_empty() {
                comment_lines(&mut block, &doc);
            }
            block.cells([f.name.clone(), f.ty.clone()]);
        }
        if !fields.is_empty() {
            block.emit(w);
            w.close("}");
        }
        w.blank();

        let (ret, call) = match (&op.stream, &op.response) {
            (Some(Stream::InOut { incoming, outgoing }), _) => {
                let types = format!("{}, {}", self.go_type(incoming), self.go_type(outgoing));
                stream_call("Stream", "Connect", types)
            }
            (Some(Stream::Out(outgoing)), _) => {
                let ty = self.go_type(outgoing);
                stream_call("Receiver", "Receive", ty)
            }
            (Some(Stream::In(incoming)), Response::Json(s)) => {
                let ty = self.go_type(s);
                let ty = if self.is_object(s) {
                    format!("*{ty}")
                } else {
                    ty
                };
                let types = format!("{}, {ty}", self.go_type(incoming));
                stream_call("Caller", "Call", types)
            }
            (Some(Stream::In(incoming)), _) => {
                let ty = self.go_type(incoming);
                stream_call("Sender", "Send", ty)
            }
            (None, Response::Json(s)) => {
                let ty = self.go_type(s);
                let ty = if self.is_object(s) {
                    format!("*{ty}")
                } else {
                    ty
                };
                (format!("({ty}, error)"), format!("clientrt.CallJSON[{ty}]"))
            }
            (None, Response::Raw | Response::Sse(_)) => {
                ("([]byte, error)".to_string(), "clientrt.CallBytes".into())
            }
            (None, Response::Unit) => ("error".to_string(), "clientrt.CallEmpty".into()),
        };
        let fail = |err: &str| -> String {
            match &op.response {
                _ if op.stream.is_some() => format!("return nil, {err}"),
                Response::Unit => format!("return {err}"),
                Response::Raw | Response::Sse(_) => format!("return nil, {err}"),
                Response::Json(_) => {
                    let ty = ret
                        .trim_start_matches('(')
                        .trim_end_matches(", error)")
                        .to_string();
                    format!("return {}, {err}", zero_value(&ty))
                }
            }
        };
        let params = format!("ctx context.Context, in *{input}, opts ...clients.CallOption");

        // The package's function, then the client's method.
        let summary = match op.stream {
            Some(_) => format!("connects to the stream {}", path_template(op)),
            None => format!("calls {} {}", op.method, path_template(op)),
        };
        w.line(format!("// {func} {summary}."));
        if let Some(doc) = &op.doc {
            w.line("//");
            write_go_doc(w, doc);
        }
        w.open(format!("func {func}({params}) {ret} {{"));
        w.line(format!("return defaultClient.{func}(ctx, in, opts...)"));
        w.close("}");
        w.blank();

        w.line(format!("// {func} {summary}, with the client's settings."));
        w.open(format!("func (c *Client) {func}({params}) {ret} {{"));
        if let Some(first) = fields.iter().find(|f| f.required) {
            w.open("if in == nil {");
            w.line(fail(&format!(
                "clientrt.Required({func:?}, {:?}, opts...)",
                first.name
            )));
            w.close("}");
            for f in fields.iter().filter(|f| self.checked(f)) {
                let unset = if f.ty == "string" {
                    format!("in.{} == \"\"", f.name)
                } else {
                    format!("in.{} == nil", f.name)
                };
                w.open(format!("if {unset} {{"));
                w.line(fail(&format!(
                    "clientrt.Required({func:?}, {:?}, opts...)",
                    f.name
                )));
                w.close("}");
            }
        } else if !fields.is_empty() {
            w.open("if in == nil {");
            w.line(format!("in = &{input}{{}}"));
            w.close("}");
        }

        // The request.
        let path = self.path_expr(op, &fields);
        let has = |location: ParamLocation| {
            fields
                .iter()
                .any(|f| matches!(&f.source, Source::Param { location: l, .. } if *l == location))
        };
        if has(ParamLocation::Query) {
            self.imports.insert("net/url");
            w.line("query := url.Values{}");
            for f in &fields {
                if let Source::Param {
                    wire,
                    location: ParamLocation::Query,
                } = &f.source
                {
                    self.write_param(w, f, wire, "query");
                }
            }
        }
        if has(ParamLocation::Header) {
            self.imports.insert("net/http");
            w.line("header := http.Header{}");
            for f in &fields {
                if let Source::Param {
                    wire,
                    location: ParamLocation::Header,
                } = &f.source
                {
                    self.write_param(w, f, wire, "header");
                }
            }
        }
        w.open("req := &clientrt.Request{");
        let mut block = Aligned::new();
        block.cells(["Method:".into(), format!("{:?},", op.method)]);
        block.cells(["Path:".into(), format!("{path},")]);
        if has(ParamLocation::Query) {
            block.cells(["Query:".into(), "query,".into()]);
        }
        if has(ParamLocation::Header) {
            block.cells(["Header:".into(), "header,".into()]);
        }
        for f in &fields {
            match &f.source {
                // A nil `any` is no body to the SDK: sent as null.
                Source::JsonBody if f.ty == "any" => {
                    block.cells(["JSON:".into(), "clientrt.NullJSON(in.Body),".into()])
                }
                Source::JsonBody => block.cells(["JSON:".into(), "in.Body,".into()]),
                Source::RawBody { content_type } => {
                    block.cells(["Body:".into(), "in.Body,".into()]);
                    block.cells(["ContentType:".into(), format!("{content_type:?},")]);
                }
                Source::Param { .. } | Source::Wildcard { .. } => {}
            }
        }
        block.emit(w);
        w.close("}");
        w.line(format!(
            "return {call}(ctx, service, c.settings(), opts, req)"
        ));
        w.close("}");
        w.blank();
    }

    /// Whether a call checks the field is set before it is sent: a required
    /// field whose zero value cannot be one, as a path segment's empty
    /// string, or a nil list. A query parameter's or a header's empty string
    /// is a value, sent as it is.
    fn checked(&self, f: &InputField) -> bool {
        if !f.required {
            return false;
        }
        match &f.source {
            Source::Param { location, .. } => {
                (f.ty == "string" && *location == ParamLocation::Path)
                    || (f.ty.starts_with("[]") || f.ty.starts_with("map["))
            }
            // An empty body is a body.
            Source::JsonBody | Source::RawBody { .. } | Source::Wildcard { .. } => false,
        }
    }

    /// Writes setting parameter `f` of the input, named `wire`, on `target`
    /// (`query` or `header`).
    fn write_param(&mut self, w: &mut CodeWriter, f: &InputField, wire: &str, target: &str) {
        let field = format!("in.{}", f.name);
        if let SchemaKind::Array(inner) = &f.schema.kind {
            let inner = (**inner).clone();
            w.open(format!("for _, v := range {field} {{"));
            let expr = self.string_expr("v", &inner);
            w.line(format!("{target}.Add({wire:?}, {expr})"));
            w.close("}");
            return;
        }
        if f.ty.starts_with('*') {
            w.open(format!("if {field} != nil {{"));
            let expr = self.string_expr(&format!("*{field}"), &f.schema);
            w.line(format!("{target}.Set({wire:?}, {expr})"));
            w.close("}");
        } else if !f.required && self.is_nilable(&f.schema) {
            // An optional []byte, map or any is nil when unset, which sends
            // nothing: a non-nil empty one is a value.
            w.open(format!("if {field} != nil {{"));
            let expr = self.string_expr(&field, &f.schema);
            w.line(format!("{target}.Set({wire:?}, {expr})"));
            w.close("}");
        } else {
            let expr = self.string_expr(&field, &f.schema);
            w.line(format!("{target}.Set({wire:?}, {expr})"));
        }
    }

    /// The expression of the call's path: `"/users/" + url.PathEscape(...)`.
    fn path_expr(&mut self, op: &Operation, fields: &[InputField]) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut literal = String::new();
        for seg in &op.path {
            match seg {
                PathSeg::Literal(s) => {
                    literal.push('/');
                    literal.push_str(s);
                }
                PathSeg::Param(name) | PathSeg::Wildcard(name) => {
                    literal.push('/');
                    parts.push(format!("{literal:?}"));
                    literal.clear();
                    self.imports.insert("net/url");
                    let field = fields.iter().find(|f| {
                        matches!(&f.source,
                            Source::Param { wire, location: ParamLocation::Path } | Source::Wildcard { wire }
                                if wire == name)
                    });
                    let (expr, schema) = match field {
                        Some(f) => (format!("in.{}", f.name), f.schema.clone()),
                        None => ("\"\"".to_string(), Schema::any()),
                    };
                    let as_string = self.string_expr(&expr, &schema);
                    let escaped = format!("url.PathEscape({as_string})");
                    parts.push(match seg {
                        // The rest of the path, its slashes kept.
                        PathSeg::Wildcard(_) => {
                            self.imports.insert("strings");
                            format!("strings.ReplaceAll({escaped}, \"%2F\", \"/\")")
                        }
                        _ => escaped,
                    });
                }
            }
        }
        if !literal.is_empty() || parts.is_empty() {
            if literal.is_empty() {
                literal.push('/');
            }
            parts.push(format!("{literal:?}"));
        }
        parts.join(" + ")
    }

    /// A Go expression converting `expr` (of the schema's Go type) to its
    /// query/path string form.
    fn string_expr(&mut self, expr: &str, s: &Schema) -> String {
        match &s.kind {
            SchemaKind::Str => expr.to_string(),
            SchemaKind::Int32 => {
                self.imports.insert("strconv");
                format!("strconv.Itoa({expr})")
            }
            SchemaKind::Int64 => {
                self.imports.insert("strconv");
                format!("strconv.FormatInt({expr}, 10)")
            }
            SchemaKind::Uint64 => {
                self.imports.insert("strconv");
                format!("strconv.FormatUint({expr}, 10)")
            }
            SchemaKind::Float => {
                self.imports.insert("strconv");
                format!("strconv.FormatFloat({expr}, 'f', -1, 64)")
            }
            SchemaKind::Bool => {
                self.imports.insert("strconv");
                format!("strconv.FormatBool({expr})")
            }
            // Base64, as OpenAPI's byte format is, not JSON's quoted string.
            SchemaKind::Bytes => {
                self.imports.insert("encoding/base64");
                format!("base64.StdEncoding.EncodeToString({expr})")
            }
            SchemaKind::DateTime => {
                self.imports.insert("time");
                // `RFC3339Nano`, which keeps the fraction of a second and
                // writes none for a whole one. A deref must be parenthesized
                // to be a method receiver.
                if expr.starts_with('*') {
                    format!("({expr}).Format(time.RFC3339Nano)")
                } else {
                    format!("{expr}.Format(time.RFC3339Nano)")
                }
            }
            SchemaKind::Ref(name) => match self.model.schemas.get(name).map(|n| &n.kind) {
                Some(NamedKind::Enum(EnumValues::Strings(_))) => format!("string({expr})"),
                Some(NamedKind::Alias(inner)) => {
                    let inner = inner.clone();
                    self.string_expr(expr, &inner)
                }
                _ => format!("clientrt.JSONText({expr})"),
            },
            _ => format!("clientrt.JSONText({expr})"),
        }
    }
}

/// What a stream's function returns, and what it calls: the type `ty` of the
/// SDK's streams, and the function `func` connecting it, both of `args`.
fn stream_call(ty: &str, func: &str, args: String) -> (String, String) {
    (
        format!("(*streamclient.{ty}[{args}], error)"),
        format!("streamclient.{func}[{args}]"),
    )
}

/// The operation's path in template form, e.g. `/users/{id}`.
fn path_template(op: &Operation) -> String {
    if op.path.is_empty() {
        return "/".to_string();
    }
    let mut out = String::new();
    for seg in &op.path {
        out.push('/');
        match seg {
            PathSeg::Literal(s) => out.push_str(s),
            PathSeg::Param(name) => {
                out.push('{');
                out.push_str(name);
                out.push('}');
            }
            PathSeg::Wildcard(name) => {
                out.push_str("{*");
                out.push_str(name);
                out.push('}');
            }
        }
    }
    out
}
