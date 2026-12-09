//! Lowering the oxc AST to the plain [`crate::items`] model. Pure syntax →
//! syntax: nothing here resolves a name or evaluates a type.
//!
//! Exposed publicly (not just used by [`crate::file::parse`]) because
//! consumers walking their own oxc trees — the API Framework analysis reading
//! an `api()` call's handler annotations — need the same lowering to hand a
//! type expression to [`crate::ty`] for resolution. The Go analogue is
//! `encore_gotypes::lower_go_type_expr`.

use std::sync::Arc;

use oxc_ast::ast;

use crate::docs::DocComments;
use crate::items::{
    Decl, DeclKey, DeclKind, EnumMember, EnumValue, ExportClause, FieldDef, FieldName, Import,
    ImportBinding, IndexSig, ItemTree, Keyword, Lit, MappedModifier, ObjectShape, Range, Reexport,
    RefName, TupleElem, TypeExpr, TypeParam,
};

/// Lowers one oxc type expression.
pub fn lower_type(t: &ast::TSType, docs: &DocComments) -> TypeExpr {
    use ast::TSType::*;
    match t {
        TSAnyKeyword(_) => TypeExpr::Keyword(Keyword::Any),
        TSBigIntKeyword(_) => TypeExpr::Keyword(Keyword::BigInt),
        TSBooleanKeyword(_) => TypeExpr::Keyword(Keyword::Boolean),
        TSNeverKeyword(_) => TypeExpr::Keyword(Keyword::Never),
        TSNullKeyword(_) => TypeExpr::Keyword(Keyword::Null),
        TSNumberKeyword(_) => TypeExpr::Keyword(Keyword::Number),
        TSObjectKeyword(_) => TypeExpr::Keyword(Keyword::Object),
        TSStringKeyword(_) => TypeExpr::Keyword(Keyword::String),
        TSSymbolKeyword(_) => TypeExpr::Keyword(Keyword::Symbol),
        TSUndefinedKeyword(_) => TypeExpr::Keyword(Keyword::Undefined),
        TSUnknownKeyword(_) => TypeExpr::Keyword(Keyword::Unknown),
        TSVoidKeyword(_) => TypeExpr::Keyword(Keyword::Void),
        TSIntrinsicKeyword(_) => TypeExpr::Unsupported("intrinsic type"),

        TSParenthesizedType(p) => lower_type(&p.type_annotation, docs),

        TSTypeReference(r) => {
            let Some(name) = lower_type_name(&r.type_name) else {
                return TypeExpr::Unsupported("`this` type reference");
            };
            let args = r
                .type_arguments
                .as_ref()
                .map(|args| args.params.iter().map(|t| lower_type(t, docs)).collect())
                .unwrap_or_default();
            TypeExpr::Ref { name, args }
        }

        TSUnionType(u) => TypeExpr::Union(u.types.iter().map(|t| lower_type(t, docs)).collect()),
        TSIntersectionType(i) => {
            TypeExpr::Intersection(i.types.iter().map(|t| lower_type(t, docs)).collect())
        }
        TSArrayType(a) => TypeExpr::Array(Box::new(lower_type(&a.element_type, docs))),

        TSTupleType(t) => TypeExpr::Tuple(
            t.element_types
                .iter()
                .map(|el| lower_tuple_element(el, docs))
                .collect(),
        ),
        TSNamedTupleMember(m) => lower_tuple_element(&m.element_type, docs).typ,

        TSTypeLiteral(o) => TypeExpr::Object(lower_object_shape(&o.members, docs)),

        TSLiteralType(l) => match lower_ts_literal(&l.literal) {
            Some(lit) => TypeExpr::Lit(lit),
            None => TypeExpr::Unsupported("literal type"),
        },

        TSTypeOperatorType(op) => match op.operator {
            ast::TSTypeOperatorOperator::Keyof => {
                TypeExpr::Keyof(Box::new(lower_type(&op.type_annotation, docs)))
            }
            // `readonly T[]` — transparent for schemas.
            ast::TSTypeOperatorOperator::Readonly => lower_type(&op.type_annotation, docs),
            ast::TSTypeOperatorOperator::Unique => TypeExpr::Unsupported("unique type"),
        },

        TSTypeQuery(q) => match &q.expr_name {
            ast::TSTypeQueryExprName::IdentifierReference(id) => {
                TypeExpr::Typeof(RefName::plain(id.name.as_str()))
            }
            ast::TSTypeQueryExprName::QualifiedName(q) => match lower_qualified(q) {
                Some(name) => TypeExpr::Typeof(name),
                None => TypeExpr::Unsupported("typeof expression"),
            },
            _ => TypeExpr::Unsupported("typeof expression"),
        },

        TSIndexedAccessType(ix) => TypeExpr::IndexedAccess {
            obj: Box::new(lower_type(&ix.object_type, docs)),
            index: Box::new(lower_type(&ix.index_type, docs)),
        },

        TSMappedType(m) => TypeExpr::Mapped {
            param: m.key.name.as_str().into(),
            in_expr: Box::new(lower_type(&m.constraint, docs)),
            name_expr: m.name_type.as_ref().map(|t| Box::new(lower_type(t, docs))),
            value: m
                .type_annotation
                .as_ref()
                .map(|t| Box::new(lower_type(t, docs)))
                .unwrap_or_else(|| Box::new(TypeExpr::Keyword(Keyword::Any))),
            optional: match m.optional {
                None => MappedModifier::None,
                Some(ast::TSMappedTypeModifierOperator::True)
                | Some(ast::TSMappedTypeModifierOperator::Plus) => MappedModifier::Optional,
                Some(ast::TSMappedTypeModifierOperator::Minus) => MappedModifier::RemoveOptional,
            },
        },

        TSConditionalType(c) => TypeExpr::Conditional {
            check: Box::new(lower_type(&c.check_type, docs)),
            extends: Box::new(lower_type(&c.extends_type, docs)),
            then: Box::new(lower_type(&c.true_type, docs)),
            otherwise: Box::new(lower_type(&c.false_type, docs)),
        },

        TSFunctionType(_) | TSConstructorType(_) => TypeExpr::Function,

        TSThisType(_) => TypeExpr::Unsupported("`this` type"),
        TSImportType(_) => TypeExpr::Unsupported("import type"),
        // The parameter's constraint (`infer U extends string`) narrows what
        // matches; left to tsc.
        TSInferType(i) => TypeExpr::Infer(i.type_parameter.name.name.as_str().into()),
        TSTemplateLiteralType(_) => TypeExpr::Unsupported("template literal type"),
        TSTypePredicate(_) => TypeExpr::Unsupported("type predicate"),
        JSDocNullableType(_) | JSDocNonNullableType(_) | JSDocUnknownType(_) => {
            TypeExpr::Unsupported("JSDoc type")
        }
    }
}

