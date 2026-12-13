//! Declarative `api.Service[S]` / `api.Group[S]` / `api.Stateless` tree
//! extraction for the Go API framework (ADR 0023).
//!
//! Supports both explicit Go 1.27 composite literals (`api.Routes[*Service]{…}`,
//! `[]string{…}`, `api.Tags{…}`) and Go 1.28 type-inferred elided composite
//! literals (`{…}`).

use std::collections::{BTreeMap, HashSet};

use encore_goparser::flat::{
    Ast, CompositeLit, Decl, Expr, ExprId, GenDecl, KeyValueExpr, SelectorExpr, Spec, StarExpr,
    UnaryExpr, ValueSpec,
};
use encore_goparser::token::Token;
use encore_gotypes::items::{DeclSyntax, DefKind, SignatureSyntax, TyExpr};
use encore_gotypes::ty::{TyCtx, TyKind, def_type, method_set};
use encore_gotypes::{
    ConstValue, Def, FileOrigin, FileScope, GoFile, GoWorkspace, Package, PkgVariant,
    eval_const_in, file_scope, lower_go_const_expr, package_by_path, package_scope, parse,
};

use crate::endpoint::{AdapterKind, ResolvedHandler, RouteDecl};
use crate::{Diagnostic, Location};

/// The runtime package declaring `Service`, `Group`, `Route`, and handler adapters.
pub const API_PACKAGE: &str = "framework.encore.dev/v2/api";

/// A discovered root `api.Service` (or `api.Stateless`) variable.
pub(crate) struct FoundService<'db> {
    pub name: String,
    pub pkg: Package<'db>,
    pub file: GoFile<'db>,
    pub expr: ExprId,
    pub location: Location,
}

/// Inherited properties propagated down `Service -> Group -> Route`.
#[derive(Debug, Clone, Default)]
struct Inherited {
    prefix: String,
    /// `None` means unset (inherit); `Some(gws)` overrides parent (empty = private).
    expose: Option<Vec<String>>,
    tags: BTreeMap<String, String>,
    sensitive: bool,
    /// `None` means unset (inherit / default); `Some(None)` = `api.NoBodyLimit`;
    /// `Some(Some(n))` = explicit byte limit.
    body_limit: Option<Option<u64>>,
}

/// Finds all top-level `api.Service[S]` / `api.Stateless` `var` declarations
/// in `packages`.
pub(crate) fn find_services<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    packages: &[Package<'db>],
) -> Vec<FoundService<'db>> {
    let mut found = Vec::new();
    for &pkg in packages {
        for &file in pkg.files(db) {
            let scope = file_scope(db, ws, pkg, file);
            if !imports_api(scope) {
                continue;
            }
            let parsed = parse(db, file);
            let Some(ast) = parsed.file.as_ref() else {
                continue;
            };
            for &decl_id in ast.list(ast.file.decls) {
                let Decl::Gen(GenDecl {
                    tok: Token::Var,
                    specs,
                    ..
                }) = ast.decl(decl_id)
                else {
                    continue;
                };
                for &spec_id in ast.list(*specs) {
                    let Spec::Value(ValueSpec {
                        names, typ, values, ..
                    }) = ast.spec(spec_id)
                    else {
                        continue;
                    };
                    let name_ids = ast.list(*names);
                    let value_ids = ast.list(*values);
                    for (i, &ident) in name_ids.iter().enumerate() {
                        let Some(&val_expr) = value_ids.get(i) else {
                            continue;
                        };
                        if !is_service_decl(scope, ast, *typ, val_expr) {
                            continue;
                        }
                        let name = ast.str(ident.name).to_string();
                        if let Some(location) = expr_location(db, file, ast, val_expr) {
                            found.push(FoundService {
                                name,
                                pkg,
                                file,
                                expr: val_expr,
                                location,
                            });
                        }
                    }
                }
            }
        }
    }
    found
}

/// Extracts all route declarations from a root `api.Service` variable.
pub(crate) fn extract_routes<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    found: &FoundService<'db>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<RouteDecl<'db>> {
    let mut routes = Vec::new();
    let mut visited = HashSet::new();
    let parsed = parse(db, found.file);
    let Some(ast) = parsed.file.as_ref() else {
        return routes;
    };
    let mut cx = WalkCx {
        db,
        ws,
        diagnostics,
        routes: &mut routes,
        visited: &mut visited,
    };
    cx.walk_group_expr(
        found.pkg,
        found.file,
        ast,
        found.expr,
        &Inherited::default(),
        true,
    );
    routes
}

struct WalkCx<'a, 'db> {
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    diagnostics: &'a mut Vec<Diagnostic>,
    routes: &'a mut Vec<RouteDecl<'db>>,
    visited: &'a mut HashSet<Def<'db>>,
}

impl<'a, 'db> WalkCx<'a, 'db> {
    fn error(&mut self, file: GoFile<'db>, ast: &Ast, expr: ExprId, message: impl Into<String>) {
        if let Some(location) = expr_location(self.db, file, ast, expr) {
            self.diagnostics.push(Diagnostic {
                location,
                message: message.into(),
            });
        }
    }

