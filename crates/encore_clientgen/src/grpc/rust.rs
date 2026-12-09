//! The Rust gRPC backend: prost messages, and calls through the SDK's
//! `encore::clients::generated`, over the channel it keeps for the service.
//!
//! Rust has no Connect-RPC implementation, so messages are generated with
//! prost-build, run in-process against the already-compiled descriptor set
//! (no protoc involved), reaching prost through the SDK (`prost_path`). The
//! per-package outputs are assembled into one file as nested `pub mod`
//! blocks mirroring the proto package tree, which keeps the relative
//! `super::...` paths prost emits for cross-package references correct.
//! prost-build emits every message and enum of the descriptor set, so those
//! that only travel in an `Any` or a status's details are there too, each a
//! `prost::Name` with the type URL other languages give it. The empty
//! package's are at the module's root, so each of their names is reserved
//! there, and one named like the module's own items is an error.
//! Each message and enum the services use is re-exported at the module's
//! root, under the name the other languages give it: bare, unless that
//! clashes, across packages, with the module's own `Client` or with a type
//! of the empty package, when it takes its package (`CatalogV1Product`).
//!
//! A message keeps the fields its schema lacks, as a newer schema's, in a
//! field `unknown_fields`, and encodes them again: prost drops them, which
//! would make a message read, changed and sent back erase them. prost-build's
//! output is rewritten for it ([`keep_unknown_fields`]): see the SDK's
//! `clients::generated::protobuf` for how prost's derive is made to keep them.
//!
//! Each gRPC service is a module of its own, with a function per RPC calling
//! it with the default client, and a method of `Client` returning its
//! `Calls`, which has the same functions as methods.

use std::collections::BTreeMap;

use heck::{ToSnakeCase, ToUpperCamelCase};
use prost::Message;
use prost_reflect::{DescriptorPool, MessageDescriptor, MethodDescriptor, ServiceDescriptor};

use super::shared::{self, NameStyle, StreamKind, TypeUniverse, collect_types, stream_kind};
use crate::emit::rust::{
    CLIENT_METHODS, CLIENTS, GENERATED, RESERVED_TYPES, value_ident, write_client_open,
    write_default, write_file_header, write_service,
};
use crate::emit::{CodeWriter, NamePool};
use crate::{Context, Error, GeneratedFile};

/// The prost the messages derive with: the SDK's, but for its `Message`
/// trait, which the derive implements in place of prost's (see
/// [`keep_unknown_fields`]).
const PROST: &str = "::encore::clients::generated::protobuf";

/// The field a generated message keeps the fields its schema lacks in,
/// unless the message has a field of that name.
const UNKNOWN_FIELDS: &str = "unknown_fields";

/// The number prost's derive is given for [`UNKNOWN_FIELDS`], as a oneof's:
/// one of those reserved for protobuf's implementations, which no schema can
/// use.
const UNKNOWN_FIELDS_TAG: u32 = 19000;

/// The prost-types the well-known types are.
const PROST_TYPES: &str = "::encore::clients::generated::prost_types";

/// The well-known wrapper types and `Empty`, which prost maps to Rust's own
/// types, as prost-build does for prost-types.
const NATIVE_TYPES: &[(&str, &str)] = &[
    ("google.protobuf.BoolValue", "bool"),
    (
        "google.protobuf.BytesValue",
        "::encore::clients::generated::prost::alloc::vec::Vec<u8>",
    ),
    ("google.protobuf.DoubleValue", "f64"),
    ("google.protobuf.Empty", "()"),
    ("google.protobuf.FloatValue", "f32"),
    ("google.protobuf.Int32Value", "i32"),
    ("google.protobuf.Int64Value", "i64"),
    (
        "google.protobuf.StringValue",
        "::encore::clients::generated::prost::alloc::string::String",
    ),
    ("google.protobuf.UInt32Value", "u32"),
    ("google.protobuf.UInt64Value", "u64"),
];

pub(crate) struct Generator;

