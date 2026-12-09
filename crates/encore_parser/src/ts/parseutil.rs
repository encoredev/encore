//! AST-walking helpers for discovering Encore resource references, ported from
//! `tsparser`'s `parser::resources::parseutil` and `resourceparser` onto oxc.
//!
//! Where the swc version visited every identifier and inspected its visitor
//! *path*, this version asks `oxc_semantic` directly: each tracked import
//! specifier is a symbol, the semantic tables list every resolved reference to
//! it (shadowing locals resolve to different symbols and never appear), and the
//! reference's ancestors — via [`oxc_semantic::AstNodes`] parent links — replace
//! the visitor path. Diagnostics are returned as values (via
//! [`encore_litparser::ParseError`]), so these stay pure.

use std::collections::HashMap;

use encore_litparser::{LitParser, Sp, ToParseErr};
use oxc_ast::{AstKind, ast};
use oxc_semantic::{NodeId as AstNodeId, Semantic};
use oxc_span::{GetSpan, Span};

use crate::ir::ErrorCode;
use crate::ts::resources::{EncError, ToEncErr};

/// How a discovered resource is bound to an identifier.
#[derive(Debug, Clone)]
pub enum BindName {
    Named(String),
    DefaultExport,
    Anonymous,
}

impl BindName {
    pub fn name(&self) -> Option<String> {
        match self {
            BindName::Named(name) => Some(name.clone()),
            BindName::DefaultExport => Some("default".to_string()),
            BindName::Anonymous => None,
        }
    }
}

/// Parses a specific shape of resource reference out of a reference to a
/// tracked name: `node` is the referencing identifier's semantic node, and the
/// implementation climbs its ancestors for the surrounding shape.
///
/// Errors carry an [`EncError`], so a structural problem (a malformed
/// constructor call, an invalid binding) reports a specific [`ErrorCode`];
/// `?`-propagated config-decode failures convert in as the generic
/// [`ErrorCode::InvalidConfig`].
pub trait ReferenceParser<'a>: Sized {
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError>;
}

/// `new ClassName("name", { ...config })` with a required config object.
pub struct NamedClassResource<'a, Config, const NAME_IDX: usize = 0, const CONFIG_IDX: usize = 1> {
    /// The name literal, carrying its span ([`Sp`]) so name diagnostics can
    /// underline just `"name"` rather than the whole constructor.
    pub resource_name: Sp<String>,
    pub bind_name: BindName,
    pub config: Config,
    pub expr: &'a ast::NewExpression<'a>,
}

impl<'a, Config: LitParser<'a>, const NAME_IDX: usize, const CONFIG_IDX: usize> ReferenceParser<'a>
    for NamedClassResource<'a, Config, NAME_IDX, CONFIG_IDX>
{
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError> {
        let Some(res) = NamedClassResourceOptionalConfig::<Config, NAME_IDX, CONFIG_IDX>::
            parse_resource_reference(semantic, node)?
        else {
            return Ok(None);
        };
        let Some(config) = res.config else {
            return Err(res.expr.span.enc_err(
                ErrorCode::InvalidConstructorArguments,
                "missing required config object",
            ));
        };
        Ok(Some(Self {
            resource_name: res.resource_name,
            bind_name: res.bind_name,
            config,
            expr: res.expr,
        }))
    }
}

/// `new ClassName("name")` or `new ClassName("name", { ...config })`.
pub struct NamedClassResourceOptionalConfig<
    'a,
    Config,
    const NAME_IDX: usize = 0,
    const CONFIG_IDX: usize = 1,
> {
    /// The name literal, carrying its span ([`Sp`]) so name diagnostics can
    /// underline just `"name"` rather than the whole constructor.
    pub resource_name: Sp<String>,
    pub bind_name: BindName,
    pub config: Option<Config>,
    pub expr: &'a ast::NewExpression<'a>,
}

impl<'a, Config: LitParser<'a>, const NAME_IDX: usize, const CONFIG_IDX: usize> ReferenceParser<'a>
    for NamedClassResourceOptionalConfig<'a, Config, NAME_IDX, CONFIG_IDX>
{
    fn parse_resource_reference(
        semantic: &Semantic<'a>,
        node: AstNodeId,
    ) -> Result<Option<Self>, EncError> {
        let Some((expr_node, expr)) = enclosing_new_expr(semantic, node) else {
            return Ok(None);
        };
        let args = expr.arguments.as_slice();

        let bind_name = top_level_bind(semantic, expr_node)?;
        let resource_name = extract_resource_name(expr.span, args, NAME_IDX)?;
        let config = args
            .get(CONFIG_IDX)
            .map(|arg| -> Result<Config, EncError> {
                match arg.as_expression() {
                    Some(expr) => Ok(Config::parse_lit(expr)?),
                    None => Err(arg.parse_err("expected object literal").into()),
                }
            })
            .transpose()?;

        Ok(Some(Self {
            resource_name,
            bind_name,
            config,
            expr,
        }))
    }
}

