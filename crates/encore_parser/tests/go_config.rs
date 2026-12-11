//! Go configs: declarations, the schema derived from each one's type by
//! `encoding/json/v2`'s rules, what is refused and where, secret fields, usage
//! and the metadata.
//!
//! Types resolve through the Go semantic layer, against the repo's Go SDK, as
//! a session resolves them against the installed one.

use std::collections::BTreeMap;
use std::path::Path;

use encore_parser::go_workspace::{GoMirror, golist_facts};
use encore_parser::ir::{ConfigScope, Diagnostic, ErrorCode, Operation, Resource};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::usage::app_usage;
use encore_parser::{Database, app_metadata_to_proto};
use serde_json::{Value, json};

/// A Go app at `/app` with one service, `orders`, whose `orders.go` is `src`,
/// plus `extra` files.
struct App {
    db: Database,
    ws: Workspace,
    _mirror: GoMirror,
    texts: BTreeMap<u32, String>,
}

impl App {
    fn new(src: &str, extra: &[(&str, &str)]) -> App {
        // SAFETY: each test sets the same value before it parses; another test's
        // thread may read the environment meanwhile, as it could before edition 2024.
        unsafe {
            std::env::set_var(
                "ENCORE_SDK_PATH",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/go"),
            );
        }
        let mut db = Database::with_event_log();
        let mut all = vec![
            ("go.mod", "module example.com/app\n\ngo 1.22\n"),
            (
                "orders/encore.service.json",
                r#"{ "name": "orders", "lang": "go" }"#,
            ),
            ("orders/orders.go", src),
        ];
        all.extend_from_slice(extra);
        let mut texts = BTreeMap::new();
        let inputs: Vec<SourceFile> = all
            .iter()
            .enumerate()
            .map(|(i, (path, text))| {
                let role = if path.ends_with("encore.service.json") {
                    FileRole::EncoreService
                } else if path.ends_with("go.mod") {
                    FileRole::GoMod
                } else {
                    FileRole::Go
                };
                texts.insert(i as u32, text.to_string());
                SourceFile::new(
                    &db,
                    format!("/app/{path}"),
                    text.to_string(),
                    role,
                    i as u32,
                )
            })
            .collect();
        let mirror = GoMirror::new(&mut db, &inputs, golist_facts::runtime_modules());
        let ws = Workspace::new(&db, inputs, Some(mirror.ws));
        App {
            db,
            ws,
            _mirror: mirror,
            texts,
        }
    }

    fn diagnostics(&self) -> Vec<Diagnostic> {
        queries::diagnostics(&self.db, self.ws)
    }

    /// The diagnostics, as `file:line: message`.
    fn errors(&self) -> Vec<String> {
        self.diagnostics()
            .iter()
            .map(|d| match d.range {
                Some(r) => {
                    let text = &self.texts[&r.file_id];
                    let line = text[..r.lo as usize].matches('\n').count() + 1;
                    format!("{}:{line}: {}", r.file_id, d.message)
                }
                None => d.message.clone(),
            })
            .collect()
    }

    /// The configs, by name.
    fn configs(&self) -> BTreeMap<String, encore_parser::ir::Config> {
        queries::app_metadata(&self.db, self.ws)
            .resources
            .iter()
            .filter_map(|r| match &r.resource {
                Resource::Config(c) => Some((c.name.clone(), c.clone())),
                _ => None,
            })
            .collect()
    }

    /// The schema of the config `name`, `$schema` dropped, with no
    /// diagnostics expected.
    fn schema(&self, name: &str) -> Value {
        assert!(self.diagnostics().is_empty(), "{:#?}", self.errors());
        let config = self.configs().remove(name).expect("the config");
        let mut schema: Value =
            serde_json::from_str(config.json_schema.as_deref().expect("a schema")).unwrap();
        schema.as_object_mut().unwrap().remove("$schema");
        schema
    }
}

/// A one-file app declaring `Checkout` as `body` and a config of it.
fn checkout(body: &str) -> App {
    App::new(
        &format!(
            "package orders\n\nimport (\n\t\"sdk.encore.dev/v2/config\"\n\t\"sdk.encore.dev/v2/secrets\"\n)\n\n\
             {body}\n\nvar Checkout = config.New[CheckoutConfig](\"checkout\")\n"
        ),
        &[],
    )
}

