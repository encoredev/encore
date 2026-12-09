//! The Python gRPC backend: connect-python (PyPI package `connectrpc`),
//! speaking the gRPC protocol over HTTP/2, with protobuf-py's messages.
//!
//! The messages are `protoc-gen-py`'s (encore_parser ADR 0019), run through
//! [`crate::plugin`] on every file of the spec's descriptor set but the
//! well-known types, which are protobuf-py's own (`protobuf.wkt`). Its
//! modules are the client's [shared](crate::GeneratedClient::shared) files,
//! under `protos/` in the consumer's `encore_gen`, as `protoc-gen-py` lays
//! them out (`protos/shop/v1/shop_pb.py`, with an `__init__.py` in every
//! directory): a consumer's clients have one copy of each, and one class
//! per message. They import each other relatively, so `protos` is a package
//! like any other, and no top-level name of the app's is taken; protobuf-py
//! has no global registry, so a file the app also generates for itself is
//! two files' types, not a conflict.
//!
//! The client's own module, in its service's package, imports the classes
//! it needs from them (`from ...protos.shop.v1.shop_pb import Item`), and
//! has the top-level messages and enums of every generated file, and those
//! of the well-known types its RPCs take and return, as its own: by their
//! Python names, as the stub map of each generated module gives them, or,
//! where two would be one name, with their package before it.
//!
//! The calls are made by `encore.internal.grpc`, over connectrpc's client:
//! its deadline, cancellation and errors as connectrpc has them, which the
//! SDK makes `CallError`s, over the HTTP/2 connections the SDK shares
//! (`encore.internal.clients.pyqwest_client`).
//!
//! Each gRPC service is an object of the module, calling the module's
//! default client, and an attribute of `AsyncClient`; each RPC is a method
//! of it: async for a unary or client stream RPC, returning an async
//! iterator for a server or bidi stream. Client and bidi streams take async
//! iterables.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use prost::Message as _;
use prost_reflect::{DescriptorPool, ServiceDescriptor};

use super::shared::{self, StreamKind, stream_kind};
use crate::emit::{self, CodeWriter};
use crate::plugin::{self, Plugin};
use crate::{Context, Error, GeneratedClient, GeneratedFile, SpecKind};

pub(crate) struct Generator;

/// The directory of the consumer's `encore_gen` that `protoc-gen-py`'s
/// modules are in.
const PROTOS: &str = "protos";

/// The `.proto` files protobuf-py 0.7 has as its own, in `protobuf.wkt`:
/// `protoc-gen-py` imports their types from there unless it is asked to
/// generate them, so it never is.
const WKT_FILES: &[&str] = &[
    "google/protobuf/any.proto",
    "google/protobuf/api.proto",
    "google/protobuf/c_sharp_features.proto",
    "google/protobuf/cpp_features.proto",
    "google/protobuf/cpp_file_options.proto",
    "google/protobuf/cpp_options.proto",
    "google/protobuf/descriptor.proto",
    "google/protobuf/duration.proto",
    "google/protobuf/empty.proto",
    "google/protobuf/field_mask.proto",
    "google/protobuf/go_features.proto",
    "google/protobuf/java_features.proto",
    "google/protobuf/json_enumvalue_options.proto",
    "google/protobuf/json_options.proto",
    "google/protobuf/source_context.proto",
    "google/protobuf/struct.proto",
    "google/protobuf/timestamp.proto",
    "google/protobuf/type.proto",
    "google/protobuf/wrappers.proto",
    "google/protobuf/compiler/plugin.proto",
];

/// The module-level names the generated module defines or imports, besides
/// [`emit::python::RESERVED`]: no message, enum or client may take them.
const MODULE_NAMES: &[&str] = &[
    "ConnectClient",
    "IdempotencyLevel",
    "MethodInfo",
    "Registry",
    "StreamType",
    "TYPE_CHECKING",
    "AsyncIterable",
    "AsyncIterator",
    "Mapping",
    "pyqwest",
    "_clients",
    "_default",
    "_default_client",
    "_grpc",
    "_registry",
    "_env",
];

