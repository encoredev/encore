//! The Go gRPC backend: a package of service clients, which make their calls
//! through the Infra SDK's `sdk.encore.dev/v2/clients/grpcclient` (connect-go,
//! in the gRPC protocol, over HTTP/2), with protobuf-go's messages, which
//! `protoc-gen-go` generates (encore_parser ADR 0019).
//!
//! The messages are the consumer's, once however many of its clients use
//! them ([`GeneratedClient::shared`]): a Go package per proto package, under
//! `protos/` in its `encore_gen` (`shop.v1` is `protos/shop/v1`, named
//! `shopv1` as Buf names one), each `.proto` file's code in a file named
//! after it (`protos/shop/v1/shop.pb.go`). So one `.proto` file that several
//! services' specs import is one Go file, registered once: protobuf-go
//! panics on a second registration of a file or a message in one binary.
//! `protoc-gen-go` is told each file's import path with an `M` option,
//! under the consumer's [`Options::go_gen_import_path`](crate::Options),
//! the files' own `go_package` notwithstanding, and `module=` that path, so
//! that it names its files relative to `encore_gen`. The well-known types
//! are protobuf-go's own (`google.golang.org/protobuf/types/known/...`,
//! `types/descriptorpb`), which it is not asked to generate.
//!
//! Every other file of the spec's descriptor set is generated, whether the
//! services reach its messages or not: `protoc-gen-go` imports every file a
//! file imports, and a message that only travels in a `google.protobuf.Any`
//! or a status's details is then in protobuf-go's registry, which decodes
//! one of its type.
//!
//! The client package is named after the service and the API (as
//! [`Context::go_path`] names its file), and imports the packages of its
//! methods' messages, each under its name, or a name of its own when two
//! are alike.

use std::collections::{BTreeMap, BTreeSet};

use prost_reflect::{DescriptorPool, FileDescriptor, MessageDescriptor, ServiceDescriptor};

use super::shared::{StreamKind, method_path, stream_kind};
use crate::emit::golang::{
    Aligned, CLIENTRT, CLIENTS, RESERVED, finish, write_client_shell, write_file_header,
};
use crate::emit::{self, CodeWriter, NamePool};
use crate::plugin::{self, Plugin};
use crate::{Context, Error, GeneratedClient, GeneratedFile};

pub(crate) struct Generator;

/// The Infra SDK's package that sends the calls of the generated gRPC
/// clients.
const GRPCCLIENT: &str = "sdk.encore.dev/v2/clients/grpcclient";

/// The directory of `encore_gen` the message packages are under.
const PROTOS: &str = "protos";

/// The packages of protobuf-go's own generated code for the files it has,
/// by file: the well-known types, and the descriptors.
const RUNTIME: &[(&str, &str)] = &[
    (
        "google/protobuf/any.proto",
        "google.golang.org/protobuf/types/known/anypb",
    ),
    (
        "google/protobuf/api.proto",
        "google.golang.org/protobuf/types/known/apipb",
    ),
    (
        "google/protobuf/duration.proto",
        "google.golang.org/protobuf/types/known/durationpb",
    ),
    (
        "google/protobuf/empty.proto",
        "google.golang.org/protobuf/types/known/emptypb",
    ),
    (
        "google/protobuf/field_mask.proto",
        "google.golang.org/protobuf/types/known/fieldmaskpb",
    ),
    (
        "google/protobuf/source_context.proto",
        "google.golang.org/protobuf/types/known/sourcecontextpb",
    ),
    (
        "google/protobuf/struct.proto",
        "google.golang.org/protobuf/types/known/structpb",
    ),
    (
        "google/protobuf/timestamp.proto",
        "google.golang.org/protobuf/types/known/timestamppb",
    ),
    (
        "google/protobuf/type.proto",
        "google.golang.org/protobuf/types/known/typepb",
    ),
    (
        "google/protobuf/wrappers.proto",
        "google.golang.org/protobuf/types/known/wrapperspb",
    ),
    (
        "google/protobuf/descriptor.proto",
        "google.golang.org/protobuf/types/descriptorpb",
    ),
    (
        "google/protobuf/compiler/plugin.proto",
        "google.golang.org/protobuf/types/pluginpb",
    ),
    (
        "google/protobuf/go_features.proto",
        "google.golang.org/protobuf/types/gofeaturespb",
    ),
];

