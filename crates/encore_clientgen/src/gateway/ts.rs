//! The gateway client emission: one TypeScript module per gateway, with a
//! `namespace` block per service (stable, collision-free type names — a new
//! service can never rename another's types) and an aggregate `Client`
//! wiring the per-service clients to one shared transport core.
//!
//! The base URL is the app's to give, as the required `baseURL` client
//! option; `@encore.dev/frontend` supplies the request runtime (ADR 0018).
//! The generated code reads no environment variable; a static frontend is
//! given its gateways' URLs in some (parser ADR 0018) for the app to pass as
//! `baseURL`.
//! A system test suite's client is the exception: Encore runs the gateway it
//! calls, in the test session, so its options default to that and are
//! optional ([`write_test_session_options`]).

use std::collections::HashSet;

use prost_reflect::MethodDescriptor;

use crate::emit::{CodeWriter, NamePool, ts_ident, write_ts_doc};
use crate::grpc::shared::collect_types_filtered;
use crate::grpc::ts::{RegistryNames, client_type_names, property_for_client};
use crate::{Error, GeneratedClient, GeneratedFile, SpecInput, graphql, grpc, openapi};

use super::{GatewayClientRequest, GatewayService};

/// One service's surviving (exposure-filtered) spec parts, in declaration
/// order.
struct ServicePart<'a> {
    name: &'a str,
    openapi: Vec<openapi::Model>,
    graphql: Vec<graphql::Model>,
    grpc: Vec<GrpcPart>,
}

/// One gRPC entry's exposed surface.
struct GrpcPart {
    model: grpc::Model,
    /// Per service (parallel to `model.services`): the exposed method names.
    /// Services with no exposed methods are dropped from `model.services`.
    exposed_methods: Vec<HashSet<String>>,
}