/// The innermost enclosing `new` expression that the referencing identifier at
/// `node` is the *callee* of (`new Topic(...)` with the reference inside
/// `Topic`, not inside the arguments), plus its semantic node id.
pub fn enclosing_new_expr<'a>(
    semantic: &Semantic<'a>,
    node: AstNodeId,
) -> Option<(AstNodeId, &'a ast::NewExpression<'a>)> {
    let nodes = semantic.nodes();
    let ident_span = nodes.kind(node).span();
    for (id, ancestor) in nodes.ancestors_enumerated(node) {
        if let AstKind::NewExpression(expr) = ancestor.kind() {
            // The reference must sit in the callee (spans nest, and the callee's
            // span is disjoint from the arguments'), else keep looking outward.
            if expr.callee.span().contains_inclusive(ident_span) {
                return Some((id, expr));
            }
        }
    }
    None
}

/// Extract a string-literal resource name from the constructor argument at `idx`,
/// as an [`Sp`] carrying the name literal's own span — so a name diagnostic can
/// underline just `"my-bucket"` rather than the whole constructor.
pub fn extract_resource_name(
    span: Span,
    args: &[ast::Argument],
    idx: usize,
) -> Result<Sp<String>, EncError> {
    let Some(val) = args.get(idx) else {
        return Err(span.enc_err(
            ErrorCode::InvalidConstructorArguments,
            format!("missing resource name as argument[{idx}]"),
        ));
    };
    if let Some(ast::Expression::StringLiteral(str)) = val.as_expression() {
        return Ok(Sp::new(str.span, str.value.to_string()));
    }
    Err(span.enc_err(
        ErrorCode::InvalidConstructorArguments,
        "expected string literal",
    ))
}

/// How the resource declared by the expression at `expr_node` is bound,
/// requiring the declaration to be module-level (ADR 0004): the value of a
/// top-level variable, the module's default export, or a top-level expression
/// statement (which binds nothing). Anywhere else — inside a function, a
/// conditional, or wrapped in another call — Encore cannot know the resource
/// exists exactly once, so it is an error.
pub fn top_level_bind(semantic: &Semantic, expr_node: AstNodeId) -> Result<BindName, EncError> {
    let nodes = semantic.nodes();
    let span = nodes.kind(expr_node).span();
    let misplaced = || {
        Err(span.enc_err(
            ErrorCode::InvalidResourceBinding,
            "infrastructure resources must be declared at the top level of a module, \
             as the value of a variable",
        ))
    };
    let mut ancestors = nodes.ancestors(expr_node).map(|a| a.kind());
    match ancestors.next() {
        Some(AstKind::VariableDeclarator(decl))
            if decl.init.as_ref().is_some_and(|init| init.span() == span) =>
        {
            let ast::BindingPattern::BindingIdentifier(id) = &decl.id else {
                return Err(decl.id.enc_err(
                    ErrorCode::InvalidResourceBinding,
                    "expected identifier as bind name",
                ));
            };
            let name = BindName::Named(id.name.to_string());
            // declarator → declaration → module, possibly through `export`.
            match (ancestors.next(), ancestors.next(), ancestors.next()) {
                (Some(AstKind::VariableDeclaration(_)), Some(AstKind::Program(_)), _) => Ok(name),
                (
                    Some(AstKind::VariableDeclaration(_)),
                    Some(AstKind::ExportNamedDeclaration(_)),
                    Some(AstKind::Program(_)),
                ) => Ok(name),
                _ => misplaced(),
            }
        }
        Some(AstKind::ExportDefaultDeclaration(_)) => Ok(BindName::DefaultExport),
        Some(AstKind::ExpressionStatement(_))
            if matches!(ancestors.next(), Some(AstKind::Program(_))) =>
        {
            Ok(BindName::Anonymous)
        }
        _ => misplaced(),
    }
}

/// A set of `(module, exported_name)` pairs to track.
pub struct TrackedNames<'a>(HashMap<&'a str, Vec<&'a str>>);

