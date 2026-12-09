//! Rust usage candidates (ADR 0004), and what module resolution needs of a
//! file: its out-of-line `mod` declarations and its `use` items.
//!
//! Computed eagerly during the parse (the `syn` tree cannot outlive it) and
//! kept span-free, by [`NodeId`](crate::ir::NodeId). Which candidates are
//! Binds is only known across the crate's module tree, so that is decided
//! later by [`super::uses`].
//!
//! Rust needs no local scope analysis to tell a Bind from a local of the same
//! name: resources are `static`s, and a `let` binding or parameter cannot
//! shadow a static (rustc's E0530).
//!
//! The same walk finds the services, frontends and gateways the file names:
//! each call to one of [`SERVICE_URL`], whose literal argument is one the
//! file's service depends on; and the environment variables it reads by name:
//! `std::env::var("X")` when it runs, `env!("X")` when it is compiled
//! (ADR 0011). A `macro_rules! env` earlier in the file is the file's own
//! macro, not a read; one imported under that name is not told apart, since
//! `use std::env` (the module) is far commoner and leaves `env!` std's.

use std::collections::HashSet;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::ir::{
    CandidateShape, ComponentKind, DiagDescriptor, EnvRead, ErrorCode, PermExpr, SdkName,
    ServiceOperation, ServiceRef, SymbolRef, UsageCandidate,
};
use crate::usage::{url_not_called, url_not_literal};

use super::ids::SpanIndex;
use super::parseutil::{MacroBodies, UseTable, string_lit};
use super::uses::RS_TABLES;

/// The SDK functions that name a component, and the kind they name: the
/// lookup of a service and the client for it, and the lookups of a frontend
/// and a gateway. What they return can be used freely; the function itself
/// must be called.
const SERVICE_URL: &[(&[&str], ComponentKind)] = &[
    (&["encore", "env", "service"], ComponentKind::Service),
    (
        &["encore", "clients", "ServiceClient", "new"],
        ComponentKind::Service,
    ),
    (&["encore", "env", "frontend"], ComponentKind::Frontend),
    (&["encore", "env", "gateway"], ComponentKind::Gateway),
];

/// The module whose functions read an environment variable when the program
/// runs, and those functions (ADR 0011).
const STD_ENV: &[&str] = &["std", "env"];
const ENV_READS: &[&str] = &["var", "var_os"];

/// The macros that read an environment variable when the program is compiled.
const ENV_MACROS: &[&str] = &["env", "option_env"];

/// An out-of-line module declaration: `mod name;`, possibly inside inline
/// modules and with a `#[path = "…"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModDecl {
    /// The inline modules enclosing the declaration, outermost first.
    pub inline: Vec<String>,
    pub name: String,
    pub path: Option<String>,
}

/// A name a `use` item brings into the file's scope: `use a::b::c as d;` binds
/// `d` to `a::b::c`. Glob imports have `local` `*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseItem {
    pub local: String,
    pub path: Vec<String>,
}

/// The names `items` declare, but for what they import: what a module's own
/// items are called.
fn item_names(items: &[syn::Item]) -> HashSet<String> {
    items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Const(i) => Some(&i.ident),
            syn::Item::Enum(i) => Some(&i.ident),
            syn::Item::Fn(i) => Some(&i.sig.ident),
            syn::Item::Mod(i) => Some(&i.ident),
            syn::Item::Static(i) => Some(&i.ident),
            syn::Item::Struct(i) => Some(&i.ident),
            syn::Item::Trait(i) => Some(&i.ident),
            syn::Item::Type(i) => Some(&i.ident),
            syn::Item::Union(i) => Some(&i.ident),
            _ => None,
        })
        .map(ToString::to_string)
        .collect()
}