/// `_plugins` runs the protoc plugins the gRPC messages will be generated
/// with (ADR 0019); none is run yet.
pub(super) fn generate(
    req: &GatewayClientRequest<'_>,
    _plugins: &dyn crate::plugin::Plugins,
) -> Result<GeneratedClient, Error> {
    let mut parts = Vec::new();
    let mut services: Vec<&GatewayService<'_>> = req.services.iter().collect();
    services.sort_by_key(|s| s.name);
    for svc in services {
        // Attribute failures to the service whose specs caused them.
        let attributed = |e: Error| match e {
            e @ (Error::GatewayMemberCollision { .. } | Error::GatewayService { .. }) => e,
            e => Error::GatewayService {
                service: svc.name.to_string(),
                source: Box::new(e),
            },
        };
        if let Some(part) = parse_service(svc).map_err(attributed)? {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        return Ok(GeneratedClient {
            files: Vec::new(),
            shared: Vec::new(),
        });
    }

    let has_grpc = parts.iter().any(|p| !p.grpc.is_empty());

    // File-scope names: the SDK import alias and the scaffolding first, then
    // one namespace identifier per service.
    let mut pool = NamePool::new();
    pool.reserve("encore");
    pool.reserve("Client");
    // What a system test suite's client adds. Reserved for every client, so
    // a service has the one namespace name in both.
    pool.reserve(SYSTEM_TEST_IMPORT);
    pool.reserve(TEST_SESSION_OPTIONS_FN);
    let interceptor_fn = has_grpc.then(|| pool.unique("clientInterceptor"));
    let ns_names: Vec<String> = parts
        .iter()
        .map(|p| pool.unique(&ts_ident(p.name)))
        .collect();

    let mut w = CodeWriter::new("  ");
    write_header(&mut w, req.gateway, has_grpc, req.system_test);
    w.line("import * as encore from \"@encore.dev/frontend\";");
    if req.system_test {
        w.line(format!(
            "import {{ system as {SYSTEM_TEST_IMPORT} }} from \"@encore.dev/sdk/testing\";"
        ));
    }
    if has_grpc {
        w.line("import { create, createFileRegistry, fromBinary } from \"@bufbuild/protobuf\";");
        w.line("import type { DescMessage, DescService } from \"@bufbuild/protobuf\";");
        w.line("import { base64Decode } from \"@bufbuild/protobuf/wire\";");
        w.line("import { FileDescriptorSetSchema } from \"@bufbuild/protobuf/wkt\";");
        w.line("import { createClient } from \"@connectrpc/connect\";");
        w.line("import type { Interceptor, Transport } from \"@connectrpc/connect\";");
        w.line("import { createGrpcWebTransport } from \"@connectrpc/connect-web\";");
    }
    w.blank();

    if req.system_test {
        let streams = parts
            .iter()
            .any(|p| p.openapi.iter().any(openapi::Model::has_streams) || !p.graphql.is_empty());
        write_test_session_options(&mut w, req.gateway, streams);
    }
    if let Some(interceptor_fn) = &interceptor_fn {
        write_interceptor(&mut w, interceptor_fn);
    }

    for (part, ns) in parts.iter().zip(&ns_names) {
        // Attribute emission failures (e.g. an inconsistent pruned
        // descriptor set) to the service, like the parse phase does.
        write_namespace(&mut w, part, ns, req.gateway, interceptor_fn.as_deref()).map_err(|e| {
            match e {
                e @ (Error::GatewayMemberCollision { .. } | Error::GatewayService { .. }) => e,
                e => Error::GatewayService {
                    service: part.name.to_string(),
                    source: Box::new(e),
                },
            }
        })?;
    }

    write_aggregate(&mut w, req.gateway, &parts, &ns_names, req.system_test);

    Ok(GeneratedClient {
        files: vec![GeneratedFile {
            path: format!("{}.ts", req.gateway),
            contents: w.finish(),
        }],
        shared: Vec::new(),
    })
}

/// Parses one service's specs, as the gateway exposes them. `None` when
/// nothing is left.
fn parse_service<'a>(svc: &GatewayService<'a>) -> Result<Option<ServicePart<'a>>, Error> {
    let mut part = ServicePart {
        name: svc.name,
        openapi: Vec::new(),
        graphql: Vec::new(),
        grpc: Vec::new(),
    };
    for spec in &svc.specs {
        match &spec.input {
            SpecInput::OpenApi { json } => {
                let model = openapi::Model::parse_exposed(json)?;
                if !model.operations.is_empty() {
                    part.openapi.push(model);
                }
            }
            SpecInput::Encore { json } => {
                let model = openapi::Model::parse_framework_exposed(json)?;
                if !model.operations.is_empty() {
                    part.openapi.push(model);
                }
            }
            SpecInput::GraphQl {
                sdl,
                path,
                documents,
            } => {
                part.graphql
                    .push(graphql::Model::parse(sdl, path, documents)?);
            }
            SpecInput::Grpc {
                descriptor_set,
                services,
            } => {
                let model = grpc::Model::parse(descriptor_set, services)?;
                let exposed = |m: &MethodDescriptor| match spec.grpc_methods {
                    None => true,
                    Some(methods) => {
                        let name = format!("{}.{}", m.parent_service().full_name(), m.name());
                        methods.contains(&name)
                    }
                };
                let mut kept_services = Vec::new();
                let mut exposed_methods = Vec::new();
                for service in model.services {
                    let methods: HashSet<String> = service
                        .methods()
                        .filter(|m| exposed(m))
                        .map(|m| m.name().to_string())
                        .collect();
                    if !methods.is_empty() {
                        kept_services.push(service);
                        exposed_methods.push(methods);
                    }
                }
                if !kept_services.is_empty() {
                    part.grpc.push(GrpcPart {
                        model: grpc::Model {
                            services: kept_services,
                            descriptor_set: model.descriptor_set,
                            plugin_descriptor_set: model.plugin_descriptor_set,
                        },
                        exposed_methods,
                    });
                }
            }
        }
    }
    let empty = part.openapi.is_empty() && part.graphql.is_empty() && part.grpc.is_empty();
    Ok((!empty).then_some(part))
}

