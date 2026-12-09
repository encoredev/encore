//! A language for selecting sets of Encore services.
//!
//! The svcset language is a composable, functional expression language for
//! selecting services based on their name, dependencies, language,
//! infrastructure usage, and more. For example:
//!
//! * `users | billing` — the `users` and `billing` services
//! * `frontend::` — `frontend` and all its transitive dependencies
//! * `lang(go) & has(db)` — Go services that use a SQL database
//! * `glob:"*_worker"` — services whose name matches the pattern
//! * `kind(suite)` — the system test suites, where a selection holds them:
//!   what `encore test` runs
//! * `kind(frontend)` — the frontends with tests of their own, likewise
//!
//! [`parse`] turns an expression string into an [`Expr`] AST; [`eval`]
//! evaluates that AST against application metadata.
//!
//! This is a Rust port of the Go `encr.dev/pkg/svcset` package.

mod ast;
mod eval;
mod lexer;
mod parser;
mod token;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub use ast::Expr;
pub use eval::{Selection, Suite, eval, eval_lenient, eval_with_suites};
pub use token::{Token, TokenKind};

/// Parses an svcset expression string into an AST.
///
/// `aliases` maps alias names to their raw svcset expression strings; when a
/// bare name matches an alias, the alias definition is parsed and inlined.
/// Circular aliases are detected and return an error. Pass an empty map for no
/// aliases.
pub fn parse(input: &str, aliases: &HashMap<String, String>) -> Result<Expr, Error> {
    let expanding = RefCell::new(HashSet::new());
    let mut p = parser::Parser::new(input, aliases, &expanding);
    p.parse()
}

/// Names reserved for built-ins, each with how it is written. Aliases must not
/// shadow these. Written bare, one is a service name; when no service has it,
/// [`Error::UnknownService`] says how to write the built-in, as `all` is easily
/// meant as `all()`.
const BUILTINS: &[(&str, &str)] = &[
    ("all", "all()"),
    ("none", "none()"),
    ("lang", "lang(<language>)"),
    ("has", "has(<resource>)"),
    ("kind", "kind(<kind>)"),
    ("glob", r#"glob:"<pattern>""#),
];

/// Reports whether the given name is reserved for a built-in.
pub fn is_builtin_name(name: &str) -> bool {
    builtin_usage(name).is_some()
}

/// How the built-in `name` is written, or `None` if it isn't one.
fn builtin_usage(name: &str) -> Option<&'static str> {
    BUILTINS
        .iter()
        .find(|(builtin, _)| *builtin == name)
        .map(|(_, usage)| *usage)
}

/// Checks that alias definitions don't shadow built-in names and that each
/// alias expression is syntactically valid.
pub fn validate_aliases(aliases: &HashMap<String, String>) -> Result<(), Error> {
    let empty = HashMap::new();
    for (name, expr) in aliases {
        if is_builtin_name(name) {
            return Err(Error::Alias {
                name: name.clone(),
                source: Box::new(Error::ShadowsBuiltin),
            });
        }
        if let Err(e) = parse(expr, &empty) {
            return Err(Error::Alias {
                name: name.clone(),
                source: Box::new(e),
            });
        }
    }
    Ok(())
}

/// Errors produced while parsing or evaluating svcset expressions.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("empty expression")]
    Empty,

    #[error("at position {pos}: expected {expected}, got {got}")]
    Expected {
        pos: usize,
        expected: TokenKind,
        got: TokenKind,
    },

    #[error("at position {pos}: unexpected token {token}")]
    UnexpectedToken { pos: usize, token: TokenKind },

    #[error("at position {pos}: circular alias {name:?}")]
    CircularAlias { pos: usize, name: String },

    #[error("at position {pos}: in alias {name:?}: {source}")]
    InAlias {
        pos: usize,
        name: String,
        source: Box<Error>,
    },

    #[error("at position {pos}: expected ')' to close function call '{name}'")]
    UnclosedFuncCall { pos: usize, name: String },

    #[error("at position {pos}: expected quoted string after '{prefix}:'")]
    ExpectedPatternString { pos: usize, prefix: String },

    #[error("invalid alias {name:?}: {source}")]
    Alias { name: String, source: Box<Error> },

    #[error("alias name shadows a built-in function")]
    ShadowsBuiltin,

    // --- Evaluation errors ---
    #[error(
        "unknown service `{name}`{}",
        .hint.as_ref().map(|h| format!("; {h}")).unwrap_or_default()
    )]
    UnknownService { name: String, hint: Option<String> },

    #[error("unknown function {name:?}")]
    UnknownFunction { name: String },

    #[error("{func}() takes no arguments, got {got}")]
    NoArgs { func: &'static str, got: usize },

    #[error("{func}() takes exactly 1 argument, got {got}")]
    OneArg { func: &'static str, got: usize },

    #[error("{func}() argument must be a name")]
    ArgMustBeName { func: &'static str },

    #[error("lang(): unknown language {lang:?} (expected \"go\", \"ts\", \"rust\", or \"python\")")]
    UnknownLang { lang: String },

    #[error("has(): unknown resource kind {kind:?}")]
    UnknownResourceKind { kind: String },

    #[error("kind(): unknown kind {kind:?} (expected \"service\", \"suite\" or \"frontend\")")]
    UnknownKind { kind: String },

    #[error("unknown pattern prefix {prefix:?}")]
    UnknownPatternPrefix { prefix: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aliases(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn validate_aliases_ok() {
        assert!(
            validate_aliases(&aliases(&[
                ("core", "users | billing"),
                ("workers", r#"glob:"*_worker""#),
            ]))
            .is_ok()
        );
    }

    #[test]
    fn validate_aliases_shadows_builtin() {
        let err = validate_aliases(&aliases(&[("all", "users")])).unwrap_err();
        assert!(err.to_string().contains("shadows a built-in"));
    }

    #[test]
    fn validate_aliases_invalid_expr() {
        let err = validate_aliases(&aliases(&[("bad", "(((")])).unwrap_err();
        assert!(err.to_string().contains("invalid alias"));
    }
}
