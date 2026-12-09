//! The TypeScript GraphQL backend: a module of types for the compiled
//! operations, a `Client` with settings of its own whose methods execute the
//! named operations (plus a raw `execute` escape hatch), and top-level
//! convenience functions calling with a default client.

use std::collections::{HashMap, HashSet};

use crate::emit::typescript as ts;
use crate::emit::{CodeWriter, NamePool, camel, pascal, ts_ident, ts_key, write_ts_doc};
use crate::{Context, Error, GeneratedFile};

use super::model::{
    ArgDef, BuiltinScalar, Model, NamedKind, OpKind, Operation, OutputShape, SelField, TypeRef,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let mut types = NamePool::new();
        types.reserve("Client");
        let g = TsGen::new(model, &mut types, Shell::Module);
        let mut values =
            ts::value_pool(g.doc_consts.iter().chain(&g.sub_consts).map(String::as_str));
        values.reserve("graphqlPath");
        values.reserve("execute");
        values.reserve("subscribe");
        // The enums are objects too.
        for e in &model.enums {
            values.reserve(g.type_name(&e.name));
        }
        let ops: Vec<ModuleOp<'_>> = model
            .operations
            .iter()
            .zip(&g.doc_consts)
            .chain(model.subscriptions.iter().zip(&g.sub_consts))
            .map(|(op, doc_const)| ModuleOp::new(&g, op, doc_const, &mut types, &mut values))
            .collect();

        let mut w = CodeWriter::new("  ");
        header(&mut w, model, cx);
        w.blank();
        ts::write_service(&mut w, cx);
        w.line("/** The path the service mounts its GraphQL API on. */");
        w.line(format!("const graphqlPath = {:?};", model.path));
        w.blank();
        ts::write_client_open(
            &mut w,
            &format!("the {} service's GraphQL API", cx.service_name),
        );
        write_client_execute(&mut w);
        write_client_subscribe(&mut w);
        for op in &ops {
            op.write_method(&mut w);
        }
        w.close("}");
        w.blank();
        let fns: Vec<ts::Operation> = ops.iter().map(|op| op.op.clone()).collect();
        ts::write_module_functions(&mut w, &fns);
        write_module_execute(&mut w);
        write_module_subscribe(&mut w);
        for op in &ops {
            op.write_options(&g, &mut w);
        }
        g.documents(&mut w);
        g.enums(&mut w);
        g.output_types(&mut w);
        g.input_types(&mut w);
        Ok(vec![GeneratedFile {
            path: cx.ts_path(),
            contents: w.finish().trim_end().to_string() + "\n",
        }])
    }
}

fn write_client_execute(w: &mut CodeWriter) {
    w.blank();
    write_ts_doc(
        w,
        "Executes a raw GraphQL query or mutation document and returns its decoded `data` object.",
    );
    w.open("execute<T = Record<string, unknown>>(query: string, variables?: Record<string, unknown>, options?: clients.CallOptions): Promise<T> {");
    w.line("return service.graphqlData<T>(this.settings, options, graphqlPath, query, variables ?? {});");
    w.close("}");
}

fn write_client_subscribe(w: &mut CodeWriter) {
    w.blank();
    write_ts_doc(
        w,
        "Executes a raw GraphQL subscription over `graphql-transport-ws`, returning a stream of decoded `data` objects.",
    );
    w.open("subscribe<T = Record<string, unknown>>(query: string, variables?: Record<string, unknown>, options?: clients.CallOptions): Promise<clients.StreamIn<T>> {");
    w.line("return service.graphqlSubscribe<T>(this.settings, options, graphqlPath, query, variables ?? {});");
    w.close("}");
}

fn write_module_execute(w: &mut CodeWriter) {
    write_ts_doc(
        w,
        "Executes a raw GraphQL query or mutation document and returns its decoded `data` object.",
    );
    w.open("export function execute<T = Record<string, unknown>>(query: string, variables?: Record<string, unknown>, options?: clients.CallOptions): Promise<T> {");
    w.line("return defaultClient.execute<T>(query, variables, options);");
    w.close("}");
    w.blank();
}

