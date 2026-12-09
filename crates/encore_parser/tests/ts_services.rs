//! Static component lookups (`service`, `gateway` and `frontend` from
//! `@encore.dev/sdk/env`, and `serviceClient` from `@encore.dev/sdk/clients`)
//! are usages of the component they name, and dynamic targets are rejected.
//! What a lookup returns may be used as any value.

use encore_parser::ir::{ErrorCode, ServiceOperation};
use encore_parser::queries::{self, Workspace};
use encore_parser::usage::{app_usage, service_ref_records};
use encore_parser::{Database, FileInput, app_metadata_to_proto, build_workspace};
use salsa::Setter;

fn app(source_path: &str, source: &str, explicit: bool) -> (Database, Workspace) {
    let mut db = Database::new();
    let checkout = if explicit {
        r#"{"name":"checkout","lang":"typescript","clients":["orders"]}"#
    } else {
        r#"{"name":"checkout","lang":"typescript"}"#
    };
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::encore_service("/app/checkout/encore.service.json", checkout),
            FileInput::encore_service(
                "/app/orders/encore.service.json",
                r#"{"name":"orders","lang":"typescript"}"#,
            ),
            FileInput::typescript(source_path, source),
        ],
    );
    (db, ws)
}

/// The services `checkout` depends on, with what it does with each.
fn dependencies(db: &Database, ws: Workspace) -> Vec<(String, Vec<ServiceOperation>)> {
    app_usage(db, ws)
        .iter()
        .filter(|u| u.service == "checkout")
        .flat_map(|u| &u.services)
        .map(|s| (s.service.clone(), s.operations.clone()))
        .collect()
}

fn url_lookup(service: &str) -> Vec<(String, Vec<ServiceOperation>)> {
    vec![(service.to_string(), vec![ServiceOperation::BaseUrl])]
}

const IMPORT: &str = "import { service } from \"@encore.dev/sdk/env\";";

#[test]
fn literal_calls_are_usages_through_import_aliases() {
    for source in [
        "import { service } from '@encore.dev/sdk/env';\nservice('orders');",
        "import { service } from '@encore.dev/sdk/env';\nconst url = `${service(\"orders\").url}/orders/1`;",
        "import { service as url } from '@encore.dev/sdk/env';\nurl('orders');",
        "import * as env from '@encore.dev/sdk/env';\nenv.service('orders');",
        "import * as env from '@encore.dev/sdk/env';\nenv['service']('orders');",
        "import * as env from '@encore.dev/sdk/env';\nenv[`service`]('orders');",
        "import { serviceClient } from '@encore.dev/sdk/clients';\nconst orders = serviceClient('orders');",
        "import { serviceClient as svc } from '@encore.dev/sdk/clients';\nexport const orders = svc('orders');",
        "import * as clients from '@encore.dev/sdk/clients';\nawait clients.serviceClient('orders').fetch('/orders/1');",
        "import * as clients from '@encore.dev/sdk/clients';\nclients['serviceClient']('orders');",
        "import { service } from '@encore.dev/sdk/env';\nexport async function handler() {\n  return fetch(`${service('orders').url}/orders`);\n}",
        "import { service } from '@encore.dev/sdk/env';\nclass Client {\n  service() {\n    return service('orders');\n  }\n}",
        "import { service } from '@encore.dev/sdk/env';\nservice?.('orders');",
        // What the lookup returns is a value like any other.
        "import { service } from '@encore.dev/sdk/env';\nconst orders = service('orders');\nexport const url = orders.url;",
        "import { service } from '@encore.dev/sdk/env';\nhelper(service('orders'));",
        "import { service } from '@encore.dev/sdk/env';\nexport const { url } = service('orders');",
        "import { service } from '@encore.dev/sdk/env';\nexport const all = [service('orders')].map((s) => s.name);",
        // Parentheses change nothing.
        "import { service } from '@encore.dev/sdk/env';\n(service)(('orders'));",
        "import * as env from '@encore.dev/sdk/env';\n((env).service)('orders');",
    ] {
        assert_service_lookup(source);
    }
}

