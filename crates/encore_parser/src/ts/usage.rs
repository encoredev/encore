//! TypeScript usage candidates (ADR 0004): every reference to a name that may
//! be a Bind, with its shape.
//!
//! Recorded during the eager parse — the oxc tree cannot outlive it — and kept
//! span-free, by [`NodeId`](crate::ir::NodeId). Which candidates are Binds is
//! only known across files (an import names a Bind if the module it resolves to
//! declares one), so that is decided later by [`super::uses`], against the
//! other modules' Binds. The candidates are the module-scope variables and
//! every value imported by name, by default, or through a namespace; a
//! reference in type position cannot be a usage and is skipped.
//!
//! The same parse finds the services, frontends and gateways the module
//! names ([`service_refs`]): each call to a [`LOOKUPS`] function, whose
//! literal argument is one the module's service depends on.

use std::collections::HashMap;

use oxc_ast::{AstKind, ast};
use oxc_semantic::{NodeId as AstNodeId, Semantic, SymbolId};
use oxc_span::{GetSpan, Span};

use crate::ir::{
    CandidateShape, ComponentKind, DiagDescriptor, ErrorCode, PermExpr, SdkName, ServiceOperation,
    ServiceRef, SymbolRef, UsageCandidate,
};
use crate::usage::{url_not_called, url_not_literal};

use super::SpanIndex;

/// The module specifiers of the Infra SDK: an import from one of these names
/// an SDK declaration, identified by `(specifier, name)`.
const SDK_PREFIX: &str = "@encore.dev/sdk";

/// What the parser reports for a member of a lookup module's namespace read
/// with a key it cannot read, which may be a lookup.
fn dynamic_member(lookups: &Lookups) -> String {
    let Lookups {
        module,
        example,
        noun,
        ..
    } = lookups;
    format!(
        "a member of `{module}` must be named in the code, as `{example}`: Encore reads which \
         {noun} is reached from the call"
    )
}

/// An SDK module whose functions look up a component's URL.
struct Lookups {
    /// The module's specifier.
    module: &'static str,
    /// The functions that name a component, and the kind each names.
    functions: &'static [(&'static str, ComponentKind)],
    /// How a lookup through a namespace import is written.
    example: &'static str,
    /// What a lookup of the module reaches, for a member read that may be
    /// any of its functions.
    noun: &'static str,
}

impl Lookups {
    /// The kind `function` names, if it is a lookup.
    fn kind(&self, function: &str) -> Option<ComponentKind> {
        self.functions
            .iter()
            .find(|(name, _)| *name == function)
            .map(|&(_, kind)| kind)
    }
}

/// The SDK modules whose functions look up a component's URL: `env`'s
/// `service`, `gateway` and `frontend`, and `clients`' `serviceClient`.
const LOOKUPS: &[Lookups] = &[
    Lookups {
        module: "@encore.dev/sdk/env",
        functions: &[
            ("service", ComponentKind::Service),
            ("gateway", ComponentKind::Gateway),
            ("frontend", ComponentKind::Frontend),
        ],
        example: "env.service(\"orders\")",
        noun: "service, gateway or frontend",
    },
    Lookups {
        module: "@encore.dev/sdk/clients",
        functions: &[("serviceClient", ComponentKind::Service)],
        example: "clients.serviceClient(\"orders\")",
        noun: "service",
    },
];

/// What a candidate symbol names.
#[derive(Clone)]
enum Symbol {
    /// A module-scope variable of this file.
    Local(String),
    /// An import by name or default: `(specifier, exported name)`.
    Import(String, String),
    /// A namespace import: its members are the names.
    Namespace(String),
}

