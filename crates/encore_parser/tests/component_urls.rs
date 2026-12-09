//! A frontend or gateway looked up in code (`env::frontend("web")`,
//! `env::gateway("api")`, in each language) is a usage of it by the calling
//! service: recorded in the metadata and the policy model, its name a string
//! literal naming one the app has, spelled as it is declared (ADR 0017).

use encore_parser::ir::{ComponentKind, Diagnostic, ErrorCode, ServiceUsage};
use encore_parser::queries::{self, Workspace};
use encore_parser::usage::{app_usage, service_ref_records};
use encore_parser::{Database, FileInput, app_metadata_to_proto, build_workspace};

/// An app with a frontend `web-app` (its `encore.frontend.json`), a stock
/// gateway `api`, and the service `checkout` in `lang`, whose code is
/// `source` at `checkout/<file>`, with `extra` files beside it.
fn app(lang: &str, file: &str, source: &str, extra: &[(&str, &str)]) -> (Database, Workspace) {
    let config = format!(r#"{{"name":"checkout","lang":"{lang}"}}"#);
    let source_path = format!("/app/checkout/{file}");
    let mut files: Vec<(String, String)> = vec![
        ("/app/encore.app.json".into(), r#"{"id":"shop"}"#.into()),
        (
            "/app/web/encore.frontend.json".into(),
            r#"{"name":"web-app", "lang": "typescript"}"#.into(),
        ),
        (
            "/app/gateway/encore.gateway.json".into(),
            r#"{"name":"api"}"#.into(),
        ),
        ("/app/checkout/encore.service.json".into(), config),
        (source_path, source.into()),
    ];
    files.extend(
        extra
            .iter()
            .map(|(p, t)| (format!("/app/{p}"), t.to_string())),
    );
    let inputs = files
        .into_iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(&path))
                .unwrap_or_else(|| panic!("unclassifiable test path {path:?}"));
            FileInput::new(path, text, role)
        })
        .collect();
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs);
    (db, ws)
}

/// What `checkout`'s code looks up: its usage, empty when it has none.
fn checkout(db: &Database, ws: Workspace) -> ServiceUsage {
    app_usage(db, ws)
        .iter()
        .find(|u| u.service == "checkout")
        .cloned()
        .unwrap_or_else(|| ServiceUsage {
            service: "checkout".into(),
            resources: Vec::new(),
            services: Vec::new(),
            frontends: Vec::new(),
            gateways: Vec::new(),
        })
}

fn diagnostics(db: &Database, ws: Workspace) -> Vec<Diagnostic> {
    queries::diagnostics(db, ws)
}

/// Each language's lookups of `web-app` and `api`, as its SDK spells them,
/// with the extra files the language needs.
struct Lang {
    lang: &'static str,
    file: &'static str,
    /// The source, with `{fe}` and `{gw}` for the names looked up.
    source: &'static str,
    extra: &'static [(&'static str, &'static str)],
}

const LANGS: &[Lang] = &[
    Lang {
        lang: "rust",
        file: "src/main.rs",
        source: r#"use encore::env;

fn origins(gw: &env::GatewayMeta) -> &[String] {
    &gw.origins
}

fn main() {
    let web = env::frontend("{fe}").url.clone();
    let api = encore::env::gateway("{gw}");
    let all = origins(api);
}
"#,
        extra: &[(
            "checkout/Cargo.toml",
            "[package]\nname = \"checkout\"\nversion = \"0.1.0\"\n",
        )],
    },
    Lang {
        lang: "go",
        file: "checkout.go",
        source: r#"package checkout

import (
	"sdk.encore.dev/v2/env"
	appenv "sdk.encore.dev/v2/env"
)

// The lookups' results are values like any other.
func links() (string, []string) {
	web := env.Frontend("{fe}")
	return web.URL.String(), appenv.Gateway("{gw}").Origins
}
"#,
        extra: &[("go.mod", "module example.com/app\n\ngo 1.22\n")],
    },
    Lang {
        lang: "python",
        file: "main.py",
        source: r#"from encore import env
from encore.env import gateway as lookup

web = env.frontend("{fe}").url
api = lookup(name="{gw}")
"#,
        extra: &[],
    },
    Lang {
        lang: "typescript",
        file: "main.ts",
        source: r#"import * as env from "@encore.dev/sdk/env";
import { gateway as lookup } from "@encore.dev/sdk/env";

export const web = env.frontend("{fe}").url;
const api = lookup("{gw}");
export const origins = api.origins;
"#,
        extra: &[],
    },
];

fn parse(lang: &Lang, fe: &str, gw: &str) -> (Database, Workspace) {
    let source = lang.source.replace("{fe}", fe).replace("{gw}", gw);
    app(lang.lang, lang.file, &source, lang.extra)
}

