//! The Python GraphQL backend: a single self-contained module over httpx
//! (async) with dataclasses for compiled operations' selections, a method per
//! named operation, and a raw `execute` escape hatch.

use std::collections::{HashMap, HashSet};

use crate::emit::python::{
    CALL_OPTION_ARGS, CALL_OPTION_PARAMS, CALL_OPTIONS, CALL_OPTIONS_DOC, CLIENT_MEMBERS,
    HTTPX_CLIENT_DOC, RESERVED, class_ident, requires, write_client_base_url, write_client_close,
    write_client_init, write_default_client, write_file_header, write_http_client,
    write_http_errors, write_http_request, write_sdk_imports,
};
use crate::emit::{CodeWriter, NamePool, py_ident, snake, write_py_doc};
use crate::{Context, Error, GeneratedFile, SpecKind};

use super::model::{
    BuiltinScalar, InputField, Model, NamedKind, OpKind, Operation, OutputShape, SelField, TypeRef,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let mut pool = NamePool::new();
        for reserved in RESERVED.iter().chain(CLIENT_MEMBERS).chain(&[
            "asyncio",
            "AsyncIterator",
            "dataclass",
            "Literal",
            "Mapping",
            "httpx",
            "execute",
            "subscribe",
        ]) {
            pool.reserve(*reserved);
        }
        let resolved = resolve_type_names(model, &mut pool);
        let op_names = model
            .operations
            .iter()
            .chain(&model.subscriptions)
            .map(|op| pool.unique(&py_ident(&snake(&op.name))))
            .collect();
        let g = PyGen {
            model,
            names: resolved.names,
            poly_helpers: resolved.poly_helpers,
            poly_other_names: resolved.poly_other_names,
            polymorphic: resolved.polymorphic,
            op_names,
        };
        let mut w = CodeWriter::new("    ");
        g.header(&mut w, cx);
        g.runtime_errors(&mut w);
        g.enums(&mut w);
        g.output_types(&mut w);
        g.input_types(&mut w);
        g.documents(&mut w);
        g.client(&mut w, cx);
        write_default_client(&mut w);
        g.functions(&mut w);
        Ok(vec![GeneratedFile {
            path: cx.python_path(),
            contents: w.finish(),
        }])
    }
}

struct ResolvedNames {
    names: HashMap<String, String>,
    poly_helpers: HashMap<String, String>,
    poly_other_names: HashMap<String, String>,
    polymorphic: HashSet<String>,
}

fn resolve_type_names(model: &Model, pool: &mut NamePool) -> ResolvedNames {
    let mut names = HashMap::new();
    let mut poly_helpers = HashMap::new();
    let mut poly_other_names = HashMap::new();
    let mut polymorphic = HashSet::new();

    for e in &model.enums {
        names.insert(e.name.clone(), pool.unique(&class_ident(&e.name)));
    }
    for ty in &model.output_types {
        let py_name = pool.unique(&class_ident(&ty.name));
        names.insert(ty.name.clone(), py_name.clone());
        if let OutputShape::Polymorphic { variants, .. } = &ty.shape
            && !variants.is_empty()
        {
            polymorphic.insert(ty.name.clone());
            for v in variants {
                names.insert(
                    v.struct_name.clone(),
                    pool.unique(&class_ident(&v.struct_name)),
                );
            }
            let other = pool.unique(&format!("{py_name}Other"));
            poly_other_names.insert(ty.name.clone(), other);
            let helper = pool.unique(&format!("_{}_from_json", snake(&ty.name)));
            poly_helpers.insert(ty.name.clone(), helper);
        }
    }
    for i in &model.input_types {
        names.insert(i.name.clone(), pool.unique(&class_ident(&i.name)));
    }
    ResolvedNames {
        names,
        poly_helpers,
        poly_other_names,
        polymorphic,
    }
}

struct PyGen<'m> {
    model: &'m Model,
    names: HashMap<String, String>,
    poly_helpers: HashMap<String, String>,
    poly_other_names: HashMap<String, String>,
    polymorphic: HashSet<String>,
    op_names: Vec<String>,
}

