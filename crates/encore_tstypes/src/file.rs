//! One TypeScript module: reading it, parsing it, and the per-module
//! firewall queries.
//!
//! [`TsModule`] unifies the two places source comes from — the app's own
//! [`SourceFile`] inputs (LOW durability, edited constantly) and dependency
//! files read on demand through the [`Toolchain`]'s loader (HIGH durability,
//! immutable per session) — so every downstream query has exactly one key
//! type and inherits the right durability from whatever it actually read.
//!
//! The firewall mirrors `encore_gotypes`: [`module_items`] is span-free and
//! body-free, so it *backdates* on whitespace and body-only edits and nothing
//! semantic re-runs; positions come only from [`positions`], fresh on every
//! edit, joined by [`DeclKey`](crate::items::DeclKey).
//!
//! Doc comments are the one kind of trivia the item tree keeps, because they are
//! *output*: a declaration's and a field's doc travel into the metadata beside
//! their schema, and they must follow the type through the places a schema is
//! derived rather than declared (a `Pick<User, "id">` keeps `User`'s field
//! docs). The cost is that editing a doc comment is a declaration edit as far as
//! backdating is concerned — it flows through, where a whitespace edit does
//! not. If that ever costs more than it is worth, the escape hatch is the route
//! `encore_parser`'s resource walk takes: keep docs beside [`positions`], fresh
//! per edit, and give up docs on derived schemas.

use std::sync::Arc;

use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

use crate::input::{SourceFile, Toolchain};
use crate::items::{DeclKey, ItemTree, Range};
use crate::lower;

/// A TypeScript module the graph can read: an app input, or a dependency
/// file read through the toolchain's loader. Interned so `parse` has one
/// key type.
#[salsa::interned(debug)]
pub struct TsModule<'db> {
    #[returns(ref)]
    pub origin: ModuleOrigin,
}

/// Where a [`TsModule`]'s text comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ModuleOrigin {
    /// One of the app's own files — a mutable salsa input.
    App(SourceFile),
    /// A dependency file (under `node_modules`), read on demand. Carries the
    /// toolchain so the read is keyed by — and depends on — the session
    /// state that made the path meaningful.
    Dep {
        toolchain: Toolchain,
        path: Arc<str>,
    },
}

impl<'db> TsModule<'db> {
    /// The module's path as the workspace names it.
    pub fn path(self, db: &'db dyn salsa::Database) -> Arc<str> {
        match self.origin(db) {
            ModuleOrigin::App(sf) => sf.path(db).clone(),
            ModuleOrigin::Dep { path, .. } => path.clone(),
        }
    }

    /// The directory containing the module, for resolving its imports.
    pub fn dir(self, db: &'db dyn salsa::Database) -> Arc<str> {
        let path = self.path(db);
        match path.rfind('/') {
            Some(idx) => path[..idx].into(),
            None => "".into(),
        }
    }
}

/// The text of a module, wherever it comes from.
///
/// For an app file this is the input's text (LOW durability). For a
/// dependency file it is a *memoized impure read*: sound because installed
/// dependency source is immutable for the life of a `Toolchain` (see the
/// INVARIANT on [`Toolchain::loader`]), and HIGH durability, so an app edit
/// revalidates it in O(1) without touching disk.
#[salsa::tracked(returns(ref))]
pub fn module_text<'db>(db: &'db dyn salsa::Database, m: TsModule<'db>) -> Option<Arc<str>> {
    match m.origin(db) {
        ModuleOrigin::App(sf) => Some(sf.text(db).clone()),
        ModuleOrigin::Dep { toolchain, path } => {
            // Reading `epoch` is what makes the otherwise-invisible disk
            // dependency an explicit edge: bumping it re-reads.
            let _ = toolchain.epoch(db);
            toolchain.loader(db).0.read(path)
        }
    }
}

/// A parsed, lowered module. Equality is **exact** (via the text hash) so
/// any edit propagates to [`positions`]; the span-ignoring firewall is one
/// level up, in [`module_items`].
#[derive(Debug, Clone)]
pub struct ParsedModule {
    pub items: Arc<ItemTree>,
    pub positions: Arc<[(DeclKey, Range)]>,
    /// Byte offsets of parse errors, for the consumer to diagnose. This
    /// layer analyzes whatever oxc recovered.
    pub errors: Arc<[u32]>,
    text_hash: u64,
}

impl PartialEq for ParsedModule {
    fn eq(&self, other: &Self) -> bool {
        self.text_hash == other.text_hash
    }
}

impl Eq for ParsedModule {}

// SAFETY: standard hand-written `Update` for a value type compared by
// `PartialEq`: replace on inequality, report whether it changed.
unsafe impl salsa::Update for ParsedModule {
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

/// Parses and lowers a module. Eager: the oxc tree is arena-allocated and
/// cannot live in salsa, so the whole reduction happens here and the tree is
/// dropped. Runs on every edit; the firewall is [`module_items`].
#[salsa::tracked(returns(ref))]
pub fn parse<'db>(db: &'db dyn salsa::Database, m: TsModule<'db>) -> ParsedModule {
    let Some(text) = module_text(db, m) else {
        return ParsedModule {
            items: Arc::new(ItemTree::default()),
            positions: Arc::new([]),
            errors: Arc::new([]),
            text_hash: 0,
        };
    };

    let text_hash = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    };

    let allocator = Allocator::default();
    // Parse everything as TSX-free TypeScript; `.d.ts` files parse fine
    // under the same source type.
    let source_type = SourceType::ts();
    let parsed = Parser::new(&allocator, text.as_ref(), source_type).parse();

    // Doc comments are trivia, so they come from the text beside the tree.
    let docs = crate::docs::DocComments::build(text.as_ref(), &parsed.program);
    let (items, positions) = lower::lower_program(&parsed.program, &docs);
    let errors: Vec<u32> = parsed
        .diagnostics
        .iter()
        .map(|e| e.labels.as_slice().first().map(|l| l.offset()).unwrap_or(0))
        .collect();

    ParsedModule {
        items: Arc::new(items),
        positions: positions.into(),
        errors: errors.into(),
        text_hash,
    }
}

/// The module's lowered items. **The firewall**: span-free and body-free, so
/// whitespace edits (and any edit that leaves the declarations untouched)
/// backdate here and no semantic query re-runs. Doc comments are part of a
/// declaration, so editing one is not such an edit — see the module docs.
#[salsa::tracked(returns(ref))]
pub fn module_items<'db>(db: &'db dyn salsa::Database, m: TsModule<'db>) -> Arc<ItemTree> {
    parse(db, m).items.clone()
}

/// Fresh per-declaration source ranges, by [`DeclKey`]. Never read positions
/// anywhere else: after backdating, [`module_items`] pins the *previous*
/// revision's value and must stay span-free.
#[salsa::tracked(returns(ref))]
pub fn positions<'db>(db: &'db dyn salsa::Database, m: TsModule<'db>) -> Arc<[(DeclKey, Range)]> {
    parse(db, m).positions.clone()
}
