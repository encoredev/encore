//! Decoding Go config struct literals (`pkg.XConfig{ Field: value, ... }`) into
//! typed values — the Go analogue of the TypeScript-bound `encore_litparser`,
//! which can't be reused here. Ported in spirit from the old Go parser's
//! `v2/parser/infra/internal/literals`, but kept minimal: only the value shapes
//! the milestone-1 resources need (string, bool, int, and enum constant idents).
//!
//! Nodes are read directly from the flat tree ([`encore_goparser::flat`]).

use std::collections::HashMap;

use encore_goparser::flat::{Ast, Expr, ExprId};
use encore_goparser::token::Token;

use super::parseutil::unquote;

/// A decoded composite-literal config object: its fields keyed by name, as
/// the value expressions' ids in the tree it reads.
pub struct ConfigLit<'a> {
    ast: &'a Ast,
    fields: HashMap<String, ExprId>,
    /// The field names, in source order.
    order: Vec<String>,
    /// The elements of an unkeyed literal (`pkg.XConfig{"a", "b"}`), in order.
    unkeyed: Vec<ExprId>,
}

impl<'a> ConfigLit<'a> {
    /// Build a config view from a constructor argument, if it is a composite
    /// literal (`pkg.XConfig{ ... }`). `None` if the argument isn't one.
    pub fn from_expr(ast: &'a Ast, expr: ExprId) -> Option<Self> {
        let Expr::CompositeLit(lit) = ast.expr(expr) else {
            return None;
        };
        let mut fields = HashMap::new();
        let mut order = Vec::new();
        let mut unkeyed = Vec::new();
        for &elt in ast.list(lit.elts) {
            let Expr::KeyValue(kv) = ast.expr(elt) else {
                unkeyed.push(elt);
                continue;
            };
            if let Expr::Ident(name) = ast.expr(kv.key) {
                let name = ast.str(name.name).to_string();
                fields.insert(name.clone(), kv.value);
                order.push(name);
            }
        }
        Some(Self {
            ast,
            fields,
            order,
            unkeyed,
        })
    }

    /// A literal with no fields, as an omitted optional config reads.
    pub fn empty(ast: &'a Ast) -> Self {
        Self {
            ast,
            fields: HashMap::new(),
            order: Vec::new(),
            unkeyed: Vec::new(),
        }
    }

    /// Names an unkeyed literal's elements by `field_order`, the struct's
    /// fields in declaration order. Returns the elements past the last field.
    pub fn name_unkeyed(&mut self, field_order: &[&str]) -> Vec<ExprId> {
        let mut unkeyed = std::mem::take(&mut self.unkeyed).into_iter();
        for (name, value) in field_order.iter().zip(unkeyed.by_ref()) {
            self.fields.insert(name.to_string(), value);
            self.order.push(name.to_string());
        }
        unkeyed.collect()
    }

    /// Each field and its value expression, in source order.
    pub fn fields(&self) -> impl Iterator<Item = (&str, ExprId)> {
        self.order
            .iter()
            .filter_map(|name| Some((name.as_str(), *self.fields.get(name)?)))
    }

    /// The raw value expression for `field`, if present.
    pub fn get(&self, field: &str) -> Option<ExprId> {
        self.fields.get(field).copied()
    }

    /// A string-literal field, or the expression that was not a literal.
    pub fn string(&self, field: &str) -> Result<Option<String>, ExprId> {
        self.get(field)
            .map(|expr| as_string(self.ast, expr).ok_or(expr))
            .transpose()
    }

    /// A boolean-literal field value (`true`/`false` as identifiers).
    pub fn bool(&self, field: &str) -> Option<bool> {
        match as_enum_ident(self.ast, self.get(field)?)?.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }
    }

    /// A plain integer field value.
    pub fn int(&self, field: &str) -> Option<i64> {
        eval_int(self.ast, self.get(field)?, &|_, _| None)
    }

    /// A `time.Duration` field value, converted to whole milliseconds.
    pub fn duration_ms(
        &self,
        field: &str,
        resolver: &crate::go::parseutil::GoNameResolver,
    ) -> Option<u64> {
        duration_ms(self.ast, self.get(field)?, resolver)
    }
}

/// A string-literal expression's value.
pub fn as_string(ast: &Ast, expr: ExprId) -> Option<String> {
    let Expr::BasicLit(lit) = ast.expr(expr) else {
        return None;
    };
    (lit.kind == Token::String).then(|| unquote(ast.str(lit.value)))
}

/// The identifier name of an enum constant expression: the selector tail of
/// `pkg.Const`, or a bare `Const`/`true`/`false` identifier.
pub fn as_enum_ident(ast: &Ast, expr: ExprId) -> Option<String> {
    match ast.expr(expr) {
        Expr::Selector(sel) => Some(ast.str(sel.sel.name).to_string()),
        Expr::Ident(id) => Some(ast.str(id.name).to_string()),
        _ => None,
    }
}

