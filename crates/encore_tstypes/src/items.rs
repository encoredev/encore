//! The lowered module: imports, exports, and type-level declarations as
//! plain, span-free data.
//!
//! The oxc AST is arena-allocated and cannot live in salsa, so [`crate::parse`]
//! eagerly reduces a module to this form. The invariant mirrored from
//! `encore_gotypes::items`: **an [`ItemTree`] contains no statements and no
//! positions**, so an edit to a function body re-runs no semantic query.
//! Positions live in their own query, joined by [`DeclKey`].
//!
//! [`TypeExpr`] is *syntax*, faithfully lowered: `Foo` stays a reference, and
//! nothing is resolved or evaluated here. Resolution — names to declarations,
//! utility types to their expansions — is [`crate::ty`]'s job.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Identifies a declaration within its module: the index into
/// [`ItemTree::decls`]. Stable across cosmetic edits only by virtue of the
/// item tree itself backdating; positions are re-fetched fresh every edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeclKey(pub u32);

/// A byte range in the module's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    pub start: u32,
    pub end: u32,
}

/// The lowered module.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemTree {
    pub imports: Vec<Import>,
    pub reexports: Vec<Reexport>,
    /// The string-literal specifiers of dynamic `import("…")` and CommonJS
    /// `require("…")` calls, wherever they appear, in source order. Module
    /// edges like `imports`, recorded so that a module's dependency set is
    /// complete; the calls themselves (statements) are not.
    pub dynamic_imports: Vec<Arc<str>>,
    /// `export { A, B as C }` clauses referring to local declarations.
    pub export_clauses: Vec<ExportClause>,
    pub decls: Vec<Decl>,
}

/// One `import ... from "specifier"` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub specifier: Arc<str>,
    pub bindings: Vec<ImportBinding>,
}

/// One name an import declaration binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportBinding {
    /// `import { imported as local }`.
    Named { local: Arc<str>, imported: Arc<str> },
    /// `import local from "..."`.
    Default { local: Arc<str> },
    /// `import * as local from "..."`.
    Namespace { local: Arc<str> },
}

/// A re-export: `export ... from "specifier"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reexport {
    /// `export { imported as exported } from "..."`.
    Named {
        specifier: Arc<str>,
        imported: Arc<str>,
        exported: Arc<str>,
    },
    /// `export * from "..."`.
    Star { specifier: Arc<str> },
    /// `export * as name from "..."`.
    StarAs { specifier: Arc<str>, name: Arc<str> },
}

/// `export { local as exported }` (no specifier: refers to local decls).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportClause {
    pub local: Arc<str>,
    pub exported: Arc<str>,
}

/// One top-level declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    pub key: DeclKey,
    pub name: Arc<str>,
    /// Declared with the `export` keyword (default exports included).
    pub exported: bool,
    /// The declaration's doc comment, when it has one. Part of the item tree
    /// because it is part of what the declaration *means* to a consumer: a
    /// named type's doc travels into the metadata beside its schema.
    pub doc: Option<Arc<str>>,
    pub kind: DeclKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclKind {
    Interface {
        type_params: Vec<TypeParam>,
        extends: Vec<TypeExpr>,
        shape: ObjectShape,
    },
    TypeAlias {
        type_params: Vec<TypeParam>,
        expr: TypeExpr,
    },
    Enum {
        members: Vec<EnumMember>,
    },
    /// Classes participate in schemas through their property declarations.
    Class {
        type_params: Vec<TypeParam>,
        shape: ObjectShape,
    },
    /// A `const`/`let`/`var` binding: the type annotation when present.
    /// (Initializer *values* are the consumer's business — it walks its own
    /// AST; this layer keeps declarations only.)
    Var {
        typ: Option<TypeExpr>,
    },
    /// A function declaration. Registered for name resolution; signatures are
    /// read by the consumer from its own AST walk.
    Function,
}

/// A generic type parameter on a declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeParam {
    pub name: Arc<str>,
    pub default: Option<TypeExpr>,
}

/// One enum member. Auto-numbered members carry their computed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumMember {
    pub name: Arc<str>,
    pub value: EnumValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnumValue {
    Str(Arc<str>),
    Num(i64),
    /// An initializer this layer does not evaluate (computed members).
    Opaque,
}

/// A reference to a (possibly qualified) type name: `Foo` or `ns.Foo`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefName {
    /// Qualifier segments, outermost first (`a.b.C` → `["a", "b"]`).
    pub qualifiers: Vec<Arc<str>>,
    pub name: Arc<str>,
}

