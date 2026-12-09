//! Lowering the flat Go tree's declarations into the span-free item syntax.
//!
//! [`walk`] enumerates a file's package-level declarations — one entry per
//! declared *name* — assigning each its [`DefKey`] and current ranges. It is
//! the single walker behind all three item queries, so their keys always
//! agree. [`lower_decl`] turns one declaration into [`DeclSyntax`]; nothing it
//! produces carries a position or a statement, which is the invariant the
//! whole firewall rests on. Ranges are computed only here, for the positional
//! view; the syntax lowering never touches them.

use std::collections::HashMap;
use std::sync::Arc;

use encore_goparser::flat::{
    Ast, CommentGroupId, Decl, Expr, ExprId, FieldListId, FuncDecl, List, Spec, TypeSpec, ValueSpec,
};
use encore_goparser::token::Token;

use super::{
    ConstExpr, ConstSyntax, DeclRanges, DeclSyntax, DefKey, DefKind, DocEntry, FieldSyntax,
    FuncSyntax, InterfaceSyntax, LitKind, ParamSyntax, Range, ReceiverSyntax, SignatureSyntax,
    TyExpr, TypeParamSyntax, TypeSyntax, VarSyntax,
};

/// One declared name, as the walker found it.
pub(super) struct WalkedDecl<'a> {
    pub key: DefKey,
    pub ranges: DeclRanges,
    doc: Option<CommentGroupId>,
    node: DeclNode<'a>,
}

enum DeclNode<'a> {
    Func(&'a FuncDecl),
    Type(&'a TypeSpec),
    Var {
        spec: &'a ValueSpec,
    },
    Const {
        /// The spec's declared type, or the one inherited from the previous
        /// value-bearing spec in the group.
        ty: Option<ExprId>,
        /// The initializer for this name, possibly inherited.
        expr: Option<ExprId>,
        iota: u32,
    },
}

/// Enumerates a file's package-level declarations, one entry per declared
/// name, in source order. Blank (`_`) names are skipped — they cannot be
/// referenced, so they declare nothing the semantic layer can see.
pub(super) fn walk(ast: &Ast) -> impl Iterator<Item = WalkedDecl<'_>> {
    let mut out = Vec::new();
    // Redeclarations of one name are illegal Go, but must not silently merge:
    // each occurrence gets the next disambiguator.
    let mut seen: HashMap<(DefKind, Arc<str>, Arc<str>), u32> = HashMap::new();

    let mut key = |kind: DefKind, receiver: Arc<str>, name: Arc<str>| {
        let disambiguator = seen
            .entry((kind, receiver.clone(), name.clone()))
            .and_modify(|n| *n += 1)
            .or_insert(0);
        DefKey {
            kind,
            receiver,
            name,
            disambiguator: *disambiguator,
        }
    };

    for &decl_id in ast.list(ast.file.decls) {
        match ast.decl(decl_id) {
            Decl::Func(f) => {
                let name = ast.str(f.name.name);
                if name == "_" {
                    continue;
                }
                let (kind, receiver) = match receiver_of(ast, f) {
                    Some(recv) => (DefKind::Method, recv),
                    None => (DefKind::Func, Arc::from("")),
                };
                out.push(WalkedDecl {
                    key: key(kind, receiver, Arc::from(name)),
                    ranges: DeclRanges {
                        full: range(ast.decl_pos(decl_id).0, ast.decl_end(decl_id).0),
                        name: range(f.name.name_pos.0, ast.ident_end(f.name).0),
                    },
                    doc: f.doc,
                    node: DeclNode::Func(f),
                });
            }
            Decl::Gen(g) => {
                // The GenDecl's own doc documents a spec only when it is the
                // sole spec — `var ( … )` groups document each spec directly.
                let group_doc = (g.specs.len() == 1).then_some(g.doc).flatten();

                // Const groups: a spec with no values inherits the previous
                // value-bearing spec's type and expressions; iota is the
                // spec's index within the group.
                let mut inherited_ty: Option<ExprId> = None;
                let mut inherited_values: Option<List<ExprId>> = None;

                for (spec_index, &spec_id) in ast.list(g.specs).iter().enumerate() {
                    match ast.spec(spec_id) {
                        Spec::Type(t) => {
                            let name = ast.str(t.name.name);
                            if name == "_" {
                                continue;
                            }
                            out.push(WalkedDecl {
                                key: key(DefKind::Type, Arc::from(""), Arc::from(name)),
                                ranges: DeclRanges {
                                    full: range(ast.spec_pos(spec_id).0, ast.spec_end(spec_id).0),
                                    name: range(t.name.name_pos.0, ast.ident_end(t.name).0),
                                },
                                doc: t.doc.or(group_doc),
                                node: DeclNode::Type(t),
                            });
                        }
                        Spec::Value(v) => {
                            let is_const = g.tok == Token::Const;
                            let (ty, values) = if is_const {
                                if v.typ.is_some() || !v.values.is_empty() {
                                    inherited_ty = v.typ;
                                    inherited_values = (!v.values.is_empty()).then_some(v.values);
                                }
                                (inherited_ty, inherited_values)
                            } else {
                                (v.typ, None)
                            };

                            for (name_index, name) in ast.list(v.names).iter().enumerate() {
                                let text = ast.str(name.name);
                                if text == "_" {
                                    continue;
                                }
                                let ranges = DeclRanges {
                                    full: range(ast.spec_pos(spec_id).0, ast.spec_end(spec_id).0),
                                    name: range(name.name_pos.0, ast.ident_end(*name).0),
                                };
                                let doc = v.doc.or(group_doc);
                                if is_const {
                                    out.push(WalkedDecl {
                                        key: key(DefKind::Const, Arc::from(""), Arc::from(text)),
                                        ranges,
                                        doc,
                                        node: DeclNode::Const {
                                            ty,
                                            expr: values.and_then(|vs| {
                                                ast.list(vs).get(name_index).copied()
                                            }),
                                            iota: spec_index as u32,
                                        },
                                    });
                                } else {
                                    out.push(WalkedDecl {
                                        key: key(DefKind::Var, Arc::from(""), Arc::from(text)),
                                        ranges,
                                        doc,
                                        node: DeclNode::Var { spec: v },
                                    });
                                }
                            }
                        }
                        Spec::Import(_) => {}
                    }
                }
            }
            Decl::Bad(_) => {}
        }
    }
    out.into_iter()
}

