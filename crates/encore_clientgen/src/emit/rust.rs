//! Rust emission conventions shared by the backends: the file header, the
//! module's `Client` and its default, the calls `.await` sends, string
//! enums, and names. A client module is one `api` entry's: its operations
//! are functions of it, each returning a call, and the SDK's hidden
//! `encore::clients::generated` sends them, through a `static`
//! `encore::clients::ServiceClient`. Every path the code names outside the
//! module is absolute and through the SDK, so it compiles with only
//! `encore-dev`, whatever the module or the crate around it declares.

use super::{CodeWriter, NamePool, pascal, rust_ident, snake, write_rust_doc};
use crate::{Context, SpecKind};

/// The SDK module the generated code reaches its crates and helpers through.
pub(crate) const GENERATED: &str = "::encore::clients::generated";

/// The SDK module of the calls' errors and gRPC calls, as their users name
/// them.
pub(crate) const CLIENTS: &str = "::encore::clients";

/// The serde the generated types derive with.
pub(crate) const SERDE: &str = "::encore::clients::generated::serde";

/// The serde_json the generated code names `Value` and `Map` of.
pub(crate) const SERDE_JSON: &str = "::encore::clients::generated::serde_json";

/// Type names a module's own items take, and those of the prelude its
/// generated types name unqualified, which a spec's types must not shadow.
pub(crate) const RESERVED_TYPES: &[&str] = &["Client", "Option", "String", "Vec", "Box"];

/// The module's statics: the service it calls, and its default client.
pub(crate) const RESERVED_VALUES: &[&str] = &["SERVICE", "DEFAULT"];

/// The methods of a module's `Client` that are not operations.
pub(crate) const CLIENT_METHODS: &[&str] = &["new", "base_url", "timeout", "header"];

/// The methods of a call that are not its optional arguments.
pub(crate) const CALL_METHODS: &[&str] = &[
    "timeout",
    "no_timeout",
    "header",
    "response_info",
    "into_future",
];

/// The fields of a call that are not its arguments.
pub(crate) const CALL_FIELDS: &[&str] = &["client", "settings"];

/// A Rust type name for a spec-declared name: Pascal-cased first, then
/// keyword-escaped (the reverse order would let `pascal` strip a keyword
/// escape or mangle a raw identifier, e.g. `move` → `r#move` → `RMove`).
pub(crate) fn type_ident(name: &str) -> String {
    rust_ident(&pascal(name))
}

/// A function, method, field or module name for a spec-declared name.
pub(crate) fn value_ident(name: &str) -> String {
    rust_ident(&snake(name))
}

/// The name of an operation's call type: the operation's, Pascal-cased, or
/// with `Call` after it when a type of the spec's has that name already.
pub(crate) fn call_type_name(types: &mut NamePool, op_name: &str) -> String {
    let base = type_ident(op_name);
    if types.is_taken(&base) {
        types.unique(&format!("{base}Call"))
    } else {
        types.unique(&base)
    }
}

/// The module an `api` entry named `api_name` is, and its file's stem.
pub(crate) fn module_name(api_name: &str) -> String {
    value_ident(api_name)
}

/// The file a module named `ident` is in: `r#type` is in `type.rs`.
pub(crate) fn file_stem(ident: &str) -> &str {
    ident.trim_start_matches("r#")
}

/// The `encore_gen/mod.rs` of a service's crate, without its header.
pub(crate) fn write_gen_mod(w: &mut CodeWriter) {
    w.line("//! Generated service-to-service clients.");
    w.line("//!");
    w.line("//! Declare `mod encore_gen;` at the crate root to use them.");
    w.blank();
    w.line("// Generated code: the crate's lints and `cargo fmt` are not for it.");
    w.line("#![allow(warnings, unused, clippy::all, clippy::pedantic)]");
    w.blank();
    w.line("#[rustfmt::skip]");
    w.line("pub mod clients;");
}

/// The `encore_gen/clients/mod.rs` of a service's crate, without its
/// header: a module per service it calls, named as `packages` are.
pub(crate) fn write_clients_mod(w: &mut CodeWriter, packages: &[&str]) {
    let mut packages: Vec<&str> = packages.to_vec();
    packages.sort_unstable();
    packages.dedup();
    w.line("//! The clients of the services this one calls: a module per service.");
    w.blank();
    for package in packages {
        w.line(format!("pub mod {};", rust_ident(package)));
    }
}

