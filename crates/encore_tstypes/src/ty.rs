//! The type layer: what a declared type *means* once names resolve.
//!
//! [`Ty`] is interned, so a type is a `Copy` id, equality is identity, and
//! substitution memoizes — the same hash-consing as `encore_gotypes::ty`.
//!
//! # Named types carry identity, not contents
//!
//! [`TyKind::Named`] holds a [`Def`] and its type arguments — never the
//! definition's body. Expansion is a separate step ([`underlying`] one
//! level, [`concrete`] to a structural fixpoint), which is what makes
//! recursive types terminate without cycle machinery, and what lets a
//! consumer recognize special types *by their def's module path* before
//! ever expanding them — Encore's `Header<...>`/`MinLen<...>` markers whose
//! wire meaning differs from their declared shape (the `option.Option` rule
//! from the Go migration).
//!
//! # In-band failure, never an error
//!
//! An unmodellable or unresolvable type is [`TyKind::Invalid`] or
//! [`TyKind::Unresolved`] — a value — so one bad field discards nothing.
//! The consumer decides whether it matters.

use std::sync::Arc;

use crate::file::TsModule;
use crate::input::TsWorkspace;
use crate::items::{
    DeclKind, EnumValue, FieldName, Keyword, Lit, MappedModifier, ObjectShape, RefName, TypeExpr,
};
use crate::names::{Def, Resolution, is_imported, resolve_type_name};

/// A TypeScript type, interned: a `Copy` handle whose equality is identity.
#[salsa::interned(debug)]
pub struct Ty<'db> {
    /// Returned by value: an interned field carrying the `'db` lifetime has
    /// no by-reference getter (the backing storage is lifetime-erased).
    pub kind: TyKind<'db>,
}

/// The shape of a [`Ty`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub enum TyKind<'db> {
    /// A predeclared/builtin type.
    Basic(Basic),
    /// A literal type: `"foo"`, `42`, `true`.
    Literal(Lit),
    /// `T[]` / `Array<T>`.
    Array(Ty<'db>),
    /// `[A, B?]`.
    Tuple(Vec<TyTupleElem<'db>>),
    /// An anonymous object type.
    Object(ObjectTy<'db>),
    /// `A | B`, flattened.
    Union(Vec<Ty<'db>>),
    /// `A & B`, unexpanded. Kept lazy so marker components keep their
    /// [`Named`](TyKind::Named) identity; [`concrete`] merges object parts.
    Intersection(Vec<Ty<'db>>),
    /// A declared type (interface / alias / enum / class): its [`Def`] plus
    /// type arguments. Identity, never contents — see the module docs.
    Named { def: Def<'db>, args: Vec<Ty<'db>> },
    /// A reference to the enclosing declaration's type parameter.
    Param { index: u32, name: Arc<str> },
    /// `check extends extends ? then : otherwise`, not yet decided: its check
    /// or extends type depends on a type parameter. Substitution decides it
    /// (distributing over a union when `check` is a bare parameter, as
    /// TypeScript does), and [`concrete`] reports one it cannot decide.
    Conditional {
        check: Ty<'db>,
        extends: Ty<'db>,
        then: Ty<'db>,
        otherwise: Ty<'db>,
    },
    /// A type operator not yet applied — `keyof T`, `T[K]`, a mapped type,
    /// `Omit<T, K>`, a conditional type that infers — kept as written, with
    /// what the type parameters it names stand for: a closure.
    ///
    /// One waits for a type parameter, when what it operates on is up to
    /// it: substitution binds the parameter, and [`concrete`] leaves one
    /// that nothing bound as it is. The other is a member's type, which is
    /// not looked into until asked for, as a named type is not: that is what
    /// lets a type refer to itself through an operator
    /// (`children: Partial<Node>[]`). [`concrete`] applies the operator.
    Deferred {
        module: TsModule<'db>,
        expr: Arc<TypeExpr>,
        env: Vec<Binding<'db>>,
    },
    /// `infer U`, within the `extends` of a conditional type being matched.
    Infer(Arc<str>),
    /// A function/constructor type. Opaque.
    Function,
    /// A name that resolves to nothing in the workspace. The consumer
    /// decides what it means. Carries resolved type arguments.
    Unresolved {
        name: Arc<str>,
        args: Vec<Ty<'db>>,
        /// Whether an import binds the name: then it is a type of a module
        /// this layer cannot see (an installed package's). Otherwise nothing
        /// in the module declares it: a global (lib.dom / lib.es), or a name
        /// that does not exist.
        imported: bool,
    },
    /// A type this layer cannot model — a value, not an error.
    Invalid(Invalid),
}

/// A type parameter's name and what it stands for, in the environment of a
/// type whose evaluation waits ([`TyKind::Deferred`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct Binding<'db> {
    pub name: Arc<str>,
    pub typ: Ty<'db>,
}

/// The builtin scalar types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::Update)]
pub enum Basic {
    Any,
    String,
    Boolean,
    Number,
    Object,
    BigInt,
    Date,
    Symbol,
    Undefined,
    Null,
    Void,
    Unknown,
    Never,
}

/// Why a type is invalid.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub enum Invalid {
    /// Expansion revisited itself (an illegal alias cycle).
    Cyclic,
    /// A construct this layer does not evaluate.
    Unsupported(Arc<str>),
}

/// One element of a tuple type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct TyTupleElem<'db> {
    pub typ: Ty<'db>,
    pub optional: bool,
}

/// A resolved object type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update, Default)]
pub struct ObjectTy<'db> {
    pub fields: Vec<TyField<'db>>,
    /// At most one index signature is modelled: `[key: K]: V`.
    pub index: Option<(Ty<'db>, Ty<'db>)>,
}

/// One field of an object type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct TyField<'db> {
    pub name: Arc<str>,
    pub optional: bool,
    pub typ: Ty<'db>,
    pub doc: Option<Arc<str>>,
    pub sensitive: bool,
}

fn ty<'db>(db: &'db dyn salsa::Database, kind: TyKind<'db>) -> Ty<'db> {
    Ty::new(db, kind)
}

fn invalid<'db>(db: &'db dyn salsa::Database, why: &str) -> Ty<'db> {
    ty(db, TyKind::Invalid(Invalid::Unsupported(Arc::from(why))))
}

/// The parameter environment for resolving a type expression: the enclosing
/// declaration's type parameters (by position), plus any locally-bound
/// parameters (mapped type keys).
#[derive(Debug, Clone, Default)]
pub struct Env<'db> {
    bindings: Vec<(Arc<str>, Ty<'db>)>,
    /// Whether a type operator is left unapplied ([`TyKind::Deferred`]):
    /// within an object type's members.
    lazy: bool,
}

impl<'db> Env<'db> {
    pub fn of_params(db: &'db dyn salsa::Database, names: &[Arc<str>]) -> Self {
        Env {
            bindings: names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    (
                        name.clone(),
                        ty(
                            db,
                            TyKind::Param {
                                index: i as u32,
                                name: name.clone(),
                            },
                        ),
                    )
                })
                .collect(),
            lazy: false,
        }
    }

    /// The environment of an object type's members, whose operators wait
    /// to be asked for.
    fn lazily(&self) -> Self {
        Env {
            bindings: self.bindings.clone(),
            lazy: true,
        }
    }

    fn lookup(&self, name: &str) -> Option<Ty<'db>> {
        self.bindings
            .iter()
            .rev()
            .find(|(n, _)| **n == *name)
            .map(|(_, t)| *t)
    }

    fn bound(&self, name: Arc<str>, t: Ty<'db>) -> Self {
        let mut next = self.clone();
        next.bindings.push((name, t));
        next
    }

    /// `expr`, to be evaluated later ([`TyKind::Deferred`]), with the
    /// bindings of the parameters it names.
    fn defer(
        &self,
        db: &'db dyn salsa::Database,
        module: TsModule<'db>,
        expr: &TypeExpr,
    ) -> Ty<'db> {
        let mut env: Vec<Binding<'db>> = Vec::new();
        // The innermost binding of a name is the one in scope.
        for (name, typ) in self.bindings.iter().rev() {
            if env.iter().all(|b| b.name != *name) && mentions(expr, name) {
                env.push(Binding {
                    name: name.clone(),
                    typ: *typ,
                });
            }
        }
        env.reverse();
        ty(
            db,
            TyKind::Deferred {
                module,
                expr: Arc::new(expr.clone()),
                env,
            },
        )
    }

    /// The name of the type parameter `expr` is, if it is one by itself:
    /// what a conditional or a mapped type distributes a union over.
    fn bare_param<'e>(&self, expr: &'e TypeExpr) -> Option<&'e Arc<str>> {
        match expr {
            TypeExpr::Ref { name, args }
                if name.qualifiers.is_empty()
                    && args.is_empty()
                    && self.lookup(&name.name).is_some() =>
            {
                Some(&name.name)
            }
            _ => None,
        }
    }
}

