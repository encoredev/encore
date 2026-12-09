//! Rust configs: declarations, the schema derived from each one's type, what
//! is refused and where, secret fields, usage and the metadata.

use encore_parser::ir::{ConfigScope, Diagnostic, ErrorCode, Resource};
use encore_parser::queries::FileRole;
use encore_parser::testing::native_path;
use encore_parser::{FileInput, app_metadata_to_proto, parse_app, parse_app_with_usage};
use serde_json::{Value, json};

const SERVICE: &str = r#"{ "name": "orders", "lang": "rust" }"#;

fn service_files(src: &str) -> Vec<FileInput> {
    vec![
        FileInput::encore_service(native_path("/app/orders/encore.service.json"), SERVICE),
        FileInput::rust(native_path("/app/orders/src/main.rs"), src),
    ]
}

/// The first config's schema, as JSON, and the diagnostics.
fn schema_of(files: Vec<FileInput>) -> (Option<Value>, Vec<Diagnostic>) {
    let (meta, diagnostics) = parse_app(files);
    let schema = meta.resources.iter().find_map(|r| match &r.resource {
        Resource::Config(c) => c
            .json_schema
            .as_deref()
            .map(|s| serde_json::from_str(s).unwrap()),
        _ => None,
    });
    (schema, diagnostics)
}

/// The schema of the one config `src` declares, which must have no
/// diagnostics. `$schema` is dropped, for brevity.
fn schema(src: &str) -> Value {
    let (schema, diagnostics) = schema_of(service_files(src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut schema = schema.expect("a schema");
    schema.as_object_mut().unwrap().remove("$schema");
    schema
}

/// The diagnostics of `src`, as `line: message`.
fn errors(src: &str) -> Vec<String> {
    let (_, diagnostics) = schema_of(service_files(src));
    diagnostics
        .iter()
        .map(|d| {
            let line = d
                .range
                .map(|r| src[..r.lo as usize].matches('\n').count() + 1)
                .unwrap_or(0);
            format!("{line}: {}", d.message)
        })
        .collect()
}

const PRELUDE: &str = "use std::collections::{BTreeMap, HashMap, HashSet};\n\
use encore::config::{Config, ConfigType, Duration};\n\
use serde::Deserialize;\n";

#[test]
fn scalars_containers_and_what_is_required() {
    let src = format!(
        r#"{PRELUDE}
/// What checkout allows.
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    /// Most items one order may hold.
    max_items: u32,
    enabled: bool,
    ratio: f64,
    small: i8,
    name: String,
    initial: char,
    label: Box<str>,
    promo_code: Option<String>,
    currencies: Vec<String>,
    regions: HashSet<String>,
    limits: HashMap<String, u16>,
    sorted: BTreeMap<String, bool>,
    extra: serde_json::Value,
    timeout: Duration,
    #[serde(default)]
    retries: u8,
    #[serde(skip)]
    cache: Vec<u8>,
    #[serde(rename = "type")]
    kind: String,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    assert_eq!(
        schema(&src),
        json!({
            "description": "What checkout allows.",
            "type": "object",
            "properties": {
                "max_items": {"type": "integer", "minimum": 0, "maximum": 4294967295u64, "description": "Most items one order may hold."},
                "enabled": {"type": "boolean"},
                "ratio": {"type": "number"},
                "small": {"type": "integer", "minimum": -128, "maximum": 127},
                "name": {"type": "string"},
                "initial": {"type": "string", "minLength": 1, "maxLength": 1},
                "label": {"type": "string"},
                "promo_code": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "currencies": {"type": "array", "items": {"type": "string"}},
                "regions": {"type": "array", "items": {"type": "string"}, "uniqueItems": true},
                "limits": {"type": "object", "additionalProperties": {"type": "integer", "minimum": 0, "maximum": 65535}},
                "sorted": {"type": "object", "additionalProperties": {"type": "boolean"}},
                "extra": {},
                "timeout": {"type": "string", "x-encore-format": "duration", "pattern": encore_appconfig::schema::DURATION_PATTERN},
                "retries": {"type": "integer", "minimum": 0, "maximum": 255},
                "type": {"type": "string"},
            },
            "required": ["max_items", "enabled", "ratio", "small", "name", "initial", "label", "currencies", "regions", "limits", "sorted", "extra", "timeout", "type"],
            "additionalProperties": false,
        })
    );
}

#[test]
fn rename_all_and_container_default() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
#[serde(rename_all = "camelCase", default)]
struct Flags {{
    new_checkout: bool,
    max_cart_size: u8,
}}

static FLAGS: Config<Flags> = Config::new("flags");
"#
    );
    let s = schema(&src);
    let mut keys: Vec<_> = s["properties"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["maxCartSize", "newCheckout"]);
    assert!(s.get("required").is_none());
}

#[test]
fn nested_and_recursive_types_go_in_defs() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    promo: Option<Promo>,
    menu: Node,
}}