/// Lowers one walked declaration into its span-free syntax.
pub(super) fn lower_decl(ast: &Ast, decl: &WalkedDecl<'_>) -> DeclSyntax {
    match &decl.node {
        DeclNode::Func(f) => DeclSyntax::Func(FuncSyntax {
            receiver: f.recv.and_then(|r| lower_receiver(ast, r)),
            type_params: type_params(ast, f.typ.type_params),
            sig: lower_signature(ast, f.typ.params, f.typ.results),
        }),
        DeclNode::Type(t) => DeclSyntax::Type(TypeSyntax {
            type_params: type_params(ast, t.type_params),
            is_alias: t.assign.is_valid(),
            rhs: t.typ.map(|e| lower_ty(ast, e)).unwrap_or(TyExpr::Invalid),
        }),
        DeclNode::Var { spec } => DeclSyntax::Var(VarSyntax {
            ty: spec.typ.map(|e| lower_ty(ast, e)),
        }),
        DeclNode::Const { ty, expr, iota } => DeclSyntax::Const(ConstSyntax {
            ty: ty.map(|e| lower_ty(ast, e)),
            expr: expr.map(|e| lower_const(ast, e)),
            iota: *iota,
        }),
    }
}

/// Extracts one walked declaration's documentation and pragma lines.
pub(super) fn doc_entry(ast: &Ast, decl: &WalkedDecl<'_>) -> DocEntry {
    let Some(group) = decl.doc else {
        return DocEntry {
            doc: None,
            pragmas: Vec::new(),
        };
    };

    let pragmas = ast
        .list(ast.comment_group(group).list)
        .iter()
        .filter_map(|comment| as_pragma(ast.str(comment.text).strip_prefix("//")?))
        .collect();
    DocEntry {
        doc: Some(comment_text(ast, group)),
        pragmas,
    }
}