    fn walk_group_expr(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
        inherited: &Inherited,
        is_root: bool,
    ) {
        let expr = unparen(ast, expr);
        let scope = file_scope(self.db, self.ws, pkg, file);

        match ast.expr(expr) {
            Expr::CompositeLit(lit) => {
                if let Some(typ) = lit.typ
                    && !is_group_or_service_type(scope, ast, typ)
                {
                    self.error(
                        file,
                        ast,
                        expr,
                        "expected an `api.Service`, `api.Stateless`, or `api.Group` literal",
                    );
                    return;
                }
                self.walk_group_lit(pkg, file, ast, *lit, inherited, is_root);
            }
            Expr::Call(call) => {
                let Some(callee) = api_callee(scope, ast, call.fun) else {
                    self.error(
                        file,
                        ast,
                        expr,
                        "group must be an `api.Group` composite literal, a package-level group \
                         variable, or `api.Sub(...)`",
                    );
                    return;
                };
                if callee != "Sub" {
                    self.error(
                        file,
                        ast,
                        expr,
                        format!(
                            "unexpected `api.{callee}` in `Groups`; use `api.Sub(getter, group)` \
                             or an `api.Group` literal"
                        ),
                    );
                    return;
                }
                let args = ast.list(call.args);
                if args.len() != 2 {
                    self.error(
                        file,
                        ast,
                        expr,
                        "`api.Sub` takes two arguments: a receiver getter and an `api.Group`",
                    );
                    return;
                }
                self.walk_group_expr(pkg, file, ast, args[1], inherited, false);
            }
            Expr::Ident(id) => {
                let name = ast.str(id.name);
                let Some(&def) = package_scope(self.db, pkg).get(name) else {
                    self.error(file, ast, expr, format!("unknown group variable `{name}`"));
                    return;
                };
                self.walk_var_def(file, ast, expr, def, inherited);
            }
            Expr::Selector(sel) => {
                let Some(def) = resolve_pkg_selector_def(self.db, self.ws, scope, ast, *sel) else {
                    self.error(
                        file,
                        ast,
                        expr,
                        "group must be an `api.Group` composite literal, a package-level group \
                         variable, or `api.Sub(...)`",
                    );
                    return;
                };
                self.walk_var_def(file, ast, expr, def, inherited);
            }
            _ => {
                self.error(
                    file,
                    ast,
                    expr,
                    "group must be an `api.Group` composite literal, a package-level group \
                     variable, or `api.Sub(...)`",
                );
            }
        }
    }

    fn walk_var_def(
        &mut self,
        ref_file: GoFile<'db>,
        ref_ast: &Ast,
        ref_expr: ExprId,
        def: Def<'db>,
        inherited: &Inherited,
    ) {
        if def.key(self.db).kind != DefKind::Var {
            self.error(
                ref_file,
                ref_ast,
                ref_expr,
                format!(
                    "`{}` is not a package-level variable",
                    def.key(self.db).name
                ),
            );
            return;
        }
        if !self.visited.insert(def) {
            self.error(
                ref_file,
                ref_ast,
                ref_expr,
                format!(
                    "cyclic group reference involving `{}`",
                    def.key(self.db).name
                ),
            );
            return;
        }
        let target_file = def.file(self.db);
        let target_pkg = def.package(self.db);
        let var_name = def.key(self.db).name.clone();
        let target_parsed = parse(self.db, target_file);
        let Some(target_ast) = target_parsed.file.as_ref() else {
            self.visited.remove(&def);
            return;
        };
        if let Some(init_expr) = find_var_init(target_ast, &var_name) {
            self.walk_group_expr(
                target_pkg,
                target_file,
                target_ast,
                init_expr,
                inherited,
                false,
            );
        } else {
            self.error(
                ref_file,
                ref_ast,
                ref_expr,
                format!("group variable `{var_name}` has no initializer"),
            );
        }
        self.visited.remove(&def);
    }

