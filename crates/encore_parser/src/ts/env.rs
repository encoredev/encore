//! Environment variable reads in TypeScript and JavaScript (ADR 0011): a
//! member of an environment object, named in the code.
//!
//! The environment objects are `process.env` (the global `process`, or one
//! imported from `process`/`node:process`), `env` imported from those,
//! `Bun.env` and `import.meta.env` (Vite and the frameworks that follow it).
//! A read is `ENV.X`, `ENV["X"]`, a destructured `const { X } = ENV`, or
//! Deno's `Deno.env.get("X")`. Assigning to `ENV.X` or deleting it is not a
//! read. A name is resolved through semantic analysis, so a local `process`
//! that shadows the global is not Node's.

use std::collections::{HashMap, HashSet};

use oxc_ast::ast;
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Semantic, SymbolId};
use oxc_span::{GetSpan, Span};

use crate::ir::EnvRead;

use super::SpanIndex;

/// The modules `process` is imported from.
const PROCESS_MODULES: &[&str] = &["process", "node:process"];

/// What an imported name is, as far as the environment goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Imported {
    /// The `process` object: a default or namespace import of its module.
    Process,
    /// Its `env`: `import { env } from "node:process"`.
    Env,
}

/// The environment variables `program` reads by name, in source order.
pub(super) fn env_reads<'a>(
    program: &ast::Program<'a>,
    semantic: &Semantic<'a>,
    index: &SpanIndex,
) -> Vec<EnvRead> {
    let mut walker = Walker {
        semantic,
        index,
        imports: process_imports(program),
        writes: HashSet::new(),
        compound: false,
        reads: Vec::new(),
    };
    walker.visit_program(program);
    let mut reads = walker.reads;
    reads.sort_by_key(|(start, read)| (*start, read.node_id));
    reads.into_iter().map(|(_, read)| read).collect()
}

/// The names imported from `process`, by symbol.
fn process_imports(program: &ast::Program) -> HashMap<SymbolId, Imported> {
    let mut out = HashMap::new();
    for stmt in &program.body {
        let ast::Statement::ImportDeclaration(import) = stmt else {
            continue;
        };
        if import.import_kind.is_type() || !PROCESS_MODULES.contains(&import.source.value.as_str())
        {
            continue;
        }
        for spec in import.specifiers.iter().flatten() {
            match spec {
                ast::ImportDeclarationSpecifier::ImportSpecifier(s) => {
                    if !s.import_kind.is_type() && s.imported.name() == "env" {
                        out.insert(s.local.symbol_id(), Imported::Env);
                    }
                }
                ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                    out.insert(s.local.symbol_id(), Imported::Process);
                }
                ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                    out.insert(s.local.symbol_id(), Imported::Process);
                }
            }
        }
    }
    out
}

struct Walker<'s, 'a> {
    semantic: &'s Semantic<'a>,
    index: &'s SpanIndex<'a>,
    imports: HashMap<SymbolId, Imported>,
    /// The member expressions written rather than read: assigned to, or
    /// deleted.
    writes: HashSet<(u32, u32)>,
    /// Whether the assignment target visited next is a compound assignment's
    /// (`+=`, `??=`), which reads it before it writes it: no write.
    compound: bool,
    reads: Vec<(u32, EnvRead)>,
}