impl super::Backend for Generator {
    fn generate(
        &self,
        model: &super::Model,
        cx: &Context<'_>,
    ) -> Result<Vec<GeneratedFile>, Error> {
        Ok(self.generate_client(model, cx)?.files)
    }

    fn generate_client(
        &self,
        model: &super::Model,
        cx: &Context<'_>,
    ) -> Result<GeneratedClient, Error> {
        let set = prost_types::FileDescriptorSet::decode(model.plugin_descriptor_set.as_slice())
            .map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
        let files: Vec<String> = set
            .file
            .iter()
            .map(|f| f.name().to_string())
            .filter(|name| !WKT_FILES.contains(&name.as_str()))
            .collect();
        let generated = plugin::run(
            cx.plugins,
            Plugin::Py,
            &plugin::Request {
                descriptor_set: &model.plugin_descriptor_set,
                files: &files,
                parameter: "",
            },
        )?;
        let modules = read_modules(&generated)?;
        for file in &files {
            if !modules.iter().any(|m| &m.proto == file) {
                return Err(Error::Plugin {
                    plugin: Plugin::Py,
                    message: format!("did not generate a module for {file}"),
                });
            }
        }
        let shared = generated
            .into_iter()
            .map(|f| GeneratedFile {
                path: format!("{PROTOS}/{}", f.path),
                contents: f.contents,
            })
            .collect();

        let pool = match model.services.first() {
            Some(svc) => svc.parent_pool().clone(),
            None => DescriptorPool::decode(model.descriptor_set.as_slice())
                .map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?,
        };
        let comments = Comments::new(&set);
        let mut names = emit::NamePool::new();
        for reserved in emit::python::RESERVED
            .iter()
            .chain(emit::python::CLIENT_MEMBERS)
            .chain(MODULE_NAMES)
        {
            names.reserve(*reserved);
        }
        let types = Types::new(&pool, &model.services, &modules, &mut names)?;
        let clients = client_names(&model.services, &mut names);

        let mut w = CodeWriter::new("    ");
        write_header(&mut w, cx, &types, &modules, &mut names);
        for (svc, client) in model.services.iter().zip(&clients) {
            write_service_client(&mut w, svc, client, &types, &comments);
        }
        write_async_client(&mut w, &model.services, &clients, cx);
        emit::python::write_default_client(&mut w);
        write_service_objects(&mut w, &model.services, &clients);

        Ok(GeneratedClient {
            files: vec![GeneratedFile {
                path: cx.python_path(),
                contents: w.finish(),
            }],
            shared,
        })
    }
}

/// One module `protoc-gen-py` generated for a `.proto` file.
struct Module {
    /// The file it is generated from: `shop/v1/shop.proto`.
    proto: String,
    /// Its dotted path under `protos`: `shop.v1.shop_pb`.
    path: String,
    /// The Python name of each message and enum it defines, by its name
    /// within the file's package (`Item`, `Item.Kind`), from its stub map.
    names: BTreeMap<String, String>,
}

/// The modules of `generated`, `protoc-gen-py`'s files (the `__init__.py`
/// of each directory aside).
fn read_modules(generated: &[GeneratedFile]) -> Result<Vec<Module>, Error> {
    let fail = |message: String| Error::Plugin {
        plugin: Plugin::Py,
        message,
    };
    let mut modules = Vec::new();
    for file in generated {
        let Some(stem) = file.path.strip_suffix(".py") else {
            continue;
        };
        let first = file.contents.lines().next().unwrap_or_default();
        let Some(proto) = first
            .strip_prefix("# Generated from ")
            .and_then(|rest| rest.strip_suffix(". DO NOT EDIT."))
        else {
            continue;
        };
        // The stub map of `_DESC = file_desc(...)`: `"Item.Kind": Item.Kind,`
        // a line each, in the last `{ ... },` of the call.
        let call = file
            .contents
            .split_once("\n_DESC = file_desc(\n")
            .map(|(_, call)| call)
            .ok_or_else(|| fail(format!("{} has no file_desc call", file.path)))?;
        let map = call
            .rsplit_once("    {\n")
            .map(|(_, map)| map)
            .and_then(|map| map.split_once("    },\n").map(|(map, _)| map))
            .ok_or_else(|| fail(format!("{} has no stub map", file.path)))?;
        let mut names = BTreeMap::new();
        for line in map.lines() {
            let entry = line
                .trim()
                .strip_suffix(',')
                .and_then(|l| l.strip_prefix('"'))
                .and_then(|l| l.split_once("\": "))
                .ok_or_else(|| fail(format!("{}'s stub map has {line:?}", file.path)))?;
            names.insert(entry.0.to_string(), entry.1.to_string());
        }
        modules.push(Module {
            proto: proto.to_string(),
            path: stem.replace('/', "."),
            names,
        });
    }
    Ok(modules)
}