#[test]
fn a_lookup_is_a_usage_of_the_frontend_or_gateway_it_names() {
    for lang in LANGS {
        let (db, ws) = parse(lang, "web-app", "api");
        let found = diagnostics(&db, ws);
        assert!(found.is_empty(), "{}: {found:#?}", lang.lang);
        let usage = checkout(&db, ws);
        assert_eq!(usage.frontends, ["web-app"], "{}", lang.lang);
        assert_eq!(usage.gateways, ["api"], "{}", lang.lang);
        // Neither is a service it depends on.
        assert!(usage.services.is_empty(), "{}: {usage:?}", lang.lang);

        let refs = service_ref_records(&db, ws);
        let kinds: Vec<(ComponentKind, &str)> =
            refs.iter().map(|r| (r.kind, r.target.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (ComponentKind::Frontend, "web-app"),
                (ComponentKind::Gateway, "api")
            ],
            "{}",
            lang.lang
        );

        // In the metadata, a record at each lookup, apart from the services.
        let meta = queries::app_metadata(&db, ws);
        let proto = app_metadata_to_proto(&meta, &[], refs, &[], &Default::default());
        let services = &proto.data.resources.unwrap().services;
        let usage = services["checkout"]
            .def
            .as_ref()
            .unwrap()
            .resource_usage
            .as_ref()
            .unwrap();
        assert!(usage.services.is_empty(), "{}", lang.lang);
        assert_eq!(usage.frontends.len(), 1, "{}", lang.lang);
        assert_eq!(usage.frontends[0].frontend, "web-app");
        assert_eq!(usage.frontends[0].records.len(), 1);
        assert!(usage.frontends[0].records[0].recorded_at.is_some());
        assert_eq!(usage.gateways.len(), 1, "{}", lang.lang);
        assert_eq!(usage.gateways[0].gateway, "api");
        assert!(usage.gateways[0].records[0].recorded_at.is_some());
    }
}

#[test]
fn an_unknown_name_is_reported_with_the_names_the_app_has() {
    for lang in LANGS {
        // `web_app` is no other spelling of `web-app`.
        let (db, ws) = parse(lang, "web_app", "admin");
        let found = diagnostics(&db, ws);
        let codes: Vec<ErrorCode> = found.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            [ErrorCode::UnknownDependency, ErrorCode::UnknownDependency],
            "{}: {found:#?}",
            lang.lang
        );
        assert_eq!(
            found[0].message,
            r#"no frontend named "web_app" exists in the app; declared frontends are "web-app""#,
            "{}",
            lang.lang
        );
        assert_eq!(
            found[1].message,
            r#"no gateway named "admin" exists in the app; declared gateways are "api""#,
            "{}",
            lang.lang
        );
        // The diagnostic points at the name.
        let range = found[0].range.as_ref().expect("a position");
        let text = &lang
            .source
            .replace("{fe}", "web_app")
            .replace("{gw}", "admin");
        assert_eq!(
            &text[range.lo as usize..range.hi as usize],
            "\"web_app\"",
            "{}",
            lang.lang
        );
        let usage = checkout(&db, ws);
        assert!(usage.frontends.is_empty() && usage.gateways.is_empty());
    }
}

#[test]
fn a_name_that_is_not_a_literal_is_rejected() {
    let cases = [
        (
            "rust",
            "src/main.rs",
            "fn main() {\n    let name = \"web-app\";\n    encore::env::frontend(name);\n}\n",
            LANGS[0].extra,
        ),
        (
            "python",
            "main.py",
            "from encore import env\nname = 'api'\nenv.gateway(name)\n",
            &[][..],
        ),
        (
            "typescript",
            "main.ts",
            "import { frontend } from '@encore.dev/sdk/env';\nconst name = 'web-app';\nfrontend(name);\n",
            &[][..],
        ),
        (
            "go",
            "checkout.go",
            "package checkout\n\nimport \"sdk.encore.dev/v2/env\"\n\nvar lookup = env.Gateway\n",
            LANGS[1].extra,
        ),
    ];
    for (lang, file, source, extra) in cases {
        let (db, ws) = app(lang, file, source, extra);
        let found = diagnostics(&db, ws);
        let codes: Vec<ErrorCode> = found.iter().map(|d| d.code).collect();
        assert_eq!(codes, [ErrorCode::InvalidServiceRef], "{lang}: {found:#?}");
        let message = &found[0].message;
        assert!(
            message.contains("frontend URL lookup")
                || message.contains("gateway URL lookup")
                || message.contains("gateway's name"),
            "{lang}: {message}"
        );
    }
}

#[test]
fn the_policy_model_lists_what_a_service_links_to() {
    let (db, ws) = parse(&LANGS[3], "web-app", "api");
    let model = encore_parser::policy::build(&db, ws);
    let checkout = &model.app.services["checkout"];
    assert_eq!(checkout.frontend_urls, ["web-app"]);
    assert_eq!(checkout.gateway_urls, ["api"]);
    // A frontend is no service it calls.
    assert!(model.app.service_links.is_empty());
}