fn write_module_subscribe(w: &mut CodeWriter) {
    write_ts_doc(
        w,
        "Executes a raw GraphQL subscription over `graphql-transport-ws`, returning a stream of decoded `data` objects.",
    );
    w.open("export function subscribe<T = Record<string, unknown>>(query: string, variables?: Record<string, unknown>, options?: clients.CallOptions): Promise<clients.StreamIn<T>> {");
    w.line("return defaultClient.subscribe<T>(query, variables, options);");
    w.close("}");
    w.blank();
}

/// One operation of the module: its method, function, and options type.
struct ModuleOp<'m> {
    model: &'m Operation,
    op: ts::Operation,
    doc_const: &'m str,
    /// Each variable's TS name, by its GraphQL name.
    names: HashMap<String, String>,
    /// The options' type, when the operation has optional variables.
    options_type: Option<String>,
    /// The operation's root result type.
    ret: String,
}

impl<'m> ModuleOp<'m> {
    fn new(
        g: &TsGen<'_>,
        op: &'m Operation,
        doc_const: &'m str,
        types: &mut NamePool,
        values: &mut NamePool,
    ) -> Self {
        let name = ts::unique_value(values, &ts_ident(&camel(&op.name)));
        let mut positional = NamePool::new();
        positional.reserve("options");
        let mut keys = NamePool::new();
        for setting in ts::CALL_OPTIONS {
            keys.reserve(setting);
        }
        let mut names = HashMap::new();
        let mut params = Vec::new();
        let mut args = Vec::new();
        let mut optional = false;
        for a in &op.args {
            if a.client_required() {
                let n = ts::param_name(&mut positional, &a.name);
                params.push(format!("{n}: {}", g.ts_type(&a.ty)));
                args.push(n.clone());
                names.insert(a.name.clone(), n);
            } else {
                optional = true;
                names.insert(a.name.clone(), ts::param_name(&mut keys, &a.name));
            }
        }
        let options_type = optional.then(|| types.unique(&format!("{}Options", pascal(&op.name))));
        params.push(format!(
            "options?: {}",
            options_type.as_deref().unwrap_or("clients.CallOptions")
        ));
        args.push("options".to_string());
        let ret = g.type_name(&op.result_type);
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
        let returns = if op.kind == OpKind::Subscription {
            format!("Promise<clients.StreamIn<{ret}>>")
        } else {
            format!("Promise<{ret}>")
        };
        ModuleOp {
            model: op,
            op: ts::Operation {
                name,
                doc: Some(doc),
                params,
                args,
                returns,
            },
            doc_const,
            names,
            options_type,
            ret,
        }
    }

    fn write_method(&self, w: &mut CodeWriter) {
        ts::write_method_open(w, &self.op);
        let vars: Vec<String> = self
            .model
            .args
            .iter()
            .map(|a| {
                let n = &self.names[&a.name];
                let value = if a.client_required() {
                    n.clone()
                } else {
                    format!("options?.{n}")
                };
                if *n == a.name && a.client_required() {
                    value
                } else {
                    format!("{}: {value}", ts_key(&a.name))
                }
            })
            .collect();
        let vars = if vars.is_empty() {
            "{}".to_string()
        } else {
            format!("{{ {} }}", vars.join(", "))
        };
        if self.model.kind == OpKind::Subscription {
            w.line(format!(
                "return service.graphqlSubscribe<{}>(this.settings, options, graphqlPath, {}, {vars});",
                self.ret, self.doc_const,
            ));
        } else {
            w.line(format!(
                "return service.graphqlData<{}>(this.settings, options, graphqlPath, {}, {vars});",
                self.ret, self.doc_const,
            ));
        }
        w.close("}");
    }

