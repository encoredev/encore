//! What an app's secrets are called, and where each one is declared.
//!
//! The metadata is span-free (see [`crate::queries::ResourceInfo`]), which is
//! right for what it feeds but leaves a tool that manages secret *values* with
//! nothing to point at. `encore secret` needs to say "the users service declares
//! that, at users/src/keys.rs:12", so [`declarations`] reads the positions the
//! metadata deliberately leaves out.

use std::collections::HashMap;

use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

use crate::db::Db;
use crate::ir::{Resource, ResourceKind, SecretScope};
use crate::queries::{Workspace, module_items, service_roots};

/// Whether `name` is a usable secret name: an identifier.
///
/// A letter or underscore, then letters, digits and underscores, and at least
/// one character. "Letter" and "digit" are the Unicode categories L and Nd —
/// what Go's `unicode.IsLetter` and `unicode.IsDigit` test — so every language's
/// frontend and the CLI agree on which names exist. `char::is_alphabetic` and
/// `char::is_numeric` are both broader.
pub fn is_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let letter = |c: char| c == '_' || c.general_category_group() == GeneralCategoryGroup::Letter;
    letter(first)
        && chars.all(|c| letter(c) || c.general_category() == GeneralCategory::DecimalNumber)
}

/// Names by scope and owning service, mapped to whether all declarations
/// of the name are optional. Config and dotenv validation don't need the
/// positions or documentation collected by [`declarations`].
type DeclaredSecrets = HashMap<(SecretScope, Option<String>), HashMap<String, bool>>;

#[salsa::tracked(returns(ref))]
pub(crate) fn declared_secrets(db: &dyn Db, ws: Workspace) -> DeclaredSecrets {
    let roots = service_roots(db, ws);
    let mut declared = DeclaredSecrets::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::Secret(secret) = item.data(db) else {
                continue;
            };
            let owner = match secret.scope {
                SecretScope::Service => roots.owner(file.path(db)).map(str::to_string),
                _ => None,
            };
            declared
                .entry((secret.scope, owner))
                .or_default()
                .entry(item.name(db).clone())
                .and_modify(|opt| *opt = *opt && secret.optional)
                .or_insert(secret.optional);
        }
    }
    declared
}

/// One place an app declares a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretDecl {
    pub name: String,
    pub scope: SecretScope,
    /// The declaring service, for [`SecretScope::Service`]. `None` for the
    /// other scopes, and for a service-scoped secret declared outside any
    /// service — which [`crate::validate`] rejects.
    pub service: Option<String>,
    /// The declaring file, as the workspace names it.
    pub path: String,
    /// The 1-based line the name is written on.
    pub line: u32,
    /// What the declaration documents about the secret: its doc comment, else
    /// its `description` option — the doc the app's metadata carries.
    pub doc: Option<String>,
    /// Whether the secret is declared optional (`OptionalSecret`).
    pub optional: bool,
    /// For an optional secret, the envset expression of environments where it
    /// is still required to be set for deploys (`None` means optional everywhere).
    pub required_in: Option<String>,
}

/// Every secret declaration in the app, in file order.
///
/// One entry per declaration rather than per secret: a shared secret declared
/// in two services is two entries, since both are places a reader may want to
/// be pointed at.
pub fn declarations(db: &dyn Db, ws: Workspace) -> Vec<SecretDecl> {
    let roots = service_roots(db, ws);
    let mut found = Vec::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            if item.kind(db) != ResourceKind::Secret {
                continue;
            }
            let Resource::Secret(secret) = item.data(db) else {
                continue;
            };
            let service = match secret.scope {
                SecretScope::Shared | SecretScope::Global => None,
                SecretScope::Service => roots.owner(file.path(db)).map(str::to_owned),
            };
            let offset = item.name_range(db).lo as usize;
            let before = file.text(db).get(..offset).unwrap_or_default();
            found.push(SecretDecl {
                name: item.name(db).clone(),
                scope: secret.scope,
                service,
                path: file.path(db).clone(),
                line: before.matches('\n').count() as u32 + 1,
                doc: item.doc(db).clone().or_else(|| secret.description.clone()),
                optional: secret.optional,
                required_in: secret.required_in.clone(),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_identifiers() {
        for name in ["SigningKey", "_private", "API_KEY_2", "a", "Ünicøde", "键"] {
            assert!(is_secret_name(name), "{name:?} was refused");
        }
    }

    #[test]
    fn refuses_what_is_not_an_identifier() {
        for name in ["", "2Fast", "has-a-dash", "has.a.dot", "has space", "a$b"] {
            assert!(!is_secret_name(name), "{name:?} was accepted");
        }
    }

    /// Where Rust's own classification is wider than Go's: a letter-number and
    /// a superscript digit are alphabetic and numeric to `char`, and neither a
    /// letter nor a decimal digit to Go.
    #[test]
    fn follows_go_rather_than_char() {
        assert!('Ⅷ'.is_alphabetic() && !is_secret_name("Ⅷ"));
        assert!('²'.is_numeric() && !is_secret_name("a²"));
    }
}