/// Where the module the client is in reaches `protos` from: it is
/// `clients/<package>/<module>.py` in the consumer's `encore_gen`.
const TO_ROOT: &str = "...";

/// Where the module finds a message or enum.
struct Source {
    /// The module it is imported from: `...protos.shop.v1.shop_pb`.
    module: String,
    /// Its name there: `Item`, or `Item.Kind` for a nested one.
    py: String,
    /// The full name of the top-level type it is, or is in.
    top: String,
}

/// How the module names each message and enum its code uses.
struct Types {
    /// Where each is, by full name.
    sources: HashMap<String, Source>,
    /// The name the module gives each top-level one it has as its own.
    exported: BTreeMap<String, String>,
}

impl Types {
    fn new(
        pool: &DescriptorPool,
        services: &[ServiceDescriptor],
        modules: &[Module],
        names: &mut emit::NamePool,
    ) -> Result<Self, Error> {
        let qualify = |package: &str, rel: &str| {
            if package.is_empty() {
                rel.to_string()
            } else {
                format!("{package}.{rel}")
            }
        };
        let mut sources = HashMap::new();
        // The top-level types of every generated file, and those of the
        // well-known types the RPCs take and return (or are in).
        let mut tops: BTreeSet<String> = BTreeSet::new();
        for module in modules {
            let file = pool
                .get_file_by_name(&module.proto)
                .ok_or_else(|| Error::Plugin {
                    plugin: Plugin::Py,
                    message: format!("generated an unexpected module for {}", module.proto),
                })?;
            let package = file.package_name();
            for (rel, py) in &module.names {
                let top = rel.split('.').next().unwrap_or(rel);
                sources.insert(
                    qualify(package, rel),
                    Source {
                        module: format!("{TO_ROOT}{PROTOS}.{}", module.path),
                        py: py.clone(),
                        top: qualify(package, top),
                    },
                );
            }
            tops.extend(file.messages().map(|m| m.full_name().to_string()));
            tops.extend(file.enums().map(|e| e.full_name().to_string()));
        }
        for svc in services {
            for m in svc.methods() {
                for msg in [m.input(), m.output()] {
                    let full = msg.full_name().to_string();
                    let mut top = msg.clone();
                    while let Some(parent) = top.parent_message() {
                        top = parent;
                    }
                    if !sources.contains_key(&full) {
                        let file = msg.parent_file();
                        let module = wkt_module(file.name()).ok_or_else(|| Error::Plugin {
                            plugin: Plugin::Py,
                            message: format!("did not generate a class for {full}"),
                        })?;
                        let package = file.package_name();
                        for t in [&msg, &top] {
                            let rel = t
                                .full_name()
                                .strip_prefix(package)
                                .map_or(t.full_name(), |r| r.trim_start_matches('.'));
                            sources.insert(
                                t.full_name().to_string(),
                                Source {
                                    module: module.clone(),
                                    py: rel.to_string(),
                                    top: top.full_name().to_string(),
                                },
                            );
                        }
                    }
                    tops.insert(top.full_name().to_string());
                }
            }
        }

        // By their Python names, unless two are one, or one is the module's.
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for full in &tops {
            *counts.entry(sources[full].py.as_str()).or_default() += 1;
        }
        let mut exported = BTreeMap::new();
        for full in &tops {
            let name = &sources[full].py;
            let name = if counts[name.as_str()] > 1 || names.is_taken(name) {
                let package = full.rsplit_once('.').map_or("", |(p, _)| p);
                let prefix: String = package.split('.').map(emit::pascal).collect();
                format!("{prefix}{name}")
            } else {
                name.clone()
            };
            exported.insert(full.clone(), names.unique(&name));
        }
        Ok(Types { sources, exported })
    }

