//! App config values as session inputs: the config files beside the configs
//! an app declares are read into the parse session, and each config's value
//! is a query over them and its declaration.

use std::fs;
use std::path::{Path, PathBuf};

use encore_appconfig::files::{self, ConfigKey, Decl, EnvType, Resolution, ServiceDir, Target};
use encore_parser::session::ParseSession;
use serde_json::json;

const CHECKOUT_TS: &str = "import { config, type Min } from \"@encore.dev/sdk/config\";\n\
interface Checkout { maxItems: number & Min<1>; }\n\
export const checkout = config<Checkout>(\"checkout\");\n";

const FLAGS_TS: &str = "import { config } from \"@encore.dev/sdk/config\";\n\
interface Flags { on?: boolean; }\n\
export const flags = config<Flags>(\"flags\", { scope: \"shared\" });\n";

fn write(root: &Path, path: &str, text: &str) -> PathBuf {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    path
}

/// An app whose service `orders` declares its own `checkout` and the shared
/// `flags`, with a base file for each.
fn write_app(root: &Path) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "orders/encore.service.json",
        r#"{ "name": "orders", "lang": "typescript" }"#,
    );
    write(root, "orders/checkout.ts", CHECKOUT_TS);
    write(root, "orders/flags.ts", FLAGS_TS);
    write(root, "orders/checkout.config.toml", "maxItems = 5\n");
    write(root, "flags.config.json", r#"{ "on": false }"#);
}

fn run_target() -> Target {
    Target {
        env_type: EnvType::Local,
        env_name: "local".into(),
        user_override: true,
    }
}

fn checkout() -> ConfigKey {
    ConfigKey {
        service: Some("orders".into()),
        name: "checkout".into(),
    }
}

fn value(r: &Resolution, key: &ConfigKey) -> serde_json::Value {
    r.get(key).expect("the config").value.clone()
}

/// The diagnostics, as their files (relative to `root`) and messages.
fn problems(root: &Path, r: &Resolution) -> Vec<String> {
    r.diagnostics
        .iter()
        .map(|d| {
            let mut d = d.clone();
            d.file = d.file.map(|f| f.strip_prefix(root).unwrap().to_path_buf());
            d.to_string()
        })
        .collect()
}

#[test]
fn an_edited_overlay_changes_the_value_without_a_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write_app(&root);
    let mut session = ParseSession::seed(root.clone());
    let r = session.config_values(&run_target());
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    assert_eq!(value(&r, &checkout()), json!({"maxItems": 5}));

    let overlay = write(&root, "orders/checkout.local.config.toml", "maxItems = 9\n");
    assert!(session.watch_filter().should_reload(&overlay));
    session.apply_changes(std::slice::from_ref(&overlay));
    assert_eq!(
        value(&session.config_values(&run_target()), &checkout()),
        json!({"maxItems": 9})
    );

    // A file the session holds already is read again as it is changed, and
    // no other: a new source file written beside it is not seen without a
    // change of its own, as it would be by a walk.
    write(&root, "orders/extra.ts", "export const x = 1;\n");
    write(
        &root,
        "orders/checkout.local.config.toml",
        "maxItems = 12\n",
    );
    session.apply_changes(std::slice::from_ref(&overlay));
    assert_eq!(
        value(&session.config_values(&run_target()), &checkout()),
        json!({"maxItems": 12})
    );
    assert!(
        !session
            .files_by_id()
            .iter()
            .any(|f| f.path.ends_with("extra.ts")),
        "nothing was walked"
    );

    // Gone, it no longer applies.
    fs::remove_file(&overlay).unwrap();
    session.apply_changes(std::slice::from_ref(&overlay));
    assert_eq!(
        value(&session.config_values(&run_target()), &checkout()),
        json!({"maxItems": 5})
    );
}

