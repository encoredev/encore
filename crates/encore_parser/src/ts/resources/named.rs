//! `Bucket.named("name")`, `Database.named("name")` (of Postgres, ClickHouse
//! or Redis),
//! `Topic.named<Msg>("name")`, `OrderedTopic.named<Msg>("name")`,
//! `Field.named<T>("name")` (of Request Context): Binds to a
//! resource declared elsewhere — by another service, possibly in another
//! language — rather than a new one (ADR 0004).
//!
//! The name must be a string literal. `Topic.named` and `OrderedTopic.named`
//! take a plain `string`, because TypeScript cannot infer the name's literal
//! type beside an explicit message type, so this is the only check they get.

use oxc_ast::AstKind;
use oxc_semantic::{NodeId as AstNodeId, Semantic};
use oxc_span::{GetSpan, Span};

use crate::ir::{ErrorCode, ResourceKind, ResourceRef};
use crate::ts::parseutil::{
    BindName, ReferenceParser, TrackedNames, extract_resource_name, iter_references, top_level_bind,
};

use super::{EncError, Sink, ToEncErr, cont};

/// The classes with a static `named`, and the kind each binds.
const NAMED: &[(&str, &str, ResourceKind)] = &[
    (
        "@encore.dev/sdk/storage/objects",
        "Bucket",
        ResourceKind::Bucket,
    ),
    (
        "@encore.dev/sdk/storage/postgres",
        "Database",
        ResourceKind::SqlDatabase,
    ),
    (
        super::clickhouse::MODULE,
        "Database",
        ResourceKind::ClickHouseDatabase,
    ),
    (
        "@encore.dev/sdk/storage/redis",
        "Database",
        ResourceKind::RedisDatabase,
    ),
    ("@encore.dev/sdk/pubsub", "Topic", ResourceKind::PubSubTopic),
    (
        "@encore.dev/sdk/pubsub",
        "OrderedTopic",
        ResourceKind::PubSubTopic,
    ),
    (
        "@encore.dev/sdk/reqctx",
        "Field",
        ResourceKind::ContextField,
    ),
];

/// `Class.named("name")`, bound at the top level of the module.
struct NamedCall {
    bind_name: String,
    name: String,
    name_span: Span,
    call_span: Span,
    /// How many type arguments the call has: `Field.named<T>` needs its one.
    type_args: usize,
}

impl<'a> ReferenceParser<'a> for NamedCall {
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError> {
        let nodes = semantic.nodes();
        let class_span = nodes.kind(node).span();
        let mut ancestors = nodes.ancestors_enumerated(node);
        let Some((_, member)) = ancestors.next() else {
            return Ok(None);
        };
        let AstKind::StaticMemberExpression(member) = member.kind() else {
            return Ok(None);
        };
        if member.object.span() != class_span || member.property.name != "named" {
            return Ok(None);
        }
        let Some((call_node, call)) = ancestors.next() else {
            return Ok(None);
        };
        let AstKind::CallExpression(call) = call.kind() else {
            return Ok(None);
        };
        if call.callee.span() != member.span {
            return Ok(None);
        }
        let name = extract_resource_name(call.span, &call.arguments, 0)?;
        let BindName::Named(bind_name) = top_level_bind(semantic, call_node)? else {
            return Err(call.span.enc_err(
                ErrorCode::InvalidResourceBinding,
                "a named resource must be bound to a variable",
            ));
        };
        Ok(Some(NamedCall {
            bind_name,
            name_span: name.span(),
            name: name.take(),
            call_span: call.span,
            type_args: call.type_arguments.as_ref().map_or(0, |t| t.params.len()),
        }))
    }
}

pub(super) fn run_named(sink: &mut Sink) {
    for &(module, class, kind) in NAMED {
        let entries = [(module, class)];
        let names = TrackedNames::new(&entries);
        for r in iter_references::<NamedCall>(sink.program, sink.semantic, &names) {
            let r = cont!(sink, r);
            // A field's schema is its type argument's, checked against the
            // declaration's, so one is required, as `new Field<T>` requires it.
            if kind == ResourceKind::ContextField && r.type_args != 1 {
                sink.err(r.call_span.enc_err(
                    ErrorCode::InvalidConstructorArguments,
                    format!(
                        "a context field bound by name must name its value's type: \
                         `const {} = Field.named<User>(\"{}\")`",
                        r.bind_name, r.name
                    ),
                ));
                continue;
            }
            sink.push_named(
                r.bind_name,
                ResourceRef { kind, name: r.name },
                r.call_span,
                r.name_span,
                None,
            );
        }
    }
}