    fn walk_group_lit(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        lit: CompositeLit,
        inherited: &Inherited,
        is_root: bool,
    ) {
        let mut next = inherited.clone();
        let mut routes_expr: Option<ExprId> = None;
        let mut groups_expr: Option<ExprId> = None;

        for &elt in ast.list(lit.elts) {
            let Expr::KeyValue(KeyValueExpr { key, value, .. }) = ast.expr(elt) else {
                self.error(
                    file,
                    ast,
                    elt,
                    "fields of `api.Service` and `api.Group` must be keyed by field name",
                );
                continue;
            };
            let Expr::Ident(field) = ast.expr(*key) else {
                self.error(file, ast, *key, "expected a struct field name");
                continue;
            };
            let field_name = ast.str(field.name);
            let val = *value;
            match field_name {
                "Use" | "Intercept" => {
                    // Runtime middleware expression; ignored by static API extraction.
                }
                "Expose" => {
                    if let Some(gws) = self.eval_string_slice(pkg, file, ast, val, "Expose") {
                        next.expose = Some(gws);
                    }
                }
                "Tags" => {
                    if let Some(tags) = self.eval_tags_map(pkg, file, ast, val) {
                        next.tags.extend(tags);
                    }
                }
                "Sensitive" => {
                    if let Some(b) = self.eval_bool(pkg, file, ast, val, "Sensitive") {
                        next.sensitive |= b;
                    }
                }
                "BodyLimit" => {
                    if let Some(limit) = self.eval_body_limit(pkg, file, ast, val) {
                        next.body_limit = Some(limit);
                    }
                }
                "Routes" => routes_expr = Some(val),
                "Groups" => groups_expr = Some(val),
                other => {
                    let kind = if is_root { "api.Service" } else { "api.Group" };
                    self.error(
                        file,
                        ast,
                        *key,
                        format!("unknown field `{other}` on `{kind}`"),
                    );
                }
            }
        }

        if let Some(re) = routes_expr {
            self.walk_routes_map(pkg, file, ast, re, &next);
        }
        if let Some(ge) = groups_expr {
            self.walk_groups_map(pkg, file, ast, ge, &next);
        }
    }

    fn walk_routes_map(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
        inherited: &Inherited,
    ) {
        let expr = unparen(ast, expr);
        let Expr::CompositeLit(lit) = ast.expr(expr) else {
            self.error(
                file,
                ast,
                expr,
                "`Routes` must be a map literal (`api.Routes[...]{...}` or `{...}`)",
            );
            return;
        };
        for &elt in ast.list(lit.elts) {
            let Expr::KeyValue(KeyValueExpr { key, value, .. }) = ast.expr(elt) else {
                self.error(
                    file,
                    ast,
                    elt,
                    "each entry in `Routes` must be a `\"pattern\": { ... }` pair",
                );
                continue;
            };
            let Some(pattern) = self.eval_string(pkg, file, ast, *key, "route pattern") else {
                continue;
            };
            self.parse_route_entry(pkg, file, ast, *key, &pattern, *value, inherited);
        }
    }