/// Lowers one tuple element, unwrapping optional/rest/named wrappers.
fn lower_tuple_element(el: &ast::TSTupleElement, docs: &DocComments) -> TupleElem {
    match el {
        ast::TSTupleElement::TSOptionalType(o) => TupleElem {
            typ: lower_type(&o.type_annotation, docs),
            optional: true,
            rest: false,
        },
        ast::TSTupleElement::TSRestType(r) => TupleElem {
            typ: lower_type(&r.type_annotation, docs),
            optional: false,
            rest: true,
        },
        // The remaining variants are the inlined `TSType` variants
        // (`inherit_variants!`).
        other => match other.as_ts_type() {
            Some(ast::TSType::TSNamedTupleMember(m)) => {
                let mut elem = lower_tuple_element(&m.element_type, docs);
                elem.optional = elem.optional || m.optional;
                elem
            }
            Some(t) => TupleElem {
                typ: lower_type(t, docs),
                optional: false,
                rest: false,
            },
            None => TupleElem {
                typ: TypeExpr::Unsupported("tuple element"),
                optional: false,
                rest: false,
            },
        },
    }
}

fn lower_type_name(name: &ast::TSTypeName) -> Option<RefName> {
    match name {
        ast::TSTypeName::IdentifierReference(id) => Some(RefName::plain(id.name.as_str())),
        ast::TSTypeName::QualifiedName(q) => lower_qualified(q),
        ast::TSTypeName::ThisExpression(_) => None,
    }
}

fn lower_qualified(q: &ast::TSQualifiedName) -> Option<RefName> {
    // `a.b.C`: walk left through the qualifiers.
    let mut segments: Vec<Arc<str>> = Vec::new();
    let mut left = &q.left;
    loop {
        match left {
            ast::TSTypeName::IdentifierReference(id) => {
                segments.push(id.name.as_str().into());
                break;
            }
            ast::TSTypeName::QualifiedName(inner) => {
                segments.push(inner.right.name.as_str().into());
                left = &inner.left;
            }
            ast::TSTypeName::ThisExpression(_) => return None,
        }
    }
    segments.reverse();
    Some(RefName {
        qualifiers: segments,
        name: q.right.name.as_str().into(),
    })
}