/// Resolves a type expression in a module. The entry point consumers use for
/// ad-hoc annotations (an endpoint handler's parameter type); declarations
/// go through [`type_of_def`].
pub fn resolve_type_expr<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    expr: &TypeExpr,
    env: &Env<'db>,
) -> Ty<'db> {
    match expr {
        TypeExpr::Keyword(kw) => ty(db, TyKind::Basic(basic_of(*kw))),
        TypeExpr::Lit(lit) => ty(db, TyKind::Literal(lit.clone())),
        TypeExpr::Array(elem) => {
            let elem = resolve_type_expr(db, ws, module, elem, env);
            ty(db, TyKind::Array(elem))
        }
        TypeExpr::Tuple(elems) => {
            let elems = elems
                .iter()
                .map(|el| {
                    let typ = resolve_type_expr(db, ws, module, &el.typ, env);
                    if el.rest {
                        // `...T[]`: any number of T, none required.
                        let elem = match typ.kind(db) {
                            TyKind::Array(e) => e,
                            _ => typ,
                        };
                        TyTupleElem {
                            typ: elem,
                            optional: true,
                        }
                    } else {
                        TyTupleElem {
                            typ,
                            optional: el.optional,
                        }
                    }
                })
                .collect();
            ty(db, TyKind::Tuple(elems))
        }
        TypeExpr::Object(shape) => {
            let obj = resolve_object(db, ws, module, shape, env);
            ty(db, TyKind::Object(obj))
        }
        TypeExpr::Union(parts) => {
            let mut tys = Vec::with_capacity(parts.len());
            for part in parts {
                let t = resolve_type_expr(db, ws, module, part, env);
                flatten_union(db, t, &mut tys);
            }
            tys.dedup();
            if tys.len() == 1 {
                tys[0]
            } else {
                ty(db, TyKind::Union(tys))
            }
        }
        TypeExpr::Intersection(parts) => {
            // `A & (B & C)` is `A & B & C`.
            let mut tys: Vec<Ty> = Vec::with_capacity(parts.len());
            for part in parts {
                let t = resolve_type_expr(db, ws, module, part, env);
                match t.kind(db) {
                    TyKind::Intersection(inner) => tys.extend(inner),
                    _ => tys.push(t),
                }
            }
            ty(db, TyKind::Intersection(tys))
        }
        TypeExpr::Ref { name, args } => {
            // The enclosing declaration's type parameters shadow the module
            // scope, but only for unqualified names.
            if name.qualifiers.is_empty()
                && args.is_empty()
                && let Some(bound) = env.lookup(&name.name)
            {
                return bound;
            }

            let args: Vec<Ty> = args
                .iter()
                .map(|a| resolve_type_expr(db, ws, module, a, env))
                .collect();

            match resolve_type_name(db, ws, module, name.clone()) {
                Resolution::Def(def) => {
                    if def
                        .decl(db)
                        .is_some_and(|d| crate::names::is_type_decl(&d.kind))
                    {
                        let args = with_defaults(db, ws, def, args);
                        ty(db, TyKind::Named { def, args })
                    } else {
                        invalid(db, "reference to a value in type position")
                    }
                }
                Resolution::Module(_) => invalid(db, "module used in type position"),
                Resolution::Unresolved => {
                    // `Color.Red`: an enum member is the literal it holds.
                    if let ([.., owner], true) = (name.qualifiers.as_slice(), args.is_empty()) {
                        let owner = RefName {
                            qualifiers: name.qualifiers[..name.qualifiers.len() - 1].to_vec(),
                            name: owner.clone(),
                        };
                        if let Resolution::Def(def) = resolve_type_name(db, ws, module, owner) {
                            return enum_member(db, ws, def, &name.name).unwrap_or_else(|| {
                                invalid(db, "qualified name that is not an enum member")
                            });
                        }
                    }
                    let unqualified = name.qualifiers.is_empty();
                    // A utility type waits: in a member, to be asked for;
                    // over a type parameter, for it.
                    if unqualified
                        && is_utility(&name.name, args.len())
                        && (env.lazy || utility_waits(db, ws, &name.name, &args))
                    {
                        return env.defer(db, module, expr);
                    }
                    let head = name.qualifiers.first().unwrap_or(&name.name);
                    let imported = is_imported(db, module, head);
                    builtin(db, ws, &name.name, &args, unqualified, imported)
                }
            }
        }
        TypeExpr::Keyof(_) | TypeExpr::IndexedAccess { .. } | TypeExpr::Mapped { .. }
            if env.lazy =>
        {
            env.defer(db, module, expr)
        }
        TypeExpr::Keyof(operand) => {
            let operand = resolve_type_expr(db, ws, module, operand, env);
            if open_shape(db, ws, operand) {
                return env.defer(db, module, expr);
            }
            keyof(db, ws, operand)
        }
        TypeExpr::IndexedAccess { obj, index } => {
            let obj = resolve_type_expr(db, ws, module, obj, env);
            let index = resolve_type_expr(db, ws, module, index, env);
            if open_shape(db, ws, obj) || open_shape(db, ws, index) {
                return env.defer(db, module, expr);
            }
            indexed_access(db, ws, obj, index)
        }
        TypeExpr::Mapped { .. } => mapped(db, ws, module, expr, env),
        TypeExpr::Typeof(name) => typeof_name(db, ws, module, name),
        TypeExpr::Conditional { check, .. } => {
            // A type parameter checked by itself distributes over the union
            // it is bound to: each member is checked on its own, with the
            // parameter standing for it, and the results are a union. (One
            // not bound yet distributes when substitution binds it.)
            if let Some(name) = env.bare_param(check) {
                let bound = resolve_type_expr(db, ws, module, check, env);
                if !has_param(db, bound)
                    && let TyKind::Union(members) = concrete(db, ws, bound).kind(db)
                {
                    let mut out = Vec::new();
                    for member in members {
                        let each = env.bound(name.clone(), member);
                        flatten_union(db, decide(db, ws, module, expr, &each), &mut out);
                    }
                    // `never` is no member of a union.
                    out.retain(|t| !matches!(t.kind(db), TyKind::Basic(Basic::Never)));
                    dedup(&mut out);
                    return union_of(db, out);
                }
            }
            decide(db, ws, module, expr, env)
        }
        // Bound, while its conditional type is matched.
        TypeExpr::Infer(name) => env
            .lookup(name)
            .unwrap_or_else(|| invalid(db, "`infer` outside a conditional type's `extends`")),
        TypeExpr::Function => ty(db, TyKind::Function),
        TypeExpr::Unsupported(what) => invalid(db, what),
    }
}

fn basic_of(kw: Keyword) -> Basic {
    match kw {
        Keyword::Any => Basic::Any,
        Keyword::String => Basic::String,
        Keyword::Boolean => Basic::Boolean,
        Keyword::Number => Basic::Number,
        Keyword::Object => Basic::Object,
        Keyword::BigInt => Basic::BigInt,
        Keyword::Symbol => Basic::Symbol,
        Keyword::Undefined => Basic::Undefined,
        Keyword::Null => Basic::Null,
        Keyword::Void => Basic::Void,
        Keyword::Unknown => Basic::Unknown,
        Keyword::Never => Basic::Never,
    }
}

fn flatten_union<'db>(db: &'db dyn salsa::Database, t: Ty<'db>, out: &mut Vec<Ty<'db>>) {
    match t.kind(db) {
        TyKind::Union(parts) => out.extend(parts),
        _ => out.push(t),
    }
}

fn resolve_object<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    shape: &ObjectShape,
    env: &Env<'db>,
) -> ObjectTy<'db> {
    // A member's type is not looked into until asked for.
    let env = &env.lazily();
    let fields = shape
        .fields
        .iter()
        .map(|f| TyField {
            name: field_name(&f.name),
            optional: f.optional,
            typ: resolve_type_expr(db, ws, module, &f.typ, env),
            doc: f.doc.clone(),
            sensitive: f.sensitive,
        })
        .collect();
    let index = shape.index_sigs.first().map(|ix| {
        (
            resolve_type_expr(db, ws, module, &ix.key, env),
            resolve_type_expr(db, ws, module, &ix.value, env),
        )
    });
    ObjectTy { fields, index }
}

fn field_name(name: &FieldName) -> Arc<str> {
    match name {
        FieldName::Ident(s) | FieldName::Str(s) | FieldName::Num(s) => s.clone(),
    }
}