    fn walk_groups_map(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
        inherited: &Inherited,
    ) {
        let expr = unparen(ast, expr);
        let Expr::CompositeLit(lit) = ast.expr(expr) else {
            self.error(
                file,
                ast,
                expr,
                "`Groups` must be a map literal (`api.Groups[...]{...}` or `{...}`)",
            );
            return;
        };
        for &elt in ast.list(lit.elts) {
            let Expr::KeyValue(KeyValueExpr { key, value, .. }) = ast.expr(elt) else {
                self.error(
                    file,
                    ast,
                    elt,
                    "each entry in `Groups` must be a `\"/prefix\": { ... }` pair",
                );
                continue;
            };
            let Some(prefix) = self.eval_string(pkg, file, ast, *key, "group prefix") else {
                continue;
            };
            if !prefix.is_empty() && !prefix.starts_with('/') {
                self.error(
                    file,
                    ast,
                    *key,
                    format!("group prefix {prefix:?} must start with `/`"),
                );
                continue;
            }
            let mut sub = inherited.clone();
            sub.prefix = join_paths(&inherited.prefix, &prefix);
            self.walk_group_expr(pkg, file, ast, *value, &sub, false);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_route_entry(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        key_expr: ExprId,
        pattern: &str,
        value_expr: ExprId,
        inherited: &Inherited,
    ) {
        let value_expr = unparen(ast, value_expr);
        let Expr::CompositeLit(lit) = ast.expr(value_expr) else {
            self.error(
                file,
                ast,
                value_expr,
                "route value must be an `api.Route` composite literal",
            );
            return;
        };
        let Some(location) = expr_location(self.db, file, ast, key_expr) else {
            return;
        };

        let mut name_override: Option<String> = None;
        let mut doc_override: Option<String> = None;
        let mut methods_field: Option<Vec<String>> = None;
        let mut expose = inherited.expose.clone();
        let mut tags = inherited.tags.clone();
        let mut sensitive = inherited.sensitive;
        let mut body_limit = inherited.body_limit;
        let mut route_body_limit = false;
        let mut handle_expr: Option<ExprId> = None;

        for &elt in ast.list(lit.elts) {
            let Expr::KeyValue(KeyValueExpr { key, value, .. }) = ast.expr(elt) else {
                self.error(
                    file,
                    ast,
                    elt,
                    "fields of `api.Route` must be keyed by field name",
                );
                continue;
            };
            let Expr::Ident(field) = ast.expr(*key) else {
                self.error(file, ast, *key, "expected a struct field name");
                continue;
            };
            let field_name = ast.str(field.name);
            let val = *value;
            match field_name {
                "Name" => {
                    name_override = self.eval_string(pkg, file, ast, val, "Name");
                }
                "Doc" => {
                    doc_override = self.eval_string(pkg, file, ast, val, "Doc");
                }
                "Methods" => {
                    methods_field = self
                        .eval_string_slice(pkg, file, ast, val, "Methods")
                        .filter(|methods| !methods.is_empty());
                }
                "Expose" => {
                    if let Some(gws) = self.eval_string_slice(pkg, file, ast, val, "Expose") {
                        expose = Some(gws);
                    }
                }
                "Tags" => {
                    if let Some(t) = self.eval_tags_map(pkg, file, ast, val) {
                        tags.extend(t);
                    }
                }
                "Sensitive" => {
                    if let Some(b) = self.eval_bool(pkg, file, ast, val, "Sensitive") {
                        sensitive |= b;
                    }
                }
                "BodyLimit" => {
                    if let Some(limit) = self.eval_body_limit(pkg, file, ast, val) {
                        body_limit = Some(limit);
                        route_body_limit = true;
                    }
                }
                "Use" | "Intercept" => {
                    // Runtime middleware expression; ignored statically.
                }
                "Handle" => {
                    handle_expr = Some(val);
                }
                other => {
                    self.error(
                        file,
                        ast,
                        *key,
                        format!("unknown field `{other}` on `api.Route`"),
                    );
                }
            }
        }

        let Some(handle_expr) = handle_expr else {
            self.error(
                file,
                ast,
                value_expr,
                format!("route {pattern:?} must set `Handle`"),
            );
            return;
        };

        let Some((adapter, handler)) = self.parse_handle(pkg, file, ast, handle_expr) else {
            return;
        };

        let (key_methods, rel_path) = split_pattern(pattern);
        if key_methods.is_some() && methods_field.is_some() {
            self.error(
                file,
                ast,
                value_expr,
                format!(
                    "route {pattern:?} specifies HTTP methods in both its pattern key and `Methods`"
                ),
            );
            return;
        }
        if !rel_path.starts_with('/') {
            self.error(
                file,
                ast,
                key_expr,
                format!("route path {rel_path:?} must start with `/`"),
            );
            return;
        }
        let full_path = join_paths(&inherited.prefix, rel_path);

        self.routes.push(RouteDecl {
            location,
            full_path,
            explicit_methods: key_methods.or(methods_field),
            name_override,
            doc_override,
            expose: expose.unwrap_or_default(),
            tags,
            sensitive,
            body_limit,
            route_body_limit,
            adapter,
            handler,
        });
    }

    fn parse_handle(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
    ) -> Option<(AdapterKind, ResolvedHandler<'db>)> {
        let expr = unparen(ast, expr);
        let Expr::Call(call) = ast.expr(expr) else {
            self.error(
                file,
                ast,
                expr,
                "`Handle` must be a call to an `api` handler adapter (for example, \
                 `api.Handler((*Service).Get)`, `api.Raw((*Service).Webhook)`, or \
                 `api.Func(Get)`)",
            );
            return None;
        };
        let scope = file_scope(self.db, self.ws, pkg, file);
        let Some(adapter_name) = api_callee(scope, ast, call.fun) else {
            self.error(
                file,
                ast,
                call.fun,
                "`Handle` must call an adapter from `framework.encore.dev/v2/api`",
            );
            return None;
        };
        let Some(adapter) = AdapterKind::from_name(adapter_name) else {
            self.error(
                file,
                ast,
                call.fun,
                format!("unknown handler adapter `api.{adapter_name}`"),
            );
            return None;
        };
        let args = ast.list(call.args);
        // Unary adapters accept runtime interceptors after the handler.
        // Only the handler contributes to the endpoint's API.
        let unary = matches!(adapter, AdapterKind::Typed { .. });
        if args.is_empty() || (!unary && args.len() != 1) {
            self.error(
                file,
                ast,
                expr,
                format!(
                    "`api.{adapter_name}` expects a handler function or method expression{}",
                    if unary {
                        " followed by optional interceptors"
                    } else {
                        " and no other arguments"
                    }
                ),
            );
            return None;
        }
        let arg = unparen(ast, args[0]);
        let handler = if adapter.stateless() {
            self.resolve_stateless_handler(pkg, file, scope, ast, arg)?
        } else {
            self.resolve_method_handler(pkg, file, scope, ast, arg)?
        };
        Some((adapter, handler))
    }

    fn resolve_stateless_handler(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        scope: &FileScope<'db>,
        ast: &Ast,
        arg: ExprId,
    ) -> Option<ResolvedHandler<'db>> {
        let def = match ast.expr(arg) {
            Expr::Ident(id) => {
                let name = ast.str(id.name);
                match package_scope(self.db, pkg).get(name).copied() {
                    Some(def) => def,
                    None => {
                        self.error(file, ast, arg, format!("unknown function `{name}`"));
                        return None;
                    }
                }
            }
            Expr::Selector(sel) => {
                match resolve_pkg_selector_def(self.db, self.ws, scope, ast, *sel) {
                    Some(def) => def,
                    None => {
                        self.error(
                            file,
                            ast,
                            arg,
                            "stateless handler must be a package-level function",
                        );
                        return None;
                    }
                }
            }
            _ => {
                self.error(
                    file,
                    ast,
                    arg,
                    "stateless handler must be a package-level function (for example `Get` or \
                     `handlers.Get`)",
                );
                return None;
            }
        };
        if def.key(self.db).kind != DefKind::Func {
            self.error(
                file,
                ast,
                arg,
                format!(
                    "`{}` is not a package-level function; use `api.Handler` for methods",
                    def.key(self.db).name
                ),
            );
            return None;
        }
        Some(ResolvedHandler::Func { def })
    }

    fn resolve_method_handler(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        scope: &FileScope<'db>,
        ast: &Ast,
        arg: ExprId,
    ) -> Option<ResolvedHandler<'db>> {
        let Expr::Selector(sel) = ast.expr(arg) else {
            self.error(
                file,
                ast,
                arg,
                "handler must be a method expression such as `(*Service).Get` or `Handler.Get`",
            );
            return None;
        };
        let method_name = ast.str(sel.sel.name).to_string();
        let recv_expr = unparen(ast, sel.x);
        let (pointer, type_expr) = match ast.expr(recv_expr) {
            Expr::Star(StarExpr { x, .. }) => (true, unparen(ast, *x)),
            _ => (false, recv_expr),
        };
        // Strip optional generic type arguments `T[A]` to resolve the named type.
        let base_expr = match ast.expr(type_expr) {
            Expr::Index(idx) => unparen(ast, idx.x),
            Expr::IndexList(idx) => unparen(ast, idx.x),
            _ => type_expr,
        };
        let type_def = match ast.expr(base_expr) {
            Expr::Ident(id) => {
                let name = ast.str(id.name);
                match package_scope(self.db, pkg).get(name).copied() {
                    Some(def) if def.key(self.db).kind == DefKind::Type => def,
                    _ => {
                        self.error(
                            file,
                            ast,
                            base_expr,
                            format!(
                                "`{name}` is not a named type; pass a method expression like \
                                 `(*Service).{method_name}`, or use `api.Func` for a plain function"
                            ),
                        );
                        return None;
                    }
                }
            }
            Expr::Selector(tsel) => {
                match resolve_pkg_selector_def(self.db, self.ws, scope, ast, *tsel) {
                    Some(def) if def.key(self.db).kind == DefKind::Type => def,
                    _ => {
                        self.error(
                            file,
                            ast,
                            base_expr,
                            format!(
                                "receiver must be a named type; pass a method expression like \
                                 `(*pkg.Service).{method_name}`"
                            ),
                        );
                        return None;
                    }
                }
            }
            _ => {
                self.error(
                    file,
                    ast,
                    arg,
                    "handler must be a method expression such as `(*Service).Get` or `Handler.Get`",
                );
                return None;
            }
        };

        let receiver_ty = def_type(self.db, type_def);
        let methods = method_set(self.db, receiver_ty);
        let Some(found) = methods.iter().find(|m| &*m.name == method_name.as_str()) else {
            self.error(
                file,
                ast,
                arg,
                format!(
                    "type `{}` has no method `{method_name}`",
                    type_def.key(self.db).name
                ),
            );
            return None;
        };

        if let Some(mdef) = found.def {
            Some(ResolvedHandler::Method {
                receiver_def: type_def,
                pointer: pointer || found.pointer_receiver,
                method_def: mdef,
                sig: found.sig,
            })
        } else {
            // Interface method.
            let (iface_def, sig_syntax, doc) =
                find_interface_method_syntax(self.db, self.ws, type_def, &method_name)?;
            Some(ResolvedHandler::InterfaceMethod {
                receiver_def: type_def,
                declaring_iface: iface_def,
                method_name,
                sig: found.sig,
                sig_syntax,
                doc,
            })
        }
    }

