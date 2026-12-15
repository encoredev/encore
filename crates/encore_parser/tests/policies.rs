//! Policies, as an app declares them: the `policies` of its encore.app.json
//! and of its domains' encore.domain.json, read and checked when the app is
//! parsed, and what they make of the app, reported beside the parse.

use encore_parser::ir::{Diagnostic, ErrorCode, PolicyEffect, PolicyFindingKind};
use encore_parser::{Database, FileInput, build_workspace};

/// Parses an app, checking the parse itself found nothing: policies never
/// fail it. Its policy findings, as the diagnostics they render as.
fn parse(files: &[(&str, &str)]) -> (encore_parser::AppMetadata, Vec<Diagnostic>) {
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path))
                .unwrap_or_else(|| panic!("unclassifiable test path {path:?}"));
            FileInput::new(*path, *text, role)
        })
        .collect();
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs);
    let diagnostics = encore_parser::queries::diagnostics(&db, ws);
    assert!(diagnostics.is_empty(), "the parse failed: {diagnostics:#?}");
    let metadata = encore_parser::queries::app_metadata(&db, ws);
    let report = encore_parser::policy::policy_report(&db, ws);
    let findings = report.findings.iter().map(|f| f.diagnostic()).collect();
    (metadata, findings)
}

const MANIFEST: (&str, &str) = ("/app/encore.app.json", r#"{ "id": "shop" }"#);

const APP_MANIFEST: &str = r#"{
  "id": "shop",
  "policies": [
    {
      "name": "pci-writes",
      "subjects": ["resource_link"],
      "match": "self.resource.effective_tags.data == 'pci' && self.access >= Access.WRITE",
      "require": "within('billing/payments', self.service.domain)",
      "message": "{self.service.name} writes PCI data in {self.resource.id}"
    }
  ]
}"#;

#[test]
fn reads_the_app_s_and_its_domains_policies() {
    let (metadata, diagnostics) = parse(&[
        ("/app/encore.app.json", APP_MANIFEST),
        (
            "/app/billing/encore.domain.json",
            r#"{
              "name": "billing",
              "policies": [
                { "name": "stay-inside", "subjects": ["service_link"], "effect": "warn",
                  "require": "within(domain.id, self.callee.domain)" }
              ]
            }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<(&str, Option<&str>, PolicyEffect)> = metadata
        .policies
        .iter()
        .map(|p| (p.name.as_str(), p.domain.as_deref(), p.effect))
        .collect();
    assert_eq!(
        found,
        [
            ("pci-writes", None, PolicyEffect::Deny),
            ("stay-inside", Some("billing"), PolicyEffect::Warn),
        ]
    );
    assert_eq!(metadata.policies[0].subjects, ["resource_link"]);
}

/// The text a diagnostic points at.
fn pointed_at<'a>(text: &'a str, d: &Diagnostic) -> &'a str {
    let range = d.range.expect("a range");
    &text[range.lo as usize..range.hi as usize]
}

#[test]
fn reports_a_problem_where_it_is_written() {
    // The manifest is HuJSON: its comments and trailing commas move nothing.
    let manifest = r#"{
  // The app's id on Encore Cloud.
  "id": "shop",
  "policies": [
    /* A typo, below. */
    { "name": "typo", "subjects": ["service"], "require": "self.domian.depth < 3", },
    { "name": "fine", "subjects": ["service"], "require": "self.domain.depth < 3" },
  ],
}"#;
    let (metadata, diagnostics) = parse(&[("/app/encore.app.json", manifest)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let d = &diagnostics[0];
    assert_eq!(d.code, ErrorCode::InvalidPolicy);
    assert!(
        d.message
            .contains("Service has no field `domian`; did you mean `domain`?"),
        "{}",
        d.message
    );
    assert_eq!(pointed_at(manifest, d), "\"self.domian.depth < 3\"");
    let names: Vec<&str> = metadata.policies.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["fine"]);
}

#[test]
fn a_domain_s_policy_problem_is_in_its_domain_file() {
    let domain = r#"{ "name": "billing", "policies": [
  { "name": "bad", "subjects": ["resource"], "require": "self.kind == 'POSTGRES_DATABASE'" }
] }"#;
    let (metadata, diagnostics) = parse(&[MANIFEST, ("/app/billing/encore.domain.json", domain)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains("write Resource.Kind.POSTGRES_DATABASE"),
        "{}",
        diagnostics[0].message
    );
    assert_eq!(
        pointed_at(domain, &diagnostics[0]),
        "\"self.kind == 'POSTGRES_DATABASE'\""
    );
    // The domain itself is fine: only its policy is left out.
    assert_eq!(metadata.domains.len(), 1);
    assert!(metadata.policies.is_empty());
}