#[derive(Deserialize)]
struct Promo {{
    code: String,
}}

#[derive(Deserialize)]
struct Node {{
    name: String,
    children: Vec<Node>,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let s = schema(&src);
    assert_eq!(
        s["properties"]["promo"],
        json!({"anyOf": [{"$ref": "#/$defs/Promo"}, {"type": "null"}]})
    );
    assert_eq!(s["properties"]["menu"], json!({"$ref": "#/$defs/Node"}));
    assert_eq!(
        s["$defs"]["Node"]["properties"]["children"]["items"],
        json!({"$ref": "#/$defs/Node"})
    );
    assert_eq!(s["$defs"]["Promo"]["required"], json!(["code"]));
}

#[test]
fn recursion_through_a_newtype_or_an_alias_of_a_struct_is_a_definition() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize)]
struct Tree(Vec<Tree>);

type Next = Option<Box<Item>>;

#[derive(Deserialize)]
struct Item {{
    name: String,
    next: Next,
}}

#[derive(Deserialize, ConfigType)]
struct Menu {{
    tree: Tree,
    first: Item,
}}

static MENU: Config<Menu> = Config::new("menu");
"#
    );
    let s = schema(&src);
    assert_eq!(s["properties"]["tree"], json!({"$ref": "#/$defs/Tree"}));
    assert_eq!(
        s["$defs"]["Tree"],
        json!({"type": "array", "items": {"$ref": "#/$defs/Tree"}})
    );
    assert_eq!(
        s["$defs"]["Item"]["properties"]["next"],
        json!({"anyOf": [{"$ref": "#/$defs/Item"}, {"type": "null"}]})
    );
}

#[test]
fn a_type_without_end_is_refused_and_does_not_overflow() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    a: A,
    b: B,
    c: C<u8>,
    p: P<u8>,
}}

type A = Vec<A>;
type B = Option<HashMap<String, Box<B>>>;
type C<T> = Vec<C<Option<T>>>;

#[derive(Deserialize)]
struct P<T> {{
    value: T,
    next: Option<Box<P<Vec<T>>>>,
    other: Option<Box<P<Option<T>>>>,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let got = errors(&src);
    let has = |line: usize, text: &str| {
        assert!(
            got.iter()
                .any(|e| e.starts_with(&format!("{line}: ")) && e.contains(text)),
            "no error at {line} containing {text:?}: {got:#?}"
        )
    };
    has(13, "type alias `A` cannot be recursive");
    has(14, "type alias `B` cannot be recursive");
    has(15, "type alias `C` cannot be recursive");
    has(20, "nests too deeply");
}

#[test]
fn generics_newtypes_aliases_and_transparent_structs() {
    let src = format!(
        r#"{PRELUDE}
type Cents = u64;

#[derive(Deserialize)]
struct Tiered<T> {{
    low: T,
    high: T,
}}

#[derive(Deserialize)]
struct Sku(String);

#[derive(Deserialize)]
#[serde(transparent)]
struct Percent {{
    value: u8,
}}

#[derive(Deserialize, ConfigType)]
struct Pricing {{
    shipping: Tiered<Cents>,
    sku: Sku,
    discount: Percent,
}}

static PRICING: Config<Pricing> = Config::new("pricing");
"#
    );
    let s = schema(&src);
    let cents = json!({"type": "integer", "minimum": 0, "maximum": u64::MAX});
    assert_eq!(
        s["properties"]["shipping"],
        json!({"$ref": "#/$defs/Tiered_Cents"})
    );
    assert_eq!(s["$defs"]["Tiered_Cents"]["properties"]["low"], cents);
    assert_eq!(s["properties"]["sku"], json!({"type": "string"}));
    assert_eq!(
        s["properties"]["discount"],
        json!({"type": "integer", "minimum": 0, "maximum": 255})
    );
}

#[test]
fn enums_in_each_representation() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {{
    Off,
    EveryoneOn,
}}

#[derive(Deserialize)]
enum Rollout {{
    Off,
    Percent(u8),
    Users {{ ids: Vec<String> }},
}}

#[derive(Deserialize)]
struct Card {{
    last4: String,
}}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Payment {{
    Cash,
    Card(Card),
    Invoice {{ days: u16 }},
}}

#[derive(Deserialize)]
#[serde(tag = "t", content = "c")]
enum Limit {{
    None,
    Max(u32),
}}

#[derive(Deserialize, ConfigType)]
struct Flags {{
    mode: Mode,
    rollout: Rollout,
    payment: Payment,
    limit: Limit,
}}

static FLAGS: Config<Flags> = Config::new("flags");
"#
    );
    let s = schema(&src);
    assert_eq!(s["$defs"]["Mode"], json!({"enum": ["off", "everyone_on"]}));
    assert_eq!(
        s["$defs"]["Rollout"],
        json!({"oneOf": [
            {"const": "Off"},
            {"type": "object", "properties": {"Percent": {"type": "integer", "minimum": 0, "maximum": 255}}, "required": ["Percent"], "additionalProperties": false},
            {"type": "object", "properties": {"Users": {
                "type": "object",
                "properties": {"ids": {"type": "array", "items": {"type": "string"}}},
                "required": ["ids"],
                "additionalProperties": false,
            }}, "required": ["Users"], "additionalProperties": false},
        ]})
    );
    assert_eq!(
        s["$defs"]["Payment"]["oneOf"][1],
        json!({"type": "object", "properties": {"kind": {"const": "card"}, "last4": {"type": "string"}}, "required": ["kind", "last4"], "additionalProperties": false})
    );
    assert_eq!(
        s["$defs"]["Limit"]["oneOf"][1],
        json!({"type": "object", "properties": {"t": {"const": "Max"}, "c": {"type": "integer", "minimum": 0, "maximum": 4294967295u64}}, "required": ["t", "c"], "additionalProperties": false})
    );

    // The validator agrees with what serde reads.
    let schema = Value::Object(s.as_object().unwrap().clone());
    let ok = json!({"mode": "everyone_on", "rollout": {"Percent": 10}, "payment": {"kind": "invoice", "days": 30}, "limit": {"t": "None"}});
    assert_eq!(
        encore_appconfig::validate(&schema, &ok, encore_appconfig::Mode::Full),
        vec![]
    );
    let bad = json!({"mode": "on", "rollout": "Users", "payment": {"kind": "card"}, "limit": {"t": "Max"}});
    assert_eq!(
        encore_appconfig::validate(&schema, &bad, encore_appconfig::Mode::Full).len(),
        4
    );
}