/// The alias a system test suite's client imports `system` of
/// `@encore.dev/sdk/testing` under: one no service's namespace takes.
const SYSTEM_TEST_IMPORT: &str = "encoreSystemTest";
/// The function giving a system test suite's client its options.
const TEST_SESSION_OPTIONS_FN: &str = "inTestSession";

fn write_header(w: &mut CodeWriter, gateway: &str, has_grpc: bool, system_test: bool) {
    w.line(format!(
        "// Code generated by encore_clientgen v{} for gateway {gateway}. DO NOT EDIT.",
        env!("CARGO_PKG_VERSION"),
    ));
    w.line("//");
    w.line(format!(
        "// Typed client for the endpoints exposed on the {gateway:?} gateway, one"
    ));
    w.line("// namespace per service.");
    w.line("//");
    if system_test {
        w.line("// This is a system test suite's client: its base URL is the baseURL client");
        w.line("// option, else the gateway's in the test session, and each request carries");
        w.line("// the test it is made for.");
    } else {
        w.line("// The base URL is the baseURL client option, which is required.");
    }
    w.line("//");
    let mut requires = "@encore.dev/frontend".to_string();
    if system_test {
        requires.push_str(", @encore.dev/sdk");
    }
    if has_grpc {
        requires.push_str(
            ", @bufbuild/protobuf ^2, @connectrpc/connect ^2, @connectrpc/connect-web ^2",
        );
    }
    w.line(format!("// Requires: {requires}."));
    w.blank();
}

/// The options of a system test suite's client: `gateway`'s URL in the test
/// session unless the client is given another, and a transport that sets on
/// each request the headers of the test it is made for (`system.headers()`).
/// They are set last, over what the client's headers, its auth hook and the
/// request's own header parameters say of them: which test a request is for
/// is not the caller's to say. A client pointed somewhere else is not sent a
/// test: it is left as given.
fn write_test_session_options(w: &mut CodeWriter, gateway: &str, streams: bool) {
    write_ts_doc(
        w,
        "A system test's client options: the gateway's URL in the test session\n\
         unless another is given, and on each request the headers of the test it\n\
         is made for, whatever the client's own say of them. A client given\n\
         another base URL is left as it is.",
    );
    w.open(format!(
        "function {TEST_SESSION_OPTIONS_FN}(options?: Partial<encore.ClientOptions>): encore.ClientOptions {{"
    ));
    w.line("const trimmed = (url: string) => url.replace(/\\/+$/, \"\");");
    w.line(format!(
        "const gateway = {SYSTEM_TEST_IMPORT}.url({gateway:?});"
    ));
    w.open(
        "if (options?.baseURL !== undefined && trimmed(options.baseURL) !== trimmed(gateway)) {",
    );
    w.line("return { ...options, baseURL: options.baseURL };");
    w.close("}");
    w.line("const send = options?.fetcher ?? ((input, init) => globalThis.fetch(input, init));");
    w.open("const fetcher = (async (input, init) => {");
    w.open("const headers = new Headers(");
    w.line("init?.headers ?? (input instanceof Request ? input.headers : undefined),");
    w.close(");");
    w.open(format!(
        "for (const [name, value] of Object.entries({SYSTEM_TEST_IMPORT}.headers())) {{"
    ));
    w.line("headers.set(name, value);");
    w.close("}");
    w.line("return await send(input, { ...init, headers });");
    w.close("}) as encore.Fetcher;");
    if !streams {
        w.line("return { ...options, baseURL: gateway, fetcher };");
        w.close("}");
        w.blank();
        return;
    }
    // A stream's handshake, which no fetch sends. The WebSockets of Node and
    // Bun, where a suite runs, take headers.
    w.open(
        "const webSocket: encore.WebSocketFactory = options?.webSocket ?? ((url, protocols) => {",
    );
    w.line(format!(
        "const init = {{ protocols, headers: {SYSTEM_TEST_IMPORT}.headers() }};"
    ));
    w.line("return new globalThis.WebSocket(url, init as unknown as string[]);");
    w.close("});");
    w.line("return { ...options, baseURL: gateway, fetcher, webSocket };");
    w.close("}");
    w.blank();
}

