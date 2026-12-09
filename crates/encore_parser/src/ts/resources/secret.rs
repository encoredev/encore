#![allow(non_snake_case)]

use encore_litparser::{LitParser, Sp, ast};
use encore_litparser_derive::LitParser;
use oxc_ast::AstKind;
use oxc_semantic::{NodeId as AstNodeId, Semantic};
use oxc_span::{GetSpan, Span};

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{
    BindName, ReferenceParser, TrackedNames, iter_references, top_level_bind,
};

use super::{EncError, Sink, ToEncErr, cont, written_scope, written_tags};

/// A secret's options: `secret("NAME", { scope: "shared", description: "…" })`.
/// The scope is the declaring service's own unless it says `"shared"` or
/// `"global"`. The description documents the secret where a doc comment does
/// not; the doc comment wins when there are both.
#[derive(LitParser)]
struct DecodedSecretOptions<'a> {
    scope: Option<Sp<String>>,
    description: Option<String>,
    tags: Option<&'a ast::Expression<'a>>,
}

/// `secret("NAME")` or `secret("NAME", { scope: "shared" })` — a function
/// call bound to a global variable.
struct SecretLiteral {
    /// The name literal, carrying its span ([`Sp`]) for a tight name diagnostic.
    secret_name: Sp<String>,
    scope: ir::SecretScope,
    bind_name: String,
    span: Span,
    description: Option<String>,
    tags: ir::Tags,
}

impl<'a> ReferenceParser<'a> for SecretLiteral {
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError> {
        let nodes = semantic.nodes();
        let ident_span = nodes.kind(node).span();
        for (call_node, ancestor) in nodes.ancestors_enumerated(node) {
            let AstKind::CallExpression(expr) = ancestor.kind() else {
                continue;
            };
            if !expr.callee.span().contains_inclusive(ident_span) {
                continue;
            }
            let BindName::Named(bind_name) = top_level_bind(semantic, call_node)? else {
                return Err(expr.span.enc_err(
                    ErrorCode::InvalidResourceBinding,
                    "secrets must be bound to a variable",
                ));
            };
            let Some(arg) = expr.arguments.first().and_then(|a| a.as_expression()) else {
                return Err(expr.span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    "secret() takes the name of the secret as a string literal",
                ));
            };
            let secret_name = Sp::<String>::parse_lit(arg)?;
            let options =
                match &expr.arguments.as_slice()[1..] {
                    [] => None,
                    [options] => match options.as_expression() {
                        Some(e) => Some(DecodedSecretOptions::parse_lit(e)?),
                        None => {
                            return Err(options.span().enc_err(
                                ErrorCode::InvalidConstructorArguments,
                                "expected the options as an object literal",
                            ));
                        }
                    },
                    [_, extra, ..] => return Err(extra.span().enc_err(
                        ErrorCode::InvalidConstructorArguments,
                        "secret() takes the name as a string literal and, optionally, its options: \
                         `secret(\"Name\", { scope: \"shared\" })`",
                    )),
                };
            let scope = written_scope(
                options.as_ref().and_then(|o| o.scope.as_ref()),
                [
                    ir::SecretScope::Service,
                    ir::SecretScope::Shared,
                    ir::SecretScope::Global,
                ],
            )?;
            let tags = written_tags(options.as_ref().and_then(|o| o.tags))?;
            let description = options.and_then(|o| o.description);
            return Ok(Some(Self {
                secret_name,
                scope,
                bind_name,
                span: expr.span,
                description,
                tags,
            }));
        }
        Ok(None)
    }
}

/// A secret's scope is its `scope` option: the declaring service's own
/// unless it says `"shared"` or `"global"`. Which service a service secret
/// belongs to is a file-location question the walk cannot answer, so it is
/// resolved during metadata assembly and checked in [`crate::validate`].
///
/// The tracked-name set, not the identifier's text, is what knows `secret`
/// was imported, so an aliased import (`import { secret as s }`) still reads
/// as one.
pub(super) fn run_secrets(sink: &mut Sink) {
    let entries = [("@encore.dev/sdk/config", "secret")];
    let names = TrackedNames::new(&entries);
    for r in iter_references::<SecretLiteral>(sink.program, sink.semantic, &names) {
        let r = cont!(sink, r);
        let bind = BindName::Named(r.bind_name);
        sink.push(
            ResourceKind::Secret,
            r.secret_name.clone(),
            &bind,
            r.span,
            Resource::Secret(ir::Secret {
                tags: r.tags,
                name: r.secret_name.take(),
                scope: r.scope,
                service_name: None,
                description: r.description,
            }),
        );
    }
}