/// That `source`, in `checkout`, looks up `orders`' URL and nothing else.
fn assert_service_lookup(source: &str) {
    let (db, ws) = app("/app/checkout/main.ts", source, false);
    let diagnostics = queries::diagnostics(&db, ws);
    assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    assert_eq!(dependencies(&db, ws), url_lookup("orders"), "{source}");
    // A URL lookup does not request generated clients.
    assert!(encore_parser::clients::service_clients(&db, ws).is_empty());

    // In the metadata, a `BaseUrl` record at the call.
    let meta = queries::app_metadata(&db, ws);
    let refs = service_ref_records(&db, ws);
    assert_eq!(refs.len(), 1, "{source}: {refs:?}");
    let proto = app_metadata_to_proto(&meta, &[], refs, &[], &Default::default());
    let services = &proto.data.resources.unwrap().services;
    let usage = services["checkout"]
        .def
        .as_ref()
        .unwrap()
        .resource_usage
        .as_ref()
        .unwrap();
    assert_eq!(usage.services.len(), 1);
    assert_eq!(usage.services[0].service, "orders");
    let record = &usage.services[0].records[0];
    assert!(record.recorded_at.is_some());
    use encore_parser::metapb::service_usage::operation::Type;
    assert!(matches!(
        record.operations[0].r#type,
        Some(Type::BaseUrl(_))
    ));
}

/// JavaScript is parsed for what it uses, as TypeScript is.
#[test]
fn a_lookup_in_javascript_is_a_usage() {
    let (db, ws) = app(
        "/app/checkout/main.js",
        "import { service } from '@encore.dev/sdk/env';\nservice('orders');",
        false,
    );
    assert!(queries::diagnostics(&db, ws).is_empty());
    assert_eq!(dependencies(&db, ws), url_lookup("orders"));
}

#[test]
fn the_record_is_at_the_call() {
    let source = format!("{IMPORT}\n\nconst orders = service(\"orders\");\n");
    let (db, ws) = app("/app/checkout/main.ts", &source, false);
    let refs = service_ref_records(&db, ws);
    assert_eq!(refs.len(), 1, "{refs:?}");
    let location = &refs[0].location;
    assert_eq!(location.path, "/app/checkout/main.ts");
    assert_eq!(
        (location.line_start, location.column_start),
        (3, 16),
        "{location:?}"
    );
    assert_eq!(
        (location.line_end, location.column_end),
        (3, 33),
        "{location:?}"
    );
}

#[test]
fn a_lookup_and_a_declared_dependency_are_one_usage() {
    let source = format!("{IMPORT}\nservice('orders');\nservice('orders');");
    let (db, ws) = app("/app/checkout/main.ts", &source, true);
    assert!(queries::diagnostics(&db, ws).is_empty());
    assert_eq!(
        dependencies(&db, ws),
        [(
            "orders".to_string(),
            vec![ServiceOperation::Client, ServiceOperation::BaseUrl]
        )]
    );
    // The config's dependency, and each call.
    let ops: Vec<ServiceOperation> = service_ref_records(&db, ws)
        .iter()
        .map(|r| r.operation)
        .collect();
    assert_eq!(
        ops,
        [
            ServiceOperation::Client,
            ServiceOperation::BaseUrl,
            ServiceOperation::BaseUrl
        ]
    );
    // Only the declared dependency generates a client.
    let clients = encore_parser::clients::service_clients(&db, ws);
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].service, "checkout");
}

#[test]
fn a_service_naming_itself_depends_on_nothing() {
    let source = format!("{IMPORT}\nservice('checkout');");
    let (db, ws) = app("/app/checkout/main.ts", &source, false);
    assert!(queries::diagnostics(&db, ws).is_empty());
    assert!(dependencies(&db, ws).is_empty());
}

