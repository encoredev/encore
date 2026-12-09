//! Tree-walking helpers for discovering Encore resource references in Go, the
//! analogue of [`crate::ts::parseutil`]. We walk the flat tree
//! ([`encore_goparser::flat`]) with its path-tracking [`inspect_with_path`]
//! and read the nodes directly.

use std::collections::{HashMap, HashSet};

use encore_goparser::flat::visit::{AstNodePath, NodeRef, Visit, VisitControl, inspect_with_path};
use encore_goparser::flat::{Ast, Expr, ExprId, Ident, Spec};
use encore_goparser::token::Token;

/// The packages imported by a file, mapping local alias → import path. The alias
/// is the explicit rename (`import p "sdk.encore.dev/v2/pubsub"`) or, by default,
/// the last path segment (`sdk.encore.dev/v2/pubsub` → `pubsub`).
pub fn imported_packages(ast: &Ast) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for &spec in ast.list(ast.file.imports) {
        let Spec::Import(spec) = ast.spec(spec) else {
            continue;
        };
        if spec.path.kind != Token::String {
            continue;
        }
        let path = unquote(ast.str(spec.path.value));
        let alias = spec
            .name
            .map(|id| ast.str(id.name).to_string())
            .unwrap_or_else(|| last_segment(&path).to_owned());
        out.insert(alias, path);
    }
    out
}

/// Resolves which import an identifier names, for the resource walk.
///
/// Two tiers, because the walk runs in two situations:
///
/// - **Resolved**: built from the semantic layer. The alias table is
///   clause-correct (an un-aliased import of `lib/go-util` whose package
///   clause says `util` is keyed `util`), and each identifier *occurrence* is
///   classified — so a package-level `var postgres = …` shadowing the import,
///   or a body-local `postgres := …`, stops `postgres.NewDatabase` from
///   matching at exactly the occurrences it shadows.
/// - **Syntactic**: from the file's own import declarations, with no
///   occurrence information. The fallback for a file outside any known module
///   (a lone fixture with no `go.mod`), matching the old behavior.
pub struct GoNameResolver {
    /// alias → import path.
    imports: HashMap<String, String>,
    /// Start offsets (file-local) of identifier occurrences that ARE import
    /// references. `None` in the syntactic tier: every occurrence of a known
    /// alias counts.
    import_occurrences: Option<HashSet<u32>>,
    /// The import path of the package this file belongs to, when known.
    self_package: Option<String>,
    /// Start offsets of occurrences that are package-scope references —
    /// what a bare cross-resource reference (`Orders`) resolves through.
    pkg_scope_occurrences: Option<HashSet<u32>>,
}

impl GoNameResolver {
    /// The syntactic tier: this file's own import declarations.
    pub fn syntactic(ast: &Ast) -> Self {
        GoNameResolver {
            imports: imported_packages(ast),
            import_occurrences: None,
            self_package: None,
            pkg_scope_occurrences: None,
        }
    }

    /// The resolved tier: a clause-correct alias table plus the occurrences
    /// classified as import and package-scope references.
    pub fn resolved(
        imports: HashMap<String, String>,
        import_occurrences: HashSet<u32>,
        self_package: String,
        pkg_scope_occurrences: HashSet<u32>,
    ) -> Self {
        GoNameResolver {
            imports,
            import_occurrences: Some(import_occurrences),
            self_package: Some(self_package),
            pkg_scope_occurrences: Some(pkg_scope_occurrences),
        }
    }

