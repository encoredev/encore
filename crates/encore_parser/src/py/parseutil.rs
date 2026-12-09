//! AST-walking helpers for discovering Encore resource declarations in Python, the
//! analogue of [`crate::rs::parseutil`]. Resources are module-level assignments
//! (`NAME = pubsub.Topic("orders", ...)`) whose value is a constructor call
//! resolving — through the file's imports — to `encore.<module>.<Type>(...)`.
//!
//! Unlike Rust there is no `::new` method segment: in Python the called thing *is*
//! the type (or, for secrets, a function), so a tracked entry is a whole canonical
//! path like `encore.pubsub.Topic`. [`ImportTable`] resolves every Python import
//! form (`from encore import pubsub`, `from encore.pubsub import Topic [as T]`,
//! `import encore.pubsub [as ep]`, `from encore.pubsub import *`) to that path.

use std::collections::{HashMap, HashSet};

use ruff_python_ast::{Expr, ExprCall, Stmt};

/// The imports of a file, resolving a local leading identifier to its canonical
/// path under the `encore` package. Built by walking the file's `import` /
/// `from ... import ...` statements.
pub struct ImportTable {
    /// local name → canonical path segments (always starting with `encore`).
    map: HashMap<String, Vec<String>>,
    /// Glob prefixes (`from encore.pubsub import *` → `["encore", "pubsub"]`).
    globs: Vec<Vec<String>>,
}

impl ImportTable {
    /// Build the table from a module body's import statements. Only imports rooted
    /// at the `encore` package are recorded (others can't name a tracked resource).
    pub fn build(body: &[Stmt]) -> Self {
        let mut t = ImportTable {
            map: HashMap::new(),
            globs: Vec::new(),
        };
        for stmt in body {
            match stmt {
                // `import encore.pubsub` / `import encore.pubsub as ep`.
                Stmt::Import(imp) => {
                    for alias in &imp.names {
                        let canon: Vec<String> =
                            alias.name.split('.').map(str::to_string).collect();
                        if canon.first().map(String::as_str) != Some("encore") {
                            continue;
                        }
                        match &alias.asname {
                            // `import encore.pubsub as ep` → `ep` is the canonical path.
                            Some(asname) => t.record(asname.to_string(), canon),
                            // `import encore.pubsub` binds the top name `encore`, and
                            // the user writes the fully-qualified `encore.pubsub.Topic`.
                            None => t.record("encore".to_string(), vec!["encore".to_string()]),
                        }
                    }
                }
                // `from encore[.x] import y [as z]` / `from encore.pubsub import *`.
                Stmt::ImportFrom(imp) => {
                    let Some(module) = &imp.module else { continue };
                    let prefix: Vec<String> = module.split('.').map(str::to_string).collect();
                    if prefix.first().map(String::as_str) != Some("encore") {
                        continue;
                    }
                    for alias in &imp.names {
                        if alias.name.as_str() == "*" {
                            t.globs.push(prefix.clone());
                            continue;
                        }
                        let mut canon = prefix.clone();
                        canon.push(alias.name.to_string());
                        let local = alias
                            .asname
                            .as_ref()
                            .map(|a| a.to_string())
                            .unwrap_or_else(|| alias.name.to_string());
                        t.record(local, canon);
                    }
                }
                _ => {}
            }
        }
        t
    }

    fn record(&mut self, local: String, canon: Vec<String>) {
        if canon.first().map(String::as_str) == Some("encore") {
            self.map.insert(local, canon);
        }
    }

    /// The canonical candidate paths a written reference path could resolve to. A
    /// fully-qualified `encore....` path resolves to itself; a leading segment in
    /// the table expands to its canonical form; otherwise each in-scope glob prefix
    /// is tried.
    pub(super) fn resolve(&self, segs: &[String]) -> Vec<Vec<String>> {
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
        self.globs
            .iter()
            .map(|g| {
                let mut out = g.clone();
                out.extend_from_slice(segs);
                out
            })
            .collect()
    }

    /// Module prefixes of resolved calls, used to select resource extractors.
    pub fn referenced_modules(&self, body: &[Stmt]) -> HashSet<String> {
        use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};

        struct Calls<'a> {
            imports: &'a ImportTable,
            modules: HashSet<String>,
        }

        impl<'a> Visitor<'a> for Calls<'a> {
            fn visit_expr(&mut self, expr: &'a Expr) {
                if let Expr::Call(call) = expr
                    && let Some(segs) = callee_segments(&call.func)
                {
                    for path in self.imports.resolve(&segs) {
                        // Keep prefixes for calls such as Database.named(),
                        // but exclude the final callable name.
                        for end in 2..path.len() {
                            self.modules.insert(path[..end].join("."));
                        }
                    }
                }
                walk_expr(self, expr);
            }
        }

        let mut visitor = Calls {
            imports: self,
            modules: HashSet::new(),
        };
        for stmt in body {
            walk_stmt(&mut visitor, stmt);
        }
        visitor.modules
    }
}