#[test]
fn a_struct_lowers_by_encoding_json_v2s_rules() {
    let app = checkout(
        r#"// How checkout behaves.
type CheckoutConfig struct {
	// Most items one order may hold.
	MaxItems int `json:"max_items" config:"min=1,max=500"`
	// Each, a currency code.
	Currencies []string `json:"currencies,omitempty" config:"max_items=5"`
	Note *string `json:"note"`
	Ratio float64 `config:"optional"`
	Timeout config.Duration `json:"timeout"`
	Prices map[string]uint16 `json:"prices,omitempty"`
	Ignored string `json:"-"`
	hidden int
	Code string `json:"code" config:"min_len=3,max_len=3,pattern=^[A-Z]{3}$"`
	Extra any `json:"extra,omitempty"`
	Limit int `json:"limit,omitzero"`
}"#,
    );
    assert_eq!(
        app.schema("checkout"),
        json!({
            "description": "How checkout behaves.",
            "type": "object",
            "properties": {
                "max_items": {
                    "type": "integer", "minimum": 1, "maximum": 500,
                    "description": "Most items one order may hold.",
                },
                "currencies": {
                    "type": "array", "items": {"type": "string"}, "maxItems": 5,
                    "description": "Each, a currency code.",
                },
                "note": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "Ratio": {"type": "number"},
                "timeout": {
                    "type": "string",
                    "x-encore-format": "duration",
                    "pattern": encore_appconfig::schema::DURATION_PATTERN,
                },
                "prices": {
                    "type": "object",
                    "additionalProperties": {"type": "integer", "minimum": 0, "maximum": 65535},
                },
                "code": {"type": "string", "minLength": 3, "maxLength": 3, "pattern": "^[A-Z]{3}$"},
                "extra": {},
                "limit": {"type": "integer", "minimum": i64::MIN, "maximum": i64::MAX},
            },
            "required": ["max_items", "timeout", "code"],
            "additionalProperties": false,
        })
    );
}

#[test]
fn a_tag_names_its_field_as_encoding_json_v2_decodes_it() {
    let app = checkout(
        r#"type CheckoutConfig struct {
	Dash int `json:"foo-bar"`
	Hex int `json:"hex\x2dname"`
	Octal int `json:"oct\055name"`
	Super int `json:"²"`
	Interpreted int "json:\"interpreted\""
}"#,
    );
    let int = json!({"type": "integer", "minimum": i64::MIN, "maximum": i64::MAX});
    assert_eq!(
        app.schema("checkout"),
        json!({
            "type": "object",
            "properties": {
                "foo-bar": int,
                "hex-name": int,
                "oct-name": int,
                // Any name but one with a comma, backslash or quote.
                "²": int,
                "interpreted": int,
            },
            "required": ["foo-bar", "hex-name", "oct-name", "²", "interpreted"],
            "additionalProperties": false,
        })
    );

    // A name with a quote in it is a malformed tag, which fails every decode.
    let app = checkout(
        r#"type CheckoutConfig struct {
	Quote int `json:"a\"b"`
}"#,
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("2:9: ") && e.contains("holds a quote or backslash")),
        "{errors:#?}"
    );
    assert!(app.configs()["checkout"].json_schema.is_none());
}