/// Whether `expr` names `name`, as a type or in a `typeof`: whether it may
/// refer to a type parameter of that name. (One that a mapped type or an
/// `infer` within `expr` rebinds counts too: a binding kept for nothing.)
fn mentions(expr: &TypeExpr, name: &str) -> bool {
    let any = |parts: &[TypeExpr]| parts.iter().any(|p| mentions(p, name));
    let shape = |shape: &ObjectShape| {
        shape.fields.iter().any(|f| mentions(&f.typ, name))
            || shape
                .index_sigs
                .iter()
                .any(|ix| mentions(&ix.key, name) || mentions(&ix.value, name))
    };
    match expr {
        TypeExpr::Ref { name: r, args } => {
            (r.qualifiers.is_empty() && *r.name == *name) || any(args)
        }
        TypeExpr::Typeof(r) => *r.qualifiers.first().unwrap_or(&r.name).as_ref() == *name,
        TypeExpr::Infer(n) => **n == *name,
        TypeExpr::Union(parts) | TypeExpr::Intersection(parts) => any(parts),
        TypeExpr::Array(e) | TypeExpr::Keyof(e) => mentions(e, name),
        TypeExpr::Tuple(els) => els.iter().any(|e| mentions(&e.typ, name)),
        TypeExpr::Object(s) => shape(s),
        TypeExpr::IndexedAccess { obj, index } => mentions(obj, name) || mentions(index, name),
        TypeExpr::Mapped {
            in_expr,
            name_expr,
            value,
            ..
        } => {
            mentions(in_expr, name)
                || name_expr.as_ref().is_some_and(|e| mentions(e, name))
                || mentions(value, name)
        }
        TypeExpr::Conditional {
            check,
            extends,
            then,
            otherwise,
        } => [check, extends, then, otherwise]
            .iter()
            .any(|e| mentions(e, name)),
        TypeExpr::Keyword(_) | TypeExpr::Lit(_) | TypeExpr::Function | TypeExpr::Unsupported(_) => {
            false
        }
    }
}

/// Whether `name<…>`, with `args` arguments, is a utility type that takes
/// its arguments apart.
fn is_utility(name: &str, args: usize) -> bool {
    matches!(
        (name, args),
        ("Partial" | "Required" | "NonNullable", 1)
            | ("Record" | "Pick" | "Omit" | "Exclude" | "Extract", 2)
    )
}

/// Removes the repeated members of a union, keeping the first of each.
fn dedup<'db>(tys: &mut Vec<Ty<'db>>) {
    let mut seen = Vec::with_capacity(tys.len());
    tys.retain(|t| {
        if seen.contains(t) {
            false
        } else {
            seen.push(*t);
            true
        }
    });
}

/// Whether the shape of `t` — its members, which is what a type operator
/// looks at — is still up to a type parameter: the operator waits
/// ([`TyKind::Deferred`]). `Wrapper<T>` has a shape whatever `T` is; `T`,
/// `T & { id: string }` and `keyof T` have none yet.
fn open_shape<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, t: Ty<'db>) -> bool {
    match concrete(db, ws, t).kind(db) {
        TyKind::Param { .. }
        | TyKind::Conditional { .. }
        | TyKind::Deferred { .. }
        | TyKind::Infer(_) => true,
        TyKind::Union(parts) | TyKind::Intersection(parts) => {
            parts.iter().any(|p| open_shape(db, ws, *p))
        }
        _ => false,
    }
}

/// Whether the utility type `name<args>` waits for a type parameter: one of
/// the arguments it takes apart has no shape yet.
fn utility_waits<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    name: &str,
    args: &[Ty<'db>],
) -> bool {
    let open = |i: usize| args.get(i).is_some_and(|a| open_shape(db, ws, *a));
    match (name, args.len()) {
        ("Partial" | "Required" | "NonNullable", 1) => open(0),
        // A record's keys decide its members; its values are only held.
        ("Record", 2) => open(0),
        ("Pick" | "Omit" | "Exclude" | "Extract", 2) => open(0) || open(1),
        _ => false,
    }
}

/// The builtin table: globals with structural meaning (`Date`, `Array<T>`)
/// and the utility types this layer evaluates. Anything else stays
/// [`TyKind::Unresolved`] for the consumer to interpret.
fn builtin<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    name: &str,
    args: &[Ty<'db>],
    unqualified: bool,
    imported: bool,
) -> Ty<'db> {
    let unresolved = || {
        ty(
            db,
            TyKind::Unresolved {
                name: name.into(),
                args: args.to_vec(),
                imported,
            },
        )
    };
    if !unqualified {
        return unresolved();
    }

    match (name, args.len()) {
        ("Date", 0) => ty(db, TyKind::Basic(Basic::Date)),
        ("Array", 1) | ("ReadonlyArray", 1) => ty(db, TyKind::Array(args[0])),
        // Transparent for schemas.
        ("Promise", 1) | ("Awaited", 1) | ("Readonly", 1) => args[0],
        ("Record", 2) => record(db, ws, args[0], args[1]),
        ("Partial", 1) => modify_fields(db, ws, args[0], &|f| f.optional = true),
        ("Required", 1) => modify_fields(db, ws, args[0], &|f| {
            f.optional = false;
            f.typ = without_undefined(db, f.typ);
        }),
        ("NonNullable", 1) => non_nullable(db, ws, args[0]),
        ("Pick", 2) => pick_omit(db, ws, args[0], args[1], true),
        ("Omit", 2) => pick_omit(db, ws, args[0], args[1], false),
        ("Exclude", 2) => exclude_extract(db, ws, args[0], args[1], true),
        ("Extract", 2) => exclude_extract(db, ws, args[0], args[1], false),
        _ => unresolved(),
    }
}

/// One key of a key type: a property's name, or every string or number.
struct Key<'db> {
    /// The property's name, for a literal key; `None` for `string` or
    /// `number`, an index signature's.
    name: Option<Arc<str>>,
    /// The key's own type: what a mapped type binds its parameter to.
    typ: Ty<'db>,
}

/// A number as a property name: `1`, not `1.0`.
fn num_key(n: f64) -> Arc<str> {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64).into()
    } else {
        format!("{n}").into()
    }
}

/// The keys the key type `t` holds, when they are literals, `string` and
/// `number` only (`symbol` is no JSON key, and dropped).
fn key_domain<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    t: Ty<'db>,
) -> Option<Vec<Key<'db>>> {
    fn collect<'db>(
        db: &'db dyn salsa::Database,
        ws: TsWorkspace,
        t: Ty<'db>,
        depth: u32,
        out: &mut Vec<Key<'db>>,
    ) -> Option<()> {
        let t = concrete(db, ws, t);
        match t.kind(db) {
            TyKind::Union(parts) if depth < 8 => {
                for part in parts {
                    collect(db, ws, part, depth + 1, out)?;
                }
            }
            TyKind::Literal(Lit::Str(s)) => out.push(Key {
                name: Some(s),
                typ: t,
            }),
            TyKind::Literal(Lit::Num(n)) => out.push(Key {
                name: Some(num_key(n)),
                typ: t,
            }),
            TyKind::Basic(Basic::String | Basic::Number) => out.push(Key { name: None, typ: t }),
            TyKind::Basic(Basic::Symbol | Basic::Never) => {}
            _ => return None,
        }
        Some(())
    }
    let mut out = Vec::new();
    collect(db, ws, t, 0, &mut out)?;
    Some(out)
}

/// `Record<K, V>`: literal keys become fields; `string` or `number` an index
/// signature, as does a key type that is neither.
fn record<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    key: Ty<'db>,
    value: Ty<'db>,
) -> Ty<'db> {
    let mut obj = ObjectTy::default();
    match key_domain(db, ws, key) {
        Some(keys) => {
            for k in keys {
                match k.name {
                    Some(name) => obj.fields.push(TyField {
                        name,
                        optional: false,
                        typ: value,
                        doc: None,
                        sensitive: false,
                    }),
                    None => set_index(db, &mut obj, k.typ, value),
                }
            }
        }
        None => obj.index = Some((key, value)),
    }
    ty(db, TyKind::Object(obj))
}

/// Gives `obj` the index signature `[key]: value`. It holds one: `string`'s
/// when it has both that and `number`'s, as a number key is a string too.
fn set_index<'db>(
    db: &'db dyn salsa::Database,
    obj: &mut ObjectTy<'db>,
    key: Ty<'db>,
    value: Ty<'db>,
) {
    let string = matches!(key.kind(db), TyKind::Basic(Basic::String));
    if obj.index.is_none() || string {
        obj.index = Some((key, value));
    }
}

/// `t | undefined`: what reading an optional property gives.
fn with_undefined<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> Ty<'db> {
    let undefined = ty(db, TyKind::Basic(Basic::Undefined));
    let mut parts = Vec::new();
    flatten_union(db, t, &mut parts);
    if !parts.contains(&undefined) {
        parts.push(undefined);
    }
    union_of(db, parts)
}

/// `t` without `undefined`: what a property made required holds.
fn without_undefined<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> Ty<'db> {
    match t.kind(db) {
        TyKind::Union(parts) => {
            let kept: Vec<Ty> = parts
                .iter()
                .copied()
                .filter(|p| !matches!(p.kind(db), TyKind::Basic(Basic::Undefined)))
                .collect();
            if kept.len() == parts.len() || kept.is_empty() {
                t
            } else {
                union_of(db, kept)
            }
        }
        _ => t,
    }
}

