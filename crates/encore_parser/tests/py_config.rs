//! Python configs: declarations, the schema derived from each one's type, what
//! is refused and where, secret fields, usage and the metadata.

use encore_parser::ir::{ConfigScope, Diagnostic, ErrorCode, Resource};
use encore_parser::queries::FileRole;
use encore_parser::testing::native_path;
use encore_parser::{FileInput, app_metadata_to_proto, parse_app, parse_app_with_usage};
use serde_json::{Value, json};

const SERVICE: &str = r#"{ "name": "orders", "lang": "python" }"#;

/// The app's files: a project, the `orders` service, `src` as its
/// `orders/main.py`, and `extra` as (path under /app, contents).
fn files(src: &str, extra: &[(&str, &str)]) -> Vec<FileInput> {
    let mut out = vec![
        FileInput::new(
            native_path("/app/pyproject.toml"),
            "[project]\nname = \"app\"\n",
            FileRole::PyProject,
        ),
        FileInput::encore_service(native_path("/app/orders/encore.service.json"), SERVICE),
        FileInput::python(native_path("/app/orders/main.py"), src),
    ];
    out.extend(
        extra
            .iter()
            .map(|(path, text)| FileInput::python(native_path(&format!("/app/{path}")), *text)),
    );
    out
}

/// The schema of the config named `name`, as JSON, and the diagnostics.
fn schema_of(files: Vec<FileInput>, name: &str) -> (Option<Value>, Vec<Diagnostic>) {
    let (meta, diagnostics) = parse_app(files);
    let schema = meta.resources.iter().find_map(|r| match &r.resource {
        Resource::Config(c) if c.name == name => c
            .json_schema
            .as_deref()
            .map(|s| serde_json::from_str(s).unwrap()),
        _ => None,
    });
    (schema, diagnostics)
}

/// The schema of the config `cfg` that `src` declares, which must have no
/// diagnostics. `$schema` is dropped, for brevity.
fn schema(src: &str) -> Value {
    schema_with(src, &[])
}

fn schema_with(src: &str, extra: &[(&str, &str)]) -> Value {
    let (schema, diagnostics) = schema_of(files(src, extra), "cfg");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut schema = schema.expect("a schema");
    schema.as_object_mut().unwrap().remove("$schema");
    schema
}