impl<'a> TrackedNames<'a> {
    pub fn new(names: &'a [(&'a str, &'a str)]) -> Self {
        let mut modules: HashMap<&str, Vec<&str>> = HashMap::new();
        for &(module, name) in names {
            modules.entry(module).or_default().push(name);
        }
        Self(modules)
    }

    fn get(&self, module: &str) -> Option<&[&str]> {
        self.0.get(module).map(|v| &v[..])
    }
}

/// The semantic nodes of every resolved reference to a tracked imported name,
/// in source order. A local shadowing the import resolves to a different
/// symbol, so its uses never appear; the import specifier itself is a binding,
/// not a reference, so it is naturally excluded too.
///
/// A name reached through a namespace import (`import * as redis`) is the
/// member expression `redis.Database`: its node stands where the identifier's
/// would, so the parsers find the call around it the same way.
fn tracked_reference_nodes(
    program: &ast::Program,
    semantic: &Semantic,
    tracked_names: &TrackedNames,
) -> Vec<AstNodeId> {
    let mut refs: Vec<(u32, AstNodeId)> = Vec::new();

    for it in &program.body {
        let ast::Statement::ImportDeclaration(import) = it else {
            continue;
        };
        let Some(tracked) = tracked_names.get(import.source.value.as_str()) else {
            continue;
        };
        let Some(specifiers) = &import.specifiers else {
            continue;
        };
        for spec in specifiers {
            match spec {
                ast::ImportDeclarationSpecifier::ImportSpecifier(named) => {
                    // Match on the *imported* name (`import { Topic as T }`
                    // tracks by `Topic`); string-named imports
                    // (`import { "x" as y }`) don't count.
                    let is_relevant = match &named.imported {
                        ast::ModuleExportName::IdentifierName(i) => {
                            tracked.iter().any(|t| i.name.as_str() == *t)
                        }
                        _ => false,
                    };
                    if is_relevant {
                        for reference in semantic.symbol_references(named.local.symbol_id()) {
                            let node = reference.node_id();
                            refs.push((semantic.nodes().kind(node).span().start, node));
                        }
                    }
                }
                ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                    for reference in semantic.symbol_references(ns.local.symbol_id()) {
                        if let Some(member) = tracked_member(semantic, reference.node_id(), tracked)
                        {
                            refs.push((semantic.nodes().kind(member).span().start, member));
                        }
                    }
                }
                ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {}
            }
        }
    }

    // References were gathered per symbol; restore global source order so
    // discovery (and thus disambiguators) follows the file top to bottom.
    refs.sort_by_key(|(start, _)| *start);
    refs.into_iter().map(|(_, node)| node).collect()
}

/// The member expression `ns.Name` that the reference `node` to a namespace
/// import begins, if `Name` is one of `tracked`: in parentheses too,
/// `(ns).Name`, as an identifier's call is found in them.
fn tracked_member(semantic: &Semantic, node: AstNodeId, tracked: &[&str]) -> Option<AstNodeId> {
    let nodes = semantic.nodes();
    let ns_span = nodes.kind(node).span();
    let mut ancestors = nodes.ancestors_enumerated(node);
    let (member_node, member) = loop {
        let (id, ancestor) = ancestors.next()?;
        match ancestor.kind() {
            AstKind::ParenthesizedExpression(_) => continue,
            AstKind::StaticMemberExpression(member) => break (id, member),
            _ => return None,
        }
    };
    (member.object.span().contains_inclusive(ns_span)
        && tracked.contains(&member.property.name.as_str()))
    .then_some(member_node)
}

/// Collect every matching resource reference in the module: for each resolved
/// reference to one of the tracked names, `R` inspects the surrounding shape
/// via the semantic parent links.
pub fn iter_references<'a, R: ReferenceParser<'a>>(
    program: &'a ast::Program<'a>,
    semantic: &Semantic<'a>,
    names: &TrackedNames,
) -> Vec<Result<R, EncError>> {
    let mut results = Vec::new();
    for node in tracked_reference_nodes(program, semantic, names) {
        match R::parse_resource_reference(semantic, node) {
            Ok(None) => {}
            Ok(Some(r)) => results.push(Ok(r)),
            Err(e) => results.push(Err(e)),
        }
    }
    results
}

/// The identifier text of an expression, if it is a plain identifier.
pub fn ident_text(expr: &ast::Expression) -> Option<String> {
    match expr {
        ast::Expression::Identifier(ident) => Some(ident.name.to_string()),
        _ => None,
    }
}
