//! Python usage candidates (ADR 0004): every reference to a name that may be a
//! Bind, with its shape, and the module's imports.
//!
//! Computed during the parse from the (kept) module body, span-free by
//! [`NodeId`](crate::ir::NodeId). Which candidates are Binds is only known
//! across modules, so that is decided later by [`super::uses`].
//!
//! Names are resolved with Python's own scoping: a name bound anywhere in a
//! function (a parameter, an assignment, a loop target, …) is that function's
//! local and shadows the module's — unless declared `global` — while imports,
//! in any scope, name what they import. Class bodies are a scope of their own
//! that nested functions skip; comprehensions and lambdas bind their targets.
//!
//! A reference through an imported *module* (`import app.db` then
//! `app.db.DB.query()`, or `from app import db` then `db.DB`) cannot be split
//! into module and name without the other files, so the chain is recorded at
//! each split point — `(app, db)`, `(app.db, DB)` — and resolution keeps
//! whichever one names a Bind.
//!
//! The same walk finds the services the module names: each call to
//! `encore.env.service`, or to an HTTP client adapter's `service_client`
//! (`encore.clients.httpx.service_client`), whose literal argument is a
//! service the module's service depends on; the frontends and gateways it
//! names, by `encore.env.frontend` and `encore.env.gateway`; and the
//! environment variables it reads by name (`os.getenv("X")`,
//! `os.environ["X"]`; ADR 0011). What a lookup returns is an ordinary value:
//! only the function itself must be called directly.

use std::collections::HashMap;

use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{Expr, ExprContext, Parameters, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::ir::{
    CandidateShape, ComponentKind, DiagDescriptor, EnvRead, ErrorCode, PermExpr, SdkName,
    ServiceOperation, ServiceRef, SymbolRef, UsageCandidate,
};
use crate::usage::{url_not_called, url_not_literal};

/// The SDK functions that look up a service, a frontend and a gateway.
const SERVICE_LOOKUP: &str = "encore.env.service";
const FRONTEND_LOOKUP: &str = "encore.env.frontend";
const GATEWAY_LOOKUP: &str = "encore.env.gateway";

/// What reads an environment variable in the standard library's `os`.
const OS_GETENV: &str = "os.getenv";
const OS_ENVIRON: &str = "os.environ";
const OS_ENVIRON_GET: &str = "os.environ.get";

/// The HTTP client adapters' functions returning a client for the service
/// they name.
const SERVICE_CLIENTS: &[&str] = &[
    "encore.clients.httpx.service_client",
    "encore.clients.httpx.sync_service_client",
    "encore.clients.requests.service_client",
    "encore.clients.aiohttp.service_client",
    "encore.clients.niquests.service_client",
    "encore.clients.niquests.sync_service_client",
];

/// An SDK function naming the service it reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceLookup {
    /// `encore.env.service(name)`: the service's name and base URL, and
    /// nothing else.
    BaseUrl,
    /// `service_client(service, **options)`: a client for the service, its
    /// other arguments the client's options.
    Client,
    /// `encore.env.frontend(name)`: a frontend and its URLs.
    FrontendUrl,
    /// `encore.env.gateway(name)`: a gateway and its URLs.
    GatewayUrl,
}

impl ServiceLookup {
    /// The kind of component it names.
    fn kind(self) -> ComponentKind {
        match self {
            ServiceLookup::BaseUrl | ServiceLookup::Client => ComponentKind::Service,
            ServiceLookup::FrontendUrl => ComponentKind::Frontend,
            ServiceLookup::GatewayUrl => ComponentKind::Gateway,
        }
    }
}

/// What the SDK function at the canonical `path` looks up, if it is one.
fn service_lookup(path: &str) -> Option<ServiceLookup> {
    match path {
        SERVICE_LOOKUP => Some(ServiceLookup::BaseUrl),
        FRONTEND_LOOKUP => Some(ServiceLookup::FrontendUrl),
        GATEWAY_LOOKUP => Some(ServiceLookup::GatewayUrl),
        _ if SERVICE_CLIENTS.contains(&path) => Some(ServiceLookup::Client),
        _ => None,
    }
}

use super::ids::SpanIndex;
use super::parseutil::ImportTable;

/// One import statement, anywhere in the module, as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyImport {
    /// The leading dots of a relative import (`from ..x import y` → 2).
    pub level: u32,
    /// The module path as written (`a.b`); empty for `from . import x`.
    pub module: String,
    /// The names a `from` import imports (`*` included); empty for `import a.b`.
    pub names: Vec<String>,
}