fn lower_ts_literal(lit: &ast::TSLiteral) -> Option<Lit> {
    match lit {
        ast::TSLiteral::BooleanLiteral(b) => Some(Lit::Bool(b.value)),
        ast::TSLiteral::NumericLiteral(n) => Some(Lit::Num(n.value)),
        ast::TSLiteral::StringLiteral(s) => Some(Lit::Str(s.value.as_str().into())),
        // `-5` in a literal type arrives as a unary expression.
        ast::TSLiteral::UnaryExpression(u) => {
            if u.operator == oxc_ast::ast::UnaryOperator::UnaryNegation
                && let ast::Expression::NumericLiteral(n) = &u.argument
            {
                return Some(Lit::Num(-n.value));
            }
            None
        }
        ast::TSLiteral::BigIntLiteral(_) | ast::TSLiteral::TemplateLiteral(_) => None,
    }
}

/// Lowers an object type's members (interface bodies and type literals).
///
/// `docs` supplies each field's doc comment; pass [`DocComments::none`] when the
/// source text is not at hand (nothing else in the shape needs it).
pub fn lower_object_shape(members: &[ast::TSSignature], docs: &DocComments) -> ObjectShape {
    let mut shape = ObjectShape::default();
    for member in members {
        match member {
            ast::TSSignature::TSPropertySignature(prop) => {
                shape.unmodeled_members |= prop.computed
                    || matches!(&prop.key, ast::PropertyKey::StringLiteral(s) if s.lone_surrogates);
                let Some(name) = lower_property_key(&prop.key) else {
                    shape.unmodeled_members = true;
                    continue;
                };
                let typ = prop
                    .type_annotation
                    .as_ref()
                    .map(|ann| lower_type(&ann.type_annotation, docs))
                    .unwrap_or(TypeExpr::Keyword(Keyword::Any));
                shape.fields.push(FieldDef {
                    name,
                    optional: prop.optional,
                    typ,
                    doc: docs.preceding(prop.span.start).map(Arc::from),
                    sensitive: docs.marks_sensitive(prop.span.start),
                });
            }
            ast::TSSignature::TSIndexSignature(ix) => {
                let key = ix
                    .parameters
                    .first()
                    .map(|p| lower_type(&p.type_annotation.type_annotation, docs))
                    .unwrap_or(TypeExpr::Keyword(Keyword::String));
                shape.unmodeled_members |= ix.parameters.len() != 1;
                shape.index_sigs.push(IndexSig {
                    key,
                    value: lower_type(&ix.type_annotation.type_annotation, docs),
                });
            }
            ast::TSSignature::TSMethodSignature(_)
            | ast::TSSignature::TSCallSignatureDeclaration(_)
            | ast::TSSignature::TSConstructSignatureDeclaration(_) => {
                shape.unmodeled_members = true;
            }
        }
    }
    shape
}

fn lower_property_key(key: &ast::PropertyKey) -> Option<FieldName> {
    match key {
        ast::PropertyKey::StaticIdentifier(id) => Some(FieldName::Ident(id.name.as_str().into())),
        ast::PropertyKey::StringLiteral(s) => Some(FieldName::Str(s.value.as_str().into())),
        ast::PropertyKey::NumericLiteral(n) => Some(FieldName::Num(n.raw_str().into())),
        _ => None,
    }
}