/// The doc comments of the fields a type declaration's struct literal
/// declares, one per field as [`lower_fields`] lowers them (one per name, and
/// one for an embedded field), in order: the comment above the field, or else
/// the one ending its line, as `go/doc` takes it. Empty for a declaration
/// whose type is not a struct literal.
pub(super) fn field_docs(ast: &Ast, decl: &WalkedDecl<'_>) -> Vec<Option<Arc<str>>> {
    let DeclNode::Type(t) = &decl.node else {
        return Vec::new();
    };
    let Some(mut expr) = t.typ else {
        return Vec::new();
    };
    while let Expr::Paren(p) = ast.expr(expr) {
        expr = p.x;
    }
    let Expr::Struct(st) = ast.expr(expr) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &field in ast.list(ast.field_list(st.fields).list) {
        let field = ast.field(field);
        let doc = field.doc.or(field.comment).map(|g| comment_text(ast, g));
        let entries = ast.list(field.names).len().max(1);
        out.extend(std::iter::repeat_n(doc, entries));
    }
    out
}

/// A comment group's text: line comments with `//` stripped, block comments'
/// interior lines, joined with `\n`.
fn comment_text(ast: &Ast, group: CommentGroupId) -> Arc<str> {
    let mut lines = Vec::new();
    for comment in ast.list(ast.comment_group(group).list) {
        let text = ast.str(comment.text);
        if let Some(rest) = text.strip_prefix("//") {
            lines.push(rest);
        } else {
            // A block comment: strip the markers, keep the interior lines.
            let interior = text
                .strip_prefix("/*")
                .and_then(|t| t.strip_suffix("*/"))
                .unwrap_or(text);
            lines.extend(interior.lines());
        }
    }
    Arc::from(lines.join("\n"))
}

/// Whether a line comment's text (after `//`) is a `word:rest` pragma —
/// `go:embed x`, `encore:api public`, `lint:ignore`. Leading whitespace is
/// tolerated (Encore's legacy `// encore:api` spelling). Over-capturing prose
/// like `note: …` is harmless: a changed pragma list merely re-runs the
/// pragma-reading consumer.
fn as_pragma(rest: &str) -> Option<Arc<str>> {
    let trimmed = rest.trim_start();
    let (word, _) = trimmed.split_once(':')?;
    if word.is_empty()
        || !word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
    {
        return None;
    }
    Some(Arc::from(trimmed))
}

// ---------------------------------------------------------------------------
// Type expressions
// ---------------------------------------------------------------------------

/// Lowers a type expression. Total: anything unmodellable is
/// [`TyExpr::Invalid`], never a panic — the Go compiler owns rejecting it.
pub(super) fn lower_ty(ast: &Ast, expr: ExprId) -> TyExpr {
    let lower = |e: ExprId| Box::new(lower_ty(ast, e));
    match ast.expr(expr) {
        Expr::Ident(id) => TyExpr::Name(Arc::from(ast.str(id.name))),
        Expr::Selector(sel) => match ast.expr(sel.x) {
            // `pkg.Type` — the only selector form that is a type: Go has no
            // nested types.
            Expr::Ident(pkg) => TyExpr::Qualified {
                pkg: Arc::from(ast.str(pkg.name)),
                name: Arc::from(ast.str(sel.sel.name)),
            },
            _ => TyExpr::Invalid,
        },
        Expr::Star(star) => TyExpr::Pointer(lower(star.x)),
        Expr::Array(arr) => match arr.len {
            None => TyExpr::Slice(lower(arr.elt)),
            Some(len) => TyExpr::Array {
                len: Box::new(lower_const(ast, len)),
                elem: lower(arr.elt),
            },
        },
        Expr::Map(map) => TyExpr::Map {
            key: lower(map.key),
            value: lower(map.value),
        },
        Expr::Chan(ch) => TyExpr::Chan(lower(ch.value)),
        Expr::Func(f) => TyExpr::Func(Box::new(lower_signature(ast, f.params, f.results))),
        Expr::Struct(st) => TyExpr::Struct(lower_fields(ast, st.fields)),
        Expr::Interface(iface) => TyExpr::Interface(Box::new(lower_interface(ast, iface.methods))),
        Expr::Index(ix) => TyExpr::Instantiate {
            base: lower(ix.x),
            args: vec![lower_ty(ast, ix.index)],
        },
        Expr::IndexList(ix) => TyExpr::Instantiate {
            base: lower(ix.x),
            args: ast
                .list(ix.indices)
                .iter()
                .map(|&e| lower_ty(ast, e))
                .collect(),
        },
        Expr::Paren(p) => lower_ty(ast, p.x),
        // `...T` appears only in parameter lists, where the signature lowering
        // unwraps it; anywhere else it is not a type.
        Expr::Ellipsis(e) => match e.elt {
            Some(elt) => TyExpr::Slice(lower(elt)),
            None => TyExpr::Invalid,
        },
        _ => TyExpr::Invalid,
    }
}