#[test]
fn constraints_narrow_the_schema() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    #[config(min = 1, max = 500)]
    max_items: u32,
    #[config(min = -1.5, max = 2)]
    ratio: f32,
    #[config(min_len = 2, max_len = 8, pattern = "^[A-Z]+$")]
    code: Option<String>,
    #[config(min_items = 1, max_items = 3)]
    currencies: Vec<String>,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let s = schema(&src);
    assert_eq!(
        s["properties"]["max_items"],
        json!({"type": "integer", "minimum": 1, "maximum": 500})
    );
    assert_eq!(
        s["properties"]["ratio"],
        json!({"type": "number", "minimum": -1.5, "maximum": 2.0})
    );
    assert_eq!(
        s["properties"]["code"],
        json!({"anyOf": [{"type": "string", "minLength": 2, "maxLength": 8, "pattern": "^[A-Z]+$"}, {"type": "null"}]})
    );
    assert_eq!(s["properties"]["currencies"]["minItems"], json!(1));
    assert_eq!(s["properties"]["currencies"]["maxItems"], json!(3));
}

#[test]
fn an_f32_holds_only_what_an_f32_holds() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    ratio: f32,
    #[config(min = 0.5)]
    floor: f32,
    wide: f64,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let s = schema(&src);
    // The schema's JSON round-trips a float to within an f64 ulp or two,
    // which an f32 can't see.
    let bounds = |v: &Value| {
        assert_eq!(v["type"], "number");
        (
            v["minimum"].as_f64().map(|n| n as f32),
            v["maximum"].as_f64().map(|n| n as f32),
        )
    };
    let props = &s["properties"];
    assert_eq!(bounds(&props["ratio"]), (Some(-f32::MAX), Some(f32::MAX)));
    assert_eq!(bounds(&props["floor"]), (Some(0.5), Some(f32::MAX)));
    assert_eq!(props["wide"], json!({"type": "number"}));
    let mode = encore_appconfig::Mode::Full;
    let ok = json!({"ratio": 1.5, "floor": 1, "wide": 1e39});
    assert!(encore_appconfig::validate(&s, &ok, mode).is_empty());
    let bad = json!({"ratio": 1e39, "floor": 1, "wide": 0});
    assert_eq!(encore_appconfig::validate(&s, &bad, mode).len(), 1);
}

#[test]
fn an_f32_bound_past_what_it_holds_is_refused() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    #[config(max = 1e39)]
    ratio: f32,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let got = errors(&src);
    assert!(
        got.iter()
            .any(|e| e.contains("1e39 is outside the range of the field's type")),
        "{got:#?}"
    );
}