impl RefName {
    pub fn plain(name: impl Into<Arc<str>>) -> Self {
        RefName {
            qualifiers: Vec::new(),
            name: name.into(),
        }
    }
}

/// A type expression, as written. Nothing here is resolved.
///
/// Hashable, as a type whose evaluation waits for a type parameter keeps
/// its expression (`ty::TyKind::Deferred`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeExpr {
    /// `string`, `number`, `null`, `undefined`, ...
    Keyword(Keyword),
    /// `"foo"`, `42`, `true` (literal types).
    Lit(Lit),
    /// `Foo`, `ns.Foo`, `Foo<A, B>`.
    Ref { name: RefName, args: Vec<TypeExpr> },
    /// `A | B`.
    Union(Vec<TypeExpr>),
    /// `A & B`.
    Intersection(Vec<TypeExpr>),
    /// `T[]`.
    Array(Box<TypeExpr>),
    /// `[A, B?, ...C[]]`.
    Tuple(Vec<TupleElem>),
    /// `{ a: string; [key: string]: number }`.
    Object(ObjectShape),
    /// `keyof T`.
    Keyof(Box<TypeExpr>),
    /// `typeof name`.
    Typeof(RefName),
    /// `T[K]`.
    IndexedAccess {
        obj: Box<TypeExpr>,
        index: Box<TypeExpr>,
    },
    /// `{ [K in Keys]: V }` with optional `?`/`readonly` modifiers.
    Mapped {
        param: Arc<str>,
        in_expr: Box<TypeExpr>,
        /// `as` clause, when present.
        name_expr: Option<Box<TypeExpr>>,
        value: Box<TypeExpr>,
        optional: MappedModifier,
    },
    /// `A extends B ? C : D`.
    Conditional {
        check: Box<TypeExpr>,
        extends: Box<TypeExpr>,
        then: Box<TypeExpr>,
        otherwise: Box<TypeExpr>,
    },
    /// `infer U`, within a conditional type's `extends`.
    Infer(Arc<str>),
    /// A function/constructor type. Opaque to schemas.
    Function,
    /// Anything this layer does not model (template literal types, import
    /// types, ...). Carries a label for diagnostics.
    Unsupported(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappedModifier {
    None,
    /// `?` — adds optionality.
    Optional,
    /// `-?` — removes optionality.
    RemoveOptional,
}

/// The keyword types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Keyword {
    Any,
    String,
    Boolean,
    Number,
    Object,
    BigInt,
    Symbol,
    Undefined,
    Null,
    Void,
    Unknown,
    Never,
}

/// A literal in a literal type.
#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    Str(Arc<str>),
    /// Numeric literal. Stored as f64 like the source semantics; NaN never
    /// appears in literal types.
    Num(f64),
    Bool(bool),
}

impl Eq for Lit {}

impl std::hash::Hash for Lit {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Lit::Str(s) => {
                0u8.hash(state);
                s.hash(state);
            }
            Lit::Num(n) => {
                1u8.hash(state);
                n.to_bits().hash(state);
            }
            Lit::Bool(b) => {
                2u8.hash(state);
                b.hash(state);
            }
        }
    }
}

/// One tuple element.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TupleElem {
    pub typ: TypeExpr,
    pub optional: bool,
    /// `...T[]` rest element.
    pub rest: bool,
}

/// An object type's members.
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct ObjectShape {
    pub fields: Vec<FieldDef>,
    pub index_sigs: Vec<IndexSig>,
    /// Members skipped by structural schema lowering, such as methods or
    /// computed properties. Consumers requiring a complete shape reject it.
    pub unmodeled_members: bool,
}

/// One named field.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldDef {
    pub name: FieldName,
    pub optional: bool,
    pub typ: TypeExpr,
    /// The field's doc comment, when present. Lives here rather than in a
    /// position-keyed index so that it follows the type into derived schemas
    /// (`Pick`, intersections, aliases) — see the firewall note in
    /// [`crate::file`].
    pub doc: Option<Arc<str>>,
    /// An `@sensitive` JSDoc tag on an interface or type literal property.
    pub sensitive: bool,
}

/// A field's name as written.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FieldName {
    Ident(Arc<str>),
    /// A string-literal key (may contain characters an identifier cannot).
    Str(Arc<str>),
    /// A numeric key.
    Num(Arc<str>),
}

impl FieldName {
    pub fn as_str(&self) -> &str {
        match self {
            FieldName::Ident(s) | FieldName::Str(s) | FieldName::Num(s) => s,
        }
    }
}

/// `[key: K]: V`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IndexSig {
    pub key: TypeExpr,
    pub value: TypeExpr,
}