/// Applies a field transformation to the concrete object behind `t`
/// (`Partial`, `Required`): to each member of a union, and not at all to a
/// primitive or an array, which these leave as they are.
fn modify_fields<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    t: Ty<'db>,
    f: &dyn Fn(&mut TyField<'db>),
) -> Ty<'db> {
    match concrete(db, ws, t).kind(db) {
        TyKind::Object(mut obj) => {
            for field in &mut obj.fields {
                f(field);
            }
            ty(db, TyKind::Object(obj))
        }
        TyKind::Union(parts) => {
            let mut out = Vec::with_capacity(parts.len());
            for part in parts {
                flatten_union(db, modify_fields(db, ws, part, f), &mut out);
            }
            dedup(&mut out);
            union_of(db, out)
        }
        TyKind::Basic(_) | TyKind::Literal(_) | TyKind::Array(_) | TyKind::Tuple(_) => t,
        TyKind::Invalid(_) => t,
        _ => invalid(db, "utility type over a non-object"),
    }
}

fn non_nullable<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, t: Ty<'db>) -> Ty<'db> {
    match concrete(db, ws, t).kind(db) {
        TyKind::Union(parts) => {
            let kept: Vec<Ty> = parts
                .into_iter()
                .filter(|p| {
                    !matches!(
                        p.kind(db),
                        TyKind::Basic(Basic::Null) | TyKind::Basic(Basic::Undefined)
                    )
                })
                .collect();
            union_of(db, kept)
        }
        TyKind::Basic(Basic::Null | Basic::Undefined) => ty(db, TyKind::Basic(Basic::Never)),
        _ => t,
    }
}

fn pick_omit<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    obj: Ty<'db>,
    keys: Ty<'db>,
    keep: bool,
) -> Ty<'db> {
    let Some(keys) = key_domain(db, ws, keys) else {
        return invalid(db, "Pick/Omit with non-literal keys");
    };
    let names: Vec<&Arc<str>> = keys.iter().filter_map(|k| k.name.as_ref()).collect();
    let every_string = keys.iter().any(|k| k.name.is_none());
    match concrete(db, ws, obj).kind(db) {
        TyKind::Object(mut obj) => {
            obj.fields
                .retain(|f| (every_string || names.contains(&&f.name)) == keep);
            // `Pick` takes the members it names; an index signature is one
            // only by `string`.
            if every_string != keep {
                obj.index = None;
            }
            ty(db, TyKind::Object(obj))
        }
        TyKind::Invalid(_) => obj,
        _ => invalid(db, "Pick/Omit over a non-object"),
    }
}

/// `Exclude<T, U>` and `Extract<T, U>`: the members of `T` that are not, or
/// are, assignable to `U` — or, where this layer cannot tell, that are not
/// or are among `U`'s members.
fn exclude_extract<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    t: Ty<'db>,
    u: Ty<'db>,
    exclude: bool,
) -> Ty<'db> {
    let members: Vec<Ty> = match concrete(db, ws, t).kind(db) {
        TyKind::Union(parts) => parts,
        _ => vec![t],
    };
    let compare: Vec<Ty> = match concrete(db, ws, u).kind(db) {
        TyKind::Union(parts) => parts,
        _ => vec![u],
    };
    let kept: Vec<Ty> = members
        .into_iter()
        .filter(|m| {
            let fits = assignable(db, ws, *m, u, 0).unwrap_or_else(|| compare.contains(m));
            fits != exclude
        })
        .collect();
    union_of(db, kept)
}

fn keyof<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, operand: Ty<'db>) -> Ty<'db> {
    let names = |obj: &ObjectTy<'db>| -> Vec<Ty<'db>> {
        let mut keys: Vec<Ty> = obj
            .fields
            .iter()
            .map(|f| ty(db, TyKind::Literal(Lit::Str(f.name.clone()))))
            .collect();
        if let Some((key, _)) = obj.index {
            flatten_union(db, concrete(db, ws, key), &mut keys);
        }
        keys
    };
    let operand = concrete(db, ws, operand);
    match operand.kind(db) {
        TyKind::Object(obj) => union_of(db, names(&obj)),
        // The keys every member has.
        TyKind::Union(parts) => {
            let mut common: Option<Vec<Ty>> = None;
            for part in parts {
                let keys = match concrete(db, ws, part).kind(db) {
                    TyKind::Object(obj) => names(&obj),
                    TyKind::Basic(Basic::Any) => continue,
                    TyKind::Basic(_) | TyKind::Literal(_) => Vec::new(),
                    TyKind::Invalid(_) => return part,
                    _ => return invalid(db, "keyof over a union with a non-object member"),
                };
                common = Some(match common {
                    None => keys,
                    Some(mut have) => {
                        have.retain(|k| keys.contains(k));
                        have
                    }
                });
            }
            union_of(db, common.unwrap_or_default())
        }
        // Any property at all.
        TyKind::Basic(Basic::Any) => ty(
            db,
            TyKind::Union(vec![
                ty(db, TyKind::Basic(Basic::String)),
                ty(db, TyKind::Basic(Basic::Number)),
            ]),
        ),
        TyKind::Basic(
            Basic::Object
            | Basic::Undefined
            | Basic::Null
            | Basic::Void
            | Basic::Date
            | Basic::Unknown
            | Basic::Never,
        ) => ty(db, TyKind::Basic(Basic::Never)),
        TyKind::Invalid(_) => operand,
        // A primitive's or an array's keys are its methods: nothing a
        // schema holds.
        _ => invalid(db, "keyof over a type with only built-in members"),
    }
}

fn indexed_access<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    obj: Ty<'db>,
    index: Ty<'db>,
) -> Ty<'db> {
    let index_kind = concrete(db, ws, index).kind(db);
    // `T[A | B]` is `T[A] | T[B]`.
    if let TyKind::Union(parts) = &index_kind {
        let mut tys = Vec::with_capacity(parts.len());
        for part in parts {
            flatten_union(db, indexed_access(db, ws, obj, *part), &mut tys);
        }
        dedup(&mut tys);
        return union_of(db, tys);
    }
    let numeric = matches!(
        index_kind,
        TyKind::Basic(Basic::Number) | TyKind::Literal(Lit::Num(_))
    );
    let obj_ty = concrete(db, ws, obj);
    let object = match obj_ty.kind(db) {
        TyKind::Object(object) => object,
        // `(A | B)[K]` is `A[K] | B[K]`.
        TyKind::Union(parts) => {
            let mut tys = Vec::with_capacity(parts.len());
            for part in parts {
                flatten_union(db, indexed_access(db, ws, part, index), &mut tys);
            }
            dedup(&mut tys);
            return union_of(db, tys);
        }
        // `T[][number]`, `T[][0]`: the element.
        TyKind::Array(elem) if numeric => return elem,
        TyKind::Tuple(els) => {
            return match index_kind {
                TyKind::Literal(Lit::Num(n)) => els
                    .get(n as usize)
                    .map(|e| e.typ)
                    .unwrap_or_else(|| invalid(db, "indexed access past a tuple's end")),
                TyKind::Basic(Basic::Number) => {
                    let mut out = Vec::new();
                    for e in els {
                        flatten_union(db, e.typ, &mut out);
                    }
                    dedup(&mut out);
                    union_of(db, out)
                }
                _ => invalid(db, "indexed access into a tuple with a non-number index"),
            };
        }
        TyKind::Basic(Basic::Any) | TyKind::Invalid(_) => return obj_ty,
        _ => return invalid(db, "indexed access over a non-object"),
    };
    let name = match index_kind {
        TyKind::Literal(Lit::Str(name)) => Some(name),
        TyKind::Literal(Lit::Num(n)) => Some(num_key(n)),
        // `Record<string, V>[string]`: the index signature's value.
        TyKind::Basic(Basic::String | Basic::Number) => None,
        TyKind::Basic(Basic::Never) => return ty(db, TyKind::Basic(Basic::Never)),
        _ => return invalid(db, "indexed access with a non-literal index"),
    };
    let field = name
        .as_ref()
        .and_then(|name| object.fields.iter().find(|f| f.name == *name));
    match (field, object.index) {
        // Reading a property that may be absent may give `undefined`.
        (Some(f), _) if f.optional => with_undefined(db, f.typ),
        (Some(f), _) => f.typ,
        (None, Some((_, value))) => value,
        (None, None) if name.is_some() => invalid(db, "indexed access: no such field"),
        (None, None) => invalid(db, "indexed access with a non-literal index"),
    }
}

