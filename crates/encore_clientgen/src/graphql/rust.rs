//! The Rust GraphQL backend: serde types for each compiled operation's exact
//! selection set, one call builder per named operation, and a raw `execute`
//! escape hatch — all sent through `encore::clients::generated::http::graphql_data`.

use std::collections::HashMap;

use crate::emit::rust::{
    CALLING_DOC, CLIENT_METHODS, CLIENTS, CallField, CallType, GENERATED, RESERVED_TYPES,
    RESERVED_VALUES, SERDE, SERDE_JSON, call_field_names, call_op, call_type_name, type_ident,
    value_ident, write_call, write_client, write_derive, write_file_header, write_service,
    write_string_enum,
};
use crate::emit::{CodeWriter, NamePool, scream, write_rust_doc};
use crate::{Context, Error, GeneratedFile};

use super::model::{
    BuiltinScalar, InputField, Model, NamedKind, OpKind, Operation, OutputShape, SelField, TypeRef,
};

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(&self, model: &Model, cx: &Context<'_>) -> Result<Vec<GeneratedFile>, Error> {
        let g = Gen::new(model);
        let mut w = CodeWriter::new("    ");
        g.header(&mut w, cx);
        g.documents(&mut w);
        g.enums(&mut w);
        g.output_types(&mut w);
        g.input_types(&mut w);
        write_service(&mut w, cx);
        let calls: Vec<OpCall> = model
            .operations
            .iter()
            .chain(&model.subscriptions)
            .map(|op| g.op_call(op))
            .collect();
        let client_ops: Vec<_> = calls
            .iter()
            .map(|c| call_op(&c.call_type(), Some(c.doc.clone())))
            .collect();
        write_client(&mut w, cx, &client_ops);
        g.write_execute(&mut w);
        g.write_subscribe(&mut w);
        for c in &calls {
            write_call(&mut w, &c.call_type());
        }
        Ok(vec![GeneratedFile {
            path: cx.rust_path(),
            contents: w.finish().trim_end().to_string() + "\n",
        }])
    }
}

struct Gen<'m> {
    model: &'m Model,
    /// Model type name → generated Rust type name.
    names: HashMap<String, String>,
    /// Operation name → generated call type name.
    call_names: HashMap<String, String>,
    /// Operation name → generated function and method name.
    fn_names: HashMap<String, String>,
    /// Operation name → generated document-const name.
    const_names: HashMap<String, String>,
}

struct OpCall {
    doc: String,
    name: String,
    function: String,
    fields: Vec<CallField>,
    output: String,
    send: Vec<String>,
}

impl OpCall {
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

impl<'m> Gen<'m> {
    fn new(model: &'m Model) -> Self {
        let mut types = NamePool::new();
        for reserved in RESERVED_TYPES.iter().chain(&["Execute", "Subscribe"]) {
            types.reserve(*reserved);
        }
        let mut names = HashMap::new();
        for ty in &model.output_types {
            names.insert(ty.name.clone(), types.unique(&type_ident(&ty.name)));
            if let OutputShape::Polymorphic { variants, .. } = &ty.shape {
                for v in variants {
                    names.insert(
                        v.struct_name.clone(),
                        types.unique(&type_ident(&v.struct_name)),
                    );
                }
            }
        }
        for name in model
            .input_types
            .iter()
            .map(|t| &t.name)
            .chain(model.enums.iter().map(|e| &e.name))
        {
            names.insert(name.clone(), types.unique(&type_ident(name)));
        }

        let mut fns = NamePool::new();
        for reserved in CLIENT_METHODS.iter().chain(&["execute", "subscribe"]) {
            fns.reserve(*reserved);
        }
        let mut consts = NamePool::new();
        for reserved in RESERVED_VALUES.iter().chain(&["GRAPHQL_PATH"]) {
            consts.reserve(*reserved);
        }
        let mut call_names = HashMap::new();
        let mut fn_names = HashMap::new();
        let mut const_names = HashMap::new();
        for op in model.operations.iter().chain(&model.subscriptions) {
            fn_names.insert(op.name.clone(), fns.unique(&value_ident(&op.name)));
            call_names.insert(op.name.clone(), call_type_name(&mut types, &op.name));
            let kind = match op.kind {
                OpKind::Query => "QUERY",
                OpKind::Mutation => "MUTATION",
                OpKind::Subscription => "SUBSCRIPTION",
            };
            const_names.insert(
                op.name.clone(),
                consts.unique(&format!("{kind}_{}", scream(&op.name))),
            );
        }

        Gen {
            model,
            names,
            call_names,
            fn_names,
            const_names,
        }
    }