    /// The expression the module names a message or enum with: the name it
    /// has it under, or an attribute of its top-level ancestor's.
    fn name(&self, full: &str) -> String {
        let source = &self.sources[full];
        let top = &self.exported[&source.top];
        match source.py.split_once('.') {
            Some((_, rest)) => format!("{top}.{rest}"),
            None => top.clone(),
        }
    }
}

/// The module protobuf-py has the well-known types of `file` in, if it has.
fn wkt_module(file: &str) -> Option<String> {
    if !WKT_FILES.contains(&file) {
        return None;
    }
    let stem = file.strip_suffix(".proto")?;
    Some(format!("protobuf.wkt.{}_pb", stem.replace('/', ".")))
}

/// The leading comments of what the files of a descriptor set declare, from
/// their source info.
struct Comments {
    by_file: HashMap<String, HashMap<Vec<i32>, String>>,
}

impl Comments {
    fn new(set: &prost_types::FileDescriptorSet) -> Self {
        let by_file = set
            .file
            .iter()
            .map(|f| {
                let locations = f
                    .source_code_info
                    .iter()
                    .flat_map(|info| &info.location)
                    .filter_map(|l| Some((l.path.clone(), l.leading_comments.clone()?)))
                    .collect();
                (f.name().to_string(), locations)
            })
            .collect();
        Comments { by_file }
    }

    /// The comment of what is at `path` in `file`, a line each, without the
    /// space after `//`.
    fn get(&self, file: &str, path: &[i32]) -> Option<String> {
        let text = self.by_file.get(file)?.get(path)?;
        let lines: Vec<&str> = text
            .trim_end()
            .lines()
            .map(|l| l.strip_prefix(' ').unwrap_or(l).trim_end())
            .collect();
        let text = lines.join("\n");
        let text = text.trim_matches('\n');
        (!text.is_empty()).then(|| text.to_string())
    }
}