/// An app whose PCI ledger, in billing/payments, is written by vault, inside
/// it, and by reports, outside every domain.
fn ledger_app(manifest: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("/app/encore.app.json", manifest),
        (
            "/app/billing/encore.domain.json",
            r#"{ "name": "billing" }"#,
        ),
        (
            "/app/billing/payments/encore.domain.json",
            r#"{
              "name": "payments",
              "tags": { "data": "pci" },
              "policies": [
                { "name": "kept-inside", "subjects": ["resource_link"], "effect": "warn",
                  "require": "within(domain.id, self.service.domain)",
                  "message": "{self.service.name} reaches into {domain.id}" }
              ]
            }"#,
        ),
        (
            "/app/billing/payments/vault/encore.service.json",
            r#"{ "name": "vault", "lang": "typescript" }"#,
        ),
        (
            "/app/billing/payments/vault/db.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";

export const ledger = new Database("ledger");

export async function record() {
  await ledger.exec`insert into entries default values`;
}
"#,
        ),
        (
            "/app/reports/encore.service.json",
            r#"{ "name": "reports", "lang": "typescript" }"#,
        ),
        (
            "/app/reports/api.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";

const ledger = Database.named("ledger");

export async function fix() {
  await ledger.exec`update entries set amount = 0`;
}
"#,
        ),
    ]
}

const PCI_POLICY: &str = r#"{
  "id": "shop",
  "policies": [
    {
      "name": "pci-writes",
      "subjects": ["resource_link"],
      "match": "self.resource.effective_tags.data == 'pci' && self.access >= Access.WRITE",
      "require": "within('billing/payments', self.service.domain)",
      "message": "{self.service.name} writes PCI data in {self.resource.id} ({self.access})"
    }
  ]
}"#;

#[test]
fn reports_each_policy_a_subject_breaks_where_the_subject_is() {
    let files = ledger_app(PCI_POLICY);
    let (_, diagnostics) = parse(&files);
    let violations: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::PolicyViolation)
        .collect();
    assert_eq!(violations.len(), 2, "{diagnostics:#?}");
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");

    let text_of = |path: &str| files.iter().find(|(p, _)| *p == path).unwrap().1;
    let deny = violations
        .iter()
        .find(|d| d.severity == encore_parser::ir::Severity::Error)
        .expect("the deny policy's error");
    assert_eq!(
        deny.message,
        "policy violation in `pci-writes`: reports writes PCI data in postgres_database:ledger (WRITE)"
    );
    // At the use, in reports.
    let use_text = pointed_at(text_of("/app/reports/api.ts"), deny);
    assert!(use_text.contains("ledger"), "{use_text:?}");

    let warn = violations
        .iter()
        .find(|d| d.severity == encore_parser::ir::Severity::Warning)
        .expect("the domain's warning");
    assert_eq!(
        warn.message,
        "policy violation in `kept-inside`: reports reaches into billing/payments"
    );
}