impl PyImport {
    /// Whether it imports from the SDK: `encore` or a module of it, as an
    /// absolute import.
    fn is_sdk(&self) -> bool {
        self.level == 0 && (self.module == "encore" || self.module.starts_with("encore."))
    }
}

/// Every import statement of the module, in source order.
pub(super) fn imports(body: &[Stmt]) -> Vec<PyImport> {
    struct Collect(Vec<PyImport>);
    impl<'a> Visitor<'a> for Collect {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            match stmt {
                Stmt::Import(imp) => {
                    for alias in &imp.names {
                        self.0.push(PyImport {
                            level: 0,
                            module: alias.name.to_string(),
                            names: Vec::new(),
                        });
                    }
                }
                Stmt::ImportFrom(imp) => self.0.push(PyImport {
                    level: imp.level,
                    module: imp
                        .module
                        .as_ref()
                        .map(|m| m.to_string())
                        .unwrap_or_default(),
                    names: imp.names.iter().map(|a| a.name.to_string()).collect(),
                }),
                _ => {}
            }
            walk_stmt(self, stmt);
        }
    }
    let mut collect = Collect(Vec::new());
    for stmt in body {
        collect.visit_stmt(stmt);
    }
    collect.0
}

/// What a name in some scope is bound to.
#[derive(Debug, Clone)]
enum Binding {
    /// A module-scope variable — possibly a Bind.
    Local(String),
    /// An imported name: `from spec import name`.
    Import { specifier: String, name: String },
    /// An imported module: `import a.b` binds `a` to module `a` (`chain` is
    /// the rest, `b`); `import a.b as m` binds `m` to `a.b`.
    Module { module: String },
    /// Anything else a scope binds: a local, a parameter, a loop target.
    Shadow,
}

#[derive(Default)]
struct Scope {
    names: HashMap<String, Binding>,
    /// Class bodies are skipped by the functions nested in them.
    is_class: bool,
    is_function: bool,
    /// Bindings in execution order for service lookups in this scope. Keep the
    /// final names separately for resource resolution and deferred closures.
    history: HashMap<String, Vec<(TextSize, Binding)>>,
}

impl Scope {
    fn bind(&mut self, name: String, binding: Binding, at: TextSize) {
        self.history
            .entry(name.clone())
            .or_default()
            .push((at, binding.clone()));
        self.names.insert(name, binding);
    }
}

/// What the usage walk finds in a module.
pub(super) struct Candidates {
    /// Each reference to a name that may be a Bind, with its shape.
    pub usage: Vec<UsageCandidate>,
    /// The services the module names, in source order.
    pub service_refs: Vec<ServiceRef>,
    /// The environment variables the module reads by name, in source order.
    pub env_reads: Vec<EnvRead>,
    /// The service lookups that do not say which service they name.
    pub diagnostics: Vec<DiagDescriptor>,
}