/// Writes the module's docstring and imports, and its registry.
fn write_header(
    w: &mut CodeWriter,
    cx: &Context<'_>,
    types: &Types,
    modules: &[Module],
    names: &mut emit::NamePool,
) {
    emit::python::write_file_header(
        w,
        cx,
        &format!(
            "Generated clients for calling the {} service over gRPC.\n\
             \n\
             Each gRPC service is an object of this module, calling the service with a\n\
             default client, and each RPC a method of it: async for a unary or client\n\
             stream RPC, returning an async iterator for a server or bidi stream; an\n\
             AsyncClient calls them with settings of its own. Every call also takes a\n\
             timeout, in seconds, headers of its own, and an optional response_info.\n\
             Calls speak the gRPC protocol\n\
             over HTTP/2, with binary protobuf, and are connectrpc's: the timeout is the\n\
             call's deadline, which the service is told and connectrpc applies to each\n\
             read; a call that fails raises encore.clients.CallError, with connectrpc's\n\
             code, CANCELED when the task making it was cancelled.\n\
             \n\
             Messages are protobuf-py's, which protoc-gen-py generates into the protos\n\
             package of encore_gen, a module per .proto file, that the service's clients\n\
             share. This module has the top-level messages and enums of the service's\n\
             .proto files as its own, and the well-known types its RPCs take and return.",
            cx.service_name
        ),
        emit::python::requires(SpecKind::Grpc),
    );
    w.line("from collections.abc import AsyncIterable, AsyncIterator, Mapping");
    w.line("from typing import TYPE_CHECKING, Any");
    w.blank();
    w.line("from connectrpc.client import ConnectClient");
    w.line("from connectrpc.method import IdempotencyLevel, MethodInfo, StreamType");
    w.line("from protobuf import Registry");
    // The well-known types it has, from protobuf-py's own modules.
    let mut imports: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (full, name) in &types.exported {
        let Source { module, py, .. } = &types.sources[full];
        let import = if py == name {
            py.clone()
        } else {
            format!("{py} as {name}")
        };
        imports.entry(module.as_str()).or_default().push(import);
    }
    for (module, names) in imports.iter().filter(|(m, _)| !m.starts_with('.')) {
        write_import(w, module, names);
    }
    w.blank();
    emit::python::write_sdk_imports(w);
    w.line("from encore.internal import grpc as _grpc");
    w.blank();
    // The generated modules, for the registry, and then the types it has
    // of each.
    let mut files = Vec::new();
    for module in modules {
        let (package, name) = module.path.rsplit_once('.').unwrap_or(("", &module.path));
        let alias = names.unique(&format!("_{}", module.path.replace('.', "_")));
        let from = if package.is_empty() {
            format!("{TO_ROOT}{PROTOS}")
        } else {
            format!("{TO_ROOT}{PROTOS}.{package}")
        };
        w.line(format!("from {from} import {name} as {alias}"));
        files.push(alias);
    }
    for (module, names) in imports.iter().filter(|(m, _)| m.starts_with('.')) {
        write_import(w, module, names);
    }
    w.blank();
    w.open("if TYPE_CHECKING:");
    w.line("import pyqwest");
    w.close("");
    w.line("# The types of the service's .proto files, which a status's details are");
    w.line("# decoded with.");
    w.open("_registry = Registry(");
    for alias in &files {
        w.line(format!("{alias}.desc(),"));
    }
    w.close(")");
    w.blank();
    w.blank();
}

/// Writes `from module import names`, a name a line once it would be longer
/// than a line.
fn write_import(w: &mut CodeWriter, module: &str, names: &[String]) {
    let line = format!("from {module} import {}", names.join(", "));
    if line.len() <= 88 {
        w.line(line);
        return;
    }
    w.open(format!("from {module} import ("));
    for name in names {
        w.line(format!("{name},"));
    }
    w.close(")");
}

/// The names of one gRPC service's client: its class, and the attribute
/// it is, of the module and of `AsyncClient`.
struct ClientNames {
    class: String,
    attr: String,
}

/// Unique client class and attribute names; cross-package simple-name
/// collisions get a PascalCased package prefix, and everything is allocated
/// through the pool shared with the message/enum names.
fn client_names(services: &[ServiceDescriptor], pool: &mut emit::NamePool) -> Vec<ClientNames> {
    let simple: Vec<String> = services
        .iter()
        .map(|s| emit::py_ident(&emit::pascal(s.name())))
        .collect();
    services
        .iter()
        .zip(&simple)
        .map(|(svc, name)| {
            let base = if simple.iter().filter(|n| *n == name).count() > 1 {
                let pkg: String = svc.package_name().split('.').map(emit::pascal).collect();
                format!("{pkg}{name}")
            } else {
                name.clone()
            };
            ClientNames {
                class: pool.unique(&format!("{base}Client")),
                attr: pool.unique(&emit::py_ident(&emit::snake(&base))),
            }
        })
        .collect()
}

/// Writes the module's object for each gRPC service, calling the module's
/// default client.
fn write_service_objects(
    w: &mut CodeWriter,
    services: &[ServiceDescriptor],
    clients: &[ClientNames],
) {
    for (svc, client) in services.iter().zip(clients) {
        w.line(format!("{} = {}()", client.attr, client.class));
        w.line(format!(
            "\"\"\"Calls {} with the module's default client.\"\"\"",
            svc.full_name()
        ));
    }
}

