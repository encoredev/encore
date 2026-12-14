//! Exercise the actual stdio client, daemon transport, and workspace on disk.

use encore_smoke_tests::smoketest;
use encore_smoke_tests::util::App;
use serde_json::{Value, json};

fn call(app: &App, url: &str, name: &str, arguments: Value) -> Value {
    call_stdio(app, &["mcp", "stdio", url], name, arguments)
}

fn call_stdio(app: &App, command: &[&str], name: &str, arguments: Value) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "smoke", "version": "1"},
                "io.modelcontextprotocol/clientCapabilities": {}
            },
            "name": name,
            "arguments": arguments
        }
    });
    let stdout = app
        .command()
        .args(command.iter().copied())
        .stdin(format!("{request}\n"))
        .stdout();
    let reply: Value = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|message| message["id"] == 1)
        .unwrap_or_else(|| panic!("missing response for {name}: {stdout}"));
    assert!(reply["result"]["content"].is_array(), "{name}: {reply}");
    assert_ne!(reply["result"]["isError"], true, "{name}: {reply}");
    reply["result"].clone()
}

smoketest!(
    signed_out_client_updates_local_config,
    "conformance/config/rs",
    |app, _cmd| {
        call_stdio(
            &app,
            &["mcp"],
            "config_set",
            json!({
                "app": app.dir(), "name": "settings", "layer": "base",
                "path": "greeting", "value": "updated by MCP"
            }),
        );
        let config =
            std::fs::read_to_string(app.dir().join("configs/settings.config.toml")).unwrap();
        assert!(config.contains("greeting = \"updated by MCP\""), "{config}");
        assert!(config.contains("max_items = 10"), "{config}");
    }
);

#[cfg(unix)]
smoketest!(
    builds_a_selected_release_through_stdio,
    "conformance/config/rs",
    |app, mut cmd| {
        let service = app.dir().join("packaged");
        std::fs::create_dir(&service).unwrap();
        std::fs::write(service.join("svc.ts"), "export const hello = 1;").unwrap();
        std::fs::write(
            service.join("encore.service.json"),
            serde_json::to_vec(&json!({
                "name": "packaged", "lang": "typescript",
                "build": {"cmd":["sh","-c","echo packaged > \"$ENCORE_OUTPUT_DIR/artifact\""]}
            }))
            .unwrap(),
        )
        .unwrap();
        let status: Value = serde_json::from_str(&cmd.args(["status", "--json"]).stdout()).unwrap();
        let result = call(
            &app,
            status["mcp_url"].as_str().unwrap(),
            "build_release",
            json!({
                "app":app.dir(), "format":"dist", "services":"packaged", "frontends":[],
                "wait_seconds":300
            }),
        );
        let output = result["content"][0]["text"].as_str().unwrap();
        assert!(output.contains("exit code 0"), "{output}");
        assert_eq!(
            std::fs::read_to_string(app.dir().join("dist/release/packaged/artifact")).unwrap(),
            "packaged\n"
        );
        assert!(app.dir().join("dist/metadata/build_info").is_file());
    }
);

smoketest!(
    developer_tools_report_guidance_and_component_readiness,
    "conformance/config/rs",
    |app, mut cmd| {
        let status: Value = serde_json::from_str(&cmd.args(["status", "--json"]).stdout()).unwrap();
        let url = status["mcp_url"].as_str().unwrap();
        let invoke = |name, mut args: Value| {
            args["app"] = json!(app.dir());
            call(&app, url, name, args)["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let guide = invoke("docs_get", json!({}));
        assert!(guide.contains("## Rust"), "{guide}");
        assert!(!guide.contains("## Go\n"), "{guide}");
        let topic = invoke("docs_get", json!({"topic":"pubsub"}));
        assert!(topic.contains("idempotent"), "{topic}");
        assert!(topic.contains("#[encore::pubsub::register]"), "{topic}");
        assert!(
            !topic.contains("## Go") && !topic.contains("## Frontends"),
            "{topic}"
        );
        let explanation = invoke("docs_get", json!({"code":"ENC0005","language":"go"}));
        assert!(explanation.contains("ENC0005"), "{explanation}");
        let python = call(
            &app,
            url,
            "docs_get",
            json!({"code":"ENC0005", "language":"python"}),
        );
        assert!(
            python["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ENC0005")
        );

        let components = invoke("components_list", json!({"prefix":"postgres"}));
        assert!(components.contains("postgres"), "{components}");
        let refused = invoke(
            "components_install",
            json!({"names":["nonexistent-fixture-component"]}),
        );
        assert!(refused.contains("exit code 1"), "{refused}");
        assert!(
            refused.contains("nonexistent-fixture-component"),
            "{refused}"
        );

        let global = call(&app, url, "docs_get", json!({"language":"python"}));
        assert!(
            global["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("## Python")
        );
    }
);

// Exercise the local steps of a first deployment from an empty checkout. The
// fixture is the same two-service app used by the language conformance tests.
smoketest!(
    first_checkout_serves_and_persists_through_mcp,
    "conformance/basics/go",
    |app, mut cmd| {
        let status: Value = serde_json::from_str(&cmd.args(["status", "--json"]).stdout()).unwrap();
        let url = status["mcp_url"].as_str().unwrap();
        let parent = app.dir().parent().unwrap().canonicalize().unwrap();
        let checkout = parent.join("store");
        call(
            &app,
            url,
            "app_new",
            json!({"app": parent, "name": "store"}),
        );
        assert!(checkout.join(".git").exists());
        assert!(checkout.join("encore.app.json").is_file());
        for path in ["basics", "gateway", "greeter", "go.mod", "go.sum"] {
            std::fs::rename(app.dir().join(path), checkout.join(path)).unwrap();
        }
        let manifest = checkout.join("basics/encore.service.json");
        let mut service: Value =
            serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        service["frontend"] = json!({"gateways": ["api"]});
        std::fs::write(manifest, serde_json::to_vec(&service).unwrap()).unwrap();
        call(
            &app,
            url,
            "secrets_set",
            json!({
                "app": checkout, "name": "Greeting", "value": "Welcome"
            }),
        );
        for (method, path, body) in [
            (
                "GET",
                "/greetings/visitor",
                json!({"greeting": "Welcome, visitor!"}),
            ),
            ("POST", "/users/visitor", json!({"added": "visitor"})),
            ("GET", "/users/visitor", json!({"name": "visitor"})),
        ] {
            let response = call(
                &app,
                url,
                "call",
                json!({
                    "app": checkout, "gateway": "api", "method": method, "path": path,
                    "timeout_seconds": 180
                }),
            );
            let text = response["content"][0]["text"].as_str().unwrap();
            assert!(text.starts_with("HTTP 200 "), "{method} {path}: {text}");
            let (_, payload) = text.split_once("\n\n").unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(payload.lines().next().unwrap()).unwrap(),
                body
            );
        }
        let state = call(&app, url, "status", json!({"app": checkout}));
        let state: Value =
            serde_json::from_str(state["content"][0]["text"].as_str().unwrap()).unwrap();
        let storefront = state["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "basics")
            .unwrap();
        let origin = storefront["fallback_url"].as_str().unwrap();
        let body = encore_smoke_tests::util::get(&format!(
            "{}/users/visitor",
            origin.trim_end_matches('/')
        ));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"name": "visitor"})
        );
        let rows = call(
            &app,
            url,
            "postgres_query",
            json!({
                "app": checkout, "database": "basics", "sql": "SELECT name FROM users ORDER BY name", "json": true
            }),
        );
        let table: Value =
            serde_json::from_str(rows["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(table["rows"], json!([["visitor"]]));
    }
);