#[test]
fn an_invalid_edit_is_reported_until_it_is_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write_app(&root);
    let mut session = ParseSession::seed(root.clone());
    let base = root.join("orders/checkout.config.toml");

    fs::write(&base, "maxItems = 0\n").unwrap();
    session.apply_changes(std::slice::from_ref(&base));
    let r = session.config_values(&run_target());
    assert!(!r.is_valid());
    let problems = problems(&root, &r);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].starts_with(&format!(
            "{}:1:1: `maxItems`: must be at least 1",
            Path::new("orders").join("checkout.config.toml").display()
        )),
        "{problems:?}"
    );
    assert_eq!(session.config_check().diagnostics.len(), 1);

    fs::write(&base, "maxItems = 3\n").unwrap();
    session.apply_changes(std::slice::from_ref(&base));
    let r = session.config_values(&run_target());
    assert!(r.is_valid());
    assert!(r.diagnostics.is_empty(), "{:?}", r.diagnostics);
    assert_eq!(value(&r, &checkout()), json!({"maxItems": 3}));
}

#[test]
fn config_edits_follow_changes_to_the_source_schema() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write_app(&root);
    let mut session = ParseSession::seed(root.clone());
    let target = run_target();
    assert!(session.config_values(&target).is_valid());

    let base = write(&root, "orders/checkout.config.toml", "maxItems = 2\n");
    session.apply_changes(std::slice::from_ref(&base));
    assert_eq!(
        value(&session.config_values(&target), &checkout()),
        json!({"maxItems": 2})
    );

    let source = write(
        &root,
        "orders/checkout.ts",
        &CHECKOUT_TS.replace("Min<1>", "Min<3>"),
    );
    session.apply_changes(&[source]);
    let r = session.config_values(&target);
    assert!(!r.is_valid());
    assert!(
        problems(&root, &r)
            .iter()
            .any(|m| m.contains("must be at least 3"))
    );

    fs::write(&base, "maxItems = 3\n").unwrap();
    session.apply_changes(&[base]);
    let r = session.config_values(&target);
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    assert_eq!(value(&r, &checkout()), json!({"maxItems": 3}));
}

#[test]
fn a_user_override_is_read_though_gitignored_and_an_ignored_file_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write_app(&root);
    write(
        &root,
        ".gitignore",
        "*.user.config.*\n*.@scratch.config.*\n",
    );
    let user = write(&root, "orders/checkout.user.config.toml", "maxItems = 7\n");
    let scratch = write(
        &root,
        "orders/checkout.@scratch.config.toml",
        "maxItems = 0\n",
    );
    let session = ParseSession::seed(root.clone());
    let filter = session.watch_filter();
    assert!(filter.should_reload(&user));
    assert!(!filter.should_reload(&scratch));

    let r = session.config_values(&run_target());
    assert_eq!(value(&r, &checkout()), json!({"maxItems": 7}));
    // An overlay nobody commits is not one an environment of that name has.
    let scratch_env = Target {
        env_type: EnvType::Development,
        env_name: "scratch".into(),
        user_override: false,
    };
    let r = session.config_values(&scratch_env);
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    assert_eq!(value(&r, &checkout()), json!({"maxItems": 5}));

    // A process without a session reads the files as the session does.
    let services = [ServiceDir {
        name: "orders".into(),
        dir: root.join("orders"),
    }];
    let decls = [Decl {
        key: checkout(),
        schema: json!({
            "type": "object",
            "properties": {"maxItems": {"type": "integer", "minimum": 1}},
        }),
    }];
    let listing = encore_parser::config_values::read_listing(&root, &services, &decls);
    let listed: Vec<&Path> = listing.all().map(|f| f.path.as_path()).collect();
    assert_eq!(
        listed,
        [
            root.join("flags.config.json"),
            root.join("orders/checkout.config.toml"),
            root.join("orders/checkout.user.config.toml"),
        ]
    );
    let r = files::resolve(&listing, &root, &services, &decls, &run_target());
    assert_eq!(value(&r, &checkout()), json!({"maxItems": 7}));
}