fn write_service_client(
    w: &mut CodeWriter,
    svc: &ServiceDescriptor,
    client: &ClientNames,
    types: &Types,
    comments: &Comments,
) {
    let file = svc.parent_file();
    w.open(format!("class {}:", client.class));
    let mut doc = String::new();
    if let Some(comment) = comments.get(file.name(), svc.path()) {
        doc.push_str(&comment);
        doc.push_str("\n\n");
    }
    doc.push_str(&format!(
        "Calls the {} gRPC service: this module's {}, or an AsyncClient's.",
        svc.full_name(),
        client.attr
    ));
    emit::write_py_doc(w, &doc);
    w.blank();
    w.open("def __init__(self, client: AsyncClient | None = None) -> None:");
    w.line("self._owner = client");
    w.close("");
    w.open("def _client(self) -> AsyncClient:");
    w.line("return self._owner if self._owner is not None else _default_client()");
    w.close("");

    // Two RPCs' names can be spelled alike once cased (`GetURL` and
    // `GetUrl`), so a service's methods are named apart.
    let mut methods = emit::NamePool::new();
    for m in svc.methods() {
        let method = methods.unique(&emit::py_ident(&emit::snake(m.name())));
        let req = types.name(m.input().full_name());
        let res = types.name(m.output().full_name());
        let idempotency = match shared::idempotency_level(&m) {
            1 => "NO_SIDE_EFFECTS",
            2 => "IDEMPOTENT",
            _ => "UNKNOWN",
        };
        let kind = stream_kind(&m);
        let (request_param, request_arg) = match kind {
            StreamKind::Unary | StreamKind::ServerStream => (format!("request: {req}"), "request"),
            StreamKind::ClientStream | StreamKind::BidiStream => {
                (format!("requests: AsyncIterable[{req}]"), "requests")
            }
        };
        let (def, returns, execute, stream_type, ret) = match kind {
            StreamKind::Unary => ("async def", res.clone(), "unary", "UNARY", "return await"),
            StreamKind::ClientStream => (
                "async def",
                res.clone(),
                "client_stream",
                "CLIENT_STREAM",
                "return await",
            ),
            StreamKind::ServerStream => (
                "def",
                format!("AsyncIterator[{res}]"),
                "server_stream",
                "SERVER_STREAM",
                "return",
            ),
            StreamKind::BidiStream => (
                "def",
                format!("AsyncIterator[{res}]"),
                "bidi_stream",
                "BIDI_STREAM",
                "return",
            ),
        };

        // A method takes only its request besides the call's options, so
        // nothing is named around them.
        w.open(format!("{def} {method}("));
        w.line("self,");
        w.line(format!("{request_param},"));
        w.line("*,");
        for option in emit::python::CALL_OPTION_PARAMS {
            w.line(format!("{option},"));
        }
        w.close(format!(") -> {returns}:"));
        w.with_indent(|w| {
            let mut doc = String::new();
            if let Some(comment) = comments.get(file.name(), m.path()) {
                doc.push_str(&comment);
                doc.push_str("\n\n");
            }
            doc.push_str(&format!("Calls {}.", m.full_name()));
            emit::write_py_doc(w, &doc);
            w.open(format!(
                "{ret} self._client()._call(timeout, headers, response_info).{execute}("
            ));
            w.open("MethodInfo(");
            w.line(format!("name={:?},", m.name()));
            w.line(format!("service_name={:?},", svc.full_name()));
            w.line(format!("input={req},"));
            w.line(format!("output={res},"));
            w.line(format!("idempotency_level=IdempotencyLevel.{idempotency},"));
            w.line(format!("stream_type=StreamType.{stream_type},"));
            w.close("),");
            w.line(format!("{request_arg},"));
            w.close(")");
        });
        w.blank();
    }
    // The last method's blank line plus the class dedent give PEP 8's
    // two blank lines before the next class.
    w.close("");
}

