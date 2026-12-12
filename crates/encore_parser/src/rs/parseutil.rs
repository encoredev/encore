//! AST-walking helpers for discovering Encore resource declarations in Rust, the
//! analogue of [`crate::go::parseutil`]. Resources are module-scope `static`/
//! `const` items whose initializer is a constructor call resolving — through the
//! file's `use` table — to `encore::<module>::<Type>::new(...)`.
//!
//! Unlike Go (which keys on a flat `alias → import path` map), Rust `use` is
//! richer: a type can be reached by `use encore::pubsub;` then `pubsub::Topic`,
//! by `use encore::pubsub::Topic;` then `Topic`, by a rename, by a glob, or fully
//! qualified as `encore::pubsub::Topic`. [`UseTable`] resolves all of these to the
//! canonical path the tracked-constructor set keys on.

use std::collections::{HashMap, HashSet};

use syn::spanned::Spanned;
use syn::visit::{self, Visit};

/// The `use` imports of a file, resolving a local leading identifier to its
/// canonical path under the `encore` crate. Built by walking the file's
/// [`syn::ItemUse`] trees; [`UseTable::scoped`] adds an inline module's.
#[derive(Clone)]
pub struct UseTable {
    /// local name → canonical path segments (always starting with `encore`).
    map: HashMap<String, Vec<String>>,
    /// Glob prefixes (`use encore::pubsub::*;` → `["encore", "pubsub"]`).
    globs: Vec<Vec<String>>,
    /// The `encore::<module>`s the file names by fully-qualified path
    /// (`encore::objects::Bucket::new(…)`), which needs no `use`: the extern
    /// prelude puts `encore` in scope everywhere.
    qualified: HashSet<String>,
    /// The `encore::<module>`s the file's inline modules import, which
    /// [`UseTable::scoped`] resolves their declarations through.
    nested: HashSet<String>,
    /// Local names bound by non-`encore` `use` imports, so glob imports like
    /// `use encore::env::*;` cannot hijack them.
    shadowed: HashSet<String>,
    /// Local value names bound by `const`/`static` items in scope, so glob
    /// imports like `use encore::env::*;` cannot shadow them in value position
    /// without affecting type/module resolution.
    shadowed_values: HashSet<String>,
}