    fn eval_string(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
        what: &str,
    ) -> Option<String> {
        let ce = lower_go_const_expr(ast, expr);
        let ctx = TyCtx { pkg, file, iota: 0 };
        match eval_const_in(self.db, ctx, &ce, 0) {
            ConstValue::Str(s) => Some(s.to_string()),
            _ => {
                self.error(file, ast, expr, format!("{what} must be a string constant"));
                None
            }
        }
    }

    fn eval_bool(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
        what: &str,
    ) -> Option<bool> {
        let ce = lower_go_const_expr(ast, expr);
        let ctx = TyCtx { pkg, file, iota: 0 };
        match eval_const_in(self.db, ctx, &ce, 0) {
            ConstValue::Bool(b) => Some(b),
            _ => {
                self.error(
                    file,
                    ast,
                    expr,
                    format!("{what} must be a boolean constant"),
                );
                None
            }
        }
    }

    fn eval_string_slice(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
        what: &str,
    ) -> Option<Vec<String>> {
        let expr = unparen(ast, expr);
        if let Expr::Ident(id) = ast.expr(expr)
            && ast.str(id.name) == "nil"
        {
            return None;
        }
        let Expr::CompositeLit(lit) = ast.expr(expr) else {
            self.error(
                file,
                ast,
                expr,
                format!("{what} must be a string slice literal (`[]string{{...}}` or `{{...}}`)"),
            );
            return None;
        };
        let mut out = Vec::new();
        for &elt in ast.list(lit.elts) {
            if let Some(s) = self.eval_string(pkg, file, ast, elt, what) {
                out.push(s);
            }
        }
        Some(out)
    }