#[test]
fn dynamic_names_and_invalid_arguments_are_rejected_at_the_call() {
    for argument in [
        "name",
        "`orders`",
        "`${name}`",
        "'ord' + 'ers'",
        "42",
        "",
        "...names",
        "'orders', 'orders'",
    ] {
        let call = format!("service({argument})");
        let source = format!("{IMPORT}\n{call};\n");
        let (db, ws) = app("/app/checkout/main.ts", &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        let diagnostic = &diagnostics[0];
        assert_eq!(diagnostic.code, ErrorCode::InvalidServiceRef);
        assert!(diagnostic.message.contains("string literal"));
        let range = diagnostic.range.unwrap();
        assert_eq!(&source[range.lo as usize..range.hi as usize], call);
        assert!(dependencies(&db, ws).is_empty());
    }
}

#[test]
fn lookup_requires_a_service_owner_and_an_existing_target() {
    for (path, target, code, message, at) in [
        (
            "/app/shared.ts",
            "orders",
            ErrorCode::InvalidServiceRef,
            "outside any service",
            "service(\"orders\")",
        ),
        (
            "/app/checkout/main.ts",
            "missing",
            ErrorCode::UnknownDependency,
            "no service named",
            "\"missing\"",
        ),
        (
            "/app/checkout/main.ts",
            "",
            ErrorCode::UnknownDependency,
            "no service named",
            "\"\"",
        ),
    ] {
        let source = format!("{IMPORT}\nservice({target:?});");
        let (db, ws) = app(path, &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, code);
        assert!(diagnostics[0].message.contains(message), "{diagnostics:?}");
        let range = diagnostics[0].range.unwrap();
        assert_eq!(&source[range.lo as usize..range.hi as usize], at);
        assert!(dependencies(&db, ws).is_empty());
    }
}

#[test]
fn unrelated_and_shadowed_functions_are_not_sdk_lookups() {
    for source in [
        "function service(name: string) { return name; }\nservice(name);",
        "import { service } from 'other/env';\nservice(name);",
        "import { service } from '@encore.dev/sdk/storage/objects';\nservice(name);",
        "import { service } from '@encore.dev/sdk/env';\nfunction f(service: (s: string) => string) {\n  service(name);\n}",
        "import * as env from '@encore.dev/sdk/env';\nfunction f(env: any) {\n  env.service(name);\n}",
        // Another member of the module, and a type naming the function.
        "import * as env from '@encore.dev/sdk/env';\nenv.appMeta();",
        "import { appMeta } from '@encore.dev/sdk/env';\nappMeta();",
        "import * as clients from '@encore.dev/sdk/clients';\nclients.fetch(name);",
        "import { service } from '@encore.dev/sdk/env';\ntype Lookup = typeof service;",
        "import * as env from '@encore.dev/sdk/env';\ntype Lookup = typeof env.gateway;",
        // A re-export names the function, as the SDK does.
        "import { service } from '@encore.dev/sdk/env';\nexport { service };",
        "import { serviceClient } from '@encore.dev/sdk/clients';\nexport { serviceClient as make };",
        "import { service } from '@encore.dev/sdk/env';\nfunction f() {\n  const service = (name: string) => name;\n  service(name);\n}",
        "import * as clients from '@encore.dev/sdk/clients';\nfunction f(clients: any) {\n  clients.serviceClient(name);\n}",
    ] {
        let (db, ws) = app("/app/checkout/main.ts", source, false);
        assert!(queries::diagnostics(&db, ws).is_empty(), "{source}");
        assert!(dependencies(&db, ws).is_empty(), "{source}");
    }
}

#[test]
fn function_values_cannot_bypass_static_lookup_validation() {
    for (import, expression, at) in [
        (IMPORT, "const lookup = service;", "service"),
        (IMPORT, "helper(service);", "service"),
        (IMPORT, "['orders'].map(service);", "service"),
        (IMPORT, "service.call(null, 'orders');", "service"),
        (IMPORT, "(0, service)('orders');", "service"),
        (IMPORT, "const lookups = { service };", "service"),
        (IMPORT, "export default service;", "service"),
        (
            "import * as env from '@encore.dev/sdk/env';",
            "const lookup = env.service;",
            "env.service",
        ),
        (
            "import { serviceClient } from '@encore.dev/sdk/clients';",
            "const make = serviceClient;",
            "serviceClient",
        ),
        (
            "import * as clients from '@encore.dev/sdk/clients';",
            "const make = clients['serviceClient'];",
            "clients['serviceClient']",
        ),
        (
            "import * as env from '@encore.dev/sdk/env';",
            "env.gateway.apply(null, ['api']);",
            "env.gateway",
        ),
    ] {
        let source = format!("{import}\n{expression}");
        let (db, ws) = app("/app/checkout/main.ts", &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
        assert!(diagnostics[0].message.contains("called directly"));
        let range = diagnostics[0].range.unwrap();
        assert_eq!(&source[range.lo as usize..range.hi as usize], at);
        assert!(dependencies(&db, ws).is_empty());
    }
}

/// A namespace member read with a key Encore cannot read may be a lookup, so
/// it is reported; one whose key is written out and names no lookup is not.
#[test]
fn a_dynamic_namespace_member_is_reported() {
    let import = "import * as env from '@encore.dev/sdk/env';";
    let source = format!("{import}\nconst method = 'service';\nenv[method]('orders');");
    let (db, ws) = app("/app/checkout/main.ts", &source, false);
    let diagnostics = queries::diagnostics(&db, ws);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
    assert!(
        diagnostics[0].message.contains(
            "as `env.service(\"orders\")`: Encore reads which service, gateway or frontend"
        ),
        "{diagnostics:?}"
    );
    let range = diagnostics[0].range.unwrap();
    assert_eq!(&source[range.lo as usize..range.hi as usize], "env[method]");
    assert!(dependencies(&db, ws).is_empty());

    let source = format!("{import}\nenv['appMeta']();");
    let (db, ws) = app("/app/checkout/main.ts", &source, false);
    assert!(queries::diagnostics(&db, ws).is_empty());

    let import = "import * as clients from '@encore.dev/sdk/clients';";
    let source = format!("{import}\nconst method = 'serviceClient';\nclients[method]('orders');");
    let (db, ws) = app("/app/checkout/main.ts", &source, false);
    let diagnostics = queries::diagnostics(&db, ws);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
    let range = diagnostics[0].range.unwrap();
    assert_eq!(
        &source[range.lo as usize..range.hi as usize],
        "clients[method]"
    );
    assert!(dependencies(&db, ws).is_empty());

    let source = format!("{import}\nawait clients['fetch']('https://example.com');");
    let (db, ws) = app("/app/checkout/main.ts", &source, false);
    assert!(queries::diagnostics(&db, ws).is_empty());
}

#[test]
fn edits_refresh_diagnostic_positions_and_dependencies() {
    let source = format!("{IMPORT}\nservice(name);");
    let (mut db, ws) = app("/app/checkout/main.ts", &source, false);
    let file = ws.files(&db)[2];
    let before = queries::diagnostics(&db, ws)[0].range.unwrap();
    file.set_text(&mut db).to(format!("\n\n{source}"));
    let after = queries::diagnostics(&db, ws)[0].range.unwrap();
    assert_eq!(after.lo, before.lo + 2);
    file.set_text(&mut db)
        .to(source.replace("service(name)", "service('orders')"));
    assert!(queries::diagnostics(&db, ws).is_empty());
    assert_eq!(dependencies(&db, ws), url_lookup("orders"));
    file.set_text(&mut db).to(String::new());
    assert!(dependencies(&db, ws).is_empty());
}