#[test]
fn what_encoding_json_v2_refuses_is_refused_at_its_field() {
    let app = checkout(
        r#"type level int

type Hidden struct{ level }

type Twice struct {
	A int `json:"x"`
	B int `json:"x"`
}

type Base struct {
	Name string `json:"name"`
}

type CheckoutConfig struct {
	Hidden Hidden `json:"hidden"`
	Twice Twice `json:"twice"`
	Quoted string `json:"quoted,string"`
	Format string `json:"format,format:RFC3339"`
	Dash int `json:"-,"`
	Opaque struct{ a int } `json:"opaque"`
	Rest map[string]int `json:",embed"`
	Base `config:"optional"`
	hidden int `json:"hidden"`
}"#,
    );
    let errors = app.errors();
    let has = |line: usize, text: &str| {
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with(&format!("2:{line}: ")) && e.contains(text)),
            "no error at line {line} containing {text:?} in {errors:#?}"
        );
    };
    // encoding/json ignored an unexported embedded non-struct;
    // encoding/json/v2 wants a name for any embedded non-struct.
    has(10, "needs a JSON name");
    has(14, "the same JSON name");
    has(24, "`,string`");
    has(25, "format:RFC3339");
    has(26, "ends with a comma");
    has(27, "no exported fields");
    has(28, "capture unknown fields");
    has(29, "put the `config` tags on its fields");
    has(30, "has a json tag");
    assert!(
        app.diagnostics()
            .iter()
            .all(|d| d.code == ErrorCode::UnsupportedConfigType)
    );
    assert!(app.configs()["checkout"].json_schema.is_none());

    // A struct whose fields all are ignored, by a json tag, is `{}`.
    let app = checkout(
        r#"type CheckoutConfig struct {
	Name string `json:"name"`
	Empty struct{ a int `json:"-"` } `json:"empty"`
}"#,
    );
    assert_eq!(
        app.schema("checkout")["properties"]["empty"],
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    );
}

#[test]
fn embedded_structs_promote_their_fields_and_named_types_are_definitions() {
    let app = checkout(
        r#"type Base struct {
	Name string `json:"name"`
	// The shallower field wins.
	Level int `json:"level"`
}

type Inner struct {
	Level int `json:"level"`
}

type Wrapped struct {
	Inner
}

type Node struct {
	Value int `json:"value"`
	Children []Node `json:"children,omitempty"`
}

type Limit int32

type CheckoutConfig struct {
	Base
	Wrapped
	Tree Node `json:"tree"`
	Max Limit `json:"max"`
}"#,
    );
    let schema = app.schema("checkout");
    assert_eq!(
        schema["properties"]["name"],
        json!({"type": "string"}),
        "{schema:#}"
    );
    // `Base`'s `level`, at depth one, shadows `Wrapped`'s, at depth two.
    assert_eq!(
        schema["properties"]["level"],
        json!({
            "type": "integer", "minimum": i64::MIN, "maximum": i64::MAX,
            "description": "The shallower field wins.",
        })
    );
    assert_eq!(
        schema["properties"]["tree"],
        json!({"$ref": "#/$defs/Node"})
    );
    assert_eq!(
        schema["$defs"]["Node"]["properties"]["children"],
        json!({"type": "array", "items": {"$ref": "#/$defs/Node"}})
    );
    assert_eq!(
        schema["properties"]["max"],
        json!({"type": "integer", "minimum": i32::MIN, "maximum": i32::MAX})
    );
    let mut required: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    required.sort();
    assert_eq!(required, ["level", "max", "name", "tree"], "{schema:#}");
}

#[test]
fn a_defined_type_that_holds_itself_is_a_definition() {
    let app = checkout(
        r#"type Tree map[string]Tree

type List []List

type Names []string

type CheckoutConfig struct {
	Tree Tree `json:"tree"`
	List List `json:"list"`
	Names Names `json:"names"`
}"#,
    );
    let schema = app.schema("checkout");
    assert_eq!(
        schema["properties"]["tree"],
        json!({"$ref": "#/$defs/Tree"}),
        "{schema:#}"
    );
    assert_eq!(
        schema["$defs"]["Tree"],
        json!({
            "type": "object",
            "additionalProperties": {"$ref": "#/$defs/Tree"},
        })
    );
    assert_eq!(
        schema["$defs"]["List"],
        json!({"type": "array", "items": {"$ref": "#/$defs/List"}})
    );
    // One that doesn't hold itself reads as what it is.
    assert_eq!(
        schema["properties"]["names"],
        json!({"type": "array", "items": {"type": "string"}})
    );
}

#[test]
fn a_type_without_end_is_refused_and_does_not_overflow() {
    let app = checkout(
        r#"type Node[T any] struct {
	Value T `json:"value"`
	Next *Node[[]T] `json:"next"`
	Other *Node[map[string]T] `json:"other"`
}

type Chain[T any] []Chain[[]T]

type A B

type B A

type CheckoutConfig struct {
	Node Node[int] `json:"node"`
	Chain Chain[int] `json:"chain"`
	A A `json:"a"`
}"#,
    );
    let errors = app.errors();
    assert!(
        errors.iter().any(|e| e.contains("nests too deeply")),
        "{errors:#?}"
    );
    assert!(app.configs()["checkout"].json_schema.is_none());
}

