use serde_json::json;

use super::*;
use crate::schema::{Document, Property, Schema};

struct App {
    dir: tempfile::TempDir,
}

impl App {
    fn new() -> Self {
        App {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn write(&self, path: &str, text: &str) -> &Self {
        let path = self.dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        self
    }

    fn resolve(&self, decls: &[Decl], target: &Target) -> Resolution {
        let services = [ServiceDir {
            name: "orders".into(),
            dir: "orders".into(),
        }];
        let listing = Listing::read(self.dir.path(), &services, decls, &|_| false);
        resolve(&listing, self.dir.path(), &services, decls, target)
    }

    fn rel(&self, d: &Diagnostic) -> String {
        let mut d = d.clone();
        d.file = d
            .file
            .map(|f| f.strip_prefix(self.dir.path()).unwrap().to_path_buf());
        d.to_string()
    }
}

fn checkout() -> Decl {
    Decl {
        key: ConfigKey {
            service: Some("orders".into()),
            name: "checkout".into(),
        },
        schema: Document {
            root: Schema::Object(vec![
                Property::new(
                    "max_items",
                    Schema::Integer {
                        min: Some(1),
                        max: None,
                    },
                    true,
                ),
                Property::new("currencies", Schema::array(Schema::string()), false),
                Property::new(
                    "promo",
                    Schema::Nullable(Box::new(Schema::Object(vec![
                        Property::new("code", Schema::string(), true),
                        Property::new("discount", Schema::integer(), true),
                    ]))),
                    false,
                ),
            ]),
            defs: Default::default(),
            description: None,
        }
        .to_json(),
    }
}

fn flags() -> Decl {
    Decl {
        key: ConfigKey {
            service: None,
            name: "flags".into(),
        },
        schema: Document {
            root: Schema::Object(vec![Property::new("new_checkout", Schema::Bool, false)]),
            defs: Default::default(),
            description: None,
        }
        .to_json(),
    }
}

fn target(env_type: EnvType, env_name: &str) -> Target {
    Target {
        env_type,
        env_name: env_name.into(),
        user_override: false,
    }
}

#[test]
fn file_names_say_config_overlay_and_format() {
    assert_eq!(
        classify("checkout.config.toml"),
        Some(("checkout".into(), Overlay::Base, Format::Toml))
    );
    assert_eq!(
        classify("checkout.production.config.json"),
        Some((
            "checkout".into(),
            Overlay::EnvType("production".into()),
            Format::Json
        ))
    );
    assert_eq!(
        classify("checkout.@prod-eu.config.json"),
        Some((
            "checkout".into(),
            Overlay::EnvName("prod-eu".into()),
            Format::Json
        ))
    );
    assert_eq!(
        classify("checkout.user.config.toml"),
        Some(("checkout".into(), Overlay::User, Format::Toml))
    );
    assert_eq!(classify("checkout.toml"), None);
    assert_eq!(classify("vite.config.ts"), None);
    assert_eq!(classify(".config.toml"), None);
    assert!(is_config_file(Path::new("/app/flags.user.config.json")));
    // A YAML one too: it is reported, so a change to it must be seen.
    assert!(is_config_file(Path::new("/app/flags.config.yaml")));
    assert_eq!(classify("flags.config.yaml"), None);
    assert!(is_config_file(Path::new(
        "/app/orders/checkout.config.toml"
    )));
    assert!(!is_config_file(Path::new("/app/orders/main.rs")));
}

/// The worked example: base, the production overlay, then the environment's
/// own; arrays replace, objects merge, `null` deletes.
#[test]
fn layers_merge_in_order() {
    let app = App::new();
    app.write(
        "orders/checkout.config.toml",
        "max_items = 50\ncurrencies = [\"USD\", \"EUR\"]\n[promo]\ncode = \"FALL26\"\ndiscount = 10\n",
    )
    .write(
        "orders/checkout.production.config.json",
        "{\"max_items\": 200, \"currencies\": [\"USD\", \"EUR\", \"GBP\"]}",
    )
    .write("orders/checkout.@prod-eu.config.json", "{\"promo\": null}")
    .write("orders/checkout.development.config.toml", "max_items = 3\n");

    let r = app.resolve(&[checkout()], &target(EnvType::Production, "prod-eu"));
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    let c = &r.configs[0];
    assert_eq!(
        c.value,
        json!({"max_items": 200, "currencies": ["USD", "EUR", "GBP"]})
    );
    assert_eq!(c.sources().count(), 3);

    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    assert_eq!(r.configs[0].value["max_items"], json!(50));
    assert_eq!(r.configs[0].value["promo"]["code"], json!("FALL26"));
}

#[test]
fn mistakes_are_reported_in_the_file_that_makes_them() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write(
            "orders/checkout.production.config.toml",
            "\nmax_items = 0\nmax_item = 3\n",
        );
    let r = app.resolve(&[checkout()], &target(EnvType::Production, "prod"));
    assert!(!r.is_valid());
    let got: Vec<String> = r.diagnostics.iter().map(|d| app.rel(d)).collect();
    assert_eq!(
        got,
        vec![
            "orders/checkout.production.config.toml:2:1: `max_items`: must be at least 1",
            "orders/checkout.production.config.toml:3:1: `max_item`: is not a field here; did you mean `max_items`?",
        ]
    );
}

#[test]
fn a_required_field_no_layer_sets_says_where_to_set_it() {
    let app = App::new();
    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    assert!(!r.configs[0].valid);
    assert_eq!(
        r.diagnostics[0].to_string(),
        "config `orders.checkout`: `max_items`: is required; set it in orders/checkout.config.toml"
    );

    // Written partly, it points at the nearest place a layer wrote.
    app.write(
        "orders/checkout.config.toml",
        "max_items = 1\n[promo]\ncode = \"X\"\n",
    );
    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    let got: Vec<String> = r.diagnostics.iter().map(|d| app.rel(d)).collect();
    assert_eq!(
        got,
        vec!["orders/checkout.config.toml:2:2: `promo.discount`: is required"]
    );
}

#[test]
fn shared_configs_live_at_the_app_root_and_user_overrides_apply_last() {
    let app = App::new();
    app.write("flags.config.json", "{\"new_checkout\": false}")
        .write("flags.user.config.toml", "new_checkout = true\n")
        .write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/checkout.local.config.toml", "max_items = 20\n")
        .write("orders/checkout.user.config.json", "{\"max_items\": 5}");
    let decls = [checkout(), flags()];
    let mut t = target(EnvType::Local, "local");
    t.user_override = true;
    let r = app.resolve(&decls, &t);
    assert!(r.is_valid(), "{:?}", r.diagnostics);
    assert_eq!(r.configs[0].value, json!({"max_items": 5}));
    assert_eq!(r.configs[0].sources().count(), 3);
    assert_eq!(r.configs[1].value, json!({"new_checkout": true}));

    // Not for a target that doesn't ask for it, such as a test run.
    let r = app.resolve(&decls, &target(EnvType::Test, "test"));
    assert_eq!(r.configs[0].value, json!({"max_items": 50}));
    assert_eq!(r.configs[1].value, json!({"new_checkout": false}));
}

#[test]
fn user_override_mistakes_point_into_the_override() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write(
            "orders/checkout.user.config.toml",
            "\nmax_items = \"lots\"\n",
        );
    let mut t = target(EnvType::Local, "local");
    t.user_override = true;
    let r = app.resolve(&[checkout()], &t);
    let got: Vec<String> = r.diagnostics.iter().map(|d| app.rel(d)).collect();
    assert_eq!(
        got,
        vec![
            "orders/checkout.user.config.toml:2:1: `max_items`: expected an integer, found a string"
        ]
    );
}