/// Every usage candidate in the module, and every service it names.
pub(super) fn candidates(
    body: &[Stmt],
    imports: &ImportTable,
    module_imports: &[PyImport],
    index: &SpanIndex,
) -> Candidates {
    let mut walker = Walker {
        scopes: vec![module_scope(body)],
        ancestors: Vec::new(),
        imports,
        imports_sdk: module_imports.iter().any(PyImport::is_sdk),
        index,
        out: Vec::new(),
        service_refs: Vec::new(),
        env_reads: Vec::new(),
        diagnostics: Vec::new(),
    };
    for stmt in body {
        walker.visit_stmt(stmt);
    }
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

/// What a module-scope name or dotted chain (`Outcome`, `labels.Outcome`)
/// names, through the module's imports: the module's own variable, or a name
/// of the module an import resolves to. `None` for anything else.
pub(super) fn module_symbol(body: &[Stmt], segments: &[String]) -> Option<SymbolRef> {
    let (root, rest) = segments.split_first()?;
    let scope = module_scope(body);
    match (scope.names.get(root.as_str()), rest) {
        (Some(Binding::Local(_)) | None, []) => Some(SymbolRef::Local(root.clone())),
        (Some(Binding::Import { specifier, name }), []) => Some(SymbolRef::Import {
            specifier: specifier.clone(),
            name: name.clone(),
        }),
        (Some(Binding::Import { specifier, name }), [module @ .., last]) => {
            let mut path = submodule(specifier, name);
            for m in module {
                path = format!("{path}.{m}");
            }
            Some(SymbolRef::Import {
                specifier: path,
                name: last.clone(),
            })
        }
        (Some(Binding::Module { module }), [path @ .., last]) => {
            let specifier = std::iter::once(module.as_str())
                .chain(path.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(".");
            Some(SymbolRef::Import {
                specifier,
                name: last.clone(),
            })
        }
        _ => None,
    }
}

fn module_scope(body: &[Stmt]) -> Scope {
    let mut scope = Scope::default();
    for stmt in body {
        bind_stmt(stmt, &mut scope, true);
    }
    scope
}

/// Records what `stmt` binds into `scope`, not descending into nested
/// function or class bodies (whose names are their own). At module scope,
/// bound names are the module's variables; elsewhere they shadow them.
fn bind_stmt(stmt: &Stmt, scope: &mut Scope, module: bool) {
    let variable = |name: &str| {
        if module {
            Binding::Local(name.to_string())
        } else {
            Binding::Shadow
        }
    };
    let bind_target = |target: &Expr, scope: &mut Scope| {
        for name in target_names(target) {
            scope.bind(name.clone(), variable(&name), stmt.range().end());
        }
    };
    match stmt {
        Stmt::FunctionDef(f) => {
            scope.bind(f.name.to_string(), variable(&f.name), stmt.range().end());
        }
        Stmt::ClassDef(c) => {
            scope.bind(c.name.to_string(), variable(&c.name), stmt.range().end());
        }
        Stmt::Assign(a) => a.targets.iter().for_each(|t| bind_target(t, scope)),
        Stmt::AnnAssign(a) => bind_target(&a.target, scope),
        Stmt::AugAssign(a) => bind_target(&a.target, scope),
        Stmt::For(f) => {
            for name in target_names(&f.target) {
                scope.bind(name.clone(), variable(&name), f.iter.range().end());
            }
            f.body
                .iter()
                .chain(&f.orelse)
                .for_each(|s| bind_stmt(s, scope, module));
        }
        Stmt::While(w) => w
            .body
            .iter()
            .chain(&w.orelse)
            .for_each(|s| bind_stmt(s, scope, module)),
        Stmt::If(i) => {
            i.body.iter().for_each(|s| bind_stmt(s, scope, module));
            for clause in &i.elif_else_clauses {
                clause.body.iter().for_each(|s| bind_stmt(s, scope, module));
            }
        }
        Stmt::With(w) => {
            for item in &w.items {
                if let Some(vars) = &item.optional_vars {
                    for name in target_names(vars) {
                        scope.bind(
                            name.clone(),
                            variable(&name),
                            item.context_expr.range().end(),
                        );
                    }
                }
            }
            w.body.iter().for_each(|s| bind_stmt(s, scope, module));
        }
        Stmt::Try(t) => {
            t.body
                .iter()
                .chain(&t.orelse)
                .chain(&t.finalbody)
                .for_each(|s| bind_stmt(s, scope, module));
            for handler in &t.handlers {
                let ruff_python_ast::ExceptHandler::ExceptHandler(h) = handler;
                if let Some(name) = &h.name {
                    scope.bind(name.to_string(), variable(name), h.range().start());
                }
                h.body.iter().for_each(|s| bind_stmt(s, scope, module));
            }
        }
        Stmt::Import(imp) => {
            for alias in &imp.names {
                match &alias.asname {
                    Some(asname) => {
                        scope.bind(
                            asname.to_string(),
                            Binding::Module {
                                module: alias.name.to_string(),
                            },
                            stmt.range().end(),
                        );
                    }
                    None => {
                        let top = alias.name.split('.').next().unwrap_or_default().to_string();
                        scope.bind(
                            top.clone(),
                            Binding::Module { module: top },
                            stmt.range().end(),
                        );
                    }
                }
            }
        }
        Stmt::ImportFrom(imp) => {
            let specifier = format!(
                "{}{}",
                ".".repeat(imp.level as usize),
                imp.module.as_ref().map(|m| m.as_str()).unwrap_or_default()
            );
            for alias in &imp.names {
                if alias.name.as_str() == "*" {
                    continue;
                }
                let local = alias.asname.as_ref().unwrap_or(&alias.name).to_string();
                scope.bind(
                    local,
                    Binding::Import {
                        specifier: specifier.clone(),
                        name: alias.name.to_string(),
                    },
                    stmt.range().end(),
                );
            }
        }
        _ => {}
    }
}

/// The names an assignment target binds.
fn target_names(target: &Expr) -> Vec<String> {
    match target {
        Expr::Name(n) => vec![n.id.to_string()],
        Expr::Tuple(t) => t.elts.iter().flat_map(target_names).collect(),
        Expr::List(l) => l.elts.iter().flat_map(target_names).collect(),
        Expr::Starred(s) => target_names(&s.value),
        _ => Vec::new(),
    }
}

/// A function's scope: its parameters and everything its body binds, minus
/// the names it declares `global`.
fn function_scope(parameters: &Parameters, body: &[Stmt]) -> Scope {
    let mut scope = Scope {
        is_function: true,
        ..Default::default()
    };
    for param in parameters.iter() {
        scope
            .names
            .insert(param.name().to_string(), Binding::Shadow);
    }
    for stmt in body {
        bind_stmt(stmt, &mut scope, false);
    }
    for name in global_names(body) {
        scope.names.remove(&name);
        scope.history.remove(&name);
    }
    scope
}

/// The names a function body declares `global`, wherever in its (own) body.
fn global_names(body: &[Stmt]) -> Vec<String> {
    struct Globals(Vec<String>);
    impl<'a> Visitor<'a> for Globals {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            match stmt {
                Stmt::Global(g) => self.0.extend(g.names.iter().map(|n| n.to_string())),
                // A nested function's declarations are its own.
                Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
                _ => walk_stmt(self, stmt),
            }
        }
    }
    let mut globals = Globals(Vec::new());
    for stmt in body {
        globals.visit_stmt(stmt);
    }
    globals.0
}

struct Walker<'a> {
    scopes: Vec<Scope>,
    /// The expressions enclosing the one being visited, outermost first.
    ancestors: Vec<&'a Expr>,
    imports: &'a ImportTable,
    /// Whether any import of the module, at any depth, is of the SDK: only
    /// through one can a name be an SDK service lookup.
    imports_sdk: bool,
    index: &'a SpanIndex<'a>,
    out: Vec<(u32, UsageCandidate)>,
    service_refs: Vec<(u32, ServiceRef)>,
    env_reads: Vec<(u32, EnvRead)>,
    diagnostics: Vec<DiagDescriptor>,
}

