//! The TypeScript OpenAPI backend: a module of interfaces mirroring the wire
//! JSON exactly (field names verbatim, quoted where needed), a `Client` with
//! settings of its own whose methods call through the SDK's client calls,
//! and a function per operation calling with a default one. `oneOf` unions
//! map to TS unions; `int64` maps to `number` (OpenAPI 64-bit integers are
//! plain JSON numbers).

use std::collections::HashMap;

use crate::emit::typescript as ts;
use crate::emit::{CodeWriter, NamePool, camel, pascal, ts_ident, ts_key, write_ts_doc};
use crate::{Context, Error, GeneratedFile};

use super::model::{
    Body, Model, NamedKind, Operation, Param, ParamLocation, PathSeg, Response, Schema, SchemaKind,
    Stream,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let mut types = NamePool::new();
        types.reserve("Client");
        let g = TsGen::new(model, &mut types, Shell::Module);
        let mut values = ts::value_pool([]);
        let ops: Vec<ModuleOp<'_>> = model
            .operations
            .iter()
            .map(|op| ModuleOp::new(&g, op, &mut types, &mut values))
            .collect();

        let mut w = CodeWriter::new("  ");
        ts::write_module_header(
            &mut w,
            cx,
            &format!(
                "Calls the {} service's {}: a function per operation, and a\n\
                 `Client` to call with settings of its own.{}",
                cx.service_name,
                cx.kind.api(),
                match model.has_streams() {
                    true => "\n\nIts streams need the `ws` package under Node: `npm install ws`.",
                    false => "",
                },
            ),
        );
        w.blank();
        g.write_types(&mut w);
        ts::write_service(&mut w, cx);
        ts::write_client_open(&mut w, &format!("the {} service's API", cx.service_name));
        for op in &ops {
            op.write_method(&g, &mut w);
        }
        w.close("}");
        w.blank();
        let fns: Vec<ts::Operation> = ops.iter().map(|op| op.op.clone()).collect();
        ts::write_module_functions(&mut w, &fns);
        for op in &ops {
            op.write_options(&g, &mut w);
        }

        Ok(vec![GeneratedFile {
            path: cx.ts_path(),
            contents: w.finish().trim_end().to_string() + "\n",
        }])
    }
}

/// One operation of the module: its method, function, and options type.
struct ModuleOp<'m> {
    model: &'m Operation,
    op: ts::Operation,
    /// Each parameter's TS name, by its wire name.
    names: HashMap<String, String>,
    /// The parameters set in the options: the query and header ones, named
    /// as Python's keyword-only arguments are.
    named: Vec<&'m Param>,
    /// The options' type, when the operation has query or header
    /// parameters.
    options_type: Option<String>,
    /// Whether the options are required: when one of their parameters is.
    options_required: bool,
}