fn lower_type_params(
    params: Option<&oxc_allocator::Box<'_, ast::TSTypeParameterDeclaration<'_>>>,
    docs: &DocComments,
) -> Vec<TypeParam> {
    params
        .map(|decl| {
            decl.params
                .iter()
                .map(|p| TypeParam {
                    name: p.name.name.as_str().into(),
                    default: p.default.as_ref().map(|t| lower_type(t, docs)),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Lowers a whole program to its [`ItemTree`] plus per-declaration ranges,
/// keyed by [`DeclKey`].
pub fn lower_program(
    program: &ast::Program,
    docs: &DocComments,
) -> (ItemTree, Vec<(DeclKey, Range)>) {
    let mut tree = ItemTree::default();
    let mut positions = Vec::new();

    for stmt in &program.body {
        match stmt {
            ast::Statement::ImportDeclaration(imp) => lower_import(imp, &mut tree),
            ast::Statement::ExportNamedDeclaration(exp) => {
                lower_export_named(exp, &mut tree, &mut positions, docs)
            }
            ast::Statement::ExportAllDeclaration(exp) => {
                let specifier: Arc<str> = exp.source.value.as_str().into();
                tree.reexports.push(match &exp.exported {
                    Some(name) => Reexport::StarAs {
                        specifier,
                        name: module_export_name(name),
                    },
                    None => Reexport::Star { specifier },
                });
            }
            ast::Statement::ExportDefaultDeclaration(exp) => {
                // A default export is an export named `default`: re-exporting
                // a local (`export default db`), or declaring an unnamed value
                // (`export default new Topic(...)`, a function, a class). Schemas
                // reference named types, so the latter is only a name — enough
                // for a default import to resolve to it.
                match &exp.declaration {
                    ast::ExportDefaultDeclarationKind::Identifier(id) => {
                        tree.export_clauses.push(ExportClause {
                            local: id.name.as_str().into(),
                            exported: "default".into(),
                        })
                    }
                    // `export default interface Foo {…}`: the type `Foo`,
                    // exported as `default`.
                    ast::ExportDefaultDeclarationKind::TSInterfaceDeclaration(iface) => {
                        lower_interface(iface, false, &mut tree, &mut positions, docs);
                        tree.export_clauses.push(ExportClause {
                            local: iface.id.name.as_str().into(),
                            exported: "default".into(),
                        })
                    }
                    _ => {
                        let key = DeclKey(tree.decls.len() as u32);
                        tree.decls.push(Decl {
                            key,
                            name: "default".into(),
                            exported: true,
                            doc: docs.preceding(exp.span.start).map(Arc::from),
                            kind: DeclKind::Var { typ: None },
                        });
                        positions.push((
                            key,
                            Range {
                                start: exp.span.start,
                                end: exp.span.end,
                            },
                        ));
                    }
                }
            }
            other => {
                if let Some(decl) = other.as_declaration() {
                    lower_declaration(decl, false, &mut tree, &mut positions, docs);
                }
            }
        }
    }

    tree.dynamic_imports = dynamic_imports(program);
    (tree, positions)
}

/// The string-literal specifiers of every `import("…")` and `require("…")` in
/// a program, in source order.
fn dynamic_imports(program: &ast::Program) -> Vec<Arc<str>> {
    use oxc_ast_visit::{Visit, walk};

    struct Collect(Vec<Arc<str>>);
    impl<'a> Visit<'a> for Collect {
        fn visit_import_expression(&mut self, it: &ast::ImportExpression<'a>) {
            if let ast::Expression::StringLiteral(s) = &it.source {
                self.0.push(s.value.as_str().into());
            }
            walk::walk_import_expression(self, it);
        }
        fn visit_call_expression(&mut self, it: &ast::CallExpression<'a>) {
            let is_require =
                matches!(&it.callee, ast::Expression::Identifier(id) if id.name == "require");
            if let (true, [arg]) = (is_require, it.arguments.as_slice())
                && let Some(ast::Expression::StringLiteral(s)) = arg.as_expression()
            {
                self.0.push(s.value.as_str().into());
            }
            walk::walk_call_expression(self, it);
        }
    }
    let mut collect = Collect(Vec::new());
    collect.visit_program(program);
    collect.0
}

fn module_export_name(name: &ast::ModuleExportName) -> Arc<str> {
    match name {
        ast::ModuleExportName::IdentifierName(id) => id.name.as_str().into(),
        ast::ModuleExportName::IdentifierReference(id) => id.name.as_str().into(),
        ast::ModuleExportName::StringLiteral(s) => s.value.as_str().into(),
    }
}

fn lower_import(imp: &ast::ImportDeclaration, tree: &mut ItemTree) {
    let mut bindings = Vec::new();
    if let Some(specifiers) = &imp.specifiers {
        for spec in specifiers {
            match spec {
                ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    bindings.push(ImportBinding::Named {
                        local: s.local.name.as_str().into(),
                        imported: module_export_name(&s.imported),
                    });
                }
                ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    bindings.push(ImportBinding::Default {
                        local: s.local.name.as_str().into(),
                    });
                }
                ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    bindings.push(ImportBinding::Namespace {
                        local: s.local.name.as_str().into(),
                    });
                }
            }
        }
    }
    tree.imports.push(Import {
        specifier: imp.source.value.as_str().into(),
        bindings,
    });
}

fn lower_export_named(
    exp: &ast::ExportNamedDeclaration,
    tree: &mut ItemTree,
    positions: &mut Vec<(DeclKey, Range)>,
    docs: &DocComments,
) {
    if let Some(decl) = &exp.declaration {
        lower_declaration(decl, true, tree, positions, docs);
        return;
    }

    match &exp.source {
        Some(source) => {
            let specifier: Arc<str> = source.value.as_str().into();
            for spec in &exp.specifiers {
                tree.reexports.push(Reexport::Named {
                    specifier: specifier.clone(),
                    imported: module_export_name(&spec.local),
                    exported: module_export_name(&spec.exported),
                });
            }
        }
        None => {
            for spec in &exp.specifiers {
                tree.export_clauses.push(ExportClause {
                    local: module_export_name(&spec.local),
                    exported: module_export_name(&spec.exported),
                });
            }
        }
    }
}

fn lower_declaration(
    decl: &ast::Declaration,
    exported: bool,
    tree: &mut ItemTree,
    positions: &mut Vec<(DeclKey, Range)>,
    docs: &DocComments,
) {
    let mut push = |name: Arc<str>, kind: DeclKind, span: oxc_span::Span| {
        push_decl(tree, positions, docs, exported, name, kind, span)
    };

    match decl {
        ast::Declaration::TSInterfaceDeclaration(iface) => {
            lower_interface(iface, exported, tree, positions, docs);
        }
        ast::Declaration::TSTypeAliasDeclaration(alias) => {
            push(
                alias.id.name.as_str().into(),
                DeclKind::TypeAlias {
                    type_params: lower_type_params(alias.type_parameters.as_ref(), docs),
                    expr: lower_type(&alias.type_annotation, docs),
                },
                alias.span,
            );
        }
        ast::Declaration::TSEnumDeclaration(en) => {
            push(
                en.id.name.as_str().into(),
                DeclKind::Enum {
                    members: lower_enum_members(en),
                },
                en.span,
            );
        }
        ast::Declaration::ClassDeclaration(class) => {
            let Some(id) = &class.id else { return };
            push(
                id.name.as_str().into(),
                DeclKind::Class {
                    type_params: lower_type_params(class.type_parameters.as_ref(), docs),
                    shape: lower_class_shape(class, docs),
                },
                class.span,
            );
        }
        ast::Declaration::VariableDeclaration(vars) => {
            for var in &vars.declarations {
                let ast::BindingPattern::BindingIdentifier(id) = &var.id else {
                    continue;
                };
                // The annotation, else what a literal initializer's type is.
                let typ = match &var.type_annotation {
                    Some(ann) => Some(lower_type(&ann.type_annotation, docs)),
                    None => var.init.as_ref().and_then(|init| {
                        let mode = if vars.kind == ast::VariableDeclarationKind::Const {
                            Widening::ConstBinding
                        } else {
                            Widening::Widen
                        };
                        initializer_type(init, mode, docs)
                    }),
                };
                push(id.name.as_str().into(), DeclKind::Var { typ }, var.span);
            }
        }
        ast::Declaration::FunctionDeclaration(func) => {
            let Some(id) = &func.id else { return };
            push(id.name.as_str().into(), DeclKind::Function, func.span);
        }
        ast::Declaration::TSModuleDeclaration(ns) => {
            lower_namespace(ns, exported, tree, positions, docs);
        }
        // Ambient globals and `import x = require(…)` declare no types here.
        ast::Declaration::TSGlobalDeclaration(_)
        | ast::Declaration::TSImportEqualsDeclaration(_) => {}
    }
}

fn lower_interface(
    iface: &ast::TSInterfaceDeclaration,
    exported: bool,
    tree: &mut ItemTree,
    positions: &mut Vec<(DeclKey, Range)>,
    docs: &DocComments,
) {
    let extends = iface
        .extends
        .iter()
        .filter_map(|h| {
            // The heritage expression is an identifier or member
            // expression; lower it as a type reference.
            let name = heritage_name(&h.expression)?;
            let args = h
                .type_arguments
                .as_ref()
                .map(|args| args.params.iter().map(|t| lower_type(t, docs)).collect())
                .unwrap_or_default();
            Some(TypeExpr::Ref { name, args })
        })
        .collect();
    push_decl(
        tree,
        positions,
        docs,
        exported,
        iface.id.name.as_str().into(),
        DeclKind::Interface {
            type_params: lower_type_params(iface.type_parameters.as_ref(), docs),
            extends,
            shape: lower_object_shape(&iface.body.body, docs),
        },
        iface.span,
    );
}

fn push_decl(
    tree: &mut ItemTree,
    positions: &mut Vec<(DeclKey, Range)>,
    docs: &DocComments,
    exported: bool,
    name: Arc<str>,
    kind: DeclKind,
    span: oxc_span::Span,
) {
    let key = DeclKey(tree.decls.len() as u32);
    tree.decls.push(Decl {
        key,
        name,
        exported,
        // The declaration's own doc comment. `export` is what the comment
        // attaches to, which the index already accounts for.
        doc: docs.preceding(span.start).map(Arc::from),
        kind,
    });
    positions.push((
        key,
        Range {
            start: span.start,
            end: span.end,
        },
    ));
}

/// Lowers `namespace Ns { … }`: its members become declarations of the
/// module named `Ns.Member`, which is how a qualified name finds them
/// ([`crate::names::resolve_type_name`]). Within the namespace a member is
/// named without the qualifier, so the references its members make to one
/// another are qualified here.
///
/// A member is exported from the module when both it and the namespace are.
fn lower_namespace(
    ns: &ast::TSModuleDeclaration,
    exported: bool,
    tree: &mut ItemTree,
    positions: &mut Vec<(DeclKey, Range)>,
    docs: &DocComments,
) {
    // `declare module "pkg" { … }` augments another module: not a namespace.
    let ast::TSModuleDeclarationName::Identifier(id) = &ns.id else {
        return;
    };
    let name: Arc<str> = id.name.as_str().into();
    let first = tree.decls.len();
    match &ns.body {
        // `namespace A.B { … }` is `namespace A { export namespace B { … } }`.
        Some(ast::TSModuleDeclarationBody::TSModuleDeclaration(inner)) => {
            lower_namespace(inner, exported, tree, positions, docs);
        }
        Some(ast::TSModuleDeclarationBody::TSModuleBlock(block)) => {
            for stmt in &block.body {
                match stmt {
                    ast::Statement::ExportNamedDeclaration(exp) => {
                        if let Some(decl) = &exp.declaration {
                            lower_declaration(decl, exported, tree, positions, docs);
                        }
                    }
                    other => {
                        if let Some(decl) = other.as_declaration() {
                            lower_declaration(decl, false, tree, positions, docs);
                        }
                    }
                }
            }
        }
        None => {}
    }

    // What the namespace's members call one another: each by its own first
    // segment (`Member`, or `Inner` of a nested `Inner.Member`).
    let members: Vec<Arc<str>> = tree.decls[first..]
        .iter()
        .map(|d| Arc::from(d.name.split('.').next().unwrap_or(&d.name)))
        .collect();
    for decl in &mut tree.decls[first..] {
        let params: Vec<Arc<str>> = match &decl.kind {
            DeclKind::Interface { type_params, .. }
            | DeclKind::TypeAlias { type_params, .. }
            | DeclKind::Class { type_params, .. } => {
                type_params.iter().map(|p| p.name.clone()).collect()
            }
            _ => Vec::new(),
        };
        let qualify = |r: &mut RefName| {
            let head = r.qualifiers.first().unwrap_or(&r.name);
            // A type parameter of the declaration shadows a member.
            let shadowed = r.qualifiers.is_empty() && params.contains(&r.name);
            if members.contains(head) && !shadowed {
                r.qualifiers.insert(0, name.clone());
            }
        };
        match &mut decl.kind {
            DeclKind::Interface {
                type_params,
                extends,
                shape,
            } => {
                type_params
                    .iter_mut()
                    .filter_map(|p| p.default.as_mut())
                    .chain(extends.iter_mut())
                    .for_each(|e| qualify_refs(e, &qualify));
                qualify_shape(shape, &qualify);
            }
            DeclKind::TypeAlias { type_params, expr } => {
                type_params
                    .iter_mut()
                    .filter_map(|p| p.default.as_mut())
                    .chain(std::iter::once(expr))
                    .for_each(|e| qualify_refs(e, &qualify));
            }
            DeclKind::Class { type_params, shape } => {
                type_params
                    .iter_mut()
                    .filter_map(|p| p.default.as_mut())
                    .for_each(|e| qualify_refs(e, &qualify));
                qualify_shape(shape, &qualify);
            }
            DeclKind::Var { typ } => {
                if let Some(e) = typ {
                    qualify_refs(e, &qualify);
                }
            }
            DeclKind::Enum { .. } | DeclKind::Function => {}
        }
        decl.name = format!("{name}.{}", decl.name).into();
    }
}

fn qualify_shape(shape: &mut ObjectShape, f: &impl Fn(&mut RefName)) {
    for field in &mut shape.fields {
        qualify_refs(&mut field.typ, f);
    }
    for ix in &mut shape.index_sigs {
        qualify_refs(&mut ix.key, f);
        qualify_refs(&mut ix.value, f);
    }
}

/// Applies `f` to every name a type expression refers to.
fn qualify_refs(expr: &mut TypeExpr, f: &impl Fn(&mut RefName)) {
    match expr {
        TypeExpr::Ref { name, args } => {
            f(name);
            args.iter_mut().for_each(|a| qualify_refs(a, f));
        }
        TypeExpr::Typeof(name) => f(name),
        TypeExpr::Union(parts) | TypeExpr::Intersection(parts) => {
            parts.iter_mut().for_each(|p| qualify_refs(p, f))
        }
        TypeExpr::Array(e) | TypeExpr::Keyof(e) => qualify_refs(e, f),
        TypeExpr::Tuple(els) => els.iter_mut().for_each(|e| qualify_refs(&mut e.typ, f)),
        TypeExpr::Object(shape) => qualify_shape(shape, f),
        TypeExpr::IndexedAccess { obj, index } => {
            qualify_refs(obj, f);
            qualify_refs(index, f);
        }
        TypeExpr::Mapped {
            in_expr,
            name_expr,
            value,
            ..
        } => {
            qualify_refs(in_expr, f);
            if let Some(e) = name_expr {
                qualify_refs(e, f);
            }
            qualify_refs(value, f);
        }
        TypeExpr::Conditional {
            check,
            extends,
            then,
            otherwise,
        } => {
            for e in [check, extends, then, otherwise] {
                qualify_refs(e, f);
            }
        }
        TypeExpr::Keyword(_)
        | TypeExpr::Lit(_)
        | TypeExpr::Infer(_)
        | TypeExpr::Function
        | TypeExpr::Unsupported(_) => {}
    }
}

fn heritage_name(expr: &ast::Expression) -> Option<RefName> {
    match expr {
        ast::Expression::Identifier(id) => Some(RefName::plain(id.name.as_str())),
        ast::Expression::StaticMemberExpression(member) => {
            let mut segments = Vec::new();
            let mut obj = &member.object;
            loop {
                match obj {
                    ast::Expression::Identifier(id) => {
                        segments.push(Arc::<str>::from(id.name.as_str()));
                        break;
                    }
                    ast::Expression::StaticMemberExpression(inner) => {
                        segments.push(inner.property.name.as_str().into());
                        obj = &inner.object;
                    }
                    _ => return None,
                }
            }
            segments.reverse();
            Some(RefName {
                qualifiers: segments,
                name: member.property.name.as_str().into(),
            })
        }
        _ => None,
    }
}

fn lower_enum_members(en: &ast::TSEnumDeclaration) -> Vec<EnumMember> {
    let mut next_auto: Option<i64> = Some(0);
    let mut members = Vec::new();
    for member in &en.body.members {
        let name: Arc<str> = match &member.id {
            ast::TSEnumMemberName::Identifier(id) => id.name.as_str().into(),
            ast::TSEnumMemberName::String(s) => s.value.as_str().into(),
            _ => continue,
        };
        let value = match &member.initializer {
            None => match next_auto {
                Some(n) => {
                    next_auto = Some(n + 1);
                    EnumValue::Num(n)
                }
                None => EnumValue::Opaque,
            },
            Some(ast::Expression::StringLiteral(s)) => {
                next_auto = None;
                EnumValue::Str(s.value.as_str().into())
            }
            Some(ast::Expression::NumericLiteral(n)) => {
                let v = n.value as i64;
                next_auto = Some(v + 1);
                EnumValue::Num(v)
            }
            Some(_) => {
                next_auto = None;
                EnumValue::Opaque
            }
        };
        members.push(EnumMember { name, value });
    }
    members
}

fn lower_class_shape(class: &ast::Class, docs: &DocComments) -> ObjectShape {
    let mut shape = ObjectShape::default();
    for element in &class.body.body {
        if let ast::ClassElement::PropertyDefinition(prop) = element {
            if prop.r#static {
                continue;
            }
            let Some(name) = lower_property_key(&prop.key) else {
                continue;
            };
            let typ = prop
                .type_annotation
                .as_ref()
                .map(|ann| lower_type(&ann.type_annotation, docs))
                .unwrap_or(TypeExpr::Keyword(Keyword::Any));
            shape.fields.push(FieldDef {
                name,
                optional: prop.optional,
                typ,
                doc: docs.preceding(prop.span.start).map(Arc::from),
                sensitive: false,
            });
        }
    }
    shape
}

/// How an initializer's literals become types, as TypeScript widens them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Widening {
    /// A `let`/`var`, or a member of an object or array literal: a literal
    /// is its primitive type (`3` is `number`).
    Widen,
    /// A `const` binding's own value: a primitive literal keeps its literal
    /// type (`const n = 3` is `3`), an object's members still widen.
    ConstBinding,
    /// Under `as const`: every literal keeps its type, and an array is a
    /// tuple.
    AsConst,
}