    fn write_options(&self, g: &TsGen<'_>, w: &mut CodeWriter) {
        let Some(options_type) = &self.options_type else {
            return;
        };
        w.line(format!(
            "/** The options of {{@link {}}}: its optional variables, and the call's settings. */",
            self.op.name
        ));
        w.open(format!(
            "export interface {options_type} extends clients.CallOptions {{"
        ));
        for a in self.model.args.iter().filter(|a| !a.client_required()) {
            if let Some(doc) = &a.doc {
                write_ts_doc(w, doc);
            }
            w.line(format!("{}?: {};", self.names[&a.name], g.ts_type(&a.ty)));
        }
        w.close("}");
        w.blank();
    }
}

/// The client shell the emitted operation methods target.
pub(crate) enum Shell {
    /// A service-to-service client module.
    Module,
    /// Methods of a Gateway Client namespace.
    Gateway {
        path: String,
        request_fn: String,
        /// Optional raw `execute` method name (e.g. `"execute"`).
        execute_method: Option<String>,
        /// Optional raw `subscribe` method name (e.g. `"subscribe"`).
        subscribe_method: Option<String>,
    },
}

fn header(w: &mut CodeWriter, model: &Model, cx: &Context<'_>) {
    let mut doc = format!(
        "Calls the {} service's GraphQL API: a function per operation, a raw\n\
         `execute` helper, and a `Client` to call with settings of its own.",
        cx.service_name
    );
    if !model.custom_scalars.is_empty() {
        let names: Vec<&str> = model
            .custom_scalars
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        doc.push_str(&format!(
            "\n\nCustom scalars ({}) are typed as unknown.",
            names.join(", ")
        ));
    }
    ts::write_module_header(w, cx, &doc);
}

pub(crate) struct TsGen<'m> {
    model: &'m Model,
    shell: Shell,
    /// Model type name → generated TS type name.
    type_names: HashMap<String, String>,
    /// Operation document const names, parallel to `model.operations`.
    pub(crate) doc_consts: Vec<String>,
    /// Subscription document const names, parallel to `model.subscriptions`.
    sub_consts: Vec<String>,
}

impl<'m> TsGen<'m> {
    pub(crate) fn new(model: &'m Model, pool: &mut NamePool, shell: Shell) -> Self {
        let mut type_names = HashMap::new();
        for e in &model.enums {
            type_names.insert(e.name.clone(), pool.unique(&ts::type_ident(&e.name)));
        }
        for ty in &model.output_types {
            type_names.insert(ty.name.clone(), pool.unique(&ts::type_ident(&ty.name)));
            if let OutputShape::Polymorphic { variants, .. } = &ty.shape {
                for v in variants {
                    type_names.insert(
                        v.struct_name.clone(),
                        pool.unique(&ts::type_ident(&v.struct_name)),
                    );
                }
            }
        }
        for i in &model.input_types {
            type_names.insert(i.name.clone(), pool.unique(&ts::type_ident(&i.name)));
        }
        let doc_consts = model
            .operations
            .iter()
            .map(|op| pool.unique(&format!("{}{}", op.kind.keyword(), pascal(&op.name))))
            .collect();
        let sub_consts = model
            .subscriptions
            .iter()
            .map(|op| pool.unique(&format!("{}{}", op.kind.keyword(), pascal(&op.name))))
            .collect();
        TsGen {
            model,
            shell,
            type_names,
            doc_consts,
            sub_consts,
        }
    }