/// The file's out-of-line module declarations.
pub(super) fn mod_decls(file: &syn::File) -> Vec<ModDecl> {
    fn walk(items: &[syn::Item], inline: &[String], out: &mut Vec<ModDecl>) {
        for item in items {
            let syn::Item::Mod(m) = item else { continue };
            match &m.content {
                Some((_, inner)) => {
                    let mut nested = inline.to_vec();
                    nested.push(m.ident.to_string());
                    walk(inner, &nested, out);
                }
                None => out.push(ModDecl {
                    inline: inline.to_vec(),
                    name: m.ident.to_string(),
                    path: path_attr(&m.attrs),
                }),
            }
        }
    }
    let mut out = Vec::new();
    walk(&file.items, &[], &mut out);
    out
}

/// The value of a `#[path = "…"]` attribute.
fn path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("path") {
            return None;
        }
        let syn::Meta::NameValue(nv) = &attr.meta else {
            return None;
        };
        match &nv.value {
            syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) => Some(s.value()),
            _ => None,
        }
    })
}

/// The file's module-level `use` items (`pub use` re-exports included).
pub(super) fn use_items(file: &syn::File) -> Vec<UseItem> {
    use_items_of(&file.items)
}

/// The `use` items among `items`: a file's, or an inline module's.
pub(super) fn use_items_of(items: &[syn::Item]) -> Vec<UseItem> {
    fn walk(tree: &syn::UseTree, prefix: Vec<String>, out: &mut Vec<UseItem>) {
        match tree {
            syn::UseTree::Path(p) => {
                let mut next = prefix;
                next.push(p.ident.to_string());
                walk(&p.tree, next, out);
            }
            syn::UseTree::Name(n) => {
                let mut path = prefix;
                path.push(n.ident.to_string());
                // `use foo::{self}` names `foo` itself.
                if path.last().is_some_and(|l| l == "self") {
                    path.pop();
                }
                if let Some(local) = path.last().cloned() {
                    out.push(UseItem { local, path });
                }
            }
            syn::UseTree::Rename(r) => {
                let mut path = prefix;
                path.push(r.ident.to_string());
                if path.last().is_some_and(|l| l == "self") {
                    path.pop();
                }
                out.push(UseItem {
                    local: r.rename.to_string(),
                    path,
                });
            }
            syn::UseTree::Glob(_) => out.push(UseItem {
                local: "*".to_string(),
                path: prefix,
            }),
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    walk(item, prefix.clone(), out);
                }
            }
        }
    }
    let mut out = Vec::new();
    for item in items {
        if let syn::Item::Use(u) = item {
            walk(&u.tree, Vec::new(), &mut out);
        }
    }
    out
}

/// What the usage walk finds in a file.
pub(super) struct Candidates {
    /// Each value path (`UPLOADS`, `crate::storage::UPLOADS`) with the shape
    /// of its use.
    pub usage: Vec<UsageCandidate>,
    /// The services the file names, in source order.
    pub service_refs: Vec<ServiceRef>,
    /// The environment variables the file reads by name, in source order.
    pub env_reads: Vec<EnvRead>,
    /// The service lookups that do not say which service they name.
    pub diagnostics: Vec<DiagDescriptor>,
}

/// Every usage candidate of the file, and every service it names.
pub(super) fn candidates(
    file: &syn::File,
    uses: &[UseItem],
    sdk: &UseTable,
    index: &SpanIndex,
    bodies: &MacroBodies,
) -> Candidates {
    let mut walker = Walker {
        uses,
        sdk,
        scopes: Vec::new(),
        index,
        bodies,
        consumed: HashSet::new(),
        chained: HashSet::new(),
        out: Vec::new(),
        service_refs: Vec::new(),
        local_uses: Vec::new(),
        local_macros: HashSet::new(),
        locals: Vec::new(),
        items: vec![item_names(&file.items)],
        env_reads: Vec::new(),
        diagnostics: Vec::new(),
    };
    walker.visit_file(file);
    let mut out = walker.out;
    out.sort_by_key(|(start, c)| (*start, c.node_id));
    let mut service_refs = walker.service_refs;
    service_refs.sort_by_key(|(start, r)| (*start, r.node_id));
    let mut env_reads = walker.env_reads;
    env_reads.sort_by_key(|(start, r)| (*start, r.node_id));
    Candidates {
        usage: out.into_iter().map(|(_, c)| c).collect(),
        service_refs: service_refs.into_iter().map(|(_, r)| r).collect(),
        env_reads: env_reads.into_iter().map(|(_, r)| r).collect(),
        diagnostics: walker.diagnostics,
    }
}