/// Every usage candidate in `program`.
pub(super) fn candidates<'a>(
    program: &'a ast::Program<'a>,
    semantic: &Semantic<'a>,
    index: &SpanIndex,
) -> Vec<UsageCandidate> {
    let symbols = candidate_symbols(program);
    let sdk = sdk_imports(program);
    let mut out: Vec<(u32, UsageCandidate)> = Vec::new();
    for (&symbol_id, symbol) in &symbols {
        for reference in semantic.symbol_references(symbol_id) {
            if reference.is_type() {
                continue;
            }
            let node = reference.node_id();
            let Some((target, shape, anchor)) = classify(semantic, &sdk, node, symbol) else {
                continue;
            };
            let Some(node_id) = index.lookup(anchor) else {
                continue;
            };
            out.push((
                anchor.start,
                UsageCandidate {
                    target,
                    shape,
                    node_id,
                },
            ));
        }
    }
    // Source order, so the list is deterministic (and backdates as a unit).
    out.sort_by_key(|(start, c)| (*start, c.node_id));
    out.into_iter().map(|(_, c)| c).collect()
}

/// The symbols references to which are candidates: module-scope variables,
/// and every value import (type-only imports name no values).
fn candidate_symbols(program: &ast::Program) -> HashMap<SymbolId, Symbol> {
    let mut out = HashMap::new();
    let mut declare = |decl: &ast::VariableDeclaration| {
        for declarator in &decl.declarations {
            if let ast::BindingPattern::BindingIdentifier(id) = &declarator.id {
                out.insert(id.symbol_id(), Symbol::Local(id.name.to_string()));
            }
        }
    };
    let mut imports = Vec::new();
    for stmt in &program.body {
        match stmt {
            ast::Statement::VariableDeclaration(decl) => declare(decl),
            ast::Statement::ExportNamedDeclaration(export) => {
                if let Some(ast::Declaration::VariableDeclaration(decl)) = &export.declaration {
                    declare(decl);
                }
            }
            ast::Statement::ImportDeclaration(import) => imports.push(import),
            _ => {}
        }
    }
    for import in imports {
        if import.import_kind.is_type() {
            continue;
        }
        let specifier = import.source.value.to_string();
        // SDK values (the resource classes) are not Binds.
        if specifier.starts_with(SDK_PREFIX) {
            continue;
        }
        for spec in import.specifiers.iter().flatten() {
            match spec {
                ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    if s.import_kind.is_type() {
                        continue;
                    }
                    let name = s.imported.name().to_string();
                    out.insert(s.local.symbol_id(), Symbol::Import(specifier.clone(), name));
                }
                ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    out.insert(
                        s.local.symbol_id(),
                        Symbol::Import(specifier.clone(), "default".to_string()),
                    );
                }
                ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    out.insert(s.local.symbol_id(), Symbol::Namespace(specifier.clone()));
                }
            }
        }
    }
    out
}

/// The SDK imports of a program, for identifying SDK functions and
/// constructors: symbol → `(specifier, exported name)`, or the specifier of a
/// namespace import (whose members are the names).
type SdkImports = HashMap<SymbolId, (String, Option<String>)>;

fn sdk_imports(program: &ast::Program) -> SdkImports {
    let mut out = HashMap::new();
    for stmt in &program.body {
        let ast::Statement::ImportDeclaration(import) = stmt else {
            continue;
        };
        let specifier = import.source.value.to_string();
        if !specifier.starts_with(SDK_PREFIX) {
            continue;
        }
        for spec in import.specifiers.iter().flatten() {
            let (local, name) = match spec {
                ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    (&s.local, Some(s.imported.name().to_string()))
                }
                ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    (&s.local, Some("default".to_string()))
                }
                ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (&s.local, None),
            };
            out.insert(local.symbol_id(), (specifier.clone(), name));
        }
    }
    out
}