impl<'a> Visitor<'a> for Walker<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(f) => {
                for decorator in &f.decorator_list {
                    self.visit_expr(&decorator.expression);
                }
                for param in f.parameters.iter() {
                    if let Some(default) = param.default() {
                        self.visit_expr(default);
                    }
                }
                self.scopes.push(function_scope(&f.parameters, &f.body));
                for inner in &f.body {
                    self.visit_stmt(inner);
                }
                self.scopes.pop();
            }
            Stmt::ClassDef(c) => {
                for decorator in &c.decorator_list {
                    self.visit_expr(&decorator.expression);
                }
                if let Some(arguments) = &c.arguments {
                    for arg in arguments.args.iter() {
                        self.visit_expr(arg);
                    }
                }
                let mut scope = Scope {
                    is_class: true,
                    ..Default::default()
                };
                for inner in &c.body {
                    bind_stmt(inner, &mut scope, false);
                }
                self.scopes.push(scope);
                for inner in &c.body {
                    self.visit_stmt(inner);
                }
                self.scopes.pop();
            }
            // `os.environ["X"] += s` reads `X`, then writes it.
            Stmt::AugAssign(a) => {
                self.record_env_read(&a.target, true);
                walk_stmt(self, stmt);
            }
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr
            && let Some(lookup) = self.service_lookup(&call.func)
        {
            self.record_service_ref(call, lookup);
        }
        if matches!(expr, Expr::Call(_) | Expr::Subscript(_)) {
            self.record_env_read(expr, false);
        }
        // Attribute chains are otherwise consumed as a unit by `chain`.
        // Inspect their prefixes too, so function attributes such as __call__
        // cannot bypass the direct-call requirement.
        let mut prefix = expr;
        loop {
            let lookup = match prefix {
                Expr::Name(_) | Expr::Attribute(_) => self.service_lookup(prefix),
                _ => None,
            };
            if let Some(lookup) = lookup {
                let called = prefix.range() == expr.range()
                    && matches!(self.ancestors.last(), Some(Expr::Call(call)) if call.func.range() == expr.range());
                if !called {
                    self.invalid_service_ref(&url_not_called(lookup.kind()), prefix.range());
                }
                // The SDK chain contains no additional expressions to visit.
                return;
            }
            match prefix {
                Expr::Attribute(attribute) => prefix = &attribute.value,
                _ => break,
            }
        }
        match expr {
            Expr::Lambda(lambda) => {
                self.ancestors.push(expr);
                // Its defaults are evaluated where it is defined, before its
                // parameters shadow anything.
                let mut scope = Scope::default();
                if let Some(parameters) = &lambda.parameters {
                    for param in parameters.iter() {
                        if let Some(default) = param.default() {
                            self.visit_expr(default);
                        }
                        scope
                            .names
                            .insert(param.name().to_string(), Binding::Shadow);
                    }
                }
                self.scopes.push(scope);
                self.visit_expr(&lambda.body);
                self.scopes.pop();
                self.ancestors.pop();
                return;
            }
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {
                let (generators, elements): (&[ruff_python_ast::Comprehension], Vec<&Expr>) =
                    match expr {
                        Expr::ListComp(c) => (&c.generators, vec![&*c.elt]),
                        Expr::SetComp(c) => (&c.generators, vec![&*c.elt]),
                        Expr::DictComp(c) => (
                            &c.generators,
                            c.key
                                .as_deref()
                                .into_iter()
                                .chain(std::iter::once(&*c.value))
                                .collect(),
                        ),
                        Expr::Generator(c) => (&c.generators, vec![&*c.elt]),
                        _ => unreachable!(),
                    };
                self.ancestors.push(expr);
                // The first iterable is evaluated where the comprehension is,
                // before any of its targets is bound.
                if let Some(first) = generators.first() {
                    self.visit_expr(&first.iter);
                }
                let mut scope = Scope::default();
                for generator in generators {
                    for name in target_names(&generator.target) {
                        scope.names.insert(name, Binding::Shadow);
                    }
                }
                self.scopes.push(scope);
                for (i, generator) in generators.iter().enumerate() {
                    self.visit_expr(&generator.target);
                    if i > 0 {
                        self.visit_expr(&generator.iter);
                    }
                    for condition in &generator.ifs {
                        self.visit_expr(condition);
                    }
                }
                for element in elements {
                    self.visit_expr(element);
                }
                self.scopes.pop();
                self.ancestors.pop();
                return;
            }
            Expr::Name(_) | Expr::Attribute(_) if self.chain(expr) => return,
            _ => {}
        }
        self.ancestors.push(expr);
        walk_expr(self, expr);
        self.ancestors.pop();
    }
}