fn write_async_client(
    w: &mut CodeWriter,
    services: &[ServiceDescriptor],
    clients: &[ClientNames],
    cx: &Context<'_>,
) {
    w.open("class AsyncClient:");
    let mut doc = format!(
        "Calls the {} service's gRPC services with settings of its own.\n\
         \n\
         The module's objects call them with a default client, so make one only to\n\
         change a setting. It holds only its settings: its calls go through the\n\
         connections the SDK shares, so making one for a single call costs nothing.\n\
         \n\
         Attributes:",
        cx.service_name
    );
    for (svc, client) in services.iter().zip(clients) {
        doc.push_str(&format!(
            "\n    {}: Calls {}.",
            client.attr,
            svc.full_name()
        ));
    }
    emit::write_py_doc(w, &doc);
    w.blank();
    emit::python::write_client_init(
        w,
        "pyqwest.Client",
        "A pyqwest.Client to send the calls with, in place of the\n        \
         connections the SDK shares, which stays yours to close. It must\n        \
         speak HTTP/2, as gRPC does. Its calls carry no Request Context,\n        \
         unless its transport adds it.",
        |w| {
            w.line("self._connect: ConnectClient | None = None");
            for client in clients {
                w.line(format!("self.{} = {}(self)", client.attr, client.class));
            }
        },
    );
    emit::python::write_client_close(w, false);
    emit::python::write_client_base_url(w, cx);
    w.open("def _connect_client(self) -> ConnectClient:");
    w.line("self._check_open()");
    w.open("if self._connect is None:");
    w.line("self._connect = _grpc.connect_client(self._base(), self._http_client)");
    w.close("return self._connect");
    w.close("");
    // The client's timeout is applied per call, as each call's deadline.
    w.open("def _call(");
    w.line("self,");
    w.line("timeout: float | None | _clients.ClientDefault,");
    w.line("headers: Mapping[str, str] | None,");
    w.line("response_info: _clients.ResponseInfo | None = None,");
    w.close(") -> _grpc.Call:");
    w.with_indent(|w| {
        emit::write_py_doc(
            w,
            "A call's settings: its own timeout, headers, and response_info, over the client's.",
        );
        w.open("if isinstance(timeout, _clients.ClientDefault):");
        w.line("timeout = self._timeout");
        w.close("sent = {k.lower(): v for k, v in self._headers.items()}");
        w.open("if headers:");
        w.line("sent.update({k.lower(): v for k, v in headers.items()})");
        w.close("return _grpc.Call(self._connect_client, timeout, sent, _registry, response_info)");
    });
    w.blank();
    w.close("");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(path: &str, contents: &str) -> GeneratedFile {
        GeneratedFile {
            path: path.to_string(),
            contents: contents.to_string(),
        }
    }

    #[test]
    fn modules_are_read_from_what_protoc_gen_py_writes() {
        let shop = "# Generated from shop/v1/shop.proto. DO NOT EDIT.\n\
                    # Generated by protoc-gen-py v0.7.0 with parameter \"\".\n\
                    \n\
                    class None_(Message[_NoneFields]):\n    pass\n\
                    \n\
                    _DESC = file_desc(\n    b'...',\n    [\n        any_pb.desc(),\n    ],\n    {\n        \
                    \"None\": None_,\n        \"None.Kind\": None_.Kind,\n    },\n)\n";
        let modules = read_modules(&[
            module("__init__.py", "from __future__ import annotations\n"),
            module("shop/v1/shop_pb.py", shop),
        ])
        .unwrap();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].proto, "shop/v1/shop.proto");
        assert_eq!(modules[0].path, "shop.v1.shop_pb");
        assert_eq!(
            modules[0].names.iter().collect::<Vec<_>>(),
            [
                (&"None".to_string(), &"None_".to_string()),
                (&"None.Kind".to_string(), &"None_.Kind".to_string())
            ]
        );
    }

    #[test]
    fn well_known_types_are_protobuf_pys() {
        assert_eq!(
            wkt_module("google/protobuf/empty.proto").as_deref(),
            Some("protobuf.wkt.google.protobuf.empty_pb")
        );
        assert_eq!(
            wkt_module("google/protobuf/compiler/plugin.proto").as_deref(),
            Some("protobuf.wkt.google.protobuf.compiler.plugin_pb")
        );
        assert_eq!(wkt_module("google/type/money.proto"), None);
    }
}
