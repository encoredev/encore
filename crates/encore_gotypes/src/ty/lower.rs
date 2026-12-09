//! Lowering declarations and type expressions into [`Ty`]s.
//!
//! Everything here reads only a [`Def`]'s span-free `syntax` (plus name
//! resolution through the declaring file's scope), which is what makes the
//! type layer immune to body, whitespace and comment edits.

use std::sync::Arc;

use crate::defs::Def;
use crate::file::GoFile;
use crate::items::{DeclSyntax, DefKind, SignatureSyntax, TyExpr};
use crate::names::{Resolution, file_scope, resolve_name, resolve_qualified};
use crate::pkg::Package;

use super::{Basic, Field, IfaceMethod, Interface, Invalid, Signature, Ty, TyKind};

/// The type of a declaration.
///
/// - a type declaration → its [`TyKind::Named`] identity (contents live
///   behind [`underlying`]);
/// - a func/method → its [`TyKind::Signature`];
/// - a var/const → its *declared* type, or
///   [`Invalid::NoDeclaredType`] — expression inference is out of scope.
#[salsa::tracked]
pub fn def_type<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> Ty<'db> {
    match &**def.syntax(db) {
        DeclSyntax::Type(_) => Ty::new(
            db,
            TyKind::Named {
                def,
                args: Vec::new(),
            },
        ),
        DeclSyntax::Func(f) => {
            let mut params: Vec<Arc<str>> = f
                .receiver
                .iter()
                .flat_map(|r| r.type_params.iter().cloned())
                .collect();
            params.extend(f.type_params.iter().map(|p| p.name.clone()));
            lower_signature(db, TyCtx::of(db, def), &params, &f.sig)
        }
        DeclSyntax::Var(v) => match &v.ty {
            Some(ty) => lower_type_expr(db, def, &[], ty),
            None => Ty::new(db, TyKind::Invalid(Invalid::NoDeclaredType)),
        },
        DeclSyntax::Const(c) => match &c.ty {
            Some(ty) => lower_type_expr(db, def, &[], ty),
            None => Ty::new(db, TyKind::Invalid(Invalid::NoDeclaredType)),
        },
    }
}

/// The underlying type of `ty`, per Go's rule: follow defined types (and
/// aliases) until an unnamed type. Always terminates on legal Go; the
/// illegal cycles (`type A B; type B A`) fall back to [`Invalid::Cyclic`].
#[salsa::tracked(cycle_result = underlying_cycle)]
pub fn underlying<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Ty<'db> {
    let TyKind::Named { def, args } = ty.kind(db) else {
        return ty;
    };
    let DeclSyntax::Type(t) = &**def.syntax(db) else {
        // A Named wrapping a non-type def is already an error value's shape.
        return Ty::new(db, TyKind::Invalid(Invalid::Unresolved));
    };

    let params: Vec<Arc<str>> = t.type_params.iter().map(|p| p.name.clone()).collect();
    let rhs = lower_type_expr(db, def, &params, &t.rhs);
    let rhs = substitute(db, rhs, &args);
    match rhs.kind(db) {
        TyKind::Named { .. } => underlying(db, rhs),
        _ => rhs,
    }
}

fn underlying_cycle<'db>(db: &'db dyn salsa::Database, _id: salsa::Id, _ty: Ty<'db>) -> Ty<'db> {
    Ty::new(db, TyKind::Invalid(Invalid::Cyclic))
}