#[test]
fn a_kept_policy_reports_nothing() {
    let manifest = r#"{
  "id": "shop",
  "policies": [
    { "name": "named-services", "subjects": ["service"], "require": "size(self.name) > 0" },
    { "name": "every-link-crosses-knowingly", "subjects": ["resource_link", "service_link"],
      "require": "self.crossing.common.depth >= 0" }
  ]
}"#;
    let (_, diagnostics) = parse(&[
        ("/app/encore.app.json", manifest),
        (
            "/app/svc/encore.service.json",
            r#"{ "name": "svc", "lang": "typescript" }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

/// Model paths are `/`-separated whatever the platform spells the app's
/// paths with: a policy on `location.file` judges an app the same on Windows.
#[test]
fn model_paths_are_slash_separated() {
    let path = |parts: &[&str]| {
        let path: std::path::PathBuf = parts.iter().collect();
        path.to_string_lossy().into_owned()
    };
    let mut db = Database::new();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::new(
                path(&["app", "encore.app.json"]),
                r#"{ "id": "shop" }"#,
                encore_parser::FileRole::AppManifest,
            ),
            FileInput::new(
                path(&["app", "billing", "vault", "encore.service.json"]),
                r#"{ "name": "vault", "lang": "typescript" }"#,
                encore_parser::FileRole::EncoreService,
            ),
        ],
    );
    let model = encore_parser::policy::build(&db, ws);
    let vault = &model.app.services["vault"];
    assert_eq!(
        vault.location.as_ref().unwrap().file,
        "billing/vault/encore.service.json"
    );
    assert_eq!(vault.root_dir, "billing/vault");
}

/// A frontend's facts name the gateways it calls, static or a service's:
/// the relation is the frontend's, and a gateway's says only whether its
/// CORS is off.
#[test]
fn a_frontend_names_the_gateways_it_calls() {
    let files = [
        MANIFEST,
        ("/app/api/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "/app/raw/encore.gateway.json",
            r#"{ "name": "raw", "cors": false }"#,
        ),
        (
            "/app/web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["raw", "api"] }"#,
        ),
        (
            "/app/shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript", "frontend": { "gateways": ["api"] } }"#,
        ),
    ];
    let mut db = Database::new();
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let ws = build_workspace(&mut db, inputs);
    let model = encore_parser::policy::build(&db, ws);
    let app = &model.app;
    assert_eq!(app.frontends["web"].gateways, ["api", "raw"]);
    assert_eq!(app.frontends["shop"].gateways, ["api"]);
    assert!(app.gateways["raw"].cors_disabled);
    assert!(!app.gateways["api"].cors_disabled);
}

#[test]
fn builds_the_model_from_the_app() {
    use encore_parser::{Database, build_workspace};
    let files = ledger_app(PCI_POLICY);
    let mut db = Database::new();
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let ws = build_workspace(&mut db, inputs);
    let model = encore_parser::policy::build(&db, ws);
    let app = &model.app;

    let payments = &app.domains["billing/payments"];
    assert_eq!(payments.ancestry, ["", "billing", "billing/payments"]);
    assert_eq!(payments.effective_tags["data"], "pci");
    assert_eq!(app.domains[""].depth, 0);

    let vault = &app.services["vault"];
    assert_eq!(vault.domain.as_ref().unwrap().id, "billing/payments");
    assert_eq!(vault.effective_tags["data"], "pci");
    assert_eq!(
        vault.location.as_ref().unwrap().file,
        "billing/payments/vault/encore.service.json"
    );

    let ledger = &app.resources["postgres_database:ledger"];
    assert_eq!(ledger.name, "ledger");
    assert_eq!(ledger.effective_tags["data"], "pci");

    let links: Vec<(&str, i32)> = app
        .resource_links
        .iter()
        .map(|l| (l.service.as_ref().unwrap().name.as_str(), l.access))
        .collect();
    assert_eq!(
        links,
        [
            ("reports", encore_lib::policypb::Access::Write as i32),
            ("vault", encore_lib::policypb::Access::Write as i32),
        ]
    );
    let crossing = app.resource_links[0].crossing.as_ref().unwrap();
    assert_eq!(crossing.common.as_ref().unwrap().id, "");
    assert!(crossing.exits.is_empty());
    let enters: Vec<&str> = crossing.enters.iter().map(|d| d.id.as_str()).collect();
    // From the root, through billing, into billing/payments.
    assert_eq!(enters, ["billing", "billing/payments"]);
    // Encore adds no gateway of its own.
    assert!(app.gateways.is_empty());
}