/// A mapped type, `{ [K in Keys as Name]?: Value }`: an object with a member
/// for each literal key, the value evaluated with the parameter bound to it,
/// and an index signature for `string` or `number`.
///
/// Over `keyof T` it is homomorphic, as TypeScript has it: a member keeps
/// whether `T`'s is optional, and its doc; a union `T` is mapped member by
/// member; a primitive is itself; an array is an array of what its elements
/// map to. That is what makes `DeepPartial<T>` end.
fn mapped<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    expr: &TypeExpr,
    env: &Env<'db>,
) -> Ty<'db> {
    let TypeExpr::Mapped {
        param,
        in_expr,
        name_expr,
        value,
        optional,
    } = expr
    else {
        return invalid(db, "not a mapped type");
    };
    let bind = |key: Ty<'db>| env.bound(param.clone(), key);

    let mut source: Option<ObjectTy<'db>> = None;
    if let TypeExpr::Keyof(src) = &**in_expr {
        let src_ty = resolve_type_expr(db, ws, module, src, env);
        if open_shape(db, ws, src_ty) {
            return env.defer(db, module, expr);
        }
        match concrete(db, ws, src_ty).kind(db) {
            TyKind::Union(members) => {
                if let Some(name) = env.bare_param(src) {
                    let mut out = Vec::with_capacity(members.len());
                    for member in members {
                        let each = env.bound(name.clone(), member);
                        flatten_union(db, mapped(db, ws, module, expr, &each), &mut out);
                    }
                    dedup(&mut out);
                    return union_of(db, out);
                }
            }
            TyKind::Basic(b) if !matches!(b, Basic::Any | Basic::Unknown | Basic::Object) => {
                return src_ty;
            }
            TyKind::Literal(_) => return src_ty,
            TyKind::Array(_) if name_expr.is_none() => {
                let number = ty(db, TyKind::Basic(Basic::Number));
                let elem = resolve_type_expr(db, ws, module, value, &bind(number));
                return ty(db, TyKind::Array(elem));
            }
            TyKind::Tuple(els) if name_expr.is_none() => {
                let elems = els
                    .iter()
                    .enumerate()
                    .map(|(i, el)| {
                        let index = ty(db, TyKind::Literal(Lit::Num(i as f64)));
                        TyTupleElem {
                            typ: resolve_type_expr(db, ws, module, value, &bind(index)),
                            optional: match optional {
                                MappedModifier::Optional => true,
                                MappedModifier::RemoveOptional => false,
                                MappedModifier::None => el.optional,
                            },
                        }
                    })
                    .collect();
                return ty(db, TyKind::Tuple(elems));
            }
            TyKind::Object(obj) => source = Some(obj),
            _ => {}
        }
    }

    let keys = resolve_type_expr(db, ws, module, in_expr, env);
    if open_shape(db, ws, keys) {
        return env.defer(db, module, expr);
    }
    let Some(keys) = key_domain(db, ws, keys) else {
        return first_invalid(db, concrete(db, ws, keys)).unwrap_or_else(|| {
            invalid(
                db,
                "mapped type over keys that are not literals, `string` or `number`",
            )
        });
    };

    let mut obj = ObjectTy::default();
    for key in keys {
        let bound = bind(key.typ);
        let value_ty = resolve_type_expr(db, ws, module, value, &bound);
        let Some(own) = key.name else {
            if name_expr.is_some() {
                return invalid(db, "mapped type renaming an index signature's keys");
            }
            set_index(db, &mut obj, key.typ, value_ty);
            continue;
        };
        // `as`: the member's name, or `never` for no member.
        let name = match name_expr {
            None => own.clone(),
            Some(e) => {
                let renamed = resolve_type_expr(db, ws, module, e, &bound);
                if has_param(db, renamed) {
                    return env.defer(db, module, expr);
                }
                match concrete(db, ws, renamed).kind(db) {
                    TyKind::Basic(Basic::Never) => continue,
                    TyKind::Literal(Lit::Str(s)) => s,
                    TyKind::Literal(Lit::Num(n)) => num_key(n),
                    TyKind::Invalid(_) => return renamed,
                    _ => return invalid(db, "mapped type whose `as` is not a literal name"),
                }
            }
        };
        let from = source
            .as_ref()
            .and_then(|o| o.fields.iter().find(|f| f.name == own));
        let (optional, typ) = match optional {
            MappedModifier::Optional if from.is_some_and(|f| f.optional) => {
                (true, without_undefined(db, value_ty))
            }
            MappedModifier::Optional => (true, value_ty),
            MappedModifier::RemoveOptional => (false, without_undefined(db, value_ty)),
            MappedModifier::None if from.is_some_and(|f| f.optional) => {
                (true, without_undefined(db, value_ty))
            }
            MappedModifier::None => (false, value_ty),
        };
        let field = TyField {
            name,
            optional,
            typ,
            doc: from.and_then(|f| f.doc.clone()),
            sensitive: from.is_some_and(|f| f.sensitive),
        };
        match obj.fields.iter_mut().find(|f| f.name == field.name) {
            Some(existing) => *existing = field,
            None => obj.fields.push(field),
        }
    }
    ty(db, TyKind::Object(obj))
}

/// Decides the conditional type `expr` in `env`, where a type parameter it
/// checks by itself stands for one type, not a union to distribute over.
fn decide<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    expr: &TypeExpr,
    env: &Env<'db>,
) -> Ty<'db> {
    let TypeExpr::Conditional {
        check,
        extends,
        then,
        otherwise,
    } = expr
    else {
        return invalid(db, "not a conditional type");
    };
    let resolve = |e: &TypeExpr, env: &Env<'db>| resolve_type_expr(db, ws, module, e, env);
    let check_ty = resolve(check, env);

    let mut inferred = Vec::new();
    infer_names(extends, &mut inferred);
    if inferred.is_empty() {
        return conditional(
            db,
            ws,
            check_ty,
            resolve(extends, env),
            resolve(then, env),
            resolve(otherwise, env),
        );
    }

    // `extends` is a pattern: what matches it binds its `infer`s, for the
    // true branch. Matching takes the whole of the checked type.
    if has_param(db, check_ty) {
        return env.defer(db, module, expr);
    }
    let mut pattern_env = env.clone();
    for name in &inferred {
        pattern_env = pattern_env.bound(name.clone(), ty(db, TyKind::Infer(name.clone())));
    }
    let pattern = resolve(extends, &pattern_env);
    let mut found: Vec<(Arc<str>, Ty<'db>)> = Vec::new();
    match infer_match(db, ws, check_ty, pattern, &mut found, 0) {
        Some(true) => {
            let mut then_env = env.clone();
            for name in inferred {
                // A candidate found twice is either: their union.
                let candidates: Vec<Ty> = found
                    .iter()
                    .filter(|(n, _)| *n == name)
                    .map(|(_, t)| *t)
                    .collect();
                let bound = match candidates.len() {
                    0 => ty(db, TyKind::Basic(Basic::Unknown)),
                    _ => {
                        let mut parts = Vec::new();
                        for c in candidates {
                            flatten_union(db, c, &mut parts);
                        }
                        dedup(&mut parts);
                        union_of(db, parts)
                    }
                };
                then_env = then_env.bound(name, bound);
            }
            resolve(then, &then_env)
        }
        Some(false) => resolve(otherwise, env),
        None => first_invalid(db, pattern)
            .or_else(|| first_invalid(db, check_ty))
            .unwrap_or_else(|| {
                invalid(
                    db,
                    "conditional type that cannot be decided without a type checker",
                )
            }),
    }
}

