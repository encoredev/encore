//! Defs: the unit of static identity.
//!
//! A [`Def`] is one package-level declaration. It is what "object tracking"
//! tracks: a resource *is* its `Def`, a reference resolves *to* a `Def`, and
//! nothing follows values through assignments.
//!
//! # Identity survives every edit that doesn't touch the declaration
//!
//! Identity is `(package, key)` — the [`DefKey`] being span-free and
//! index-free (`(kind, receiver, name, disambiguator)`). Everything else is a
//! `#[tracked]` field with its own dependency edge:
//!
//! - `syntax` — the span-free, body-free [`DeclSyntax`]. Every type-layer
//!   query reads *only* this, which is what makes a function body edit re-run
//!   no type query anywhere.
//! - `doc` / `field_docs` / `directives` — from the documentary views, so a
//!   doc-prose edit dirties only doc consumers and a `//x:y` pragma edit only
//!   directive consumers.
//! - `full_range` / `name_range` — fresh positions, dirtied by every edit;
//!   nothing semantic reads them.
//! - `file` — a `#[tracked]` field rather than identity, so moving a
//!   declaration between files of one package updates the `Def` instead of
//!   destroying and recreating it.
//!
//! [`package_defs`] is **the barrier**: it re-runs on any edit to any file of
//! its package (it joins fresh positions), but it is a pure join — and its
//! output, the `Vec<Def>`, compares equal whenever the *set* of declarations
//! is unchanged, so everything reading the set backdates.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::file::GoFile;
use crate::items::{
    DeclSyntax, DefKey, DefKind, Range, doc_index, field_doc_index, item_tree, positions,
    pragma_index,
};
use crate::pkg::Package;

/// One package-level declaration. See the module docs for the identity rules.
#[salsa::tracked(debug)]
pub struct Def<'db> {
    // ---- identity: bare fields, hashed by salsa ----
    pub package: Package<'db>,
    #[returns(ref)]
    pub key: DefKey,

    // ---- independent dependency edges ----
    /// The span-free lowering of this declaration. The only field the type
    /// layer reads.
    #[tracked]
    #[returns(ref)]
    pub syntax: Arc<DeclSyntax>,
    /// The file declaring it — needed to resolve the declaration's type
    /// expressions against that file's imports.
    #[tracked]
    pub file: GoFile<'db>,
    /// The doc comment's text (pragma lines included).
    #[tracked]
    #[returns(ref)]
    pub doc: Option<Arc<str>>,
    /// For a type declared as a struct literal, its fields' doc comments, in
    /// the order of [`crate::ty::own_fields`]; empty when none has one.
    #[tracked]
    #[returns(ref)]
    pub field_docs: Vec<Option<Arc<str>>>,
    /// The `//x:y` pragma lines of the doc comment, `//` stripped. The edge
    /// directive discovery hangs off.
    #[tracked]
    #[returns(ref)]
    pub directives: Vec<Arc<str>>,
    /// The whole declaration's current range, file-local.
    #[tracked]
    pub full_range: Range,
    /// The declared name's current range, file-local.
    #[tracked]
    pub name_range: Range,
}

