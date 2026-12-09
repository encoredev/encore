//! The Python OpenAPI backend: a single-file asynchronous client over
//! `httpx`, with dataclasses and explicit to/from-JSON converters (wire
//! names may not be Python identifiers, and nested dataclasses need
//! recursive conversion). String enums map to `Literal` aliases; `oneOf`
//! maps to `Any` (the raw JSON value — Python unions of dataclasses can't be
//! told apart reliably).
//!
//! Each operation is an async method of `AsyncClient` and, calling the
//! module's default client, an async function of the module. Requests go
//! through the httpx client the SDK shares (`encore.internal.clients`), and a failed
//! call raises its `CallError`.

use std::collections::HashMap;

use crate::emit::python::{
    CALL_OPTION_ARGS, CALL_OPTION_PARAMS, CALL_OPTIONS, CALL_OPTIONS_DOC, CLIENT_MEMBERS,
    HTTPX_CLIENT_DOC, RESERVED, class_ident, requires, write_client_base_url, write_client_close,
    write_client_init, write_default_client, write_file_header, write_http_client,
    write_http_errors, write_http_request, write_sdk_imports,
};
use crate::emit::{CodeWriter, NamePool, py_ident, snake, write_py_doc};
use crate::{Context, Error, GeneratedFile};

use super::model::{
    Body, Model, NamedKind, Operation, ParamLocation, PathSeg, Response, Schema, SchemaKind,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let mut pool = NamePool::new();
        for reserved in RESERVED.iter().chain(CLIENT_MEMBERS).chain(&[
            "asyncio",
            "base64",
            "Mapping",
            "dataclass",
            "Literal",
            "quote",
            "httpx",
        ]) {
            pool.reserve(*reserved);
        }
        let type_names = resolve_type_names(model, &mut pool);
        let op_names = model
            .operations
            .iter()
            .map(|op| pool.unique(&py_ident(&snake(&op.name))))
            .collect();
        let g = PyGen {
            model,
            type_names,
            op_names,
        };
        let mut w = CodeWriter::new("    ");
        write_file_header(
            &mut w,
            cx,
            &format!(
                "Generated client for calling the {} service ({}).\n\
                 \n\
                 Each operation is an async function of this module, calling the service\n\
                 with a default client; an AsyncClient calls it with settings of its own.\n\
                 {CALL_OPTIONS_DOC}\n\
                 A call that fails raises encore.clients.CallError.",
                cx.service_name,
                cx.kind.display_name(),
            ),
            requires(cx.kind),
        );
        w.line("import asyncio");
        w.line("import base64");
        w.line("from collections.abc import Mapping");
        w.line("from dataclasses import dataclass");
        w.line("from typing import Any, Literal");
        w.line("from urllib.parse import quote");
        w.blank();
        w.line("import httpx");
        w.blank();
        write_sdk_imports(&mut w);
        g.write_types(&mut w);
        write_http_errors(&mut w);
        g.write_client(&mut w, cx);
        write_default_client(&mut w);
        g.write_functions(&mut w);

        Ok(vec![GeneratedFile {
            path: cx.python_path(),
            contents: w.finish(),
        }])
    }
}

/// Class names for the spec's schemas, allocated in `pool`, which holds the
/// module's other names.
fn resolve_type_names(model: &Model, pool: &mut NamePool) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for name in model.schemas.keys() {
        names.insert(name.clone(), pool.unique(&class_ident(name)));
    }
    names
}

/// An operation's Python signature, shared by its method and its function.
struct Signature {
    /// The parameters, without `self`.
    params: Vec<String>,
    /// The arguments its function calls the method with.
    args: Vec<String>,
    /// The return annotation.
    ret: String,
    /// The argument names of the path parameters, by spec name.
    path_args: HashMap<String, String>,
    /// The argument names of the query and header parameters, by spec name.
    kw_args: HashMap<String, String>,
}

struct PyGen<'m> {
    model: &'m Model,
    type_names: HashMap<String, String>,
    /// Each operation's function and method name, in operation order.
    op_names: Vec<String>,
}

