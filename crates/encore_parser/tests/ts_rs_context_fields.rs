//! TypeScript and Rust Request Context fields (ADR 0009): declarations with
//! their options and schemas, `named` Binds checked against the declaration
//! in any language, and what is refused.

use std::collections::BTreeMap;

use encore_parser::ir::{ContextField, Diagnostic, ErrorCode, Resource};
use encore_parser::{FileInput, parse_app};
use serde_json::{Value, json};

/// The context fields by name, and the diagnostics.
fn parse(files: Vec<FileInput>) -> (BTreeMap<String, ContextField>, Vec<Diagnostic>) {
    let (meta, diagnostics) = parse_app(files);
    let fields = meta
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::ContextField(f) => Some((f.name.clone(), f.clone())),
            _ => None,
        })
        .collect();
    (fields, diagnostics)
}

fn schema(field: &ContextField) -> Value {
    let mut schema: Value = serde_json::from_str(field.json_schema.as_deref().unwrap()).unwrap();
    schema.as_object_mut().unwrap().remove("$schema");
    schema
}

fn ts_service(name: &str) -> FileInput {
    FileInput::encore_service(
        format!("/app/{name}/encore.service.json"),
        format!(r#"{{ "name": "{name}", "lang": "typescript" }}"#),
    )
}

fn rs_service(name: &str) -> FileInput {
    FileInput::encore_service(
        format!("/app/{name}/encore.service.json"),
        format!(r#"{{ "name": "{name}", "lang": "rust" }}"#),
    )
}

const TS_AUTH: &str = r#"import { Field } from "@encore.dev/sdk/reqctx";

/** Who a request is made for. */
export interface UserInfo {
  id: string;
  admin?: boolean;
}

/** The signed-in user. */
export const user = new Field<UserInfo>("user", { pubsub: true });

export const tenant = new Field<string>("tenant-id", { trace: true, pubsub: false });
"#;

const RS_AUTH: &str = r#"use encore::reqctx::Field;
use serde::{Deserialize, Serialize};

/// Who a request is made for.
#[derive(Serialize, Deserialize)]
pub struct UserInfo {
    pub id: String,
    #[serde(default)]
    pub admin: bool,
}

/// The signed-in user.
pub static USER: Field<UserInfo> = Field::new("user").pubsub();

pub static TENANT: Field<String> = Field::new("tenant-id").trace();
"#;

fn assert_auth_fields(fields: &BTreeMap<String, ContextField>) {
    let user = &fields["user"];
    assert!(user.pubsub && !user.trace);
    let got = schema(user);
    assert_eq!(got["type"], "object", "{got:#}");
    assert_eq!(
        got["properties"]["id"],
        json!({"type": "string"}),
        "{got:#}"
    );
    assert_eq!(got["properties"]["admin"]["type"], "boolean", "{got:#}");
    assert_eq!(got["required"], json!(["id"]), "{got:#}");
    let tenant = &fields["tenant-id"];
    assert!(!tenant.pubsub && tenant.trace);
    assert_eq!(schema(tenant), json!({"type": "string"}));
}

#[test]
fn a_typescript_field_has_its_options_and_schema() {
    let (fields, diagnostics) = parse(vec![
        ts_service("auth"),
        FileInput::typescript("/app/auth/fields.ts", TS_AUTH),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_auth_fields(&fields);
}

#[test]
fn a_rust_field_has_its_options_and_schema() {
    let (fields, diagnostics) = parse(vec![
        rs_service("auth"),
        FileInput::rust("/app/auth/src/main.rs", RS_AUTH),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_auth_fields(&fields);
}

#[test]
fn fields_are_bound_by_name_across_languages() {
    let (fields, diagnostics) = parse(vec![
        ts_service("auth"),
        FileInput::typescript("/app/auth/fields.ts", TS_AUTH),
        rs_service("billing"),
        FileInput::rust(
            "/app/billing/src/main.rs",
            r#"use encore::reqctx::Field;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Customer {
    id: String,
    #[serde(default)]
    admin: bool,
}

static USER: Field<Customer> = Field::named("user");
static TENANT: Field<String> = Field::named("tenant-id");
"#,
        ),
        ts_service("orders"),
        FileInput::typescript(
            "/app/orders/main.ts",
            r#"import { Field } from "@encore.dev/sdk/reqctx";

type Buyer = { id: string; admin?: boolean };
const user = Field.named<Buyer>("user");
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(fields.len(), 2);
}

/// A type with the same required properties, declared in another order,
/// has the same values: its binding is the declaration's.
#[test]
fn a_named_binding_may_declare_its_properties_in_another_order() {
    let (_, diagnostics) = parse(vec![
        ts_service("auth"),
        FileInput::typescript(
            "/app/auth/fields.ts",
            r#"import { Field } from "@encore.dev/sdk/reqctx";

export interface Member {
  id: string;
  org: string;
  role: "admin" | "member";
}

export const member = new Field<Member>("member");
"#,
        ),
        rs_service("billing"),
        FileInput::rust(
            "/app/billing/src/main.rs",
            r#"use encore::reqctx::Field;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Member,
    Admin,
}

#[derive(Serialize, Deserialize)]
struct Member {
    role: Role,
    org: String,
    id: String,
}

static MEMBER: Field<Member> = Field::named("member");
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_named_binding_of_another_shape_or_name_is_refused() {
    let (_, diagnostics) = parse(vec![
        rs_service("auth"),
        FileInput::rust("/app/auth/src/main.rs", RS_AUTH),
        ts_service("orders"),
        FileInput::typescript(
            "/app/orders/main.ts",
            r#"import { Field } from "@encore.dev/sdk/reqctx";

const user = Field.named<{ id: number }>("user");
const plan = Field.named<string>("plan");
"#,
        ),
        rs_service("billing"),
        FileInput::rust(
            "/app/billing/src/main.rs",
            r#"use encore::reqctx::Field;

static TENANT: Field<u32> = Field::named("tenant-id");
"#,
        ),
    ]);
    let messages: Vec<_> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    assert_eq!(diagnostics.len(), 3, "{messages:#?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.code == ErrorCode::UnknownNamedResource)
    );
    for name in ["\"user\"", "\"tenant-id\""] {
        assert!(
            messages
                .iter()
                .any(|(_, m)| m.contains(name) && m.contains("differ")),
            "{messages:#?}"
        );
    }
    assert!(
        messages
            .iter()
            .any(|(_, m)| m.contains("no context field named \"plan\"")),
        "{messages:#?}"
    );
}

#[test]
fn typescript_declarations_are_validated() {
    let (_, diagnostics) = parse(vec![
        ts_service("auth"),
        FileInput::typescript(
            "/app/auth/fields.ts",
            r#"import { Field } from "@encore.dev/sdk/reqctx";
import type { Secret } from "@encore.dev/sdk/config";

const flag = true;

export const a = new Field<string>("TenantID");
export const b = new Field<string>("user");
export const c = new Field<string>("user");
export const d = new Field<string>("plan", { pubsub: flag });
export const e = new Field<{ key: Secret<"Key"> }>("keyed");
export const f = new Field("untyped");
export const g = new Field<string>("opts", { messages: true });

export function local() {
  return new Field<string>("inner");
}
"#,
        ),
    ]);
    let by_code = |code| {
        diagnostics
            .iter()
            .filter(|d| d.code == code)
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_code(ErrorCode::InvalidResourceName).len(),
        1,
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::DuplicateResource),
        [
            "context field \"user\" is already defined; declare it once, and bind it elsewhere \
             with `Field.named<T>(\"user\")`"
        ],
        "{diagnostics:#?}"
    );
    assert!(
        by_code(ErrorCode::InvalidConstructorArguments)
            .iter()
            .any(|m| m.contains("must name its value's type")),
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::InvalidResourceBinding).len(),
        1,
        "{diagnostics:#?}"
    );
    assert!(
        by_code(ErrorCode::UnsupportedConfigType)
            .iter()
            .any(|m| m.contains("cannot read a secret")),
        "{diagnostics:#?}"
    );
    // `pubsub: flag` and `messages`: options are literal, and known.
    assert_eq!(
        by_code(ErrorCode::InvalidConfig).len(),
        2,
        "{diagnostics:#?}"
    );
    assert_eq!(diagnostics.len(), 7, "{diagnostics:#?}");
}

#[test]
fn rust_declarations_are_validated() {
    let (_, diagnostics) = parse(vec![
        rs_service("auth"),
        FileInput::rust(
            "/app/auth/src/main.rs",
            r#"use encore::reqctx::Field;
use encore::secrets::Secret;

#[derive(serde::Deserialize)]
struct Keyed {
    key: Secret,
}

static A: Field<String> = Field::new("TenantID");
static B: Field<String> = Field::new("user");
static C: Field<String> = Field::new("user").pubsub();
static D: Field<String> = Field::new("plan").pubsub().pubsub();
static E: Field<Keyed> = Field::new("keyed");
static F: Field<String> = Field::new("opts").messages();
static G: Field<String> = Field::named("user").trace();

fn local() {
    let _ = Field::<String>::new("inner");
}
"#,
        ),
    ]);
    let by_code = |code| {
        diagnostics
            .iter()
            .filter(|d| d.code == code)
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_code(ErrorCode::InvalidResourceName).len(),
        1,
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::DuplicateResource),
        [
            "context field \"user\" is already defined; declare it once, and bind it elsewhere \
             with `Field::named(\"user\")`"
        ],
        "{diagnostics:#?}"
    );
    let ctor = by_code(ErrorCode::InvalidConstructorArguments);
    assert!(
        ctor.iter()
            .any(|m| m.contains("`pubsub` is set more than once")),
        "{diagnostics:#?}"
    );
    assert!(
        ctor.iter()
            .any(|m| m.contains("`messages` is not a context field option")),
        "{diagnostics:#?}"
    );
    assert!(
        ctor.iter()
            .any(|m| m.contains("`trace` cannot be set on `Field::named`")),
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::InvalidResourceBinding).len(),
        1,
        "{diagnostics:#?}"
    );
    assert!(
        by_code(ErrorCode::UnsupportedConfigType)
            .iter()
            .any(|m| m.contains("cannot read a secret")),
        "{diagnostics:#?}"
    );
    assert_eq!(diagnostics.len(), 7, "{diagnostics:#?}");
}

#[test]
fn a_named_binding_must_name_its_type() {
    let (_, diagnostics) = parse(vec![
        ts_service("auth"),
        FileInput::typescript("/app/auth/fields.ts", TS_AUTH),
        ts_service("orders"),
        FileInput::typescript(
            "/app/orders/main.ts",
            r#"import { Field } from "@encore.dev/sdk/reqctx";

const user = Field.named("user");
"#,
        ),
        rs_service("billing"),
        FileInput::rust(
            "/app/billing/src/main.rs",
            r#"use encore::reqctx::Field;

type Tenant = Field<String>;

static TENANT: Tenant = Field::named("tenant-id");
"#,
        ),
    ]);
    let messages: Vec<_> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    assert_eq!(diagnostics.len(), 2, "{messages:#?}");
    assert!(
        messages
            .iter()
            .any(|(code, m)| *code == ErrorCode::InvalidConstructorArguments
                && m.contains("`const user = Field.named<User>(\"user\")`")),
        "{messages:#?}"
    );
    assert!(
        messages
            .iter()
            .any(|(code, m)| *code == ErrorCode::InvalidConstructorArguments
                && m.contains("`static TENANT: Field<User> = Field::named(\"tenant-id\");`")),
        "{messages:#?}"
    );
}

#[test]
fn a_rust_field_may_be_a_const() {
    let (fields, diagnostics) = parse(vec![
        rs_service("auth"),
        FileInput::rust(
            "/app/auth/src/main.rs",
            r#"use encore::reqctx::Field;
use encore::secrets::Secret;

#[derive(serde::Deserialize)]
struct Keyed {
    key: Secret,
}

const TENANT: Field<String> = Field::new("tenant-id").pubsub();
const KEYED: Field<Keyed> = Field::new("keyed").pubsub();
"#,
        ),
    ]);
    assert_eq!(schema(&fields["tenant-id"]), json!({"type": "string"}));
    assert!(fields["keyed"].json_schema.is_none());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::UnsupportedConfigType);
    assert!(
        diagnostics[0].message.contains("cannot read a secret"),
        "{diagnostics:#?}"
    );
}

#[test]
fn rust_fields_in_inline_modules_are_their_own() {
    // Each module imports `Field` itself, and names its field `USER`.
    let (fields, diagnostics) = parse(vec![
        rs_service("auth"),
        FileInput::rust(
            "/app/auth/src/main.rs",
            r#"mod a {
    use encore::reqctx::Field;

    pub static USER: Field<String> = Field::new("user").trace();
}

mod b {
    use encore::reqctx::Field;

    pub static USER: Field<bool> = Field::new("admin");
}
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert!(fields["user"].trace);
    assert_eq!(schema(&fields["user"]), json!({"type": "string"}));
    assert_eq!(schema(&fields["admin"]), json!({"type": "boolean"}));
}

#[test]
fn rust_field_types_follow_edits_to_their_inline_module() {
    use encore_parser::ParseSession;
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("encore.service.json"),
        r#"{ "name": "auth", "lang": "rust" }"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let path = root.join("src/main.rs");
    let source = r#"mod declared {
    use encore::reqctx::Field;
    type Value = String;
    pub static USER: Field<Value> = Field::new("user").trace();
}
mod named {
    use encore::reqctx::Field;
    type Value = bool;
    pub const USER: Field<Value> = Field::named("user");
}
"#;
    fs::write(&path, source).unwrap();
    let mut session = ParseSession::seed(root.to_path_buf());
    let check_mismatch = |session: &ParseSession, text: &str| {
        let out = session.output();
        assert_eq!(out.diagnostics.len(), 1, "{:#?}", out.diagnostics);
        let d = &out.diagnostics[0];
        assert_eq!(d.code, ErrorCode::UnknownNamedResource);
        let range = d.range.unwrap();
        assert_eq!(
            &text[range.lo as usize..range.hi as usize],
            r#"Field::named("user")"#
        );
    };
    check_mismatch(&session, source);

    let shifted = format!("// café\n{source}");
    fs::write(&path, &shifted).unwrap();
    session.apply_changes(std::slice::from_ref(&path));
    check_mismatch(&session, &shifted);

    fs::write(
        &path,
        shifted.replace("type Value = bool", "type Value = String"),
    )
    .unwrap();
    session.apply_changes(&[path]);
    let out = session.output();
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
}
