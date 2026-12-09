//! GraphQL frontend: validates that a schema file is a syntactically valid
//! SDL *type-system* document. The text is stored verbatim — SDL is already
//! the canonical exchange format, and descriptions (`"""docs"""`) are data.
//!
//! Executable definitions (queries, mutations, subscriptions, fragments) are
//! rejected: the file describes a service's schema, not requests against it.
//! No `Query` root type is required — federation subgraphs and schema
//! fragments legitimately lack one.
//!
//! Endpoint extraction for GraphQL happens at assembly (one endpoint per
//! entry, from the entry's `path`/`name` config) — the schema itself carries
//! no route.

use apollo_parser::Parser;
use apollo_parser::cst::CstNode;

use crate::ir::{Diagnostic, ErrorCode, SourceRange};

/// Parses `text` as an SDL type-system document, returning diagnostics for
/// syntax errors and executable definitions. `None` when the document is not
/// usable as a schema.
pub fn parse(file_id: u32, text: &str) -> (Option<String>, Vec<Diagnostic>) {
    let mut diags = Vec::new();
    let tree = Parser::new(text).parse();

    for err in tree.errors() {
        let lo = err.index() as u32;
        let hi = lo + err.data().len().max(1) as u32;
        diags.push(Diagnostic::error(
            ErrorCode::InvalidApiSpec,
            format!("invalid GraphQL SDL: {}", err.message()),
            Some(SourceRange::new(file_id, lo, hi)),
        ));
    }
    if !diags.is_empty() {
        return (None, diags);
    }

    for def in tree.document().definitions() {
        use apollo_parser::cst::Definition;
        let (what, range) = match def {
            Definition::OperationDefinition(op) => ("operation", op.syntax().text_range()),
            Definition::FragmentDefinition(frag) => ("fragment", frag.syntax().text_range()),
            _ => continue,
        };
        diags.push(Diagnostic::error(
            ErrorCode::InvalidApiSpec,
            format!(
                "the schema contains an executable {what} definition; a declared GraphQL schema must contain only type-system definitions (type, interface, enum, input, union, scalar, directive)"
            ),
            Some(SourceRange::new(
                file_id,
                u32::from(range.start()),
                u32::from(range.end()),
            )),
        ));
    }
    if !diags.is_empty() {
        return (None, diags);
    }

    (Some(text.to_string()), diags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_type_system_documents() {
        let sdl = r#"
"""A user."""
type User {
  id: ID!
  name: String
}

type Query {
  user(id: ID!): User
}

directive @cached(ttl: Int) on FIELD_DEFINITION
"#;
        let (out, diags) = parse(0, sdl);
        assert!(diags.is_empty(), "{diags:?}");
        // Stored verbatim.
        assert_eq!(out.as_deref(), Some(sdl));
    }

    #[test]
    fn schema_without_query_root_is_fine() {
        // Federation subgraphs / schema fragments may lack a Query type.
        let (out, diags) = parse(0, "type Widget { id: ID! }\n");
        assert!(diags.is_empty(), "{diags:?}");
        assert!(out.is_some());
    }

    #[test]
    fn rejects_syntax_errors() {
        let (out, diags) = parse(0, "type User {");
        assert!(out.is_none());
        assert!(!diags.is_empty());
        assert!(diags[0].message.contains("invalid GraphQL SDL"));
    }

    #[test]
    fn rejects_executable_documents() {
        let (out, diags) = parse(0, "query GetUser { user { id } }\n");
        assert!(out.is_none());
        assert!(diags[0].message.contains("executable operation definition"));

        let (out, diags) = parse(0, "fragment F on User { id }\n");
        assert!(out.is_none());
        assert!(diags[0].message.contains("executable fragment definition"));
    }
}