impl PyGen<'_> {
    fn type_name(&self, name: &str) -> String {
        self.names
            .get(name)
            .cloned()
            .unwrap_or_else(|| class_ident(name))
    }

    fn header(&self, w: &mut CodeWriter, cx: &Context<'_>) {
        let mut doc = format!(
            "Generated client for calling the {} service's GraphQL API.",
            cx.service_name
        );
        if !self.model.custom_scalars.is_empty() {
            let names: Vec<&str> = self
                .model
                .custom_scalars
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            doc.push_str(&format!(
                "\n\nCustom scalars ({}) are typed as Any.",
                names.join(", ")
            ));
        }
        doc.push_str(&format!(
            "\n\nEach operation is an async function of this module, calling the service\n\
             with a default client; an AsyncClient calls it with settings of its own.\n\
             Use execute() to run raw GraphQL documents.\n\
             {CALL_OPTIONS_DOC}\n\
             An answer with errors raises encore.clients.GraphQLRequestError, and any\n\
             other failure encore.clients.CallError.",
        ));
        write_file_header(w, cx, &doc, requires(SpecKind::GraphQl));
        w.line("import asyncio");
        w.line("from collections.abc import AsyncIterator, Mapping");
        w.line("from dataclasses import dataclass");
        w.line("from typing import Any, Literal");
        w.blank();
        w.line("import httpx");
        w.blank();
        write_sdk_imports(w);
        w.line("# The path the service mounts its GraphQL API on.");
        w.line(format!("_GRAPHQL_PATH = {:?}", self.model.path));
        w.blank();
    }

    fn runtime_errors(&self, w: &mut CodeWriter) {
        w.blank();
        write_http_errors(w);
        w.open("def _graphql_error(errors: Any, status: int) -> _clients.GraphQLRequestError:");
        w.line("\"\"\"The error a GraphQL answer with errors in it means.\"\"\"");
        w.open("if not isinstance(errors, list):");
        w.line("errors = [errors]");
        w.close("errors = [e if isinstance(e, dict) else {\"message\": str(e)} for e in errors]");
        w.line("code = ErrCode.UNKNOWN");
        w.line("extensions = errors[0].get(\"extensions\")");
        w.open("if isinstance(extensions, dict) and isinstance(extensions.get(\"code\"), str):");
        w.open("try:");
        w.line("code = ErrCode(extensions[\"code\"].lower())");
        w.close("except ValueError:");
        w.line("    pass");
        w.close("message = \"; \".join(str(e.get(\"message\", \"\")) for e in errors)");
        w.line("return _clients.GraphQLRequestError(code, message, errors, status if status >= 400 else None)");
        w.close("");
        w.blank();
    }

    fn enums(&self, w: &mut CodeWriter) {
        for e in &self.model.enums {
            let name = self.type_name(&e.name);
            let first_line = e
                .doc
                .as_deref()
                .and_then(|d| d.lines().next())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Mirrors the {} GraphQL enum.", e.name));
            w.line(format!("# {first_line}"));
            let union = e
                .values
                .iter()
                .map(|v| format!("{:?}", v.name))
                .collect::<Vec<_>>()
                .join(", ");
            w.line(format!("{name} = Literal[{union}]"));
            w.blank();
            w.blank();
        }
    }

    fn output_types(&self, w: &mut CodeWriter) {
        for ty in &self.model.output_types {
            let name = self.type_name(&ty.name);
            match &ty.shape {
                OutputShape::Object { fields } => {
                    self.emit_dataclass(w, &name, ty.doc.as_deref(), None, fields);
                }
                OutputShape::Polymorphic {
                    base_fields,
                    variants,
                } => {
                    if variants.is_empty() {
                        self.emit_dataclass(w, &name, ty.doc.as_deref(), Some("str"), base_fields);
                        continue;
                    }
                    let mut members = Vec::with_capacity(variants.len() + 1);
                    for v in variants {
                        let vname = self.type_name(&v.struct_name);
                        let lit = format!("Literal[{:?}]", v.type_name);
                        self.emit_dataclass(
                            w,
                            &vname,
                            Some(&format!(
                                "Selected fields for GraphQL type {}.",
                                v.type_name
                            )),
                            Some(&lit),
                            &v.fields,
                        );
                        members.push(vname);
                    }
                    let other_name = &self.poly_other_names[&ty.name];
                    self.emit_dataclass(
                        w,
                        other_name,
                        Some(&format!("Fallback variant for {name}.")),
                        Some("str"),
                        base_fields,
                    );
                    members.push(other_name.clone());

                    w.line(format!("{name} = {}", members.join(" | ")));
                    w.blank();
                    w.blank();

                    let helper = &self.poly_helpers[&ty.name];
                    w.open(format!("def {helper}(data: dict[str, Any]) -> {name}:"));
                    w.line("typename = data.get(\"__typename\", \"\")");
                    for v in variants {
                        let vname = self.type_name(&v.struct_name);
                        w.open(format!("if typename == {:?}:", v.type_name));
                        w.line(format!("return {vname}.from_json(data)"));
                        w.close("");
                    }
                    w.line(format!("return {other_name}.from_json(data)"));
                    w.close("");
                    w.blank();
                }
            }
        }
    }

    fn emit_dataclass(
        &self,
        w: &mut CodeWriter,
        name: &str,
        doc: Option<&str>,
        typename_ann: Option<&str>,
        fields: &[SelField],
    ) {
        w.line("@dataclass");
        w.open(format!("class {name}:"));
        write_py_doc(
            w,
            doc.unwrap_or(&format!("Selected GraphQL fields for {name}.")),
        );
        w.blank();
        let mut fpool = NamePool::new();
        if let Some(ann) = typename_ann {
            fpool.reserve("typename");
            w.line(format!("typename: {ann}"));
        }
        let mut field_py_names = Vec::with_capacity(fields.len());
        for f in fields {
            let py_f = if f.name == "__typename" {
                fpool.unique("typename")
            } else {
                fpool.unique(&field_name(&f.name))
            };
            w.line(format!("{py_f}: {}", self.py_type(&f.ty)));
            if let Some(doc) = &f.doc {
                write_py_doc(w, doc);
            }
            field_py_names.push(py_f);
        }
        if typename_ann.is_none() && fields.is_empty() {
            w.line("pass");
        }
        w.blank();
        w.line("@staticmethod");
        w.open(format!("def from_json(data: dict[str, Any]) -> {name}:"));
        if typename_ann.is_none() && fields.is_empty() {
            w.line(format!("return {name}()"));
        } else {
            w.open(format!("return {name}("));
            if typename_ann.is_some() {
                w.line("typename=data[\"__typename\"],");
            }
            for (f, py_f) in fields.iter().zip(&field_py_names) {
                w.line(format!(
                    "{py_f}={},",
                    self.decode_data_expr(&f.ty, &f.name, 0)
                ));
            }
            w.close(")");
        }
        w.close("");
        w.close("");
    }

    fn input_types(&self, w: &mut CodeWriter) {
        for ty in &self.model.input_types {
            let name = self.type_name(&ty.name);
            w.line("@dataclass");
            w.open(format!("class {name}:"));
            write_py_doc(
                w,
                ty.doc
                    .as_deref()
                    .unwrap_or(&format!("Mirrors the {} GraphQL input type.", ty.name)),
            );
            w.blank();
            let (required, optional): (Vec<&InputField>, Vec<&InputField>) =
                ty.fields.iter().partition(|f| f.client_required());
            for f in &required {
                w.line(format!("{}: {}", field_name(&f.name), self.py_type(&f.ty)));
                if let Some(doc) = &f.doc {
                    write_py_doc(w, doc);
                }
            }
            for f in &optional {
                w.line(format!(
                    "{}: {} | None = None",
                    field_name(&f.name),
                    self.py_base(f.ty.nullable_outer())
                ));
                if let Some(doc) = &f.doc {
                    write_py_doc(w, doc);
                }
            }
            w.blank();
            w.open("def to_json(self) -> dict[str, Any]:");
            w.line("out: dict[str, Any] = {}");
            for f in required.iter().chain(&optional) {
                let field = field_name(&f.name);
                let src = format!("self.{field}");
                if f.client_required() {
                    let value = self.to_input_expr(&f.ty, &src, 0);
                    w.line(format!("out[{:?}] = {value}", f.name));
                } else {
                    let value = self.to_input_base(f.ty.nullable_outer(), &src, 0);
                    w.line(format!("if {src} is not None:"));
                    w.with_indent(|w| {
                        w.line(format!("out[{:?}] = {value}", f.name));
                    });
                }
            }
            w.line("return out");
            w.close("");
            w.close("");
        }
    }

    fn documents(&self, w: &mut CodeWriter) {
        if self.model.operations.is_empty() && self.model.subscriptions.is_empty() {
            return;
        }
        w.line("# Operation documents.");
        for (op, name) in self
            .model
            .operations
            .iter()
            .chain(&self.model.subscriptions)
            .zip(&self.op_names)
        {
            w.line(format!(
                "{} = {}",
                document_const(op, name),
                py_multiline_string(&op.document)
            ));
        }
        w.blank();
    }

    fn client(&self, w: &mut CodeWriter, cx: &Context<'_>) {
        w.blank();
        w.open("class AsyncClient:");
        write_py_doc(
            w,
            &format!(
                "Calls the {} service's GraphQL API with settings of its own.\n\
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
        self.write_client_execute_method(w);
        self.write_client_subscribe_method(w);
        for (op, name) in self
            .model
            .operations
            .iter()
            .chain(&self.model.subscriptions)
            .zip(&self.op_names)
        {
            self.method(w, op, name);
        }
        w.open("async def _execute(");
        w.line("self,");
        w.line("document: str,");
        w.line("variables: Mapping[str, Any],");
        w.line("timeout: float | None | _clients.ClientDefault,");
        w.line("headers: Mapping[str, str] | None,");
        w.line("response_info: _clients.ResponseInfo | None = None,");
        w.line("*,");
        w.line("strip_none: bool = True,");
        w.close(") -> dict[str, Any]:");
        w.with_indent(|w| {
            w.line("if response_info is not None:");
            w.line("    response_info._reset()");
            w.line("self._check_open()");
            w.line("url = self._base() + _GRAPHQL_PATH");
            w.line("sent = httpx.Headers({\"Content-Type\": \"application/json\"})");
            w.line("sent.update(self._headers)");
            w.line("if headers:");
            w.line("    sent.update(headers)");
            w.line("payload_vars = {k: v for k, v in variables.items() if v is not None} if strip_none else dict(variables)");
            w.open("response = await self._request(");
            w.line("\"POST\",");
            w.line("url,");
            w.line("timeout,");
            w.line("json={\"query\": document, \"variables\": payload_vars},");
            w.line("headers=sent,");
            w.close(")");
            w.line("if response_info is not None:");
            w.line("    response_info._set_headers(response.status_code, response.headers.multi_items())");
            w.open("try:");
            w.line("envelope = response.json()");
            w.close("except ValueError:");
            w.line("    envelope = None");
            w.open("if isinstance(envelope, dict) and envelope.get(\"errors\"):");
            w.line("raise _graphql_error(envelope[\"errors\"], response.status_code)");
            w.close("if not response.is_success:");
            w.line("    raise _call_error(response)");
            w.line("data = envelope.get(\"data\") if isinstance(envelope, dict) else None");
            w.open("if data is None:");
            w.line("raise _clients.CallError(ErrCode.UNKNOWN, \"graphql: the answer has neither data nor errors\", 0)");
            w.close("return data");
        });
        w.blank();
        w.open("async def _subscribe(");
        w.line("self,");
        w.line("document: str,");
        w.line("variables: Mapping[str, Any],");
        w.line("timeout: float | None | _clients.ClientDefault,");
        w.line("headers: Mapping[str, str] | None,");
        w.line("response_info: _clients.ResponseInfo | None = None,");
        w.line("*,");
        w.line("strip_none: bool = True,");
        w.close(") -> AsyncIterator[dict[str, Any]]:");
        w.with_indent(|w| {
            w.line("if response_info is not None:");
            w.line("    response_info._reset()");
            w.line("self._check_open()");
            w.line("base = self._base()");
            w.line("sent = httpx.Headers(self._headers)");
            w.line("if headers:");
            w.line("    sent.update(headers)");
            w.line("eff_timeout = self._timeout if isinstance(timeout, _clients.ClientDefault) else timeout");
            w.line("payload_vars = {k: v for k, v in variables.items() if v is not None} if strip_none else dict(variables)");
            w.open("async for data in _clients.graphql_subscribe(");
            w.line("base,");
            w.line("_GRAPHQL_PATH,");
            w.line("document,");
            w.line("payload_vars,");
            w.line("headers=sent,");
            w.line("timeout=eff_timeout,");
            w.line("response_info=response_info,");
            w.close("):");
            w.with_indent(|w| {
                w.line("yield data");
            });
        });
        w.blank();
        w.close("");
    }

    fn write_client_execute_method(&self, w: &mut CodeWriter) {
        let mut params = vec![
            "self".to_string(),
            "query: str".to_string(),
            "variables: Mapping[str, Any] | None = None".to_string(),
            "*".to_string(),
        ];
        params.extend(CALL_OPTION_PARAMS.map(String::from));
        Self::def(w, "execute", &params, "dict[str, Any]");
        write_py_doc(
            w,
            "Executes a raw GraphQL document and returns its decoded data dict.",
        );
        w.line("return await self._execute(query, variables or {}, timeout, headers, response_info, strip_none=False)");
        w.close("");
    }

    fn write_client_subscribe_method(&self, w: &mut CodeWriter) {
        let mut params = vec![
            "self".to_string(),
            "query: str".to_string(),
            "variables: Mapping[str, Any] | None = None".to_string(),
            "*".to_string(),
        ];
        params.extend(CALL_OPTION_PARAMS.map(String::from));
        Self::def(w, "subscribe", &params, "AsyncIterator[dict[str, Any]]");
        write_py_doc(
            w,
            "Executes a raw GraphQL subscription over graphql-transport-ws, yielding each decoded data dict.",
        );
        w.open("async for data in self._subscribe(query, variables or {}, timeout, headers, response_info, strip_none=False):");
        w.line("yield data");
        w.close("");
        w.close("");
    }

    fn param_names(op: &Operation) -> Vec<String> {
        let mut pool = NamePool::new();
        pool.reserve("self");
        for option in CALL_OPTIONS {
            pool.reserve(option);
        }
        op.args
            .iter()
            .map(|arg| pool.unique(&py_ident(&snake(&arg.name))))
            .collect()
    }

    fn signature(&self, op: &Operation) -> (Vec<String>, Vec<String>) {
        let named: Vec<_> = op.args.iter().zip(Self::param_names(op)).collect();
        let mut params = Vec::new();
        let mut args = Vec::new();
        for (arg, name) in named.iter().filter(|(a, _)| a.client_required()) {
            params.push(format!("{name}: {}", self.py_type(&arg.ty)));
            args.push(name.clone());
        }
        params.push("*".to_string());
        for (arg, name) in named.iter().filter(|(a, _)| !a.client_required()) {
            params.push(format!(
                "{name}: {} | None = None",
                self.py_base(arg.ty.nullable_outer())
            ));
            args.push(format!("{name}={name}"));
        }
        params.extend(CALL_OPTION_PARAMS.map(String::from));
        args.extend(CALL_OPTION_ARGS.map(String::from));
        (params, args)
    }

    fn def(w: &mut CodeWriter, name: &str, params: &[String], ret: &str) {
        if params.len() > 3 {
            w.line(format!("async def {name}("));
            w.with_indent(|w| {
                for p in params {
                    w.line(format!("{p},"));
                }
            });
            w.open(format!(") -> {ret}:"));
        } else {
            w.open(format!("async def {name}({}) -> {ret}:", params.join(", ")));
        }
    }

    fn doc(op: &Operation) -> String {
        let mut doc = String::new();
        if let Some(d) = &op.doc {
            doc.push_str(d);
            doc.push_str("\n\n");
        }
        doc.push_str(&format!(
            "Executes the {} {} operation.",
            op.kind.keyword(),
            op.name
        ));
        doc
    }

    fn method(&self, w: &mut CodeWriter, op: &Operation, name: &str) {
        let (params, _) = self.signature(op);
        let mut all = vec!["self".to_string()];
        all.extend(params);
        let ret = self.type_name(&op.result_type);
        let sig_ret = if op.kind == OpKind::Subscription {
            format!("AsyncIterator[{ret}]")
        } else {
            ret.clone()
        };
        Self::def(w, name, &all, &sig_ret);
        write_py_doc(w, &Self::doc(op));
        w.line("if response_info is not None:");
        w.line("    response_info._reset()");
        // Optional variables that are None are left out by `_execute` / `_subscribe`.
        let variables: Vec<String> = op
            .args
            .iter()
            .zip(Self::param_names(op))
            .map(|(a, param)| {
                let value = if a.client_required() {
                    self.to_input_expr(&a.ty, &param, 0)
                } else {
                    let base = self.to_input_base(a.ty.nullable_outer(), &param, 0);
                    if base == param {
                        base
                    } else {
                        format!("({base} if {param} is not None else None)")
                    }
                };
                format!("{:?}: {value}", a.name)
            })
            .collect();
        if op.kind == OpKind::Subscription {
            w.open(format!(
                "async for data in self._subscribe({}, {{{}}}, timeout, headers, response_info):",
                document_const(op, name),
                variables.join(", ")
            ));
            w.line(format!(
                "yield _clients.decoded(lambda: {ret}.from_json(data))"
            ));
            w.close("");
        } else {
            w.line(format!(
                "data = await self._execute({}, {{{}}}, timeout, headers, response_info)",
                document_const(op, name),
                variables.join(", ")
            ));
            w.line(format!(
                "return _clients.decoded(lambda: {ret}.from_json(data))"
            ));
        }
        w.close("");
    }

    fn functions(&self, w: &mut CodeWriter) {
        let mut exec_params = vec![
            "query: str".to_string(),
            "variables: Mapping[str, Any] | None = None".to_string(),
            "*".to_string(),
        ];
        exec_params.extend(CALL_OPTION_PARAMS.map(String::from));
        Self::def(w, "execute", &exec_params, "dict[str, Any]");
        write_py_doc(
            w,
            "Executes a raw GraphQL document and returns its decoded data dict.",
        );
        w.line(format!(
            "return await _default_client().execute(query, variables, {})",
            CALL_OPTION_ARGS.join(", ")
        ));
        w.close("");

        w.blank();
        Self::def(
            w,
            "subscribe",
            &exec_params,
            "AsyncIterator[dict[str, Any]]",
        );
        write_py_doc(
            w,
            "Executes a raw GraphQL subscription over graphql-transport-ws, yielding each decoded data dict.",
        );
        w.open(format!(
            "async for data in _default_client().subscribe(query, variables, {}):",
            CALL_OPTION_ARGS.join(", ")
        ));
        w.line("yield data");
        w.close("");
        w.close("");

        for (op, name) in self
            .model
            .operations
            .iter()
            .chain(&self.model.subscriptions)
            .zip(&self.op_names)
        {
            w.blank();
            let (params, args) = self.signature(op);
            let ret = self.type_name(&op.result_type);
            if op.kind == OpKind::Subscription {
                Self::def(w, name, &params, &format!("AsyncIterator[{ret}]"));
                write_py_doc(w, &Self::doc(op));
                w.open(format!(
                    "async for item in _default_client().{name}({}):",
                    args.join(", ")
                ));
                w.line("yield item");
                w.close("");
            } else {
                Self::def(w, name, &params, &ret);
                write_py_doc(w, &Self::doc(op));
                w.line(format!(
                    "return await _default_client().{name}({})",
                    args.join(", ")
                ));
            }
            w.close("");
        }
    }

    fn py_type(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::NonNull(inner) => self.py_base(inner),
            nullable => {
                let base = self.py_base(nullable);
                if base == "Any" {
                    base
                } else {
                    format!("{base} | None")
                }
            }
        }
    }

    fn py_base(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::Named(name) => match self.model.named_kind(name) {
                NamedKind::BuiltinScalar(BuiltinScalar::Int) => "int".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Float) => "float".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::String)
                | NamedKind::BuiltinScalar(BuiltinScalar::Id) => "str".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Boolean) => "bool".to_string(),
                NamedKind::CustomScalar => "Any".to_string(),
                NamedKind::Composite | NamedKind::Enum | NamedKind::InputObject => {
                    self.type_name(name)
                }
            },
            TypeRef::List(inner) => format!("list[{}]", self.py_type(inner)),
            TypeRef::NonNull(inner) => self.py_base(inner),
        }
    }

    fn is_identity(&self, ty: &TypeRef) -> bool {
        match ty {
            TypeRef::Named(name) => matches!(
                self.model.named_kind(name),
                NamedKind::BuiltinScalar(_) | NamedKind::CustomScalar | NamedKind::Enum
            ),
            TypeRef::List(inner) | TypeRef::NonNull(inner) => self.is_identity(inner),
        }
    }

    fn decode_data_expr(&self, ty: &TypeRef, name: &str, depth: usize) -> String {
        let src = if ty.required() {
            format!("data[{name:?}]")
        } else {
            format!("data.get({name:?})")
        };
        if self.is_identity(ty) {
            return src;
        }
        self.convert_from(ty, &src, depth)
    }

    fn convert_from(&self, ty: &TypeRef, src: &str, depth: usize) -> String {
        match ty {
            TypeRef::NonNull(inner) => self.convert_from_base(inner, src, depth),
            nullable => format!(
                "({} if {src} is not None else None)",
                self.convert_from_base(nullable, src, depth)
            ),
        }
    }

    fn convert_from_base(&self, ty: &TypeRef, src: &str, depth: usize) -> String {
        match ty {
            TypeRef::Named(name) => match self.model.named_kind(name) {
                NamedKind::Composite => {
                    if self.polymorphic.contains(name) {
                        format!("{}({src})", self.poly_helpers[name])
                    } else {
                        format!("{}.from_json({src})", self.type_name(name))
                    }
                }
                _ => src.to_string(),
            },
            TypeRef::List(inner) => {
                let item = format!("item{depth}");
                if self.is_identity(inner) {
                    format!("list({src})")
                } else {
                    format!(
                        "[{} for {item} in {src}]",
                        self.convert_from(inner, &item, depth + 1)
                    )
                }
            }
            TypeRef::NonNull(inner) => self.convert_from_base(inner, src, depth),
        }
    }

    fn to_input_expr(&self, ty: &TypeRef, src: &str, depth: usize) -> String {
        if self.is_identity(ty) {
            return src.to_string();
        }
        match ty {
            TypeRef::NonNull(inner) => self.to_input_base(inner, src, depth),
            nullable => format!(
                "({} if {src} is not None else None)",
                self.to_input_base(nullable, src, depth)
            ),
        }
    }

    fn to_input_base(&self, ty: &TypeRef, src: &str, depth: usize) -> String {
        match ty {
            TypeRef::Named(name) => match self.model.named_kind(name) {
                NamedKind::InputObject => format!("{src}.to_json()"),
                _ => src.to_string(),
            },
            TypeRef::List(inner) => {
                let item = format!("item{depth}");
                format!(
                    "[{} for {item} in {src}]",
                    self.to_input_expr(inner, &item, depth + 1)
                )
            }
            TypeRef::NonNull(inner) => self.to_input_base(inner, src, depth),
        }
    }
}

fn document_const(op: &Operation, name: &str) -> String {
    let kind = match op.kind {
        OpKind::Query => "QUERY",
        OpKind::Mutation => "MUTATION",
        OpKind::Subscription => "SUBSCRIPTION",
    };
    format!("_{kind}_{}", name.to_uppercase())
}

fn field_name(name: &str) -> String {
    py_ident(&snake(name))
}

fn py_multiline_string(s: &str) -> String {
    if !s.contains("\"\"\"") && !s.ends_with('"') && !s.contains('\\') {
        format!("\"\"\"{s}\"\"\"")
    } else {
        let escaped = s.replace('\\', "\\\\").replace("\"\"\"", "\\\"\\\"\\\"");
        if escaped.ends_with('"') {
            format!("\"\"\"{escaped}\\\"\"\"\"")
        } else {
            format!("\"\"\"{escaped}\"\"\"")
        }
    }
}
