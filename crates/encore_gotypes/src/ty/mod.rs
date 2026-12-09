//! The type layer: what a declaration's type *is*, at declaration level.
//!
//! [`Ty`] is interned, so a type is a `Copy` id, equality is identity, and
//! generic substitution memoizes — the hash-consing that replaces v2's
//! SHA-256 `TypeHash` cycle guard.
//!
//! # Named types carry identity, not contents
//!
//! `TyKind::Named` holds a [`Def`] and its type arguments — never the
//! definition's body. Expanding is a separate step ([`underlying`]), and that
//! rule is what makes recursive types (`type Node struct { Next *Node }`)
//! terminate with no cycle machinery at all: lowering a right-hand side never
//! lowers another right-hand side. The only true cycles left are *illegal
//! Go* — alias cycles, embedding cycles, const cycles — and each gets a
//! plain `cycle_result` fallback (an in-band `Invalid`), never fixpoint
//! iteration: fixpoints are for answers that refine monotonically, which is
//! dataflow, which this crate deliberately does not do.
//!
//! # In-band failure, never an error
//!
//! An unmodellable or unresolvable type is [`TyKind::Invalid`] — a value —
//! so one bad field discards nothing. The caller decides whether it matters,
//! and holds the `Def` whose ranges point at the source.

mod fields;
mod lower;
mod methods;

pub use fields::{own_fields, promoted_fields};
pub use lower::{TyCtx, def_type, lower_type_expr, lower_type_expr_in, substitute, underlying};
pub use methods::{Method, method_set};

use std::sync::Arc;

use crate::defs::Def;

/// One struct field, as the type layer sees it. An embedded field carries
/// its *promoted name* (derived from its type — v2 dropped these outright)
/// and `embedded: true`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct Field<'db> {
    pub name: Arc<str>,
    pub ty: Ty<'db>,
    /// The struct tag's text, unquoted but unparsed — the consumer's job.
    pub tag: Option<Arc<str>>,
    pub embedded: bool,
}

/// A Go type, interned: a `Copy` handle whose equality is identity.
#[salsa::interned(debug)]
pub struct Ty<'db> {
    /// Returned by value: an interned field carrying the `'db` lifetime has
    /// no by-reference getter (the backing storage is lifetime-erased).
    pub kind: TyKind<'db>,
}

/// The shape of a [`Ty`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub enum TyKind<'db> {
    /// A defined type or alias: its [`Def`] plus type arguments. Identity,
    /// never contents — see the module docs.
    Named {
        def: Def<'db>,
        args: Vec<Ty<'db>>,
    },
    /// A reference to the enclosing declaration's type parameter.
    Param {
        index: u32,
        name: Arc<str>,
    },
    /// A predeclared type.
    Basic(Basic),
    Pointer(Ty<'db>),
    Slice(Ty<'db>),
    /// `[N]T`. `len: None` means the length exists but could not be
    /// evaluated — still an array, never silently a slice (v2 degraded it).
    Array {
        len: Option<u64>,
        elem: Ty<'db>,
    },
    Map {
        key: Ty<'db>,
        value: Ty<'db>,
    },
    /// A channel; direction dropped (nothing serializable travels one).
    Chan(Ty<'db>),
    /// A function type.
    Signature(Signature<'db>),
    /// An anonymous struct.
    Struct(Vec<Field<'db>>),
    /// An interface: named methods plus embedded types.
    Interface(Interface<'db>),
    /// A type this layer cannot model or resolve — a value, not an error.
    Invalid(Invalid),
}

/// A function type's shape. Parameter names live in the declaration's
/// [`DeclSyntax`](crate::items::DeclSyntax), not here — a signature *type*
/// has no names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct Signature<'db> {
    pub params: Vec<Ty<'db>>,
    pub results: Vec<Ty<'db>>,
    /// The last parameter is `...T`; its entry is the element type.
    pub variadic: bool,
}

/// An interface's shape, as far as this layer models one: enough to build
/// method sets, nothing more.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct Interface<'db> {
    pub methods: Vec<IfaceMethod<'db>>,
    pub embeds: Vec<Ty<'db>>,
}

/// One named method of an interface.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct IfaceMethod<'db> {
    pub name: Arc<str>,
    pub sig: Signature<'db>,
}

/// Why a type could not be produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::Update)]
pub enum Invalid {
    /// Syntax this layer does not model (a constraint union, a `BadExpr`).
    Unmodelled,
    /// A name that resolved to nothing.
    Unresolved,
    /// A `var`/`const` with no declared type — expression inference is
    /// deliberately out of scope.
    NoDeclaredType,
    /// An alias cycle (`type A = B; type B = A`) — illegal Go, reported by
    /// the compiler; this is the in-band fallback that keeps the query
    /// graph well-founded.
    Cyclic,
}

/// The predeclared types. `byte` and `rune` normalize to `Uint8`/`Int32`,
/// as `go/types` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::Update)]
pub enum Basic {
    Bool,
    String,
    Int,
    Int8,
    Int16,
    Int32,
    Int64,
    Uint,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Uintptr,
    Float32,
    Float64,
    Complex64,
    Complex128,
    /// The predeclared `error` interface. Modelled as a basic because every
    /// consumer treats it as one wire concept, and its method set never
    /// matters to anything this crate serves.
    Error,
    /// `any` / `interface{}` in predeclared position.
    Any,
    /// `comparable` — a constraint, usable only as one.
    Comparable,
}

impl Basic {
    /// The predeclared type a universe name denotes, if it is one.
    pub fn from_name(name: &str) -> Option<Basic> {
        Some(match name {
            "bool" => Basic::Bool,
            "string" => Basic::String,
            "int" => Basic::Int,
            "int8" => Basic::Int8,
            "int16" => Basic::Int16,
            "int32" | "rune" => Basic::Int32,
            "int64" => Basic::Int64,
            "uint" => Basic::Uint,
            "uint8" | "byte" => Basic::Uint8,
            "uint16" => Basic::Uint16,
            "uint32" => Basic::Uint32,
            "uint64" => Basic::Uint64,
            "uintptr" => Basic::Uintptr,
            "float32" => Basic::Float32,
            "float64" => Basic::Float64,
            "complex64" => Basic::Complex64,
            "complex128" => Basic::Complex128,
            "error" => Basic::Error,
            "any" => Basic::Any,
            "comparable" => Basic::Comparable,
            _ => return None,
        })
    }
}