#[test]
fn other_tools_files_are_left_alone_but_typos_are_not() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/jest.config.json", "{\"preset\": \"ts-jest\"}")
        .write("orders/chekout.config.toml", "max_items = 1\n")
        .write("orders/checkout.prod.config.toml", "max_items = 1\n");
    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    let got: Vec<String> = r.diagnostics.iter().map(|d| app.rel(d)).collect();
    assert_eq!(
        got,
        vec![
            "orders/checkout.prod.config.toml: unknown environment type `prod`; use one of local, test, development, preview, production, `@<name>` for a specific environment, or `user` for local overrides",
            "orders/chekout.config.toml: no config named `chekout` is declared here; did you mean `checkout`?",
        ]
    );
    // A typo'd file is a warning; the misnamed overlay is an error.
    assert_eq!(r.diagnostics[1].severity, Severity::Warning);
}

#[test]
fn two_formats_for_one_layer_are_refused() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/checkout.config.json", "{\"max_items\": 50}");
    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    assert!(!r.is_valid());
    assert!(r.diagnostics[0].message.contains("duplicate layer"));
}

#[test]
fn a_syntax_error_says_where() {
    let app = App::new();
    app.write("orders/checkout.config.json", "{\n  \"max_items\": 5,\n}\n");
    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    assert!(!r.configs[0].valid);
    assert_eq!(
        app.rel(&r.diagnostics[0]),
        "orders/checkout.config.json:3:1: expected a string key"
    );
}