#[test]
fn constraints_that_do_not_fit_are_reported() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    #[config(min = -1)]
    a: u32,
    #[config(min_len = 1)]
    b: u32,
    #[config(pattern = "[")]
    c: String,
    #[config(min = 1.5)]
    d: u8,
    #[config(maximum = 3)]
    e: u8,
    #[config(min = 5, max = 1)]
    f: u8,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let got = errors(&src);
    let has = |line: usize, text: &str| {
        assert!(
            got.iter()
                .any(|e| e.starts_with(&format!("{line}: ")) && e.contains(text)),
            "no error at {line} containing {text:?}: {got:#?}"
        )
    };
    has(
        7,
        "-1 is outside the range of the field's type (0 to 4294967295)",
    );
    has(9, "`min_len` does not apply to an integer");
    has(11, "the pattern is not a valid regex");
    has(13, "integer bounds must be integers");
    has(15, "`maximum` is not a config constraint");
    has(18, "`min` (5) is above `max` (1)");
}

#[test]
fn what_cannot_be_described_is_refused_where_it_is() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    a: std::time::Duration,
    b: &'static str,
    c: i128,
    d: NoDerive,
    e: Untagged,
    #[serde(deserialize_with = "parse")]
    f: String,
    #[serde(alias = "gee")]
    g: String,
    h: url::Url,
    i: (u8, u8),
    j: Missing,
    k: HashMap<u32, String>,
}}

struct NoDerive {{ x: u8 }}

#[derive(Deserialize)]
#[serde(untagged)]
enum Untagged {{ A(u8), B(String) }}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let got = errors(&src);
    let has = |line: usize, text: &str| {
        assert!(
            got.iter()
                .any(|e| e.starts_with(&format!("{line}: ")) && e.contains(text)),
            "no error at {line} containing {text:?}: {got:#?}"
        )
    };
    has(7, "use `encore::config::Duration`");
    has(8, "borrows its data");
    has(9, "wider than a JSON number");
    has(22, "does not derive serde's `Deserialize`");
    has(26, "is untagged");
    has(12, "`serde(deserialize_with)`");
    has(14, "`serde(alias)`");
    has(16, "Encore cannot find `url::Url`");
    has(17, "a tuple is not supported");
    has(18, "Encore cannot find `Missing`");
    has(19, "keys must be strings");
}

#[test]
fn a_map_keyed_by_something_narrower_than_a_string_is_refused() {
    // A config file's map keys are checked as any string, so a `char` key
    // would pass validation and then fail to deserialize.
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize, ConfigType)]
struct Checkout {{
    by_initial: HashMap<char, String>,
    by_name: BTreeMap<String, String>,
}}

static CHECKOUT: Config<Checkout> = Config::new("checkout");
"#
    );
    let got = errors(&src);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert!(
        got[0].starts_with("7: ") && got[0].contains("keys must be `String`s"),
        "{got:#?}"
    );
}

#[test]
fn secret_fields_read_a_secret_of_the_configs_scope() {
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Payments {
    endpoint: String,
    #[config(secret = "StripeKey")]
    api_key: Secret,
    #[config(secret = "WebhookSecret")]
    webhook: Option<Secret>,
}

static PAYMENTS: Config<Payments> = Config::new("payments");
static STRIPE_KEY: Secret = Secret::new("StripeKey");
static WEBHOOK: Secret = Secret::new("WebhookSecret");
"#;
    let s = schema(src);
    // A service's own config reads the service's own secrets.
    assert_eq!(
        s["properties"]["api_key"]["x-encore-secret"],
        json!("StripeKey")
    );
    assert!(
        !s["required"]
            .as_array()
            .unwrap()
            .contains(&json!("api_key"))
    );

    let (meta, diagnostics) = parse_app(service_files(src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let config = meta
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::Config(c) => Some(c),
            _ => None,
        })
        .unwrap();
    let mut fields: Vec<_> = config
        .secret_fields
        .iter()
        .map(|f| (f.name.as_str(), f.field.as_str()))
        .collect();
    fields.sort_by_key(|f| f.0);
    assert_eq!(
        fields,
        [("StripeKey", "api_key"), ("WebhookSecret", "webhook"),]
    );

    // The fields declare nothing: `encore secret set` is pointed at the
    // statics.
    let mut db = encore_parser::Database::new();
    let ws = encore_parser::build_workspace(&mut db, service_files(src));
    let decls = encore_parser::secrets::declarations(&db, ws);
    let mut found: Vec<_> = decls.iter().map(|d| (d.name.as_str(), d.line)).collect();
    found.sort();
    assert_eq!(found, [("StripeKey", 15), ("WebhookSecret", 16)]);
}