impl PyGen<'_> {
    fn type_name(&self, schema_name: &str) -> String {
        self.type_names
            .get(schema_name)
            .cloned()
            .unwrap_or_else(|| class_ident(schema_name))
    }

    /// The Python annotation for a use-site schema, without optionality.
    fn py_type(&self, s: &Schema) -> String {
        match &s.kind {
            SchemaKind::Ref(name) => self.type_name(name),
            SchemaKind::Array(inner) => format!("list[{}]", self.py_type(inner)),
            SchemaKind::Map(inner) => format!("dict[str, {}]", self.py_type(inner)),
            SchemaKind::OneOf(_) | SchemaKind::Any => "Any".into(),
            SchemaKind::Bool => "bool".into(),
            SchemaKind::Int32 | SchemaKind::Int64 | SchemaKind::Uint64 => "int".into(),
            SchemaKind::Float => "float".into(),
            SchemaKind::Str | SchemaKind::DateTime => "str".into(),
            SchemaKind::Bytes => "bytes".into(),
            SchemaKind::InlineObject(_) | SchemaKind::InlineEnum(_) | SchemaKind::AllOf(_) => {
                "Any".into()
            }
        }
    }

    fn annotation(&self, s: &Schema, required: bool) -> String {
        let base = self.py_type(s);
        if (!required || s.nullable) && base != "Any" {
            format!("{base} | None")
        } else {
            base
        }
    }

    /// A Python expression converting the JSON value `expr` to the model
    /// type, or None if the conversion is the identity.
    fn decode_expr(&self, expr: &str, s: &Schema) -> Option<String> {
        match &s.kind {
            SchemaKind::Ref(name) => match self.model.schemas.get(name).map(|n| &n.kind) {
                Some(NamedKind::Object(_)) => {
                    Some(format!("{}.from_json({expr})", self.type_name(name)))
                }
                Some(NamedKind::Alias(inner)) => self.decode_expr(expr, inner),
                _ => None, // Enums are strings on both sides.
            },
            SchemaKind::Array(inner) => self
                .decode_expr("v", inner)
                .map(|conv| format!("[{conv} for v in {expr}]")),
            SchemaKind::Map(inner) => self
                .decode_expr("v", inner)
                .map(|conv| format!("{{k: {conv} for k, v in {expr}.items()}}")),
            SchemaKind::Bytes => Some(format!("base64.b64decode({expr})")),
            _ => None,
        }
    }

    /// The inverse: model value `expr` to a JSON-ready value.
    fn to_json_expr(&self, expr: &str, s: &Schema) -> Option<String> {
        match &s.kind {
            SchemaKind::Ref(name) => match self.model.schemas.get(name).map(|n| &n.kind) {
                Some(NamedKind::Object(_)) => Some(format!("{expr}.to_json()")),
                Some(NamedKind::Alias(inner)) => self.to_json_expr(expr, inner),
                _ => None,
            },
            SchemaKind::Array(inner) => self
                .to_json_expr("v", inner)
                .map(|conv| format!("[{conv} for v in {expr}]")),
            SchemaKind::Map(inner) => self
                .to_json_expr("v", inner)
                .map(|conv| format!("{{k: {conv} for k, v in {expr}.items()}}")),
            SchemaKind::Bytes => Some(format!("base64.b64encode({expr}).decode(\"ascii\")")),
            _ => None,
        }
    }

    fn write_types(&self, w: &mut CodeWriter) {
        for (name, named) in &self.model.schemas {
            let py_name = self.type_name(name);
            match &named.kind {
                NamedKind::Object(o) => {
                    // Dataclass field order: required fields must precede
                    // defaulted (optional) ones.
                    let mut fields: Vec<_> = o.fields.iter().collect();
                    fields.sort_by_key(|f| !f.required);

                    w.line("@dataclass");
                    w.line(format!("class {py_name}:"));
                    w.with_indent(|w| {
                        if let Some(doc) = &named.doc {
                            write_py_doc(w, doc);
                            w.blank();
                        }
                        if fields.is_empty() {
                            w.line("pass");
                            return;
                        }
                        for f in &fields {
                            let attr = py_ident(&snake(&f.name));
                            let ann = self.annotation(&f.schema, f.required);
                            if f.required {
                                w.line(format!("{attr}: {ann}"));
                            } else {
                                w.line(format!("{attr}: {ann} = None"));
                            }
                            if let Some(doc) = &f.doc {
                                write_py_doc(w, doc);
                            }
                        }
                        w.blank();

                        w.line("@staticmethod");
                        w.line(format!(
                            "def from_json(data: dict[str, Any]) -> {py_name}:"
                        ));
                        w.with_indent(|w| {
                            w.line(format!("return {py_name}("));
                            w.with_indent(|w| {
                                for f in &fields {
                                    let attr = py_ident(&snake(&f.name));
                                    let conv = self.decode_expr("v", &f.schema);
                                    let value = match (f.required && !f.schema.nullable, conv) {
                                        (true, None) => format!("data[{:?}]", f.name),
                                        (true, Some(conv)) => format!(
                                            "(lambda v: {conv})(data[{:?}])",
                                            f.name
                                        ),
                                        (false, None) => format!("data.get({:?})", f.name),
                                        (false, Some(conv)) => format!(
                                            "(lambda v: {conv} if v is not None else None)(data.get({:?}))",
                                            f.name
                                        ),
                                    };
                                    w.line(format!("{attr}={value},"));
                                }
                            });
                            w.line(")");
                        });
                        w.blank();

                        w.line("def to_json(self) -> dict[str, Any]:");
                        w.with_indent(|w| {
                            w.line("out: dict[str, Any] = {}");
                            for f in &fields {
                                let attr = format!("self.{}", py_ident(&snake(&f.name)));
                                let value = self
                                    .to_json_expr(&attr, &f.schema)
                                    .unwrap_or_else(|| attr.clone());
                                if f.required && !f.schema.nullable {
                                    w.line(format!("out[{:?}] = {value}", f.name));
                                } else {
                                    w.line(format!("if {attr} is not None:"));
                                    w.with_indent(|w| {
                                        w.line(format!("out[{:?}] = {value}", f.name))
                                    });
                                }
                            }
                            w.line("return out");
                        });
                    });
                    w.blank();
                }
                NamedKind::Enum(values) => {
                    if let Some(doc) = &named.doc {
                        w.line(format!("# {}", doc.lines().next().unwrap_or_default()));
                    }
                    let union = values
                        .iter()
                        .map(|v| format!("{v:?}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    w.line(format!("{py_name} = Literal[{union}]"));
                    w.blank();
                }
                NamedKind::Alias(inner) => {
                    if let Some(doc) = &named.doc {
                        w.line(format!("# {}", doc.lines().next().unwrap_or_default()));
                    }
                    w.line(format!("{py_name} = {}", self.py_type(inner)));
                    w.blank();
                }
            }
        }
    }

    fn write_client(&self, w: &mut CodeWriter, cx: &Context<'_>) {
        w.open("class AsyncClient:");
        write_py_doc(
            w,
            &format!(
                "Calls the {} service's API with settings of its own.\n\
                 \n\
                 The module's functions call it with a default client, so make one only to\n\
                 change a setting. It holds only its settings: its calls go through the\n\
                 connections the SDK shares, so making one for a single call costs nothing.",
                cx.service_name
            ),
        );
        w.blank();
        write_client_init(w, "httpx.AsyncClient", HTTPX_CLIENT_DOC, |_| {});
        write_client_close(w, true);
        write_http_client(w);
        write_client_base_url(w, cx);
        write_http_request(w);
        self.write_send(w);
        for (op, name) in self.model.operations.iter().zip(&self.op_names) {
            self.write_method(w, op, name);
        }
        // The last method's blank line and this one: two before what follows.
        w.close("");
    }

    /// Writes `AsyncClient._send`, which every operation sends its request
    /// with: query parameters and headers that are None are left out. The
    /// operation's headers win over the call's, and those over the client's,
    /// whatever their case.
    fn write_send(&self, w: &mut CodeWriter) {
        w.open("async def _send(");
        w.line("self,");
        w.line("method: str,");
        w.line("path: str,");
        w.line("*,");
        w.line("params: dict[str, Any] | None = None,");
        w.line("headers: dict[str, Any] | None = None,");
        w.line("json: Any = None,");
        w.line("content: bytes | None = None,");
        w.line("call_headers: Mapping[str, str] | None,");
        w.line("timeout: float | None | _clients.ClientDefault,");
        w.line("response_info: _clients.ResponseInfo | None = None,");
        w.close(") -> httpx.Response:");
        w.with_indent(|w| {
            w.line("if response_info is not None:");
            w.line("    response_info._reset()");
            w.line("self._check_open()");
            w.line("url = self._base() + path");
            w.line("sent = httpx.Headers(self._headers)");
            w.line("if call_headers:");
            w.line("    sent.update(call_headers)");
            w.line("if headers:");
            w.line("    sent.update({k: _clients.param_text(v) for k, v in headers.items() if v is not None})");
            w.line("if params:");
            w.line("    params = {k: _clients.query_value(v) for k, v in params.items() if v is not None}");
            w.open("response = await self._request(");
            w.line("method,");
            w.line("url,");
            w.line("timeout,");
            w.line("params=params,");
            w.line("headers=sent,");
            w.line("json=json,");
            w.line("content=content,");
            w.close(")");
            w.line("if response_info is not None:");
            w.line("    response_info._set_headers(response.status_code, response.headers.multi_items())");
            w.open("if not response.is_success:");
            w.line("raise _call_error(response)");
            w.close("return response");
        });
        w.blank();
    }

    fn signature(&self, op: &Operation) -> Signature {
        // Path params, body, then query/header and the call's options as
        // keyword-only arguments. Names are allocated through a pool seeded
        // with `self` (a spec parameter named `self` must not shadow it), the
        // call's options and, when the operation has a body, `body`.
        let mut params = Vec::new();
        let mut args = Vec::new();
        let mut pool = NamePool::new();
        pool.reserve("self");
        for option in CALL_OPTIONS {
            pool.reserve(option);
        }
        if op.request_body.is_some() {
            pool.reserve("body");
        }
        let mut path_args = HashMap::new();
        for p in op.path_params() {
            let arg = pool.unique(&py_ident(&snake(&p.name)));
            params.push(format!("{arg}: {}", self.py_type(&p.schema)));
            args.push(arg.clone());
            path_args.insert(p.name.clone(), arg);
        }
        match &op.request_body {
            Some(Body::Json(s)) => params.push(format!("body: {}", self.py_type(s))),
            Some(Body::Raw { .. }) => params.push("body: bytes".into()),
            None => {}
        }
        if op.request_body.is_some() {
            args.push("body".into());
        }
        let mut kw_args = HashMap::new();
        params.push("*".into());
        for p in op.query_and_header_params() {
            let arg = pool.unique(&py_ident(&snake(&p.name)));
            let ann = self.annotation(&p.schema, p.required);
            if p.required {
                params.push(format!("{arg}: {ann}"));
            } else {
                params.push(format!("{arg}: {ann} = None"));
            }
            args.push(format!("{arg}={arg}"));
            kw_args.insert(p.name.clone(), arg);
        }
        params.extend(CALL_OPTION_PARAMS.map(String::from));
        args.extend(CALL_OPTION_ARGS.map(String::from));
        let ret = match &op.response {
            Response::Json(s) => self.annotation(s, true),
            Response::Raw | Response::Sse(_) => "bytes".into(),
            Response::Unit => "None".into(),
        };
        Signature {
            params,
            args,
            ret,
            path_args,
            kw_args,
        }
    }

    fn write_method(&self, w: &mut CodeWriter, op: &Operation, name: &str) {
        let sig = self.signature(op);
        w.open(format!("async def {name}("));
        w.line("self,");
        for p in &sig.params {
            w.line(format!("{p},"));
        }
        w.close(format!(") -> {}:", sig.ret));
        w.with_indent(|w| {
            if let Some(doc) = &op.doc {
                write_py_doc(w, doc);
            }
            w.line("if response_info is not None:");
            w.line("    response_info._reset()");

            // URL path.
            let mut path = String::new();
            for seg in &op.path {
                match seg {
                    PathSeg::Literal(s) => {
                        path.push('/');
                        path.push_str(&s.replace('{', "{{").replace('}', "}}"));
                    }
                    PathSeg::Param(name) | PathSeg::Wildcard(name) => {
                        // A wildcard's slashes are the path's.
                        let safe = match seg {
                            PathSeg::Wildcard(_) => "/",
                            _ => "",
                        };
                        let arg = sig
                            .path_args
                            .get(name)
                            .cloned()
                            .unwrap_or_else(|| py_ident(&snake(name)));
                        path.push('/');
                        path.push_str(&format!(
                            "{{quote(_clients.param_text({arg}), safe='{safe}')}}"
                        ));
                    }
                }
            }
            if path.is_empty() {
                path.push('/');
            }
            let path = if path.contains('{') {
                format!("f\"{path}\"")
            } else {
                format!("{path:?}")
            };

            let mut call = vec![format!("{:?}", op.method), path];
            let qh = op.query_and_header_params();
            let entries = |location: ParamLocation| {
                qh.iter()
                    .filter(|p| p.location == location)
                    .map(|p| format!("{:?}: {}", p.name, sig.kw_args[&p.name]))
                    .collect::<Vec<_>>()
            };
            let query = entries(ParamLocation::Query);
            if !query.is_empty() {
                call.push(format!("params={{{}}}", query.join(", ")));
            }
            // Operation parameters win over the client's headers.
            let mut headers = Vec::new();
            match &op.request_body {
                Some(Body::Json(_)) => {
                    headers.push("\"Content-Type\": \"application/json\"".to_string())
                }
                Some(Body::Raw { content_type }) => {
                    headers.push(format!("\"Content-Type\": {content_type:?}"))
                }
                None => {}
            }
            headers.extend(entries(ParamLocation::Header));
            if !headers.is_empty() {
                call.push(format!("headers={{{}}}", headers.join(", ")));
            }
            match &op.request_body {
                // A body that may be None, as any JSON's, is sent as null, as
                // Go's and Rust's are: httpx would send none for json=None.
                Some(Body::Json(s)) if matches!(s.kind, SchemaKind::Any) || s.nullable => {
                    let payload = self
                        .to_json_expr("body", s)
                        .unwrap_or_else(|| "body".to_string());
                    call.push(format!("content=_clients.json_body({payload})"));
                }
                Some(Body::Json(s)) => {
                    let payload = self
                        .to_json_expr("body", s)
                        .unwrap_or_else(|| "body".to_string());
                    call.push(format!("json={payload}"));
                }
                Some(Body::Raw { .. }) => call.push("content=body".into()),
                None => {}
            }
            call.push("call_headers=headers".into());
            call.push("timeout=timeout".into());
            call.push("response_info=response_info".into());
            w.open("response = await self._send(");
            for arg in &call {
                w.line(format!("{arg},"));
            }
            w.close(")");

            match &op.response {
                Response::Json(s) => match self.decode_expr("v", s) {
                    Some(conv) => {
                        w.line("v = _clients.json_answer(response)");
                        if s.nullable {
                            w.line(format!(
                                "return _clients.decoded(lambda: {conv} if v is not None else None)"
                            ));
                        } else {
                            w.line(format!("return _clients.decoded(lambda: {conv})"));
                        }
                    }
                    None => w.line("return _clients.json_answer(response)"),
                },
                Response::Raw | Response::Sse(_) => w.line("return response.content"),
                Response::Unit => w.line("return None"),
            }
        });
        w.blank();
    }

    /// Writes each operation's module-level function, which calls the
    /// module's default client.
    fn write_functions(&self, w: &mut CodeWriter) {
        for (i, (op, name)) in self.model.operations.iter().zip(&self.op_names).enumerate() {
            let sig = self.signature(op);
            if i > 0 {
                w.blank();
                w.blank();
            }
            w.open(format!("async def {name}("));
            for p in &sig.params {
                w.line(format!("{p},"));
            }
            w.close(format!(") -> {}:", sig.ret));
            w.with_indent(|w| {
                if let Some(doc) = &op.doc {
                    write_py_doc(w, doc);
                }
                w.line(format!(
                    "return await _default_client().{name}({})",
                    sig.args.join(", ")
                ));
            });
        }
    }
}