    fn header(&self, w: &mut CodeWriter, cx: &Context<'_>) {
        let mut doc = format!(
            "Calls the {} service's GraphQL API.\n\n{CALLING_DOC}",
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
                "\n\nCustom scalars ({}) are represented as `serde_json::Value`.",
                names.join(", ")
            ));
        }
        write_file_header(w, cx, &doc);
    }

    fn documents(&self, w: &mut CodeWriter) {
        w.line("/// The path the service mounts its GraphQL API on.");
        w.line(format!("const GRAPHQL_PATH: &str = {:?};", self.model.path));
        w.blank();
        let all_ops: Vec<&Operation> = self
            .model
            .operations
            .iter()
            .chain(&self.model.subscriptions)
            .collect();
        for op in &all_ops {
            w.line(format!(
                "/// The document of the {} `{}`.",
                op.kind.keyword(),
                op.name
            ));
            w.line(format!(
                "const {}: &str = {};",
                self.const_names[&op.name],
                rust_raw_string(&op.document)
            ));
        }
        if !all_ops.is_empty() {
            w.blank();
        }
    }

    fn enums(&self, w: &mut CodeWriter) {
        for e in &self.model.enums {
            let name = &self.names[&e.name];
            match &e.doc {
                Some(doc) => write_rust_doc(w, doc),
                None => w.line(format!("/// Mirrors the `{}` GraphQL enum.", e.name)),
            }
            let variants: Vec<(&str, Option<&str>)> = e
                .values
                .iter()
                .map(|v| (v.name.as_str(), v.doc.as_deref()))
                .collect();
            write_string_enum(w, name, &variants);
            w.blank();
        }
    }

    fn output_types(&self, w: &mut CodeWriter) {
        for ty in &self.model.output_types {
            let name = &self.names[&ty.name];
            match &ty.shape {
                OutputShape::Object { fields } => {
                    self.emit_struct(w, name, ty.doc.as_deref(), false, fields);
                }
                OutputShape::Polymorphic {
                    base_fields,
                    variants,
                } => {
                    if variants.is_empty() {
                        self.emit_struct(w, name, ty.doc.as_deref(), true, base_fields);
                        continue;
                    }
                    for v in variants {
                        let vname = &self.names[&v.struct_name];
                        self.emit_struct(
                            w,
                            vname,
                            Some(&format!(
                                "Selected fields for GraphQL type `{}`.",
                                v.type_name
                            )),
                            false,
                            &v.fields,
                        );
                    }
                    if let Some(doc) = &ty.doc {
                        write_rust_doc(w, doc);
                    } else {
                        w.line(format!("/// Polymorphic GraphQL selection `{name}`."));
                    }
                    write_derive(w, &["Debug", "Clone", "PartialEq"], false, true);
                    w.line("#[serde(tag = \"__typename\")]");
                    w.open(format!("pub enum {name} {{"));
                    let mut vpool = NamePool::new();
                    vpool.reserve("Unknown");
                    for v in variants {
                        let vident = vpool.unique(&type_ident(&v.type_name));
                        let vstruct = &self.names[&v.struct_name];
                        if vident != v.type_name {
                            w.line(format!("#[serde(rename = {:?})]", v.type_name));
                        }
                        w.line(format!("{vident}({vstruct}),"));
                    }
                    w.line("#[serde(other)]");
                    w.line("Unknown,");
                    w.close("}");
                    w.blank();
                }
            }
        }
    }

    fn emit_struct(
        &self,
        w: &mut CodeWriter,
        name: &str,
        doc: Option<&str>,
        with_typename: bool,
        fields: &[SelField],
    ) {
        match doc {
            Some(doc) => write_rust_doc(w, doc),
            None => w.line(format!("/// Selected GraphQL fields for `{name}`.")),
        }
        write_derive(w, &["Debug", "Clone", "PartialEq"], false, true);
        w.open(format!("pub struct {name} {{"));
        let mut fpool = NamePool::new();
        if with_typename {
            fpool.reserve("typename");
            w.line("#[serde(rename = \"__typename\")]");
            w.line("pub typename: String,");
        }
        for f in fields {
            if let Some(doc) = &f.doc {
                write_rust_doc(w, doc);
            }
            let field = if f.name == "__typename" {
                fpool.unique("typename")
            } else {
                fpool.unique(&value_ident(&f.name))
            };
            let mut attrs = Vec::new();
            if field.trim_start_matches("r#") != f.name {
                attrs.push(format!("rename = {:?}", f.name));
            }
            if !f.ty.required() {
                attrs.push("default".to_string());
            }
            if !attrs.is_empty() {
                w.line(format!("#[serde({})]", attrs.join(", ")));
            }
            w.line(format!("pub {field}: {},", self.rust_type(&f.ty)));
        }
        w.close("}");
        w.blank();
    }

    fn input_types(&self, w: &mut CodeWriter) {
        for ty in &self.model.input_types {
            let name = &self.names[&ty.name];
            match &ty.doc {
                Some(doc) => write_rust_doc(w, doc),
                None => w.line(format!("/// Mirrors the `{}` GraphQL input type.", ty.name)),
            }
            let all_optional = ty.fields.iter().all(|f| !f.client_required());
            if all_optional && !ty.fields.is_empty() {
                write_derive(w, &["Debug", "Clone", "PartialEq", "Default"], true, false);
            } else {
                write_derive(w, &["Debug", "Clone", "PartialEq"], true, false);
            }
            w.open(format!("pub struct {name} {{"));
            let mut fields = NamePool::new();
            for f in &ty.fields {
                if let Some(doc) = &f.doc {
                    write_rust_doc(w, doc);
                }
                let field = fields.unique(&value_ident(&f.name));
                let mut attrs = Vec::new();
                if field.trim_start_matches("r#") != f.name {
                    attrs.push(format!("rename = {:?}", f.name));
                }
                if !f.client_required() {
                    attrs.push("skip_serializing_if = \"Option::is_none\"".to_string());
                }
                if !attrs.is_empty() {
                    w.line(format!("#[serde({})]", attrs.join(", ")));
                }
                w.line(format!("pub {field}: {},", self.input_field_type(f)));
            }
            w.close("}");
            w.blank();
        }
    }

    fn write_execute(&self, w: &mut CodeWriter) {
        w.open("impl Client {");
        w.line("/// Executes a raw GraphQL document and decodes its `data` object into `T`.");
        w.open("pub fn execute<T>(&self, query: impl Into<String>) -> Execute<'_, T> {");
        w.open("Execute {");
        w.line("client: self,");
        w.line(format!("settings: {GENERATED}::Settings::new(),"));
        w.line("query: query.into(),");
        w.line(format!("variables: {GENERATED}::http::Variables::new(),"));
        w.line("_output: ::std::marker::PhantomData,");
        w.close("}");
        w.close("}");
        w.close("}");
        w.blank();

        w.line("/// Executes a raw GraphQL document with the default client and decodes its `data` object into `T`.");
        w.open("pub fn execute<T>(query: impl Into<String>) -> Execute<'static, T> {");
        w.line("DEFAULT.execute(query)");
        w.close("}");
        w.blank();

        w.line("/// A raw GraphQL call of [`execute`], which awaiting sends.");
        w.line("#[derive(Debug)]");
        w.line("#[must_use = \"a call is sent only when awaited\"]");
        w.open(format!(
            "pub struct Execute<'c, T = {SERDE_JSON}::Value> {{"
        ));
        w.line("client: &'c Client,");
        w.line(format!("settings: {GENERATED}::Settings,"));
        w.line("query: String,");
        w.line(format!("variables: {GENERATED}::http::Variables,"));
        w.line("_output: ::std::marker::PhantomData<fn() -> T>,");
        w.close("}");
        w.blank();

        w.open("impl<T> Execute<'_, T> {");
        w.line("/// Sets a single GraphQL variable.");
        w.open(format!(
            "pub fn variable(mut self, name: &str, value: &(impl {SERDE}::Serialize + ?Sized)) -> Self {{"
        ));
        w.line("self.variables = self.variables.set(name, value);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Merges a JSON object (or any struct serializing to one) into the GraphQL variables.");
        w.open(format!(
            "pub fn variables(mut self, variables: &(impl {SERDE}::Serialize + ?Sized)) -> Self {{"
        ));
        w.line("self.variables = self.variables.merge(variables);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Fails the call when it takes longer than `timeout`, in place of its");
        w.line("/// client's timeout.");
        w.open("pub fn timeout(mut self, timeout: ::std::time::Duration) -> Self {");
        w.line("self.settings = self.settings.timeout(timeout);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Lifts any timeout the client sets, for this call.");
        w.open("pub fn no_timeout(mut self) -> Self {");
        w.line("self.settings = self.settings.no_timeout();");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Sends a header with this call, over any of the same name the client");
        w.line("/// sets.");
        w.open(
            "pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {",
        );
        w.line("self.settings = self.settings.header(name, value);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Captures the response's HTTP status code, headers, and trailers into `info`.");
        w.open(format!(
            "pub fn response_info(mut self, info: &mut {CLIENTS}::ResponseInfo) -> Self {{"
        ));
        w.line("self.settings = self.settings.response_info(info);");
        w.line("self");
        w.close("}");
        w.close("}");
        w.blank();

        w.open(format!(
            "impl<'c, T: {SERDE}::de::DeserializeOwned + ::std::marker::Send + 'static> ::std::future::IntoFuture for Execute<'c, T> {{"
        ));
        w.line(format!(
            "type Output = ::std::result::Result<T, {CLIENTS}::CallError>;"
        ));
        w.line(
            "type IntoFuture = ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = Self::Output> + ::std::marker::Send + 'c>>;",
        );
        w.blank();
        w.open("fn into_future(self) -> Self::IntoFuture {");
        w.open(format!(
            "::std::boxed::Box::pin({GENERATED}::sent(async move {{"
        ));
        w.line(format!("{GENERATED}::http::graphql_data("));
        w.line("    &SERVICE,");
        w.line("    &self.client.settings,");
        w.line("    &self.settings,");
        w.line("    GRAPHQL_PATH,");
        w.line("    &self.query,");
        w.line("    self.variables,");
        w.line(")");
        w.line(".await");
        w.close("}))");
        w.close("}");
        w.close("}");
        w.blank();
    }

    fn write_subscribe(&self, w: &mut CodeWriter) {
        w.open("impl Client {");
        w.line("/// Executes a raw GraphQL subscription over `graphql-transport-ws`,");
        w.line("/// returning a stream of payloads decoded as `T`.");
        w.open("pub fn subscribe<T>(&self, query: impl Into<String>) -> Subscribe<'_, T> {");
        w.open("Subscribe {");
        w.line("client: self,");
        w.line(format!("settings: {GENERATED}::Settings::new(),"));
        w.line("query: query.into(),");
        w.line(format!("variables: {GENERATED}::http::Variables::new(),"));
        w.line("_output: ::std::marker::PhantomData,");
        w.close("}");
        w.close("}");
        w.close("}");
        w.blank();

        w.line("/// Executes a raw GraphQL subscription with the default client over");
        w.line("/// `graphql-transport-ws`, returning a stream of payloads decoded as `T`.");
        w.open("pub fn subscribe<T>(query: impl Into<String>) -> Subscribe<'static, T> {");
        w.line("DEFAULT.subscribe(query)");
        w.close("}");
        w.blank();

        w.line("/// A raw GraphQL subscription call of [`subscribe`], which awaiting connects.");
        w.line("#[derive(Debug)]");
        w.line("#[must_use = \"a call is sent only when awaited\"]");
        w.open(format!(
            "pub struct Subscribe<'c, T = {SERDE_JSON}::Value> {{"
        ));
        w.line("client: &'c Client,");
        w.line(format!("settings: {GENERATED}::Settings,"));
        w.line("query: String,");
        w.line(format!("variables: {GENERATED}::http::Variables,"));
        w.line("_output: ::std::marker::PhantomData<fn() -> T>,");
        w.close("}");
        w.blank();

        w.open("impl<T> Subscribe<'_, T> {");
        w.line("/// Sets a single GraphQL variable.");
        w.open(format!(
            "pub fn variable(mut self, name: &str, value: &(impl {SERDE}::Serialize + ?Sized)) -> Self {{"
        ));
        w.line("self.variables = self.variables.set(name, value);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Merges a JSON object (or any struct serializing to one) into the GraphQL variables.");
        w.open(format!(
            "pub fn variables(mut self, variables: &(impl {SERDE}::Serialize + ?Sized)) -> Self {{"
        ));
        w.line("self.variables = self.variables.merge(variables);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Fails connecting when it takes longer than `timeout`, in place of its");
        w.line("/// client's timeout.");
        w.open("pub fn timeout(mut self, timeout: ::std::time::Duration) -> Self {");
        w.line("self.settings = self.settings.timeout(timeout);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Lifts any timeout the client sets, for this call.");
        w.open("pub fn no_timeout(mut self) -> Self {");
        w.line("self.settings = self.settings.no_timeout();");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Sends a header with this call, over any of the same name the client");
        w.line("/// sets.");
        w.open(
            "pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {",
        );
        w.line("self.settings = self.settings.header(name, value);");
        w.line("self");
        w.close("}");
        w.blank();

        w.line("/// Captures the WebSocket handshake HTTP status code and headers into `info`.");
        w.open(format!(
            "pub fn response_info(mut self, info: &mut {CLIENTS}::ResponseInfo) -> Self {{"
        ));
        w.line("self.settings = self.settings.response_info(info);");
        w.line("self");
        w.close("}");
        w.close("}");
        w.blank();

        w.open(format!(
            "impl<'c, T: {SERDE}::de::DeserializeOwned + ::std::marker::Send + 'static> ::std::future::IntoFuture for Subscribe<'c, T> {{"
        ));
        w.line(format!(
            "type Output = ::std::result::Result<{CLIENTS}::GraphQlSubscription<T>, {CLIENTS}::CallError>;"
        ));
        w.line(
            "type IntoFuture = ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = Self::Output> + ::std::marker::Send + 'c>>;",
        );
        w.blank();
        w.open("fn into_future(self) -> Self::IntoFuture {");
        w.open(format!(
            "::std::boxed::Box::pin({GENERATED}::sent(async move {{"
        ));
        w.line(format!("{GENERATED}::graphql_ws::subscribe("));
        w.line("    &SERVICE,");
        w.line("    &self.client.settings,");
        w.line("    &self.settings,");
        w.line("    GRAPHQL_PATH,");
        w.line("    &self.query,");
        w.line("    self.variables,");
        w.line(")");
        w.line(".await");
        w.close("}))");
        w.close("}");
        w.close("}");
        w.blank();
    }

    fn op_call(&self, op: &Operation) -> OpCall {
        let mut doc = String::new();
        if let Some(d) = &op.doc {
            doc.push_str(d.trim());
            doc.push_str("\n\n");
        }
        doc.push_str(&format!(
            "Executes the {} `{}` operation.",
            op.kind.keyword(),
            op.name
        ));
        let names = call_field_names(op.args.iter().map(|a| a.name.as_str()));
        let fields: Vec<CallField> = op
            .args
            .iter()
            .zip(&names)
            .map(|(arg, name)| {
                let required = arg.client_required();
                CallField {
                    name: name.clone(),
                    ty: if required {
                        self.rust_type(&arg.ty)
                    } else {
                        self.base_type(arg.ty.nullable_outer())
                    },
                    doc: arg.doc.clone(),
                    optional: !required,
                }
            })
            .collect();
        let mut send = vec![format!(
            "let variables = {GENERATED}::http::Variables::new()"
        )];
        for (arg, f) in op.args.iter().zip(&fields) {
            if f.optional {
                send.push(format!(
                    "    .set_some({:?}, self.{}.as_ref())",
                    arg.name, f.name
                ));
            } else {
                send.push(format!("    .set({:?}, &self.{})", arg.name, f.name));
            }
        }
        let last = send.last_mut().expect("the variables' line");
        last.push(';');
        let helper = if op.kind == OpKind::Subscription {
            format!("{GENERATED}::graphql_ws::subscribe(")
        } else {
            format!("{GENERATED}::http::graphql_data(")
        };
        send.push(helper);
        send.push("    &SERVICE,".to_string());
        send.push("    &self.client.settings,".to_string());
        send.push("    &self.settings,".to_string());
        send.push("    GRAPHQL_PATH,".to_string());
        send.push(format!("    {},", self.const_names[&op.name]));
        send.push("    variables,".to_string());
        send.push(")".to_string());
        send.push(".await".to_string());
        let result_ty = self.names[&op.result_type].clone();
        let output = if op.kind == OpKind::Subscription {
            format!("{CLIENTS}::GraphQlSubscription<{result_ty}>")
        } else {
            result_ty
        };
        OpCall {
            doc,
            name: self.call_names[&op.name].clone(),
            function: self.fn_names[&op.name].clone(),
            fields,
            output,
            send,
        }
    }

    fn rust_type(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::NonNull(inner) => self.base_type(inner),
            nullable => format!("Option<{}>", self.base_type(nullable)),
        }
    }

    fn base_type(&self, ty: &TypeRef) -> String {
        match ty {
            TypeRef::Named(name) => match self.model.named_kind(name) {
                NamedKind::BuiltinScalar(BuiltinScalar::Int) => "i32".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Float) => "f64".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::String)
                | NamedKind::BuiltinScalar(BuiltinScalar::Id) => "String".to_string(),
                NamedKind::BuiltinScalar(BuiltinScalar::Boolean) => "bool".to_string(),
                NamedKind::CustomScalar => format!("{SERDE_JSON}::Value"),
                NamedKind::Composite | NamedKind::Enum | NamedKind::InputObject => self
                    .names
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| type_ident(name)),
            },
            TypeRef::List(inner) => format!("Vec<{}>", self.rust_type(inner)),
            TypeRef::NonNull(inner) => self.base_type(inner),
        }
    }

    fn input_field_type(&self, f: &InputField) -> String {
        let bare_named = matches!(f.ty.nullable_outer(), TypeRef::Named(_));
        let base = if f.cyclic && bare_named {
            format!("Box<{}>", self.base_type(f.ty.nullable_outer()))
        } else {
            self.base_type(f.ty.nullable_outer())
        };
        if f.client_required() {
            base
        } else {
            format!("Option<{base}>")
        }
    }
}

fn rust_raw_string(s: &str) -> String {
    let mut hashes = 1usize;
    loop {
        let delim = format!("\"{}", "#".repeat(hashes));
        if !s.contains(&delim) {
            let h = "#".repeat(hashes);
            return format!("r{h}\"{s}\"{h}");
        }
        hashes += 1;
    }
}