    fn eval_tags_map(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
    ) -> Option<BTreeMap<String, String>> {
        let expr = unparen(ast, expr);
        if let Expr::Ident(id) = ast.expr(expr)
            && ast.str(id.name) == "nil"
        {
            return Some(BTreeMap::new());
        }
        let Expr::CompositeLit(lit) = ast.expr(expr) else {
            self.error(
                file,
                ast,
                expr,
                "`Tags` must be a map literal (`api.Tags{\"k\": \"v\"}` or `{\"k\": \"v\"}`)",
            );
            return None;
        };
        let mut out = BTreeMap::new();
        for &elt in ast.list(lit.elts) {
            let Expr::KeyValue(KeyValueExpr { key, value, .. }) = ast.expr(elt) else {
                self.error(
                    file,
                    ast,
                    elt,
                    "each entry in `Tags` must be a `\"key\": \"value\"` pair",
                );
                continue;
            };
            let Some(k) = self.eval_string(pkg, file, ast, *key, "tag key") else {
                continue;
            };
            let Some(v) = self.eval_string(pkg, file, ast, *value, "tag value") else {
                continue;
            };
            if out.insert(k.clone(), v).is_some() {
                self.error(file, ast, *key, format!("tag \"{k}\" is written twice"));
            }
        }
        Some(out)
    }

    /// Evaluates `BodyLimit` (`int64`): `0` = inherit/default, `< 0` (`api.NoBodyLimit`) =
    /// `Some(None)` (unlimited), `> 0` = `Some(Some(n))`.
    fn eval_body_limit(
        &mut self,
        pkg: Package<'db>,
        file: GoFile<'db>,
        ast: &Ast,
        expr: ExprId,
    ) -> Option<Option<u64>> {
        let scope = file_scope(self.db, self.ws, pkg, file);
        let val = eval_api_int(self.db, pkg, file, scope, ast, expr);
        match val {
            Some(0) => None,
            Some(n) if n < 0 => Some(None),
            Some(n) => match u64::try_from(n) {
                Ok(n) => Some(Some(n)),
                Err(_) => {
                    self.error(file, ast, expr, "`BodyLimit` is too large");
                    None
                }
            },
            None => {
                self.error(
                    file,
                    ast,
                    expr,
                    "`BodyLimit` must be an integer constant (for example `4 * api.MiB` or `api.NoBodyLimit`)",
                );
                None
            }
        }
    }
}

/// Evaluates an integer expression, recognizing `framework.encore.dev/v2/api`
/// byte-size constants even when the `api` dependency source is not loaded.
fn eval_api_int<'db>(
    db: &'db dyn salsa::Database,
    pkg: Package<'db>,
    file: GoFile<'db>,
    scope: &FileScope<'db>,
    ast: &Ast,
    expr: ExprId,
) -> Option<i128> {
    let expr = unparen(ast, expr);
    match ast.expr(expr) {
        Expr::Selector(_) => {
            if let Some(name) = api_callee(scope, ast, expr) {
                return api_const_int(name);
            }
        }
        Expr::Unary(UnaryExpr { op, x, .. }) => {
            let v = eval_api_int(db, pkg, file, scope, ast, *x)?;
            return match op {
                Token::Sub => v.checked_neg(),
                Token::Add => Some(v),
                _ => None,
            };
        }
        Expr::Binary(bin) => {
            let l = eval_api_int(db, pkg, file, scope, ast, bin.x)?;
            let r = eval_api_int(db, pkg, file, scope, ast, bin.y)?;
            return match bin.op {
                Token::Mul => l.checked_mul(r),
                Token::Add => l.checked_add(r),
                Token::Sub => l.checked_sub(r),
                Token::Quo if r != 0 => l.checked_div(r),
                Token::Shl if (0..128).contains(&r) => l.checked_shl(r as u32),
                Token::Shr if (0..128).contains(&r) => l.checked_shr(r as u32),
                _ => None,
            };
        }
        _ => {}
    }
    let ce = lower_go_const_expr(ast, expr);
    let ctx = TyCtx { pkg, file, iota: 0 };
    match eval_const_in(db, ctx, &ce, 0) {
        ConstValue::Int(n) => Some(n),
        _ => None,
    }
}