impl super::Backend for Generator {
    fn generate(
        &self,
        model: &super::Model,
        cx: &Context<'_>,
    ) -> Result<Vec<GeneratedFile>, Error> {
        let packages = prost_packages(&model.descriptor_set)?;
        let universe = collect_types(&model.services, false);
        let pool = DescriptorPool::decode(model.descriptor_set.as_slice())
            .map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
        let names = Names::assign(&pool, &universe, &packages, &model.services)?;

        let mut w = CodeWriter::new("    ");
        write_file_header(
            &mut w,
            cx,
            &format!(
                "Calls the {} service's gRPC API.\n\
                 \n\
                 Each gRPC service is a module of this one, with a function per RPC\n\
                 calling it with the default client; a `Client` calls them with settings\n\
                 of its own, through the method named after the service. A call is sent\n\
                 when it is awaited, and takes a timeout, sent as its deadline, and\n\
                 headers, sent as metadata, of its own first. A call that fails is an\n\
                 `encore::clients::CallError`. Calls speak gRPC over HTTP/2.\n\
                 \n\
                 The messages and enums the services use are at this module's root;\n\
                 prost's modules for their proto packages hold them too, with every\n\
                 other message of the protos, as those an `Any` holds. A message keeps\n\
                 the fields its schema lacks, as a newer one's, in `unknown_fields`, and\n\
                 sends them on: build one with `..Default::default()`.",
                cx.service_name
            ),
        );
        write_packages(&mut w, &packages);
        names.write_exports(&mut w);
        write_service(&mut w, cx);

        write_client_open(&mut w, cx);
        for (svc, module) in model.services.iter().zip(&names.services) {
            w.blank();
            w.line(format!(
                "/// The calls of the `{}` gRPC service, with this client's settings.",
                svc.full_name()
            ));
            w.open(format!("pub fn {module}(&self) -> {module}::Calls<'_> {{"));
            w.line(format!("{module}::Calls {{ client: self }}"));
            w.close("}");
        }
        w.close("}");
        w.blank();
        write_default(&mut w);
        for (svc, module) in model.services.iter().zip(&names.services) {
            w.blank();
            names.write_service_module(&mut w, svc, module);
        }

        Ok(vec![GeneratedFile {
            path: cx.rust_path(),
            contents: w.finish().trim_end().to_string() + "\n",
        }])
    }
}

/// prost-build's output for the descriptor set: the Rust of each proto
/// package, keyed by its segments, without services or the well-known
/// types, which are the SDK's prost-types.
fn prost_packages(descriptor_set: &[u8]) -> Result<BTreeMap<Vec<String>, String>, Error> {
    let fds = prost_types::FileDescriptorSet::decode(descriptor_set)
        .map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
    let tmp = tempfile::tempdir()?;
    let mut config = prost_build::Config::new();
    config.out_dir(tmp.path());
    config.prost_path(PROST);
    // prost-build maps the well-known types to the prost-types crate only
    // when it compiles none of them; mapped here instead, to the SDK's.
    config.compile_well_known_types();
    config.extern_path(".google.protobuf", PROST_TYPES);
    // `prost::Name` for each message, so it packs into an `Any` and an `Any`
    // unpacks into it, with the type URLs other languages use.
    config.enable_type_names();
    config.type_name_domain(["."], "type.googleapis.com");
    for (name, rust) in NATIVE_TYPES {
        config.extern_path(format!(".{name}"), *rust);
    }
    config
        .compile_fds(fds)
        .map_err(|e| Error::Codegen(format!("prost-build: {e}")))?;

    // One output file per proto package, named after it ("shop.v1.rs";
    // "_.rs" for the empty package).
    let mut packages: BTreeMap<Vec<String>, String> = BTreeMap::new();
    for entry in std::fs::read_dir(tmp.path())? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(package) = name.strip_suffix(".rs") else {
            continue;
        };
        if package == "google.protobuf" || package.starts_with("google.protobuf.") {
            continue;
        }
        let segments: Vec<String> = if package == "_" {
            Vec::new()
        } else {
            package.split('.').map(str::to_string).collect()
        };
        let contents = keep_unknown_fields(&std::fs::read_to_string(entry.path())?)?;
        packages.insert(segments, contents);
    }
    if packages.is_empty() {
        return Err(Error::Codegen(
            "prost-build produced no output for the descriptor set".into(),
        ));
    }
    Ok(packages)
}