impl<'a> Walker<'a> {
    /// A call to a [`ServiceLookup`]: the component its literal argument
    /// names, passed positionally or as `name=`.
    fn record_service_ref(&mut self, call: &ruff_python_ast::ExprCall, lookup: ServiceLookup) {
        let args = &call.arguments.args[..];
        let keywords = &call.arguments.keywords[..];
        let kind = lookup.kind();
        let is_named = |kw: &&ruff_python_ast::Keyword| {
            kw.arg.as_ref().is_some_and(|name| name.as_str() == "name")
        };
        let argument = match lookup {
            ServiceLookup::BaseUrl | ServiceLookup::FrontendUrl | ServiceLookup::GatewayUrl => {
                match (args, keywords) {
                    ([arg], []) => Some(arg),
                    ([], [kw]) if is_named(&kw) => Some(&kw.value),
                    _ => None,
                }
            }
            // The client's options are keywords, `**options` included: the
            // service is the one positional argument, or `name=`.
            ServiceLookup::Client => {
                let mut named = keywords.iter().filter(is_named);
                match (args, named.next(), named.next()) {
                    ([arg], None, _) => Some(arg),
                    ([], Some(kw), None) => Some(&kw.value),
                    _ => None,
                }
            }
        };
        let name = argument.and_then(|arg| Some((super::litparse::as_string(arg)?, arg.range())));
        let Some((service, name_range)) = name else {
            self.invalid_service_ref(&url_not_literal(kind), call.range());
            return;
        };
        let Some(node_id) = self.index.node_id(call.range()) else {
            return;
        };
        let name_node_id = self.index.node_id(name_range).unwrap_or(node_id);
        self.service_refs.push((
            call.range().start().to_u32(),
            ServiceRef {
                service,
                kind,
                operation: ServiceOperation::BaseUrl,
                node_id: Some(node_id),
                name_node_id: Some(name_node_id),
            },
        ));
    }

    fn invalid_service_ref(&mut self, message: &str, range: TextRange) {
        self.diagnostics.push(DiagDescriptor {
            code: ErrorCode::InvalidServiceRef,
            message: message.to_string(),
            node_id: self.index.node_id(range),
        });
    }