/// A discovered constructor call bound to a module-level assignment, with
/// everything the resource extractors need, owned so it outlives the walk.
pub struct ConstructorRef {
    /// The constructor call node (cloned), used for its range and as the resource's
    /// constructor expression.
    pub call: ExprCall,
    /// The resolved canonical type path, e.g. `["encore", "pubsub", "Topic"]`.
    pub type_path: Vec<String>,
    /// Positional call arguments.
    pub args: Vec<Expr>,
    /// The assignment target the result is bound to, if any (`NAME = ...`).
    pub bind_name: Option<String>,
    /// Whether the call sits at module scope (a top-level assignment), not inside a
    /// function body.
    pub is_global: bool,
}

impl ConstructorRef {
    /// The constructed type's name (the last path segment), e.g. `"Topic"`.
    pub fn type_name(&self) -> &str {
        self.type_path.last().map(String::as_str).unwrap_or("")
    }
}

/// The constructors to track, keyed by canonical dotted path, e.g.
/// `"encore.pubsub.Topic"`.
pub struct TrackedCtors<'a>(HashSet<&'a str>);

impl<'a> TrackedCtors<'a> {
    pub fn new(entries: &'a [&'a str]) -> Self {
        Self(entries.iter().copied().collect())
    }

    fn matches(&self, type_path: &[String]) -> bool {
        self.0.contains(type_path.join(".").as_str())
    }
}

/// Walk `body` and collect every module-level assignment initializer (and every
/// call inside a function body, so misplaced resources can be diagnosed) whose
/// callee resolves to a tracked canonical path.
pub fn iter_constructor_refs(
    body: &[Stmt],
    imports: &ImportTable,
    tracked: &TrackedCtors,
) -> Vec<ConstructorRef> {
    let mut refs = Vec::new();
    collect_global(body, imports, tracked, &mut refs);
    // Every other tracked call — in a function or class body, or at module
    // level but not as an assignment's value (inside an `if` or `try`, wrapped
    // in another call) — is recorded as misplaced, so the resource is
    // diagnosed rather than silently dropped.
    let global: HashSet<ruff_text_size::TextRange> = refs.iter().map(|r| r.call.range).collect();
    collect_misplaced(body, imports, tracked, &global, &mut refs);
    refs
}

/// Collect tracked constructor calls that are the value of a module-level
/// assignment (`NAME = Type(...)` or `NAME: Ann = Type(...)`).
fn collect_global(
    body: &[Stmt],
    imports: &ImportTable,
    tracked: &TrackedCtors,
    refs: &mut Vec<ConstructorRef>,
) {
    for stmt in body {
        let (bind, value) = match stmt {
            Stmt::Assign(a) => {
                // Only a single simple `NAME = ...` target carries a bind name.
                let bind = match a.targets.as_slice() {
                    [Expr::Name(n)] => Some(n.id.to_string()),
                    _ => None,
                };
                (bind, a.value.as_ref())
            }
            Stmt::AnnAssign(a) => {
                let Some(value) = a.value.as_deref() else {
                    continue;
                };
                let bind = match a.target.as_ref() {
                    Expr::Name(n) => Some(n.id.to_string()),
                    _ => None,
                };
                (bind, value)
            }
            _ => continue,
        };
        let Expr::Call(call) = value else { continue };
        if let Some(type_path) = match_call(call, imports, tracked) {
            refs.push(ConstructorRef {
                call: call.clone(),
                type_path,
                args: call.arguments.args.to_vec(),
                bind_name: bind,
                is_global: true,
            });
        }
    }
}

/// Collect every tracked constructor call in `body` other than the module-level
/// assignment values in `global`, recording each as misplaced.
fn collect_misplaced(
    body: &[Stmt],
    imports: &ImportTable,
    tracked: &TrackedCtors,
    global: &HashSet<ruff_text_size::TextRange>,
    refs: &mut Vec<ConstructorRef>,
) {
    use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};

    struct CallVisitor<'a> {
        imports: &'a ImportTable,
        tracked: &'a TrackedCtors<'a>,
        global: &'a HashSet<ruff_text_size::TextRange>,
        refs: &'a mut Vec<ConstructorRef>,
    }
    impl<'a> Visitor<'a> for CallVisitor<'a> {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Call(call) = expr
                && !self.global.contains(&call.range)
                && let Some(type_path) = match_call(call, self.imports, self.tracked)
            {
                self.refs.push(ConstructorRef {
                    call: call.clone(),
                    type_path,
                    args: call.arguments.args.to_vec(),
                    bind_name: None,
                    is_global: false,
                });
            }
            walk_expr(self, expr);
        }
    }

    let mut v = CallVisitor {
        imports,
        tracked,
        global,
        refs,
    };
    for stmt in body {
        walk_stmt(&mut v, stmt);
    }
}