/// The Connect interceptor applying the client options' static headers and
/// per-request auth hook to gRPC calls, mirroring what `CallClient` does for
/// HTTP requests.
fn write_interceptor(w: &mut CodeWriter, interceptor_fn: &str) {
    w.line("/** Applies the client options' headers and auth hook to gRPC requests. */");
    w.open(format!(
        "function {interceptor_fn}(options?: encore.ClientOptions): Interceptor {{"
    ));
    w.open("return (next) => async (req) => {");
    w.open("for (const [k, v] of Object.entries(options?.headers ?? {})) {");
    w.line("req.header.set(k, v);");
    w.close("}");
    w.open("if (options?.auth !== undefined) {");
    w.open("for (const [k, v] of Object.entries(await options.auth())) {");
    w.line("req.header.set(k, v);");
    w.close("}");
    w.close("}");
    w.line("return await next(req);");
    w.close("};");
    w.close("}");
    w.blank();
}

/// The identifiers a namespace's generated code references from the file
/// scope; reserved in the namespace pool so no generated type shadows them.
const NAMESPACE_RESERVED: &[&str] = &["encore"];
const NAMESPACE_RESERVED_GRPC: &[&str] = &[
    "create",
    "createFileRegistry",
    "fromBinary",
    "base64Decode",
    "FileDescriptorSetSchema",
    "createClient",
    "createGrpcWebTransport",
    "DescMessage",
    "DescService",
    "Interceptor",
    "Transport",
];