impl UseTable {
    /// Build the table from a file's `use` declarations. Only imports rooted at
    /// the `encore` crate are recorded (others can't name a tracked resource).
    pub fn build(file: &syn::File) -> Self {
        let mut t = UseTable {
            map: HashMap::new(),
            globs: Vec::new(),
            qualified: HashSet::new(),
            nested: HashSet::new(),
            shadowed: HashSet::new(),
            shadowed_values: HashSet::new(),
        };
        t.record_items(&file.items, None);
        let mut nested = UseTable {
            map: HashMap::new(),
            globs: Vec::new(),
            qualified: HashSet::new(),
            nested: HashSet::new(),
            shadowed: HashSet::new(),
            shadowed_values: HashSet::new(),
        };
        nested.walk_inline_modules(&file.items);
        t.nested = nested.referenced_modules();

        struct Qualified<'a>(&'a mut HashSet<String>);
        impl<'ast> Visit<'ast> for Qualified<'_> {
            fn visit_path(&mut self, path: &'ast syn::Path) {
                let mut segments = path.segments.iter();
                if let (Some(first), Some(module)) = (segments.next(), segments.next())
                    && first.ident == "encore"
                {
                    self.0.insert(format!("encore::{}", module.ident));
                }
                visit::visit_path(self, path);
            }
        }
        Qualified(&mut t.qualified).visit_file(file);
        t
    }

    /// The table in an inline module of `items`: its own imports over the
    /// enclosing module's. Rust has a module see its parent's imports only
    /// through `use super::*`, which is how a nested module usually starts;
    /// keeping them is that, and never resolves less than the parent does.
    pub fn scoped(&self, items: &[syn::Item]) -> Self {
        let mut t = self.clone();
        // Local non-encore imports and const/static items from an enclosing
        // module are not in scope in a child module unless explicitly imported.
        t.shadowed.clear();
        t.shadowed_values.clear();
        t.record_items(items, Some(&self.map));
        t
    }

    fn record_items(
        &mut self,
        items: &[syn::Item],
        parent_map: Option<&HashMap<String, Vec<String>>>,
    ) {
        for item in items {
            match item {
                syn::Item::Use(u) => self.walk_tree(&u.tree, Vec::new(), parent_map),
                syn::Item::Const(c) => {
                    self.shadowed_values.insert(c.ident.to_string());
                }
                syn::Item::Static(s) => {
                    self.shadowed_values.insert(s.ident.to_string());
                }
                _ => {}
            }
        }
    }

    /// Record the imports of every inline module among `items`, however deep.
    fn walk_inline_modules(&mut self, items: &[syn::Item]) {
        for item in items {
            let syn::Item::Mod(m) = item else { continue };
            let Some((_, inner)) = &m.content else {
                continue;
            };
            for item in inner {
                if let syn::Item::Use(u) = item {
                    self.walk_tree(&u.tree, Vec::new(), None);
                }
            }
            self.walk_inline_modules(inner);
        }
    }

    fn resolve_super(
        canon: Vec<String>,
        parent_map: Option<&HashMap<String, Vec<String>>>,
    ) -> Vec<String> {
        if canon.first().map(String::as_str) == Some("super")
            && let Some(parent) = canon
                .get(1)
                .and_then(|name| parent_map.and_then(|m| m.get(name)))
        {
            let mut resolved = parent.clone();
            resolved.extend(canon.iter().skip(2).cloned());
            return resolved;
        }
        canon
    }

    fn walk_tree(
        &mut self,
        tree: &syn::UseTree,
        prefix: Vec<String>,
        parent_map: Option<&HashMap<String, Vec<String>>>,
    ) {
        match tree {
            syn::UseTree::Path(p) => {
                let mut next = prefix;
                next.push(p.ident.to_string());
                self.walk_tree(&p.tree, next, parent_map);
            }
            syn::UseTree::Name(n) => {
                let mut canon = prefix;
                // `use a::b::{self}` names `a::b` itself.
                if n.ident != "self" {
                    canon.push(n.ident.to_string());
                }
                let local = canon.last().cloned().unwrap_or_default();
                self.record(local, Self::resolve_super(canon, parent_map));
            }
            syn::UseTree::Rename(r) => {
                let mut canon = prefix;
                if r.ident != "self" {
                    canon.push(r.ident.to_string());
                }
                self.record(r.rename.to_string(), Self::resolve_super(canon, parent_map));
            }
            syn::UseTree::Glob(_) => {
                let prefix = Self::resolve_super(prefix, parent_map);
                if prefix.first().map(String::as_str) == Some("encore") {
                    self.globs.push(prefix);
                }
            }
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.walk_tree(item, prefix.clone(), parent_map);
                }
            }
        }
    }

    fn record(&mut self, local: String, canon: Vec<String>) {
        if canon.first().map(String::as_str) == Some("encore") {
            self.shadowed.remove(&local);
            self.map.insert(local, canon);
        } else {
            // Not the SDK's, and in a nested module it shadows what the
            // enclosing one imported under the name (including any glob).
            self.map.remove(&local);
            self.shadowed.insert(local);
        }
    }

    /// The canonical candidate paths a written type path could resolve to. A
    /// fully-qualified `encore::…` path resolves to itself; a leading segment in
    /// the table expands to its canonical form; otherwise each in-scope glob
    /// prefix is tried (unless the leading name is shadowed by a non-`encore`
    /// binding).
    fn resolve(&self, segs: &[String]) -> Vec<Vec<String>> {
        let Some(first) = segs.first() else {
            return Vec::new();
        };
        if first == "encore" {
            return vec![segs.to_vec()];
        }
        if let Some(canon) = self.map.get(first) {
            let mut out = canon.clone();
            out.extend_from_slice(&segs[1..]);
            return vec![out];
        }
        if self.shadowed.contains(first) {
            return Vec::new();
        }
        self.globs
            .iter()
            .map(|g| {
                let mut out = g.clone();
                out.extend_from_slice(segs);
                out
            })
            .collect()
    }

    /// [`Self::resolve`], for the usage walk.
    pub(super) fn resolve_path(&self, segs: &[String]) -> Vec<Vec<String>> {
        self.resolve(segs)
    }

    /// Resolves a path in value position (e.g. a constant argument), refusing
    /// single-segment names shadowed by a local `const`/`static`.
    pub(super) fn resolve_value_path(&self, segs: &[String]) -> Vec<Vec<String>> {
        if segs.len() == 1 && self.shadowed_values.contains(&segs[0]) {
            return Vec::new();
        }
        self.resolve(segs)
    }

    /// Whether a leading name is an explicit `encore` import (not a glob, which
    /// would make every name look like one).
    pub(super) fn names_sdk(&self, first: &str) -> bool {
        self.map.contains_key(first)
    }

    /// The set of `encore::<module>` prefixes this file's imports reference — the
    /// Rust analogue of Go's imported-path set, used to gate extractors.
    pub fn referenced_modules(&self) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        let mut add = |segs: &[String]| {
            if segs.len() >= 2 && segs[0] == "encore" {
                out.insert(format!("{}::{}", segs[0], segs[1]));
            }
        };
        for canon in self.map.values() {
            add(canon);
        }
        for g in &self.globs {
            add(g);
        }
        out.extend(self.qualified.iter().cloned());
        out.extend(self.nested.iter().cloned());
        out
    }
}