/// A config struct whose field `Deep` is promoted through `levels` embedded
/// structs, `E1` embedding `E2` and so on.
fn embedding_chain(levels: usize) -> App {
    let mut body = String::from("type CheckoutConfig struct {\n\tE1\n}\n");
    for i in 1..levels {
        body.push_str(&format!("\ntype E{i} struct {{\n\tE{}\n}}\n", i + 1));
    }
    body.push_str(&format!(
        "\ntype E{levels} struct {{\n\tDeep int `json:\"deep\"`\n}}"
    ));
    checkout(&body)
}

#[test]
fn a_field_embedded_too_deeply_is_refused_not_left_out() {
    // At the limit, the field is found.
    let app = embedding_chain(31);
    assert_eq!(app.schema("checkout")["required"], json!(["deep"]));

    // One deeper, the struct is refused at the embedding past it.
    let app = embedding_chain(32);
    let errors = app.errors();
    let line = app.texts[&2].lines().position(|l| l == "\tE32").unwrap() + 1;
    assert!(
        errors.contains(&format!("2:{line}: the embedded structs nest too deeply")),
        "{errors:#?}"
    );
    assert!(
        app.diagnostics()
            .iter()
            .all(|d| d.code == ErrorCode::UnsupportedConfigType)
    );
    assert!(app.configs()["checkout"].json_schema.is_none());
}

#[test]
fn a_secret_field_reads_the_secret_its_tag_names() {
    let app = checkout(
        r#"type CheckoutConfig struct {
	Endpoint string `json:"endpoint"`
	APIKey *secrets.Secret[string] `json:"api_key" config:"secret=StripeKey"`
	Own secrets.Secret[string] `json:"own" config:"secret=OwnKey"`
}

var stripeKey = secrets.New[string]("StripeKey")
var ownKey = secrets.New[string]("OwnKey")"#,
    );
    let schema = app.schema("checkout");
    // A service's own config reads the service's own secrets.
    assert_eq!(
        schema["properties"]["api_key"]["x-encore-secret"],
        json!("StripeKey")
    );
    assert_eq!(
        schema["properties"]["own"]["x-encore-secret"],
        json!("OwnKey")
    );
    assert_eq!(schema["required"], json!(["endpoint"]));
    let config = app.configs().remove("checkout").unwrap();
    let mut fields: Vec<(String, String)> = config
        .secret_fields
        .iter()
        .map(|f| (f.name.clone(), f.field.clone()))
        .collect();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        fields,
        vec![
            ("OwnKey".into(), "own".into()),
            ("StripeKey".into(), "api_key".into()),
        ]
    );
}

#[test]
fn a_secret_field_is_not_inside_a_slice_or_map() {
    let app = checkout(
        r#"type Card struct {
	Key secrets.Secret[string] `json:"key" config:"secret=CardKey"`
}

type CheckoutConfig struct {
	Card Card `json:"card"`
	Cards []Card `json:"cards"`
	ByName map[string]*Card `json:"by_name"`
	Keys []secrets.Secret[string] `json:"keys"`
}

var cardKey = secrets.New[string]("CardKey")"#,
    );
    let errors = app.errors();
    let inside: Vec<&String> = errors
        .iter()
        .filter(|e| e.contains("a secret field can't be inside a slice or map"))
        .collect();
    // Cards and ByName hold Card's secret field; Keys is a slice of secrets.
    assert_eq!(inside.len(), 3, "{errors:#?}");
    assert!(app.configs()["checkout"].json_schema.is_none());
}