fn write_namespace(
    w: &mut CodeWriter,
    part: &ServicePart<'_>,
    ns: &str,
    gateway: &str,
    interceptor_fn: Option<&str>,
) -> Result<(), Error> {
    let mut pool = NamePool::new();
    pool.reserve("Client");
    for name in NAMESPACE_RESERVED {
        pool.reserve(*name);
    }
    if !part.grpc.is_empty() {
        for name in NAMESPACE_RESERVED_GRPC {
            pool.reserve(*name);
        }
    }
    let graphql_request_fn = (!part.graphql.is_empty()).then(|| pool.unique("graphqlRequest"));

    // Generators in spec-kind order; every name comes from the one pool.
    let openapi_gens: Vec<openapi::ts::TsGen<'_>> = part
        .openapi
        .iter()
        .map(|m| openapi::ts::TsGen::new(m, &mut pool, openapi::ts::Shell::Gateway))
        .collect();
    let single_graphql = part.graphql.len() == 1;
    let graphql_gens: Vec<graphql::ts::TsGen<'_>> = part
        .graphql
        .iter()
        .map(|m| {
            graphql::ts::TsGen::new(
                m,
                &mut pool,
                graphql::ts::Shell::Gateway {
                    path: m.path.clone(),
                    request_fn: graphql_request_fn.clone().expect("graphql implies fn"),
                    execute_method: single_graphql.then(|| "execute".to_string()),
                    subscribe_method: single_graphql.then(|| "subscribe".to_string()),
                },
            )
        })
        .collect();
    struct GrpcGen<'a> {
        part: &'a GrpcPart,
        client_names: Vec<String>,
        universe: crate::grpc::shared::TypeUniverse,
        ts_gen: grpc::ts::TsGen,
    }
    let grpc_gens: Vec<GrpcGen<'_>> = part
        .grpc
        .iter()
        .map(|g| {
            let client_names: Vec<String> = client_type_names(&g.model.services)
                .iter()
                .map(|n| pool.unique(n))
                .collect();
            let keep_any = |m: &MethodDescriptor| {
                g.exposed_methods
                    .iter()
                    .zip(&g.model.services)
                    .any(|(methods, svc)| {
                        svc.full_name() == m.parent_service().full_name()
                            && methods.contains(m.name())
                    })
            };
            let universe = collect_types_filtered(&g.model.services, true, keep_any);
            let reg = RegistryNames::pooled(&mut pool);
            let ts_gen = grpc::ts::TsGen::new(&universe, &mut pool, reg);
            GrpcGen {
                part: g,
                client_names,
                universe,
                ts_gen,
            }
        })
        .collect();

    // The merged client's member names must be unique; a silent rename here
    // would misname an endpoint, so a collision is an error instead.
    let mut members: HashSet<String> = HashSet::new();
    members.insert("core".to_string());
    let mut claim = |member: String| -> Result<(), Error> {
        if !members.insert(member.clone()) {
            return Err(Error::GatewayMemberCollision {
                service: part.name.to_string(),
                member,
            });
        }
        Ok(())
    };
    for g in &openapi_gens {
        for m in g.member_names() {
            claim(m)?;
        }
    }
    for g in &graphql_gens {
        for m in g.member_names() {
            claim(m)?;
        }
    }
    for g in &grpc_gens {
        for client in &g.client_names {
            claim(property_for_client(client))?;
        }
    }

    write_ts_doc(
        w,
        &format!(
            "The {} service's endpoints exposed on the {gateway:?} gateway.",
            part.name
        ),
    );
    w.open(format!("export namespace {ns} {{"));

    // The merged client class. `core` is stored only when an HTTP-shaped
    // method or GraphQL subscription reads it — an assigned-but-unread private
    // trips consumers' noUnusedLocals.
    let has_http = !openapi_gens.is_empty() || !graphql_gens.is_empty();
    let needs_options = !grpc_gens.is_empty();
    w.line("/** Calls the service's exposed endpoints. */");
    w.open("export class Client {");
    if has_http {
        w.line("private readonly core: encore.CallClient;");
    }
    for g in &grpc_gens {
        for client in &g.client_names {
            w.line(format!(
                "readonly {}: {client};",
                property_for_client(client)
            ));
        }
    }
    w.blank();
    if !needs_options {
        w.open("constructor(core: encore.CallClient) {");
        w.line("this.core = core;");
        w.close("}");
    } else {
        w.open("constructor(core: encore.CallClient, options?: encore.ClientOptions) {");
        if has_http {
            w.line("this.core = core;");
        }
        if !grpc_gens.is_empty() {
            // gRPC-Web, which the gateway bridges to gRPC for any gRPC
            // server (gateway ADR 0011), in its default binary format. It
            // appends `/<pkg.Service>/<Method>` to `baseUrl`, which is
            // exactly the path the gateway routes on — the service name is
            // not part of the URL.
            w.open("const transport = createGrpcWebTransport({");
            w.line("baseUrl: core.baseURL,");
            w.line(format!(
                "interceptors: [{}(options)],",
                interceptor_fn.expect("grpc implies interceptor")
            ));
            w.line("fetch: options?.fetcher,");
            w.close("});");
            for g in &grpc_gens {
                for client in &g.client_names {
                    w.line(format!(
                        "this.{} = new {client}(transport);",
                        property_for_client(client)
                    ));
                }
            }
        }
        w.close("}");
    }
    for g in &openapi_gens {
        g.write_methods(w);
    }
    for g in &graphql_gens {
        g.write_methods(w);
    }
    w.close("}");
    w.blank();

    // Supporting declarations, in spec-kind order.
    for g in &openapi_gens {
        g.write_helpers(w);
        g.write_types(w);
    }
    if let Some(request_fn) = &graphql_request_fn {
        write_graphql_request(w, request_fn);
    }
    for g in &graphql_gens {
        g.documents(w);
        g.enums(w);
        g.output_types(w);
        g.input_types(w);
    }
    for g in &grpc_gens {
        // Embed the *pruned* descriptor set: unexposed services/methods,
        // unreachable types, extension declarations, and the annotations/
        // descriptor.proto imports must not ship to browsers.
        let kept: std::collections::BTreeMap<String, HashSet<String>> = g
            .part
            .model
            .services
            .iter()
            .zip(&g.part.exposed_methods)
            .map(|(svc, methods)| (svc.full_name().to_string(), methods.clone()))
            .collect();
        let pruned = crate::grpc::prune::prune_descriptor_set(&g.part.model.descriptor_set, &kept)?;
        g.ts_gen.write_registry(w, &pruned);
        for (i, svc) in g.part.model.services.iter().enumerate() {
            let methods = &g.part.exposed_methods[i];
            g.ts_gen
                .write_service_client(w, svc, &g.client_names[i], &|m| methods.contains(m.name()));
        }
        for e in &g.universe.enums {
            g.ts_gen.write_enum(w, e);
        }
        for m in &g.universe.messages {
            g.ts_gen.write_message(w, m);
        }
    }

    w.close("}");
    w.blank();
    Ok(())
}

