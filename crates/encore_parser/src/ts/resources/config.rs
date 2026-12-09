//! `config<T>("name")` and `config<T>("name", { scope: "shared" })` from
//! `@encore.dev/sdk/config`: a config, bound to a module-level variable, its
//! value's type the call's one type argument and its scope its `scope` option. The type is lowered to the
//! config's schema later, by [`crate::ts::config`], which needs the module
//! graph; the walk records the declaration.

use encore_litparser::{LitParser, Sp};
use oxc_ast::AstKind;
use oxc_semantic::{NodeId as AstNodeId, Semantic};
use oxc_span::{GetSpan, Span};

use crate::ir::{self, ErrorCode, Resource, ResourceKind};
use crate::ts::parseutil::{
    BindName, ReferenceParser, TrackedNames, iter_references, top_level_bind,
};

use super::{EncError, Sink, ToEncErr, cont, options_scope};

struct ConfigCall {
    config_name: Sp<String>,
    scope: ir::ConfigScope,
    tags: ir::Tags,
    bind_name: String,
    span: Span,
}

impl<'a> ReferenceParser<'a> for ConfigCall {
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
                    "configs must be bound to a module-level variable",
                ));
            };
            match expr.type_arguments.as_deref().map(|t| t.params.len()) {
                Some(1) => {}
                _ => return Err(expr.span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    "a config is declared with its value's type: `config<Checkout>(\"checkout\")`",
                )),
            }
            let Some(arg) = expr.arguments.first().and_then(|a| a.as_expression()) else {
                return Err(expr.span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    "a config takes its name as a string literal",
                ));
            };
            let config_name = Sp::<String>::parse_lit(arg)?;
            let (scope, tags) = options_scope(
                expr,
                "config",
                [
                    ir::ConfigScope::Service,
                    ir::ConfigScope::Shared,
                    ir::ConfigScope::Global,
                ],
            )?;
            return Ok(Some(Self {
                config_name,
                scope,
                tags,
                bind_name,
                span: expr.span,
            }));
        }
        Ok(None)
    }
}

/// A config's scope is its `scope` option, as a secret's is (see
/// `secret::run_secrets`).
pub(super) fn run_configs(sink: &mut Sink) {
    let entries = [("@encore.dev/sdk/config", "config")];
    let names = TrackedNames::new(&entries);
    for r in iter_references::<ConfigCall>(sink.program, sink.semantic, &names) {
        let r = cont!(sink, r);
        let bind = BindName::Named(r.bind_name);
        sink.push(
            ResourceKind::Config,
            r.config_name.clone(),
            &bind,
            r.span,
            Resource::Config(ir::Config {
                tags: r.tags,
                name: r.config_name.take(),
                scope: r.scope,
                value_type: None,
                service_name: None,
                json_schema: None,
                secret_fields: Vec::new(),
            }),
        );
    }
}