#[test]
fn a_recursive_type_does_not_hide_a_secret_field_in_a_slice_or_map() {
    // `CheckoutConfig` is still being lowered where `[]CheckoutConfig` is, so
    // only a look once every definition is in finds the secret field the
    // slice holds.
    for (field, kind) in [
        ("Children []CheckoutConfig", "a list"),
        ("ByName map[string]*CheckoutConfig", "a map"),
    ] {
        let app = checkout(&format!(
            "type CheckoutConfig struct {{\n\
             \t{field} `json:\"next\"`\n\
             \tKey secrets.Secret[string] `json:\"key\" config:\"secret=CardKey\"`\n\
             }}\n\n\
             var cardKey = secrets.New[string](\"CardKey\")"
        ));
        let errors = app.errors();
        assert_eq!(errors.len(), 1, "{field}: {errors:#?}");
        assert!(
            errors[0].contains(&format!("secret fields cannot be nested inside {kind}"))
                && errors[0].contains("`CheckoutConfig.next` contains a secret field"),
            "{field}: {errors:#?}"
        );
        assert!(app.configs()["checkout"].json_schema.is_none());
    }

    // Recursion that holds no secret field is a type like any other.
    let app = checkout(
        r#"type Node struct {
	Name string `json:"name"`
	Children []Node `json:"children"`
}

type CheckoutConfig struct {
	Root Node `json:"root"`
	Key secrets.Secret[string] `json:"key" config:"secret=CardKey"`
}

var cardKey = secrets.New[string]("CardKey")"#,
    );
    let schema = app.schema("checkout");
    assert_eq!(
        schema["$defs"]["Node"]["properties"]["children"]["items"],
        json!({"$ref": "#/$defs/Node"})
    );
}

#[test]
fn a_float32_holds_only_what_a_float32_holds() {
    let app = checkout(
        r#"type CheckoutConfig struct {
	Ratio float32 `json:"ratio"`
	Floor float32 `json:"floor" config:"min=0.5"`
	Wide float64 `json:"wide"`
}"#,
    );
    let schema = app.schema("checkout");
    // The schema's JSON round-trips a float to within an f64 ulp or two,
    // which an f32 can't see.
    let bounds = |v: &Value| {
        assert_eq!(v["type"], "number");
        (
            v["minimum"].as_f64().map(|n| n as f32),
            v["maximum"].as_f64().map(|n| n as f32),
        )
    };
    let props = &schema["properties"];
    assert_eq!(bounds(&props["ratio"]), (Some(-f32::MAX), Some(f32::MAX)));
    assert_eq!(bounds(&props["floor"]), (Some(0.5), Some(f32::MAX)));
    assert_eq!(props["wide"], json!({"type": "number"}));
    let mode = encore_appconfig::Mode::Full;
    let ok = json!({"ratio": 1.5, "floor": 1, "wide": 1e39});
    assert!(encore_appconfig::validate(&schema, &ok, mode).is_empty());
    for bad in [
        json!({"ratio": 1e39, "floor": 1, "wide": 0}),
        json!({"ratio": -1e39, "floor": 1, "wide": 0}),
        json!({"ratio": 0, "floor": 1e39, "wide": 0}),
    ] {
        assert_eq!(
            encore_appconfig::validate(&schema, &bad, mode).len(),
            1,
            "{bad}"
        );
    }
}

#[test]
fn a_float32_bound_past_what_it_holds_is_refused() {
    let app = checkout(
        r#"type CheckoutConfig struct {
	Ratio float32 `json:"ratio" config:"max=1e39"`
}"#,
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains(":9: ")
                && e.contains("1e39 is outside the range of the field's type")),
        "{errors:#?}"
    );
}