struct Walker<'a> {
    uses: &'a [UseItem],
    /// The file's SDK imports.
    sdk: &'a UseTable,
    /// The imports of each inline module the walk is in, innermost last.
    scopes: Vec<UseTable>,
    index: &'a SpanIndex,
    /// The file's macro bodies, read once for every walk of the file.
    bodies: &'a MacroBodies,
    /// The paths already recorded by their parent expression, by range.
    consumed: HashSet<(u32, u32)>,
    /// The method calls already recorded as the first of a chain, by range.
    chained: HashSet<(u32, u32)>,
    out: Vec<(u32, UsageCandidate)>,
    service_refs: Vec<(u32, ServiceRef)>,
    /// The `use` items of each inline module and block the walk is in,
    /// innermost last: what a path to `std::env` may be written through.
    local_uses: Vec<Vec<UseItem>>,
    /// The names of the `macro_rules!` the walk has passed: a macro is in
    /// scope from its definition on, so `env!` after a `macro_rules! env` is
    /// that macro.
    local_macros: HashSet<String>,
    /// The local values in scope where the walk is — `let` bindings,
    /// parameters, a block's `fn`s — innermost last: a call to one is not
    /// the SDK's function it shadows, `let client = …; client("x")`.
    locals: Vec<HashSet<String>>,
    /// The names of the items of the file and of each inline module the walk
    /// is in, innermost last: one of the module's own shadows a glob import
    /// of the SDK's, `use encore::env::*; fn service(…)`.
    items: Vec<HashSet<String>>,
    env_reads: Vec<(u32, EnvRead)>,
    diagnostics: Vec<DiagDescriptor>,
}

/// The method call an expression is, when it is one made on a value path —
/// `BIND.first(…)` — with that path. A `reference` is not a link in a chain:
/// what is called on it is the reference's business.
fn chained_call(expr: &syn::Expr) -> Option<(&syn::ExprMethodCall, &syn::ExprPath)> {
    let syn::Expr::MethodCall(first) = expr else {
        return None;
    };
    if first.method == "reference" {
        return None;
    }
    Some((first, value_path(&first.receiver)?))
}

/// The value path an expression is, through parentheses and a borrow:
/// `UPLOADS`, `(UPLOADS)`, `&UPLOADS`.
fn value_path(expr: &syn::Expr) -> Option<&syn::ExprPath> {
    match expr {
        syn::Expr::Path(p) if p.qself.is_none() => Some(p),
        syn::Expr::Paren(p) => value_path(&p.expr),
        syn::Expr::Reference(r) => value_path(&r.expr),
        _ => None,
    }
}

