//! TypeScript emission conventions shared by the three spec backends: the
//! module header, the `Client` with settings over the SDK's client calls
//! and the module functions calling with a default one, const-object enums,
//! member access for wire names, and type-name composition.

use super::{CodeWriter, NamePool, camel, pascal, ts_ident, ts_key, write_ts_doc};
use crate::{Context, SpecKind};

/// The name of a service's module, or of an API's in it: camelCase, with a
/// trailing `_` on a reserved word, so `export * as <name>` can name it.
pub(crate) fn module_name(raw: &str) -> String {
    let name = ts_ident(&camel(raw));
    if name.is_empty() {
        "api_".to_string()
    } else {
        name
    }
}

/// The `index.ts` of the module holding `cx`'s service's clients: a
/// namespace per `(api name, kind)` of `modules`.
pub(crate) fn write_package_index(
    w: &mut CodeWriter,
    cx: &Context<'_>,
    modules: &[(String, SpecKind)],
) {
    let mut modules: Vec<String> = modules.iter().map(|(name, _)| module_name(name)).collect();
    modules.sort();
    w.line(format!("// {}", cx.header));
    w.line("/* eslint-disable */");
    w.blank();
    w.line(format!(
        "/** Generated clients for calling the {} service: a module per API. */",
        cx.service_name
    ));
    for module in modules {
        w.line(format!("export * as {module} from \"./{module}.js\";"));
    }
}

/// The body of `encore_gen/clients/index.ts`: a namespace per service
/// module of `packages`.
pub(crate) fn write_clients_index(w: &mut CodeWriter, packages: &[&str]) {
    let mut packages: Vec<&str> = packages.to_vec();
    packages.sort();
    packages.dedup();
    w.line("/* eslint-disable */");
    w.blank();
    w.line("/** Generated clients for calling the services this one lists in `clients`. */");
    for package in packages {
        w.line(format!(
            "export * as {package} from \"./{package}/index.js\";"
        ));
    }
}

/// A TypeScript type name for a spec-declared name: PascalCase first, then
/// keyword-escape. The reverse order would strip the escape underscore that
/// `ts_ident` appends to reserved words.
pub(crate) fn type_ident(name: &str) -> String {
    ts_ident(&pascal(name))
}

/// The settings a call takes in its trailing options object, besides the
/// operation's optional parameters, which take a trailing `_` when named
/// like one.
pub(crate) const CALL_OPTIONS: [&str; 4] = ["timeout", "headers", "signal", "responseInfo"];

/// The values a module declares besides its operations' functions and its
/// types: the SDK's import, the service, the `Client` class and the default
/// one.
pub(crate) const MODULE_VALUES: [&str; 4] = ["clients", "service", "Client", "defaultClient"];

/// The members of a module's `Client` besides its operations' methods.
pub(crate) const CLIENT_MEMBERS: [&str; 2] = ["constructor", "settings"];

/// The SDK module the generated clients import, as `clients`: an internal
/// one, which loads the runtime only when a call needs a service's base URL.
/// Callers take the errors and options from `@encore.dev/sdk/clients`.
pub(crate) const CLIENTS: &str = "@encore.dev/sdk/internal/clients/mod";

/// `base`, or `base` with as many trailing `_` as make it free in `pool`,
/// which then takes it: how a name like a reserved word or one of the
/// module's own is spelled, as in Python.
pub(crate) fn unique_value(pool: &mut NamePool, base: &str) -> String {
    let mut name = base.to_string();
    while pool.is_taken(&name) {
        name.push('_');
    }
    pool.reserve(name.clone());
    name
}

/// A pool of the module's value names, with [`MODULE_VALUES`] and `more`
/// taken.
pub(crate) fn value_pool<'a>(more: impl IntoIterator<Item = &'a str>) -> NamePool {
    let mut pool = NamePool::new();
    for name in MODULE_VALUES.iter().chain(CLIENT_MEMBERS.iter()) {
        pool.reserve(*name);
    }
    for name in more {
        pool.reserve(name);
    }
    pool
}

/// Writes the module header: the DO-NOT-EDIT line, the lint opt-out, the
/// module's doc (multi-line `doc`), and the import of the SDK's clients.
pub(crate) fn write_module_header(w: &mut CodeWriter, cx: &Context<'_>, doc: &str) {
    w.line(format!("// {}", cx.header));
    w.line("/* eslint-disable */");
    w.blank();
    write_ts_doc(w, doc.trim());
    w.line(format!("import * as clients from {CLIENTS:?};"));
}