/// The `mod.rs` of a service's clients: a module per `(api name, kind)`.
pub(crate) fn write_package_mod(
    w: &mut CodeWriter,
    cx: &Context<'_>,
    modules: &[(String, SpecKind)],
) {
    let mut modules: Vec<(String, SpecKind)> = modules
        .iter()
        .map(|(name, kind)| (module_name(name), *kind))
        .collect();
    modules.sort();
    w.line(format!("// {}", cx.header));
    w.blank();
    w.line(format!(
        "//! Generated clients for calling the {} service: a module per API.",
        cx.service_name
    ));
    w.blank();
    for (name, kind) in &modules {
        w.line(format!("/// The service's {} API.", kind.display_name()));
        w.line(format!("pub mod {name};"));
    }
}

/// The generated file's header: the DO-NOT-EDIT line, then the module doc
/// (`doc` may span multiple lines).
pub(crate) fn write_file_header(w: &mut CodeWriter, cx: &Context<'_>, doc: &str) {
    w.line(format!("// {}", cx.header));
    w.blank();
    for line in doc.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            w.line("//!");
        } else {
            w.line(format!("//! {line}"));
        }
    }
    w.blank();
}

/// The module doc's paragraph on calling, after its first line.
pub(crate) const CALLING_DOC: &str = "\
Each operation is a function of this module, calling the service with the
default client; a `Client` calls it with settings of its own. A call is
sent when it is awaited, and takes a timeout, headers, and a `response_info`
of its own first. A call that fails is an `encore::clients::CallError`.";

/// `#[derive(..)]` with `traits` and, as asked, serde's, through the SDK.
pub(crate) fn write_derive(w: &mut CodeWriter, traits: &[&str], ser: bool, de: bool) {
    let mut all: Vec<String> = traits.iter().map(|t| t.to_string()).collect();
    if ser {
        all.push(format!("{SERDE}::Serialize"));
    }
    if de {
        all.push(format!("{SERDE}::Deserialize"));
    }
    w.line(format!("#[derive({})]", all.join(", ")));
    if ser || de {
        w.line(format!("#[serde(crate = \"{SERDE}\")]"));
    }
}

/// The `static` of the SDK's client for the service, which every call is
/// sent through.
pub(crate) fn write_service(w: &mut CodeWriter, cx: &Context<'_>) {
    w.line("/// The service this module calls.");
    w.line(format!(
        "static SERVICE: ::encore::clients::ServiceClient = ::encore::clients::ServiceClient::new({:?});",
        cx.service_name
    ));
    w.blank();
}

/// An operation of a module's `Client`, and the module's function calling
/// it with the default client.
pub(crate) struct ClientOp {
    /// The method's and function's name.
    pub name: String,
    pub doc: Option<String>,
    /// `(name, type)` of each parameter after `&self`.
    pub params: Vec<(String, String)>,
    /// The call's type, with `{lt}` where its lifetime goes.
    pub ret: String,
    /// The method's body: the call, made from `self` and the parameters.
    pub body: Vec<String>,
}

/// The module's `Client`, holding settings only, with `ops` as its methods;
/// its default; and a function of the module per op, calling the default.
pub(crate) fn write_client(w: &mut CodeWriter, cx: &Context<'_>, ops: &[ClientOp]) {
    write_client_open(w, cx);
    for op in ops {
        w.blank();
        if let Some(doc) = &op.doc {
            write_rust_doc(w, doc);
        }
        let params: String = op
            .params
            .iter()
            .map(|(name, ty)| format!(", {name}: {ty}"))
            .collect();
        w.open(format!(
            "pub fn {}(&self{params}) -> {} {{",
            op.name,
            op.ret.replace("{lt}", "'_"),
        ));
        for line in &op.body {
            w.line(line);
        }
        w.close("}");
    }
    w.close("}");
    w.blank();
    write_default(w);
    for op in ops {
        w.blank();
        if let Some(doc) = &op.doc {
            write_rust_doc(w, doc);
        }
        let params: Vec<String> = op
            .params
            .iter()
            .map(|(name, ty)| format!("{name}: {ty}"))
            .collect();
        let args: Vec<&str> = op.params.iter().map(|(name, _)| name.as_str()).collect();
        w.open(format!(
            "pub fn {}({}) -> {} {{",
            op.name,
            params.join(", "),
            op.ret.replace("{lt}", "'static"),
        ));
        w.line(format!("DEFAULT.{}({})", op.name, args.join(", ")));
        w.close("}");
    }
    w.blank();
}