/// A discovered `Type::new(...)` constructor call bound to a `static`/`const`,
/// with everything the resource extractors need, owned so it outlives the walk.
pub struct ConstructorRef {
    /// The constructor call node (cloned), used for its id and as the resource's
    /// constructor expression.
    pub call: syn::ExprCall,
    /// The resolved canonical type path, e.g. `["encore", "pubsub", "Topic"]`.
    pub type_path: Vec<String>,
    /// Positional call arguments.
    pub args: Vec<syn::Expr>,
    /// The `static`/`const` the result is bound to, if any.
    pub bind_name: Option<String>,
    /// Whether the call sits at module scope (a `static`/`const` item), not
    /// inside a function body.
    pub is_global: bool,
    /// The methods chained onto the constructor, in order: the declaration's
    /// options, as in `Database::new("db").migrations("./migrations")`. Empty
    /// for a call that is not a module-level declaration.
    pub chain: Vec<ChainCall>,
    /// That `static`/`const`'s declared type (`Config<Checkout>`,
    /// `CounterGroup<Plan>`), for a module scope declaration.
    pub ty: Option<syn::Type>,
    /// The `use` table in scope where this constructor appears (including any
    /// enclosing inline module's imports).
    pub uses: UseTable,
}

/// One method call chained onto a constructor.
pub struct ChainCall {
    pub method: String,
    pub args: Vec<syn::Expr>,
    /// The method call's span, from the constructor through its arguments.
    pub span: proc_macro2::Span,
}

impl ConstructorRef {
    /// The whole declaration: the constructor with any options chained onto it.
    pub fn decl_span(&self) -> proc_macro2::Span {
        self.chain
            .last()
            .map_or_else(|| self.call.span(), |outermost| outermost.span)
    }

    /// The constructed type's name (the last path segment), e.g. `"Topic"`.
    pub fn type_name(&self) -> &str {
        self.type_path.last().map(String::as_str).unwrap_or("")
    }
}

/// The constructors to track, keyed by canonical type path, e.g.
/// `("encore::pubsub::Topic", &["new"])`.
pub struct TrackedCtors<'a>(HashMap<&'a str, &'a [&'a str]>);

impl<'a> TrackedCtors<'a> {
    pub fn new(entries: &'a [(&'a str, &'a [&'a str])]) -> Self {
        Self(entries.iter().copied().collect())
    }

    fn matches(&self, type_path: &[String], func: &str) -> bool {
        let joined = type_path.join("::");
        self.0
            .get(joined.as_str())
            .is_some_and(|funcs| funcs.contains(&func))
    }
}