/// A reference's target and shape, from its ancestors, and the span of the
/// expression its usage record points at. `None` for a reference that is not
/// a use: a re-export (`export { db }`, which names the same Bind), or a
/// namespace import referenced as a whole.
fn classify<'a>(
    semantic: &Semantic<'a>,
    sdk: &SdkImports,
    node: AstNodeId,
    symbol: &Symbol,
) -> Option<(SymbolRef, CandidateShape, Span)> {
    let nodes = semantic.nodes();
    let mut span = nodes.kind(node).span();
    let mut target = match symbol {
        Symbol::Local(name) => Some(SymbolRef::Local(name.clone())),
        Symbol::Import(specifier, name) => Some(SymbolRef::Import {
            specifier: specifier.clone(),
            name: name.clone(),
        }),
        // The member named decides the target: `ns.db`.
        Symbol::Namespace(_) => None,
    };

    let mut ancestors = nodes.ancestors(node).peekable();
    while let Some(ancestor) = ancestors.next() {
        match ancestor.kind() {
            // Transparent: the same value.
            AstKind::ParenthesizedExpression(p) => span = p.span,
            AstKind::TSNonNullExpression(e) => span = e.span,
            AstKind::TSAsExpression(e) => span = e.span,
            AstKind::TSSatisfiesExpression(e) => span = e.span,
            AstKind::StaticMemberExpression(m) if m.object.span() == span => {
                let property = m.property.name.to_string();
                if target.is_none() {
                    // A namespace member: `ns.db` names `db` of the module.
                    let Symbol::Namespace(specifier) = symbol else {
                        unreachable!("only namespaces start without a target");
                    };
                    target = Some(SymbolRef::Import {
                        specifier: specifier.clone(),
                        name: property,
                    });
                    span = m.span;
                    continue;
                }
                let target = target?;
                return Some(match ancestors.peek().map(|a| a.kind()) {
                    Some(AstKind::CallExpression(call)) if call.callee.span() == m.span => {
                        let shape = if property == "ref" {
                            CandidateShape::Ref(ref_perms(call))
                        } else if property == "command" {
                            CandidateShape::Command {
                                method: property,
                                name: call.arguments.first().and_then(string_arg),
                            }
                        } else {
                            CandidateShape::MethodCall(property)
                        };
                        (target, shape, call.span)
                    }
                    Some(AstKind::TaggedTemplateExpression(tagged))
                        if tagged.tag.span() == m.span =>
                    {
                        (target, CandidateShape::MethodCall(property), tagged.span)
                    }
                    // `bind.field.method(...)`: a method called on a property,
                    // which on a command family is one of its commands.
                    Some(AstKind::StaticMemberExpression(outer))
                        if outer.object.span() == m.span =>
                    {
                        ancestors.next();
                        match ancestors.peek().map(|a| a.kind()) {
                            Some(AstKind::CallExpression(call))
                                if call.callee.span() == outer.span =>
                            {
                                let shape = CandidateShape::FieldMethodCall {
                                    field: property,
                                    method: outer.property.name.to_string(),
                                };
                                (target, shape, call.span)
                            }
                            _ => (target, CandidateShape::FieldAccess(property), m.span),
                        }
                    }
                    _ => (target, CandidateShape::FieldAccess(property), m.span),
                });
            }
            AstKind::CallExpression(call) => {
                let target = target?;
                if call.callee.span() == span {
                    return Some((target, CandidateShape::Call, call.span));
                }
                let shape = match sdk_callee(semantic, sdk, &call.callee) {
                    Some(func) => CandidateShape::SdkArg(func),
                    None => CandidateShape::Other,
                };
                return Some((target, shape, call.span));
            }
            AstKind::NewExpression(new) => {
                let target = target?;
                if new.callee.span() == span {
                    return Some((target, CandidateShape::Other, span));
                }
                let shape = match sdk_callee(semantic, sdk, &new.callee) {
                    Some(func) => CandidateShape::SdkArg(func),
                    None => CandidateShape::Other,
                };
                return Some((target, shape, new.span));
            }
            // A re-export names the same Bind; not a use of it.
            AstKind::ExportSpecifier(_) | AstKind::ExportDefaultDeclaration(_) => return None,
            _ => return Some((target?, CandidateShape::Other, span)),
        }
    }
    None
}