/// The namespace-level GraphQL request helper: POSTs through the shared
/// core (headers and auth applied there) and unwraps the GraphQL envelope.
fn write_graphql_request(w: &mut CodeWriter, request_fn: &str) {
    w.open(format!(
        "async function {request_fn}(core: encore.CallClient, path: string, document: string, variables: Record<string, unknown>, options?: encore.CallOptions): Promise<unknown> {{"
    ));
    w.line("const resp = await core.requestRaw({ method: \"POST\", path, json: { query: document, variables }, signal: options?.signal });");
    w.line("const body = await resp.text();");
    w.line("let envelope: { data?: unknown; errors?: encore.GraphQLError[] };");
    w.open("try {");
    w.line("envelope = JSON.parse(body) as { data?: unknown; errors?: encore.GraphQLError[] };");
    w.close("} catch (err) {");
    w.with_indent(|w| {
        w.line("if (!resp.ok) throw new encore.APIError(resp.status, body);");
        w.line("throw err;");
    });
    w.line("}");
    w.open("if (envelope.errors && envelope.errors.length > 0) {");
    w.line("throw new encore.GraphQLRequestError(envelope.errors);");
    w.close("}");
    w.line("if (!resp.ok) throw new encore.APIError(resp.status, body);");
    w.open("if (envelope.data === undefined || envelope.data === null) {");
    w.line("throw new Error(\"graphql: response has neither data nor errors\");");
    w.close("}");
    w.line("return envelope.data;");
    w.close("}");
    w.blank();
}

fn write_aggregate(
    w: &mut CodeWriter,
    gateway: &str,
    parts: &[ServicePart<'_>],
    ns_names: &[String],
    system_test: bool,
) {
    let doc = format!(
        "Calls the app's API through the {gateway:?} gateway. Each property is\nthe client for one service's exposed endpoints."
    );
    let doc = match system_test {
        true => format!(
            "{doc}\n\nWith no `baseURL` it calls the gateway in the test session, and each\nrequest carries the test it is made for."
        ),
        false => doc,
    };
    write_ts_doc(w, &doc);
    w.open("export class Client {");
    for (part, ns) in parts.iter().zip(ns_names) {
        let _ = part;
        w.line(format!("readonly {ns}: {ns}.Client;"));
    }
    w.blank();
    if system_test {
        w.open("constructor(given?: Partial<encore.ClientOptions>) {");
        w.line(format!("const options = {TEST_SESSION_OPTIONS_FN}(given);"));
    } else {
        w.open("constructor(options: encore.ClientOptions) {");
    }
    w.open("const core = new encore.CallClient(");
    w.line(format!(
        "encore.resolveBaseURL({gateway:?}, options?.baseURL),"
    ));
    w.line("options,");
    w.close(");");
    for (part, ns) in parts.iter().zip(ns_names) {
        let needs_options = !part.grpc.is_empty();
        if needs_options {
            w.line(format!("this.{ns} = new {ns}.Client(core, options);"));
        } else {
            w.line(format!("this.{ns} = new {ns}.Client(core);"));
        }
    }
    w.close("}");
    w.close("}");
}