impl Walker<'_> {
    /// The SDK imports where the walk is: the innermost module's.
    fn sdk(&self) -> &UseTable {
        self.scopes.last().unwrap_or(self.sdk)
    }

    /// What a value path names, as far as this file can tell: a module-scope
    /// item of its own (`UPLOADS`), or a path through a module (`storage::UPLOADS`,
    /// `crate::storage::UPLOADS`, or a `use`d name). `None` for an SDK path.
    fn target(&self, path: &syn::ExprPath) -> Option<SymbolRef> {
        let segs: Vec<String> = path
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let (first, rest) = segs.split_first()?;
        // A `use`d leading name expands to the path it names.
        let expanded: Vec<String> = match self.uses.iter().find(|u| u.local == *first) {
            Some(item) => item.path.iter().chain(rest).cloned().collect(),
            None => segs.clone(),
        };
        if expanded.first().is_some_and(|f| f == "encore") || self.sdk().names_sdk(first) {
            return None;
        }
        let (name, module) = expanded.split_last()?;
        if module.is_empty() {
            return Some(SymbolRef::Local(name.clone()));
        }
        Some(SymbolRef::Import {
            specifier: module.join("::"),
            name: name.clone(),
        })
    }

    /// Records a use of what `path` names, anchored to the expression at
    /// `anchor` (its byte range).
    fn record(&mut self, path: &syn::ExprPath, shape: CandidateShape, anchor: (u32, u32)) {
        let range = self.index.offsets().expr_path_range(path);
        // A service lookup used as anything but the function it calls —
        // passed on, stored, a method's receiver — names no service Encore
        // can read.
        if !matches!(shape, CandidateShape::Call)
            && let Some(kind) = self.names_service_url(path)
        {
            self.invalid_service_ref(&url_not_called(kind), range);
        }
        self.consumed.insert(range);
        let Some(target) = self.target(path) else {
            return;
        };
        if let Some(node_id) = self.index.node_id_at(anchor) {
            self.out.push((
                anchor.0,
                UsageCandidate {
                    target,
                    shape,
                    node_id,
                },
            ));
        }
    }

    /// The kind of component the one of [`SERVICE_URL`] a path names looks
    /// up, through the file's `use`s; `None` for a path naming none of them.
    fn names_service_url(&self, path: &syn::ExprPath) -> Option<ComponentKind> {
        if path.qself.is_some() || self.is_local(&path.path) {
            return None;
        }
        let segs: Vec<String> = path
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        if self.shadows_glob(&segs) {
            return None;
        }
        self.sdk().resolve_path(&segs).iter().find_map(|resolved| {
            SERVICE_URL
                .iter()
                .find(|(f, _)| resolved.iter().eq(f.iter()))
                .map(|(_, kind)| *kind)
        })
    }

    /// Whether the leading name of `segs` is an item of the module the walk
    /// is in, which only a glob import of the SDK's could otherwise name.
    fn shadows_glob(&self, segs: &[String]) -> bool {
        let Some(first) = segs.first() else {
            return false;
        };
        first != "encore"
            && !self.sdk().names_sdk(first)
            && self.items.last().is_some_and(|items| items.contains(first))
    }

    /// Whether `path` is a single name a local value in scope has.
    fn is_local(&self, path: &syn::Path) -> bool {
        let Some(ident) = path.get_ident() else {
            return false;
        };
        let name = ident.to_string();
        self.locals.iter().any(|scope| scope.contains(&name))
    }

    /// Walks an `if`'s or `while`'s condition in the order it runs, a `let`
    /// of a chain binding its names for the conditions after it (`if let
    /// Some(a) = x && a.ok()`), into the innermost scope of locals.
    fn visit_condition(&mut self, cond: &syn::Expr) {
        match cond {
            syn::Expr::Let(l) => {
                self.visit_expr(&l.expr);
                let mut names = HashSet::new();
                pat_names(&l.pat, &mut names);
                if let Some(scope) = self.locals.last_mut() {
                    scope.extend(names);
                }
            }
            syn::Expr::Binary(b) if matches!(b.op, syn::BinOp::And(_)) => {
                self.visit_condition(&b.left);
                self.visit_condition(&b.right);
            }
            other => self.visit_expr(other),
        }
    }

    /// Runs `walk` with `names` in scope as local values.
    fn with_locals(&mut self, names: HashSet<String>, walk: impl FnOnce(&mut Self)) {
        self.locals.push(names);
        walk(self);
        self.locals.pop();
    }

    /// A call to one of [`SERVICE_URL`]: the component of `kind` its literal
    /// argument names.
    fn record_service_ref(&mut self, call: &syn::ExprCall, kind: ComponentKind) {
        let name = match call.args.iter().collect::<Vec<_>>().as_slice() {
            [arg] => string_lit(arg).map(|name| (name, arg.span())),
            _ => None,
        };
        let Some((service, name_span)) = name else {
            self.invalid_service_ref(
                &url_not_literal(kind),
                self.index.offsets().call_range(call),
            );
            return;
        };
        let range = self.index.offsets().call_range(call);
        let Some(node_id) = self.index.node_id_at(range) else {
            return;
        };
        let name_node_id = self.index.node_id(name_span).unwrap_or(node_id);
        self.service_refs.push((
            range.0,
            ServiceRef {
                service,
                kind,
                operation: ServiceOperation::BaseUrl,
                node_id: Some(node_id),
                name_node_id: Some(name_node_id),
            },
        ));
    }

    /// The `std::env` function a path names (`std::env::var`, or `env::var`
    /// after `use std::env`), through the `use`s in scope.
    fn std_env_fn(&self, path: &syn::Path) -> Option<String> {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let (first, rest) = segs.split_first()?;
        let scopes = std::iter::once(self.uses).chain(self.local_uses.iter().map(Vec::as_slice));
        let mut expanded = segs.clone();
        let mut globbed = false;
        if path.leading_colon.is_none() {
            for uses in scopes.rev() {
                if let Some(item) = uses.iter().find(|u| u.local == *first) {
                    expanded = item.path.iter().chain(rest).cloned().collect();
                    break;
                }
                globbed |= rest.is_empty()
                    && uses
                        .iter()
                        .any(|u| u.local == "*" && u.path.iter().eq(STD_ENV.iter()));
            }
        }
        if globbed && expanded.len() == 1 {
            expanded = STD_ENV.iter().map(|s| s.to_string()).chain(segs).collect();
        }
        let (name, module) = expanded.split_last()?;
        (module.iter().eq(STD_ENV.iter()) && ENV_READS.contains(&name.as_str()))
            .then(|| name.clone())
    }

    /// A call reading an environment variable by a name it writes out:
    /// `std::env::var("X")`, `env::var_os("X")`.
    fn record_env_call(&mut self, call: &syn::ExprCall, func: &syn::ExprPath) {
        if func.qself.is_some() || self.std_env_fn(&func.path).is_none() {
            return;
        }
        let [arg] = call.args.iter().collect::<Vec<_>>()[..] else {
            return;
        };
        self.push_env_read(
            string_lit(arg),
            self.index.offsets().call_range(call),
            false,
        );
    }

    /// `env!("X")` or `option_env!("X")`: a read when the code is compiled.
    fn record_env_macro(&mut self, mac: &syn::Macro) {
        let segs: Vec<String> = mac
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let is_env = match segs.as_slice() {
            [name] => ENV_MACROS.contains(&name.as_str()) && !self.local_macros.contains(name),
            [krate, name] => {
                (krate == "std" || krate == "core") && ENV_MACROS.contains(&name.as_str())
            }
            _ => false,
        };
        if !is_env {
            return;
        }
        use syn::parse::Parser;
        let args = syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
        let name = args
            .parse2(mac.tokens.clone())
            .ok()
            .and_then(|args| args.first().and_then(string_lit));
        let offsets = self.index.offsets();
        let range = (
            offsets.span(mac.path.span()).0,
            offsets.span(mac.delimiter.span().close()).1,
        );
        self.push_env_read(name, range, true);
    }

    /// Records a read of `name`, the expression at byte range `range`.
    fn push_env_read(&mut self, name: Option<String>, range: (u32, u32), at_build: bool) {
        let (Some(name), Some(node_id)) = (name, self.index.node_id_at(range)) else {
            return;
        };
        self.env_reads.push((
            range.0,
            EnvRead {
                name,
                at_build,
                node_id,
            },
        ));
    }

    fn invalid_service_ref(&mut self, message: &str, range: (u32, u32)) {
        self.diagnostics.push(DiagDescriptor {
            code: ErrorCode::InvalidServiceRef,
            message: message.to_string(),
            node_id: self.index.node_id_at(range),
        });
    }

    /// The SDK function a callee path names: `Subscription::new` →
    /// `(encore::pubsub::Subscription, new)`.
    fn sdk_callee(&self, callee: &syn::Expr) -> Option<SdkName> {
        let syn::Expr::Path(p) = callee else {
            return None;
        };
        let segs: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let (func, ty) = segs.split_last()?;
        let path = self.sdk().resolve_path(ty).into_iter().next()?;
        Some(SdkName::new(path.join("::"), func.clone()))
    }

    /// The permissions a `reference::<P>()` call's type argument names.
    fn perm_arg(&self, args: &syn::AngleBracketedGenericArguments) -> PermExpr {
        match args.args.iter().collect::<Vec<_>>().as_slice() {
            [syn::GenericArgument::Type(ty)] => self.perm_type(ty),
            _ => PermExpr::Unsupported,
        }
    }

    /// A permission type — an SDK path, or a tuple of them — with each path
    /// resolved through the file's `use`s. Anything else (an alias, a type of
    /// the app's) cannot be read without type resolution.
    fn perm_type(&self, ty: &syn::Type) -> PermExpr {
        match ty {
            syn::Type::Paren(p) => self.perm_type(&p.elem),
            syn::Type::Group(g) => self.perm_type(&g.elem),
            syn::Type::Tuple(t) => {
                PermExpr::Intersection(t.elems.iter().map(|e| self.perm_type(e)).collect())
            }
            syn::Type::Path(p) if p.qself.is_none() => {
                let segs: Vec<String> = p
                    .path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                // Of the paths the name may resolve to (one per glob import),
                // the SDK permission, if any.
                let candidates = self.sdk().resolve_path(&segs);
                let resolved = candidates
                    .iter()
                    .find(|path| {
                        path.split_last().is_some_and(|(name, module)| {
                            RS_TABLES
                                .perm_ops(&SdkName::new(module.join("::"), name.clone()))
                                .is_some()
                        })
                    })
                    .or(candidates.first());
                match resolved.and_then(|path| path.split_last()) {
                    Some((name, module)) => PermExpr::Name {
                        qualifier: Some(module.join("::")),
                        name: name.clone(),
                    },
                    None => PermExpr::Unsupported,
                }
            }
            _ => PermExpr::Unsupported,
        }
    }
}