/// The names `expr` infers (`infer U`).
fn infer_names(expr: &TypeExpr, out: &mut Vec<Arc<str>>) {
    match expr {
        TypeExpr::Infer(name) => {
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
        TypeExpr::Ref { args, .. } => args.iter().for_each(|a| infer_names(a, out)),
        TypeExpr::Union(parts) | TypeExpr::Intersection(parts) => {
            parts.iter().for_each(|p| infer_names(p, out))
        }
        TypeExpr::Array(e) | TypeExpr::Keyof(e) => infer_names(e, out),
        TypeExpr::Tuple(els) => els.iter().for_each(|e| infer_names(&e.typ, out)),
        TypeExpr::Object(shape) => {
            shape.fields.iter().for_each(|f| infer_names(&f.typ, out));
            for ix in &shape.index_sigs {
                infer_names(&ix.value, out);
            }
        }
        TypeExpr::IndexedAccess { obj, index } => {
            infer_names(obj, out);
            infer_names(index, out);
        }
        // A nested conditional or mapped type infers for itself.
        TypeExpr::Conditional { .. }
        | TypeExpr::Mapped { .. }
        | TypeExpr::Keyword(_)
        | TypeExpr::Lit(_)
        | TypeExpr::Typeof(_)
        | TypeExpr::Function
        | TypeExpr::Unsupported(_) => {}
    }
}

/// Whether `t` holds an `infer` yet to be bound.
fn has_infer<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> bool {
    match t.kind(db) {
        TyKind::Infer(_) => true,
        TyKind::Array(e) => has_infer(db, e),
        TyKind::Tuple(els) => els.iter().any(|e| has_infer(db, e.typ)),
        TyKind::Object(o) => {
            o.fields.iter().any(|f| has_infer(db, f.typ))
                || o.index.is_some_and(|(_, v)| has_infer(db, v))
        }
        TyKind::Union(p) | TyKind::Intersection(p) => p.iter().any(|t| has_infer(db, *t)),
        TyKind::Named { args, .. } | TyKind::Unresolved { args, .. } => {
            args.iter().any(|t| has_infer(db, *t))
        }
        TyKind::Deferred { env, .. } => env.iter().any(|b| has_infer(db, b.typ)),
        _ => false,
    }
}

/// Matches `s` against `pattern`, the `extends` of a conditional type that
/// infers: whether `s` is assignable to it, with what each `infer` then
/// stands for added to `found`. `None` when this layer cannot tell.
fn infer_match<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    s: Ty<'db>,
    pattern: Ty<'db>,
    found: &mut Vec<(Arc<str>, Ty<'db>)>,
    depth: u32,
) -> Option<bool> {
    if depth > 16 {
        return None;
    }
    if let TyKind::Infer(name) = pattern.kind(db) {
        found.push((name, s));
        return Some(true);
    }
    if !has_infer(db, pattern) {
        return assignable(db, ws, s, pattern, depth);
    }
    // Every member of a union must match, each adding its candidates.
    if let TyKind::Union(parts) = concrete(db, ws, s).kind(db) {
        let mut all = Some(true);
        for part in parts {
            match infer_match(db, ws, part, pattern, found, depth + 1) {
                Some(false) => return Some(false),
                None => all = None,
                Some(true) => {}
            }
        }
        return all;
    }
    let every = |pairs: Vec<(Ty<'db>, Ty<'db>)>, found: &mut Vec<(Arc<str>, Ty<'db>)>| {
        let mut all = Some(true);
        for (s, p) in pairs {
            match infer_match(db, ws, s, p, found, depth + 1) {
                Some(false) => return Some(false),
                None => all = None,
                Some(true) => {}
            }
        }
        all
    };
    match pattern.kind(db) {
        // The same generic type: argument by argument.
        TyKind::Named { def, args } => {
            if let TyKind::Named {
                def: s_def,
                args: s_args,
            } = s.kind(db)
                && s_def == def
                && s_args.len() == args.len()
            {
                return every(s_args.into_iter().zip(args).collect(), found);
            }
            infer_match(db, ws, s, underlying(db, ws, pattern), found, depth + 1)
        }
        TyKind::Array(pe) => match concrete(db, ws, s).kind(db) {
            TyKind::Array(se) => infer_match(db, ws, se, pe, found, depth + 1),
            TyKind::Tuple(els) => every(els.iter().map(|e| (e.typ, pe)).collect(), found),
            TyKind::Basic(Basic::Any) => None,
            _ => Some(false),
        },
        TyKind::Tuple(pels) => match concrete(db, ws, s).kind(db) {
            TyKind::Tuple(sels) if sels.len() == pels.len() => every(
                sels.iter()
                    .zip(&pels)
                    .map(|(s, p)| (s.typ, p.typ))
                    .collect(),
                found,
            ),
            TyKind::Basic(Basic::Any) => None,
            _ => Some(false),
        },
        TyKind::Object(po) => match concrete(db, ws, s).kind(db) {
            TyKind::Object(so) => {
                let mut pairs = Vec::new();
                for pf in &po.fields {
                    match so.fields.iter().find(|f| f.name == pf.name) {
                        Some(sf) => pairs.push((sf.typ, pf.typ)),
                        None if pf.optional => {}
                        None => return Some(false),
                    }
                }
                if let Some((_, pv)) = po.index {
                    match so.index {
                        Some((_, sv)) => pairs.push((sv, pv)),
                        // Every member is one the signature takes.
                        None => pairs.extend(so.fields.iter().map(|f| (f.typ, pv))),
                    }
                }
                every(pairs, found)
            }
            TyKind::Basic(Basic::Any) => None,
            _ => Some(false),
        },
        _ => None,
    }
}

/// The declared type of a definition, with its own type parameters left as
/// [`TyKind::Param`] references. Interfaces include their `extends` bases
/// (merged base-first, own members winning); enums become literal unions.
#[salsa::tracked]
pub fn type_of_def<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, def: Def<'db>) -> Ty<'db> {
    let module = def.module(db);
    let Some(decl) = def.decl(db) else {
        return invalid(db, "definition no longer exists");
    };

    match &decl.kind {
        DeclKind::TypeAlias { type_params, expr } => {
            let names: Vec<Arc<str>> = type_params.iter().map(|p| p.name.clone()).collect();
            let env = Env::of_params(db, &names);
            resolve_type_expr(db, ws, module, expr, &env)
        }
        DeclKind::Interface {
            type_params,
            extends,
            shape,
        } => {
            let names: Vec<Arc<str>> = type_params.iter().map(|p| p.name.clone()).collect();
            let env = Env::of_params(db, &names);

            // `extends` bases first, own members last (own wins).
            let mut obj = ObjectTy::default();
            for base in extends {
                let base_ty = resolve_type_expr(db, ws, module, base, &env);
                if let TyKind::Object(base_obj) = concrete(db, ws, base_ty).kind(db) {
                    merge_object(&mut obj, base_obj);
                }
            }
            let own = resolve_object(db, ws, module, shape, &env);
            merge_object(&mut obj, own);

            // The interface's other declarations in the module merge into
            // it, as TypeScript merges them.
            let items = crate::file::module_items(db, module);
            for other in &items.decls {
                if other.key == decl.key || other.name != decl.name {
                    continue;
                }
                if let DeclKind::Interface { extends, shape, .. } = &other.kind {
                    for base in extends {
                        let base_ty = resolve_type_expr(db, ws, module, base, &env);
                        if let TyKind::Object(base_obj) = concrete(db, ws, base_ty).kind(db) {
                            for field in base_obj.fields {
                                if !obj.fields.iter().any(|f| f.name == field.name) {
                                    obj.fields.push(field);
                                }
                            }
                        }
                    }
                    merge_object(&mut obj, resolve_object(db, ws, module, shape, &env));
                }
            }
            ty(db, TyKind::Object(obj))
        }
        DeclKind::Class { type_params, shape } => {
            let names: Vec<Arc<str>> = type_params.iter().map(|p| p.name.clone()).collect();
            let env = Env::of_params(db, &names);
            let obj = resolve_object(db, ws, module, shape, &env);
            ty(db, TyKind::Object(obj))
        }
        DeclKind::Enum { members } => {
            let lits: Vec<Ty> = members.iter().map(|m| enum_value(db, &m.value)).collect();
            match lits.len() {
                1 => lits[0],
                _ => ty(db, TyKind::Union(lits)),
            }
        }
        DeclKind::Var { .. } | DeclKind::Function => {
            invalid(db, "value declaration in type position")
        }
    }
}

/// Merges `extra`'s members into `obj`; later fields override earlier ones
/// of the same name (interface `extends` semantics, own members last).
fn merge_object<'db>(obj: &mut ObjectTy<'db>, extra: ObjectTy<'db>) {
    for field in extra.fields {
        if let Some(existing) = obj.fields.iter_mut().find(|f| f.name == field.name) {
            *existing = field;
        } else {
            obj.fields.push(field);
        }
    }
    if extra.index.is_some() {
        obj.index = extra.index;
    }
}

/// Expands a [`TyKind::Named`] one level: the definition's type with the
/// arguments substituted. Every other kind is returned unchanged.
#[salsa::tracked]
pub fn underlying<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, t: Ty<'db>) -> Ty<'db> {
    match t.kind(db) {
        TyKind::Named { def, args } => {
            let body = type_of_def(db, ws, def);
            substitute(db, ws, body, &args)
        }
        _ => t,
    }
}

/// `args`, the type arguments a reference to `def` gives, with the defaults
/// of the parameters it leaves out (`Pair<boolean>` of `Pair<A, B = string>`
/// is `Pair<boolean, string>`), as TypeScript instantiates it. A default may
/// name the parameters before it (`B = A`). A parameter left out with no
/// default stays left out: TypeScript reports that.
fn with_defaults<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    def: Def<'db>,
    mut args: Vec<Ty<'db>>,
) -> Vec<Ty<'db>> {
    let Some(decl) = def.decl(db) else {
        return args;
    };
    let params = match &decl.kind {
        DeclKind::Interface { type_params, .. }
        | DeclKind::TypeAlias { type_params, .. }
        | DeclKind::Class { type_params, .. } => type_params,
        _ => return args,
    };
    if args.len() >= params.len() {
        return args;
    }
    let names: Vec<Arc<str>> = params.iter().map(|p| p.name.clone()).collect();
    let env = Env::of_params(db, &names);
    for param in &params[args.len()..] {
        let Some(default) = &param.default else {
            break;
        };
        let t = resolve_type_expr(db, ws, def.module(db), default, &env);
        // The parameters before it are bound by now.
        args.push(substitute(db, ws, t, &args));
    }
    args
}