/// prost-build's Rust for a package, its messages keeping the fields their
/// schema lacks: each gets a field for them, `unknown_fields`, and prost's
/// `Message` from the SDK's `message!`, which hands the fields the schema has
/// to the code prost's derive generates and keeps the others in it. The
/// derive implements the SDK's own `Message` trait, as `PROST` names the
/// SDK's prost, and takes the field for a oneof at a number no schema can use,
/// so its `Default`, `Debug`, `clear` and encoding cover it.
///
/// A message is no longer `Copy`, holding them, nor is a oneof holding a
/// message.
fn keep_unknown_fields(source: &str) -> Result<String, Error> {
    let mut file = syn::parse_file(source)
        .map_err(|e| Error::Codegen(format!("parsing prost-build's output: {e}")))?;
    rewrite_items(&mut file.items)?;
    Ok(prettyplease::unparse(&file))
}

fn rewrite_items(items: &mut Vec<syn::Item>) -> Result<(), Error> {
    let mut out = Vec::with_capacity(items.len());
    for mut item in items.drain(..) {
        let mut implementation = None;
        match &mut item {
            syn::Item::Struct(s) if derives(&s.attrs, "Message") => {
                implementation = Some(keep_unknown_fields_of(s)?);
            }
            syn::Item::Enum(e) if derives(&e.attrs, "Oneof") => {
                let holds_message = e.variants.iter().any(|v| {
                    v.attrs
                        .iter()
                        .any(|a| prost_args(a).iter().any(|m| m.path().is_ident("message")))
                });
                if holds_message {
                    drop_copy(&mut e.attrs);
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, items)) = &mut m.content {
                    rewrite_items(items)?;
                }
            }
            _ => {}
        }
        out.push(item);
        out.extend(implementation);
    }
    *items = out;
    Ok(())
}

/// Gives message `s` its field for unknown fields, and returns the item
/// implementing prost's `Message` for it.
fn keep_unknown_fields_of(s: &mut syn::ItemStruct) -> Result<syn::Item, Error> {
    drop_copy(&mut s.attrs);
    let syn::Fields::Named(fields) = &mut s.fields else {
        return Err(Error::Codegen(format!(
            "prost-build generated message {} without named fields",
            s.ident
        )));
    };
    let mut tags = Vec::new();
    let mut names = Vec::new();
    for field in &fields.named {
        if let Some(ident) = &field.ident {
            names.push(ident.to_string().trim_start_matches("r#").to_string());
        }
        for attr in &field.attrs {
            for meta in prost_args(attr) {
                let syn::Meta::NameValue(nv) = &meta else {
                    continue;
                };
                let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(value),
                    ..
                }) = &nv.value
                else {
                    continue;
                };
                if nv.path.is_ident("tag") || nv.path.is_ident("tags") {
                    for tag in value.value().split(',') {
                        let tag: u32 = tag.trim().parse().map_err(|e| {
                            Error::Codegen(format!("prost-build's tag {tag:?}: {e}"))
                        })?;
                        tags.push(tag);
                    }
                }
            }
        }
    }
    tags.sort_unstable();
    let mut unknown = UNKNOWN_FIELDS.to_string();
    while names.contains(&unknown) {
        unknown.push('_');
    }
    let prost: syn::Path = syn::parse_str(PROST).expect("PROST is a path");
    let unknown: syn::Ident = syn::parse_str(&unknown).expect("an identifier");
    let oneof = format!("{PROST}::UnknownFields");
    let tag = UNKNOWN_FIELDS_TAG.to_string();
    let holder: syn::FieldsNamed = syn::parse_quote!({
        /// The fields of the message its schema does not have, as they
        /// arrived: what a newer schema added, encoded again with the message.
        #[prost(oneof = #oneof, tags = #tag)]
        pub #unknown: ::core::option::Option<#prost::UnknownFields>,
    });
    fields.named.extend(holder.named);
    let ident = &s.ident;
    let tags = tags
        .iter()
        .map(|t| syn::parse_str::<syn::LitInt>(&t.to_string()).expect("a number"));
    Ok(syn::parse_quote!(#prost::message!(#ident, #unknown, [#(#tags),*]);))
}

/// Whether `attrs` derive `name`, by any path.
fn derives(attrs: &[syn::Attribute], name: &str) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("derive")
            && derive_paths(a).is_some_and(|paths| {
                paths
                    .iter()
                    .any(|p| p.segments.last().is_some_and(|s| s.ident == name))
            })
    })
}