#[test]
fn each_value_says_which_layer_set_it() {
    let app = App::new();
    app.write(
        "orders/checkout.config.toml",
        "max_items = 50\ncurrencies = [\"USD\"]\n[promo]\ncode = \"A\"\ndiscount = 1\n",
    )
    .write(
        "orders/checkout.production.config.toml",
        "\n[promo]\ndiscount = 5\n",
    )
    .write(
        "orders/checkout.@eu.config.json",
        "{\"currencies\": [\"EUR\"], \"promo\": {}}",
    );
    let r = app.resolve(&[checkout()], &target(EnvType::Production, "eu"));
    let c = &r.configs[0];
    assert_eq!(
        c.layers
            .iter()
            .map(|l| l.overlay.clone())
            .collect::<Vec<_>>(),
        vec![
            Overlay::Base,
            Overlay::EnvType("production".into()),
            Overlay::EnvName("eu".into())
        ]
    );
    let origin = |p: &str| {
        c.origins
            .get(p)
            .map(|o| (o.layer, o.position.map(|p| p.line)))
    };
    assert_eq!(origin("/max_items"), Some((0, Some(1))));
    assert_eq!(origin("/currencies"), Some((2, Some(1))));
    assert_eq!(origin("/promo/code"), Some((0, Some(4))));
    // The empty object merged nothing, so `discount` is still production's.
    assert_eq!(origin("/promo/discount"), Some((1, Some(3))));
    assert_eq!(c.origins.len(), 4);
}