#[test]
fn a_secret_field_reads_a_declared_secret_of_its_configs_scope() {
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Keys {
    #[config(secret = "Key")]
    key: Secret,
}

static OWN: Config<Keys> = Config::new("own");
static SHARED: Config<Keys> = Config::new("shared").shared();
static GLOBAL: Config<Keys> = Config::new("global").global();
static KEY: Secret = Secret::new("Key").shared();
"#;
    let got = errors(src);
    // The shared config finds its shared secret; the service's own config
    // and the global one find none of their scope.
    assert_eq!(got.len(), 2, "{got:#?}");
    assert!(
        got.iter().any(|e| e.starts_with("7: ")
            && e.contains("config \"own\" references undeclared service-scoped secret \"Key\" in service \"orders\"")
            && e.contains("secrets::Secret::new")),
        "{got:#?}"
    );
    assert!(
        got.iter().any(|e| e.starts_with("7: ")
            && e.contains("config \"global\" references undeclared global secret \"Key\"")
            && e.contains("secrets::Secret::new(…).global()")),
        "{got:#?}"
    );
}

#[test]
fn secret_fields_must_say_which_secret_and_be_secrets() {
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Shared {
    a: Secret,
    #[config(secret = "Key")]
    b: String,
    #[config(secret = "Key")]
    d: Vec<Secret>,
}

static SHARED: Config<Shared> = Config::new("shared").shared();
static KEY: Secret = Secret::new("Key").shared();
"#;
    let got = errors(src);
    let has = |line: usize, text: &str| {
        assert!(
            got.iter()
                .any(|e| e.starts_with(&format!("{line}: ")) && e.contains(text)),
            "no error at {line} containing {text:?}: {got:#?}"
        )
    };
    has(7, "add `#[config(secret = \"Name\")]`");
    has(8, "can only be used on an `encore::secrets::Secret` field");
    has(11, "cannot be inside a list");
}

#[test]
fn a_secret_is_read_by_a_field_not_the_whole_value() {
    let src = r#"use encore::config::Config;
use encore::secrets::Secret;

static KEY: Config<Secret> = Config::new("key");
"#;
    let got = errors(src);
    assert!(
        got.iter().any(|e| e.starts_with("4: ")
            && e.contains("a config cannot be a bare `Secret`: put it in a struct field instead")),
        "{got:#?}"
    );
}

#[test]
fn secret_fields_are_not_inside_enums_or_collections() {
    // Each variant's own field, a newtype variant of a struct holding one,
    // and a list of a struct holding one (lowered before, at `card`).
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize)]
struct Card {
    #[config(secret = "StripeKey")]
    api_key: Secret,
}

#[derive(Deserialize)]
#[serde(tag = "kind")]
enum Payment {
    Card {
        #[config(secret = "StripeKey")]
        api_key: Secret,
    },
    Saved(Card),
    None,
}

#[derive(Deserialize, ConfigType)]
struct Payments {
    payment: Payment,
    card: Card,
    cards: Vec<Card>,
    by_region: std::collections::HashMap<String, Card>,
}

static PAYMENTS: Config<Payments> = Config::new("payments");
static STRIPE_KEY: Secret = Secret::new("StripeKey");
"#;
    let got = errors(src);
    let has = |line: usize, text: &str| {
        assert!(
            got.iter()
                .any(|e| e.starts_with(&format!("{line}: ")) && e.contains(text)),
            "no error at {line} containing {text:?}: {got:#?}"
        )
    };
    has(15, "a secret field cannot be inside an enum");
    has(18, "a secret field cannot be inside an enum");
    has(26, "cannot be inside a list");
    has(27, "cannot be inside a map");
}

#[test]
fn a_recursive_type_does_not_hide_a_secret_field_in_a_collection() {
    // `Node` is still being lowered where `Vec<Node>` is, so only a look
    // once every definition is in finds the secret field the list holds.
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Node {
    children: Vec<Node>,
    #[config(secret = "ApiKey")]
    api_key: Secret,
}

#[derive(Deserialize, ConfigType)]
struct Tree {
    #[config(secret = "ApiKey")]
    api_key: Secret,
    branches: std::collections::HashMap<String, Tree>,
}

static MENU: Config<Node> = Config::new("menu");
static TREE: Config<Tree> = Config::new("tree");
static API_KEY: Secret = Secret::new("ApiKey");
"#;
    let got = errors(src);
    assert_eq!(
        got,
        [
            "19: secret fields cannot be nested inside a list (`Node.children` contains a secret field)",
            "20: secret fields cannot be nested inside a map (`Tree.branches` contains a secret field)",
        ]
    );

    // Recursion that holds no secret field is a type like any other.
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize)]
struct Node {
    name: String,
    children: Vec<Node>,
}