fn derive_paths(
    attr: &syn::Attribute,
) -> Option<syn::punctuated::Punctuated<syn::Path, syn::Token![,]>> {
    attr.parse_args_with(syn::punctuated::Punctuated::parse_terminated)
        .ok()
}

/// Removes `Copy` from the derives in `attrs`.
fn drop_copy(attrs: &mut [syn::Attribute]) {
    for attr in attrs.iter_mut().filter(|a| a.path().is_ident("derive")) {
        let Some(paths) = derive_paths(attr) else {
            continue;
        };
        let kept: syn::punctuated::Punctuated<syn::Path, syn::Token![,]> =
            paths.into_iter().filter(|p| !p.is_ident("Copy")).collect();
        *attr = syn::parse_quote!(#[derive(#kept)]);
    }
}

/// The arguments of a `#[prost(...)]` attribute; none for any other.
fn prost_args(attr: &syn::Attribute) -> Vec<syn::Meta> {
    if !attr.path().is_ident("prost") {
        return Vec::new();
    }
    attr.parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
        .map(|args| args.into_iter().collect())
        .unwrap_or_default()
}

/// Writes the package tree, a module per package segment, as prost names
/// them. The BTreeMap orders parents before their children, so a simple
/// open/close walk suffices.
fn write_packages(w: &mut CodeWriter, packages: &BTreeMap<Vec<String>, String>) {
    let mut open: Vec<String> = Vec::new();
    for (segments, contents) in packages {
        while !segments.starts_with(&open) {
            open.pop();
            w.raw("}");
        }
        for seg in &segments[open.len()..] {
            w.raw(&format!("pub mod {} {{", prost_snake(seg)));
        }
        open.clone_from(segments);
        // Verbatim: re-indenting could corrupt multi-line literals.
        w.raw(contents.trim_end());
    }
    while !open.is_empty() {
        open.pop();
        w.raw("}");
    }
    w.blank();
}

/// The names the module gives the services' types and services.
struct Names {
    /// A type's full name → its path from the module's root, as prost
    /// generates it, and the name it is re-exported at the root as.
    types: BTreeMap<String, (String, String)>,
    /// Each service's module, in the order of the model's services.
    services: Vec<String>,
}

impl Names {
    fn assign(
        pool: &DescriptorPool,
        universe: &TypeUniverse,
        packages: &BTreeMap<Vec<String>, String>,
        services: &[ServiceDescriptor],
    ) -> Result<Self, Error> {
        // The names at the module's root that are prost's: the empty
        // package's types and the modules of their nested types, and each
        // package's top module.
        let mut types = NamePool::new();
        let mut modules = NamePool::new();
        for reserved in RESERVED_TYPES {
            types.reserve(*reserved);
        }
        for reserved in CLIENT_METHODS {
            modules.reserve(*reserved);
        }
        for segments in packages.keys() {
            if let Some(top) = segments.first() {
                modules.reserve(prost_snake(top));
            }
        }
        let flattened: Vec<(String, String, String)> = universe
            .messages
            .iter()
            .map(|m| (m.full_name(), m.package_name()))
            .chain(
                universe
                    .enums
                    .iter()
                    .map(|e| (e.full_name(), e.package_name())),
            )
            .filter(|(full, _)| !full.starts_with("google.protobuf."))
            .map(|(full, package)| {
                let path = prost_path(full, package);
                (full.to_string(), package.to_string(), path)
            })
            .collect();
        // Every type of the empty package is at the root, as prost-build
        // emits every type in the descriptor set, which the services use or
        // not: those an `Any` holds may be no field's.
        let messages: Vec<MessageDescriptor> = pool
            .all_messages()
            .filter(|m| m.package_name().is_empty() && m.parent_message().is_none())
            .filter(|m| !m.is_map_entry())
            .collect();
        let enums = pool
            .all_enums()
            .filter(|e| e.package_name().is_empty() && e.parent_message().is_none());
        let names: Vec<(String, String)> = messages
            .iter()
            .map(|m| (m.full_name().to_string(), m.name().to_string()))
            .chain(enums.map(|e| (e.full_name().to_string(), e.name().to_string())))
            .collect();
        for (full, name) in names {
            let path = prost_camel(&name);
            if RESERVED_TYPES.contains(&path.as_str()) {
                return Err(Error::Codegen(format!(
                    "`{full}` (in the empty proto package) collides with generated module \
                     `{path}`; declare a proto package for its file"
                )));
            }
            types.reserve(path);
        }
        // A module per message with nested types, or a oneof, as prost makes
        // it.
        let tops: Vec<String> = packages
            .keys()
            .filter_map(|segments| segments.first().map(|top| prost_snake(top)))
            .collect();
        for m in messages.iter().filter(|m| has_module(m)) {
            let module = prost_snake(m.name());
            if tops.contains(&module) {
                return Err(Error::Codegen(format!(
                    "`{}` (in the empty proto package) has nested types whose module \
                     collides with proto package `{module}`; declare a proto package for its file",
                    m.full_name()
                )));
            }
            modules.reserve(module);
        }

        let assigned = shared::assign_names(universe, NameStyle::Concat);
        let mut names = BTreeMap::new();
        for (full, package, path) in flattened {
            let flat = if package.is_empty() && !path.contains("::") {
                // At the root already, as prost names it.
                path.clone()
            } else {
                let name = prost_camel(&assigned[&full]);
                let name = if types.is_taken(&name) {
                    // Clashing with the module's own, or a type of the empty
                    // package's: as across packages.
                    prost_camel(&format!("{}{name}", package.replace('.', "_")))
                } else {
                    name
                };
                types.unique(&name)
            };
            names.insert(full, (path, flat));
        }

        // A service is a module named after it; one that clashes, with
        // another of the same name or a name of the module's, takes its
        // package.
        let simple: Vec<String> = services.iter().map(|s| value_ident(s.name())).collect();
        let services = services
            .iter()
            .zip(&simple)
            .map(|(svc, name)| {
                let shared = simple.iter().filter(|n| *n == name).count() > 1;
                if shared || modules.is_taken(name) {
                    let qualified = value_ident(&format!(
                        "{}_{}",
                        svc.package_name().replace('.', "_"),
                        svc.name()
                    ));
                    modules.unique(&qualified)
                } else {
                    modules.unique(name)
                }
            })
            .collect();
        Ok(Names {
            types: names,
            services,
        })
    }

    /// Re-exports the services' types at the module's root.
    fn write_exports(&self, w: &mut CodeWriter) {
        let mut any = false;
        for (path, flat) in self.types.values() {
            if path == flat {
                continue;
            }
            let last = path.rsplit("::").next().unwrap_or(path);
            if last == flat {
                w.line(format!("pub use self::{path};"));
            } else {
                w.line(format!("pub use self::{path} as {flat};"));
            }
            any = true;
        }
        if any {
            w.blank();
        }
    }

    /// The Rust type of a method's input or output, from a service's module.
    fn rpc_type(&self, full_name: &str) -> String {
        if let Some((_, rust)) = NATIVE_TYPES.iter().find(|(name, _)| *name == full_name) {
            return (*rust).to_string();
        }
        if full_name.starts_with("google.protobuf.") {
            return format!(
                "{PROST_TYPES}::{}",
                prost_rel_path(full_name, "google.protobuf")
            );
        }
        match self.types.get(full_name) {
            Some((_, flat)) => format!("super::{flat}"),
            None => format!("super::{}", prost_path(full_name, "")),
        }
    }

    /// Writes a service's module: its `Calls`, and a function per RPC.
    fn write_service_module(&self, w: &mut CodeWriter, svc: &ServiceDescriptor, module: &str) {
        let methods: Vec<MethodDescriptor> = svc.methods().collect();
        let mut pool = NamePool::new();
        let fns: Vec<String> = methods
            .iter()
            .map(|m| pool.unique(&value_ident(m.name())))
            .collect();

        w.line(format!("/// The `{}` gRPC service.", svc.full_name()));
        w.line("///");
        w.line("/// A function per RPC, calling it with the default client.");
        w.open(format!("pub mod {module} {{"));
        w.line(format!(
            "/// The calls of the `{}` gRPC service, with a client's settings.",
            svc.full_name()
        ));
        w.line("#[derive(Debug, Clone, Copy)]");
        w.open("pub struct Calls<'c> {");
        w.line("pub(super) client: &'c super::Client,");
        w.close("}");
        w.blank();
        w.open("impl<'c> Calls<'c> {");
        for (i, (m, name)) in methods.iter().zip(&fns).enumerate() {
            if i > 0 {
                w.blank();
            }
            let sig = self.signature(m);
            w.line(format!("/// Calls `{}`.", shared::method_path(svc, m)));
            sig.open(
                w,
                format!(
                    "pub fn {name}{}(self, {}: {}) -> {}",
                    sig.generics,
                    sig.param,
                    sig.param_type,
                    sig.ret.replace("{lt}", "'c"),
                ),
            );
            w.line(format!(
                "{GENERATED}::{}::new(&super::SERVICE, &self.client.settings, {:?}, {})",
                sig.kind,
                shared::method_path(svc, m),
                sig.param
            ));
            w.close("}");
        }
        w.close("}");
        for (m, name) in methods.iter().zip(&fns) {
            w.blank();
            let sig = self.signature(m);
            w.line(format!(
                "/// Calls `{}`, with the default client.",
                shared::method_path(svc, m)
            ));
            sig.open(
                w,
                format!(
                    "pub fn {name}{}({}: {}) -> {}",
                    sig.generics,
                    sig.param,
                    sig.param_type,
                    sig.ret.replace("{lt}", "'static"),
                ),
            );
            w.line(format!("super::DEFAULT.{module}().{name}({})", sig.param));
            w.close("}");
        }
        w.close("}");
    }

    /// How a method is called: what it takes, and the call it returns.
    fn signature(&self, m: &MethodDescriptor) -> Signature {
        let input = self.rpc_type(m.input().full_name());
        let output = self.rpc_type(m.output().full_name());
        let streamed = |kind: &'static str| Signature {
            kind,
            generics: "<S>".to_string(),
            param: "messages",
            param_type: "S".to_string(),
            ret: format!("{CLIENTS}::{kind}<{{lt}}, S, {output}>"),
            bound: Some(format!(
                "S: {CLIENTS}::Stream<Item = {input}> + ::std::marker::Send + 'static"
            )),
        };
        match stream_kind(m) {
            StreamKind::Unary => Signature {
                kind: "Unary",
                generics: String::new(),
                param: "message",
                param_type: input.clone(),
                ret: format!("{CLIENTS}::Unary<{{lt}}, {input}, {output}>"),
                bound: None,
            },
            StreamKind::ServerStream => Signature {
                kind: "ServerStreaming",
                generics: String::new(),
                param: "message",
                param_type: input.clone(),
                ret: format!("{CLIENTS}::ServerStreaming<{{lt}}, {input}, {output}>"),
                bound: None,
            },
            StreamKind::ClientStream => streamed("ClientStreaming"),
            StreamKind::BidiStream => streamed("BidiStreaming"),
        }
    }
}