/// Evaluate a `time.Duration` expression (e.g. `30 * time.Second`) to whole
/// milliseconds. Returns `None` if it can't be resolved to a constant.
pub fn duration_ms(
    ast: &Ast,
    expr: ExprId,
    resolver: &crate::go::parseutil::GoNameResolver,
) -> Option<u64> {
    let resolve = |alias: &str, name: &str| -> Option<i64> {
        if resolver.import_path_of(alias) != Some("time") {
            return None;
        }
        Some(match name {
            "Nanosecond" => 1,
            "Microsecond" => 1_000,
            "Millisecond" => 1_000_000,
            "Second" => 1_000_000_000,
            "Minute" => 60_000_000_000,
            "Hour" => 3_600_000_000_000,
            _ => return None,
        })
    };
    let ns = eval_int(ast, expr, &resolve)?;
    let ns = u64::try_from(ns).ok()?;
    ns.is_multiple_of(1_000_000).then_some(ns / 1_000_000)
}

/// Evaluate a `cron.Duration` expression (e.g. `15 * cron.Minute`) to whole
/// seconds — `cron.Minute` is 60 (seconds), `cron.Hour` is 3600. `None` if it
/// can't be resolved to a constant.
pub fn cron_seconds(
    ast: &Ast,
    expr: ExprId,
    resolver: &crate::go::parseutil::GoNameResolver,
) -> Option<i64> {
    let resolve = |alias: &str, name: &str| -> Option<i64> {
        if resolver.import_path_of(alias) != Some("sdk.encore.dev/v2/cron") {
            return None;
        }
        Some(match name {
            "Minute" => 60,
            "Hour" => 3600,
            _ => return None,
        })
    };
    eval_int(ast, expr, &resolve)
}

/// Parse a Go integer literal into an `i64`, honoring radix prefixes
/// (`0x`/`0X`, `0o`/`0O`, `0b`/`0B`, legacy leading-zero octal) and ignoring the
/// `_` digit separators Go permits. `None` on overflow or malformed input.
fn parse_go_int(lit: &str) -> Option<i64> {
    let s = lit.replace('_', "");
    let (radix, digits) = match s.as_bytes() {
        [b'0', b'x' | b'X', ..] => (16, &s[2..]),
        [b'0', b'o' | b'O', ..] => (8, &s[2..]),
        [b'0', b'b' | b'B', ..] => (2, &s[2..]),
        // Legacy octal: a leading `0` followed by more digits (`017`). Bare `0`
        // falls through to the decimal arm.
        [b'0', _, ..] => (8, &s[1..]),
        _ => (10, s.as_str()),
    };
    i64::from_str_radix(digits, radix).ok()
}

/// Evaluate a constant integer expression, resolving `pkg.Const`/`Const` leaves
/// via `resolve(alias, name)` (alias is `""` for an unqualified identifier).
/// Handles int literals, parentheses, unary `+`/`-`, the binary arithmetic
/// operators, and identity casts like `time.Duration(x)` / `cron.Duration(x)`.
fn eval_int(ast: &Ast, expr: ExprId, resolve: &impl Fn(&str, &str) -> Option<i64>) -> Option<i64> {
    match ast.expr(expr) {
        Expr::BasicLit(lit) if lit.kind == Token::Int => parse_go_int(ast.str(lit.value)),
        Expr::Ident(id) => resolve("", ast.str(id.name)),
        Expr::Selector(sel) => match ast.expr(sel.x) {
            Expr::Ident(pkg) => resolve(ast.str(pkg.name), ast.str(sel.sel.name)),
            _ => None,
        },
        Expr::Paren(paren) => eval_int(ast, paren.x, resolve),
        Expr::Unary(unary) => {
            let v = eval_int(ast, unary.x, resolve)?;
            match unary.op {
                Token::Sub => v.checked_neg(),
                Token::Add => Some(v),
                _ => None,
            }
        }
        Expr::Binary(bin) => {
            let x = eval_int(ast, bin.x, resolve)?;
            let y = eval_int(ast, bin.y, resolve)?;
            // Checked arithmetic: an overflowing constant expression yields `None`
            // (no resolved value) rather than panicking the parser on user input.
            match bin.op {
                Token::Mul => x.checked_mul(y),
                Token::Add => x.checked_add(y),
                Token::Sub => x.checked_sub(y),
                Token::Quo if y != 0 => Some(x / y),
                _ => None,
            }
        }
        // `time.Duration(x)` / `cron.Duration(x)` — a no-op conversion cast.
        Expr::Call(call) => {
            let is_cast = matches!(
                ast.expr(call.fun),
                Expr::Selector(sel) if ast.str(sel.sel.name) == "Duration"
            );
            if is_cast {
                eval_int(ast, *ast.list(call.args).first()?, resolve)
            } else {
                None
            }
        }
        _ => None,
    }
}