#[test]
fn each_layer_keeps_what_it_sets_and_where() {
    let app = App::new();
    app.write(
        "orders/checkout.config.toml",
        "max_items = 50\ncurrencies = [\"USD\"]\n[promo]\ncode = \"A\"\n",
    )
    .write(
        "orders/checkout.@eu.config.json",
        "{\"promo\": null, \"rates\": {}}",
    );
    let r = app.resolve(&[checkout()], &target(EnvType::Production, "eu"));
    let c = &r.configs[0];
    let leaves = |i: usize| {
        c.layers[i]
            .leaves()
            .into_iter()
            .map(|(p, pos)| (p, pos.map(|p| p.line)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        leaves(0),
        vec![
            ("/currencies".to_string(), Some(2)),
            ("/max_items".to_string(), Some(1)),
            ("/promo/code".to_string(), Some(4)),
        ]
    );
    // A null deletes and an empty object is set: both are the layer's.
    assert_eq!(
        leaves(1),
        vec![
            ("/promo".to_string(), Some(1)),
            ("/rates".to_string(), Some(1)),
        ]
    );
    assert_eq!(c.layers[1].value["promo"], serde_json::Value::Null);
}

#[test]
fn a_deleted_value_has_no_origin() {
    let app = App::new();
    app.write(
        "orders/checkout.config.toml",
        "max_items = 50\n[promo]\ncode = \"A\"\ndiscount = 1\n",
    )
    .write("orders/checkout.@eu.config.json", "{\"promo\": null}");
    let r = app.resolve(&[checkout()], &target(EnvType::Production, "eu"));
    assert_eq!(
        r.configs[0].origins.keys().collect::<Vec<_>>(),
        vec!["/max_items"]
    );
}

#[test]
fn replacing_a_subtree_preserves_nearby_origins() {
    let base = json!({
        "a": {"": 1, "b": {"c": 2}},
        "a.": 3, "a0": 4, "a/b": 5,
        "~": {"a/b": 6}, "list": [7], "scalar": 8
    });
    let overlay = json!({"a": [9], "~": null, "list": {"x": 10}, "scalar": 11});
    let mut origins = BTreeMap::new();
    let positions = Positions::default();
    record_origins(&mut origins, &json!({}), &base, "", 0, &positions);
    record_origins(&mut origins, &base, &overlay, "", 1, &positions);
    let layers: Vec<_> = origins.iter().map(|(p, o)| (p.as_str(), o.layer)).collect();
    assert_eq!(
        layers,
        [
            ("/a", 1),
            ("/a.", 0),
            ("/a0", 0),
            ("/a~1b", 0),
            ("/list/x", 1),
            ("/scalar", 1)
        ]
    );

    let mut merged = base;
    merge_patch(&mut merged, &overlay);
    record_origins(&mut origins, &merged, &json!(false), "", 2, &positions);
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[""].layer, 2);
}

#[test]
fn a_check_covers_every_environment_type_and_named_environment() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/checkout.production.config.toml", "max_items = 0\n")
        .write("orders/checkout.preview.config.toml", "max_items = 0\n")
        .write("orders/checkout.@eu.config.toml", "max_items = \"many\"\n")
        .write("orders/checkout.user.config.toml", "max_itemz = 1\n");
    let services = [ServiceDir {
        name: "orders".into(),
        dir: "orders".into(),
    }];
    let listing = Listing::read(app.dir.path(), &services, &[checkout()], &|_| false);
    let check = check(&listing, app.dir.path(), &services, &[checkout()]);
    assert_eq!(
        check.environments,
        vec![
            "local",
            "test",
            "development",
            "preview",
            "production",
            "@eu"
        ]
    );
    assert!(!check.is_valid());
    let got: Vec<(String, Vec<String>)> = check
        .diagnostics
        .iter()
        .map(|(d, envs)| (app.rel(d), envs.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "orders/checkout.user.config.toml:1:1: `max_itemz`: is not a field here; did you mean `max_items`?".to_string(),
                vec!["local".to_string()]
            ),
            (
                "orders/checkout.preview.config.toml:1:1: `max_items`: must be at least 1".to_string(),
                vec!["preview".to_string()]
            ),
            (
                "orders/checkout.production.config.toml:1:1: `max_items`: must be at least 1".to_string(),
                vec!["production".to_string()]
            ),
            (
                "orders/checkout.@eu.config.toml:1:1: `max_items`: expected an integer, found a string".to_string(),
                vec!["@eu".to_string()]
            ),
        ]
    );
}

/// What a check finds, with each problem's file relative to the app.
fn checked(app: &App) -> Vec<(String, Vec<String>)> {
    let services = [ServiceDir {
        name: "orders".into(),
        dir: "orders".into(),
    }];
    let listing = Listing::read(app.dir.path(), &services, &[checkout()], &|_| false);
    check(&listing, app.dir.path(), &services, &[checkout()])
        .diagnostics
        .iter()
        .map(|(d, envs)| (app.rel(d), envs.clone()))
        .collect()
}

#[test]
fn a_named_environment_is_checked_with_the_type_overlay_it_could_have() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "currencies = [\"USD\"]\n")
        .write("orders/checkout.production.config.toml", "max_items = 5\n")
        .write(
            "orders/checkout.@prod-eu.config.toml",
            "currencies = [\"EUR\"]\n",
        );
    // prod-eu may well be a production environment, which sets max_items.
    assert_eq!(
        checked(&app),
        vec![(
            "orders/checkout.config.toml:1:1: `max_items`: is required".to_string(),
            vec![
                "local".to_string(),
                "test".to_string(),
                "development".to_string(),
                "preview".to_string()
            ]
        )]
    );
}