/// Walk `file` and collect every `static`/`const` initializer (and every call in
/// a function body, so misplaced resources can be diagnosed) whose constructor
/// resolves to a tracked `(type path, func)`. Every kind's options are methods
/// chained onto the constructor: a module-level initializer that is the
/// constructor followed by method calls is the declaration, with the calls in
/// [`ConstructorRef::chain`] for the extractor to read.
pub fn iter_chained_constructor_refs(
    file: &syn::File,
    uses: &UseTable,
    tracked: &TrackedCtors,
) -> Vec<ConstructorRef> {
    let mut refs = Vec::new();
    collect_global(&file.items, uses, tracked, &mut refs);

    // Every other tracked call — in a function body, a function-local static,
    // or a module-level initializer it does not make up alone (`static X: W =
    // wrap(Bucket::new(…))`) — is recorded as misplaced, so the resource is
    // diagnosed rather than silently dropped.
    let global: std::collections::HashSet<(usize, usize)> = refs
        .iter()
        .map(|r| {
            let range = r.call.span().byte_range();
            (range.start, range.end)
        })
        .collect();
    struct Misplaced<'a> {
        uses: &'a UseTable,
        /// The tables of the inline modules being walked, innermost last.
        scopes: Vec<UseTable>,
        tracked: &'a TrackedCtors<'a>,
        global: &'a std::collections::HashSet<(usize, usize)>,
        refs: &'a mut Vec<ConstructorRef>,
    }
    impl Misplaced<'_> {
        fn uses(&self) -> &UseTable {
            self.scopes.last().unwrap_or(self.uses)
        }
    }
    impl Visit<'_> for Misplaced<'_> {
        fn visit_item_mod(&mut self, item: &syn::ItemMod) {
            let Some((_, items)) = &item.content else {
                return;
            };
            let scoped = self.uses().scoped(items);
            self.scopes.push(scoped);
            visit::visit_item_mod(self, item);
            self.scopes.pop();
        }

        fn visit_expr_call(&mut self, call: &syn::ExprCall) {
            let range = call.span().byte_range();
            if !self.global.contains(&(range.start, range.end))
                && let Some(type_path) = match_call(call, self.uses(), self.tracked)
            {
                self.refs.push(ConstructorRef {
                    call: call.clone(),
                    type_path,
                    args: call.args.iter().cloned().collect(),
                    bind_name: None,
                    is_global: false,
                    chain: Vec::new(),
                    ty: None,
                    uses: self.uses().clone(),
                });
            }
            visit::visit_expr_call(self, call);
        }
    }
    let mut v = Misplaced {
        uses,
        scopes: Vec::new(),
        tracked,
        global: &global,
        refs: &mut refs,
    };
    v.visit_file(file);
    refs
}

/// Collect tracked constructor calls that are the initializer of a module-level
/// `static`/`const` item, with any chain of method calls after them, recursing
/// into inline modules, each resolved through its own imports too.
fn collect_global(
    items: &[syn::Item],
    uses: &UseTable,
    tracked: &TrackedCtors,
    refs: &mut Vec<ConstructorRef>,
) {
    for item in items {
        let (bind, ty, expr) = match item {
            syn::Item::Static(s) => (s.ident.to_string(), s.ty.as_ref(), s.expr.as_ref()),
            syn::Item::Const(c) => (c.ident.to_string(), c.ty.as_ref(), c.expr.as_ref()),
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_global(inner, &uses.scoped(inner), tracked, refs);
                }
                continue;
            }
            _ => continue,
        };
        let mut chain = Vec::new();
        let mut expr = expr;
        while let syn::Expr::MethodCall(method) = expr {
            chain.push(ChainCall {
                method: method.method.to_string(),
                args: method.args.iter().cloned().collect(),
                span: method.span(),
            });
            expr = method.receiver.as_ref();
        }
        chain.reverse();
        let syn::Expr::Call(call) = expr else {
            continue;
        };
        if let Some(type_path) = match_call(call, uses, tracked) {
            refs.push(ConstructorRef {
                call: call.clone(),
                type_path,
                args: call.args.iter().cloned().collect(),
                bind_name: Some(bind),
                is_global: true,
                chain,
                ty: Some(ty.clone()),
                uses: uses.clone(),
            });
        }
    }
}