    pub(crate) fn member_names(&self) -> impl Iterator<Item = String> + '_ {
        let mut helpers = Vec::new();
        if let Shell::Gateway {
            execute_method,
            subscribe_method,
            ..
        } = &self.shell
        {
            if let Some(m) = execute_method {
                helpers.push(m.clone());
            }
            if let Some(m) = subscribe_method {
                helpers.push(m.clone());
            }
        }
        helpers.into_iter().chain(
            self.model
                .operations
                .iter()
                .chain(self.model.subscriptions.iter().take(self.sub_consts.len()))
                .map(|op| ts_ident(&camel(&op.name))),
        )
    }

    pub(crate) fn write_methods(&self, w: &mut CodeWriter) {
        if let Shell::Gateway {
            path,
            request_fn,
            execute_method,
            subscribe_method,
        } = &self.shell
        {
            if let Some(exec) = execute_method {
                w.blank();
                write_ts_doc(
                    w,
                    "Executes a raw GraphQL query or mutation document and returns its decoded `data` object.",
                );
                w.open(format!(
                    "async {exec}<T = Record<string, unknown>>(query: string, variables?: Record<string, unknown>, options?: encore.CallOptions): Promise<T> {{"
                ));
                w.line(format!(
                    "return (await {request_fn}(this.core, {path:?}, query, variables ?? {{}}, options)) as T;"
                ));
                w.close("}");
            }
            if let Some(sub) = subscribe_method {
                w.blank();
                write_ts_doc(
                    w,
                    "Executes a raw GraphQL subscription over `graphql-transport-ws`, yielding each decoded `data` object.",
                );
                w.open(format!(
                    "async *{sub}<T = Record<string, unknown>>(query: string, variables?: Record<string, unknown>): AsyncIterable<T> {{"
                ));
                w.open(format!(
                    "for await (const data of this.core.graphqlSubscribe<T>({path:?}, {{"
                ));
                w.line("query,");
                w.line("variables: variables ?? {},");
                w.close("})) {");
                w.with_indent(|w| {
                    w.line("yield data;");
                });
                w.line("}");
                w.close("}");
            }
        }
        for (i, op) in self.model.operations.iter().enumerate() {
            w.blank();
            self.operation(w, op, &self.doc_consts[i]);
        }
        for (i, op) in self.model.subscriptions.iter().enumerate() {
            if i >= self.sub_consts.len() {
                break;
            }
            w.blank();
            self.subscription(w, op, &self.sub_consts[i]);
        }
    }

    pub(crate) fn type_name(&self, name: &str) -> String {
        self.type_names
            .get(name)
            .cloned()
            .unwrap_or_else(|| ts::type_ident(name))
    }

    fn open_operation(
        &self,
        w: &mut CodeWriter,
        op: &Operation,
        generator: bool,
    ) -> (String, String) {
        let method = ts_ident(&camel(&op.name));
        let required: Vec<_> = op.args.iter().filter(|a| a.client_required()).collect();
        let optional: Vec<_> = op.args.iter().filter(|a| !a.client_required()).collect();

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
        write_ts_doc(w, &doc);

        let mut used_params: HashSet<String> = HashSet::new();
        let mut params: Vec<String> = required
            .iter()
            .map(|a| {
                let name = ts_ident(&camel(&a.name));
                used_params.insert(name.clone());
                format!("{name}: {}", self.ts_type(&a.ty))
            })
            .collect();
        if !optional.is_empty() {
            let mut opts_name = "opts".to_string();
            while used_params.contains(&opts_name) {
                opts_name.push('_');
            }
            used_params.insert(opts_name.clone());
            let fields: Vec<String> = optional
                .iter()
                .map(|a| format!("{}?: {}", ts_key(&a.name), self.ts_type(&a.ty)))
                .collect();
            params.push(format!("{opts_name}?: {{ {} }}", fields.join("; ")));
        }
        let mut call_opts_name = "options".to_string();
        if !generator {
            while used_params.contains(&call_opts_name) {
                call_opts_name.push('_');
            }
            used_params.insert(call_opts_name.clone());
            params.push(format!("{call_opts_name}?: encore.CallOptions"));
        }
        let ret = self.type_name(&op.result_type);
        if generator {
            w.open(format!(
                "async *{method}({}): AsyncIterable<{ret}> {{",
                params.join(", ")
            ));
        } else {
            w.open(format!(
                "async {method}({}): Promise<{ret}> {{",
                params.join(", ")
            ));
        }
        let opts_param = if optional.is_empty() {
            "opts".to_string()
        } else {
            let mut name = "opts".to_string();
            while required.iter().any(|a| ts_ident(&camel(&a.name)) == name) {
                name.push('_');
            }
            name
        };
        self.write_variables(w, &required, &optional, &opts_param);
        (ret, call_opts_name)
    }

    fn write_variables(
        &self,
        w: &mut CodeWriter,
        required: &[&ArgDef],
        optional: &[&ArgDef],
        opts_param: &str,
    ) {
        if required.is_empty() {
            w.line("const variables: Record<string, unknown> = {};");
        } else {
            let entries: Vec<String> = required
                .iter()
                .map(|a| {
                    let param = ts_ident(&camel(&a.name));
                    if param == a.name {
                        param
                    } else {
                        format!("{}: {param}", ts_key(&a.name))
                    }
                })
                .collect();
            w.line(format!(
                "const variables: Record<string, unknown> = {{ {} }};",
                entries.join(", ")
            ));
        }
        for arg in optional {
            let access = ts::member_expr(opts_param, true, &arg.name);
            w.line(format!(
                "if ({access} !== undefined) variables[{:?}] = {access};",
                arg.name
            ));
        }
    }

    fn operation(&self, w: &mut CodeWriter, op: &Operation, doc_const: &str) {
        let (ret, call_opts) = self.open_operation(w, op, false);
        let request_expr = match &self.shell {
            Shell::Module => unreachable!("the module's operations are its generator's"),
            Shell::Gateway {
                path, request_fn, ..
            } => {
                format!("{request_fn}(this.core, {path:?}, {doc_const}, variables, {call_opts})")
            }
        };
        w.line(format!("return (await {request_expr}) as {ret};"));
        w.close("}");
    }

    fn subscription(&self, w: &mut CodeWriter, op: &Operation, doc_const: &str) {
        let Shell::Gateway { path, .. } = &self.shell else {
            unreachable!("subscriptions are emitted only in the gateway shell");
        };
        let (ret, _) = self.open_operation(w, op, true);
        w.open(format!(
            "for await (const data of this.core.graphqlSubscribe<{ret}>({path:?}, {{"
        ));
        w.line(format!("query: {doc_const},"));
        w.line("variables,");
        w.close("})) {");
        w.with_indent(|w| {
            w.line("yield data;");
        });
        w.line("}");
        w.close("}");
    }

    pub(crate) fn documents(&self, w: &mut CodeWriter) {
        if self.model.operations.is_empty() && self.sub_consts.is_empty() {
            return;
        }
        w.line("// Operation documents.");
        for (i, op) in self.model.operations.iter().enumerate() {
            w.line(format!(
                "const {} = {};",
                self.doc_consts[i],
                ts_template_literal(&op.document)
            ));
        }
        for (i, op) in self.model.subscriptions.iter().enumerate() {
            if i >= self.sub_consts.len() {
                break;
            }
            w.line(format!(
                "const {} = {};",
                self.sub_consts[i],
                ts_template_literal(&op.document)
            ));
        }
        w.blank();
    }

    pub(crate) fn enums(&self, w: &mut CodeWriter) {
        for e in &self.model.enums {
            let name = self.type_name(&e.name);
            if let Some(doc) = &e.doc {
                write_ts_doc(w, doc);
            } else {
                w.line(format!("/** Mirrors the {} GraphQL enum. */", e.name));
            }
            let mut keys = NamePool::new();
            let entries: Vec<ts::ConstEnumEntry> = e
                .values
                .iter()
                .map(|v| ts::ConstEnumEntry {
                    key: keys.unique(&pascal(&v.name)),
                    value: format!("{:?}", v.name),
                    doc: v.doc.clone(),
                })
                .collect();
            ts::write_const_enum(w, &name, &entries);
            w.blank();
        }
    }

    pub(crate) fn output_types(&self, w: &mut CodeWriter) {
        for ty in &self.model.output_types {
            let name = self.type_name(&ty.name);
            match &ty.shape {
                OutputShape::Object { fields } => {
                    self.emit_interface(w, &name, ty.doc.as_deref(), None, fields);
                }
                OutputShape::Polymorphic {
                    base_fields,
                    variants,
                } => {
                    if variants.is_empty() {
                        self.emit_interface(
                            w,
                            &name,
                            ty.doc.as_deref(),
                            Some("string"),
                            base_fields,
                        );
                        continue;
                    }
                    let mut union_members = Vec::with_capacity(variants.len());
                    for v in variants {
                        let vname = self.type_name(&v.struct_name);
                        let tn = format!("{:?}", v.type_name);
                        self.emit_interface(
                            w,
                            &vname,
                            Some(&format!(
                                "Selected fields for GraphQL type {}.",
                                v.type_name
                            )),
                            Some(&tn),
                            &v.fields,
                        );
                        union_members.push(vname);
                    }
                    if let Some(doc) = &ty.doc {
                        write_ts_doc(w, doc);
                    }
                    w.line(format!(
                        "export type {name} = {};",
                        union_members.join(" | ")
                    ));
                    w.blank();
                }
            }
        }
    }

    fn emit_interface(
        &self,
        w: &mut CodeWriter,
        name: &str,
        doc: Option<&str>,
        typename: Option<&str>,
        fields: &[SelField],
    ) {
        if let Some(doc) = doc {
            write_ts_doc(w, doc);
        }
        w.open(format!("export interface {name} {{"));
        if let Some(tn) = typename {
            w.line(format!("__typename: {tn};"));
        }
        for f in fields {
            if let Some(doc) = &f.doc {
                write_ts_doc(w, doc);
            }
            let opt = if f.conditional { "?" } else { "" };
            w.line(format!(
                "{}{opt}: {};",
                ts_key(&f.name),
                self.ts_type(&f.ty)
            ));
        }
        w.close("}");
        w.blank();
    }

    pub(crate) fn input_types(&self, w: &mut CodeWriter) {
        for ty in &self.model.input_types {
            let name = self.type_name(&ty.name);
            match &ty.doc {
                Some(doc) => write_ts_doc(w, doc),
                None => w.line(format!(
                    "/** Mirrors the {} GraphQL input type. */",
                    ty.name
                )),
            }
            w.open(format!("export interface {name} {{"));
            for f in &ty.fields {
                if let Some(doc) = &f.doc {
                    write_ts_doc(w, doc);
                }
                if f.client_required() {
                    w.line(format!("{}: {};", ts_key(&f.name), self.ts_type(&f.ty)));
                } else {
                    w.line(format!("{}?: {};", ts_key(&f.name), self.ts_type(&f.ty)));
                }
            }
            w.close("}");
            w.blank();
        }
    }

    pub(crate) fn ts_type(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::NonNull(inner) => self.base_type(inner),
            nullable => format!("{} | null", self.base_type(nullable)),
        }
    }

    pub(crate) fn base_type(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::Named(name) => match self.model.named_kind(name) {
                NamedKind::BuiltinScalar(BuiltinScalar::Int)
                | NamedKind::BuiltinScalar(BuiltinScalar::Float) => "number".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::String)
                | NamedKind::BuiltinScalar(BuiltinScalar::Id) => "string".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Boolean) => "boolean".to_string(),
                NamedKind::CustomScalar => "unknown".to_string(),
                NamedKind::Composite | NamedKind::Enum | NamedKind::InputObject => {
                    self.type_name(name)
                }
            },
            TypeRef::List(inner) => ts::array_of(&self.ts_type(inner)),
            TypeRef::NonNull(inner) => self.base_type(inner),
        }
    }
}

fn ts_template_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('`');
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            other => out.push(other),
        }
    }
    out.push('`');
    out
}