/// Every declaration of a package — **the creator** of [`Def`]s, and the
/// invalidation barrier.
///
/// Re-runs on any edit to any file in the package; that is its job. The keys
/// are per-file, so a name declared in two files (illegal Go) is
/// re-disambiguated across the package — deterministically, files being in
/// name order — rather than silently merged.
#[salsa::tracked(returns(ref))]
pub fn package_defs<'db>(db: &'db dyn salsa::Database, pkg: Package<'db>) -> Vec<Def<'db>> {
    let mut out = Vec::new();
    let mut seen: BTreeMap<DefKey, u32> = BTreeMap::new();

    for &file in pkg.files(db) {
        let tree = item_tree(db, file);
        let ranges: BTreeMap<_, _> = positions(db, file).iter().cloned().collect();
        let docs: BTreeMap<_, _> = doc_index(db, file).iter().cloned().collect();
        let field_docs: BTreeMap<_, _> = field_doc_index(db, file).iter().cloned().collect();
        let pragmas: BTreeMap<_, _> = pragma_index(db, file).iter().cloned().collect();

        for (key, syntax) in &tree.decls {
            // Lift the per-file disambiguator to a per-package one.
            let mut pkg_key = key.clone();
            pkg_key.disambiguator = 0;
            let n = seen
                .entry(pkg_key.clone())
                .and_modify(|n| *n += 1)
                .or_insert(0);
            pkg_key.disambiguator = *n;

            let range = ranges.get(key).cloned();
            out.push(Def::new(
                db,
                pkg,
                pkg_key,
                syntax.clone(),
                file,
                docs.get(key).cloned().flatten(),
                field_docs.get(key).cloned().unwrap_or_default(),
                pragmas.get(key).cloned().unwrap_or_default(),
                range.as_ref().map(|r| r.full).unwrap_or(Range::new(0, 0)),
                range.as_ref().map(|r| r.name).unwrap_or(Range::new(0, 0)),
            ));
        }
    }
    out
}

/// A package's scope: name → the [`Def`] it denotes. A newtype because
/// salsa's blanket `Update` impls cannot see through the map's `Arc<str>`
/// keys; equality is by contents (`Def` compares by id), which is exactly
/// the fallback semantics spelled out by hand below.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageScope<'db>(pub Arc<BTreeMap<Arc<str>, Def<'db>>>);

impl<'db> std::ops::Deref for PackageScope<'db> {
    type Target = BTreeMap<Arc<str>, Def<'db>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// SAFETY: Standard hand-written `Update`: overwrite `*old` and report change
// via `PartialEq`. The contents are `Arc<str>` keys and `Def` ids, both of
// which compare by value with no interior references into old revisions.
unsafe impl salsa::Update for PackageScope<'_> {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if *old == new_value {
            false
        } else {
            *old = new_value;
            true
        }
    }
}

/// A package's *scope*: name → the [`Def`] it denotes, for package-scope
/// names. Methods are not package-scope — they belong to their receiver's
/// type and live in [`method_index`].
///
/// Backdates unless the set of package-scope names (or which `Def` a name
/// maps to) changed: an edit inside any declaration leaves it equal.
#[salsa::tracked(returns(ref))]
pub fn package_scope<'db>(db: &'db dyn salsa::Database, pkg: Package<'db>) -> PackageScope<'db> {
    let mut out = BTreeMap::new();
    for &def in package_defs(db, pkg) {
        let key = def.key(db);
        if key.kind == DefKind::Method {
            continue;
        }
        // First declaration wins; a redeclaration (disambiguator > 0) is
        // illegal Go and must not displace the name it collides with.
        out.entry(key.name.clone()).or_insert(def);
    }
    PackageScope(Arc::new(out))
}

/// A package's methods, by receiver type name. Same newtype rationale as
/// [`PackageScope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodIndex<'db>(pub Arc<BTreeMap<Arc<str>, Vec<Def<'db>>>>);

impl<'db> std::ops::Deref for MethodIndex<'db> {
    type Target = BTreeMap<Arc<str>, Vec<Def<'db>>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// SAFETY: as for `PackageScope`.
unsafe impl salsa::Update for MethodIndex<'_> {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if *old == new_value {
            false
        } else {
            *old = new_value;
            true
        }
    }
}

/// A package's methods, grouped by receiver type name.
#[salsa::tracked(returns(ref))]
pub fn method_index<'db>(db: &'db dyn salsa::Database, pkg: Package<'db>) -> MethodIndex<'db> {
    let mut out: BTreeMap<Arc<str>, Vec<Def<'db>>> = BTreeMap::new();
    for &def in package_defs(db, pkg) {
        let key = def.key(db);
        if key.kind == DefKind::Method {
            out.entry(key.receiver.clone()).or_default().push(def);
        }
    }
    MethodIndex(Arc::new(out))
}