#[test]
fn a_config_declared_later_has_its_files_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write_app(&root);
    let flags_ts = root.join("orders/flags.ts");
    fs::write(&flags_ts, "export const nothing = 1;\n").unwrap();
    let mut session = ParseSession::seed(root.clone());
    let flags = ConfigKey {
        service: None,
        name: "flags".into(),
    };
    assert!(session.config_values(&run_target()).get(&flags).is_none());

    fs::write(&flags_ts, FLAGS_TS).unwrap();
    session.apply_changes(std::slice::from_ref(&flags_ts));
    assert_eq!(
        value(&session.config_values(&run_target()), &flags),
        json!({"on": false})
    );
}

const CHECKOUT_PY: &str = r#"from dataclasses import dataclass
from encore.config import Config

@dataclass
class Checkout:
    max_items: int

checkout = Config[Checkout]("checkout")
"#;

const FLAGS_PY: &str = r#"from dataclasses import dataclass
from typing import Optional
from encore.config import Config

@dataclass
class Flags:
    on: Optional[bool] = None

flags = Config[Flags]("flags", scope="shared")
"#;

#[test]
fn only_the_config_whose_file_or_type_changed_recomputes() {
    use encore_parser::queries::FileRole;
    use encore_parser::testing::executed_queries;
    use encore_parser::{Database, FileInput, build_workspace, config_values};
    use salsa::Setter;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(&root, "orders/checkout.config.toml", "max_items = 5\n");
    write(&root, "flags.config.json", r#"{ "on": false }"#);
    let path = |p: &str| root.join(p).to_string_lossy().into_owned();
    let mut db = Database::with_event_log();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::app_manifest(path("encore.app.json"), r#"{ "id": "test-app" }"#),
            FileInput::new(
                path("pyproject.toml"),
                "[project]\nname = \"app\"\n",
                FileRole::PyProject,
            ),
            FileInput::encore_service(
                path("orders/encore.service.json"),
                r#"{ "name": "orders", "lang": "python" }"#,
            ),
            FileInput::python(path("orders/checkout.py"), CHECKOUT_PY),
            FileInput::python(path("orders/flags.py"), FLAGS_PY),
        ],
    );
    assert!(config_values::refresh(&mut db, ws, None, &|_| false));
    let r = config_values::config_values(&db, ws, run_target()).clone();
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    assert_eq!(r.configs.len(), 2);
    let first = executed_queries(&db, &db.take_events());
    let count = |ran: &[String], q: &str| ran.iter().filter(|r| *r == q).count();
    assert_eq!(count(&first, "config_value"), 2, "{first:?}");
    // Listed again with nothing changed, the inputs are left as they are.
    assert!(!config_values::refresh(&mut db, ws, None, &|_| false));
    db.take_events();

    // A config file's edit recomputes its config's value, and parses
    // nothing.
    write(&root, "orders/checkout.config.toml", "max_items = 6\n");
    config_values::refresh(&mut db, ws, None, &|_| false);
    let r = config_values::config_values(&db, ws, run_target()).clone();
    assert_eq!(value(&r, &checkout()), json!({"max_items": 6}));
    let ran = executed_queries(&db, &db.take_events());
    assert_eq!(count(&ran, "config_value"), 1, "{ran:?}");
    for q in ["parse", "module_items", "app_metadata", "declared_configs"] {
        assert_eq!(count(&ran, q), 0, "{q} must not re-run: {ran:?}");
    }

    // An edit to one config's type recomputes that config alone.
    let file = *ws
        .files(&db)
        .iter()
        .find(|f| f.path(&db).ends_with("checkout.py"))
        .unwrap();
    file.set_text(&mut db).to(CHECKOUT_PY.replace(
        "    max_items: int\n",
        "    max_items: int\n    note: str = \"\"\n",
    ));
    let r = config_values::config_values(&db, ws, run_target()).clone();
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    let ran = executed_queries(&db, &db.take_events());
    assert!(ran.iter().any(|q| q == "declared_configs"), "{ran:?}");
    assert_eq!(count(&ran, "config_value"), 1, "{ran:?}");
}
