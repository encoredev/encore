//! Struct fields, including Go's embedded-field promotion — which v2 did not
//! do at all (it silently dropped embedded fields, `schema_parser.go:162-167`).
//!
//! Promotion is Go's depth-ordered rule: a shallower field shadows a deeper
//! one, and two candidates at the *same* depth cancel — the name is not
//! promoted at all. Implemented as one BFS per root type with an explicit
//! visited set, reading only `own_fields` of each visited type — never a
//! recursive query — so embedding cycles (`type A struct{ B }; type B
//! struct{ A }`, illegal Go but must not hang) terminate on the visited set,
//! with a depth cap as the backstop.

use std::collections::{BTreeMap, HashSet};

use crate::defs::Def;

use super::{Field, Ty, TyKind, lower::underlying};

/// The fields a struct type *declares*, embedded entries included (carrying
/// their promoted name and `embedded: true`). Empty for a non-struct.
///
/// Type arguments are already substituted: `own_fields` of
/// `List[int]` sees `int` where the declaration wrote `T`.
#[salsa::tracked(returns(ref))]
pub fn own_fields<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Vec<Field<'db>> {
    let expanded = underlying(db, ty);
    match expanded.kind(db) {
        TyKind::Struct(fields) => fields,
        _ => Vec::new(),
    }
}

/// The *effective* field set of a struct type: its own fields plus every
/// promoted field, with Go's shadowing and same-depth-ambiguity rules
/// applied. Own fields keep declaration order; promoted fields follow in
/// depth-then-name order.
#[salsa::tracked(returns(ref))]
pub fn promoted_fields<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Vec<Field<'db>> {
    let mut out: Vec<Field<'db>> = Vec::new();
    let mut taken: HashSet<std::sync::Arc<str>> = HashSet::new();

    // Depth 0: the type's own fields. Embedded entries are still *fields* at
    // their own name (Go: the embedded field itself is addressable by its
    // promoted name) — and also the roots of the next depth.
    let own = own_fields(db, ty);
    for field in own {
        if taken.insert(field.name.clone()) {
            out.push(field.clone());
        }
    }

    let mut frontier: Vec<Ty<'db>> = own.iter().filter(|f| f.embedded).map(|f| f.ty).collect();
    let mut visited: HashSet<Option<Def<'db>>> = HashSet::new();

    // Then breadth-first: all of depth N's candidates are weighed together,
    // because two at the same depth cancel each other.
    for _depth in 1..64u32 {
        if frontier.is_empty() {
            break;
        }
        let mut candidates: BTreeMap<std::sync::Arc<str>, Vec<Field<'db>>> = BTreeMap::new();
        let mut next: Vec<Ty<'db>> = Vec::new();

        for embedded in frontier.drain(..) {
            let inner = strip_pointer(db, embedded);
            // One visit per named type: an embedding cycle re-offers a type
            // it cannot re-promote. (An unnamed embedded type is illegal Go
            // and cannot recur, so it is simply processed.)
            if let Some(def) = named_def(db, inner)
                && !visited.insert(Some(def))
            {
                continue;
            }
            for field in own_fields(db, inner) {
                candidates
                    .entry(field.name.clone())
                    .or_default()
                    .push(field.clone());
                if field.embedded {
                    next.push(field.ty);
                }
            }
        }

        for (name, mut fields) in candidates {
            // Shadowed by a shallower field: not promoted. Ambiguous at this
            // depth: not promoted either — and the name stays claimed, since
            // Go does not let a deeper field resolve an ambiguity above it.
            if taken.insert(name) && fields.len() == 1 {
                out.push(fields.pop().expect("one candidate"));
            }
        }
        frontier = next;
    }
    out
}

/// The pointee, for pointer-embedded fields (`struct { *Base }`).
fn strip_pointer<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Ty<'db> {
    match ty.kind(db) {
        TyKind::Pointer(elem) => elem,
        _ => ty,
    }
}

/// The identity a visited-set entry keys on: the named type's [`Def`], or
/// `None` for unnamed types (which cannot recur).
fn named_def<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Option<Def<'db>> {
    match ty.kind(db) {
        TyKind::Named { def, .. } => Some(def),
        _ => None,
    }
}