impl<'a> Walker<'_, 'a> {
    /// What an identifier names: an import from `process`, a global (`None`
    /// inside), or anything else (`None`).
    fn resolve(&self, id: &ast::IdentifierReference) -> Option<Option<Imported>> {
        match self
            .semantic
            .scoping()
            .get_reference(id.reference_id())
            .symbol_id()
        {
            None => Some(None),
            Some(symbol) => self.imports.get(&symbol).map(|imported| Some(*imported)),
        }
    }

    /// Whether `id` is the global named `name`, not shadowed.
    fn is_global(&self, id: &ast::IdentifierReference, name: &str) -> bool {
        id.name == name && self.resolve(id) == Some(None)
    }

    /// Whether `expr` is an environment object (see the module docs).
    fn is_env(&self, expr: &ast::Expression) -> bool {
        match unparenthesized(expr) {
            ast::Expression::Identifier(id) => self.resolve(id) == Some(Some(Imported::Env)),
            ast::Expression::StaticMemberExpression(m) if m.property.name == "env" => {
                match &m.object {
                    ast::Expression::Identifier(id) => {
                        self.is_global(id, "process")
                            || self.is_global(id, "Bun")
                            || self.resolve(id) == Some(Some(Imported::Process))
                    }
                    ast::Expression::MetaProperty(meta) => {
                        meta.meta.name == "import" && meta.property.name == "meta"
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn push(&mut self, name: &str, span: Span) {
        if self.writes.contains(&(span.start, span.end)) {
            return;
        }
        let Some(node_id) = self.index.lookup(span) else {
            return;
        };
        self.reads.push((
            span.start,
            EnvRead {
                name: name.to_string(),
                at_build: false,
                node_id,
            },
        ));
    }
}

impl<'a> Visit<'a> for Walker<'_, 'a> {
    fn visit_static_member_expression(&mut self, it: &ast::StaticMemberExpression<'a>) {
        if self.is_env(&it.object) {
            self.push(&it.property.name, it.span);
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_computed_member_expression(&mut self, it: &ast::ComputedMemberExpression<'a>) {
        if let ast::Expression::StringLiteral(name) = &it.expression
            && self.is_env(&it.object)
        {
            self.push(&name.value, it.span);
        }
        walk::walk_computed_member_expression(self, it);
    }

    // `Deno.env.get("X")`.
    fn visit_call_expression(&mut self, it: &ast::CallExpression<'a>) {
        if let ast::Expression::StaticMemberExpression(get) = &it.callee {
            let is_deno_env = get.property.name == "get"
                && matches!(&get.object, ast::Expression::StaticMemberExpression(env)
                    if env.property.name == "env"
                        && matches!(&env.object, ast::Expression::Identifier(id)
                            if self.is_global(id, "Deno")));
            if is_deno_env && let [ast::Argument::StringLiteral(name)] = it.arguments.as_slice() {
                self.push(&name.value, it.span);
            }
        }
        walk::walk_call_expression(self, it);
    }

    // `const { X, Y: y } = process.env`: a read of each named property,
    // anchored at the environment object.
    fn visit_variable_declarator(&mut self, it: &ast::VariableDeclarator<'a>) {
        if let (ast::BindingPattern::ObjectPattern(pattern), Some(init)) = (&it.id, &it.init)
            && self.is_env(init)
        {
            for property in &pattern.properties {
                if let Some(name) = property.key.static_name() {
                    self.push(&name, init.span());
                }
            }
        }
        walk::walk_variable_declarator(self, it);
    }

    // `process.env.X += s` reads `X`, then writes it.
    fn visit_assignment_expression(&mut self, it: &ast::AssignmentExpression<'a>) {
        self.compound = !it.operator.is_assign();
        walk::walk_assignment_expression(self, it);
    }

    fn visit_assignment_target(&mut self, it: &ast::AssignmentTarget<'a>) {
        if !std::mem::take(&mut self.compound) {
            let span = it.span();
            self.writes.insert((span.start, span.end));
        }
        walk::walk_assignment_target(self, it);
    }

    fn visit_unary_expression(&mut self, it: &ast::UnaryExpression<'a>) {
        if it.operator == ast::UnaryOperator::Delete {
            // `delete (process.env.X)` deletes the member inside, which is
            // what a read would be recorded at.
            let span = unparenthesized(&it.argument).span();
            self.writes.insert((span.start, span.end));
        }
        walk::walk_unary_expression(self, it);
    }
}

/// `expr` without the parentheses around it, however deep: unwrapped in a
/// loop rather than recursively, so no nesting exhausts the stack.
fn unparenthesized<'e, 'a>(mut expr: &'e ast::Expression<'a>) -> &'e ast::Expression<'a> {
    while let ast::Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}