#[test]
fn what_cant_be_described_is_refused_where_it_is() {
    let app = checkout(
        r#"type Custom struct{ A int }

func (c *Custom) UnmarshalJSON([]byte) error { return nil }

type CheckoutConfig struct {
	Raw []byte `json:"raw"`
	Fixed [3]int `json:"fixed"`
	ByNumber map[int]string `json:"by_number"`
	Mine Custom `json:"mine"`
	Quoted int `json:"quoted,string"`
	Bad int `json:"bad" config:"minimum=1"`
	TooBig uint8 `json:"too_big" config:"max=300"`
	Wrong string `json:"wrong" config:"min=1"`
	Key *secrets.Secret[string] `json:"key"`
	Keys []secrets.Secret[string] `json:"keys"`
	NotSecret string `json:"not_secret" config:"secret=K"`
	Ch chan int `json:"ch"`
}"#,
    );
    let errors = app.errors();
    let has = |line: usize, text: &str| {
        assert!(
            errors
                .iter()
                .any(|e| e.contains(&format!(":{line}: ")) && e.contains(text)),
            "no error at line {line} containing {text:?} in {errors:#?}"
        );
    };
    has(13, "[]byte is decoded from JSON as base64");
    has(14, "array of fixed length");
    has(15, "string keys");
    has(16, "decodes itself");
    has(17, "`,string`");
    has(18, "`minimum` is not a config tag option");
    has(
        19,
        "300 is outside the range of the field's type (0 to 255)",
    );
    has(20, "`min` does not apply to a string");
    has(21, "must specify which secret it reads");
    has(22, "can't be inside a slice or map");
    has(
        23,
        "only a `secrets.Secret[T]` or `secrets.OptionalSecret[T]` field can read a secret",
    );
    has(24, "channel or function");
    assert!(
        app.diagnostics()
            .iter()
            .all(|d| d.code == ErrorCode::UnsupportedConfigType)
    );
    assert!(app.configs()["checkout"].json_schema.is_none());
}

#[test]
fn only_a_real_unmarshaler_decodes_itself() {
    let app = App::new(
        r#"package orders

import (
	"encoding/json/jsontext"

	"sdk.encore.dev/v2/config"
)

type Bytes = []byte

type JSON struct{ A int }

func (j *JSON) UnmarshalJSON(Bytes) error { return nil }

type Text struct{ A int }

func (t Text) UnmarshalText([]uint8) error { return nil }

type NoArgs struct{ A int `json:"a"` }

func (n *NoArgs) UnmarshalJSON() error { return nil }

type Named []byte

type OtherBytes struct{ A int `json:"a"` }

func (o *OtherBytes) UnmarshalText(Named) error { return nil }

type NoError struct{ A int `json:"a"` }

func (n NoError) UnmarshalJSON([]byte) {}

type Variadic struct{ A int `json:"a"` }

func (v *Variadic) UnmarshalJSON(...byte) error { return nil }

type From struct{ A int }

func (f *From) UnmarshalJSONFrom(dec *jsontext.Decoder) error { return nil }

type FromBytes struct{ A int `json:"a"` }

func (f *FromBytes) UnmarshalJSONFrom([]byte) error { return nil }

type CheckoutConfig struct {
	JSON JSON `json:"json"`
	Text Text `json:"text"`
	NoArgs NoArgs `json:"no_args"`
	OtherBytes OtherBytes `json:"other_bytes"`
	NoError NoError `json:"no_error"`
	Variadic Variadic `json:"variadic"`
	From From `json:"from"`
	FromBytes FromBytes `json:"from_bytes"`
}

var Checkout = config.New[CheckoutConfig]("checkout")
"#,
        &[],
    );
    let errors = app.errors();
    assert_eq!(errors.len(), 3, "{errors:#?}");
    for (line, name) in [(46, "JSON"), (47, "Text"), (52, "From")] {
        assert!(
            errors
                .iter()
                .any(|e| e.contains(&format!(":{line}: ")) && e.contains("decodes itself")),
            "no error at line {line} for {name} in {errors:#?}"
        );
    }
}

#[test]
fn a_secret_field_takes_the_configs_scope() {
    let app = App::new(
        r#"package orders

import (
	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/secrets"
)

type Flags struct {
	Key *secrets.Secret[string] `json:"key" config:"secret=Key"`
}

type GlobalFlags struct {
	Key *secrets.Secret[string] `json:"key" config:"secret=GlobalKey"`
}

var Shared = config.New[Flags]("flags", config.Options{Scope: config.Shared})
var Global = config.New[GlobalFlags]("global_flags", config.Options{Scope: config.Global})

var key = secrets.New[string]("Key", secrets.Config{Scope: secrets.Shared})
var globalKey = secrets.New[string]("GlobalKey", secrets.Config{Scope: secrets.Global})
"#,
        &[],
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    assert_eq!(
        app.schema("flags")["properties"]["key"]["x-encore-secret"],
        json!("Key")
    );
    assert_eq!(
        app.schema("global_flags")["properties"]["key"]["x-encore-secret"],
        json!("GlobalKey")
    );

    // The tag no longer chooses a scope.
    let app = checkout(
        r#"type CheckoutConfig struct {
	Key *secrets.Secret[string] `json:"key" config:"shared_secret=Key"`
	Other *secrets.Secret[string] `json:"other" config:"global_secret=Other"`
}"#,
    );
    let errors = app.errors();
    for line in [9, 10] {
        assert!(
            errors.iter().any(|e| e.contains(&format!(":{line}: "))
                && e.contains("secret fields inherit the config's scope")),
            "no hint at line {line} in {errors:#?}"
        );
    }
}