/// The module's `Client`, and its `impl` block, left open after its
/// settings' methods for the caller's.
pub(crate) fn write_client_open(w: &mut CodeWriter, cx: &Context<'_>) {
    w.line(format!(
        "/// Calls the {} service with settings of its own.",
        cx.service_name
    ));
    w.line("///");
    w.line("/// The module's functions call it with a default client, so make one only to");
    w.line("/// change a setting. It holds only its settings: its calls share the");
    w.line("/// connections the SDK keeps, so making one for a single call costs nothing.");
    w.line("#[derive(Debug, Clone, Default)]");
    w.open("pub struct Client {");
    w.line(format!("settings: {GENERATED}::Settings,"));
    w.close("}");
    w.blank();
    w.open("impl Client {");
    w.line("/// A client with the default settings.");
    w.line("#[must_use]");
    w.open("pub const fn new() -> Self {");
    w.open("Client {");
    w.line(format!("settings: {GENERATED}::Settings::new(),"));
    w.close("}");
    w.close("}");
    w.blank();
    w.line("/// Calls the service at `url` in place of the base URL Encore gives it, as a");
    w.line("/// mock server. Its calls carry the Request Context only to the origin the");
    w.line("/// app's services are reached at: a mock server's carry none.");
    w.line("#[must_use]");
    w.open("pub fn base_url(mut self, url: impl Into<String>) -> Self {");
    w.line("self.settings = self.settings.base_url(url);");
    w.line("self");
    w.close("}");
    w.blank();
    w.line("/// Fails a call that takes longer than `timeout`, unless it sets its own.");
    w.line("#[must_use]");
    w.open("pub fn timeout(mut self, timeout: ::std::time::Duration) -> Self {");
    w.line("self.settings = self.settings.timeout(timeout);");
    w.line("self");
    w.close("}");
    w.blank();
    w.line("/// Sends a header with every call, under those a call sets.");
    w.line("#[must_use]");
    w.open("pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {");
    w.line("self.settings = self.settings.header(name, value);");
    w.line("self");
    w.close("}");
}

/// The module's default client.
pub(crate) fn write_default(w: &mut CodeWriter) {
    w.line("/// The client the module's functions call with.");
    w.line("static DEFAULT: Client = Client::new();");
}

/// A parameter of an operation, as the call holds it.
pub(crate) struct CallField {
    /// Its name, as the parameter and the field.
    pub name: String,
    /// Its type as the call holds it: without `Option` for an optional one.
    pub ty: String,
    pub doc: Option<String>,
    /// Whether it is optional: a field of `Option<ty>`, set by a method.
    pub optional: bool,
}

impl CallField {
    /// The type a method or function takes it as: a `String` as anything
    /// that makes one.
    pub fn param_type(&self) -> String {
        if self.ty == "String" {
            "impl Into<String>".to_string()
        } else {
            self.ty.clone()
        }
    }

    /// The expression that makes the field from the parameter.
    pub fn init_expr(&self) -> String {
        if self.ty == "String" {
            format!("{}.into()", self.name)
        } else {
            self.name.clone()
        }
    }
}

/// An operation's call: the type its function returns, which holds its
/// arguments and settings, and `.await` sends.
pub(crate) struct CallType<'a> {
    /// The type's name.
    pub name: &'a str,
    /// The module function it is returned by, for its doc.
    pub function: &'a str,
    pub fields: &'a [CallField],
    /// What the call returns when it succeeds.
    pub output: &'a str,
    /// The lines of the async block that sends it, which has `self`; its
    /// value is the call's result.
    pub send: &'a [String],
}

/// The [`ClientOp`] of a call: its method takes the required fields, and
/// starts the optional ones unset.
pub(crate) fn call_op(call: &CallType<'_>, doc: Option<String>) -> ClientOp {
    let params = call
        .fields
        .iter()
        .filter(|f| !f.optional)
        .map(|f| (f.name.clone(), f.param_type()))
        .collect();
    let mut body = vec![format!("{} {{", call.name)];
    body.push("    client: self,".to_string());
    body.push(format!("    settings: {GENERATED}::Settings::new(),"));
    for f in call.fields {
        if f.optional {
            body.push(format!("    {}: None,", f.name));
        } else {
            let value = f.init_expr();
            if value == f.name {
                body.push(format!("    {},", f.name));
            } else {
                body.push(format!("    {}: {value},", f.name));
            }
        }
    }
    body.push("}".to_string());
    ClientOp {
        name: call.function.to_string(),
        doc,
        params,
        ret: format!("{}<{{lt}}>", call.name),
        body,
    }
}