    /// Resolve the SDK lookup through Python's lexical bindings, including
    /// aliases and function-local imports, without mistaking shadowed names.
    fn service_lookup(&self, callee: &Expr) -> Option<ServiceLookup> {
        if !self.imports_sdk {
            return None;
        }
        self.canonical_paths(callee, "encore")
            .iter()
            .find_map(|path| service_lookup(path))
    }

    /// The dotted paths a name or attribute chain may name, through Python's
    /// lexical bindings: one when a binding in scope decides it, else what
    /// the module's imports resolve it to. Empty for a shadowed name, and for
    /// one rooted at `package` that nothing imports.
    fn canonical_paths(&self, expr: &Expr, package: &str) -> Vec<String> {
        if matches!(expr, Expr::Name(name) if name.ctx != ExprContext::Load) {
            return Vec::new();
        }
        let Some(segs) = segments(expr) else {
            return Vec::new();
        };
        let Some((first, rest)) = segs.split_first() else {
            return Vec::new();
        };
        let mut path = match self.lookup_service(first, expr.range().start()) {
            Some(Binding::Import { specifier, name }) => submodule(specifier, name),
            Some(Binding::Module { module }) => module.clone(),
            Some(Binding::Local(_) | Binding::Shadow) => return Vec::new(),
            None if first == package => return Vec::new(),
            None => {
                return self
                    .imports
                    .resolve(&segs)
                    .into_iter()
                    .map(|path| path.join("."))
                    .collect();
            }
        };
        for segment in rest {
            path.push('.');
            path.push_str(segment);
        }
        vec![path]
    }

    /// Whether `expr` names the object or function at the dotted `path` of
    /// the standard library's `os` module.
    fn names_os(&self, expr: &Expr, path: &str) -> bool {
        self.canonical_paths(expr, "os").iter().any(|p| p == path)
    }

    /// A read of an environment variable, by a name the code writes out:
    /// `os.getenv("X")`, `os.environ.get("X")` and `os.environ["X"]`, the
    /// key passed positionally or as `key=` (ADR 0011). `os.environ["X"]` is
    /// read where it is loaded, or where `augmented` says an augmented
    /// assignment reads it before storing to it.
    fn record_env_read(&mut self, expr: &Expr, augmented: bool) {
        let name = match expr {
            Expr::Call(call) => {
                let func = &call.func;
                if !(self.names_os(func, OS_GETENV) || self.names_os(func, OS_ENVIRON_GET)) {
                    return;
                }
                let key = call.arguments.args.first().or_else(|| {
                    call.arguments
                        .keywords
                        .iter()
                        .find(|kw| kw.arg.as_ref().is_some_and(|a| a.as_str() == "key"))
                        .map(|kw| &kw.value)
                });
                key.and_then(super::litparse::as_string)
            }
            // A load: `os.environ["X"] = …` and `del os.environ["X"]` write.
            Expr::Subscript(sub) if sub.ctx == ExprContext::Load || augmented => {
                if !self.names_os(&sub.value, OS_ENVIRON) {
                    return;
                }
                super::litparse::as_string(&sub.slice)
            }
            _ => None,
        };
        let Some(name) = name else { return };
        let Some(node_id) = self.index.node_id(expr.range()) else {
            return;
        };
        self.env_reads.push((
            expr.range().start().to_u32(),
            EnvRead {
                name,
                at_build: false,
                node_id,
            },
        ));
    }