/// If `call` is a `Type::new(...)`-shaped call whose callee resolves (through the
/// `use` table) to a tracked `(type path, func)`, return that canonical type path.
fn match_call(
    call: &syn::ExprCall,
    uses: &UseTable,
    tracked: &TrackedCtors,
) -> Option<Vec<String>> {
    let syn::Expr::Path(p) = call.func.as_ref() else {
        return None;
    };
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    if segs.len() < 2 {
        return None;
    }
    let func = segs.last().cloned()?;
    let type_segs = &segs[..segs.len() - 1];
    uses.resolve(type_segs)
        .into_iter()
        .find(|candidate| tracked.matches(candidate, &func))
}

/// The identifier a reference argument names (`&TOPIC` or `TOPIC`), used for the
/// topic a subscription refers to. `None` for anything else
/// (cross-module paths are left unresolved in milestone 1, matching Go).
pub fn ident_text(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Reference(r) => ident_text(&r.expr),
        syn::Expr::Path(p) if p.path.segments.len() == 1 => {
            Some(p.path.segments[0].ident.to_string())
        }
        _ => None,
    }
}

/// A string-literal value, or `None` if the expression isn't a string literal.
pub fn string_lit(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => Some(s.value()),
        _ => None,
    }
}

/// What a macro invocation's body holds, read as the code it looks like.
///
/// A macro's input is tokens that only its expansion gives meaning to, and
/// nothing is expanded here. But most macros are written to take what reads as
/// ordinary code — the arguments of `format!` and `tokio::join!`, the block of
/// a `fixture!` — and a resource used there is used. So the body is read as
/// arguments, then as statements, and where it is neither (`select!`'s
/// `pattern = future => block`) it is cut at its `,`, `;`, `=` and `=>` and
/// each piece is read on its own. A piece that is not code may be a
/// `key: value` entry, as in a `json!` object or a macro that takes fields: it
/// is cut at its first lone `:` (not one of a path's `::`) and each side read
/// on its own, but for a key that is a lone name, which names a field.
/// Otherwise it is read down into its groups. What cannot be read
/// is skipped: nothing is reported about it.
///
/// The spans are the source's, so what is found is positioned like any other
/// code.
pub fn macro_body(mac: &syn::Macro) -> Vec<syn::Stmt> {
    let mut out = Vec::new();
    read_tokens(mac.tokens.clone(), &mut out);
    out
}

/// The bodies of a file's macros ([`macro_body`]), each read once however many
/// walks of the file read it: reading one tries the body several ways, and a
/// file's walks each go into every macro.
///
/// Keyed by the macro's address, which holds still for as long as the cache
/// does: a macro is either in the file's tree, which outlives the walks, or in
/// a body the cache keeps.
#[derive(Default)]
pub struct MacroBodies(
    std::cell::RefCell<std::collections::HashMap<*const syn::Macro, std::rc::Rc<Vec<syn::Stmt>>>>,
);

impl MacroBodies {
    pub fn get(&self, mac: &syn::Macro) -> std::rc::Rc<Vec<syn::Stmt>> {
        let key = mac as *const syn::Macro;
        if let Some(body) = self.0.borrow().get(&key) {
            return body.clone();
        }
        let body = std::rc::Rc::new(macro_body(mac));
        self.0.borrow_mut().insert(key, body.clone());
        body
    }
}

fn read_tokens(tokens: proc_macro2::TokenStream, out: &mut Vec<syn::Stmt>) {
    use proc_macro2::{Spacing, TokenTree};
    use syn::parse::Parser;
    use syn::punctuated::Punctuated;

    if tokens.is_empty() {
        return;
    }
    let args = Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
    if let Ok(exprs) = args.parse2(tokens.clone()) {
        out.extend(exprs.into_iter().map(|e| syn::Stmt::Expr(e, None)));
        return;
    }
    if let Ok(stmts) = syn::Block::parse_within.parse2(tokens.clone()) {
        out.extend(stmts);
        return;
    }

    // Neither: cut it into pieces at its top-level separators.
    let mut pieces: Vec<Vec<TokenTree>> = vec![Vec::new()];
    // Whether the previous token was a punctuation character joined to this
    // one, as the `=` of `==`, `<=` and `+=` is: not a separator.
    let mut joined = false;
    let mut iter = tokens.into_iter().peekable();
    while let Some(tt) = iter.next() {
        let was_joined = std::mem::replace(&mut joined, false);
        if let TokenTree::Punct(p) = &tt {
            let fat_arrow = p.as_char() == '='
                && p.spacing() == Spacing::Joint
                && matches!(iter.peek(), Some(TokenTree::Punct(next)) if next.as_char() == '>');
            let separator = !was_joined
                && (fat_arrow
                    || (matches!(p.as_char(), ',' | ';' | '=') && p.spacing() == Spacing::Alone));
            if separator {
                if fat_arrow {
                    iter.next();
                }
                pieces.push(Vec::new());
                continue;
            }
            joined = p.spacing() == Spacing::Joint;
        }
        pieces.last_mut().expect("starts with a piece").push(tt);
    }
    // A body with no separator was this one piece, which did not read.
    if let [piece] = pieces.as_slice() {
        read_entry(piece, out);
        return;
    }
    for piece in &pieces {
        read_piece(piece, out);
    }
}