/// Writes the service the module calls, looked up on its first call.
pub(crate) fn write_service(w: &mut CodeWriter, cx: &Context<'_>) {
    w.line(format!(
        "/** The {} service, looked up on the first call. */",
        cx.service_name
    ));
    w.line(format!(
        "const service = clients.service({:?});",
        cx.service_name
    ));
    w.blank();
}

/// Opens the module's `Client` class, called `what`, with its settings
/// field and constructor; the caller writes its methods and closes it.
pub(crate) fn write_client_open(w: &mut CodeWriter, what: &str) {
    write_ts_doc(
        w,
        &format!(
            "Calls {what} with settings of its own, as a base URL, a timeout\n\
             or headers for every call. The module's functions call with a default one.",
        ),
    );
    w.open("export class Client {");
    w.line("private readonly settings: clients.ClientOptions;");
    w.blank();
    w.open("constructor(options?: clients.ClientOptions) {");
    w.line("this.settings = { ...options };");
    w.close("}");
}

/// One operation, as a method of `Client` and a function of the module.
#[derive(Clone)]
pub(crate) struct Operation {
    /// The name of the method and of the function.
    pub name: String,
    pub doc: Option<String>,
    /// The parameters, declared (`id: string`), the options last.
    pub params: Vec<String>,
    /// The parameters' names, which the function passes on.
    pub args: Vec<String>,
    /// The type of what the call returns: `Promise<User>`, or
    /// `AsyncIterable<Product>` for a stream.
    pub returns: String,
}

/// Opens operation `op`'s method of `Client`; the caller writes its body
/// and closes it.
pub(crate) fn write_method_open(w: &mut CodeWriter, op: &Operation) {
    w.blank();
    if let Some(doc) = &op.doc {
        write_ts_doc(w, doc);
    }
    w.open(format!(
        "{}({}): {} {{",
        op.name,
        op.params.join(", "),
        op.returns
    ));
}

/// Writes the module's default client and a function per operation, calling
/// with it.
pub(crate) fn write_module_functions(w: &mut CodeWriter, ops: &[Operation]) {
    w.line("const defaultClient = new Client();");
    for op in ops {
        w.blank();
        if let Some(doc) = &op.doc {
            write_ts_doc(w, doc);
        }
        w.open(format!(
            "export function {}({}): {} {{",
            op.name,
            op.params.join(", "),
            op.returns
        ));
        w.line(format!(
            "return defaultClient.{}({});",
            op.name,
            op.args.join(", ")
        ));
        w.close("}");
    }
    w.blank();
}

/// A parameter's or option's name: camelCase, valid, and free in `pool`.
pub(crate) fn param_name(pool: &mut NamePool, raw: &str) -> String {
    let base = ts_ident(&camel(raw));
    let base = if base.is_empty() {
        "param".to_string()
    } else {
        base
    };
    unique_value(pool, &base)
}

/// One member of a const-object enum.
pub(crate) struct ConstEnumEntry {
    /// The object key, already valid (pass through [`ts_key`] if needed).
    pub key: String,
    /// The value literal, e.g. `"admin"` or `2`.
    pub value: String,
    pub doc: Option<String>,
}

/// Writes the const-object enum pattern:
/// `export const X = { ... } as const; export type X = (typeof X)[keyof typeof X];`
pub(crate) fn write_const_enum(w: &mut CodeWriter, name: &str, entries: &[ConstEnumEntry]) {
    w.open(format!("export const {name} = {{"));
    for e in entries {
        if let Some(doc) = &e.doc {
            write_ts_doc(w, doc);
        }
        w.line(format!("{}: {},", e.key, e.value));
    }
    w.close("} as const;");
    w.line(format!(
        "export type {name} = (typeof {name})[keyof typeof {name}];"
    ));
}

/// Property access for a wire name: `base.name` when it's a valid
/// identifier, `base["weird-name"]` otherwise (with `?.` when optional).
pub(crate) fn member_expr(base: &str, optional: bool, name: &str) -> String {
    let quoted = ts_key(name);
    match (quoted.starts_with('"'), optional) {
        (true, true) => format!("{base}?.[{quoted}]"),
        (true, false) => format!("{base}[{quoted}]"),
        (false, true) => format!("{base}?.{quoted}"),
        (false, false) => format!("{base}.{quoted}"),
    }
}

/// Wraps a TS type for use as an array element; compound types need parens
/// (`(A | B)[]`).
pub(crate) fn array_of(element: &str) -> String {
    if element.contains(' ') {
        format!("({element})[]")
    } else {
        format!("{element}[]")
    }
}
