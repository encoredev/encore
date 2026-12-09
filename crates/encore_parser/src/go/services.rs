//! Service, frontend and gateway lookups in Go: `env.Service("users")` and
//! `clients.NewServiceClient("users")` name the service they reach,
//! `env.Frontend("web")` and `env.Gateway("api")` the frontend and gateway,
//! which the calling service then depends on, as `encore::env::service` does
//! in Rust. What a lookup returns can be used freely; the function itself must
//! be called directly.

use std::collections::{HashMap, HashSet};

use encore_goparser::flat::visit::{AstNodePath, NodeRef, Visit, VisitControl, inspect_with_path};
use encore_goparser::flat::{Ast, Expr};

use crate::go::ids::SpanIndex;
use crate::go::parseutil::string_lit;
use crate::ir::{ComponentKind, DiagDescriptor, ErrorCode, ServiceOperation, ServiceRef};

/// The SDK functions that name a component, by package import path, and the
/// kind of component they name.
const LOOKUPS: &[(&str, &str, ComponentKind)] = &[
    ("sdk.encore.dev/v2/env", "Service", ComponentKind::Service),
    ("sdk.encore.dev/v2/env", "Gateway", ComponentKind::Gateway),
    ("sdk.encore.dev/v2/env", "Frontend", ComponentKind::Frontend),
    (
        "sdk.encore.dev/v2/clients",
        "NewServiceClient",
        ComponentKind::Service,
    ),
];

fn not_literal(pkg: &str, func: &str, kind: ComponentKind) -> String {
    let kind = kind.noun();
    format!(
        "`{pkg}.{func}` takes the {kind}'s name as a string literal: \
         Encore reads which {kind} is reached from the call"
    )
}

fn not_called(pkg: &str, func: &str, kind: ComponentKind) -> String {
    let kind = kind.noun();
    format!(
        "`{pkg}.{func}` must be called directly, with the {kind}'s name: \
         Encore reads which {kind} is reached from the call, so it cannot be stored or \
         passed around"
    )
}

/// The services, frontends and gateways `file` looks up the URLs of, and the
/// lookups it makes in a way Encore cannot read. `imports` maps an import name to its path, and
/// `import_occurrences` holds the start offsets of the identifiers that are
/// import references.
pub(crate) fn service_refs(
    ast: &Ast,
    index: &SpanIndex,
    imports: &HashMap<String, String>,
    import_occurrences: &HashSet<u32>,
) -> (Vec<ServiceRef>, Vec<DiagDescriptor>) {
    let mut walker = Walker {
        ast,
        imports,
        import_occurrences,
        index,
        refs: Vec::new(),
        diagnostics: Vec::new(),
    };
    inspect_with_path(ast, &mut walker);
    (walker.refs, walker.diagnostics)
}

struct Walker<'a> {
    ast: &'a Ast,
    imports: &'a HashMap<String, String>,
    import_occurrences: &'a HashSet<u32>,
    index: &'a SpanIndex<'a>,
    refs: Vec<ServiceRef>,
    diagnostics: Vec<DiagDescriptor>,
}

impl<'a> Visit<'a> for Walker<'a> {
    fn visit(&mut self, node: NodeRef<'a>, path: &AstNodePath<'a>) -> VisitControl {
        let NodeRef::SelectorExpr(sel_id, sel) = node else {
            return VisitControl::Continue;
        };
        let ast = self.ast;
        let Expr::Ident(qualifier) = ast.expr(sel.x) else {
            return VisitControl::Continue;
        };
        let start = (qualifier.name_pos.0 - 1).max(0) as u32;
        let func = ast.str(sel.sel.name);
        if !self.import_occurrences.contains(&start) {
            return VisitControl::Continue;
        }
        let Some(import) = self.imports.get(ast.str(qualifier.name)) else {
            return VisitControl::Continue;
        };
        let Some(&(pkg_path, _, kind)) = LOOKUPS
            .iter()
            .find(|(p, name, _)| *p == import.as_str() && *name == func)
        else {
            return VisitControl::Continue;
        };
        // The package's name, as its documentation spells the call.
        let pkg = pkg_path.rsplit('/').next().unwrap_or(pkg_path);

        let call = match path.iter().next_back() {
            Some(parent) if parent.edge.field() == "fun" => match parent.node {
                NodeRef::CallExpr(id, call) => Some((id, call)),
                _ => None,
            },
            _ => None,
        };
        let Some((call_id, call)) = call else {
            self.invalid(&not_called(pkg, func, kind), self.index.node_id(&sel_id));
            return VisitControl::Continue;
        };
        let name = match ast.list(call.args) {
            [arg] => string_lit(ast, *arg).map(|name| (name, self.index.node_id(arg))),
            _ => None,
        };
        let Some((service, name_node_id)) = name else {
            self.invalid(&not_literal(pkg, func, kind), self.index.node_id(&call_id));
            return VisitControl::Continue;
        };
        let node_id = self.index.node_id(&call_id);
        self.refs.push(ServiceRef {
            service,
            kind,
            operation: ServiceOperation::BaseUrl,
            node_id,
            name_node_id: name_node_id.or(node_id),
        });
        VisitControl::Continue
    }
}

impl Walker<'_> {
    fn invalid(&mut self, message: &str, node_id: Option<crate::ir::NodeId>) {
        self.diagnostics.push(DiagDescriptor {
            code: ErrorCode::InvalidServiceRef,
            message: message.to_string(),
            node_id,
        });
    }
}