/// Substitutes type arguments for [`TyKind::Param`] references, recursively.
/// A missing argument leaves the parameter in place (partial application —
/// robustness under the user's type errors beats refusing).
pub fn substitute<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>, args: &[Ty<'db>]) -> Ty<'db> {
    if args.is_empty() {
        return ty;
    }
    let data = match ty.kind(db) {
        TyKind::Param { index, .. } => match args.get(index as usize) {
            Some(&arg) => return arg,
            None => return ty,
        },
        TyKind::Named { def, args: nested } => TyKind::Named {
            def,
            args: nested.iter().map(|&a| substitute(db, a, args)).collect(),
        },
        TyKind::Pointer(elem) => TyKind::Pointer(substitute(db, elem, args)),
        TyKind::Slice(elem) => TyKind::Slice(substitute(db, elem, args)),
        TyKind::Array { len, elem } => TyKind::Array {
            len,
            elem: substitute(db, elem, args),
        },
        TyKind::Map { key, value } => TyKind::Map {
            key: substitute(db, key, args),
            value: substitute(db, value, args),
        },
        TyKind::Chan(elem) => TyKind::Chan(substitute(db, elem, args)),
        TyKind::Signature(sig) => TyKind::Signature(substitute_signature(db, &sig, args)),
        TyKind::Struct(fields) => TyKind::Struct(
            fields
                .iter()
                .map(|f| Field {
                    name: f.name.clone(),
                    ty: substitute(db, f.ty, args),
                    tag: f.tag.clone(),
                    embedded: f.embedded,
                })
                .collect(),
        ),
        TyKind::Interface(iface) => TyKind::Interface(Interface {
            methods: iface
                .methods
                .iter()
                .map(|m| IfaceMethod {
                    name: m.name.clone(),
                    sig: substitute_signature(db, &m.sig, args),
                })
                .collect(),
            embeds: iface
                .embeds
                .iter()
                .map(|&e| substitute(db, e, args))
                .collect(),
        }),
        TyKind::Basic(_) | TyKind::Invalid(_) => return ty,
        #[allow(unreachable_patterns)]
        _ => return ty,
    };
    Ty::new(db, data)
}

fn substitute_signature<'db>(
    db: &'db dyn salsa::Database,
    sig: &Signature<'db>,
    args: &[Ty<'db>],
) -> Signature<'db> {
    Signature {
        params: sig
            .params
            .iter()
            .map(|&p| substitute(db, p, args))
            .collect(),
        results: sig
            .results
            .iter()
            .map(|&r| substitute(db, r, args))
            .collect(),
        variadic: sig.variadic,
    }
}

/// The resolution context a type expression is lowered in: which package
/// and file it was written in — what makes bare and qualified names mean
/// something — plus the `iota` in effect (relevant only inside a const
/// group, 0 elsewhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TyCtx<'db> {
    pub pkg: Package<'db>,
    pub file: GoFile<'db>,
    pub iota: u32,
}

impl<'db> TyCtx<'db> {
    /// The context of a declaration.
    pub fn of(db: &'db dyn salsa::Database, def: Def<'db>) -> Self {
        TyCtx {
            pkg: def.package(db),
            file: def.file(db),
            iota: match &**def.syntax(db) {
                DeclSyntax::Const(c) => c.iota,
                _ => 0,
            },
        }
    }
}

/// Lowers a span-free type expression in the context of the declaration it
/// was written in. See [`lower_type_expr_in`].
pub fn lower_type_expr<'db>(
    db: &'db dyn salsa::Database,
    def: Def<'db>,
    type_params: &[Arc<str>],
    expr: &TyExpr,
) -> Ty<'db> {
    lower_type_expr_in(db, TyCtx::of(db, def), type_params, expr)
}

/// Lowers a span-free type expression in an explicit context: bare names
/// resolve through the context file's scope, `type_params` (outermost first)
/// shadow everything else. The entry point for consumers lowering type
/// syntax they extracted themselves (an explicit type argument, a config
/// field's type).
pub fn lower_type_expr_in<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    type_params: &[Arc<str>],
    expr: &TyExpr,
) -> Ty<'db> {
    let data = match expr {
        TyExpr::Name(name) => return lower_name(db, ctx, type_params, name),
        TyExpr::Qualified { pkg, name } => return lower_qualified(db, ctx, pkg, name),
        TyExpr::Pointer(elem) => TyKind::Pointer(lower_type_expr_in(db, ctx, type_params, elem)),
        TyExpr::Slice(elem) => TyKind::Slice(lower_type_expr_in(db, ctx, type_params, elem)),
        TyExpr::Array { len, elem } => TyKind::Array {
            len: crate::consts::eval_array_len_in(db, ctx, len),
            elem: lower_type_expr_in(db, ctx, type_params, elem),
        },
        TyExpr::Map { key, value } => TyKind::Map {
            key: lower_type_expr_in(db, ctx, type_params, key),
            value: lower_type_expr_in(db, ctx, type_params, value),
        },
        TyExpr::Chan(elem) => TyKind::Chan(lower_type_expr_in(db, ctx, type_params, elem)),
        TyExpr::Func(sig) => return lower_signature(db, ctx, type_params, sig),
        TyExpr::Struct(fields) => TyKind::Struct(
            fields
                .iter()
                .map(|f| {
                    let ty = lower_type_expr_in(db, ctx, type_params, &f.ty);
                    let (name, embedded) = match &f.name {
                        Some(name) => (name.clone(), false),
                        // The promoted name of an embedded field is its
                        // type's name, pointer stripped.
                        None => (embedded_name(db, ty).unwrap_or_else(|| Arc::from("")), true),
                    };
                    Field {
                        name,
                        ty,
                        tag: f.tag.clone(),
                        embedded,
                    }
                })
                .collect(),
        ),
        TyExpr::Interface(iface) => TyKind::Interface(Interface {
            methods: iface
                .methods
                .iter()
                .map(|(name, sig)| IfaceMethod {
                    name: name.clone(),
                    sig: lower_signature_data(db, ctx, type_params, sig),
                })
                .collect(),
            embeds: iface
                .embeds
                .iter()
                .map(|e| lower_type_expr_in(db, ctx, type_params, e))
                .collect(),
        }),
        TyExpr::Instantiate { base, args } => {
            let base = lower_type_expr_in(db, ctx, type_params, base);
            let args: Vec<Ty<'db>> = args
                .iter()
                .map(|a| lower_type_expr_in(db, ctx, type_params, a))
                .collect();
            match base.kind(db) {
                TyKind::Named { def, args: prior } if prior.is_empty() => {
                    TyKind::Named { def, args }
                }
                _ => TyKind::Invalid(Invalid::Unmodelled),
            }
        }
        TyExpr::Invalid => TyKind::Invalid(Invalid::Unmodelled),
    };
    Ty::new(db, data)
}

