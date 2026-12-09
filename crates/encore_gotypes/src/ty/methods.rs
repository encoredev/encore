//! Method sets, with promotion through embedded fields — also absent from
//! v2 (its `InterfaceType` carried raw AST and a `TODO`).
//!
//! Same shape as field promotion: one BFS per root type with an explicit
//! visited set, reading `method_index` and `own_fields` of each visited
//! type — never a recursive query, so embedding cycles terminate.
//!
//! One documented approximation: promotion does not model Go's
//! value-vs-pointer method-set distinction (every method is promoted, with
//! its receiver's pointer-ness recorded on the [`Method`]). Nothing this
//! crate serves needs method-set *precision* — consumers look methods up by
//! name on a type they already hold — and modelling addressability without
//! expression types would be theater.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use crate::defs::{Def, method_index};
use crate::items::DeclSyntax;

use super::{Signature, Ty, TyKind, def_type, lower::underlying};

/// One method of a type's method set.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct Method<'db> {
    pub name: Arc<str>,
    /// The declaring [`Def`], for a concrete method; `None` for an
    /// interface's method.
    pub def: Option<Def<'db>>,
    /// The method's signature type ([`TyKind::Signature`]), receiver
    /// excluded, type arguments substituted.
    pub sig: Ty<'db>,
    /// Whether the receiver is a pointer (`func (s *S) …`).
    pub pointer_receiver: bool,
    /// Promotion depth: 0 for the type's own methods.
    pub depth: u32,
}

/// The method set of a type: its own methods plus those promoted through
/// embedded fields (for a struct) or embedded interfaces (for an
/// interface), with Go's shadowing and same-depth-ambiguity rules.
#[salsa::tracked(returns(ref))]
pub fn method_set<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Vec<Method<'db>> {
    let mut out: Vec<Method<'db>> = Vec::new();
    let mut taken: HashSet<Arc<str>> = HashSet::new();
    let mut visited: HashSet<Def<'db>> = HashSet::new();
    let mut frontier: Vec<Ty<'db>> = vec![ty];

    for depth in 0..64u32 {
        if frontier.is_empty() {
            break;
        }
        let mut candidates: BTreeMap<Arc<str>, Vec<Method<'db>>> = BTreeMap::new();
        let mut next: Vec<Ty<'db>> = Vec::new();

        for current in frontier.drain(..) {
            let current = strip_pointer(db, current);
            if let TyKind::Named { def, .. } = current.kind(db)
                && !visited.insert(def)
            {
                continue;
            }
            collect(db, current, depth, &mut candidates, &mut next);
        }

        for (name, mut methods) in candidates {
            // Shallower shadows deeper; same-depth ambiguity cancels and
            // stays claimed, as with fields.
            if taken.insert(name) && methods.len() == 1 {
                out.push(methods.pop().expect("one candidate"));
            }
        }
        frontier = next;
    }
    out
}

/// One type's own contribution at `depth`: declared methods (for a named
/// type), interface methods, and the embedded types forming the next depth.
fn collect<'db>(
    db: &'db dyn salsa::Database,
    ty: Ty<'db>,
    depth: u32,
    candidates: &mut BTreeMap<Arc<str>, Vec<Method<'db>>>,
    next: &mut Vec<Ty<'db>>,
) {
    if let TyKind::Named { def, args } = ty.kind(db) {
        // Declared methods, from the package's method index by receiver name.
        if let Some(methods) = method_index(db, def.package(db)).get(&def.key(db).name) {
            for &mdef in methods {
                let pointer = match &**mdef.syntax(db) {
                    DeclSyntax::Func(f) => f.receiver.as_ref().is_some_and(|r| r.pointer),
                    _ => false,
                };
                let sig = super::lower::substitute(db, def_type(db, mdef), &args);
                candidates
                    .entry(mdef.key(db).name.clone())
                    .or_default()
                    .push(Method {
                        name: mdef.key(db).name.clone(),
                        def: Some(mdef),
                        sig,
                        pointer_receiver: pointer,
                        depth,
                    });
            }
        }
    }

    // What the type's underlying shape contributes: struct embeds recurse,
    // interface methods join directly.
    let expanded = underlying(db, ty);
    match expanded.kind(db) {
        TyKind::Struct(fields) => {
            for field in fields.iter().filter(|f| f.embedded) {
                next.push(field.ty);
            }
        }
        TyKind::Interface(iface) => {
            for m in &iface.methods {
                candidates.entry(m.name.clone()).or_default().push(Method {
                    name: m.name.clone(),
                    def: None,
                    sig: Ty::new(db, TyKind::Signature(Signature::clone(&m.sig))),
                    pointer_receiver: false,
                    depth,
                });
            }
            for &embed in &iface.embeds {
                next.push(embed);
            }
        }
        _ => {}
    }
}

fn strip_pointer<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> Ty<'db> {
    match ty.kind(db) {
        TyKind::Pointer(elem) => elem,
        _ => ty,
    }
}