/// Substitutes type parameters (by index) with `args`, deciding the
/// conditional types that then can be.
fn substitute<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    t: Ty<'db>,
    args: &[Ty<'db>],
) -> Ty<'db> {
    if args.is_empty() {
        return t;
    }
    let sub = |t: Ty<'db>| substitute(db, ws, t, args);
    let kind = match t.kind(db) {
        TyKind::Param { index, .. } => {
            return args
                .get(index as usize)
                .copied()
                .unwrap_or_else(|| ty(db, TyKind::Basic(Basic::Any)));
        }
        TyKind::Conditional {
            check,
            extends,
            then,
            otherwise,
        } => {
            // A bare parameter checked against a union distributes: each
            // member is checked on its own, and the results are a union.
            if let TyKind::Param { index, .. } = check.kind(db)
                && let Some(arg) = args.get(index as usize)
                && let TyKind::Union(members) = concrete(db, ws, *arg).kind(db)
            {
                let mut out = Vec::new();
                for member in members {
                    let mut each = args.to_vec();
                    each[index as usize] = member;
                    flatten_union(db, substitute(db, ws, t, &each), &mut out);
                }
                // `never` is no member of a union.
                out.retain(|t| !matches!(t.kind(db), TyKind::Basic(Basic::Never)));
                out.dedup();
                return union_of(db, out);
            }
            return conditional(db, ws, sub(check), sub(extends), sub(then), sub(otherwise));
        }
        TyKind::Array(elem) => TyKind::Array(sub(elem)),
        TyKind::Tuple(elems) => TyKind::Tuple(
            elems
                .into_iter()
                .map(|el| TyTupleElem {
                    typ: sub(el.typ),
                    optional: el.optional,
                })
                .collect(),
        ),
        TyKind::Object(obj) => TyKind::Object(ObjectTy {
            fields: obj
                .fields
                .into_iter()
                .map(|f| TyField {
                    typ: sub(f.typ),
                    ..f
                })
                .collect(),
            index: obj.index.map(|(k, v)| (sub(k), sub(v))),
        }),
        TyKind::Union(parts) => TyKind::Union(parts.into_iter().map(sub).collect()),
        TyKind::Intersection(parts) => TyKind::Intersection(parts.into_iter().map(sub).collect()),
        TyKind::Named { def, args: inner } => TyKind::Named {
            def,
            args: inner.into_iter().map(sub).collect(),
        },
        TyKind::Unresolved {
            name,
            args: inner,
            imported,
        } => TyKind::Unresolved {
            name,
            args: inner.into_iter().map(sub).collect(),
            imported,
        },
        // What it waited for is bound: `concrete` applies it.
        TyKind::Deferred { module, expr, env } => TyKind::Deferred {
            module,
            expr,
            env: env
                .into_iter()
                .map(|b| Binding {
                    name: b.name,
                    typ: sub(b.typ),
                })
                .collect(),
        },
        other @ (TyKind::Basic(_)
        | TyKind::Literal(_)
        | TyKind::Function
        | TyKind::Infer(_)
        | TyKind::Invalid(_)) => other,
    };
    ty(db, kind)
}

fn union_of<'db>(db: &'db dyn salsa::Database, mut tys: Vec<Ty<'db>>) -> Ty<'db> {
    match tys.len() {
        0 => ty(db, TyKind::Basic(Basic::Never)),
        1 => tys.pop().unwrap(),
        _ => ty(db, TyKind::Union(tys)),
    }
}

/// `check extends extends ? then : otherwise`: decided when it can be, kept
/// as [`TyKind::Conditional`] while it depends on a type parameter, and
/// invalid when it cannot be decided without a checker (`infer`, or types
/// this layer cannot see).
fn conditional<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    check: Ty<'db>,
    extends: Ty<'db>,
    then: Ty<'db>,
    otherwise: Ty<'db>,
) -> Ty<'db> {
    if has_param(db, check) || has_param(db, extends) {
        return ty(
            db,
            TyKind::Conditional {
                check,
                extends,
                then,
                otherwise,
            },
        );
    }
    match concrete(db, ws, check).kind(db) {
        // `any` takes both branches.
        TyKind::Basic(Basic::Any) => {
            let mut out = Vec::new();
            flatten_union(db, then, &mut out);
            flatten_union(db, otherwise, &mut out);
            out.dedup();
            return union_of(db, out);
        }
        TyKind::Basic(Basic::Never) => return check,
        _ => {}
    }
    match assignable(db, ws, check, extends, 0) {
        Some(true) => then,
        Some(false) => otherwise,
        // Say what made it undecidable, when the types say (`infer`).
        None => first_invalid(db, extends)
            .or_else(|| first_invalid(db, check))
            .unwrap_or_else(|| {
                invalid(
                    db,
                    "conditional type that cannot be decided without a type checker",
                )
            }),
    }
}

/// The first invalid type within `t`, which says what this layer could not
/// model.
fn first_invalid<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> Option<Ty<'db>> {
    match t.kind(db) {
        TyKind::Invalid(_) => Some(t),
        TyKind::Array(e) => first_invalid(db, e),
        TyKind::Tuple(els) => els.iter().find_map(|e| first_invalid(db, e.typ)),
        TyKind::Object(o) => o.fields.iter().find_map(|f| first_invalid(db, f.typ)),
        TyKind::Union(p) | TyKind::Intersection(p) => p.iter().find_map(|t| first_invalid(db, *t)),
        _ => None,
    }
}

/// Whether `t` mentions a type parameter (outside named types, whose
/// arguments are their own).
fn has_param<'db>(db: &'db dyn salsa::Database, t: Ty<'db>) -> bool {
    match t.kind(db) {
        TyKind::Param { .. } | TyKind::Conditional { .. } | TyKind::Infer(_) => true,
        TyKind::Deferred { env, .. } => env.iter().any(|b| has_param(db, b.typ)),
        TyKind::Array(e) => has_param(db, e),
        TyKind::Tuple(els) => els.iter().any(|e| has_param(db, e.typ)),
        TyKind::Object(o) => {
            o.fields.iter().any(|f| has_param(db, f.typ))
                || o.index
                    .is_some_and(|(k, v)| has_param(db, k) || has_param(db, v))
        }
        TyKind::Union(p) | TyKind::Intersection(p) => p.iter().any(|t| has_param(db, *t)),
        TyKind::Named { args, .. } | TyKind::Unresolved { args, .. } => {
            args.iter().any(|t| has_param(db, *t))
        }
        TyKind::Basic(_) | TyKind::Literal(_) | TyKind::Function | TyKind::Invalid(_) => false,
    }
}