/// The Go package a `.proto` file's code is in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GoPackage {
    import_path: String,
    /// The name it declares.
    name: String,
    /// Whether `protoc-gen-go` generates it, rather than protobuf-go having
    /// it.
    generated: bool,
}

/// The Go package of every file of the descriptor set, by its name, for a
/// consumer whose `encore_gen` is imported from `root`.
fn layout(pool: &DescriptorPool, root: &str) -> Result<BTreeMap<String, GoPackage>, Error> {
    let mut packages = BTreeMap::new();
    // Each generated file's Go file, to refuse two of one name.
    let mut outputs: BTreeMap<String, String> = BTreeMap::new();
    for file in pool.files() {
        let name = file.name().to_string();
        if let Some((_, import_path)) = RUNTIME.iter().find(|(f, _)| *f == name) {
            packages.insert(
                name,
                GoPackage {
                    import_path: import_path.to_string(),
                    name: import_path
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    generated: false,
                },
            );
            continue;
        }
        let dir = package_dir(file.package_name());
        let stem = name.rsplit('/').next().unwrap_or(&name);
        let output = format!(
            "{dir}/{}.pb.go",
            stem.strip_suffix(".proto").unwrap_or(stem)
        );
        if let Some(other) = outputs.insert(output.clone(), name.clone()) {
            return Err(Error::Unsupported {
                lang: crate::Lang::Go,
                reason: format!(
                    "{other} and {name} both generate {output}; proto files in the same \
                     package must have distinct filenames"
                ),
            });
        }
        packages.insert(
            name,
            GoPackage {
                import_path: format!("{root}/{dir}"),
                name: go_package_name(file.package_name()),
                generated: true,
            },
        );
    }
    Ok(packages)
}

/// The directory of `encore_gen` a proto package's Go package is in:
/// `protos/shop/v1` for `shop.v1`, `protos` for none.
fn package_dir(package: &str) -> String {
    std::iter::once(PROTOS)
        .chain(package.split('.').filter(|p| !p.is_empty()))
        .collect::<Vec<_>>()
        .join("/")
}

/// The name of a proto package's Go package, as Buf names one: its last
/// part, after the one before it when that is a version (`shopv1` for
/// `shop.v1`, `common` for `shop.common`), lowercased and without what a Go
/// name cannot hold; `protos` for no package.
fn go_package_name(package: &str) -> String {
    let parts: Vec<&str> = package.split('.').filter(|p| !p.is_empty()).collect();
    let raw = match parts.as_slice() {
        [] => PROTOS.to_string(),
        [.., prev, last] if is_version(last) => format!("{prev}{last}"),
        [.., last] => last.to_string(),
    };
    let name: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if name.is_empty() {
        PROTOS.to_string()
    } else if name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("pb{name}")
    } else if emit::go_ident(&name) != name {
        format!("{name}pb")
    } else {
        name
    }
}

/// Whether a proto package's part is a version: `v1`, `v1beta2`,
/// `v2alpha`.
fn is_version(part: &str) -> bool {
    let Some(rest) = part.strip_prefix('v') else {
        return false;
    };
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return false;
    }
    let rest = &rest[digits..];
    ["", "alpha", "beta", "test"].iter().any(|suffix| {
        rest.strip_prefix(suffix)
            .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
            && (!suffix.is_empty() || rest.is_empty())
    })
}