/// The SDK function or class a call or `new` expression's callee names:
/// `Subscription` imported from `@encore.dev/sdk/pubsub`, or `pubsub.Subscription`
/// through a namespace import.
fn sdk_callee(
    semantic: &Semantic,
    imports: &SdkImports,
    callee: &ast::Expression,
) -> Option<SdkName> {
    let symbol_of = |id: &ast::IdentifierReference| {
        semantic
            .scoping()
            .get_reference(id.reference_id())
            .symbol_id()
    };
    match callee {
        ast::Expression::Identifier(id) => {
            let (specifier, name) = imports.get(&symbol_of(id)?)?;
            Some(SdkName::new(specifier.clone(), name.clone()?))
        }
        ast::Expression::StaticMemberExpression(m) => {
            let ast::Expression::Identifier(ns) = &m.object else {
                return None;
            };
            let (specifier, None) = imports.get(&symbol_of(ns)?)? else {
                return None;
            };
            Some(SdkName::new(specifier.clone(), m.property.name.to_string()))
        }
        _ => None,
    }
}

/// The permissions a `ref` call's type argument asks for, as written.
fn ref_perms(call: &ast::CallExpression) -> Option<PermExpr> {
    let arg = call.type_arguments.as_ref()?.params.first()?;
    Some(perm_expr(arg))
}

fn perm_expr(ty: &ast::TSType) -> PermExpr {
    match ty {
        ast::TSType::TSTypeReference(r) => match &r.type_name {
            ast::TSTypeName::IdentifierReference(id) => PermExpr::Name {
                qualifier: None,
                name: id.name.to_string(),
            },
            ast::TSTypeName::QualifiedName(q) => match &q.left {
                ast::TSTypeName::IdentifierReference(ns) => PermExpr::Name {
                    qualifier: Some(ns.name.to_string()),
                    name: q.right.name.to_string(),
                },
                _ => PermExpr::Unsupported,
            },
            _ => PermExpr::Unsupported,
        },
        ast::TSType::TSIntersectionType(i) => {
            PermExpr::Intersection(i.types.iter().map(perm_expr).collect())
        }
        ast::TSType::TSParenthesizedType(p) => perm_expr(&p.type_annotation),
        _ => PermExpr::Unsupported,
    }
}

/// The value of a string literal argument, or of a template literal with
/// nothing interpolated.
fn string_arg(arg: &ast::Argument) -> Option<String> {
    match arg.as_expression()? {
        ast::Expression::StringLiteral(s) => Some(s.value.to_string()),
        ast::Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            Some(t.quasis.first()?.value.cooked.as_ref()?.to_string())
        }
        _ => None,
    }
}

/// The member a computed key written out reads: `"service"`, or a template
/// literal with nothing interpolated.
fn literal_key<'a>(key: &'a ast::Expression<'a>) -> Option<&'a str> {
    match key.without_parentheses() {
        ast::Expression::StringLiteral(s) => Some(s.value.as_str()),
        ast::Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            Some(t.quasis.first()?.value.cooked.as_ref()?.as_str())
        }
        _ => None,
    }
}

/// The services a module names, and the lookups that do not say which.
pub(super) struct ServiceRefs {
    /// In source order.
    pub refs: Vec<ServiceRef>,
    pub diagnostics: Vec<DiagDescriptor>,
}

