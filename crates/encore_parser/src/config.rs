//! A config's schema, whatever language declares it: what metadata assembly,
//! usage, validation and `encore secret` read, dispatched to the frontend of
//! the declaring file.
//!
//! Each frontend lowers the type a config is declared with to an
//! [`encore_appconfig::schema::Document`], refusing (with a diagnostic at the
//! problem, `ENC0040`) any type it cannot describe exactly as the language's
//! decoder reads it, and hands it to [`lowered`].

use std::collections::BTreeMap;

use encore_appconfig::schema::{Document, Schema};
use salsa::Accumulator;

use crate::db::Db;
use crate::ir::{ConfigSecretField, Diagnostic, ErrorCode, SecretScope, SourceRange};
use crate::queries::{Diag, FileRole, Item, SourceFile, Workspace};

/// What metadata assembly takes from a config's type: its schema and its
/// secret fields. Span-free, so it backdates when an edit leaves them alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct ConfigSchema {
    /// The rendered JSON Schema; `None` when the type cannot be described.
    pub json_schema: Option<String>,
    pub secret_fields: Vec<ConfigSecretField>,
}

/// Where a secret field of a config's type is declared.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct SecretSite {
    pub name: String,
    pub scope: SecretScope,
    /// Whether the config field accepts an unset secret (e.g. `OptionalSecret`
    /// or `Option<Secret>`). A required field (`false`) cannot reference a
    /// secret declared as `OptionalSecret`.
    pub optional: bool,
    /// The declaring file, as the workspace names it.
    pub path: String,
    pub range: SourceRange,
}

/// A config's schema, with where its secret fields are declared.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct ConfigLowering {
    pub schema: ConfigSchema,
    pub secret_sites: Vec<SecretSite>,
}

/// The lowering of the config `item`, declared in `file`, by the frontend of
/// `file`'s language. Reports what it cannot describe.
pub fn config_lowering<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    item: Item<'db>,
) -> &'db ConfigLowering {
    static NONE: ConfigLowering = ConfigLowering {
        schema: ConfigSchema {
            json_schema: None,
            secret_fields: Vec::new(),
        },
        secret_sites: Vec::new(),
    };
    match file.role(db) {
        FileRole::Rust => crate::rs::config::rs_config_lowering(db, ws, file, item),
        FileRole::Go => crate::go::config::go_config_lowering(db, ws, file, item),
        FileRole::TypeScript => crate::ts::config::ts_config_lowering(db, ws, file, item),
        FileRole::Python => crate::py::config::py_config_lowering(db, ws, file, item),
        _ => &NONE,
    }
}

/// [`config_lowering`]'s span-free part, which backdates.
#[salsa::tracked]
pub fn config_schema<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    file: SourceFile,
    item: Item<'db>,
) -> ConfigSchema {
    config_lowering(db, ws, file, item).schema.clone()
}

/// The schema a frontend lowered `doc` to, with its secret fields, as
/// metadata carries them. A schema [`refuse_recursive_secrets`] refuses has
/// none, so that no value is read without its secrets' placeholders.
pub fn lowered(doc: &Document) -> ConfigSchema {
    if doc.recursive_secret().is_some() {
        return ConfigSchema::default();
    }
    let json = doc.to_json();
    let secret_fields = encore_appconfig::secrets::secret_fields(&json)
        .into_iter()
        .map(|f| ConfigSecretField {
            name: f.name,
            field: f
                .path
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join("."),
        })
        .collect();
    ConfigSchema {
        json_schema: Some(doc.to_json_string()),
        secret_fields,
    }
}

/// Refuses, at `at`, a secret field a list, map or union of `doc` holds, and
/// says whether there was one. Each frontend refuses one where it lowers the
/// collection, but a definition still being lowered is not in its `defs` yet:
/// `children: Vec<Node>` inside `Node` gets past that check. So this looks
/// again once every definition is in. Called from a frontend's lowering, so
/// the diagnostics are that query's.
pub fn refuse_secrets_in_collections(db: &dyn Db, doc: &Document, at: SourceRange) -> bool {
    let found = secrets_in_collections(doc);
    for message in &found {
        Diag(Diagnostic::error(
            ErrorCode::UnsupportedConfigType,
            message.clone(),
            Some(at),
        ))
        .accumulate(db);
    }
    !found.is_empty()
}

/// What [`refuse_secrets_in_collections`] reports: one message for each list,
/// map or union in the root or a definition whose elements hold a secret field.
fn secrets_in_collections(doc: &Document) -> Vec<String> {
    fn walk(schema: &Schema, path: &str, defs: &BTreeMap<String, Schema>, out: &mut Vec<String>) {
        let named = || match path {
            "" => "the config's value".to_string(),
            path => format!("`{path}`"),
        };
        match schema {
            Schema::Array { items, .. } if items.holds_secret(defs) => out.push(format!(
                "secret fields cannot be nested inside a list ({} contains a secret field)",
                named()
            )),
            Schema::Map { values } if values.holds_secret(defs) => out.push(format!(
                "secret fields cannot be nested inside a map ({} contains a secret field)",
                named()
            )),
            Schema::OneOf(branches) if branches.iter().any(|b| b.holds_secret(defs)) => {
                out.push(format!(
                    "secret fields cannot be nested inside a union or enum ({} has a variant \
                     containing a secret field)",
                    named()
                ))
            }
            Schema::Nullable(inner) => walk(inner, path, defs, out),
            Schema::Object(props) => {
                for p in props {
                    let path = match path {
                        "" => p.name.clone(),
                        path => format!("{path}.{}", p.name),
                    };
                    walk(&p.schema, &path, defs, out);
                }
            }
            // A definition is looked at on its own, below; what a collection
            // without a secret holds has none either.
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&doc.root, "", &doc.defs, &mut out);
    for (name, schema) in &doc.defs {
        walk(schema, name, &doc.defs, &mut out);
    }
    out
}

/// Refuses a definition of `doc` that refers to itself (directly or through
/// others) and holds a secret field, and says whether there was one. The
/// field would be at every depth of a value, while the runtime puts a
/// secret's placeholder at one path (see [`encore_appconfig::secrets`]). A
/// frontend's own checks can't see it, as a definition is not done when it
/// first refers to itself. The diagnostic is where `def_range` says the
/// definition is declared, or else at `at`. Called from a frontend's
/// lowering, so the diagnostic is that query's.
pub fn refuse_recursive_secrets(
    db: &dyn Db,
    doc: &Document,
    def_range: impl Fn(&str) -> Option<SourceRange>,
    at: SourceRange,
) -> bool {
    let Some(name) = doc.recursive_secret() else {
        return false;
    };
    Diag(Diagnostic::error(
        ErrorCode::UnsupportedConfigType,
        format!(
            "recursive type `{name}` cannot contain a secret field because secrets must live \
             at a fixed path; move the secret field outside the recursive type"
        ),
        Some(def_range(name).unwrap_or(at)),
    ))
    .accumulate(db);
    true
}
