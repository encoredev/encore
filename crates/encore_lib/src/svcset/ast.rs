//! AST node types for svcset expressions.

/// A parsed svcset expression.
///
/// Mirrors the node types of the Go `svcset` package, collapsed into a single
/// enum. Recursive operands are boxed. Every variant carries `pos`, the
/// starting byte offset of the expression in the input (for error reporting).
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// Union of two expressions: `x | y` or `x, y`.
    Union {
        left: Box<Expr>,
        right: Box<Expr>,
        pos: usize,
    },
    /// Intersection of two expressions: `x & y`.
    Intersect {
        left: Box<Expr>,
        right: Box<Expr>,
        pos: usize,
    },
    /// Set difference: `x ~ y` (infix).
    Diff {
        left: Box<Expr>,
        right: Box<Expr>,
        pos: usize,
    },
    /// Complement (negation): `~x`.
    Complement { operand: Box<Expr>, pos: usize },
    /// Transitive dependencies: `x::` (postfix).
    TransitiveDeps { operand: Box<Expr>, pos: usize },
    /// Transitive reverse dependencies: `::x` (prefix).
    TransitiveRDeps { operand: Box<Expr>, pos: usize },
    /// Direct dependencies: `x+` (postfix).
    DirectDeps { operand: Box<Expr>, pos: usize },
    /// Direct reverse dependencies: `x-` (postfix).
    DirectRDeps { operand: Box<Expr>, pos: usize },
    /// Function call: `f(args...)`.
    FuncCall {
        name: String,
        args: Vec<Expr>,
        pos: usize,
    },
    /// Prefixed pattern: `glob:"pattern"`.
    Pattern {
        prefix: String,
        pattern: String,
        pos: usize,
    },
    /// Bare service name or quoted name.
    Name { name: String, pos: usize },
}

impl Expr {
    /// Returns the starting byte offset of this expression in the input.
    pub fn pos(&self) -> usize {
        match self {
            Expr::Union { pos, .. }
            | Expr::Intersect { pos, .. }
            | Expr::Diff { pos, .. }
            | Expr::Complement { pos, .. }
            | Expr::TransitiveDeps { pos, .. }
            | Expr::TransitiveRDeps { pos, .. }
            | Expr::DirectDeps { pos, .. }
            | Expr::DirectRDeps { pos, .. }
            | Expr::FuncCall { pos, .. }
            | Expr::Pattern { pos, .. }
            | Expr::Name { pos, .. } => *pos,
        }
    }
}
