//! TypeScript configs: declarations, the schema derived from each one's type,
//! what is refused and where, secret fields, usage and the metadata.

use encore_parser::ir::{Diagnostic, Resource};
use encore_parser::{FileInput, app_metadata_to_proto, parse_app, parse_app_with_usage};
use serde_json::{Value, json};

const SERVICE: &str = r#"{ "name": "orders", "lang": "typescript" }"#;

const PRELUDE: &str = "import { config, Duration, \
type Min, type Max, type Int, type MinLen, type MaxLen, type Pattern, type MinItems, \
type MaxItems, type Secret, secret } from \"@encore.dev/sdk/config\";\n";

fn service_files(src: &str) -> Vec<FileInput> {
    vec![
        FileInput::encore_service("/app/orders/encore.service.json", SERVICE),
        FileInput::typescript("/app/orders/config.ts", src),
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
    let src = format!("{PRELUDE}{src}");
    let (schema, diagnostics) = schema_of(service_files(&src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut schema = schema.expect("a schema");
    schema.as_object_mut().unwrap().remove("$schema");
    schema
}

/// The diagnostics of `src`, as `line: message` (lines counted in `src`,
/// after the prelude).
fn errors(src: &str) -> Vec<String> {
    let full = format!("{PRELUDE}{src}");
    let (_, diagnostics) = schema_of(service_files(&full));
    diagnostics
        .iter()
        .map(|d| {
            let line = d
                .range
                .map(|r| full[..r.lo as usize].matches('\n').count())
                .unwrap_or(0);
            format!("{line}: {}", d.message)
        })
        .collect()
}

#[test]
fn scalars_containers_and_what_is_required() {
    let got = schema(
        r#"
/** What checkout allows. */
interface Checkout {
  /** Most items one order may hold. */
  maxItems: number;
  enabled: boolean;
  name: string;
  promoCode?: string;
  note: string | undefined;
  coupon: string | null;
  currencies: string[];
  limits: Record<string, number>;
  regions: { [region: string]: boolean };
  extra: unknown;
  timeout: Duration;
  mode: "fast" | "safe";
  level: 1 | 2 | 3;
  version: "v1";
}

export const checkout = config<Checkout>("checkout");
"#,
    );
    assert_eq!(
        got,
        json!({
            "description": "What checkout allows.",
            "type": "object",
            "properties": {
                "maxItems": {"type": "number", "description": "Most items one order may hold."},
                "enabled": {"type": "boolean"},
                "name": {"type": "string"},
                "promoCode": {"type": "string"},
                "note": {"type": "string"},
                "coupon": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "currencies": {"type": "array", "items": {"type": "string"}},
                "limits": {"type": "object", "additionalProperties": {"type": "number"}},
                "regions": {"type": "object", "additionalProperties": {"type": "boolean"}},
                "extra": {},
                "timeout": {
                    "type": "string",
                    "x-encore-format": "duration",
                    "pattern": encore_appconfig::schema::DURATION_PATTERN,
                },
                "mode": {"enum": ["fast", "safe"]},
                "level": {"enum": [1, 2, 3]},
                "version": {"const": "v1"},
            },
            "required": [
                "maxItems", "enabled", "name", "coupon", "currencies", "limits",
                "regions", "extra", "timeout", "mode", "level", "version",
            ],
            "additionalProperties": false,
        })
    );
}

#[test]
fn nested_recursive_and_generic_types_go_in_defs() {
    let got = schema(
        r#"
/** A promotion. */
interface Promo { code: string }
interface Node { name: string; children: Node[] }
interface Page<T> { items: T[]; next?: string }
type Limits = { daily: number };
interface Base { id: string }
interface Extended extends Base { extra: boolean }

interface Checkout {
  promo: Promo;
  maybe: Promo | null;
  tree: Node;
  promos: Page<Promo>;
  names: Page<string>;
  limits: Limits;
  ext: Extended;
  partial: Partial<Limits>;
  picked: Pick<Extended, "id">;
}
export const checkout = config<Checkout>("checkout");
"#,
    );
    let props = &got["properties"];
    assert_eq!(props["promo"], json!({"$ref": "#/$defs/Promo"}));
    assert_eq!(
        props["maybe"],
        json!({"anyOf": [{"$ref": "#/$defs/Promo"}, {"type": "null"}]})
    );
    assert_eq!(props["tree"], json!({"$ref": "#/$defs/Node"}));
    assert_eq!(props["promos"], json!({"$ref": "#/$defs/Page"}));
    assert_eq!(props["names"], json!({"$ref": "#/$defs/Page2"}));
    let defs = &got["$defs"];
    assert_eq!(
        defs["Node"]["properties"]["children"],
        json!({"type": "array", "items": {"$ref": "#/$defs/Node"}})
    );
    assert_eq!(
        defs["Page"]["properties"]["items"]["items"],
        json!({"$ref": "#/$defs/Promo"})
    );
    assert_eq!(
        defs["Page2"]["properties"]["items"]["items"],
        json!({"type": "string"})
    );
    assert_eq!(defs["Page"]["required"], json!(["items"]));
    assert_eq!(
        defs["Extended"]["properties"],
        json!({"id": {"type": "string"}, "extra": {"type": "boolean"}})
    );
    assert_eq!(defs["Limits"]["required"], json!(["daily"]));
    assert!(
        props["partial"].get("required").is_none(),
        "{}",
        props["partial"]
    );
    assert_eq!(
        props["picked"],
        json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"], "additionalProperties": false})
    );
}

#[test]
fn tagged_unions_and_enums() {
    let got = schema(
        r#"
enum Tier { Free = "free", Pro = "pro" }
type Payment =
  | { kind: "card"; last4: string }
  | { kind: "invoice"; days: number };

interface Checkout {
  tier: Tier;
  payment: Payment;
}
export const checkout = config<Checkout>("checkout");
"#,
    );
    assert_eq!(got["properties"]["tier"], json!({"enum": ["free", "pro"]}));
    assert_eq!(
        got["properties"]["payment"],
        json!({"$ref": "#/$defs/Payment"})
    );
    let branches = got["$defs"]["Payment"]["oneOf"].as_array().unwrap();
    assert_eq!(branches.len(), 2);
    assert_eq!(branches[0]["properties"]["kind"], json!({"const": "card"}));
    assert_eq!(branches[1]["required"], json!(["kind", "days"]));
}

#[test]
fn constraints_narrow_the_schema() {
    let got = schema(
        r#"
interface Checkout {
  maxItems: number & Int & Min<1> & Max<500>;
  ratio: number & Min<0.5>;
  code: string & MinLen<3> & MaxLen<12> & Pattern<"^[A-Z0-9]+$">;
  tags: string[] & MinItems<1> & MaxItems<5>;
}
export const checkout = config<Checkout>("checkout");
"#,
    );
    let props = &got["properties"];
    assert_eq!(
        props["maxItems"],
        json!({"type": "integer", "minimum": 1, "maximum": 500})
    );
    assert_eq!(props["ratio"], json!({"type": "number", "minimum": 0.5}));
    assert_eq!(
        props["code"],
        json!({"type": "string", "minLength": 3, "maxLength": 12, "pattern": "^[A-Z0-9]+$"})
    );
    assert_eq!(
        props["tags"],
        json!({"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 5})
    );
}

#[test]
fn constraints_that_do_not_fit_are_reported() {
    let got = errors(
        r#"
interface Checkout {
  a: string & Min<1>;
  b: number & Int & Min<1.5>;
  c: string & Pattern<"(">;
  d: number & Min<10> & Max<1>;
  e: Min<1>;
}
export const checkout = config<Checkout>("checkout");
"#,
    );
    assert_eq!(
        got,
        [
            "2: `a`: `Min` does not apply to a string",
            "2: `b`: `Min` on an integer must be a whole number",
            "2: `c`: the pattern is not a valid regex: regex parse error:\n    (\n    ^\nerror: unclosed group",
            "2: `d`: lower bound exceeds upper bound",
            "2: `e`: `Min` is a constraint and must be combined with a type, e.g. `number & Min<1>`",
        ]
    );
}

#[test]
fn what_cannot_be_described_is_refused_where_it_is() {
    let got = errors(
        r#"
class Money { amount = 0 }
interface Inner { when: Date }
interface Checkout {
  money: Money;
  inner: Inner;
  pair: [string, number];
  anything: any;
  big: bigint;
  either: string | number;
  callback: () => void;
  set: Set<string>;
}
export const checkout = config<Checkout>("checkout");
"#,
    );
    assert_eq!(
        got,
        [
            "4: `money`: `Money` is a class: config types represent plain data, so declare it as an interface instead",
            "3: `inner.when`: `Date` is not a JSON type: store timestamps as a `string`",
            "4: `pair`: a tuple is not supported in a config's type; use an object",
            "4: `anything`: `any` cannot be validated in a config type: use `unknown` for an arbitrary JSON value, or specify a concrete type",
            "4: `big`: `bigint` is not a JSON type: use `number` instead",
            "4: `either`: cannot distinguish the members of this union: only unions of literals, `T | null`, and object types discriminated by a common literal field (e.g. `kind: \"card\"`) are supported",
            "4: `callback`: functions are not supported in config types",
            "4: `set`: Encore cannot inspect `Set` because it is a global or external package type; declare the type in your app instead",
        ]
    );
}

#[test]
fn redeclared_variables_keep_each_constructors_schema() {
    let source = format!(
        r#"{PRELUDE}
import {{ Field }} from "@encore.dev/sdk/reqctx";
var settings = config<string>("name");
var settings = config<number>("count");
var field = new Field<boolean>("active");
var field = new Field<string>("region");
"#
    );
    let (meta, diagnostics) = parse_app(service_files(&source));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut schemas = serde_json::Map::new();
    for item in &meta.resources {
        let (name, schema) = match &item.resource {
            Resource::Config(c) => (&c.name, &c.json_schema),
            Resource::ContextField(f) => (&f.name, &f.json_schema),
            _ => continue,
        };
        let schema: Value = serde_json::from_str(schema.as_deref().unwrap()).unwrap();
        schemas.insert(name.clone(), schema["type"].clone());
    }
    assert_eq!(
        Value::Object(schemas),
        json!({
            "name": "string", "count": "number", "active": "boolean", "region": "string"
        })
    );
}

#[test]
fn schema_arguments_follow_their_bindings_across_edits() {
    use encore_parser::ParseSession;
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let service = dir.path().join("orders");
    fs::create_dir(&service).unwrap();
    fs::write(service.join("encore.service.json"), SERVICE).unwrap();
    let path = service.join("settings.tsx");
    let source = r#"import { config } from "@encore.dev/sdk/config";
import { Field } from "@encore.dev/sdk/reqctx";
export const view = <div />;
interface settings { id: string }
export const settings = config<{
  /** Number of orders. */
  limit: number;
}>("settings");
const user = new Field<string>("user");
export const current = Field.named<string>("user");
"#;
    fs::write(&path, source).unwrap();
    let mut session = ParseSession::seed(dir.path().to_owned());
    let check = |session: &ParseSession, expected: &str| {
        let output = session.output();
        assert!(output.diagnostics.is_empty(), "{:#?}", output.diagnostics);
        let schema = output
            .metadata
            .resources
            .iter()
            .find_map(|r| match &r.resource {
                Resource::Config(c) => c.json_schema.as_deref(),
                _ => None,
            })
            .unwrap();
        let schema: Value = serde_json::from_str(schema).unwrap();
        assert_eq!(
            schema["properties"]["limit"],
            json!({
                "description": "Number of orders.", "type": expected
            })
        );
    };
    check(&session, "number");

    // The resource names and constructor expressions stay in place.
    fs::write(&path, source.replace("limit: number", "limit: string")).unwrap();
    session.apply_changes(std::slice::from_ref(&path));
    check(&session, "string");

    let invalid = format!(
        "// moved\n{}",
        source.replace("Field.named<string>", "Field.named<number>")
    );
    fs::write(&path, &invalid).unwrap();
    session.apply_changes(&[path]);
    let output = session.output();
    assert_eq!(output.diagnostics.len(), 1, "{:#?}", output.diagnostics);
    let diagnostic = &output.diagnostics[0];
    assert_eq!(
        diagnostic.code,
        encore_parser::ir::ErrorCode::UnknownNamedResource
    );
    let range = diagnostic.range.unwrap();
    assert_eq!(
        &invalid[range.lo as usize..range.hi as usize],
        r#"Field.named<number>("user")"#
    );
}

#[test]
fn a_config_needs_its_type() {
    let got = errors("export const checkout = config(\"checkout\");\n");
    assert_eq!(
        got,
        ["1: a config is declared with its value's type: `config<Checkout>(\"checkout\")`"]
    );
    let got = errors("export const checkout = config<string | null>(\"checkout\");\n");
    assert_eq!(
        got,
        [
            "1: a config value cannot be `null` or `undefined`: declare a non-nullable top-level type"
        ]
    );
}

#[test]
fn a_secret_is_read_by_a_field_not_the_whole_value() {
    let got = errors(
        "export const key = secret(\"Key\");\n\
         export const checkout = config<Secret<\"Key\">>(\"checkout\");\n",
    );
    assert_eq!(
        got,
        [
            "2: a config cannot be a bare `Secret`: put it in a field of a config object, e.g. `{ apiKey: Secret<\"StripeKey\"> }`"
        ]
    );
}

/// The secret fields of the one config `src` declares: name, scope, field.
fn secret_fields(src: &str) -> Vec<(String, String)> {
    let (meta, diagnostics) = parse_app(service_files(&format!("{PRELUDE}{src}")));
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
        .map(|f| (f.name.clone(), f.field.clone()))
        .collect();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    fields
}

#[test]
fn secret_fields_read_secrets_of_the_configs_scope() {
    let src = r#"
export const stripeKey = secret("StripeKey");
export const ownKey = secret("OwnKey");
interface Stripe {
  endpoint: string;
  apiKey: Secret<"StripeKey">;
  own?: Secret<"OwnKey">;
}
interface Checkout { stripe: Stripe }
export const checkout = config<Checkout>("checkout");
"#;
    let got = schema(src);
    let stripe = &got["$defs"]["Stripe"];
    assert_eq!(
        stripe["properties"]["apiKey"]["x-encore-secret"],
        json!("StripeKey")
    );
    // A secret field is never written in a file, so never required.
    assert_eq!(stripe["required"], json!(["endpoint"]));
    // An optional one is there only when its secret has a value: the runtime
    // knows it is optional by its allowing `null`.
    assert_eq!(
        stripe["properties"]["own"]["anyOf"],
        json!([
            {
                "x-encore-secret": "OwnKey",
                "description": "Read from the secret OwnKey.",
            },
            {"type": "null"},
        ])
    );
    assert_eq!(
        secret_fields(src),
        [
            ("OwnKey".to_string(), "stripe.own".to_string()),
            ("StripeKey".to_string(), "stripe.apiKey".to_string()),
        ]
    );

    // A shared config's secret fields read shared secrets, a global one's
    // global secrets: the type is `Secret` either way.
    let shared = r#"
export const key = secret("Key", { scope: "shared" });
export const flags = config<{ key: Secret<"Key"> }>("flags", { scope: "shared" });
"#;
    assert_eq!(
        secret_fields(shared),
        [("Key".to_string(), "key".to_string())]
    );
    let global = r#"
export const key = secret("Key", { scope: "global" });
export const flags = config<{ key: Secret<"Key"> }>("flags", { scope: "global" });
"#;
    assert_eq!(
        secret_fields(global),
        [("Key".to_string(), "key".to_string())]
    );
    assert_eq!(
        schema(global)["properties"]["key"]["x-encore-secret"],
        json!("Key")
    );
}

#[test]
fn secret_fields_must_say_which_secret() {
    let got = errors(
        r#"
interface Flags {
  keys: Secret<"A">[];
  bad: Secret<"not-a-name">;
  unnamed: Secret<string>;
}
export const flags = config<Flags>("flags", { scope: "shared" });
"#,
    );
    assert_eq!(
        got,
        [
            "2: `keys`: a secret field cannot be inside a list: every element would read the same secret",
            "2: `bad`: invalid secret name 'not-a-name': must be an identifier — a letter or underscore, then letters, digits and underscores",
            "2: `unnamed`: secret fields must specify a secret name, e.g. `Secret<\"StripeKey\">`",
        ]
    );
}

#[test]
fn secret_fields_are_not_inside_unions_or_collections() {
    // A union member with a secret field, and a list and a map of an
    // interface holding one (lowered before, at `card`).
    let got = errors(
        r#"
export const stripeKey = secret("StripeKey");
interface Card { kind: "card"; apiKey: Secret<"StripeKey"> }
interface Invoice { kind: "invoice"; days: number }
interface Payments {
  payment: Card | Invoice;
  card: Card;
  cards: Card[];
  byRegion: Record<string, Card>;
}
export const payments = config<Payments>("payments");
"#,
    );
    assert_eq!(
        got,
        [
            "5: `payment`: a secret field cannot be inside a union because its presence depends on the active union member; move it to a field alongside the union",
            "5: `cards`: a secret field cannot be inside a list: every element would read the same secret",
            "5: `byRegion`: a secret field cannot be inside a map: every element would read the same secret",
        ]
    );
}

#[test]
fn a_recursive_type_does_not_hide_a_secret_field_in_a_collection() {
    // `Node` is still being lowered where `Node[]` is, so only a look once
    // every definition is in finds the secret field the list holds.
    let got = errors(
        r#"
export const apiKey = secret("ApiKey");
interface Node { children: Node[]; apiKey: Secret<"ApiKey"> }
interface Tree { apiKey: Secret<"ApiKey">; branches: Record<string, Tree> }
interface Leaf { kind: "leaf"; size: number }
interface Branch { kind: "branch"; apiKey: Secret<"ApiKey">; child: Leaf | Branch }
export const menu = config<Node>("menu");
export const tree = config<Tree>("tree");
export const branch = config<Branch>("branch");
"#,
    );
    assert_eq!(
        got,
        [
            "7: secret fields cannot be nested inside a list (`Node.children` contains a secret field)",
            "8: secret fields cannot be nested inside a map (`Tree.branches` contains a secret field)",
            "9: secret fields cannot be nested inside a union or enum (`Branch.child` has a variant containing a secret field)",
        ]
    );

    // Recursion that holds no secret field is a type like any other.
    let got = errors(
        r#"
export const apiKey = secret("ApiKey");
interface Node { name: string; children: Node[] }
interface Menu { root: Node; apiKey: Secret<"ApiKey"> }
export const menu = config<Menu>("menu");
"#,
    );
    assert_eq!(got, Vec::<String>::new());
}

#[test]
fn a_recursive_type_holding_a_secret_field_is_refused() {
    // Directly, and through a list the type's own lowering can't yet see a
    // secret in. Beside a recursive type, or nested in one that isn't, a
    // secret field is read.
    let errors_of = |body: &str| {
        errors(&format!(
            "\nexport const key = secret(\"Key\");\n{body}\nexport const c = config<Node>(\"c\");\n"
        ))
    };
    let got = errors_of(r#"interface Node { left?: Node; key: Secret<"Key"> }"#);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert!(
        got[0].starts_with("3: recursive type `Node` cannot contain a secret field"),
        "{got:#?}"
    );
    // Refused for the same reason, or as a list of a type that holds one.
    let got = errors_of(r#"interface Node { children: Node[]; key: Secret<"Key"> }"#);
    assert!(
        !got.is_empty() && got.iter().all(|e| e.contains("secret field")),
        "{got:#?}"
    );

    let src = r#"
export const key = secret("Key");
interface Node { left?: Node; label: string }
interface Stripe { key: Secret<"Key"> }
interface Payments { tree: Node; stripe: Stripe }
export const payments = config<Payments>("payments");
"#;
    assert_eq!(
        schema(src)["$defs"]["Node"]["properties"]["left"],
        json!({"$ref": "#/$defs/Node"})
    );
    assert_eq!(
        secret_fields(src),
        [("Key".to_string(), "stripe.key".to_string())]
    );
}

#[test]
fn types_resolve_across_modules() {
    let files = vec![
        FileInput::encore_service("/app/orders/encore.service.json", SERVICE),
        FileInput::typescript(
            "/app/shared/types.ts",
            "import type { Min } from \"@encore.dev/sdk/config\";\n\
             export interface Limits { daily: number & Min<1> }\n",
        ),
        FileInput::typescript(
            "/app/orders/types.ts",
            "export { Limits } from \"../shared/types\";\n\
             export type Checkout = { limits: import(\"../shared/types\").Limits };\n",
        ),
        FileInput::typescript(
            "/app/orders/config.ts",
            "import { config } from \"@encore.dev/sdk/config\";\n\
             import type { Limits } from \"./types\";\n\
             export const checkout = config<{ limits: Limits }>(\"checkout\");\n",
        ),
    ];
    let (schema, diagnostics) = schema_of(files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let schema = schema.unwrap();
    assert_eq!(
        schema["$defs"]["Limits"]["properties"]["daily"],
        json!({"type": "number", "minimum": 1.0})
    );
}

/// When the SDK is part of the workspace (a local module), its types resolve
/// rather than arriving by name, and are told apart by their brands.
#[test]
fn the_sdks_types_are_recognized_when_they_resolve() {
    let files = vec![
        FileInput::encore_service("/app/orders/encore.service.json", SERVICE),
        FileInput::typescript(
            "/app/sdk/config.ts",
            "export type Min<N extends number> = { readonly \"~encore.min\"?: N };\n\
             export interface Secret<Name extends string> { (): string; readonly name: Name; readonly \"~encore.secret\"?: true }\n\
             export class Duration { declare readonly \"~encore.duration\"?: true; private readonly ms: number = 0 }\n\
             /** The app's own type named like a marker is the app's. */\n\
             export type Max = { limit: number };\n",
        ),
        FileInput::typescript(
            "/app/orders/config.ts",
            "import { config, secret } from \"@encore.dev/sdk/config\";\n\
             import type { Min, Secret, Duration, Max } from \"../sdk/config\";\n\
             interface Checkout { n: number & Min<2>; key: Secret<\"K\">; t: Duration; m: Max }\n\
             export const checkout = config<Checkout>(\"checkout\");\n\
             export const k = secret(\"K\");\n",
        ),
    ];
    let (schema, diagnostics) = schema_of(files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let props = &schema.unwrap()["properties"];
    assert_eq!(props["n"], json!({"type": "number", "minimum": 2.0}));
    assert_eq!(props["key"]["x-encore-secret"], json!("K"));
    assert_eq!(props["t"]["x-encore-format"], json!("duration"));
    assert_eq!(props["m"], json!({"$ref": "#/$defs/Max"}));
}

#[test]
fn reads_are_usage_and_reach_the_metadata() {
    let files = vec![
        FileInput::encore_service("/app/orders/encore.service.json", SERVICE),
        FileInput::typescript(
            "/app/orders/config.ts",
            format!(
                "{PRELUDE}\
export const stripeKey = secret(\"StripeKey\");\n\
interface Checkout {{ maxItems: number; key: Secret<\"StripeKey\"> }}\n\
export const checkout = config<Checkout>(\"checkout\");\n\
export const flags = config<{{ on: boolean }}>(\"flags\", {{ scope: \"global\" }});\n\
export function limit() {{ return checkout().maxItems; }}\n\
checkout.onChange(() => {{}});\n\
const n = checkout.name;\n\
export function on() {{ return flags().on; }}\n"
            ),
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
    // The config reads; what a read of a config with secret fields records of
    // the secrets is the shared usage code's to say.
    recorded.retain(|r| r.0 == Config);
    assert_eq!(
        recorded,
        [
            (Config, "checkout", 6),
            (Config, "checkout", 7),
            (Config, "flags", 9)
        ]
    );

    let proto = app_metadata_to_proto(&meta, &usage, &[], &[], &Default::default());
    let r = proto.data.resources.unwrap();
    let mut keys: Vec<_> = r.configs.keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["flags", "orders.checkout"]);
    // Declared in the service, as a config's secret field requires.
    assert!(
        r.secrets.contains_key("orders.StripeKey"),
        "{:#?}",
        r.secrets
    );
}

#[test]
fn the_scope_is_the_options_scope() {
    let (meta, diagnostics) = parse_app(service_files(
        "import { config as c, secret as s } from \"@encore.dev/sdk/config\";\n\
         export const flags = c<{ on: boolean }>(\"flags\", { scope: \"shared\" });\n\
         export const key = s(\"Key\", { \"scope\": \"global\" });\n\
         export const own = c<{ on: boolean }>(\"own\", { scope: \"service\" });\n\
         export const mine = s(\"Mine\", {});\n",
    ));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut scopes: Vec<String> = meta
        .resources
        .iter()
        .map(|r| match &r.resource {
            Resource::Config(c) => format!("config {} {:?}", c.name, c.scope),
            Resource::Secret(s) => format!("secret {} {:?}", s.name, s.scope),
            _ => String::new(),
        })
        .collect();
    scopes.sort();
    assert_eq!(
        scopes,
        [
            "config flags Shared",
            "config own Service",
            "secret Key Global",
            "secret Mine Service"
        ]
    );
}

/// The scope is written out for Encore to read: options it cannot read
/// without running the code are refused, as a name that is not a literal is.
#[test]
fn the_scope_is_written_literally() {
    let got = errors(
        r#"
const opts = { scope: "shared" } as const;
const scope = "shared";
export const a = secret("A", opts);
export const b = secret("B", { scope });
export const c = secret("C", { scope: scope });
export const d = secret("D", { ...opts });
export const e = secret("E", { scope: "app" });
export const f = secret("F", { scope: "shared" }, 1);
export const g = config<{ on: boolean }>("g", opts);
export const h = config<{ on: boolean }>("h", { scope: `shared` });
export const i = config<{ on: boolean }>("i", { scope: "shared", other: 1 });
"#,
    );
    assert_eq!(
        got,
        [
            "4: expected object literal",
            "5: property kind Init not supported",
            "6: expected string literal",
            "7: spread operator unsupported",
            "8: invalid scope \"app\": expected \"service\", \"shared\", or \"global\"",
            "9: secret() takes the name as a string literal and, optionally, its options: `secret(\"Name\", { scope: \"shared\" })`",
            "10: expected object literal",
            "11: expected string literal",
            "12: unexpected field",
        ]
    );
}
