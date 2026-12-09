//! Service lookups (`encore.env.service`) and HTTP client adapters
//! (`encore.clients.httpx.service_client`) are usages of the service they
//! name, and dynamic targets are rejected. What a lookup returns is an
//! ordinary value.

use encore_parser::ir::{ErrorCode, ServiceOperation};
use encore_parser::queries::{self, Workspace};
use encore_parser::usage::{app_usage, service_ref_records};
use encore_parser::{Database, FileInput, app_metadata_to_proto, build_workspace};
use salsa::Setter;

fn app(source_path: &str, source: &str, explicit: bool) -> (Database, Workspace) {
    let mut db = Database::new();
    let checkout = if explicit {
        r#"{"name":"checkout","lang":"python","clients":["orders"]}"#
    } else {
        r#"{"name":"checkout","lang":"python"}"#
    };
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::encore_service("/app/checkout/encore.service.json", checkout),
            FileInput::encore_service(
                "/app/orders/encore.service.json",
                r#"{"name":"orders","lang":"python"}"#,
            ),
            FileInput::python(source_path, source),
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

#[test]
fn literal_calls_are_usages_through_import_aliases() {
    for source in [
        "from encore.env import service\nservice('orders')",
        "from encore.env import service as lookup\nlookup(name='orders')",
        "from encore import env\nenv.service('orders')",
        "from encore import env as e\ne.service('orders')",
        "import encore.env\nencore.env.service('orders')",
        "import encore.env as e\ne.service('orders')",
        "from encore.env import *\nservice('orders')",
        "def handler():\n    from encore.env import service as lookup\n    return lookup('orders')",
        "from encore.env import service\nclass Client:\n    def service(self):\n        return service('orders')",
    ] {
        let (db, ws) = app("/app/checkout/main.py", source, false);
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
}

#[test]
fn what_a_lookup_returns_is_an_ordinary_value() {
    for source in [
        "from encore import env\nurl = env.service('orders').url",
        "from encore import env\norders = env.service('orders')\nurl = orders.url",
        "from encore import env\ndef handler(helper):\n    return helper(env.service('orders'))",
        "from encore.env import service\nlookups = [service('orders')]",
        "from encore.env import service\nname = service('orders').name",
    ] {
        let (db, ws) = app("/app/checkout/main.py", source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        assert_eq!(dependencies(&db, ws), url_lookup("orders"), "{source}");
    }
}

#[test]
fn a_lookup_and_a_declared_dependency_are_one_usage() {
    let (db, ws) = app(
        "/app/checkout/main.py",
        "from encore.env import service\nservice('orders')\nservice('orders')",
        true,
    );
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
    let (db, ws) = app(
        "/app/checkout/main.py",
        "from encore.env import service\nservice('checkout')",
        false,
    );
    assert!(queries::diagnostics(&db, ws).is_empty());
    assert!(dependencies(&db, ws).is_empty());
}

#[test]
fn dynamic_names_and_invalid_arguments_are_rejected_at_the_call() {
    for argument in [
        "name",
        "f'orders'",
        "'ord' + 'ers'",
        "42",
        "b'orders'",
        "",
        "*names",
        "**kwargs",
        "'orders', 'orders'",
        "name=name",
        "service='orders'",
        "'orders', name='orders'",
    ] {
        let call = format!("service({argument})");
        let source = format!("from encore.env import service\n{call}\n");
        let (db, ws) = app("/app/checkout/main.py", &source, false);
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
            "/app/shared.py",
            "orders",
            ErrorCode::InvalidServiceRef,
            "outside any service",
            "service(\"orders\")",
        ),
        (
            "/app/checkout/main.py",
            "missing",
            ErrorCode::UnknownDependency,
            "no service named",
            "\"missing\"",
        ),
        (
            "/app/checkout/main.py",
            "",
            ErrorCode::UnknownDependency,
            "no service named",
            "\"\"",
        ),
    ] {
        let source = format!("from encore.env import service\nservice({target:?})");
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
        "def service(name): pass\nservice(name)",
        "from other.env import service\nservice(name)",
        "from encore import env\ndef service(name): pass\nservice(name)",
        "from encore import env\nclass Env:\n    def service(self, name): pass\nEnv().service(name)",
        "from encore.env import service\ndef f(service):\n    service(name)",
        "from encore import env\ndef f(env):\n    env.service(name)",
        "from encore.env import service\ndef f():\n    service = lambda name: name\n    service(name)",
    ] {
        let (db, ws) = app("/app/checkout/main.py", source, false);
        assert!(queries::diagnostics(&db, ws).is_empty(), "{source}");
        assert!(dependencies(&db, ws).is_empty(), "{source}");
    }
}

#[test]
fn function_values_cannot_bypass_static_lookup_validation() {
    for expression in ["lookup = service", "helper(service)"] {
        let source = format!("from encore.env import service\n{expression}");
        let (db, ws) = app("/app/checkout/main.py", &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
        assert!(diagnostics[0].message.contains("called directly"));
    }
}

#[test]
fn edits_refresh_diagnostic_positions_and_dependencies() {
    let source = "from encore.env import service\nservice(name)";
    let (mut db, ws) = app("/app/checkout/main.py", source, false);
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

#[test]
fn indirect_calls_through_function_attributes_are_rejected() {
    for (import, lookup) in [
        ("from encore.env import service", "service"),
        ("from encore.env import *", "service"),
        ("from encore.env import service as lookup", "lookup"),
        ("from encore import env", "env.service"),
        ("import encore.env", "encore.env.service"),
    ] {
        for expression in [
            format!("{lookup}.__call__('orders')"),
            format!("{lookup}.__call__.__call__('orders')"),
            format!("indirect = {lookup}.__call__"),
        ] {
            let source = format!("{import}\n{expression}");
            let (db, ws) = app("/app/checkout/main.py", &source, false);
            let diagnostics = queries::diagnostics(&db, ws);
            assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
            assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
            assert!(diagnostics[0].message.contains("called directly"));
            let range = diagnostics[0].range.unwrap();
            assert_eq!(&source[range.lo as usize..range.hi as usize], lookup);
            assert!(dependencies(&db, ws).is_empty());
        }
    }
}

#[test]
fn service_lookup_uses_the_binding_at_the_expression() {
    for statements in [
        "from encore.env import service\nservice('orders')\nservice = lambda name: name\nservice(dynamic)",
        "from encore import env as e\ne.service('orders')\ne = unrelated\ne.service(dynamic)",
        "from encore.env import service as lookup\nlookup = lookup('orders')",
        "from other import service\nservice(dynamic)\nfrom encore.env import service\nservice('orders')\nfrom other import service\nservice(dynamic)",
    ] {
        for source in [
            statements.to_string(),
            format!(
                "def handler():\n{}",
                statements
                    .lines()
                    .map(|line| format!("    {line}\n"))
                    .collect::<String>()
            ),
            format!(
                "class Client:\n{}",
                statements
                    .lines()
                    .map(|line| format!("    {line}\n"))
                    .collect::<String>()
            ),
        ] {
            let (db, ws) = app("/app/checkout/main.py", &source, false);
            let diagnostics = queries::diagnostics(&db, ws);
            assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
            assert_eq!(dependencies(&db, ws), url_lookup("orders"), "{source}");
        }
    }
}

#[test]
fn local_bindings_shadow_outer_imports_before_they_are_initialized() {
    for source in [
        "from encore.env import service\ndef handler():\n    service(dynamic)\n    service = unrelated",
        "from encore.env import service\ndef handler():\n    service(dynamic)\n    from other import service",
        "from encore.env import service\nservice = unrelated\nservice(dynamic)",
    ] {
        let (db, ws) = app("/app/checkout/main.py", source, false);
        assert!(queries::diagnostics(&db, ws).is_empty(), "{source}");
        assert!(dependencies(&db, ws).is_empty(), "{source}");
    }
}

#[test]
fn http_client_adapters_are_usages_through_import_aliases() {
    for source in [
        "from encore.clients import httpx as clients\nclients.service_client('orders')",
        "from encore.clients import httpx as clients\nclients.sync_service_client('orders')",
        "from encore.clients import requests as clients\nclients.service_client('orders')",
        "from encore.clients import aiohttp as clients\nclients.service_client('orders')",
        "from encore.clients import niquests as clients\nclients.sync_service_client('orders')",
        "from encore.clients.httpx import service_client\nservice_client('orders')",
        "from encore.clients.httpx import sync_service_client as make\nmake(name='orders')",
        "from encore.clients.niquests import *\nservice_client('orders')",
        "import encore.clients.aiohttp\nencore.clients.aiohttp.service_client('orders')",
        "from encore import clients\nclients.httpx.service_client('orders')",
        "async def handler():\n    from encore.clients import aiohttp as clients\n    return clients.service_client('orders')",
    ] {
        let (db, ws) = app("/app/checkout/main.py", source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        assert_eq!(dependencies(&db, ws), url_lookup("orders"), "{source}");
        assert_eq!(service_ref_records(&db, ws).len(), 1, "{source}");
    }
}

#[test]
fn a_client_takes_its_options_as_keywords() {
    for arguments in [
        "'orders', timeout=10",
        "'orders', **options",
        "name='orders', timeout=10",
        "timeout=10, name='orders'",
        "name='orders', **options",
    ] {
        let source = format!(
            "from encore.clients import httpx as clients\nclients.service_client({arguments})"
        );
        let (db, ws) = app("/app/checkout/main.py", &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        assert_eq!(dependencies(&db, ws), url_lookup("orders"), "{source}");
    }
}

#[test]
fn a_client_needs_the_service_once_as_a_literal() {
    for argument in [
        "",
        "name",
        "f'orders'",
        "*names",
        "**options",
        "timeout=10",
        "'orders', 'billing'",
        "'orders', name='orders'",
        "name=name, timeout=10",
        "service='orders'",
    ] {
        let call = format!("clients.service_client({argument})");
        let source = format!("from encore.clients import httpx as clients\n{call}\n");
        let (db, ws) = app("/app/checkout/main.py", &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
        assert!(diagnostics[0].message.contains("string literal"));
        let range = diagnostics[0].range.unwrap();
        assert_eq!(&source[range.lo as usize..range.hi as usize], call);
        assert!(dependencies(&db, ws).is_empty());
    }
}

#[test]
fn adapter_lookups_must_be_called_directly() {
    for (import, expression) in [
        (
            "from encore.clients import httpx as clients",
            "make = clients.service_client",
        ),
        (
            "from encore.clients import httpx as clients",
            "helper(clients.sync_service_client)",
        ),
    ] {
        let source = format!("{import}\n{expression}");
        let (db, ws) = app("/app/checkout/main.py", &source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
        assert_eq!(diagnostics[0].code, ErrorCode::InvalidServiceRef);
        assert!(diagnostics[0].message.contains("called directly"));
    }
}

#[test]
fn names_that_are_not_adapter_lookups_are_ignored() {
    for source in [
        // No such adapter, or no such function in it.
        "from encore.clients import urllib3 as clients\nclients.service_client(name)",
        "from encore.clients import requests as clients\nclients.sync_service_client(name)",
        "from encore.clients import httpx as clients\nclients.async_client(name)",
        "from encore.clients import httpx as clients\nclients.Transport(name)",
        // The adapters do not look up a base URL: `encore.env.service` does.
        "from encore.clients import httpx as clients\nclients.base_url(name)",
        // The names these had before `encore.env` and `service_client`.
        "from encore.services import base_url\nbase_url(name)",
        "from encore.services import httpx as services\nservices.client(name)",
        "from encore.clients import httpx as clients\nclients.client(name)",
        // The client libraries themselves.
        "import httpx\nhttpx.Client(base_url=name)",
        "from httpx import AsyncClient as client\nclient(name)",
        // Shadowed.
        "from encore.clients import httpx as clients\ndef f(clients):\n    clients.service_client(name)",
    ] {
        let (db, ws) = app("/app/checkout/main.py", source, false);
        let diagnostics = queries::diagnostics(&db, ws);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        assert!(dependencies(&db, ws).is_empty(), "{source}");
    }
}