/// The type TypeScript gives a variable's literal initializer, without
/// inference: literals, object and array literals of them, `as const`,
/// `x as T` and `x satisfies T`, and references to other bindings
/// (`typeof` them). `None` for anything else (a call, an operator, a
/// function), whose type would take a checker (`encore_tstypes` ADR 0001).
fn initializer_type(
    expr: &ast::Expression,
    mode: Widening,
    docs: &DocComments,
) -> Option<TypeExpr> {
    use ast::Expression as E;
    let lit = |lit: Lit, keyword: Keyword| match mode {
        Widening::Widen => TypeExpr::Keyword(keyword),
        Widening::ConstBinding | Widening::AsConst => TypeExpr::Lit(lit),
    };
    // Members of an object or array literal widen, unless `as const`.
    let inner = match mode {
        Widening::AsConst => Widening::AsConst,
        _ => Widening::Widen,
    };
    Some(match expr {
        E::StringLiteral(s) => lit(Lit::Str(s.value.as_str().into()), Keyword::String),
        E::NumericLiteral(n) => lit(Lit::Num(n.value), Keyword::Number),
        E::BooleanLiteral(b) => lit(Lit::Bool(b.value), Keyword::Boolean),
        E::NullLiteral(_) => TypeExpr::Keyword(Keyword::Null),
        E::BigIntLiteral(_) => TypeExpr::Keyword(Keyword::BigInt),
        E::TemplateLiteral(t) if t.expressions.is_empty() => {
            let text: String = t
                .quasis
                .iter()
                .map(|q| q.value.cooked.as_ref().map(|c| c.as_str()).unwrap_or(""))
                .collect();
            lit(Lit::Str(text.into()), Keyword::String)
        }
        E::TemplateLiteral(_) => TypeExpr::Keyword(Keyword::String),
        E::UnaryExpression(u) if u.operator == ast::UnaryOperator::UnaryNegation => {
            match &u.argument {
                E::NumericLiteral(n) => lit(Lit::Num(-n.value), Keyword::Number),
                _ => return None,
            }
        }
        E::ParenthesizedExpression(p) => return initializer_type(&p.expression, mode, docs),
        E::TSAsExpression(a) if a.type_annotation.is_const_type_reference() => {
            return initializer_type(&a.expression, Widening::AsConst, docs);
        }
        E::TSAsExpression(a) => lower_type(&a.type_annotation, docs),
        E::TSSatisfiesExpression(s) => return initializer_type(&s.expression, mode, docs),
        E::Identifier(id) => TypeExpr::Typeof(RefName::plain(id.name.as_str())),
        E::ObjectExpression(obj) => {
            let mut fields = Vec::new();
            for prop in &obj.properties {
                let ast::ObjectPropertyKind::ObjectProperty(p) = prop else {
                    return None; // a spread
                };
                if p.computed || p.method || p.kind != ast::PropertyKind::Init {
                    return None;
                }
                let name = p.key.static_name()?;
                fields.push(FieldDef {
                    name: FieldName::Ident(name.as_ref().into()),
                    optional: false,
                    typ: initializer_type(&p.value, inner, docs)?,
                    doc: None,
                    sensitive: false,
                });
            }
            TypeExpr::Object(ObjectShape {
                fields,
                ..ObjectShape::default()
            })
        }
        E::ArrayExpression(arr) => {
            let mut elems = Vec::new();
            for el in &arr.elements {
                let el = el.as_expression()?; // a spread or a hole
                elems.push(initializer_type(el, inner, docs)?);
            }
            if mode == Widening::AsConst {
                TypeExpr::Tuple(
                    elems
                        .into_iter()
                        .map(|typ| TupleElem {
                            typ,
                            optional: false,
                            rest: false,
                        })
                        .collect(),
                )
            } else {
                let mut distinct: Vec<TypeExpr> = Vec::new();
                for e in elems {
                    if !distinct.contains(&e) {
                        distinct.push(e);
                    }
                }
                let elem = match distinct.len() {
                    // `[]` is `never[]` to TypeScript; any element fits.
                    0 => TypeExpr::Keyword(Keyword::Any),
                    1 => distinct.pop().unwrap(),
                    _ => TypeExpr::Union(distinct),
                };
                TypeExpr::Array(Box::new(elem))
            }
        }
        _ => return None,
    })
}