/// A piece of a macro body, between its separators: read as code
/// ([`read_code`]), and if it is not, as an entry ([`read_entry`]).
fn read_piece(piece: &[proc_macro2::TokenTree], out: &mut Vec<syn::Stmt>) {
    if !read_code(piece, out) {
        read_entry(piece, out);
    }
}

/// Reads `piece` as an expression, then as statements: whether it was either.
/// An empty piece is nothing to read, and is read.
fn read_code(piece: &[proc_macro2::TokenTree], out: &mut Vec<syn::Stmt>) -> bool {
    use syn::parse::Parser;

    let stream: proc_macro2::TokenStream = piece.iter().cloned().collect();
    if stream.is_empty() {
        return true;
    }
    if let Ok(expr) = syn::parse2::<syn::Expr>(stream.clone()) {
        out.push(syn::Stmt::Expr(expr, None));
        return true;
    }
    if let Ok(stmts) = syn::Block::parse_within.parse2(stream) {
        out.extend(stmts);
        return true;
    }
    false
}

/// A piece of a macro body that is not code. A `key: value` entry, as in a
/// `json!` object (`"total": DB.query(..)`) or a macro that takes fields, is
/// cut at its first lone colon, and its key and its value are each read as a
/// piece: the first, so that a value holding a colon of its own (a closure's
/// `|x: T|`) is whole. Anything else is read down into its groups.
///
/// A key that is a lone name is not read: it names a field, as in a pattern's
/// `S { DB: ref x }`, and is not a use of a resource of that name. (`json!`
/// would take it as a variable, but a resource is no key.)
///
/// A value that is not code is read on in a loop, not by recursion: a body of
/// `a: b: c: …` with no separator would take a frame for each colon.
fn read_entry(mut piece: &[proc_macro2::TokenTree], out: &mut Vec<syn::Stmt>) {
    use proc_macro2::TokenTree;

    while let Some(at) = entry_colon(piece) {
        // The key holds no entry colon, being before the first: reading it
        // goes no deeper than its groups.
        let key = &piece[..at];
        if !matches!(key, [TokenTree::Ident(_)]) {
            read_piece(key, out);
        }
        piece = &piece[at + 1..];
        if read_code(piece, out) {
            return;
        }
    }
    for tt in piece {
        if let TokenTree::Group(group) = tt {
            read_tokens(group.stream(), out);
        }
    }
}

/// Where the first `:` of `piece` that is not half of a path's `::` is.
///
/// Spacing alone does not tell: the first colon of `::` is joined to the
/// next, but so is an entry's colon written up against its value
/// (`"key":-1`). A path's colons are a colon joined to a colon, and the colon
/// after it.
fn entry_colon(piece: &[proc_macro2::TokenTree]) -> Option<usize> {
    use proc_macro2::{Spacing, TokenTree};

    let colon = |tt: &TokenTree| matches!(tt, TokenTree::Punct(p) if p.as_char() == ':');
    let joint = |tt: &TokenTree| matches!(tt, TokenTree::Punct(p) if p.spacing() == Spacing::Joint);
    (0..piece.len()).find(|&i| {
        let path_head = joint(&piece[i]) && piece.get(i + 1).is_some_and(colon);
        let path_tail = i > 0 && colon(&piece[i - 1]) && joint(&piece[i - 1]);
        colon(&piece[i]) && !path_head && !path_tail
    })
}