#[derive(Deserialize, ConfigType)]
struct Menu {
    root: Node,
    #[config(secret = "ApiKey")]
    api_key: Secret,
}

static MENU: Config<Menu> = Config::new("menu");
static API_KEY: Secret = Secret::new("ApiKey");
"#;
    assert_eq!(errors(src), Vec::<String>::new());
}

#[test]
fn a_recursive_type_holding_a_secret_field_is_refused() {
    // A secret field at every depth of a value, which the runtime can't put
    // a placeholder at: directly, and through a list the type's own
    // lowering can't yet see a secret in.
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Node {
    left: Option<Box<Node>>,
    #[config(secret = "Key")]
    key: Secret,
}

#[derive(Deserialize)]
struct Tree {
    children: Vec<Tree>,
    #[config(secret = "Key")]
    key: Secret,
}

#[derive(Deserialize, ConfigType)]
struct Forest {
    tree: Tree,
}

static NODE: Config<Node> = Config::new("node");
static FOREST: Config<Forest> = Config::new("forest");
static KEY: Secret = Secret::new("Key");
"#;
    let (meta, diagnostics) = parse_app(service_files(src));
    let got: Vec<String> = diagnostics
        .iter()
        .map(|d| {
            let line = d
                .range
                .map(|r| src[..r.lo as usize].matches('\n').count() + 1)
                .unwrap_or(0);
            format!("{line}: {}", d.message)
        })
        .collect();
    assert!(
        got.iter()
            .any(|e| e.starts_with("6: recursive type `Node` cannot contain a secret field")),
        "{got:#?}"
    );
    // `Tree` is refused for the same reason, or as a list of a type that
    // holds a secret field.
    assert!(
        got.iter()
            .any(|e| !e.starts_with("6: ") && e.contains("secret field")),
        "{got:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .all(|d| d.code == ErrorCode::UnsupportedConfigType)
    );
    // Neither config gets a schema.
    assert!(meta.resources.iter().all(|r| match &r.resource {
        Resource::Config(c) => c.json_schema.is_none(),
        _ => true,
    }));
}

#[test]
fn a_secret_beside_a_recursive_type_or_nested_without_one_is_read() {
    let src = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize)]
struct Node {
    left: Option<Box<Node>>,
    label: String,
}

#[derive(Deserialize)]
struct Stripe {
    #[config(secret = "Key")]
    key: Secret,
}

#[derive(Deserialize, ConfigType)]
struct Payments {
    tree: Node,
    stripe: Stripe,
}

static PAYMENTS: Config<Payments> = Config::new("payments");
static KEY: Secret = Secret::new("Key");
"#;
    let s = schema(src);
    assert_eq!(
        s["$defs"]["Node"]["properties"]["left"],
        json!({"anyOf": [{"$ref": "#/$defs/Node"}, {"type": "null"}]})
    );
    let (meta, _) = parse_app(service_files(src));
    let fields: Vec<_> = meta
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::Config(c) => Some(c),
            _ => None,
        })
        .unwrap()
        .secret_fields
        .iter()
        .map(|f| f.field.clone())
        .collect();
    assert_eq!(fields, ["stripe.key"]);
}