/// Whether a value of `s` is always one of `t`, as a conditional type's
/// `extends` asks: structurally, for the types JSON holds. `None` when this
/// layer cannot tell (a type it cannot see, a parameter, `infer`).
fn assignable<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    s: Ty<'db>,
    t: Ty<'db>,
    depth: u32,
) -> Option<bool> {
    if s == t {
        return Some(true);
    }
    if depth > 16 {
        return None;
    }
    let sc = concrete(db, ws, s);
    let tc = concrete(db, ws, t);
    if sc == tc {
        return Some(true);
    }
    match tc.kind(db) {
        TyKind::Basic(Basic::Any | Basic::Unknown) => return Some(true),
        TyKind::Invalid(_)
        | TyKind::Param { .. }
        | TyKind::Conditional { .. }
        | TyKind::Deferred { .. }
        | TyKind::Infer(_) => return None,
        TyKind::Unresolved { .. } => return None,
        _ => {}
    }
    // Every member of a union source must fit.
    match sc.kind(db) {
        TyKind::Basic(Basic::Never) => return Some(true),
        TyKind::Union(parts) => {
            let mut all = Some(true);
            for p in parts {
                match assignable(db, ws, p, t, depth + 1) {
                    Some(false) => return Some(false),
                    None => all = None,
                    Some(true) => {}
                }
            }
            return all;
        }
        TyKind::Invalid(_)
        | TyKind::Param { .. }
        | TyKind::Conditional { .. }
        | TyKind::Deferred { .. }
        | TyKind::Infer(_)
        | TyKind::Unresolved { .. }
        | TyKind::Basic(Basic::Any) => return None,
        _ => {}
    }
    match tc.kind(db) {
        // Some member of a union target must take it.
        TyKind::Union(parts) => {
            let mut any = Some(false);
            for p in parts {
                match assignable(db, ws, s, p, depth + 1) {
                    Some(true) => return Some(true),
                    None => any = None,
                    Some(false) => {}
                }
            }
            any
        }
        TyKind::Basic(b) => Some(match sc.kind(db) {
            TyKind::Basic(sb) => sb == b,
            TyKind::Literal(Lit::Str(_)) => b == Basic::String,
            TyKind::Literal(Lit::Num(_)) => b == Basic::Number,
            TyKind::Literal(Lit::Bool(_)) => b == Basic::Boolean,
            // `object` takes any non-primitive.
            TyKind::Object(_) | TyKind::Array(_) | TyKind::Tuple(_) | TyKind::Function => {
                b == Basic::Object
            }
            _ => false,
        }),
        TyKind::Literal(l) => Some(matches!(sc.kind(db), TyKind::Literal(sl) if sl == l)),
        TyKind::Array(te) => match sc.kind(db) {
            TyKind::Array(se) => assignable(db, ws, se, te, depth + 1),
            TyKind::Tuple(els) => {
                let mut all = Some(true);
                for el in els {
                    match assignable(db, ws, el.typ, te, depth + 1) {
                        Some(false) => return Some(false),
                        None => all = None,
                        Some(true) => {}
                    }
                }
                all
            }
            _ => Some(false),
        },
        TyKind::Object(to) => match sc.kind(db) {
            TyKind::Object(so) => {
                let mut all = Some(true);
                for tf in &to.fields {
                    match so.fields.iter().find(|f| f.name == tf.name) {
                        None if tf.optional => {}
                        None => return Some(false),
                        Some(sf) => match assignable(db, ws, sf.typ, tf.typ, depth + 1) {
                            Some(false) => return Some(false),
                            None => all = None,
                            Some(true) => {}
                        },
                    }
                }
                all
            }
            // `{}` takes anything but null and undefined.
            TyKind::Basic(Basic::Null | Basic::Undefined | Basic::Void) => Some(false),
            _ if to.fields.is_empty() && to.index.is_none() => Some(true),
            TyKind::Array(_) | TyKind::Tuple(_) => None,
            _ => Some(false),
        },
        TyKind::Function => Some(matches!(sc.kind(db), TyKind::Function)),
        _ => None,
    }
}

/// `typeof name`: the declared type of the binding `name`, as its
/// annotation or literal initializer says (see `lower::initializer_type`).
fn typeof_name<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    module: TsModule<'db>,
    name: &RefName,
) -> Ty<'db> {
    // The whole name is one binding: `x`, `ns.x`.
    if let Resolution::Def(def) = resolve_type_name(db, ws, module, name.clone()) {
        return typeof_def(db, ws, def);
    }
    // `a.b.c`: a member of what the binding `a`, or `a.b`, holds.
    let segments: Vec<&Arc<str>> = name
        .qualifiers
        .iter()
        .chain(std::iter::once(&name.name))
        .collect();
    for split in (1..segments.len()).rev() {
        let head = RefName {
            qualifiers: segments[..split - 1].iter().map(|s| (*s).clone()).collect(),
            name: segments[split - 1].clone(),
        };
        if let Resolution::Def(def) = resolve_type_name(db, ws, module, head) {
            let mut t = typeof_def(db, ws, def);
            for member in &segments[split..] {
                let index = ty(db, TyKind::Literal(Lit::Str((*member).clone())));
                t = indexed_access(db, ws, t, index);
            }
            return t;
        }
    }
    invalid(db, "typeof a name that resolves to nothing")
}

/// The type of the value binding `def`. Cycle-safe: `const a = b; const b =
/// a` converges on [`Invalid::Cyclic`].
#[salsa::tracked(cycle_result = typeof_cycle)]
fn typeof_def<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, def: Def<'db>) -> Ty<'db> {
    let items = crate::file::module_items(db, def.module(db));
    // The value declaration of the name, which `Def::decl` would pass over
    // for a type of the same name.
    let value = items
        .decls
        .iter()
        .filter(|d| d.name == *def.name(db))
        .find(|d| {
            matches!(
                d.kind,
                DeclKind::Var { .. }
                    | DeclKind::Function
                    | DeclKind::Enum { .. }
                    | DeclKind::Class { .. }
            )
        });
    match value.map(|d| &d.kind) {
        Some(DeclKind::Var { typ: Some(expr) }) => {
            resolve_type_expr(db, ws, def.module(db), expr, &Env::default())
        }
        Some(DeclKind::Var { typ: None }) => invalid(
            db,
            "typeof a binding whose type is neither written down nor a literal's",
        ),
        Some(DeclKind::Function) => ty(db, TyKind::Function),
        // The enum's object: a property for each member, holding its value.
        Some(DeclKind::Enum { members }) => ty(
            db,
            TyKind::Object(ObjectTy {
                fields: members
                    .iter()
                    .map(|m| TyField {
                        name: m.name.clone(),
                        optional: false,
                        typ: enum_value(db, &m.value),
                        doc: None,
                        sensitive: false,
                    })
                    .collect(),
                index: None,
            }),
        ),
        Some(_) => invalid(db, "typeof a class"),
        None => invalid(db, "typeof a type, not a value"),
    }
}

fn typeof_cycle<'db>(
    db: &'db dyn salsa::Database,
    _id: salsa::Id,
    _ws: TsWorkspace,
    _def: Def<'db>,
) -> Ty<'db> {
    Ty::new(db, TyKind::Invalid(Invalid::Cyclic))
}

/// The literal the member `member` of enum `def` holds, if `def` is an enum
/// with such a member.
fn enum_member<'db>(
    db: &'db dyn salsa::Database,
    _ws: TsWorkspace,
    def: Def<'db>,
    member: &str,
) -> Option<Ty<'db>> {
    let decl = def.decl(db)?;
    let DeclKind::Enum { members } = &decl.kind else {
        return None;
    };
    let m = members.iter().find(|m| &*m.name == member)?;
    Some(enum_value(db, &m.value))
}

/// The literal type of an enum member's value.
fn enum_value<'db>(db: &'db dyn salsa::Database, value: &EnumValue) -> Ty<'db> {
    match value {
        EnumValue::Str(s) => ty(db, TyKind::Literal(Lit::Str(s.clone()))),
        EnumValue::Num(n) => ty(db, TyKind::Literal(Lit::Num(*n as f64))),
        EnumValue::Opaque => invalid(db, "computed enum member"),
    }
}

/// Expands to a structural fixpoint: [`TyKind::Named`] chains are followed
/// and object intersections merged, so the result is directly usable for
/// structure (fields, keys). Marker recognition must happen *before* calling
/// this — expansion erases Named identity.
///
/// A type operator left unapplied ([`TyKind::Deferred`]) is applied. A type
/// still up to a type parameter nothing bound — the parameter itself, an
/// undecided conditional type, an operator waiting for it — has no
/// structure, and is returned as it is.
///
/// Cycle-safe: an alias cycle converges on [`Invalid::Cyclic`].
#[salsa::tracked(cycle_result = concrete_cycle)]
pub fn concrete<'db>(db: &'db dyn salsa::Database, ws: TsWorkspace, t: Ty<'db>) -> Ty<'db> {
    match t.kind(db) {
        TyKind::Named { .. } => {
            let expanded = underlying(db, ws, t);
            concrete(db, ws, expanded)
        }
        TyKind::Deferred { module, expr, env } => {
            // It waits for a type parameter.
            if env.iter().any(|b| has_param(db, b.typ)) {
                return t;
            }
            let env = Env {
                bindings: env.into_iter().map(|b| (b.name, b.typ)).collect(),
                lazy: false,
            };
            let applied = resolve_type_expr(db, ws, module, &expr, &env);
            // One that is its own operand never ends.
            if applied == t {
                return t;
            }
            concrete(db, ws, applied)
        }
        TyKind::Intersection(parts) => {
            let mut obj = ObjectTy::default();
            let mut rest: Vec<Ty> = Vec::new();
            for part in parts {
                match concrete(db, ws, part).kind(db) {
                    TyKind::Object(part_obj) => merge_object(&mut obj, part_obj),
                    _ => rest.push(part),
                }
            }
            if rest.is_empty() {
                ty(db, TyKind::Object(obj))
            } else if obj.fields.is_empty() && obj.index.is_none() && rest.len() == 1 {
                concrete(db, ws, rest[0])
            } else {
                // A non-object component survives: keep the intersection
                // (the consumer may recognize marker components).
                let mut parts = rest;
                if !(obj.fields.is_empty() && obj.index.is_none()) {
                    parts.push(ty(db, TyKind::Object(obj)));
                }
                ty(db, TyKind::Intersection(parts))
            }
        }
        _ => t,
    }
}

fn concrete_cycle<'db>(
    db: &'db dyn salsa::Database,
    _id: salsa::Id,
    _ws: TsWorkspace,
    _t: Ty<'db>,
) -> Ty<'db> {
    Ty::new(db, TyKind::Invalid(Invalid::Cyclic))
}