/// The diagnostics of `src`, as `line: message`.
fn errors(src: &str) -> Vec<String> {
    let (_, diagnostics) = schema_of(files(src, &[]), "cfg");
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

fn has_error(got: &[String], line: usize, text: &str) {
    assert!(
        got.iter()
            .any(|e| e.starts_with(&format!("{line}: ")) && e.contains(text)),
        "no error at {line} containing {text:?}: {got:#?}"
    );
}

#[test]
fn scalars_containers_and_what_is_required() {
    let s = schema(
        r#"from dataclasses import dataclass, field
from datetime import timedelta
from typing import Any, Optional

from encore.config import Config

@dataclass
class Checkout:
    """What checkout allows."""

    max_items: int
    """Most items one order may hold."""
    ratio: float
    enabled: bool
    name: str
    promo_code: Optional[str]
    note: str | None = None
    currencies: list[str] = field(default_factory=list)
    limits: dict[str, int] = field(default_factory=dict)
    extra: Any = None
    timeout: timedelta = timedelta(seconds=30)
    later: int = field(init=False, default=0)

cfg = Config[Checkout]("cfg")
"#,
    );
    assert_eq!(
        s,
        json!({
            "description": "What checkout allows.",
            "type": "object",
            "properties": {
                "max_items": {"type": "integer", "description": "Most items one order may hold."},
                "ratio": {"type": "number"},
                "enabled": {"type": "boolean"},
                "name": {"type": "string"},
                "promo_code": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "note": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "currencies": {"type": "array", "items": {"type": "string"}},
                "limits": {"type": "object", "additionalProperties": {"type": "integer"}},
                "extra": {},
                "timeout": {
                    "type": "string",
                    "x-encore-format": "duration",
                    "pattern": encore_appconfig::schema::DURATION_PATTERN,
                },
            },
            "required": ["max_items", "ratio", "enabled", "name"],
            "additionalProperties": false,
        })
    );
}

#[test]
fn typed_dicts_enums_and_literals() {
    let s = schema(
        r#"from enum import Enum, IntEnum
from typing import Literal, TypedDict
from typing_extensions import NotRequired, Required

import encore.config

class Color(str, Enum):
    RED = "red"
    BLUE = "blue"

class Level(IntEnum):
    LOW = 1
    HIGH = 2

class Base(TypedDict, total=False):
    region: str

class Limits(Base):
    daily: int
    weekly: NotRequired[int]

class Loose(TypedDict, total=False):
    a: int
    b: Required[str]

class Settings(TypedDict):
    color: Color
    level: Level
    mode: Literal["fast", "safe"]
    one: Literal["only"]
    either: Literal["a"] | Literal["b"]
    limits: Limits
    loose: Loose

cfg = encore.config.Config[Settings]("cfg", scope="global")
"#,
    );
    let defs = &s["$defs"];
    assert_eq!(defs["Color"], json!({"enum": ["red", "blue"]}));
    assert_eq!(defs["Level"], json!({"enum": [1, 2]}));
    assert_eq!(
        defs["Limits"]["properties"],
        json!({
            "region": {"type": "string"},
            "daily": {"type": "integer"},
            "weekly": {"type": "integer"},
        })
    );
    assert_eq!(defs["Limits"]["required"], json!(["daily"]));
    assert_eq!(defs["Loose"]["required"], json!(["b"]));
    let props = &s["properties"];
    assert_eq!(props["mode"], json!({"enum": ["fast", "safe"]}));
    assert_eq!(props["one"], json!({"const": "only"}));
    assert_eq!(props["either"], json!({"enum": ["a", "b"]}));
    assert_eq!(props["color"], json!({"$ref": "#/$defs/Color"}));
}

#[test]
fn nested_recursive_and_generic_types_go_in_defs() {
    let s = schema(
        r#"from __future__ import annotations

from dataclasses import dataclass, field
from typing import Generic, Optional, TypeVar

from encore.config import Config

T = TypeVar("T")

@dataclass
class Node:
    name: str
    children: list["Node"] = field(default_factory=list)

@dataclass
class Page(Generic[T]):
    items: list[T]

@dataclass
class Box[U]:
    value: U

@dataclass
class Root:
    tree: Node
    pages: Page[int]
    names: Page[str]
    boxed: Box[bool]
    parent: Optional[Node] = None

cfg = Config[Root]("cfg")
"#,
    );
    let defs = &s["$defs"];
    assert_eq!(
        defs["Node"]["properties"]["children"],
        json!({"type": "array", "items": {"$ref": "#/$defs/Node"}})
    );
    assert_eq!(
        defs["Page[int]"]["properties"]["items"]["items"],
        json!({"type": "integer"})
    );
    assert_eq!(
        defs["Page[str]"]["properties"]["items"]["items"],
        json!({"type": "string"})
    );
    assert_eq!(
        defs["Box[bool]"]["properties"]["value"],
        json!({"type": "boolean"})
    );
    assert_eq!(s["required"], json!(["tree", "pages", "names", "boxed"]));
}

#[test]
fn tagged_unions_of_dataclasses() {
    let s = schema(
        r#"from dataclasses import dataclass
from typing import Literal, Union

from encore.config import Config

@dataclass
class Card:
    kind: Literal["card"]
    last4: str

@dataclass
class Invoice:
    kind: Literal["invoice"]
    days: int = 30

@dataclass
class Payment:
    method: Card | Invoice
    backup: Union[Card, Invoice, None] = None

cfg = Config[Payment]("cfg")
"#,
    );
    assert_eq!(
        s["properties"]["method"],
        json!({"oneOf": [{"$ref": "#/$defs/Card"}, {"$ref": "#/$defs/Invoice"}]})
    );
    assert_eq!(
        s["$defs"]["Card"]["properties"]["kind"],
        json!({"const": "card"})
    );
    // The validator tells the branches apart by the tag.
    let errors = encore_appconfig::validate(
        &{
            let mut full = s.clone();
            full["$schema"] = json!(encore_appconfig::schema::DIALECT);
            full
        },
        &json!({"method": {"kind": "invoice", "days": "many"}}),
        encore_appconfig::Mode::Full,
    );
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].pointer, "/method/days");
}