#[test]
fn types_resolve_across_modules_and_crates() {
    let files = vec![
        FileInput::new(
            native_path("/app/shared/Cargo.toml"),
            "[package]\nname = \"shared\"\nversion = \"0.1.0\"\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("/app/shared/src/lib.rs"),
            "pub mod money;\npub use money::Money;\n",
        ),
        FileInput::rust(
            native_path("/app/shared/src/money.rs"),
            "#[derive(serde::Deserialize)]\npub struct Money { pub cents: u64 }\n",
        ),
        FileInput::encore_service(native_path("/app/orders/encore.service.json"), SERVICE),
        FileInput::new(
            native_path("/app/orders/Cargo.toml"),
            "[package]\nname = \"orders\"\nversion = \"0.1.0\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("/app/orders/src/main.rs"),
            r#"mod types;

use encore::config::Config;

static CHECKOUT: Config<types::Checkout> = Config::new("checkout");
"#,
        ),
        FileInput::rust(
            native_path("/app/orders/src/types.rs"),
            r#"use serde::Deserialize;
use shared::Money;

#[derive(Deserialize, encore::config::ConfigType)]
pub struct Checkout {
    pub min_order: Money,
    pub promo: inner::Promo,
    pub limits: super::limits::Limits,
}

pub mod inner {
    #[derive(serde::Deserialize)]
    pub struct Promo { pub code: String }
}
"#,
        ),
    ];
    let mut files = files;
    files[5].text = files[5]
        .text
        .replace("mod types;", "mod types;\nmod limits;");
    files.push(FileInput::rust(
        native_path("/app/orders/src/limits.rs"),
        "#[derive(serde::Deserialize)]\npub struct Limits { pub max: u8 }\n",
    ));
    let (schema, diagnostics) = schema_of(files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let schema = schema.unwrap();
    let defs = schema["$defs"].as_object().unwrap();
    let mut names: Vec<_> = defs.keys().collect();
    names.sort();
    assert_eq!(names, ["Limits", "Money", "Promo"]);
    assert_eq!(
        defs["Money"]["properties"]["cents"]["type"],
        json!("integer")
    );
}

#[test]
fn declarations_are_checked_like_secrets() {
    // Outside a service.
    let (_, diagnostics) = parse_app(vec![FileInput::rust(
        native_path("/app/lib/src/lib.rs"),
        "use encore::config::Config;\nstatic C: Config<bool> = Config::new(\"c\");\n",
    )]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::ConfigOutsideService);

    // Twice in one service, a bad name, and no value type.
    let got = errors(
        r#"use encore::config::Config;
static A: Config<bool> = Config::new("a");
static B: Config<bool> = Config::new("a");
static C: Config<bool> = Config::new("feature-flags");
static D: Config = Config::new("d").global();
static E: Config<bool> = Config::new("e").shared().global();
static F: Config<bool> = Config::new("f").shared(true);
static G: Config<bool> = Config::new("g").refresh();
"#,
    );
    assert!(
        got.iter()
            .any(|e| e.starts_with("3: config \"a\" is already defined")),
        "{got:#?}"
    );
    assert!(
        got.iter().any(|e| e.starts_with("4: invalid config name")),
        "{got:#?}"
    );
    assert!(
        got.iter()
            .any(|e| e.starts_with("5: a config's static must name its value's type")),
        "{got:#?}"
    );
    assert!(
        got.iter()
            .any(|e| e.starts_with("6: the scope is set more than once")),
        "{got:#?}"
    );
    assert!(
        got.iter()
            .any(|e| e.starts_with("7: `shared` takes no arguments")),
        "{got:#?}"
    );
    assert!(
        got.iter().any(|e| e.starts_with(
            "8: `refresh` is not an option of a Config: its declaration is `Config::new(…)`, \
             optionally followed by `.shared()` or `.global()`"
        )),
        "{got:#?}"
    );

    // The scopes.
    let (meta, diagnostics) = parse_app(service_files(
        r#"use encore::config::{self, Config};
static A: Config<bool> = Config::new("a");
static B: Config<bool> = Config::new("b").shared();
static C: config::Config<bool> = config::Config::<bool>::new("c").global();
"#,
    ));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let scopes: Vec<_> = meta
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Config(c) => Some((c.name.as_str(), c.scope, c.service_name.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(
        scopes,
        [
            ("a", ConfigScope::Service, Some("orders")),
            ("b", ConfigScope::Shared, None),
            ("c", ConfigScope::Global, None),
        ]
    );
}

#[test]
fn reads_are_usage_and_reach_the_metadata() {
    let lib = r#"use encore::config::{Config, ConfigType};
use encore::secrets::Secret;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
pub struct Payments {
    #[config(secret = "StripeKey")]
    pub api_key: Secret,
}

pub static PAYMENTS: Config<Payments> = Config::new("payments").shared();
pub static STRIPE_KEY: Secret = Secret::new("StripeKey").shared();
"#;
    let files = vec![
        FileInput::new(
            native_path("/app/shared/Cargo.toml"),
            "[package]\nname = \"shared\"\nversion = \"0.1.0\"\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(native_path("/app/shared/src/lib.rs"), lib),
        FileInput::encore_service(native_path("/app/orders/encore.service.json"), SERVICE),
        FileInput::new(
            native_path("/app/orders/Cargo.toml"),
            "[package]\nname = \"orders\"\nversion = \"0.1.0\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("/app/orders/src/main.rs"),
            r#"use encore::config::Config;

static CHECKOUT: Config<u32> = Config::new("checkout");

fn handle() {
    let max = CHECKOUT.get();
    let key = shared::PAYMENTS.get().api_key.value();
    let _ = CHECKOUT.name();
}
"#,
        ),
    ];
    let encore_parser::ParsedApp {
        metadata: meta,
        usage,
        diagnostics,
        ..
    } = parse_app_with_usage(files.clone());
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut recorded: Vec<_> = usage
        .iter()
        .map(|u| {
            (
                u.resource.kind,
                u.resource.name.as_str(),
                u.location.line_start,
            )
        })
        .collect();
    recorded.sort();
    use encore_parser::ir::ResourceKind::*;
    assert_eq!(
        recorded,
        [
            (Secret, "StripeKey", 7),
            (Config, "checkout", 6),
            (Config, "payments", 7)
        ]
    );

    let proto = app_metadata_to_proto(&meta, &usage, &[], &[], &Default::default());
    let r = proto.data.resources.unwrap();
    let mut keys: Vec<_> = r.configs.keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["orders.checkout", "payments"]);
    assert_eq!(
        serde_json::from_str::<Value>(&r.configs["orders.checkout"].json_schema).unwrap()["type"],
        json!("integer")
    );
    assert!(r.secrets.contains_key("StripeKey"), "{:#?}", r.secrets);
    let usage = r.services["orders"]
        .def
        .as_ref()
        .unwrap()
        .resource_usage
        .as_ref()
        .unwrap();
    let mut configs: Vec<_> = usage.configs.iter().map(|c| c.config.as_str()).collect();
    configs.sort();
    assert_eq!(configs, ["orders.checkout", "payments"]);
    assert_eq!(
        usage
            .secrets
            .iter()
            .map(|s| s.secret.as_str())
            .collect::<Vec<_>>(),
        ["StripeKey"]
    );
}

/// A config read in a `json!` object's entry is a read: the service is given
/// its value.
#[test]
fn a_read_inside_a_json_object_is_usage() {
    let (meta, usage) = {
        let encore_parser::ParsedApp {
            metadata,
            usage,
            diagnostics,
            ..
        } = parse_app_with_usage(service_files(
            r#"use axum::Json;
use encore::config::{Config, ConfigType};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize, ConfigType)]
pub struct Flags {
    pub new_checkout: bool,
}

static FLAGS: Config<Flags> = Config::new("flags").shared();

async fn flags() -> Json<Value> {
    Json(json!({ "new_checkout": FLAGS.get().new_checkout }))
}
"#,
        ));
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        (metadata, usage)
    };
    let proto = app_metadata_to_proto(&meta, &usage, &[], &[], &Default::default());
    let usage = proto.data.resources.unwrap().services["orders"]
        .def
        .as_ref()
        .unwrap()
        .resource_usage
        .clone()
        .unwrap();
    let configs: Vec<_> = usage.configs.iter().map(|c| c.config.as_str()).collect();
    assert_eq!(configs, ["flags"]);
}

#[test]
fn a_services_own_config_is_not_read_by_another() {
    let package = |name: &str, deps: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}")
    };
    let app = |billing: &str| {
        vec![
            FileInput::encore_service(native_path("/app/orders/encore.service.json"), SERVICE),
            FileInput::new(
                native_path("/app/orders/Cargo.toml"),
                package("orders", ""),
                FileRole::CargoToml,
            ),
            FileInput::rust(
                native_path("/app/orders/src/lib.rs"),
                "use encore::config::Config;\npub static CHECKOUT: Config<u32> = Config::new(\"checkout\");\n",
            ),
            FileInput::encore_service(
                native_path("/app/billing/encore.service.json"),
                r#"{ "name": "billing", "lang": "rust" }"#,
            ),
            FileInput::new(
                native_path("/app/billing/Cargo.toml"),
                package("billing", "orders = { path = \"../orders\" }\n"),
                FileRole::CargoToml,
            ),
            FileInput::rust(native_path("/app/billing/src/main.rs"), billing.to_string()),
        ]
    };

    let (_, diagnostics) = parse_app(app("fn f() { let _ = orders::CHECKOUT.get(); }\n"));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidResourceUsage);
    assert!(
        diagnostics[0]
            .message
            .contains("belongs to service \"orders\"")
    );

    // A config name has one scope across the app: no shared config may share
    // the name of orders' own.
    let (_, diagnostics) = parse_app(app("use encore::config::Config;\n\
         static SHARED: Config<u32> = Config::new(\"checkout\").shared();\n\
         fn f() { let _ = SHARED.get(); }\n"));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::DuplicateResource);
    assert!(
        diagnostics[0]
            .message
            .contains("a config name cannot have multiple scopes across the app")
    );
}

#[test]
fn flatten_and_variant_field_renames() {
    let src = format!(
        r#"{PRELUDE}
#[derive(Deserialize)]
struct Common {{
    region: String,
}}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all_fields = "camelCase")]
enum Store {{
    Disk {{ base_path: String }},
}}

#[derive(Deserialize, ConfigType)]
struct Settings {{
    #[serde(flatten)]
    common: Common,
    store: Store,
}}

static SETTINGS: Config<Settings> = Config::new("settings");
"#
    );
    let s = schema(&src);
    assert_eq!(s["properties"]["region"], json!({"type": "string"}));
    assert!(
        s["$defs"]["Store"]["properties"]["basePath"].is_object(),
        "{s:#}"
    );
}