impl<'m> ModuleOp<'m> {
    fn new(g: &TsGen<'_>, op: &'m Operation, types: &mut NamePool, values: &mut NamePool) -> Self {
        let name = ts::unique_value(values, &ts_ident(&camel(&op.name)));
        // Positional parameters and the options share one pool; the options'
        // keys share another with the call's own settings.
        let mut positional = NamePool::new();
        positional.reserve("options");
        let mut keys = NamePool::new();
        for setting in ts::CALL_OPTIONS {
            keys.reserve(setting);
        }
        let mut names = HashMap::new();
        let mut params = Vec::new();
        let mut args = Vec::new();
        for seg in &op.path {
            let (PathSeg::Param(param) | PathSeg::Wildcard(param)) = seg else {
                continue;
            };
            // A template parameter the operation does not declare is a string.
            let ty = op
                .params
                .iter()
                .find(|p| p.location == ParamLocation::Path && &p.name == param)
                .map_or_else(|| "string".to_string(), |p| g.ts_type(&p.schema));
            let n = ts::param_name(&mut positional, param);
            params.push(format!("{n}: {ty}"));
            args.push(n.clone());
            names.insert(param.clone(), n);
        }
        match &op.request_body {
            Some(Body::Json(s)) => {
                let n = ts::unique_value(&mut positional, "body");
                params.push(format!("{n}: {}", g.ts_type(s)));
                args.push(n);
            }
            Some(Body::Raw { .. }) => {
                let n = ts::unique_value(&mut positional, "body");
                params.push(format!("{n}: Uint8Array | string"));
                args.push(n);
            }
            None => {}
        }
        // Query and header parameters, required ones too, are keys of the
        // options, so a call names them: `search({q: "x"})`.
        let named = op.query_and_header_params();
        for p in &named {
            let n = ts::param_name(&mut keys, &p.name);
            names.insert(p.name.clone(), n);
        }
        let options_type = if named.is_empty() {
            None
        } else {
            Some(types.unique(&format!("{}Options", pascal(&op.name))))
        };
        let options_required = named.iter().any(|p| p.required);
        params.push(format!(
            "options{}: {}",
            if options_required { "" } else { "?" },
            options_type.as_deref().unwrap_or("clients.CallOptions")
        ));
        args.push("options".to_string());
        let returns = match &op.response {
            _ if op.stream.is_some() => {
                format!("Promise<clients.{}>", g.stream_type(op))
            }
            Response::Json(s) => format!("Promise<{}>", g.ts_type(s)),
            // The bytes of an event stream: there is no streaming runtime.
            Response::Raw | Response::Sse(_) => "Promise<Uint8Array>".to_string(),
            Response::Unit => "Promise<void>".to_string(),
        };
        ModuleOp {
            model: op,
            op: ts::Operation {
                name,
                doc: op.doc.clone(),
                params,
                args,
                returns,
            },
            names,
            named,
            options_type,
            options_required,
        }
    }

    /// The expression a query or header parameter's value is.
    fn value(&self, p: &Param) -> String {
        let n = &self.names[&p.name];
        if self.options_required {
            format!("options.{n}")
        } else {
            format!("options?.{n}")
        }
    }

    fn write_method(&self, g: &TsGen<'_>, w: &mut CodeWriter) {
        let op = self.model;
        ts::write_method_open(w, &self.op);
        let (call, ty) = match &op.response {
            _ if op.stream.is_some() => g.stream_fn(op),
            Response::Json(s) => ("json", format!("<{}>", g.ts_type(s))),
            Response::Raw | Response::Sse(_) => ("bytes", String::new()),
            Response::Unit => ("empty", String::new()),
        };
        w.open(format!(
            "return service.{call}{ty}(this.settings, options, {{"
        ));
        match &op.stream {
            // A stream is connected to with a GET.
            Some(_) => {}
            None => w.line(format!("method: {:?},", op.method)),
        }
        let mut path = String::new();
        for seg in &op.path {
            path.push('/');
            match seg {
                PathSeg::Literal(s) => path.push_str(&s.replace('`', "\\`").replace("${", "\\${")),
                PathSeg::Param(name) => path.push_str(&format!(
                    "${{encodeURIComponent(String({}))}}",
                    self.names[name]
                )),
                PathSeg::Wildcard(name) => path.push_str(&wildcard(&self.names[name])),
            }
        }
        if path.is_empty() {
            path.push('/');
        }
        w.line(format!("path: `{path}`,"));
        let qh = op.query_and_header_params();
        for (key, location) in [
            ("query", ParamLocation::Query),
            ("headers", ParamLocation::Header),
        ] {
            let entries: Vec<String> = qh
                .iter()
                .filter(|p| p.location == location)
                .map(|p| format!("[{:?}, {}]", p.name, self.value(p)))
                .collect();
            if !entries.is_empty() {
                w.line(format!("{key}: [{}],", entries.join(", ")));
            }
        }
        match &op.request_body {
            // A body that may be left unset, as any JSON's, is sent as null,
            // as Go's and Rust's are, rather than left out.
            Some(Body::Json(s)) if may_be_unset(s) => w.line("json: body ?? null,"),
            Some(Body::Json(_)) => w.line("json: body,"),
            Some(Body::Raw { content_type }) => {
                w.line("body,");
                w.line(format!("contentType: {content_type:?},"));
            }
            None => {}
        }
        if let (Some(Stream::In(_)), Response::Json(_)) = (&op.stream, &op.response) {
            w.line("response: true,");
        }
        w.close("});");
        w.close("}");
    }