/// A bare name in type position: a type parameter, a predeclared type, or a
/// declaration visible in the file's scope.
fn lower_name<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    type_params: &[Arc<str>],
    name: &str,
) -> Ty<'db> {
    // Type parameters shadow everything, innermost (last) first.
    if let Some(index) = type_params.iter().rposition(|p| &**p == name) {
        return Ty::new(
            db,
            TyKind::Param {
                index: index as u32,
                name: Arc::from(name),
            },
        );
    }

    let pkg = ctx.pkg;
    let ws = pkg.ws(db);
    let scope = file_scope(db, ws, pkg, ctx.file);
    match resolve_name(db, ws, pkg, scope, name) {
        Resolution::Def(target) if target.key(db).kind == DefKind::Type => Ty::new(
            db,
            TyKind::Named {
                def: target,
                args: Vec::new(),
            },
        ),
        Resolution::Universe => match Basic::from_name(name) {
            Some(basic) => Ty::new(db, TyKind::Basic(basic)),
            None => Ty::new(db, TyKind::Invalid(Invalid::Unresolved)),
        },
        // A package-scope name that is not a type, an import's name, or
        // nothing at all: not a type.
        _ => Ty::new(db, TyKind::Invalid(Invalid::Unresolved)),
    }
}

/// A qualified name in type position: `pkg.Type`.
fn lower_qualified<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    qualifier: &str,
    name: &str,
) -> Ty<'db> {
    let pkg = ctx.pkg;
    let ws = pkg.ws(db);
    let scope = file_scope(db, ws, pkg, ctx.file);
    match resolve_qualified(db, ws, pkg, scope, qualifier, name) {
        Resolution::Def(target) if target.key(db).kind == DefKind::Type => Ty::new(
            db,
            TyKind::Named {
                def: target,
                args: Vec::new(),
            },
        ),
        _ => Ty::new(db, TyKind::Invalid(Invalid::Unresolved)),
    }
}

fn lower_signature<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    type_params: &[Arc<str>],
    sig: &SignatureSyntax,
) -> Ty<'db> {
    let data = TyKind::Signature(lower_signature_data(db, ctx, type_params, sig));
    Ty::new(db, data)
}

fn lower_signature_data<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    type_params: &[Arc<str>],
    sig: &SignatureSyntax,
) -> Signature<'db> {
    Signature {
        params: sig
            .params
            .iter()
            .map(|p| lower_type_expr_in(db, ctx, type_params, &p.ty))
            .collect(),
        results: sig
            .results
            .iter()
            .map(|r| lower_type_expr_in(db, ctx, type_params, &r.ty))
            .collect(),
        variadic: sig.variadic,
    }
}

/// The promoted name of an embedded field: its type's name, pointer
/// stripped. `None` when the embedded type has no name to promote under
/// (broken source).
fn embedded_name<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Option<Arc<str>> {
    match ty.kind(db) {
        TyKind::Named { def, .. } => Some(def.key(db).name.clone()),
        TyKind::Pointer(elem) => embedded_name(db, elem),
        TyKind::Basic(basic) => {
            // `type T struct { error }` promotes under "error", etc.
            Some(Arc::from(format!("{basic:?}").to_lowercase()))
        }
        _ => None,
    }
}