    /// Resolves a cross-resource reference expression — `Orders` or
    /// `other.Orders` — to the (package, variable) it names. `None` when the
    /// expression is not a resolvable reference, or in the syntactic tier
    /// (which has no package identity to resolve against).
    pub fn resolve_target(&self, ast: &Ast, expr: ExprId) -> Option<crate::ir::ResourceTarget> {
        match ast.expr(expr) {
            Expr::Ident(id) => {
                let package = self.self_package.clone()?;
                let occurrences = self.pkg_scope_occurrences.as_ref()?;
                let start = (id.name_pos.0 - 1).max(0) as u32;
                occurrences
                    .contains(&start)
                    .then(|| crate::ir::ResourceTarget {
                        package,
                        name: ast.str(id.name).to_string(),
                    })
            }
            Expr::Selector(sel) => {
                let Expr::Ident(pkg) = ast.expr(sel.x) else {
                    return None;
                };
                let package = self.import_path_at(ast, *pkg)?.to_string();
                Some(crate::ir::ResourceTarget {
                    package,
                    name: ast.str(sel.sel.name).to_string(),
                })
            }
            Expr::Paren(p) => self.resolve_target(ast, p.x),
            _ => None,
        }
    }

    /// A reference's text as written: `Orders`, or `other.Orders`.
    pub fn reference_text(ast: &Ast, expr: ExprId) -> Option<String> {
        match ast.expr(expr) {
            Expr::Ident(id) => Some(ast.str(id.name).to_string()),
            Expr::Selector(sel) => match ast.expr(sel.x) {
                Expr::Ident(pkg) => {
                    Some(format!("{}.{}", ast.str(pkg.name), ast.str(sel.sel.name)))
                }
                _ => None,
            },
            Expr::Paren(p) => Self::reference_text(ast, p.x),
            _ => None,
        }
    }

    /// The import path an identifier occurrence names, position-precise when
    /// occurrence information exists.
    pub fn import_path_at(&self, ast: &Ast, ident: Ident) -> Option<&str> {
        if let Some(occurrences) = &self.import_occurrences {
            let start = (ident.name_pos.0 - 1).max(0) as u32;
            if !occurrences.contains(&start) {
                return None;
            }
        }
        self.imports.get(ast.str(ident.name)).map(String::as_str)
    }

    /// The import path an alias names, ignoring positions — for contexts
    /// with no identifier at hand (a unit table keyed by alias). Package-level
    /// only: a body-local shadow is invisible to this form.
    pub fn import_path_of(&self, alias: &str) -> Option<&str> {
        self.imports.get(alias).map(String::as_str)
    }

    /// Every import path the file can refer to, for the extractor gate.
    pub fn import_paths(&self) -> impl Iterator<Item = &str> {
        self.imports.values().map(String::as_str)
    }
}

/// A discovered `pkg.NewX[...](...)` constructor call, with everything the
/// resource extractors need, as ids into the walked tree.
pub struct ConstructorRef {
    /// The constructor call expression, used for its id and as the resource's
    /// constructor expression.
    pub call: ExprId,
    /// The constructor function name, e.g. `"NewTopic"`.
    pub func: String,
    /// Generic type arguments (`[Msg]`), in order.
    pub type_args: Vec<ExprId>,
    /// Positional call arguments.
    pub args: Vec<ExprId>,
    /// The package-level variable the result is bound to, if any.
    pub bind_name: Option<String>,
    /// Whether the call sits at package scope (not inside a function body).
    pub is_global: bool,
}

/// The constructor functions to track for one import path, e.g.
/// `("sdk.encore.dev/v2/pubsub", &["NewTopic"])`.
pub struct TrackedFuncs<'a>(HashMap<&'a str, &'a [&'a str]>);

impl<'a> TrackedFuncs<'a> {
    pub fn new(entries: &'a [(&'a str, &'a [&'a str])]) -> Self {
        Self(entries.iter().copied().collect())
    }

    fn matches(&self, import_path: &str, func: &str) -> bool {
        self.0
            .get(import_path)
            .is_some_and(|funcs| funcs.contains(&func))
    }
}