    fn write_options(&self, g: &TsGen<'_>, w: &mut CodeWriter) {
        let Some(options_type) = &self.options_type else {
            return;
        };
        w.line(format!(
            "/** The options of {{@link {}}}: its query and header parameters, and the call's settings. */",
            self.op.name
        ));
        w.open(format!(
            "export interface {options_type} extends clients.CallOptions {{"
        ));
        for p in &self.named {
            if let Some(doc) = &p.doc {
                write_ts_doc(w, doc);
            }
            let mut ty = g.ts_type(&p.schema);
            if p.schema.nullable && !ty.ends_with("| null") {
                ty = format!("{ty} | null");
            }
            let opt = if p.required { "" } else { "?" };
            w.line(format!("{}{opt}: {ty};", self.names[&p.name]));
        }
        w.close("}");
        w.blank();
    }
}

/// The client shell the emitted methods target.
pub(crate) enum Shell {
    /// A service-to-service client module, whose operations [`Generator`]
    /// writes itself: the generator writes only its types.
    Module,
    /// Methods of a Gateway Client namespace: bodies delegate to the shared
    /// `@encore.dev/frontend` `CallClient` held in `this.core`. Paths go out
    /// exactly as the spec declares them — the gateway routes on the
    /// endpoint's own path, with no service segment in front of it.
    Gateway,
}

pub(crate) struct TsGen<'m> {
    model: &'m Model,
    shell: Shell,
    type_names: HashMap<String, String>,
    params_names: HashMap<String, String>,
}

impl<'m> TsGen<'m> {
    /// Allocates the type-space names from `pool`: schema types, then
    /// per-operation params interfaces (so `foo_bar`/`fooBar` operations
    /// can't collide either). Callers reserve their runtime scaffolding
    /// names beforehand.
    pub(crate) fn new(model: &'m Model, pool: &mut NamePool, shell: Shell) -> Self {
        let mut type_names = HashMap::new();
        for name in model.schemas.keys() {
            type_names.insert(name.clone(), pool.unique(&ts::type_ident(name)));
        }
        let mut params_names = HashMap::new();
        for op in &model.operations {
            if !op.query_and_header_params().is_empty() {
                let base = format!("{}Params", pascal(&op.name));
                params_names.insert(op.name.clone(), pool.unique(&base));
            }
        }
        TsGen {
            model,
            shell,
            type_names,
            params_names,
        }
    }

