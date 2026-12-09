//! Environment variable reads in Go: `os.Getenv("PORT")` and
//! `os.LookupEnv("PORT")` read the variable they name (ADR 0011).
//!
//! `os` is matched as an import reference, the way `env.Service` is, so a
//! local or package-level name `os` that shadows the import is not a read. A
//! read whose name is not a string literal is left out: nothing is granted
//! from a read, so it is not an error either.

use std::collections::{HashMap, HashSet};

use encore_goparser::flat::visit::{AstNodePath, NodeRef, Visit, VisitControl, inspect_with_path};
use encore_goparser::flat::{Ast, Expr};

use crate::go::ids::SpanIndex;
use crate::go::parseutil::string_lit;
use crate::ir::EnvRead;

const OS: &str = "os";

/// The functions of `os` that read the variable their one argument names.
const READS: &[&str] = &["Getenv", "LookupEnv"];

/// The environment variables `file` reads by name, in source order.
/// `imports` maps an import name to its path, and `import_occurrences` holds
/// the start offsets of the identifiers that are import references.
pub(crate) fn env_reads(
    ast: &Ast,
    index: &SpanIndex,
    imports: &HashMap<String, String>,
    import_occurrences: &HashSet<u32>,
) -> Vec<EnvRead> {
    // Most files never import `os`: skip their walk.
    if !imports.values().any(|path| path == OS) {
        return Vec::new();
    }
    let mut walker = Walker {
        ast,
        imports,
        import_occurrences,
        index,
        reads: Vec::new(),
    };
    inspect_with_path(ast, &mut walker);
    walker.reads
}

struct Walker<'a> {
    ast: &'a Ast,
    imports: &'a HashMap<String, String>,
    import_occurrences: &'a HashSet<u32>,
    index: &'a SpanIndex<'a>,
    reads: Vec<EnvRead>,
}

impl<'a> Visit<'a> for Walker<'a> {
    fn visit(&mut self, node: NodeRef<'a>, _path: &AstNodePath<'a>) -> VisitControl {
        let NodeRef::CallExpr(call_id, call) = node else {
            return VisitControl::Continue;
        };
        let ast = self.ast;
        let Expr::Selector(sel) = ast.expr(call.fun) else {
            return VisitControl::Continue;
        };
        let Expr::Ident(qualifier) = ast.expr(sel.x) else {
            return VisitControl::Continue;
        };
        let start = (qualifier.name_pos.0 - 1).max(0) as u32;
        let is_read = READS.contains(&ast.str(sel.sel.name))
            && self.import_occurrences.contains(&start)
            && self
                .imports
                .get(ast.str(qualifier.name))
                .map(String::as_str)
                == Some(OS);
        if !is_read {
            return VisitControl::Continue;
        }
        let name = match ast.list(call.args) {
            [arg] => string_lit(ast, *arg),
            _ => None,
        };
        if let (Some(name), Some(node_id)) = (name, self.index.node_id(&call_id)) {
            self.reads.push(EnvRead {
                name,
                at_build: false,
                node_id,
            });
        }
        VisitControl::Continue
    }
}