/// A method's function signature.
struct Signature {
    /// The SDK's call type.
    kind: &'static str,
    generics: String,
    param: &'static str,
    param_type: String,
    /// The call's type, with `{lt}` where its lifetime goes.
    ret: String,
    /// The bound on `S`, the stream of messages, for a streamed call.
    bound: Option<String>,
}

impl Signature {
    /// Opens a function with `head`, and its `where` clause.
    fn open(&self, w: &mut CodeWriter, head: String) {
        match &self.bound {
            Some(bound) => {
                w.line(head);
                w.line("where");
                w.line(format!("    {bound},"));
                w.open("{");
            }
            None => w.open(format!("{head} {{")),
        }
    }
}

/// Whether prost-build makes a module for message `m`'s nested types: it has
/// some, a map's entries aside, or a oneof.
fn has_module(m: &MessageDescriptor) -> bool {
    m.child_messages().any(|c| !c.is_map_entry())
        || m.child_enums().next().is_some()
        || m.oneofs().any(|o| !o.is_synthetic())
}

/// The path of a message or enum from the module's root, as prost
/// generates it: its package's modules, then its path in the package.
fn prost_path(full_name: &str, package: &str) -> String {
    package
        .split('.')
        .filter(|s| !s.is_empty())
        .map(prost_snake)
        .chain([prost_rel_path(full_name, package)])
        .collect::<Vec<_>>()
        .join("::")
}