/// Lowers a struct field list, flattening multi-name fields.
fn lower_fields(ast: &Ast, fields: FieldListId) -> Vec<FieldSyntax> {
    let mut out = Vec::new();
    for &field in ast.list(ast.field_list(fields).list) {
        let field = ast.field(field);
        let ty = field
            .typ
            .map(|e| lower_ty(ast, e))
            .unwrap_or(TyExpr::Invalid);
        // A tag is a string literal, raw or interpreted: `"json:\"name\""` is
        // the same tag as `` `json:"name"` ``.
        let tag = field
            .tag
            .and_then(|lit| encore_goparser::strconv::unquote(ast.str(lit.value)))
            .map(Arc::from);
        let names = ast.list(field.names);
        if names.is_empty() {
            // Embedded: promoted under its type's name, resolved later.
            out.push(FieldSyntax {
                name: None,
                ty,
                tag,
            });
        } else {
            for name in names {
                out.push(FieldSyntax {
                    name: Some(Arc::from(ast.str(name.name))),
                    ty: ty.clone(),
                    tag: tag.clone(),
                });
            }
        }
    }
    out
}

/// Lowers an interface body: named methods and embedded types. Constraint
/// unions become [`TyExpr::Invalid`] embeds — only interface satisfaction
/// would read them, and this crate does not do that.
fn lower_interface(ast: &Ast, methods: FieldListId) -> InterfaceSyntax {
    let mut out = InterfaceSyntax {
        methods: Vec::new(),
        embeds: Vec::new(),
    };
    for &field in ast.list(ast.field_list(methods).list) {
        let field = ast.field(field);
        match (ast.list(field.names), field.typ.map(|t| (t, ast.expr(t)))) {
            // A named method: `Get(ctx) error`.
            ([name], Some((_, Expr::Func(f)))) => out.methods.push((
                Arc::from(ast.str(name.name)),
                lower_signature(ast, f.params, f.results),
            )),
            // An embedded interface (or a constraint union, which lowers to
            // Invalid inside `lower_ty`).
            ([], Some((ty, _))) => out.embeds.push(lower_ty(ast, ty)),
            _ => {}
        }
    }
    out
}

/// Lowers a signature, flattening multi-name parameter groups so each entry
/// is one name (or one anonymous slot).
fn lower_signature(
    ast: &Ast,
    params: Option<FieldListId>,
    results: Option<FieldListId>,
) -> SignatureSyntax {
    let mut variadic = false;
    let lower_group = |list: Option<FieldListId>, variadic: Option<&mut bool>| {
        let mut out = Vec::new();
        let Some(list) = list else { return out };
        let mut variadic = variadic;
        for &field in ast.list(ast.field_list(list).list) {
            let field = ast.field(field);
            let ty = match field.typ.map(|t| (t, ast.expr(t))) {
                Some((_, Expr::Ellipsis(e))) => {
                    if let Some(v) = variadic.as_deref_mut() {
                        *v = true;
                    }
                    e.elt.map(|e| lower_ty(ast, e)).unwrap_or(TyExpr::Invalid)
                }
                Some((ty, _)) => lower_ty(ast, ty),
                None => TyExpr::Invalid,
            };
            let names = ast.list(field.names);
            if names.is_empty() {
                out.push(ParamSyntax { name: None, ty });
            } else {
                for name in names {
                    out.push(ParamSyntax {
                        name: Some(Arc::from(ast.str(name.name))),
                        ty: ty.clone(),
                    });
                }
            }
        }
        out
    };

    let params = lower_group(params, Some(&mut variadic));
    let results = lower_group(results, None);
    SignatureSyntax {
        params,
        results,
        variadic,
    }
}

/// The declared type parameters of a function or type declaration.
fn type_params(ast: &Ast, list: Option<FieldListId>) -> Vec<TypeParamSyntax> {
    let Some(list) = list else {
        return Vec::new();
    };
    ast.list(ast.field_list(list).list)
        .iter()
        .flat_map(|&field| ast.list(ast.field(field).names))
        .map(|name| TypeParamSyntax {
            name: Arc::from(ast.str(name.name)),
        })
        .collect()
}