/// If `call`'s callee resolves (through the import table) to a tracked canonical
/// path, return that path.
fn match_call(
    call: &ExprCall,
    imports: &ImportTable,
    tracked: &TrackedCtors,
) -> Option<Vec<String>> {
    let segs = callee_segments(&call.func)?;
    imports
        .resolve(&segs)
        .into_iter()
        .find(|candidate| tracked.matches(candidate))
}

/// Flatten a callee expression into dotted segments: `pubsub.Topic` → `["pubsub",
/// "Topic"]`, `encore.pubsub.Topic` → `["encore", "pubsub", "Topic"]`, a bare
/// `Topic` → `["Topic"]`. `None` for anything that isn't a name/attribute chain.
pub(super) fn callee_segments(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Name(n) => Some(vec![n.id.to_string()]),
        Expr::Attribute(a) => {
            let mut segs = callee_segments(&a.value)?;
            segs.push(a.attr.to_string());
            Some(segs)
        }
        Expr::Subscript(s) => callee_segments(&s.value),
        _ => None,
    }
}

/// The SDK constant `expr` names through the file's imports, as its
/// canonical path: `storage.objects.Bucket` → `["encore", "storage", "objects", "Bucket"]`.
/// `None` when it names nothing under `encore` that `is_known` accepts.
pub fn sdk_constant(
    expr: &Expr,
    imports: &ImportTable,
    is_known: impl Fn(&[String]) -> bool,
) -> Option<Vec<String>> {
    let segs = match expr {
        Expr::Name(_) | Expr::Attribute(_) => callee_segments(expr)?,
        _ => return None,
    };
    imports
        .resolve(&segs)
        .into_iter()
        .find(|path| is_known(path))
}

/// The identifier a reference argument names (`ORDERS`), used for the topic a
/// subscription refers to. `None` for anything else (cross-module paths are left
/// unresolved in milestone 1, matching Go/Rust).
pub fn ident_text(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(n) => Some(n.id.to_string()),
        _ => None,
    }
}

/// A string-literal value, or `None` if the expression isn't a string literal.
pub fn string_lit(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_string()),
        _ => None,
    }
}

/// Whose a secret, config or metric is, as its declaration's `scope=`
/// keyword says: `Secret[str]("Key", scope="shared")`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The declaring service's own: no `scope`, or `scope="service"`.
    Service,
    Shared,
    Global,
}

impl Scope {
    pub fn secret(self) -> crate::ir::SecretScope {
        match self {
            Scope::Service => crate::ir::SecretScope::Service,
            Scope::Shared => crate::ir::SecretScope::Shared,
            Scope::Global => crate::ir::SecretScope::Global,
        }
    }

    pub fn config(self) -> crate::ir::ConfigScope {
        match self {
            Scope::Service => crate::ir::ConfigScope::Service,
            Scope::Shared => crate::ir::ConfigScope::Shared,
            Scope::Global => crate::ir::ConfigScope::Global,
        }
    }

    pub fn metric(self) -> crate::ir::MetricScope {
        match self {
            Scope::Service => crate::ir::MetricScope::Service,
            Scope::Shared => crate::ir::MetricScope::Shared,
            Scope::Global => crate::ir::MetricScope::Global,
        }
    }
}

/// The scope a `scope=` keyword's value names. It must be a string literal,
/// as a resource's name must: the parser reads it.
pub fn scope_value(value: &Expr) -> Result<Scope, String> {
    match string_lit(value).as_deref() {
        Some("service") => Ok(Scope::Service),
        Some("shared") => Ok(Scope::Shared),
        Some("global") => Ok(Scope::Global),
        Some(other) => Err(format!(
            "unknown scope \"{other}\": the scope is \"service\", \"shared\" or \"global\""
        )),
        None => Err(
            "the scope must be a string literal: \"service\", \"shared\" or \"global\"".to_string(),
        ),
    }
}

/// The scope and tags of a declaration whose options are `scope` and `tags`,
/// a config's: the service's own and none without them. Any other keyword is
/// an error with the range it is at; unpacked ones never get here
/// (`Sink::constructor_refs` refuses them).
pub fn scope_and_tags_options(
    call: &ExprCall,
    type_name: &str,
) -> Result<(Scope, crate::ir::Tags), (String, ruff_text_size::TextRange)> {
    use ruff_text_size::Ranged;

    let mut scope = Scope::Service;
    let mut tags = crate::ir::Tags::new();
    for kw in &call.arguments.keywords {
        match kw.arg.as_ref().map(|a| a.as_str()) {
            Some("scope") => scope = scope_value(&kw.value).map_err(|e| (e, kw.value.range()))?,
            Some("tags") => tags = crate::py::litparse::tags(Some(&kw.value))?,
            Some(arg) => {
                return Err((
                    format!(
                        "`{arg}` is not an option of a {type_name}: its options are `scope` and \
                         `tags`"
                    ),
                    kw.range(),
                ));
            }
            None => unreachable!("`Sink::constructor_refs` refuses unpacked options"),
        }
    }
    Ok((scope, tags))
}