    /// Immediate code sees only bindings established before the expression.
    /// Function locals still shadow outer names before their first assignment;
    /// free variables in deferred function bodies use the enclosing final scope.
    fn lookup_service(&self, name: &str, at: TextSize) -> Option<&Binding> {
        let innermost = self.scopes.len() - 1;
        let mut deferred = false;
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if scope.is_class && depth != innermost {
                continue;
            }
            if deferred {
                if let Some(binding) = scope.names.get(name) {
                    return Some(binding);
                }
            } else if let Some(history) = scope.history.get(name) {
                if let Some((_, binding)) = history
                    .iter()
                    .filter(|(start, _)| *start <= at)
                    .max_by_key(|(start, _)| *start)
                {
                    return Some(binding);
                }
                if scope.is_function || depth == 0 {
                    return Some(&Binding::Shadow);
                }
            } else if let Some(binding) = scope.names.get(name) {
                return Some(binding);
            }
            deferred |= scope.is_function;
        }
        None
    }

    /// What a name refers to at the current point: the innermost scope binding
    /// it, skipping the class bodies enclosing a function.
    fn lookup(&self, name: &str) -> Option<&Binding> {
        let innermost = self.scopes.len() - 1;
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if scope.is_class && depth != innermost {
                continue;
            }
            if let Some(binding) = scope.names.get(name) {
                return Some(binding);
            }
        }
        None
    }

    /// Handles a maximal name/attribute chain rooted at a name (`db`,
    /// `db.query`, `app.db.DB.query`): records its candidates and returns true,
    /// or returns false when it is not a chain on a candidate name — leaving the
    /// expression to the normal walk.
    fn chain(&mut self, expr: &'a Expr) -> bool {
        // The chain's nodes, innermost (the name) first.
        let mut nodes: Vec<&'a Expr> = Vec::new();
        let mut cursor = expr;
        loop {
            nodes.push(cursor);
            match cursor {
                Expr::Attribute(a) => cursor = &a.value,
                Expr::Name(_) => break,
                _ => return false,
            }
        }
        nodes.reverse();
        let Expr::Name(root) = nodes[0] else {
            return false;
        };
        if root.ctx != ExprContext::Load {
            return false;
        }
        let names: Vec<String> = nodes
            .iter()
            .skip(1)
            .map(|n| match n {
                Expr::Attribute(a) => a.attr.to_string(),
                _ => unreachable!("chain nodes past the root are attributes"),
            })
            .collect();

        // Each (node index, target) reading of the chain.
        let readings: Vec<(usize, SymbolRef)> = match self.lookup(&root.id) {
            Some(Binding::Local(name)) => vec![(0, SymbolRef::Local(name.clone()))],
            Some(Binding::Import { specifier, name }) => {
                let mut out = vec![(
                    0,
                    SymbolRef::Import {
                        specifier: specifier.clone(),
                        name: name.clone(),
                    },
                )];
                // `from pkg import sub` may import a module: `sub.DB` is then
                // `DB` of `pkg.sub`.
                let mut module = submodule(specifier, name);
                for (k, attr) in names.iter().enumerate() {
                    out.push((
                        k + 1,
                        SymbolRef::Import {
                            specifier: module.clone(),
                            name: attr.clone(),
                        },
                    ));
                    module = format!("{module}.{attr}");
                }
                out
            }
            Some(Binding::Module { module }) => {
                let mut module = module.clone();
                let mut out = Vec::new();
                for (k, attr) in names.iter().enumerate() {
                    out.push((
                        k + 1,
                        SymbolRef::Import {
                            specifier: module.clone(),
                            name: attr.clone(),
                        },
                    ));
                    module = format!("{module}.{attr}");
                }
                out
            }
            Some(Binding::Shadow) | None => return false,
        };

        for (k, target) in readings {
            let (shape, anchor) = self.shape(&nodes, k);
            if let Some(node_id) = self.index.node_id(anchor) {
                self.out.push((
                    anchor.start().to_u32(),
                    UsageCandidate {
                        target,
                        shape,
                        node_id,
                    },
                ));
            }
        }
        // The chain holds no other expressions to walk.
        true
    }

    /// The shape of the chain's prefix ending at `nodes[k]`, from what
    /// encloses it, and the range its record points at.
    fn shape(&self, nodes: &[&'a Expr], k: usize) -> (CandidateShape, TextRange) {
        // The enclosing expressions of `nodes[k]`, innermost first: the rest of
        // the chain, then the chain's own ancestors.
        let mut enclosing: Vec<&Expr> = nodes[k + 1..].to_vec();
        enclosing.extend(self.ancestors.iter().rev().copied());

        let mut current = nodes[k];
        let mut i = 0;
        while let Some(Expr::Await(_)) = enclosing.get(i) {
            current = enclosing[i];
            i += 1;
        }
        match enclosing.get(i) {
            Some(Expr::Attribute(a)) => {
                let name = a.attr.to_string();
                match enclosing.get(i + 1) {
                    Some(Expr::Attribute(next_attr)) => {
                        // A typed command, `db.string.get[User](...)`, has a
                        // subscript between the command attribute and its call.
                        let (callee_range, call_index) = match enclosing.get(i + 2) {
                            Some(Expr::Subscript(sub))
                                if sub.value.range() == next_attr.range() =>
                            {
                                (sub.range(), i + 3)
                            }
                            _ => (next_attr.range(), i + 2),
                        };
                        if let Some(Expr::Call(next_call)) = enclosing.get(call_index)
                            && next_attr.value.range() == a.range()
                            && next_call.func.range() == callee_range
                        {
                            return (
                                CandidateShape::FieldMethodCall {
                                    field: name,
                                    method: next_attr.attr.to_string(),
                                },
                                next_call.range(),
                            );
                        }
                        (CandidateShape::FieldAccess(name), a.range())
                    }
                    Some(Expr::Call(call)) if call.func.range() == a.range() => {
                        // `bind.ref(P)`, whatever is done with what it returns.
                        if name == "ref" {
                            return (CandidateShape::Ref(ref_argument(call)), call.range());
                        }
                        // `bind.command("X")`, whatever builds on it.
                        if name == "command" {
                            let literal = call.arguments.args.first().and_then(|arg| match arg {
                                Expr::StringLiteral(s) => Some(s.value.to_str().to_string()),
                                _ => None,
                            });
                            let shape = CandidateShape::Command {
                                method: name,
                                name: literal,
                            };
                            return (shape, call.range());
                        }
                        if let (Some(Expr::Attribute(next_attr)), Some(Expr::Call(next_call))) =
                            (enclosing.get(i + 2), enclosing.get(i + 3))
                            && next_attr.value.range() == call.range()
                            && next_call.func.range() == next_attr.range()
                        {
                            return (
                                CandidateShape::MethodChain {
                                    first: name,
                                    then: next_attr.attr.to_string(),
                                },
                                next_call.range(),
                            );
                        }

                        (CandidateShape::MethodCall(name), call.range())
                    }

                    _ => (CandidateShape::FieldAccess(name), a.range()),
                }
            }
            Some(Expr::Call(call)) if call.func.range() == current.range() => {
                (CandidateShape::Call, call.range())
            }
            Some(Expr::Call(call)) => {
                let shape = match self.sdk_callee(&call.func) {
                    Some(func) => CandidateShape::SdkArg(func),
                    None => CandidateShape::Other,
                };
                (shape, call.range())
            }
            _ => (CandidateShape::Other, current.range()),
        }
    }

    /// The SDK function or class a callee names, through the module's imports:
    /// `pubsub.Subscription` → `(encore.pubsub, Subscription)`.
    fn sdk_callee(&self, callee: &Expr) -> Option<SdkName> {
        let segs = segments(callee)?;
        let path = self.imports.resolve(&segs).into_iter().next()?;
        let (name, module) = path.split_last()?;
        Some(SdkName::new(module.join("."), name.clone()))
    }
}