#[test]
fn declarations_and_their_scopes() {
    let app = App::new(
        r#"package orders

import "sdk.encore.dev/v2/config"

type Limits struct {
	Rate int `json:"rate"`
}

var Own = config.New[Limits]("limits")
var Shared = config.New[Limits]("shared_limits", config.Options{Scope: config.Shared})
var Global = config.New[Limits]("global_limits", config.Options{Scope: config.Global})

func use() int {
	return Own.Get().Rate + Shared.Get().Rate + Global.Get().Rate
}
"#,
        &[],
    );
    assert!(app.diagnostics().is_empty(), "{:#?}", app.errors());
    let configs = app.configs();
    assert_eq!(configs["limits"].scope, ConfigScope::Service);
    assert_eq!(configs["limits"].service_name.as_deref(), Some("orders"));
    assert_eq!(configs["shared_limits"].scope, ConfigScope::Shared);
    assert_eq!(configs["global_limits"].scope, ConfigScope::Global);

    // Reading records usage, for the service's own and the shared config.
    let usage = app_usage(&app.db, app.ws);
    let mut read: Vec<(String, Vec<Operation>)> = usage
        .iter()
        .flat_map(|s| s.resources.iter())
        .map(|r| (r.resource.name.clone(), r.operations.clone()))
        .collect();
    read.sort();
    assert_eq!(
        read,
        vec![
            ("global_limits".into(), vec![Operation::ReadConfig]),
            ("limits".into(), vec![Operation::ReadConfig]),
            ("shared_limits".into(), vec![Operation::ReadConfig]),
        ]
    );

    // The metadata carries each with its schema.
    let meta = queries::app_metadata(&app.db, app.ws);
    let records = encore_parser::usage::usage_records(&app.db, app.ws);
    let proto = app_metadata_to_proto(&meta, records, &[], &[], &Default::default());
    let configs = &proto.data.resources.as_ref().unwrap().configs;
    assert!(configs.contains_key("orders.limits"), "{configs:#?}");
    assert!(configs.contains_key("shared_limits"));
    assert!(configs["global_limits"].json_schema.contains("\"rate\""));
}

#[test]
fn a_configs_scope_must_be_written_out() {
    let app = App::new(
        r#"package orders

import "sdk.encore.dev/v2/config"

type Limits struct {
	Rate int `json:"rate"`
}

var scope = config.Shared

var A = config.New[Limits]("a", config.Options{Scope: scope})
var B = config.New[Limits]("b", config.Options{}, config.Options{Scope: config.Global})
var C = config.New[Limits]("c", config.Options{Scope: config.Global, Bogus: 1})
"#,
        &[],
    );
    assert_eq!(
        app.errors(),
        [
            "2:11: the scope must be written out as config.Service, config.Shared or \
             config.Global: Encore reads it from the source",
            "2:12: config.New takes at most one config.Options",
            "2:13: `Bogus` is not a field Encore reads of a config.Options",
        ]
    );
    assert!(app.configs().is_empty());
}

#[test]
fn a_config_needs_its_type_and_a_service() {
    let app = App::new(
        r#"package orders

import "sdk.encore.dev/v2/config"

var Untyped = config.New("untyped")
"#,
        &[(
            "lib/lib.go",
            r#"package lib

import "sdk.encore.dev/v2/config"

type L struct{ A int }

var Outside = config.New[L]("outside")
"#,
        )],
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("requires its value's type")),
        "{errors:#?}"
    );
    let codes: Vec<ErrorCode> = app.diagnostics().iter().map(|d| d.code).collect();
    assert!(
        codes.contains(&ErrorCode::ConfigOutsideService),
        "{codes:?}"
    );
}