#[test]
fn constraints_narrow_the_schema() {
    let s = schema(
        r#"from dataclasses import dataclass
from typing import Annotated, Optional

from encore.config import Config, Max, MaxItems, MaxLen, Min, MinItems, MinLen, Pattern

@dataclass
class Limits:
    count: Annotated[int, Min(1), Max(500)]
    ratio: Annotated[float, Min(0.5)]
    code: Annotated[str, MinLen(3), MaxLen(8), Pattern("^[A-Z]+$")]
    tags: Annotated[list[str], MinItems(1), MaxItems(3)]
    maybe: Annotated[Optional[int], Min(-2)] = None

cfg = Config[Limits]("cfg")
"#,
    );
    let p = &s["properties"];
    assert_eq!(
        p["count"],
        json!({"type": "integer", "minimum": 1, "maximum": 500})
    );
    assert_eq!(p["ratio"], json!({"type": "number", "minimum": 0.5}));
    assert_eq!(
        p["code"],
        json!({"type": "string", "minLength": 3, "maxLength": 8, "pattern": "^[A-Z]+$"})
    );
    assert_eq!(
        p["tags"],
        json!({"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 3})
    );
    assert_eq!(
        p["maybe"],
        json!({"anyOf": [{"type": "integer", "minimum": -2}, {"type": "null"}]})
    );
}

#[test]
fn constraints_that_do_not_fit_are_reported() {
    let got = errors(
        r#"from dataclasses import dataclass
from typing import Annotated

from encore.config import Config, Max, MinLen, Min, Pattern

@dataclass
class Limits:
    a: Annotated[str, Min(1)]
    b: Annotated[int, Min(5), Max(1)]
    c: Annotated[str, Pattern("([")]
    d: Annotated[int, MinLen(1)]

cfg = Config[Limits]("cfg")
"#,
    );
    has_error(&got, 8, "`Min` applies to an `int` or a `float`");
    has_error(&got, 9, "`Min` (5) is above `Max` (1)");
    has_error(&got, 10, "the pattern is not a valid regex");
    has_error(&got, 11, "`MinLen` applies to a `str`");
}

#[test]
fn what_cannot_be_described_is_refused_where_it_is() {
    let got = errors(
        r#"from dataclasses import InitVar, dataclass
from enum import Enum, auto
from typing import TypedDict

from pydantic import BaseModel

from encore.config import Config

class Plain:
    x: int

class Model(BaseModel):
    x: int

class Auto(Enum):
    A = auto()

class WithDefault(TypedDict):
    x: int = 1

@dataclass
class Bad:
    a: tuple[int, int]
    b: set[str]
    c: bytes
    d: Plain
    e: Model
    f: Auto
    g: list
    h: dict[int, str]
    i: str | int
    j: Missing
    k: InitVar[int]
    l: WithDefault

cfg = Config[Bad]("cfg")
"#,
    );
    has_error(&got, 23, "a tuple is not supported");
    has_error(&got, 24, "a set is not supported");
    has_error(&got, 25, "bytes are not supported");
    has_error(&got, 9, "`Plain` is not a type Encore can describe");
    has_error(&got, 12, "pydantic models are not supported");
    has_error(
        &got,
        16,
        "enum member values must be string or integer literals",
    );
    has_error(&got, 29, "must specify its element type");
    has_error(&got, 30, "dict keys must be `str`");
    has_error(&got, 31, "cannot distinguish the members of this union");
    has_error(&got, 32, "`Missing` is not defined here");
    has_error(&got, 33, "`InitVar` is not supported");
    has_error(&got, 19, "`TypedDict` fields cannot have default values");
    assert!(
        got.iter().all(|e| !e.starts_with("0:")),
        "every error has a place: {got:#?}"
    );
}

#[test]
fn a_secret_fields_scope_is_its_configs() {
    let src = r#"from dataclasses import dataclass

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Payments:
    endpoint: str
    api_key: Secret[str] = Secret[str]("StripeKey")
    webhook: Secret[str] = Secret[str]("WebhookSecret")

cfg = Config[Payments]("cfg")
stripe_key = Secret[str]("StripeKey")
webhook_secret = Secret[str]("WebhookSecret")
"#;
    let s = schema(src);
    assert_eq!(
        s["properties"]["api_key"]["x-encore-secret"],
        json!("StripeKey")
    );
    assert_eq!(s["required"], json!(["endpoint"]));
    let (meta, _) = parse_app(files(src, &[]));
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

    // The same field in a shared config reads a shared secret, and in a
    // global one a global secret.
    for scope in ["shared", "global"] {
        let src = format!(
            r#"from dataclasses import dataclass

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Payments:
    api_key: Secret[str] = Secret[str]("StripeKey")

cfg = Config[Payments]("cfg", scope="{scope}")
stripe_key = Secret[str]("StripeKey", scope="{scope}")
"#
        );
        let s = schema(&src);
        assert_eq!(
            s["properties"]["api_key"]["x-encore-secret"],
            json!("StripeKey"),
            "{scope}"
        );
    }
}

#[test]
fn a_secret_is_read_by_a_field_not_the_whole_value() {
    let got = errors(
        r#"from encore.config import Config
from encore.secrets import Secret

cfg = Config[Secret[str]]("cfg")
"#,
    );
    has_error(
        &got,
        4,
        "a config cannot be a bare secret or `None`: declare a dataclass or `TypedDict` with fields",
    );
}

#[test]
fn secret_fields_are_secret_and_name_their_secret() {
    let got = errors(
        r#"from dataclasses import dataclass

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Shared:
    a: Secret[str]
    b: Secret[str] = Secret[str]("Key", scope="shared")
    c: Secret[bytes] = Secret[bytes]("Mine")
    d: list[Secret[str]]
    e: Secret[int] = Secret[int]("Num")
    f: Secret[str] = Secret[bytes]("Bytes")

cfg = Config[Shared]("cfg", scope="shared")
"#,
    );
    has_error(&got, 8, "must specify the secret name via a default value");
    has_error(&got, 9, "a config's secret field cannot specify `scope`");
    has_error(&got, 10, "a secret holds a `str`");
    has_error(&got, 11, "can't be inside a list");
    has_error(&got, 12, "a secret holds a `str`");
    has_error(&got, 13, "a secret holds a `str`");
}

#[test]
fn secret_fields_are_not_inside_unions_or_collections() {
    // A union member with a secret field, and a list and a dict of a
    // dataclass holding one.
    let got = errors(
        r#"from dataclasses import dataclass
from typing import Literal

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Card:
    kind: Literal["card"]
    api_key: Secret[str] = Secret[str]("StripeKey")

@dataclass
class Invoice:
    kind: Literal["invoice"]
    days: int

@dataclass
class Region:
    api_key: Secret[str] = Secret[str]("StripeKey")

@dataclass
class Payments:
    payment: Card | Invoice
    cards: list[Card]
    by_region: dict[str, Region]

cfg = Config[Payments]("cfg")
stripe_key = Secret[str]("StripeKey")
"#,
    );
    has_error(&got, 23, "a secret field cannot be inside a union");
    has_error(&got, 24, "can't be inside a list");
    has_error(&got, 25, "can't be inside a dict");
    assert_eq!(got.len(), 3, "{got:#?}");
}

#[test]
fn a_recursive_type_does_not_hide_a_secret_field_in_a_collection() {
    // `Node` is still being lowered where `list["Node"]` is, so only a look
    // once every definition is in finds the secret field the list holds.
    let got = errors(
        r#"from dataclasses import dataclass, field

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Node:
    children: list["Node"] = field(default_factory=list)
    api_key: Secret[str] = Secret[str]("ApiKey")

@dataclass
class Tree:
    api_key: Secret[str] = Secret[str]("ApiKey")
    branches: dict[str, "Tree"] = field(default_factory=dict)

cfg = Config[Node]("cfg")
tree = Config[Tree]("tree")
api_key = Secret[str]("ApiKey")
"#,
    );
    assert_eq!(
        got,
        [
            "16: secret fields cannot be nested inside a list (`Node.children` contains a secret field)",
            "17: secret fields cannot be nested inside a map (`Tree.branches` contains a secret field)",
        ]
    );

    // Recursion that holds no secret field is a type like any other.
    let got = errors(
        r#"from dataclasses import dataclass, field

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Node:
    name: str
    children: list["Node"] = field(default_factory=list)

@dataclass
class Menu:
    root: Node
    api_key: Secret[str] = Secret[str]("ApiKey")

cfg = Config[Menu]("cfg")
api_key = Secret[str]("ApiKey")
"#,
    );
    assert_eq!(got, Vec::<String>::new());
}

#[test]
fn a_recursive_type_holding_a_secret_field_is_refused() {
    // Directly, and through a list the type's own lowering can't yet see a
    // secret in.
    for field in ["left: Optional[Node] = None", "children: list[Node]"] {
        let got = errors(&format!(
            r#"from __future__ import annotations

from dataclasses import dataclass
from typing import Optional

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Node:
    {field}
    key: Secret[str] = Secret[str]("Key")

cfg = Config[Node]("cfg")
key = Secret[str]("Key")
"#
        ));
        if field.starts_with("left") {
            has_error(
                &got,
                10,
                "recursive type `Node` cannot contain a secret field",
            );
            assert_eq!(got.len(), 1, "{got:#?}");
        } else {
            // For the same reason, or as a list of a type that holds one.
            assert!(
                !got.is_empty() && got.iter().all(|e| e.contains("secret field")),
                "{got:#?}"
            );
        }
    }

    // Beside a recursive type, or nested in one that isn't, it is read.
    let src = r#"from __future__ import annotations

from dataclasses import dataclass
from typing import Optional

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Node:
    label: str
    left: Optional[Node] = None

@dataclass
class Stripe:
    key: Secret[str] = Secret[str]("Key")

@dataclass
class Payments:
    tree: Node
    stripe: Stripe

cfg = Config[Payments]("cfg")
key = Secret[str]("Key")
"#;
    let s = schema(src);
    assert_eq!(
        s["$defs"]["Node"]["properties"]["left"]["anyOf"][0],
        json!({"$ref": "#/$defs/Node"})
    );
    let (meta, _) = parse_app(files(src, &[]));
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
fn types_resolve_across_modules() {
    let s = schema_with(
        r#"import orders.kinds
from orders import shapes
from .types import Checkout as C

from encore.config import Config

cfg = Config[C]("cfg")
other = Config[shapes.Shape]("other")
third = Config[orders.kinds.Kind]("third")
"#,
        &[
            (
                "orders/types.py",
                r#"from dataclasses import dataclass

from .shared import Promo

@dataclass
class Checkout:
    promo: Promo
"#,
            ),
            (
                "orders/shared.py",
                r#"from dataclasses import dataclass

@dataclass
class Promo:
    code: str
"#,
            ),
            (
                "orders/shapes.py",
                "from typing import TypedDict\n\nclass Shape(TypedDict):\n    sides: int\n",
            ),
            (
                "orders/kinds.py",
                "from typing import TypedDict\n\nclass Kind(TypedDict):\n    name: str\n",
            ),
            ("orders/__init__.py", ""),
        ],
    );
    assert_eq!(
        s["$defs"]["Promo"]["properties"]["code"],
        json!({"type": "string"})
    );
    assert_eq!(s["properties"]["promo"], json!({"$ref": "#/$defs/Promo"}));
}

#[test]
fn declarations_are_checked_like_secrets() {
    // Outside a service.
    let (_, diagnostics) = parse_app(vec![FileInput::python(
        native_path("/app/lib/flags.py"),
        "from encore.config import Config\n\nc = Config[bool](\"c\")\n",
    )]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::ConfigOutsideService);

    // Twice in one service, a bad name, no value type, not at module level.
    let got = errors(
        r#"from encore.config import Config

a = Config[bool]("a")
b = Config[bool]("a")
c = Config[bool]("feature-flags")
d = Config("d", scope="global")

def f():
    e = Config[bool]("e")

g = Config[bool]("g", scope=SCOPE)
h = Config[bool]("h", scope="app")
i = Config[bool]("i", live=True)
"#,
    );
    has_error(&got, 4, "config \"a\" is already defined");
    has_error(&got, 5, "invalid config name");
    has_error(&got, 6, "a config must name its value's type");
    has_error(&got, 9, "configs must be defined as module-level variables");
    has_error(&got, 11, "the scope must be a string literal");
    has_error(&got, 12, "unknown scope \"app\"");
    has_error(
        &got,
        13,
        "`live` is not an option of a Config: its options are `scope` and `tags`",
    );

    // The scopes.
    let (meta, diagnostics) = parse_app(files(
        r#"from encore.config import Config

a = Config[bool]("a")
b = Config[int]("b", scope="shared")
c = Config[str]("c", scope="global")
s = Config[str]("s", scope="service")
"#,
        &[],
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
            ("s", ConfigScope::Service, Some("orders")),
        ]
    );
}

#[test]
fn reads_are_usage_and_reach_the_metadata() {
    let lib = r#"from dataclasses import dataclass

from encore.config import Config
from encore.secrets import Secret

@dataclass
class Payments:
    api_key: Secret[str] = Secret[str]("StripeKey")

payments = Config[Payments]("payments", scope="shared")
stripe_key = Secret[str]("StripeKey", scope="shared")
"#;
    let files = vec![
        FileInput::new(
            native_path("/app/pyproject.toml"),
            "[project]\nname = \"app\"\n",
            FileRole::PyProject,
        ),
        FileInput::python(native_path("/app/shared/__init__.py"), ""),
        FileInput::python(native_path("/app/shared/payments.py"), lib),
        FileInput::encore_service(native_path("/app/orders/encore.service.json"), SERVICE),
        FileInput::python(
            native_path("/app/orders/main.py"),
            r#"from encore.config import Config
from shared.payments import payments

checkout = Config[int]("checkout")

def handle():
    limit = checkout.value
    key = payments.value.api_key.value
    _ = checkout.name
    checkout.on_change(print)
"#,
        ),
    ];
    let encore_parser::ParsedApp {
        metadata: meta,
        usage,
        diagnostics,
        ..
    } = parse_app_with_usage(files);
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
            (Secret, "StripeKey", 8),
            (Config, "checkout", 7),
            (Config, "checkout", 10),
            (Config, "payments", 8),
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
}

#[test]
fn a_config_name_has_one_scope_across_the_app() {
    // Two services may each declare their own config of one name.
    let billing = r#"{ "name": "billing", "lang": "python" }"#;
    let own = "from encore.config import Config\n\nlimits = Config[int](\"limits\")\n";
    let mut app = files(own, &[]);
    app.push(FileInput::encore_service(
        native_path("/app/billing/encore.service.json"),
        billing,
    ));
    app.push(FileInput::python(native_path("/app/billing/main.py"), own));
    let (_, diagnostics) = parse_app(app);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    // But not as a service's own and as a shared or global config.
    for scope in ["shared", "global"] {
        let mut app = files(own, &[]);
        app.push(FileInput::encore_service(
            native_path("/app/billing/encore.service.json"),
            billing,
        ));
        app.push(FileInput::python(
            native_path("/app/billing/main.py"),
            format!("from encore.config import Config\n\nlimits = Config[int](\"limits\", scope=\"{scope}\")\n"),
        ));
        let (_, diagnostics) = parse_app(app);
        let messages: Vec<_> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            [format!(
                "config \"limits\" in service \"orders\" conflicts with a {scope} config of the \
                 same name; a config name cannot have multiple scopes across the app"
            )],
            "{scope}"
        );
    }
}