/// What a `ref(...)` call asks for, as written: `None` without an argument,
/// the permission's name for one (`pubsub.Publisher[Signup]` →
/// `pubsub.Publisher`), and an intersection for several — which the SDK does
/// not take, and resolution reports. A name is resolved through the module's
/// imports after the walk, as the TypeScript frontend's are.
fn ref_argument(call: &ruff_python_ast::ExprCall) -> Option<PermExpr> {
    let arguments = &call.arguments;
    if !arguments.keywords.is_empty() {
        return Some(PermExpr::Unsupported);
    }
    match &arguments.args[..] {
        [] => None,
        [one] => Some(perm_name(one)),
        several => Some(PermExpr::Intersection(
            several.iter().map(perm_name).collect(),
        )),
    }
}

/// A permission named by a reference's argument: a name or dotted name,
/// possibly subscripted with its message type.
fn perm_name(expr: &Expr) -> PermExpr {
    let expr = match expr {
        Expr::Subscript(s) => &*s.value,
        other => other,
    };
    let Some(mut segs) = super::perms::dotted(expr) else {
        return PermExpr::Unsupported;
    };
    let name = segs.pop().expect("a dotted name has a segment");
    PermExpr::Name {
        qualifier: (!segs.is_empty()).then(|| segs.join(".")),
        name,
    }
}

/// The module `from specifier import name` names when `name` is a submodule.
fn submodule(specifier: &str, name: &str) -> String {
    if specifier.ends_with('.') {
        format!("{specifier}{name}")
    } else {
        format!("{specifier}.{name}")
    }
}

/// A name/attribute chain as dotted segments: `pubsub.Topic` → `["pubsub",
/// "Topic"]`. `None` for anything else.
fn segments(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Name(n) => Some(vec![n.id.to_string()]),
        Expr::Attribute(a) => {
            let mut segs = segments(&a.value)?;
            segs.push(a.attr.to_string());
            Some(segs)
        }
        Expr::Subscript(s) => segments(&s.value),
        _ => None,
    }
}