#[test]
fn standard_library_types_get_a_hint() {
    let app = App::new(
        r#"package orders

import (
	"encoding/json"
	"encoding/json/jsontext"
	"time"

	"sdk.encore.dev/v2/config"
)

type CheckoutConfig struct {
	Timeout time.Duration `json:"timeout"`
	At time.Time `json:"at"`
	Raw json.RawMessage `json:"raw"`
	Value jsontext.Value `json:"value"`
}

var Checkout = config.New[CheckoutConfig]("checkout")
"#,
        &[],
    );
    let errors = app.errors();
    assert!(
        errors.iter().any(|e| e.contains(":12: ")
            && e.contains("no representation in encoding/json/v2")
            && e.contains("use config.Duration")),
        "{errors:#?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains(":13: ") && e.contains("time.Time")),
        "{errors:#?}"
    );
    assert_eq!(errors.len(), 2, "{errors:#?}");
}

#[test]
fn a_type_from_another_package_of_the_app_resolves() {
    let app = App::new(
        r#"package orders

import (
	"example.com/app/settings"
	"sdk.encore.dev/v2/config"
)

var Flags = config.New[settings.Flags]("flags", config.Options{Scope: config.Shared})

func on() bool { return Flags.Get().NewCheckout }
"#,
        &[(
            "settings/settings.go",
            r#"package settings

// Flags turn features on.
type Flags struct {
	// Whether the new checkout is on.
	NewCheckout bool `json:"new_checkout,omitempty"`
}
"#,
        )],
    );
    assert_eq!(
        app.schema("flags"),
        json!({
            "description": "Flags turn features on.",
            "type": "object",
            "properties": {
                "new_checkout": {"type": "boolean", "description": "Whether the new checkout is on."},
            },
            "additionalProperties": false,
        })
    );
}

#[test]
fn a_recursive_type_holding_a_secret_field_is_refused() {
    // A secret field below the first level of a recursive type would get no
    // placeholder, so the type is refused rather than read.
    let app = checkout(
        r#"type Node struct {
	Left *Node `json:"left"`
	Key secrets.Secret[string] `json:"key" config:"secret=CardKey"`
}

type CheckoutConfig struct {
	Root Node `json:"root"`
}

var cardKey = secrets.New[string]("CardKey")"#,
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("recursive type") && e.contains("cannot contain a secret field")),
        "{errors:#?}"
    );
    assert!(app.configs()["checkout"].json_schema.is_none());

    // Recursion that holds no secret field is a type like any other.
    let app = checkout(
        r#"type Node struct {
	Name string `json:"name"`
	Left *Node `json:"left"`
}

type CheckoutConfig struct {
	Root Node `json:"root"`
	Key secrets.Secret[string] `json:"key" config:"secret=CardKey"`
}

var cardKey = secrets.New[string]("CardKey")"#,
    );
    assert_eq!(app.errors(), Vec::<String>::new());
    assert!(app.configs()["checkout"].json_schema.is_some());
}

/// A type from a module whose path is longer than an app module's is the
/// dependency's, not the app's: with a module `sdk.encore.dev` in the app's
/// tree, a type from `sdk.encore.dev/v2` is still refused as a dependency's.
#[test]
fn a_type_from_a_longer_module_than_the_apps_is_a_dependencys() {
    let app = App::new(
        "package orders\n\nimport (\n\t\"sdk.encore.dev/v2/config\"\n\
         \t\"sdk.encore.dev/v2/storage/postgres\"\n)\n\n\
         type CheckoutConfig struct {\n\
         \tDB postgres.DatabaseConfig `json:\"db\"`\n}\n\n\
         var Checkout = config.New[CheckoutConfig](\"checkout\")\n",
        &[
            ("legacy/go.mod", "module sdk.encore.dev\n\ngo 1.22\n"),
            ("legacy/legacy.go", "package sdk\n"),
        ],
    );
    let errors = app.errors();
    assert!(
        errors.iter().any(|e| e.contains(":9: ")
            && e.contains(
                "cannot inspect `sdk.encore.dev/v2/storage/postgres.DatabaseConfig` because it is defined in an external dependency"
            )),
        "{errors:#?}"
    );
    assert!(app.configs()["checkout"].json_schema.is_none());
}