#[test]
fn policy_checks_and_snapshots_keep_the_same_snippets_as_the_full_app() {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in ledger_app(PCI_POLICY) {
        let file = dir.path().join(path.strip_prefix("/app/").unwrap());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let session = encore_parser::ParseSession::seed(dir.path().to_path_buf());
    let out = session.output();
    let all = session.files_by_id();
    let renderer = encore_parser::render::DiagnosticRenderer::plain();
    assert_eq!(out.policy.findings.len(), 2);
    for files in [
        session.policy_files(&out.policy),
        session.diagnostic_files(&out),
    ] {
        for finding in &out.policy.findings {
            let diagnostic = finding.diagnostic();
            assert_eq!(
                renderer.render(&diagnostic, &files),
                renderer.render(&diagnostic, &all)
            );
        }
    }
}

/// What `encore run`, `encore policy check|ls|eval` and the MCP tools read.
#[test]
fn reports_lists_and_evaluates() {
    let files = ledger_app(PCI_POLICY);
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs);

    let report = encore_parser::policy::policy_report(&db, ws);
    assert_eq!(report.policies, 2);
    let found: Vec<(PolicyFindingKind, Option<&str>, Option<&str>, bool)> = report
        .findings
        .iter()
        .map(|f| {
            (
                f.kind,
                f.policy.as_deref(),
                f.subject.as_deref(),
                f.blocking(),
            )
        })
        .collect();
    let link = Some("resource_link:reports->postgres_database:ledger");
    assert_eq!(
        found,
        [
            (PolicyFindingKind::Violation, Some("pci-writes"), link, true),
            (
                PolicyFindingKind::Violation,
                Some("kept-inside"),
                link,
                false
            ),
        ]
    );
    assert_eq!(report.blocking().count(), 1);

    let listed: Vec<(String, Option<String>, u32, Option<String>)> =
        encore_parser::policy::list(&db, ws)
            .into_iter()
            .map(|(p, at, broken)| (p.name, p.domain, broken, at.map(|l| l.path)))
            .collect();
    assert_eq!(
        listed,
        [
            (
                "pci-writes".into(),
                None,
                1,
                Some("/app/encore.app.json".into())
            ),
            (
                "kept-inside".into(),
                Some("billing/payments".into()),
                1,
                Some("/app/billing/payments/encore.domain.json".into())
            ),
        ]
    );

    let got = encore_parser::policy::eval(&db, ws, "self.access", link, "").unwrap();
    assert_eq!(got.value, serde_json::json!("WRITE"));
}

/// A violation says why, and points at the code that decided it.
#[test]
fn a_violation_points_at_what_decided_it() {
    let files = ledger_app(PCI_POLICY);
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs);
    let report = encore_parser::policy::policy_report(&db, ws);
    let finding = report
        .findings
        .iter()
        .find(|f| f.policy.as_deref() == Some("pci-writes"))
        .expect("the pci-writes violation");

    let inputs: Vec<FileInput> = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let rendered =
        encore_parser::render::DiagnosticRenderer::plain().render(&finding.diagnostic(), &inputs);
    assert_eq!(
        rendered,
        r#"error[ENC0061]: policy violation in `pci-writes`: reports writes PCI data in postgres_database:ledger (WRITE)
 --> /app/reports/api.ts:6:9
  |
6 |   await ledger.exec`update entries set amount = 0`;
  |         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ reports writes ledger here
  |
 ::: /app/encore.app.json:8:46
  |
8 |       "require": "within('billing/payments', self.service.domain)",
  |                                              ------------------- no domain
  |
 ::: /app/reports/encore.service.json:1:11
  |
1 | { "name": "reports", "lang": "typescript" }
  |           --------- reports is in no domain"#
    );
    // On its own, as `--json` and agents read it.
    let notes: Vec<&str> = finding.related.iter().map(|r| r.message.as_str()).collect();
    assert_eq!(
        notes,
        [
            "`self.service.domain` is no domain",
            "reports is in no domain",
        ]
    );
    assert_eq!(finding.label.as_deref(), Some("reports writes ledger here"));
}

/// A violation no use in code decided points at the subject, as precisely as
/// a note can: a service at the name in its encore.service.json.
#[test]
fn a_violation_without_a_use_points_at_the_subject_s_name() {
    let files = ledger_app(
        r#"{
  "id": "shop",
  "policies": [
    { "name": "owned", "subjects": ["service"], "effect": "warn",
      "require": "has(self.effective_tags.team)" }
  ]
}"#,
    );
    let inputs: Vec<FileInput> = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs.clone());
    let report = encore_parser::policy::policy_report(&db, ws);
    let finding = report
        .findings
        .iter()
        .find(|f| f.subject.as_deref() == Some("service:reports"))
        .expect("the reports violation");
    let rendered =
        encore_parser::render::DiagnosticRenderer::plain().render(&finding.diagnostic(), &inputs);
    assert_eq!(
        rendered,
        r#"warning[ENC0061]: policy violation in `owned`: service reports
 --> /app/reports/encore.service.json:1:11
  |
1 | { "name": "reports", "lang": "typescript" }
  |           ^^^^^^^^^ service reports is declared here
  |
 ::: /app/encore.app.json:5:23
  |
5 |       "require": "has(self.effective_tags.team)" }
  |                       ------------------------ not set"#
    );
}