/// A proto name as protoc-gen-go spells it in Go (protobuf-go's
/// `strs.GoCamelCase`): each word, which an `_` or `.` before a lower-case
/// letter or an upper-case letter starts, capitalized; another `.` is `_`,
/// and an `_` that starts the name or follows a `.` is `X`.
fn go_camel_case(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next_lower = b.get(i + 1).is_some_and(u8::is_ascii_lowercase);
        if c == b'.' && next_lower {
        } else if c == b'.' {
            out.push('_');
        } else if c == b'_' && (i == 0 || b[i - 1] == b'.') {
            out.push('X');
        } else if c == b'_' && next_lower {
        } else if c.is_ascii_digit() {
            out.push(c as char);
        } else {
            out.push(c.to_ascii_uppercase() as char);
            while b.get(i + 1).is_some_and(u8::is_ascii_lowercase) {
                i += 1;
                out.push(b[i] as char);
            }
        }
        i += 1;
    }
    out
}

/// The Go name of a message, in its file's package, as protoc-gen-go names
/// it: `Product_Dimensions` for `shop.v1.Product.Dimensions`.
fn message_ident(m: &MessageDescriptor) -> String {
    let package = m.package_name();
    let name = if package.is_empty() {
        m.full_name()
    } else {
        m.full_name()
            .strip_prefix(package)
            .and_then(|n| n.strip_prefix('.'))
            .unwrap_or(m.full_name())
    };
    go_camel_case(name)
}

/// Unique Go names for each gRPC service: the package's value calling it
/// (and the `Client` method of the same name), and the value's type. Simple
/// names collide only across packages; those get a PascalCased package
/// prefix. Allocated through the pool so they can't collide with the
/// package's other names.
fn service_names(services: &[ServiceDescriptor], pool: &mut NamePool) -> Vec<(String, String)> {
    let simple: Vec<String> = services
        .iter()
        .map(|s| emit::go_ident(&emit::pascal(s.name())))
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
            let value = pool.unique(&base);
            let ty = pool.unique(&format!("{value}Client"));
            (value, ty)
        })
        .collect()
}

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
        let root = cx.go_gen_import_path.ok_or_else(|| Error::Unsupported {
            lang: cx.lang,
            reason: "consumer is not inside a go.mod module; generated Go protobuf messages \
                     require a Go module"
                .to_string(),
        })?;
        let pool = DescriptorPool::decode(model.descriptor_set.as_slice())
            .map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
        let packages = layout(&pool, root)?;
        let shared = messages(model, cx, &pool, &packages, root)?;
        let file = client_file(model, cx, &packages);
        Ok(GeneratedClient {
            files: vec![file],
            shared,
        })
    }
}

/// The messages' files, as `protoc-gen-go` generates them: every file of
/// the set that protobuf-go does not have, paths relative to `encore_gen`.
fn messages(
    model: &super::Model,
    cx: &Context<'_>,
    pool: &DescriptorPool,
    packages: &BTreeMap<String, GoPackage>,
    root: &str,
) -> Result<Vec<GeneratedFile>, Error> {
    let files: Vec<String> = pool
        .files()
        .map(|f| f.name().to_string())
        .filter(|name| packages[name].generated)
        .collect();
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let mut parameter: Vec<String> = packages
        .iter()
        .map(|(file, p)| format!("M{file}={};{}", p.import_path, p.name))
        .collect();
    parameter.push(format!("module={root}"));
    let parameter = parameter.join(",");
    let out = plugin::run(
        cx.plugins,
        Plugin::Go,
        &plugin::Request {
            descriptor_set: &model.plugin_descriptor_set,
            files: &files,
            parameter: &parameter,
        },
    )?;
    if let Some(stray) = out.iter().find(|f| !f.path.starts_with("protos/")) {
        return Err(Error::Plugin {
            plugin: Plugin::Go,
            message: format!("generated {} outside {PROTOS}/", stray.path),
        });
    }
    Ok(out)
}