impl<'ast> Visit<'ast> for Walker<'_> {
    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        match expr {
            syn::Expr::MethodCall(call) => {
                if let Some(path) = value_path(&call.receiver) {
                    if !self
                        .chained
                        .contains(&self.index.offsets().method_call_range(call))
                    {
                        let shape = if call.method == "reference" {
                            CandidateShape::Ref(
                                call.turbofish.as_ref().map(|args| self.perm_arg(args)),
                            )
                        } else if let Some(shape) = command_shape(call) {
                            shape
                        } else {
                            CandidateShape::MethodCall(call.method.to_string())
                        };
                        self.record(path, shape, self.index.offsets().expr_range(expr));
                    }
                } else if let Some((first, path)) = chained_call(&call.receiver) {
                    // `BIND.first().then(…)`: recorded whole, since what `then`
                    // is decides what a command family is used for. The usage
                    // is the whole expression, so that is what it is anchored
                    // to and where a diagnostic about it points.
                    self.chained
                        .insert(self.index.offsets().method_call_range(first));
                    // `BIND.command("X").key(…)`: what `command` names is the
                    // usage, whatever builds on it.
                    let shape =
                        command_shape(first).unwrap_or_else(|| CandidateShape::MethodChain {
                            first: first.method.to_string(),
                            then: call.method.to_string(),
                        });
                    self.record(path, shape, self.index.offsets().expr_range(expr));
                }
            }
            syn::Expr::Field(field) => {
                if let Some(path) = value_path(&field.base) {
                    let name = match &field.member {
                        syn::Member::Named(ident) => ident.to_string(),
                        syn::Member::Unnamed(index) => index.index.to_string(),
                    };
                    self.record(
                        path,
                        CandidateShape::FieldAccess(name),
                        self.index.offsets().expr_range(expr),
                    );
                }
            }
            syn::Expr::Call(call) => {
                if let syn::Expr::Path(func) = call.func.as_ref() {
                    if let Some(kind) = self.names_service_url(func) {
                        self.record_service_ref(call, kind);
                    }
                    self.record_env_call(call, func);
                    if func.qself.is_none() {
                        self.record(
                            func,
                            CandidateShape::Call,
                            self.index.offsets().expr_range(expr),
                        );
                    }
                }
                let sdk = self.sdk_callee(&call.func);
                for arg in &call.args {
                    if let Some(path) = value_path(arg) {
                        let shape = match &sdk {
                            Some(func) => CandidateShape::SdkArg(func.clone()),
                            None => CandidateShape::Other,
                        };
                        self.record(path, shape, self.index.offsets().expr_range(expr));
                    }
                }
            }
            syn::Expr::Path(path)
                if path.qself.is_none()
                    && !self
                        .consumed
                        .contains(&self.index.offsets().expr_path_range(path)) =>
            {
                self.record(
                    path,
                    CandidateShape::Other,
                    self.index.offsets().expr_path_range(path),
                );
            }
            _ => {}
        }
        visit::visit_expr(self, expr);
    }

    // A macro's body is walked as the code it reads as: see [`macro_body`].
    // The walk matches the one node ids are assigned by.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.record_env_macro(mac);
        let body = self.bodies.get(mac);
        for stmt in body.iter() {
            Visit::visit_stmt(self, stmt);
        }
    }
    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        match &item.ident {
            None => visit::visit_item_macro(self, item),
            Some(name) if item.mac.path.is_ident("macro_rules") => {
                self.local_macros.insert(name.to_string());
            }
            Some(_) => {}
        }
    }

    // An inline module resolves names through its own imports too.
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        let Some((_, items)) = &item.content else {
            return;
        };
        let scoped = self.sdk().scoped(items);
        self.scopes.push(scoped);
        self.items.push(item_names(items));
        self.local_uses.push(use_items_of(items));
        // Its `macro_rules!` are its own, unless `#[macro_use]` lets them out.
        let macro_use = item.attrs.iter().any(|a| a.path().is_ident("macro_use"));
        let outer_macros = (!macro_use).then(|| self.local_macros.clone());
        visit::visit_item_mod(self, item);
        if let Some(outer_macros) = outer_macros {
            self.local_macros = outer_macros;
        }
        self.local_uses.pop();
        self.items.pop();
        self.scopes.pop();
    }

    // A block's `use`s are in scope in it: `fn f() { use std::env; … }`.
    fn visit_block(&mut self, block: &'ast syn::Block) {
        let items: Vec<syn::Item> = block
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                syn::Stmt::Item(item @ syn::Item::Use(_)) => Some(item.clone()),
                _ => None,
            })
            .collect();
        self.local_uses.push(use_items_of(&items));
        // They name the SDK's items in it too: `fn f() { use
        // encore::clients::ServiceClient; ServiceClient::new("x") }`.
        let scoped = !items.is_empty();
        if scoped {
            let table = self.sdk().scoped(&items);
            self.scopes.push(table);
        }
        // As are its `macro_rules!`.
        let outer_macros = self.local_macros.clone();
        // Its `fn`s are in scope in all of it; its `let`s from theirs on
        // (`visit_local`).
        let fns = block
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                syn::Stmt::Item(syn::Item::Fn(f)) => Some(f.sig.ident.to_string()),
                _ => None,
            })
            .collect();
        self.with_locals(fns, |w| visit::visit_block(w, block));
        self.local_macros = outer_macros;
        if scoped {
            self.scopes.pop();
        }
        self.local_uses.pop();
    }

    // A `let` binds its names after its initializer: `let client =
    // client("x")` calls what `client` was before.
    fn visit_local(&mut self, local: &'ast syn::Local) {
        for attr in &local.attrs {
            self.visit_attribute(attr);
        }
        if let Some(init) = &local.init {
            self.visit_local_init(init);
        }
        let mut names = HashSet::new();
        pat_names(&local.pat, &mut names);
        if let Some(scope) = self.locals.last_mut() {
            scope.extend(names);
        }
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        let mut names = HashSet::new();
        for input in &closure.inputs {
            pat_names(input, &mut names);
        }
        self.with_locals(names, |w| w.visit_expr(&closure.body));
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        let names = fn_params(&item.sig);
        self.with_locals(names, |w| w.visit_block(&item.block));
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        let names = fn_params(&item.sig);
        self.with_locals(names, |w| w.visit_block(&item.block));
    }

    // A trait method's default body has its parameters in scope too.
    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        let Some(block) = &item.default else {
            return;
        };
        let names = fn_params(&item.sig);
        self.with_locals(names, |w| w.visit_block(block));
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let mut names = HashSet::new();
        pat_names(&arm.pat, &mut names);
        self.with_locals(names, |w| {
            if let Some((_, guard)) = &arm.guard {
                w.visit_expr(guard);
            }
            w.visit_expr(&arm.body);
        });
    }

    // An `if let`'s and `while let`'s bindings are in scope in its body,
    // not in its `else`.
    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        self.with_locals(HashSet::new(), |w| {
            w.visit_condition(&expr.cond);
            w.visit_block(&expr.then_branch);
        });
        if let Some((_, else_branch)) = &expr.else_branch {
            self.visit_expr(else_branch);
        }
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        self.with_locals(HashSet::new(), |w| {
            w.visit_condition(&expr.cond);
            w.visit_block(&expr.body);
        });
    }

    fn visit_expr_for_loop(&mut self, expr: &'ast syn::ExprForLoop) {
        self.visit_expr(&expr.expr);
        let mut names = HashSet::new();
        pat_names(&expr.pat, &mut names);
        self.with_locals(names, |w| w.visit_block(&expr.body));
    }

    // A resource's own declaration is not a use of it, and item signatures
    // hold no values: walk only initializers and bodies.
    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        self.visit_expr(&item.expr);
    }
    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        self.visit_expr(&item.expr);
    }
}