/// The path of a message or enum in its package, as prost generates it: a
/// module per message it is nested in, then its own name.
fn prost_rel_path(full_name: &str, package: &str) -> String {
    let rel = if package.is_empty() {
        full_name
    } else {
        full_name
            .strip_prefix(package)
            .map_or(full_name, |s| s.trim_start_matches('.'))
    };
    let parts: Vec<&str> = rel.split('.').collect();
    let (name, parents) = parts.split_last().expect("a name has a part");
    parents
        .iter()
        .map(|p| prost_snake(p))
        .chain([prost_camel(name)])
        .collect::<Vec<_>>()
        .join("::")
}

/// A module or field name as prost-build makes it.
fn prost_snake(s: &str) -> String {
    prost_sanitize(&s.to_snake_case())
}

/// A type name as prost-build makes it.
fn prost_camel(s: &str) -> String {
    prost_sanitize(&s.to_upper_camel_case())
}

/// prost-build's escaping of an identifier: a keyword raw where it can be,
/// suffixed where it cannot, and a leading digit prefixed.
fn prost_sanitize(ident: &str) -> String {
    const RAW: &[&str] = &[
        "as", "break", "const", "continue", "else", "enum", "false", "fn", "for", "if", "impl",
        "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "static",
        "struct", "trait", "true", "type", "unsafe", "use", "where", "while", "dyn", "abstract",
        "become", "box", "do", "final", "macro", "override", "priv", "typeof", "unsized",
        "virtual", "yield", "async", "await", "try", "gen",
    ];
    match ident {
        _ if RAW.contains(&ident) => format!("r#{ident}"),
        "_" | "super" | "self" | "Self" | "extern" | "crate" => format!("{ident}_"),
        s if s.starts_with(|c: char| c.is_numeric()) => format!("_{ident}"),
        _ => ident.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{Lang, Options, Request, SpecInput, generate};

    /// The Rust client of `services` in `files`, compiled as protos.
    fn client(files: &[(&str, &str)], services: &[&str]) -> Result<String, crate::Error> {
        struct Resolver(BTreeMap<String, String>);
        impl protox::file::FileResolver for Resolver {
            fn open_file(&self, name: &str) -> Result<protox::file::File, protox::Error> {
                match self.0.get(name) {
                    Some(source) => protox::file::File::from_source(name, source),
                    None => Err(protox::Error::file_not_found(name)),
                }
            }
        }
        let mut resolver = protox::file::ChainFileResolver::new();
        resolver.add(Resolver(
            files
                .iter()
                .map(|(n, s)| (n.to_string(), s.to_string()))
                .collect(),
        ));
        resolver.add(protox::file::GoogleFileResolver::new());
        let mut compiler = protox::Compiler::with_file_resolver(resolver);
        compiler.include_imports(true);
        compiler.open_files(files.iter().map(|(n, _)| *n)).unwrap();
        let services: Vec<String> = services.iter().map(|s| s.to_string()).collect();
        let client = generate(&Request {
            lang: Lang::Rust,
            service_name: "edge",
            spec: SpecInput::Grpc {
                descriptor_set: &compiler.encode_file_descriptor_set(),
                services: &services,
            },
            options: Options::default(),
        })?;
        Ok(client.files[0].contents.clone())
    }

    /// The names the items at a Rust file's root take in the type
    /// namespace, which must be unique.
    fn root_names(source: &str) -> Vec<String> {
        let file = syn::parse_file(source).unwrap();
        let mut names: Vec<String> = file
            .items
            .iter()
            .filter_map(|item| match item {
                syn::Item::Mod(m) => Some(m.ident.to_string()),
                syn::Item::Struct(s) => Some(s.ident.to_string()),
                syn::Item::Enum(e) => Some(e.ident.to_string()),
                syn::Item::Use(syn::ItemUse { tree, .. }) => {
                    let mut tree = tree;
                    loop {
                        match tree {
                            syn::UseTree::Path(p) => tree = &p.tree,
                            syn::UseTree::Name(n) => break Some(n.ident.to_string()),
                            syn::UseTree::Rename(r) => break Some(r.rename.to_string()),
                            _ => break None,
                        }
                    }
                }
                _ => None,
            })
            .collect();
        names.sort();
        names
    }

    fn assert_unique(names: &[String]) {
        let mut seen = std::collections::BTreeSet::new();
        for name in names {
            assert!(
                seen.insert(name),
                "{name} is defined twice at the root: {names:?}"
            );
        }
    }

    const EDGE: &str = r#"
syntax = "proto3";
package edge.v1;
message Product { string id = 1; }
service Holder { rpc Get(Product) returns (Product); }
"#;

    #[test]
    fn types_no_service_uses_take_their_names_too() {
        // Package-less types the service never uses, which prost-build
        // emits all the same, at the module's root.
        let rootless = r#"
syntax = "proto3";
message Holder { message Inner {} }
message Product {}
"#;
        let source = client(&[("edge.proto", EDGE), ("rootless.proto", rootless)], &[]).unwrap();
        let names = root_names(&source);
        assert_unique(&names);
        assert!(names.contains(&"holder".to_string()), "{names:?}");
        assert!(names.contains(&"EdgeV1Product".to_string()), "{names:?}");
        assert!(source.contains("pub fn edge_v_1_holder(&self)"), "{source}");
    }

    #[test]
    fn a_rootless_type_named_like_the_modules_own_is_an_error() {
        let rootless = "syntax = \"proto3\";\nmessage Client {}\n";
        let err = client(&[("edge.proto", EDGE), ("rootless.proto", rootless)], &[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("declare a proto package for its file"),
            "{err}"
        );
        let rootless = "syntax = \"proto3\";\nmessage Edge { message Inner {} }\n";
        let err = client(&[("edge.proto", EDGE), ("rootless.proto", rootless)], &[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("declare a proto package for its file"),
            "{err}"
        );
    }

    #[test]
    fn messages_keep_their_unknown_fields() {
        let proto = r#"
syntax = "proto3";
package k.v1;
message Small { int32 x = 1; }
message M {
  string unknown_fields = 1;
  oneof o { Small small = 7; int32 n = 3; }
  repeated Small more = 4;
}
service S { rpc Get(M) returns (M); }
"#;
        let source = client(&[("k.proto", proto)], &[]).unwrap();
        // A field of the message's own has the name, so the field for
        // unknown fields takes another.
        assert!(
            source.contains("pub unknown_fields_: ::core::option::Option<"),
            "{source}"
        );
        assert!(
            source.contains(
                "::encore::clients::generated::protobuf::message!(M, unknown_fields_, [1, 3, 4, 7]);"
            ),
            "{source}"
        );
        assert!(
            source.contains(
                "::encore::clients::generated::protobuf::message!(Small, unknown_fields, [1]);"
            ),
            "{source}"
        );
        // Neither the message without them, nor the oneof holding it, is
        // `Copy` any more.
        let file = syn::parse_file(&source).unwrap();
        let mut derives = Vec::new();
        collect_derives(&file.items, &mut derives);
        for (name, derive) in &derives {
            if name == "Small" || name == "O" {
                assert!(!derive.contains("Copy"), "{name}: {derive}");
            }
        }
        assert!(derives.iter().any(|(n, _)| n == "O"), "{derives:?}");
        // Packed into an `Any` with the type URL other languages use.
        assert!(
            source.contains("\"type.googleapis.com/k.v1.Small\".into()"),
            "{source}"
        );
    }

    fn collect_derives(items: &[syn::Item], out: &mut Vec<(String, String)>) {
        for item in items {
            let (name, attrs) = match item {
                syn::Item::Struct(s) => (s.ident.to_string(), &s.attrs),
                syn::Item::Enum(e) => (e.ident.to_string(), &e.attrs),
                syn::Item::Mod(m) => {
                    if let Some((_, items)) = &m.content {
                        collect_derives(items, out);
                    }
                    continue;
                }
                _ => continue,
            };
            for attr in attrs.iter().filter(|a| a.path().is_ident("derive")) {
                let paths = super::derive_paths(attr).unwrap();
                let names: Vec<String> = paths
                    .iter()
                    .filter_map(|p| p.segments.last().map(|s| s.ident.to_string()))
                    .collect();
                out.push((name.clone(), names.join(", ")));
            }
        }
    }
}