/// Writes `call`'s type: its fields, a method per optional one, its
/// settings' methods, and its `IntoFuture`.
pub(crate) fn write_call(w: &mut CodeWriter, call: &CallType<'_>) {
    w.line(format!(
        "/// A call of [`{}`], which awaiting sends.",
        call.function
    ));
    w.line("#[derive(Debug)]");
    w.line("#[must_use = \"a call is sent only when awaited\"]");
    w.open(format!("pub struct {}<'c> {{", call.name));
    w.line("client: &'c Client,");
    w.line(format!("settings: {GENERATED}::Settings,"));
    for f in call.fields {
        if f.optional {
            w.line(format!("{}: Option<{}>,", f.name, f.ty));
        } else {
            w.line(format!("{}: {},", f.name, f.ty));
        }
    }
    w.close("}");
    w.blank();
    w.open(format!("impl {}<'_> {{", call.name));
    for f in call.fields.iter().filter(|f| f.optional) {
        if let Some(doc) = &f.doc {
            write_rust_doc(w, doc);
        } else {
            w.line(format!("/// Sets `{}`.", f.name.trim_start_matches("r#")));
        }
        w.open(format!(
            "pub fn {}(mut self, {}: {}) -> Self {{",
            f.name,
            f.name,
            f.param_type()
        ));
        w.line(format!("self.{} = Some({});", f.name, f.init_expr()));
        w.line("self");
        w.close("}");
        w.blank();
    }
    w.line("/// Fails the call when it takes longer than `timeout`, in place of its");
    w.line("/// client's timeout.");
    w.open("pub fn timeout(mut self, timeout: ::std::time::Duration) -> Self {");
    w.line("self.settings = self.settings.timeout(timeout);");
    w.line("self");
    w.close("}");
    w.blank();
    w.line("/// Sets the call no timeout, in place of its client's.");
    w.open("pub fn no_timeout(mut self) -> Self {");
    w.line("self.settings = self.settings.no_timeout();");
    w.line("self");
    w.close("}");
    w.blank();
    w.line("/// Sends a header, in place of one of the same name its client would send.");
    w.open("pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {");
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
        "impl<'c> ::std::future::IntoFuture for {}<'c> {{",
        call.name
    ));
    w.line(format!(
        "type Output = ::std::result::Result<{}, {CLIENTS}::CallError>;",
        call.output
    ));
    w.line(
        "type IntoFuture = ::std::pin::Pin<::std::boxed::Box<dyn ::std::future::Future<Output = Self::Output> + ::std::marker::Send + 'c>>;",
    );
    w.blank();
    w.line("/// Sends the call in the context `into_future` is called in, as awaiting");
    w.line("/// it does, so a call spawned still carries the context of the code that");
    w.line("/// made it.");
    w.open("fn into_future(self) -> Self::IntoFuture {");
    w.open(format!(
        "::std::boxed::Box::pin({GENERATED}::sent(async move {{"
    ));
    for line in call.send {
        w.line(line);
    }
    w.close("}))");
    w.close("}");
    w.close("}");
    w.blank();
}

/// Allocates the names of an operation's call: its fields, from `names`,
/// keyword-escaped and unique among themselves and the call's own fields
/// and methods.
pub(crate) fn call_field_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut pool = NamePool::new();
    for reserved in CALL_FIELDS.iter().chain(CALL_METHODS) {
        pool.reserve(*reserved);
    }
    names
        .into_iter()
        .map(|name| pool.unique(&value_ident(name)))
        .collect()
}

/// A closed string enum: unit variants with `#[serde(rename)]` to the wire
/// value, plus an `as_str()` accessor. Variant idents are deduped locally
/// (`light`/`LIGHT` both Pascal-case to `Light`).
pub(crate) fn write_string_enum(w: &mut CodeWriter, name: &str, variants: &[(&str, Option<&str>)]) {
    let mut pool = NamePool::new();
    let idents: Vec<String> = variants
        .iter()
        .map(|(wire, _)| pool.unique(&type_ident(wire)))
        .collect();

    write_derive(
        w,
        &["Debug", "Clone", "Copy", "PartialEq", "Eq", "Hash"],
        true,
        true,
    );
    w.open(format!("pub enum {name} {{"));
    for ((wire, doc), ident) in variants.iter().zip(&idents) {
        if let Some(doc) = doc {
            write_rust_doc(w, doc);
        }
        w.line(format!("#[serde(rename = {wire:?})]"));
        w.line(format!("{ident},"));
    }
    w.close("}");
    w.blank();
    w.open(format!("impl {name} {{"));
    w.line("/// The value as the service sends it.");
    w.line("#[must_use]");
    w.open("pub const fn as_str(self) -> &'static str {");
    w.open("match self {");
    for ((wire, _), ident) in variants.iter().zip(&idents) {
        w.line(format!("{name}::{ident} => {wire:?},"));
    }
    w.close("}");
    w.close("}");
    w.close("}");
}