/// When the subject's own config set what decided it, the finding is at that
/// value, and its label says so: a structured client gets the label, not
/// only the rendered text.
#[test]
fn a_violation_decided_by_a_domain_s_tag_is_labelled_where_it_is_set() {
    let files = ledger_app(
        r#"{
  "id": "shop",
  "policies": [
    { "name": "no-pci", "subjects": ["domain"], "effect": "warn",
      "require": "self.tags.data != 'pci'" }
  ]
}"#,
    );
    let inputs: Vec<FileInput> = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs.clone());
    let report = encore_parser::policy::policy_report(&db, ws);
    let finding = report
        .findings
        .iter()
        .find(|f| f.subject.as_deref() == Some("domain:billing/payments"))
        .expect("the payments violation");
    let at = finding.range.expect("a place");
    assert_eq!(
        &inputs[at.file_id as usize].text[at.lo as usize..at.hi as usize],
        r#""pci""#
    );
    assert_eq!(
        finding.label.as_deref(),
        Some(r#"sets tag `data` to "pci""#)
    );
    let notes: Vec<&str> = finding.related.iter().map(|r| r.message.as_str()).collect();
    assert_eq!(notes, [r#"`self.tags.data` is "pci""#]);
}

/// A ClickHouse database is a resource of its own kind in the model, its
/// links carrying ClickHouse operations and the access they need.
#[test]
fn a_clickhouse_database_is_a_resource_of_its_own() {
    use encore_lib::policypb::{Access, Operation, resource};

    let manifest = r#"{
  "id": "shop",
  "policies": [
    {
      "name": "analytics-read-only",
      "subjects": ["resource_link"],
      "match": "self.resource.kind == Resource.Kind.CLICKHOUSE_DATABASE",
      "require": "self.operations.all(op, op == Operation.CLICKHOUSE_READ)",
      "message": "{self.service.name} writes {self.resource.id} ({self.access})"
    }
  ]
}"#;
    let files = [
        ("/app/encore.app.json", manifest),
        (
            "/app/events/encore.service.json",
            r#"{ "name": "events", "lang": "typescript" }"#,
        ),
        (
            "/app/events/db.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/clickhouse";

export const events = new Database("events", { tags: { data: "analytics" } });

export async function record(rows: unknown[]) {
  await events.insert("events", rows);
}
"#,
        ),
        (
            "/app/reports/encore.service.json",
            r#"{ "name": "reports", "lang": "typescript" }"#,
        ),
        (
            "/app/reports/api.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/clickhouse";

const events = Database.named("events");

export async function count() {
  return events.read().rawQueryRow("SELECT count() FROM events");
}
"#,
        ),
    ];
    let (_, diagnostics) = parse(&files);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        messages,
        ["policy violation in `analytics-read-only`: events writes \
             clickhouse_database:events (WRITE)"],
        "{diagnostics:#?}"
    );

    let mut db = Database::new();
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path)).unwrap();
            FileInput::new(*path, *text, role)
        })
        .collect();
    let ws = build_workspace(&mut db, inputs);
    let model = encore_parser::policy::build(&db, ws);
    let app = &model.app;
    let events = &app.resources["clickhouse_database:events"];
    assert_eq!(events.name, "events");
    assert_eq!(events.kind(), resource::Kind::ClickhouseDatabase);
    assert_eq!(events.effective_tags["data"], "analytics");
    assert!(matches!(
        events.details,
        Some(resource::Details::ClickhouseDatabase(_))
    ));

    let mut links: Vec<(&str, Vec<i32>, i32)> = app
        .resource_links
        .iter()
        .map(|l| {
            (
                l.service.as_ref().unwrap().name.as_str(),
                l.operations.clone(),
                l.access,
            )
        })
        .collect();
    links.sort();
    assert_eq!(
        links,
        [
            (
                "events",
                vec![
                    Operation::ClickhouseRead as i32,
                    Operation::ClickhouseWrite as i32
                ],
                Access::Write as i32
            ),
            (
                "reports",
                vec![Operation::ClickhouseRead as i32],
                Access::Read as i32
            ),
        ]
    );
}