/// The names a function's parameters bind.
fn fn_params(sig: &syn::Signature) -> HashSet<String> {
    let mut names = HashSet::new();
    for input in &sig.inputs {
        if let syn::FnArg::Typed(arg) = input {
            pat_names(&arg.pat, &mut names);
        }
    }
    names
}

/// The names a pattern binds.
fn pat_names(pat: &syn::Pat, names: &mut HashSet<String>) {
    match pat {
        syn::Pat::Ident(p) => {
            names.insert(p.ident.to_string());
            if let Some((_, sub)) = &p.subpat {
                pat_names(sub, names);
            }
        }
        syn::Pat::Tuple(p) => p.elems.iter().for_each(|p| pat_names(p, names)),
        syn::Pat::TupleStruct(p) => p.elems.iter().for_each(|p| pat_names(p, names)),
        syn::Pat::Struct(p) => p.fields.iter().for_each(|f| pat_names(&f.pat, names)),
        syn::Pat::Slice(p) => p.elems.iter().for_each(|p| pat_names(p, names)),
        syn::Pat::Or(p) => p.cases.iter().for_each(|p| pat_names(p, names)),
        syn::Pat::Reference(p) => pat_names(&p.pat, names),
        syn::Pat::Paren(p) => pat_names(&p.pat, names),
        syn::Pat::Type(p) => pat_names(&p.pat, names),
        _ => {}
    }
}

/// `BIND.command("NAME")`: a command the app names itself, if the kind sends
/// one with `command`.
fn command_shape(call: &syn::ExprMethodCall) -> Option<CandidateShape> {
    (call.method == "command").then(|| CandidateShape::Command {
        method: call.method.to_string(),
        name: call.args.first().and_then(string_lit),
    })
}