fn api_const_int(name: &str) -> Option<i128> {
    Some(match name {
        "B" => 1,
        "KB" => 1_000,
        "KiB" => 1 << 10,
        "MB" => 1_000_000,
        "MiB" => 1 << 20,
        "GB" => 1_000_000_000,
        "GiB" => 1 << 30,
        "DefaultBodyLimit" => crate::model::DEFAULT_BODY_LIMIT as i128,
        "NoBodyLimit" => -1,
        _ => return None,
    })
}

fn imports_api(scope: &FileScope<'_>) -> bool {
    scope.imports.values().any(|p| &**p == API_PACKAGE)
}

fn is_service_decl(
    scope: &FileScope<'_>,
    ast: &Ast,
    spec_typ: Option<ExprId>,
    val_expr: ExprId,
) -> bool {
    let val = unparen(ast, val_expr);
    let Expr::CompositeLit(lit) = ast.expr(val) else {
        return false;
    };
    let typ = lit.typ.or(spec_typ);
    typ.is_some_and(|t| is_api_service_type(scope, ast, t))
}

fn is_api_service_type(scope: &FileScope<'_>, ast: &Ast, expr: ExprId) -> bool {
    matches!(api_callee(scope, ast, expr), Some("Service" | "Stateless"))
}

fn is_group_or_service_type(scope: &FileScope<'_>, ast: &Ast, expr: ExprId) -> bool {
    matches!(
        api_callee(scope, ast, expr),
        Some("Service" | "Stateless" | "Group" | "StatelessGroup")
    )
}

/// If `expr` refers to `api.Name` or `api.Name[...]` where `api` imports
/// `framework.encore.dev/v2/api`, returns `Some("Name")`.
fn api_callee<'a>(scope: &FileScope<'_>, ast: &'a Ast, expr: ExprId) -> Option<&'a str> {
    let expr = unparen(ast, expr);
    let base = match ast.expr(expr) {
        Expr::Index(idx) => unparen(ast, idx.x),
        Expr::IndexList(idx) => unparen(ast, idx.x),
        _ => expr,
    };
    let Expr::Selector(SelectorExpr { x, sel }) = ast.expr(base) else {
        return None;
    };
    let Expr::Ident(pkg_id) = ast.expr(unparen(ast, *x)) else {
        return None;
    };
    let pkg_name = ast.str(pkg_id.name);
    if scope
        .imports
        .get(pkg_name)
        .is_some_and(|p| &**p == API_PACKAGE)
    {
        Some(ast.str(sel.name))
    } else {
        None
    }
}

fn resolve_pkg_selector_def<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    scope: &FileScope<'db>,
    ast: &Ast,
    sel: SelectorExpr,
) -> Option<Def<'db>> {
    let Expr::Ident(pkg_id) = ast.expr(unparen(ast, sel.x)) else {
        return None;
    };
    let pkg_alias = ast.str(pkg_id.name);
    let import_path = scope.imports.get(pkg_alias)?;
    let target_pkg = package_by_path(db, ws, import_path.clone(), PkgVariant::Normal)?;
    let member = ast.str(sel.sel.name);
    package_scope(db, target_pkg).get(member).copied()
}

fn find_var_init(ast: &Ast, var_name: &str) -> Option<ExprId> {
    for &decl_id in ast.list(ast.file.decls) {
        let Decl::Gen(GenDecl {
            tok: Token::Var,
            specs,
            ..
        }) = ast.decl(decl_id)
        else {
            continue;
        };
        for &spec_id in ast.list(*specs) {
            let Spec::Value(ValueSpec { names, values, .. }) = ast.spec(spec_id) else {
                continue;
            };
            let name_ids = ast.list(*names);
            let value_ids = ast.list(*values);
            for (i, &ident) in name_ids.iter().enumerate() {
                if ast.str(ident.name) == var_name {
                    return value_ids.get(i).copied();
                }
            }
        }
    }
    None
}

/// Finds the `SignatureSyntax` and doc comment of `method_name` on interface
/// `iface_def` (recursing into embedded interfaces with a cycle guard).
fn find_interface_method_syntax<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    iface_def: Def<'db>,
    method_name: &str,
) -> Option<(Def<'db>, SignatureSyntax, Option<String>)> {
    let mut visited = HashSet::new();
    find_interface_method_inner(db, ws, iface_def, method_name, &mut visited)
}