/// Walk `ast` and collect every constructor call whose `pkg.Func` resolves to a
/// tracked `(import_path, func)`.
pub fn iter_constructor_refs(
    ast: &Ast,
    resolver: &GoNameResolver,
    tracked: &TrackedFuncs,
) -> Vec<ConstructorRef> {
    struct Collector<'a> {
        ast: &'a Ast,
        resolver: &'a GoNameResolver,
        tracked: &'a TrackedFuncs<'a>,
        refs: Vec<ConstructorRef>,
    }
    impl<'a> Visit<'a> for Collector<'a> {
        fn visit(&mut self, node: NodeRef<'a>, path: &AstNodePath<'a>) -> VisitControl {
            let NodeRef::CallExpr(call_id, call) = node else {
                return VisitControl::Continue;
            };
            let ast = self.ast;
            let Some((alias, func, type_args)) = split_callee(ast, call.fun) else {
                return VisitControl::Continue;
            };
            let Some(import_path) = self.resolver.import_path_at(ast, alias) else {
                return VisitControl::Continue;
            };
            if !self.tracked.matches(import_path, func) {
                return VisitControl::Continue;
            }

            let is_global = !path
                .iter()
                .any(|f| matches!(f.node, NodeRef::FuncDecl(..) | NodeRef::FuncLit(..)));

            self.refs.push(ConstructorRef {
                call: call_id,
                func: func.to_owned(),
                type_args,
                args: ast.list(call.args).to_vec(),
                bind_name: bind_name_for(ast, path),
                is_global,
            });
            VisitControl::Continue
        }
    }

    let mut collector = Collector {
        ast,
        resolver,
        tracked,
        refs: Vec::new(),
    };
    inspect_with_path(ast, &mut collector);
    collector.refs
}

/// Split a call's `Fun` into `(package_alias, func_name, type_args)`, unwrapping
/// the `IndexExpr`/`IndexListExpr` that generics introduce. `None` if the callee
/// isn't a `pkg.Func` selector.
pub(crate) fn split_callee(ast: &Ast, fun: ExprId) -> Option<(Ident, &str, Vec<ExprId>)> {
    let (selector, type_args) = match ast.expr(fun) {
        Expr::Index(index) => (index.x, vec![index.index]),
        Expr::IndexList(index) => (index.x, ast.list(index.indices).to_vec()),
        _ => (fun, Vec::new()),
    };
    let Expr::Selector(sel) = ast.expr(selector) else {
        return None;
    };
    let Expr::Ident(pkg) = ast.expr(sel.x) else {
        return None;
    };
    Some((*pkg, ast.str(sel.sel.name), type_args))
}

/// The package-level variable a constructor call is bound to: when the call is
/// the value of a `var x = ...` spec, the matching name from the spec. `None` for
/// any other position (an argument, a standalone expression, …).
fn bind_name_for(ast: &Ast, path: &AstNodePath) -> Option<String> {
    let parent = path.parent()?;
    let NodeRef::ValueSpec(_, spec) = parent.node else {
        return None;
    };
    // `Values[i]` pairs with `Names[i]`.
    let idx = parent.edge.index()?;
    Some(ast.str(ast.list(spec.names).get(idx)?.name).to_string())
}

/// Strip the surrounding quotes from a Go string literal and resolve the common
/// escape sequences. Adequate for resource names and import paths (no
/// numeric-escape handling).
pub fn unquote(lit: &str) -> String {
    // Raw string literals (`...`) are taken verbatim: Go does not interpret
    // escape sequences inside backquoted strings.
    if let Some(inner) = lit.strip_prefix('`').and_then(|s| s.strip_suffix('`')) {
        return inner.to_owned();
    }
    let inner = lit
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(lit);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The last `/`-separated segment of an import path.
fn last_segment(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The identifier text of a plain identifier reference (e.g. the topic or
/// cache cluster a resource refers to). `None` for anything else
/// (cross-package selectors are left unresolved in milestone 1, matching TS).
pub fn ident_text(ast: &Ast, expr: ExprId) -> Option<String> {
    match ast.expr(expr) {
        Expr::Ident(id) => Some(ast.str(id.name).to_string()),
        _ => None,
    }
}

/// A string-literal value from a basic-literal argument, or `None` if the
/// expression isn't a string literal.
pub fn string_lit(ast: &Ast, expr: ExprId) -> Option<String> {
    match ast.expr(expr) {
        Expr::BasicLit(lit) if lit.kind == Token::String => Some(unquote(ast.str(lit.value))),
        _ => None,
    }
}