#[test]
fn a_named_environment_wrong_whatever_its_type_is_reported() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "currencies = [\"USD\"]\n")
        .write(
            "orders/checkout.production.config.toml",
            "currencies = []\n",
        )
        .write(
            "orders/checkout.@prod-eu.config.toml",
            "currencies = [\"EUR\"]\n",
        );
    let required = |file: &str, envs: &[&str]| {
        (
            format!("orders/{file}:1:1: `max_items`: is required"),
            envs.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        checked(&app),
        vec![
            required(
                "checkout.config.toml",
                &["local", "test", "development", "preview"]
            ),
            required("checkout.production.config.toml", &["production"]),
            required("checkout.@prod-eu.config.toml", &["@prod-eu"]),
        ]
    );

    // Each type finds it somewhere else: each finding is reported for it.
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 5\n")
        .write(
            "orders/checkout.development.config.toml",
            "[promo]\ncode = \"A\"\n",
        )
        .write(
            "orders/checkout.preview.config.toml",
            "[promo]\ncode = \"B\"\n",
        )
        .write(
            "orders/checkout.production.config.toml",
            "[promo]\ndiscount = 10\n",
        )
        .write(
            "orders/checkout.@prod-eu.config.toml",
            "currencies = [\"EUR\"]\n",
        );
    let named: Vec<String> = checked(&app)
        .into_iter()
        .filter(|(_, envs)| envs.contains(&"@prod-eu".to_string()))
        .map(|(d, _)| d)
        .collect();
    assert_eq!(
        named,
        vec![
            "orders/checkout.development.config.toml:1:2: `promo.discount`: is required",
            "orders/checkout.preview.config.toml:1:2: `promo.discount`: is required",
            "orders/checkout.production.config.toml:1:2: `promo.code`: is required",
        ]
    );
}

#[test]
fn a_yaml_config_file_is_reported_not_ignored() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/checkout.production.config.yaml", "max_items: 5\n")
        .write("orders/docker-compose.yaml", "services: {}\n");
    let r = app.resolve(&[checkout()], &target(EnvType::Local, "local"));
    assert!(!r.is_valid());
    let got: Vec<String> = r.diagnostics.iter().map(|d| app.rel(d)).collect();
    assert_eq!(
        got,
        vec![
            "orders/checkout.production.config.yaml: config files must be TOML or JSON, not YAML; rename to `checkout.production.config.toml` or use `.json`"
        ]
    );
}

#[test]
fn an_ignored_file_is_not_listed_but_a_user_override_is() {
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/checkout.@eu.config.toml", "max_items = 5\n")
        .write("orders/checkout.user.config.toml", "max_items = 9\n")
        .write("orders/main.rs", "");
    let ignored = |p: &Path| {
        let name = p.file_name().unwrap().to_str().unwrap();
        name.contains(".@eu.") || name.contains(".user.")
    };
    let listed: Vec<String> = list_dir(&app.dir.path().join("orders"), &ignored)
        .iter()
        .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        listed,
        ["checkout.config.toml", "checkout.user.config.toml"]
    );
    assert!(is_user_override(Path::new(
        "orders/checkout.user.config.json"
    )));
    assert!(!is_user_override(Path::new("orders/user.config.json")));
}

#[test]
fn a_configs_files_say_which_the_resolver_does_not_read() {
    // Two files of one layer: the one the resolver refuses gives way to the
    // one it reads.
    let app = App::new();
    app.write("orders/checkout.config.toml", "max_items = 50\n")
        .write("orders/checkout.config.json", "{\"max_items\": 50}")
        .write("orders/checkout.production.config.toml", "max_items = 9\n");
    let services = [ServiceDir {
        name: "orders".into(),
        dir: "orders".into(),
    }];
    let decls = [checkout()];
    let listing = Listing::read(app.dir.path(), &services, &decls, &|_| false);
    let files = config_files(&listing, app.dir.path(), &services, &decls);
    let unread: Vec<(String, Option<Unread>)> = files
        .iter()
        .map(|f| {
            let rel = |p: &Path| p.strip_prefix(app.dir.path()).unwrap().to_path_buf();
            (
                rel(&f.path).to_string_lossy().into_owned(),
                f.unread
                    .clone()
                    .map(|Unread::LayerIn(p)| Unread::LayerIn(rel(&p))),
            )
        })
        .collect();
    assert_eq!(
        unread,
        [
            (
                "orders/checkout.config.json".to_string(),
                Some(Unread::LayerIn("orders/checkout.config.toml".into()))
            ),
            ("orders/checkout.config.toml".to_string(), None),
            ("orders/checkout.production.config.toml".to_string(), None),
        ]
    );
    let r = app.resolve(&decls, &target(EnvType::Local, "local"));
    assert_eq!(
        r.diagnostics.iter().map(|d| app.rel(d)).collect::<Vec<_>>(),
        [
            "orders/checkout.config.json: duplicate layer for config `checkout` (already defined in checkout.config.toml); keep only one"
        ]
    );
}