/// Every call in `program` to a [`LOOKUPS`] function — imported by name
/// (aliased or not) or read off a namespace import of its module — with the
/// component its literal argument names. A lookup that is not called
/// directly, or whose argument is not one string literal, is reported
/// instead: Encore could not tell which component it reaches.
pub(super) fn service_refs<'a>(
    program: &'a ast::Program<'a>,
    semantic: &Semantic<'a>,
    index: &SpanIndex,
) -> ServiceRefs {
    let nodes = semantic.nodes();
    let mut refs: Vec<(u32, ServiceRef)> = Vec::new();
    let mut diagnostics: Vec<(u32, DiagDescriptor)> = Vec::new();
    let mut invalid = |message: String, span: Span| {
        diagnostics.push((
            span.start,
            DiagDescriptor {
                code: ErrorCode::InvalidServiceRef,
                message,
                node_id: index.lookup(span),
            },
        ));
    };
    for (&symbol_id, (specifier, name)) in &sdk_imports(program) {
        let Some(lookups) = LOOKUPS.iter().find(|l| specifier == l.module) else {
            continue;
        };
        // The kind an import by name looks up; `None` for a namespace import,
        // whose members are the functions.
        let imported = match name {
            Some(name) => match lookups.kind(name) {
                Some(kind) => Some(kind),
                None => continue,
            },
            None => None,
        };
        for reference in semantic.symbol_references(symbol_id) {
            // `typeof service` names its type, not a lookup.
            if reference.is_type() || reference.flags().is_value_as_type() {
                continue;
            }
            let node = reference.node_id();
            let mut lookup = nodes.kind(node).span();
            // The first ancestor that is not a parenthesis around the lookup.
            let mut ancestors = nodes.ancestors(node).map(|a| a.kind());
            let mut parent = |lookup: &mut Span| loop {
                match ancestors.next() {
                    Some(AstKind::ParenthesizedExpression(p)) => *lookup = p.span,
                    other => break other,
                }
            };
            let kind = match imported {
                Some(kind) => kind,
                // `env.service` or `env["service"]`: a lookup when a
                // lookup is the member read. The namespace itself names no
                // component.
                None => match parent(&mut lookup) {
                    Some(AstKind::StaticMemberExpression(m)) if m.object.span() == lookup => {
                        let Some(kind) = lookups.kind(&m.property.name) else {
                            continue;
                        };
                        lookup = m.span;
                        kind
                    }
                    Some(AstKind::ComputedMemberExpression(m)) if m.object.span() == lookup => {
                        match literal_key(&m.expression) {
                            Some(key) => match lookups.kind(key) {
                                Some(kind) => {
                                    lookup = m.span;
                                    kind
                                }
                                // `env["appMeta"]`: not a lookup.
                                None => continue,
                            },
                            // `env[name]`: may be one, but which component
                            // it reaches cannot be read.
                            None => {
                                invalid(dynamic_member(lookups), m.span);
                                continue;
                            }
                        }
                    }
                    _ => continue,
                },
            };
            let call = match parent(&mut lookup) {
                Some(AstKind::CallExpression(call)) if call.callee.span() == lookup => call,
                // A re-export names the SDK's function, not a lookup; as in
                // the other languages, the lookups of a module importing it
                // from there are not read.
                Some(AstKind::ExportSpecifier(_)) => continue,
                _ => {
                    invalid(url_not_called(kind), lookup);
                    continue;
                }
            };
            let literal = match call.arguments.as_slice() {
                [arg] => match arg.as_expression().map(|e| e.without_parentheses()) {
                    Some(ast::Expression::StringLiteral(literal)) => Some(literal),
                    _ => None,
                },
                _ => None,
            };
            let Some(literal) = literal else {
                invalid(url_not_literal(kind), call.span);
                continue;
            };
            let Some(node_id) = index.lookup(call.span) else {
                continue;
            };
            let name_node_id = index.lookup(literal.span).unwrap_or(node_id);
            refs.push((
                call.span.start,
                ServiceRef {
                    service: literal.value.to_string(),
                    kind,
                    operation: ServiceOperation::BaseUrl,
                    node_id: Some(node_id),
                    name_node_id: Some(name_node_id),
                },
            ));
        }
    }
    // Source order, so the lists are deterministic (and backdate as a unit).
    refs.sort_by_key(|(start, r)| (*start, r.node_id));
    diagnostics.sort_by_key(|(start, d)| (*start, d.node_id));
    ServiceRefs {
        refs: refs.into_iter().map(|(_, r)| r).collect(),
        diagnostics: diagnostics.into_iter().map(|(_, d)| d).collect(),
    }
}