    /// The client member names the operations claim (for the gateway
    /// composer's collision check).
    pub(crate) fn member_names(&self) -> impl Iterator<Item = String> + '_ {
        self.model
            .operations
            .iter()
            .map(|op| ts_ident(&camel(&op.name)))
    }

    fn type_name(&self, schema_name: &str) -> String {
        self.type_names
            .get(schema_name)
            .cloned()
            .unwrap_or_else(|| ts::type_ident(schema_name))
    }

    /// The stream a client of `op` has, of the SDK's types of v1's names: what
    /// the service takes in, the client sends.
    pub(crate) fn stream_type(&self, op: &Operation) -> String {
        match &op.stream {
            Some(Stream::InOut { incoming, outgoing }) => format!(
                "StreamInOut<{}, {}>",
                self.ts_type(incoming),
                self.ts_type(outgoing)
            ),
            Some(Stream::Out(outgoing)) => format!("StreamIn<{}>", self.ts_type(outgoing)),
            Some(Stream::In(incoming)) => {
                let response = match &op.response {
                    Response::Json(s) => self.ts_type(s),
                    _ => "void".to_string(),
                };
                format!("StreamOut<{}, {response}>", self.ts_type(incoming))
            }
            None => "never".to_string(),
        }
    }

    /// The SDK's function connecting the stream of `op`, and its type
    /// arguments.
    pub(crate) fn stream_fn(&self, op: &Operation) -> (&'static str, String) {
        let name = match &op.stream {
            Some(Stream::InOut { .. }) => "streamInOut",
            Some(Stream::Out(_)) => "streamIn",
            _ => "streamOut",
        };
        let ty = self.stream_type(op);
        let args = ty.find('<').map_or("", |i| &ty[i..]);
        (name, args.to_string())
    }

    /// The TS type for a use-site schema, including `| null` for nullable.
    pub(crate) fn ts_type(&self, s: &Schema) -> String {
        let base = match &s.kind {
            SchemaKind::Ref(name) => self.type_name(name),
            SchemaKind::Array(inner) => ts::array_of(&self.ts_type(inner)),
            SchemaKind::Map(inner) => format!("Record<string, {}>", self.ts_type(inner)),
            SchemaKind::OneOf(members) => members
                .iter()
                .map(|m| self.ts_type(m))
                .collect::<Vec<_>>()
                .join(" | "),
            SchemaKind::Bool => "boolean".into(),
            SchemaKind::Int32 | SchemaKind::Int64 | SchemaKind::Uint64 | SchemaKind::Float => {
                "number".into()
            }
            // date-time and base64 bytes stay as their wire form: strings.
            SchemaKind::Str | SchemaKind::DateTime | SchemaKind::Bytes => "string".into(),
            SchemaKind::Any
            | SchemaKind::InlineObject(_)
            | SchemaKind::InlineEnum(_)
            | SchemaKind::AllOf(_) => "unknown".into(),
        };
        if s.nullable && !matches!(s.kind, SchemaKind::Any) {
            format!("{base} | null")
        } else {
            base
        }
    }

    pub(crate) fn write_types(&self, w: &mut CodeWriter) {
        for (name, named) in &self.model.schemas {
            let ts_name = self.type_name(name);
            if let Some(doc) = &named.doc {
                write_ts_doc(w, doc);
            }
            match &named.kind {
                NamedKind::Object(o) => {
                    w.open(format!("export interface {ts_name} {{"));
                    for f in &o.fields {
                        if let Some(doc) = &f.doc {
                            write_ts_doc(w, doc);
                        }
                        let opt = if f.required { "" } else { "?" };
                        w.line(format!(
                            "{}{opt}: {};",
                            ts_key(&f.name),
                            self.ts_type(&f.schema)
                        ));
                    }
                    w.close("}");
                }
                NamedKind::Enum(values) => {
                    let union = values
                        .iter()
                        .map(|v| format!("{v:?}"))
                        .collect::<Vec<_>>()
                        .join(" | ");
                    w.line(format!("export type {ts_name} = {union};"));
                }
                NamedKind::Alias(inner) => {
                    w.line(format!("export type {ts_name} = {};", self.ts_type(inner)));
                }
            }
            w.blank();
        }
    }

    /// The operation methods alone, for a class shell someone else owns
    /// (the gateway composer).
    pub(crate) fn write_methods(&self, w: &mut CodeWriter) {
        for op in &self.model.operations {
            w.blank();
            self.write_operation(w, op);
        }
    }

    fn write_operation(&self, w: &mut CodeWriter, op: &Operation) {
        let method_name = ts_ident(&camel(&op.name));
        let qh = op.query_and_header_params();
        let params_type = self.params_names.get(&op.name);
        let params_all_optional = qh.iter().all(|p| !p.required);

        if let Some(doc) = &op.doc {
            write_ts_doc(w, doc);
        }
        let mut args: Vec<String> = Vec::new();
        for p in op.path_params() {
            args.push(format!(
                "{}: {}",
                ts_ident(&camel(&p.name)),
                self.ts_type(&p.schema)
            ));
        }
        match &op.request_body {
            Some(Body::Json(s)) => args.push(format!("body: {}", self.ts_type(s))),
            Some(Body::Raw { .. }) => args.push("body: Uint8Array | string".to_string()),
            None => {}
        }
        if let Some(params_type) = params_type {
            let opt = if params_all_optional { "?" } else { "" };
            args.push(format!("params{opt}: {params_type}"));
        } else if takes_call_options(op) {
            args.push("options?: encore.CallOptions".to_string());
        }
        let gateway = matches!(self.shell, Shell::Gateway);
        let ret = match &op.response {
            _ if op.stream.is_some() => format!("encore.{}", self.stream_type(op)),
            Response::Json(s) => self.ts_type(s),
            Response::Raw => "Uint8Array".to_string(),
            Response::Unit => "void".to_string(),
            // A typed event stream in the gateway shell; the standalone
            // fetch client has no streaming runtime and returns the bytes.
            Response::Sse(s) if gateway => self.ts_type(s),
            Response::Sse(_) => "Uint8Array".to_string(),
        };
        if gateway && matches!(op.response, Response::Sse(_)) {
            // An async generator: usable directly in for-await, no
            // intermediate promise to unwrap.
            w.open(format!(
                "async *{method_name}({}): AsyncIterable<{ret}> {{",
                args.join(", ")
            ));
        } else {
            w.open(format!(
                "async {method_name}({}): Promise<{ret}> {{",
                args.join(", ")
            ));
        }

        // URL.
        let mut path = String::new();
        for seg in &op.path {
            match seg {
                PathSeg::Literal(s) => {
                    path.push('/');
                    path.push_str(s);
                }
                PathSeg::Param(name) => {
                    path.push('/');
                    path.push_str(&format!(
                        "${{encodeURIComponent(String({}))}}",
                        ts_ident(&camel(name))
                    ));
                }
                PathSeg::Wildcard(name) => {
                    path.push('/');
                    path.push_str(&wildcard(&ts_ident(&camel(name))));
                }
            }
        }
        if path.is_empty() {
            path.push('/');
        }

        self.write_gateway_body(w, op, &qh, params_all_optional, &path, &ret);
        w.close("}");
    }

    /// The gateway-shell body: one `RequestSpec` handed to the shared
    /// `CallClient`, which owns query building, header/auth merging, and the
    /// non-2xx `APIError`.
    fn write_gateway_body(
        &self,
        w: &mut CodeWriter,
        op: &Operation,
        qh: &[&Param],
        parent_optional: bool,
        path: &str,
        ret: &str,
    ) {
        let call = match &op.response {
            _ if op.stream.is_some() => {
                let (name, args) = self.stream_fn(op);
                format!("return await this.core.{name}{args}({{")
            }
            Response::Json(_) => format!("return await this.core.json<{ret}>({{"),
            Response::Raw => "return await this.core.binary({".to_string(),
            Response::Unit | Response::Sse(_) => {
                "const resp = await this.core.request({".to_string()
            }
        };
        let call = if matches!(op.response, Response::Unit) && op.stream.is_none() {
            "await this.core.request({".to_string()
        } else {
            call
        };
        w.open(call);
        if op.stream.is_none() {
            w.line(format!("method: {:?},", op.method));
        }
        w.line(format!("path: `{path}`,"));

        let queries: Vec<&Param> = qh
            .iter()
            .copied()
            .filter(|p| p.location == ParamLocation::Query)
            .collect();
        if !queries.is_empty() {
            w.open("query: {");
            for p in queries {
                let field = ts::member_expr("params", parent_optional, &params_key(op, &p.name));
                w.line(format!("{}: {field},", ts_key(&p.name)));
            }
            w.close("},");
        }

        let headers: Vec<&Param> = qh
            .iter()
            .copied()
            .filter(|p| p.location == ParamLocation::Header)
            .collect();
        let raw_ct = match &op.request_body {
            Some(Body::Raw { content_type }) => Some(content_type.clone()),
            _ => None,
        };
        if !headers.is_empty() || raw_ct.is_some() {
            w.open("headers: {");
            if let Some(ct) = raw_ct {
                w.line(format!("\"Content-Type\": {ct:?},"));
            }
            for p in headers {
                let field = ts::member_expr("params", parent_optional, &params_key(op, &p.name));
                let expr = if p.required && !p.schema.nullable {
                    format!("String({field})")
                } else {
                    format!("{field} == null ? undefined : String({field})")
                };
                w.line(format!("{}: {expr},", ts_key(&p.name)));
            }
            w.close("},");
        }

        match &op.request_body {
            Some(Body::Json(s)) if may_be_unset(s) => w.line("json: body ?? null,"),
            Some(Body::Json(_)) => w.line("json: body,"),
            // The cast keeps TS ≥5.7 happy: its Uint8Array<ArrayBufferLike>
            // is no longer assignable to BodyInit, though valid at runtime.
            Some(Body::Raw { .. }) => w.line("body: body as BodyInit,"),
            None => {}
        }
        if takes_call_options(op) {
            // The call options are the params object's keys, or else a
            // trailing options object of their own.
            let signal = if qh.is_empty() {
                ts::member_expr("options", true, "signal")
            } else {
                ts::member_expr("params", parent_optional, "signal")
            };
            w.line(format!("signal: {signal},"));
        }
        if let (Some(Stream::In(_)), Response::Json(_)) = (&op.stream, &op.response) {
            w.line("response: true,");
        }
        w.close("});");
        if matches!(op.response, Response::Sse(_)) {
            w.line(format!("yield* encore.sseStream<{ret}>(resp);"));
        }
    }

    /// Params interfaces, written after the class so the class reads first.
    pub(crate) fn write_helpers(&self, w: &mut CodeWriter) {
        for op in &self.model.operations {
            let qh = op.query_and_header_params();
            if qh.is_empty() {
                continue;
            }
            let params_type = &self.params_names[&op.name];
            let method_name = ts_ident(&camel(&op.name));
            w.line(format!(
                "/** Parameters for {{@link Client.{method_name}}}. */"
            ));
            if takes_call_options(op) {
                w.open(format!(
                    "export interface {params_type} extends encore.CallOptions {{"
                ));
            } else {
                w.open(format!("export interface {params_type} {{"));
            }
            for p in &qh {
                if let Some(doc) = &p.doc {
                    write_ts_doc(w, doc);
                }
                let opt = if p.required { "" } else { "?" };
                let mut ty = self.ts_type(&p.schema);
                if p.schema.nullable && !ty.ends_with("| null") {
                    ty = format!("{ty} | null");
                }
                w.line(format!("{}{opt}: {ty};", ts_key(&params_key(op, &p.name))));
            }
            w.close("}");
            w.blank();
        }
    }
}

/// The options a Gateway Client method takes besides the operation's query
/// and header parameters: the keys of `encore.CallOptions`.
const CALL_OPTIONS: [&str; 1] = ["signal"];

/// Whether an operation's Gateway Client method takes call options: every
/// one but a stream's, which has no request for a signal to abort.
fn takes_call_options(op: &Operation) -> bool {
    op.stream.is_none()
}

/// A query or header parameter's key in its operation's params object: its
/// name, with a `_` after it when the call options have a key of that name.
fn params_key(op: &Operation, name: &str) -> String {
    if takes_call_options(op) && CALL_OPTIONS.contains(&name) {
        format!("{name}_")
    } else {
        name.to_string()
    }
}

/// A wildcard's text in a path's template: the rest of the path, its slashes
/// kept.
fn wildcard(name: &str) -> String {
    format!("${{encodeURIComponent(String({name})).replace(/%2F/g, \"/\")}}")
}

/// Whether a JSON body of schema `s` may be left unset: it is any JSON, or
/// nullable.
fn may_be_unset(s: &Schema) -> bool {
    matches!(s.kind, SchemaKind::Any) || s.nullable
}