/// The receiver of a method declaration, lowered.
fn lower_receiver(ast: &Ast, recv: FieldListId) -> Option<ReceiverSyntax> {
    let field = ast.field(*ast.list(ast.field_list(recv).list).first()?);
    let name = ast
        .list(field.names)
        .first()
        .map(|id| ast.str(id.name))
        .filter(|name| *name != "_")
        .map(Arc::from);
    let (type_name, pointer, type_params) = receiver_type(ast, field.typ?)?;
    Some(ReceiverSyntax {
        name,
        type_name,
        pointer,
        type_params,
    })
}

/// The receiver *type name* of a method, for its [`DefKey`]. `None` when the
/// receiver's type is not reducible to a name (broken source).
fn receiver_of(ast: &Ast, f: &FuncDecl) -> Option<Arc<str>> {
    let field = ast.field(*ast.list(ast.field_list(f.recv?).list).first()?);
    receiver_type(ast, field.typ?).map(|(name, _, _)| name)
}

/// Reduces a receiver type expression to `(type name, pointer, type params)`:
/// `*List[T]` → (`List`, true, `[T]`). Bounded, so broken source cannot
/// recurse forever.
fn receiver_type(ast: &Ast, mut expr: ExprId) -> Option<(Arc<str>, bool, Vec<Arc<str>>)> {
    let mut pointer = false;
    let mut params = Vec::new();
    for _ in 0..10 {
        match ast.expr(expr) {
            Expr::Ident(id) => return Some((Arc::from(ast.str(id.name)), pointer, params)),
            Expr::Star(star) => {
                pointer = true;
                expr = star.x;
            }
            Expr::Paren(p) => expr = p.x,
            Expr::Index(ix) => {
                if let Expr::Ident(id) = ast.expr(ix.index) {
                    params.push(Arc::from(ast.str(id.name)));
                }
                expr = ix.x;
            }
            Expr::IndexList(ix) => {
                for &index in ast.list(ix.indices) {
                    if let Expr::Ident(id) = ast.expr(index) {
                        params.push(Arc::from(ast.str(id.name)));
                    }
                }
                expr = ix.x;
            }
            _ => return None,
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Constant expressions
// ---------------------------------------------------------------------------

/// Lowers a constant expression. Total: anything evaluation will never
/// handle is [`ConstExpr::Unknown`], preserved so equality still sees edits.
pub(super) fn lower_const(ast: &Ast, expr: ExprId) -> ConstExpr {
    let lower = |e: ExprId| Box::new(lower_const(ast, e));
    match ast.expr(expr) {
        Expr::BasicLit(lit) => {
            let kind = match lit.kind {
                Token::Int => LitKind::Int,
                Token::Float => LitKind::Float,
                Token::Imag => LitKind::Imag,
                Token::Char => LitKind::Rune,
                Token::String => LitKind::String,
                _ => return ConstExpr::Unknown,
            };
            ConstExpr::Lit {
                kind,
                text: Arc::from(ast.str(lit.value)),
            }
        }
        Expr::Ident(id) => ConstExpr::Name(Arc::from(ast.str(id.name))),
        Expr::Selector(sel) => match ast.expr(sel.x) {
            Expr::Ident(pkg) => ConstExpr::Qualified {
                pkg: Arc::from(ast.str(pkg.name)),
                name: Arc::from(ast.str(sel.sel.name)),
            },
            _ => ConstExpr::Unknown,
        },
        Expr::Unary(u) => ConstExpr::Unary {
            op: Arc::from(u.op.as_str()),
            expr: lower(u.x),
        },
        Expr::Binary(b) => ConstExpr::Binary {
            op: Arc::from(b.op.as_str()),
            lhs: lower(b.x),
            rhs: lower(b.y),
        },
        Expr::Call(call) => ConstExpr::Call {
            fun: lower(call.fun),
            args: ast
                .list(call.args)
                .iter()
                .map(|&a| lower_const(ast, a))
                .collect(),
        },
        Expr::Paren(p) => lower_const(ast, p.x),
        _ => ConstExpr::Unknown,
    }
}

/// A file-local byte range from parser positions (base is always 1).
fn range(start: i32, end: i32) -> Range {
    Range::new((start - 1).max(0) as u32, (end - 1).max(0) as u32)
}