fn find_interface_method_inner<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    iface_def: Def<'db>,
    method_name: &str,
    visited: &mut HashSet<Def<'db>>,
) -> Option<(Def<'db>, SignatureSyntax, Option<String>)> {
    if !visited.insert(iface_def) {
        return None;
    }
    let DeclSyntax::Type(ts) = &**iface_def.syntax(db) else {
        return None;
    };
    let TyExpr::Interface(iface) = &ts.rhs else {
        // Alias or named type over another interface: follow named type.
        if let TyKind::Named { def, .. } = def_type(db, iface_def).kind(db)
            && def != iface_def
        {
            return find_interface_method_inner(db, ws, def, method_name, visited);
        }
        return None;
    };
    if let Some((_, sig)) = iface.methods.iter().find(|(n, _)| &**n == method_name) {
        let doc = interface_method_doc(db, iface_def, method_name);
        return Some((iface_def, sig.clone(), doc));
    }
    // Search embedded interfaces.
    let scope = file_scope(db, ws, iface_def.package(db), iface_def.file(db));
    for embed in &iface.embeds {
        let embedded_def = match embed {
            TyExpr::Name(n) => package_scope(db, iface_def.package(db)).get(n).copied(),
            TyExpr::Qualified { pkg, name } => scope
                .imports
                .get(pkg)
                .and_then(|p| package_by_path(db, ws, p.clone(), PkgVariant::Normal))
                .and_then(|p| package_scope(db, p).get(name).copied()),
            _ => None,
        };
        if let Some(edef) = embedded_def
            && let Some(found) = find_interface_method_inner(db, ws, edef, method_name, visited)
        {
            return Some(found);
        }
    }
    None
}

/// Extracts the doc comment on method `method_name` inside `iface_def`'s
/// `interface { ... }` block from its AST.
fn interface_method_doc<'db>(
    db: &'db dyn salsa::Database,
    iface_def: Def<'db>,
    method_name: &str,
) -> Option<String> {
    let file = iface_def.file(db);
    let parsed = parse(db, file);
    let ast = parsed.file.as_ref()?;
    let iface_name = &*iface_def.key(db).name;
    for &decl_id in ast.list(ast.file.decls) {
        let Decl::Gen(GenDecl {
            tok: Token::Type,
            specs,
            ..
        }) = ast.decl(decl_id)
        else {
            continue;
        };
        for &spec_id in ast.list(*specs) {
            let Spec::Type(ts) = ast.spec(spec_id) else {
                continue;
            };
            if ast.str(ts.name.name) != iface_name {
                continue;
            }
            let Expr::Interface(it) = ast.expr(ts.typ?) else {
                continue;
            };
            let fl = ast.field_list(it.methods);
            for &field_id in ast.list(fl.list) {
                let field = ast.field(field_id);
                let has_name = ast
                    .list(field.names)
                    .iter()
                    .any(|&ident| ast.str(ident.name) == method_name);
                if has_name {
                    let doc = field.doc.or(field.comment)?;
                    let text = comment_group_text(ast, doc);
                    return (!text.is_empty()).then_some(text);
                }
            }
        }
    }
    None
}

fn comment_group_text(ast: &Ast, group_id: encore_goparser::flat::CommentGroupId) -> String {
    let group = ast.comment_group(group_id);
    let mut lines = Vec::new();
    for comment in ast.list(group.list) {
        let raw = ast.str(comment.text);
        if let Some(rest) = raw.strip_prefix("//") {
            lines.push(
                rest.strip_prefix(' ')
                    .unwrap_or(rest)
                    .trim_end()
                    .to_string(),
            );
        } else if let Some(rest) = raw.strip_prefix("/*").and_then(|s| s.strip_suffix("*/")) {
            for line in rest.lines() {
                lines.push(line.trim().to_string());
            }
        }
    }
    lines.join("\n").trim().to_string()
}

fn unparen(ast: &Ast, mut expr: ExprId) -> ExprId {
    while let Expr::Paren(p) = ast.expr(expr) {
        expr = p.x;
    }
    expr
}

/// Splits `"GET /users/{id}"` or `"GET,POST /search"` into
/// `(Some(["GET", "POST"]), "/search")`, or `"/users/{id}"` into `(None, "/users/{id}")`.
fn split_pattern(pattern: &str) -> (Option<Vec<String>>, &str) {
    let s = pattern.trim();
    if let Some((head, tail)) = s.split_once(char::is_whitespace) {
        let path = tail.trim_start();
        if !path.is_empty() && !head.starts_with('/') {
            let methods: Vec<String> = head
                .split(',')
                .filter(|m| !m.is_empty())
                .map(|m| m.to_string())
                .collect();
            return (Some(methods), path);
        }
    }
    (None, s)
}

/// Joins a group prefix and a relative path without duplicating `/`.
pub(crate) fn join_paths(prefix: &str, rel: &str) -> String {
    let p = prefix.trim_end_matches('/');
    if p.is_empty() {
        return if rel.is_empty() {
            "/".into()
        } else {
            rel.to_string()
        };
    }
    if rel.is_empty() || rel == "/" {
        return p.to_string();
    }
    format!("{p}/{}", rel.trim_start_matches('/'))
}

pub(crate) fn expr_location<'db>(
    db: &'db dyn salsa::Database,
    file: GoFile<'db>,
    ast: &Ast,
    expr: ExprId,
) -> Option<Location> {
    let FileOrigin::App(sf) = file.origin(db) else {
        return None;
    };
    let start = (ast.expr_pos(expr).0 - 1).max(0) as u32;
    let end = (ast.expr_end(expr).0 - 1).max(start as i32) as u32;
    Some(Location {
        file_id: sf.file_id(db),
        start,
        end,
    })
}