/// The client package's file: the service clients.
fn client_file(
    model: &super::Model,
    cx: &Context<'_>,
    packages: &BTreeMap<String, GoPackage>,
) -> GeneratedFile {
    let mut pool = NamePool::new();
    for name in RESERVED {
        pool.reserve(*name);
    }
    for import in ["context", "clientrt", "clients", "grpcclient"] {
        pool.reserve(import);
    }
    let service_names = service_names(&model.services, &mut pool);

    // The packages of the methods' messages, each under a name of its own,
    // by import path.
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut message_files: BTreeSet<String> = BTreeSet::new();
    for svc in &model.services {
        for m in svc.methods() {
            for md in [m.input(), m.output()] {
                message_files.insert(md.parent_file().name().to_string());
            }
        }
    }
    // In the order of their import paths, so that which gets a suffix does
    // not depend on the order of the methods.
    let mut by_path: BTreeMap<&str, &str> = BTreeMap::new();
    for file in &message_files {
        let p = &packages[file];
        by_path.insert(&p.import_path, &p.name);
    }
    for (path, name) in by_path {
        aliases.insert(path.to_string(), pool.unique(name));
    }
    let message_type = |md: &MessageDescriptor| -> String {
        let file: FileDescriptor = md.parent_file();
        let p = &packages[file.name()];
        format!("{}.{}", aliases[&p.import_path], message_ident(md))
    };

    let mut w = CodeWriter::new("\t");
    write_file_header(
        &mut w,
        cx,
        "gRPC",
        "Each gRPC service is a value of the package named after it, whose\n\
         methods are its RPCs, taking ctx, the request and options for the call\n\
         (sdk.encore.dev/v2/clients). A [Client] holds settings for every call made\n\
         with it. The calls are made in the gRPC protocol, over HTTP/2: see\n\
         sdk.encore.dev/v2/clients/grpcclient.\n\
         \n\
         The messages are protobuf-go's, generated by protoc-gen-go into the\n\
         packages under encore_gen/protos, one per proto package, which every\n\
         client of the consumer shares. A call error's Details are the gRPC\n\
         status's details, each a proto.Message of a type the binary has, or an\n\
         *anypb.Any for another.",
    );
    w.blank();
    w.open("import (");
    w.line("\"context\"");
    w.blank();
    let mut imports: BTreeMap<String, Option<String>> = [CLIENTRT, CLIENTS, GRPCCLIENT]
        .into_iter()
        .map(|i| (i.to_string(), None))
        .collect();
    // Named where the name is not the path's last element, as goimports
    // names them.
    for (path, alias) in &aliases {
        let base = path.rsplit('/').next().unwrap_or(path);
        imports.insert(path.clone(), (alias != base).then(|| alias.clone()));
    }
    for (path, alias) in &imports {
        match alias {
            Some(alias) => w.line(format!("{alias} {path:?}")),
            None => w.line(format!("{path:?}")),
        }
    }
    w.close(")");
    w.blank();

    write_client_shell(&mut w, cx);
    w.line("// call is the RPC at procedure, made with the client's settings.");
    w.open("func (c *Client) call(procedure string) grpcclient.Call {");
    w.open("return grpcclient.Call{");
    let mut block = Aligned::new();
    block.cells(["Service:".into(), "service,".into()]);
    block.cells(["Settings:".into(), "c.settings(),".into()]);
    block.cells(["Procedure:".into(), "procedure,".into()]);
    block.emit(&mut w);
    w.close("}");
    w.close("}");
    w.blank();

    for (svc, (value, client)) in model.services.iter().zip(&service_names) {
        let full = svc.full_name();
        w.line(format!(
            "// {client} calls the {full} service's RPCs, with a [Client]'s settings."
        ));
        w.open(format!("type {client} struct {{"));
        w.line("c *Client");
        w.close("}");
        w.blank();
        w.line(format!("// {value} calls the {full} service's RPCs."));
        w.line(format!("var {value} = {client}{{&defaultClient}}"));
        w.blank();
        w.line(format!(
            "// {value} calls the {full} service's RPCs, with the client's settings."
        ));
        w.open(format!("func (c *Client) {value}() {client} {{"));
        w.line(format!("return {client}{{c}}"));
        w.close("}");
        w.blank();

        let mut methods = NamePool::new();
        for m in svc.methods() {
            let name = methods.unique(&emit::go_ident(&emit::pascal(m.name())));
            let req = message_type(&m.input());
            let res = message_type(&m.output());
            let call = format!("s.c.call({:?})", method_path(svc, &m));
            w.line(format!("// {name} calls {}.", m.full_name()));
            match stream_kind(&m) {
                StreamKind::Unary => {
                    w.line("// A nil req is an empty message.");
                    w.open(format!(
                        "func (s {client}) {name}(ctx context.Context, req *{req}, opts ...clients.CallOption) (*{res}, error) {{"
                    ));
                    w.line(format!(
                        "return grpcclient.Unary[{req}, {res}](ctx, {call}, req, opts)"
                    ));
                }
                StreamKind::ServerStream => {
                    w.line("// A nil req is an empty message.");
                    w.open(format!(
                        "func (s {client}) {name}(ctx context.Context, req *{req}, opts ...clients.CallOption) (*grpcclient.ServerStream[{res}], error) {{"
                    ));
                    w.line(format!(
                        "return grpcclient.ServerStreaming[{req}, {res}](ctx, {call}, req, opts)"
                    ));
                }
                StreamKind::ClientStream => {
                    w.open(format!(
                        "func (s {client}) {name}(ctx context.Context, opts ...clients.CallOption) (*grpcclient.ClientStream[{req}, {res}], error) {{"
                    ));
                    w.line(format!(
                        "return grpcclient.ClientStreaming[{req}, {res}](ctx, {call}, opts)"
                    ));
                }
                StreamKind::BidiStream => {
                    w.open(format!(
                        "func (s {client}) {name}(ctx context.Context, opts ...clients.CallOption) (*grpcclient.BidiStream[{req}, {res}], error) {{"
                    ));
                    w.line(format!(
                        "return grpcclient.BidiStreaming[{req}, {res}](ctx, {call}, opts)"
                    ));
                }
            }
            w.close("}");
            w.blank();
        }
    }

    GeneratedFile {
        path: cx.go_path(),
        contents: finish(w),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_protoc_gen_go_s() {
        assert_eq!(go_camel_case("Product.Dimensions"), "Product_Dimensions");
        assert_eq!(go_camel_case("Product.dims"), "ProductDims");
        assert_eq!(go_camel_case("get_product_request"), "GetProductRequest");
        assert_eq!(go_camel_case("_private"), "XPrivate");
        assert_eq!(go_camel_case("codec"), "Codec");
        assert_eq!(go_camel_case("Clash.Many"), "Clash_Many");
        assert_eq!(go_camel_case("HTTPRule"), "HTTPRule");
        assert_eq!(go_camel_case("v1_2x"), "V1_2X");
    }

    #[test]
    fn packages_are_named_as_buf_names_them() {
        assert_eq!(go_package_name("shop.v1"), "shopv1");
        assert_eq!(go_package_name("shop.common.v1"), "commonv1");
        assert_eq!(go_package_name("google.api"), "api");
        assert_eq!(go_package_name("acme.billing.v1beta2"), "billingv1beta2");
        assert_eq!(go_package_name("acme.vault"), "vault");
        assert_eq!(go_package_name("v1"), "v1");
        assert_eq!(go_package_name("foo.type"), "typepb");
        assert_eq!(go_package_name("my_pkg"), "mypkg");
        assert_eq!(go_package_name(""), "protos");
        assert_eq!(package_dir("shop.common.v1"), "protos/shop/common/v1");
        assert_eq!(package_dir(""), "protos");
    }
}
