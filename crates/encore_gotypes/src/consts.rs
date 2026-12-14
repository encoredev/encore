//! Constant evaluation: real propagation, `iota`, and cross-package
//! references — everything v2 could not do (`literals.go` resolved `true`,
//! `false`, and a hardcoded table of runtime constants; a user's own
//! `const n = 30 * time.Second` never evaluated).
//!
//! Precision is `i128`/`f64`/string/bool — deliberately not Go's arbitrary
//! precision. Every constant a resource configuration has ever needed fits;
//! anything that does not becomes [`ConstError::Overflow`], a value the
//! caller can report, rather than a silently wrong number.
//!
//! The one true cycle left in the crate lives here (`const a = b; const
//! b = a` — illegal Go), and it gets a `cycle_result` fallback:
//! [`ConstError::Cyclic`]. No fixpoint — a constant's value does not refine.

use std::sync::Arc;

use crate::defs::Def;
use crate::items::{ConstExpr, DeclSyntax, DefKind, LitKind};
use crate::names::{Resolution, file_scope, resolve_name, resolve_qualified};
use crate::ty::TyCtx;

/// A constant's value, or why there is none.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub enum ConstValue {
    Int(i128),
    /// Stored as bits so the value is `Eq`/`Hash`; see [`ConstValue::float`].
    Float(u64),
    Str(Arc<str>),
    Bool(bool),
    Unresolved(ConstError),
}

impl ConstValue {
    pub fn float(value: f64) -> ConstValue {
        ConstValue::Float(value.to_bits())
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            ConstValue::Float(bits) => Some(f64::from_bits(*bits)),
            ConstValue::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    pub fn as_i128(&self) -> Option<i128> {
        match self {
            ConstValue::Int(i) => Some(*i),
            _ => None,
        }
    }
}

/// Why a constant has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::Update)]
pub enum ConstError {
    /// The declaration has no initializer this layer can see.
    Missing,
    /// An expression form evaluation does not handle.
    Unsupported,
    /// A name that resolved to nothing, or not to a constant.
    Unresolved,
    /// Arithmetic left `i128`, or a bad literal.
    Overflow,
    /// Division by zero, a negative shift, a type mismatch.
    Arithmetic,
    /// `const a = b; const b = a` — illegal Go, reported by the compiler;
    /// this keeps the query graph well-founded.
    Cyclic,
}

/// The explicit or inherited type of a constant, including a type carried
/// through a conversion, reference or arithmetic expression.
#[salsa::tracked(cycle_result = const_type_cycle)]
pub fn const_type<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> Option<crate::Ty<'db>> {
    let DeclSyntax::Const(c) = &**def.syntax(db) else {
        return None;
    };
    if c.ty.is_some() {
        return Some(crate::def_type(db, def));
    }
    expr_type(db, def, c.expr.as_ref()?)
}

fn const_type_cycle<'db>(
    _: &'db dyn salsa::Database,
    _: salsa::Id,
    _: Def<'db>,
) -> Option<crate::Ty<'db>> {
    None
}

fn expr_type<'db>(
    db: &'db dyn salsa::Database,
    def: Def<'db>,
    expr: &ConstExpr,
) -> Option<crate::Ty<'db>> {
    let pkg = def.package(db);
    let resolve = |expr: &ConstExpr| {
        let ws = pkg.ws(db);
        let scope = file_scope(db, ws, pkg, def.file(db));
        match expr {
            ConstExpr::Name(n) => resolve_name(db, ws, pkg, scope, n),
            ConstExpr::Qualified { pkg: q, name } => resolve_qualified(db, ws, pkg, scope, q, name),
            _ => Resolution::Unresolved,
        }
    };
    match expr {
        ConstExpr::Name(_) | ConstExpr::Qualified { .. } => match resolve(expr) {
            Resolution::Def(target) => const_type(db, target),
            _ => None,
        },
        ConstExpr::Call { fun, args } => match resolve(fun) {
            Resolution::Def(target) if target.key(db).kind == DefKind::Type => {
                Some(crate::def_type(db, target))
            }
            Resolution::Universe if matches!(fun.as_ref(), ConstExpr::Name(n) if matches!(n.as_ref(), "min" | "max")) => {
                args.iter().find_map(|arg| expr_type(db, def, arg))
            }
            _ => None,
        },
        ConstExpr::Unary { expr, .. } => expr_type(db, def, expr),
        ConstExpr::Binary { op, lhs, rhs } => match op.as_ref() {
            "==" | "!=" | "<" | "<=" | ">" | ">=" => None,
            "<<" | ">>" => expr_type(db, def, lhs),
            _ => expr_type(db, def, lhs).or_else(|| expr_type(db, def, rhs)),
        },
        _ => None,
    }
}

/// The value of a constant declaration.
#[salsa::tracked(cycle_result = const_cycle)]
pub fn const_value<'db>(db: &'db dyn salsa::Database, def: Def<'db>) -> ConstValue {
    let DeclSyntax::Const(c) = &**def.syntax(db) else {
        return ConstValue::Unresolved(ConstError::Unresolved);
    };
    match &c.expr {
        Some(expr) => eval_in(db, TyCtx::of(db, def), expr, c.iota),
        None => ConstValue::Unresolved(ConstError::Missing),
    }
}

fn const_cycle<'db>(_db: &'db dyn salsa::Database, _id: salsa::Id, _def: Def<'db>) -> ConstValue {
    ConstValue::Unresolved(ConstError::Cyclic)
}

/// An array length in a type expression: a constant evaluated in the
/// declaration's context. `None` when it does not evaluate to a non-negative
/// integer — the array stays an array, with unknown length.
pub fn eval_array_len<'db>(
    db: &'db dyn salsa::Database,
    def: Def<'db>,
    expr: &ConstExpr,
) -> Option<u64> {
    eval_array_len_in(db, TyCtx::of(db, def), expr)
}

/// [`eval_array_len`] in an explicit context (the iota in effect rides on
/// the context).
pub fn eval_array_len_in<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    expr: &ConstExpr,
) -> Option<u64> {
    match eval_in(db, ctx, expr, ctx.iota) {
        ConstValue::Int(n) if n >= 0 => u64::try_from(n).ok(),
        _ => None,
    }
}

/// Evaluates a constant expression in the context of the declaration it was
/// written in.
pub fn eval<'db>(
    db: &'db dyn salsa::Database,
    def: Def<'db>,
    expr: &ConstExpr,
    iota: u32,
) -> ConstValue {
    eval_in(db, TyCtx::of(db, def), expr, iota)
}

/// Evaluates a constant expression in an explicit context — the entry point
/// for consumers evaluating constant syntax they extracted themselves (a
/// config field, an explicit argument).
pub fn eval_in<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    expr: &ConstExpr,
    iota: u32,
) -> ConstValue {
    use ConstError as E;
    use ConstValue as V;

    match expr {
        ConstExpr::Lit { kind, text } => literal(*kind, text),

        ConstExpr::Name(name) => match &**name {
            "iota" => V::Int(iota as i128),
            "true" => V::Bool(true),
            "false" => V::Bool(false),
            _ => {
                let pkg = ctx.pkg;
                let ws = pkg.ws(db);
                let scope = file_scope(db, ws, pkg, ctx.file);
                match resolve_name(db, ws, pkg, scope, name) {
                    Resolution::Def(target) if target.key(db).kind == DefKind::Const => {
                        const_value(db, target)
                    }
                    _ => V::Unresolved(E::Unresolved),
                }
            }
        },

        ConstExpr::Qualified {
            pkg: qualifier,
            name,
        } => {
            let pkg = ctx.pkg;
            let ws = pkg.ws(db);
            let scope = file_scope(db, ws, pkg, ctx.file);
            match resolve_qualified(db, ws, pkg, scope, qualifier, name) {
                Resolution::Def(target) if target.key(db).kind == DefKind::Const => {
                    const_value(db, target)
                }
                _ => V::Unresolved(E::Unresolved),
            }
        }

        ConstExpr::Unary { op, expr } => {
            let value = eval_in(db, ctx, expr, iota);
            match (&**op, value) {
                (_, V::Unresolved(e)) => V::Unresolved(e),
                ("-", V::Int(i)) => i
                    .checked_neg()
                    .map(V::Int)
                    .unwrap_or(V::Unresolved(E::Overflow)),
                ("-", V::Float(bits)) => V::float(-f64::from_bits(bits)),
                ("+", v @ (V::Int(_) | V::Float(_))) => v,
                ("^", V::Int(i)) => V::Int(!i),
                ("!", V::Bool(b)) => V::Bool(!b),
                _ => V::Unresolved(E::Arithmetic),
            }
        }

        ConstExpr::Binary { op, lhs, rhs } => {
            let lhs = eval_in(db, ctx, lhs, iota);
            let rhs = eval_in(db, ctx, rhs, iota);
            binary(op, lhs, rhs)
        }

        ConstExpr::Call { fun, args } => call(db, ctx, fun, args, iota),

        ConstExpr::Unknown => V::Unresolved(E::Unsupported),
    }
}

fn literal(kind: LitKind, text: &str) -> ConstValue {
    use ConstError as E;
    use ConstValue as V;

    match kind {
        LitKind::Int => parse_go_int(text)
            .map(V::Int)
            .unwrap_or(V::Unresolved(E::Overflow)),
        LitKind::Float => text
            .replace('_', "")
            .parse::<f64>()
            .map(V::float)
            .unwrap_or(V::Unresolved(E::Overflow)),
        LitKind::Rune => parse_rune(text)
            .map(|c| V::Int(c as i128))
            .unwrap_or(V::Unresolved(E::Unsupported)),
        LitKind::String => encore_goparser::strconv::unquote(text)
            .map(|s| V::Str(Arc::from(s)))
            .unwrap_or(V::Unresolved(E::Unsupported)),
        LitKind::Imag => V::Unresolved(E::Unsupported),
    }
}

fn binary(op: &str, lhs: ConstValue, rhs: ConstValue) -> ConstValue {
    use ConstError as E;
    use ConstValue as V;

    if let V::Unresolved(e) = lhs {
        return V::Unresolved(e);
    }
    if let V::Unresolved(e) = rhs {
        return V::Unresolved(e);
    }

    match (op, &lhs, &rhs) {
        // Integer arithmetic, checked.
        ("+", V::Int(a), V::Int(b)) => int_op(a.checked_add(*b)),
        ("-", V::Int(a), V::Int(b)) => int_op(a.checked_sub(*b)),
        ("*", V::Int(a), V::Int(b)) => int_op(a.checked_mul(*b)),
        ("/", V::Int(a), V::Int(b)) => match b {
            0 => V::Unresolved(E::Arithmetic),
            _ => int_op(a.checked_div(*b)),
        },
        ("%", V::Int(a), V::Int(b)) => match b {
            0 => V::Unresolved(E::Arithmetic),
            _ => int_op(a.checked_rem(*b)),
        },
        ("<<", V::Int(a), V::Int(b)) => match u32::try_from(*b) {
            Ok(shift) if shift < 127 => int_op(a.checked_shl(shift)),
            _ => V::Unresolved(E::Arithmetic),
        },
        (">>", V::Int(a), V::Int(b)) => match u32::try_from(*b) {
            Ok(shift) if shift < 127 => int_op(a.checked_shr(shift)),
            _ => V::Unresolved(E::Arithmetic),
        },
        ("&", V::Int(a), V::Int(b)) => V::Int(a & b),
        ("|", V::Int(a), V::Int(b)) => V::Int(a | b),
        ("^", V::Int(a), V::Int(b)) => V::Int(a ^ b),
        ("&^", V::Int(a), V::Int(b)) => V::Int(a & !b),

        // Mixed numeric: promote to float, as untyped constants do.
        ("+" | "-" | "*" | "/", _, _)
            if lhs.as_f64().is_some()
                && rhs.as_f64().is_some()
                && (matches!(lhs, V::Float(_)) || matches!(rhs, V::Float(_))) =>
        {
            let (a, b) = (
                lhs.as_f64().expect("numeric"),
                rhs.as_f64().expect("numeric"),
            );
            match op {
                "+" => V::float(a + b),
                "-" => V::float(a - b),
                "*" => V::float(a * b),
                _ if b == 0.0 => V::Unresolved(E::Arithmetic),
                _ => V::float(a / b),
            }
        }

        // Strings.
        ("+", V::Str(a), V::Str(b)) => V::Str(Arc::from(format!("{a}{b}"))),

        // Comparisons and logic.
        ("==", a, b) => V::Bool(a == b),
        ("!=", a, b) => V::Bool(a != b),
        ("<", V::Int(a), V::Int(b)) => V::Bool(a < b),
        ("<=", V::Int(a), V::Int(b)) => V::Bool(a <= b),
        (">", V::Int(a), V::Int(b)) => V::Bool(a > b),
        (">=", V::Int(a), V::Int(b)) => V::Bool(a >= b),
        ("&&", V::Bool(a), V::Bool(b)) => V::Bool(*a && *b),
        ("||", V::Bool(a), V::Bool(b)) => V::Bool(*a || *b),

        _ => V::Unresolved(E::Arithmetic),
    }
}

fn int_op(result: Option<i128>) -> ConstValue {
    result
        .map(ConstValue::Int)
        .unwrap_or(ConstValue::Unresolved(ConstError::Overflow))
}

/// A call in constant position: a conversion (`time.Duration(x)`,
/// `float64(n)`), or `len` of a constant string.
fn call<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    fun: &ConstExpr,
    args: &[ConstExpr],
    iota: u32,
) -> ConstValue {
    use ConstError as E;
    use ConstValue as V;

    let [arg] = args else {
        return V::Unresolved(E::Unsupported);
    };

    match fun {
        ConstExpr::Name(name) if &**name == "len" => match eval_in(db, ctx, arg, iota) {
            V::Str(s) => V::Int(s.len() as i128),
            V::Unresolved(e) => V::Unresolved(e),
            _ => V::Unresolved(E::Unsupported),
        },
        // A conversion: to a predeclared numeric type, or through a named
        // type (`time.Duration(30)`) — the value carries, the nominal type
        // being irrelevant to a constant's arithmetic.
        ConstExpr::Name(name) => {
            let value = eval_in(db, ctx, arg, iota);
            convert(db, ctx, Conversion::Bare(name), value)
        }
        ConstExpr::Qualified { pkg, name } => {
            let value = eval_in(db, ctx, arg, iota);
            convert(db, ctx, Conversion::Qualified(pkg, name), value)
        }
        _ => V::Unresolved(E::Unsupported),
    }
}

enum Conversion<'a> {
    Bare(&'a str),
    Qualified(&'a str, &'a str),
}

fn convert<'db>(
    db: &'db dyn salsa::Database,
    ctx: TyCtx<'db>,
    target: Conversion<'_>,
    value: ConstValue,
) -> ConstValue {
    use ConstError as E;
    use ConstValue as V;

    if let V::Unresolved(e) = value {
        return V::Unresolved(e);
    }

    let pkg = ctx.pkg;
    let ws = pkg.ws(db);
    let scope = file_scope(db, ws, pkg, ctx.file);

    let is_type = |name: &str, resolution: Resolution<'db>| -> Option<&'static str> {
        match resolution {
            Resolution::Def(t) if t.key(db).kind == DefKind::Type => Some("named"),
            Resolution::Universe if crate::ty::Basic::from_name(name).is_some() => {
                Some(numeric_class(name))
            }
            _ => None,
        }
    };

    let class = match target {
        Conversion::Bare(name) => is_type(name, resolve_name(db, ws, pkg, scope, name)),
        Conversion::Qualified(qualifier, name) => {
            is_type(name, resolve_qualified(db, ws, pkg, scope, qualifier, name))
        }
    };

    match (class, &value) {
        (None, _) => V::Unresolved(E::Unsupported),
        // Numeric coercions; everything else carries through unchanged.
        (Some("float"), v) => match v.as_f64() {
            Some(f) => V::float(f),
            None => V::Unresolved(E::Arithmetic),
        },
        (Some("int"), V::Float(bits)) => {
            let f = f64::from_bits(*bits);
            if f.is_finite() && f.abs() < i128::MAX as f64 {
                V::Int(f.trunc() as i128)
            } else {
                V::Unresolved(E::Overflow)
            }
        }
        _ => value,
    }
}

/// Which coercion a predeclared conversion target implies.
fn numeric_class(name: &str) -> &'static str {
    match name {
        "float32" | "float64" => "float",
        "int" | "int8" | "int16" | "int32" | "int64" | "uint" | "uint8" | "uint16" | "uint32"
        | "uint64" | "uintptr" | "byte" | "rune" => "int",
        _ => "other",
    }
}

/// Parses a Go integer literal: decimal, `0x`/`0o`/`0b` prefixes, legacy
/// leading-zero octal, `_` separators.
fn parse_go_int(text: &str) -> Option<i128> {
    let text = text.replace('_', "");
    let lower = text.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix("0x") {
        i128::from_str_radix(hex, 16).ok()
    } else if let Some(oct) = lower.strip_prefix("0o") {
        i128::from_str_radix(oct, 8).ok()
    } else if let Some(bin) = lower.strip_prefix("0b") {
        i128::from_str_radix(bin, 2).ok()
    } else if text.len() > 1 && text.starts_with('0') {
        i128::from_str_radix(&text[1..], 8).ok()
    } else {
        text.parse().ok()
    }
}

/// Parses a rune literal (`'a'`, `'\n'`, `'\t'`, `'\''`, `'\\'`, `'ሴ'`).
fn parse_rune(text: &str) -> Option<char> {
    let inner = text.strip_prefix('\'')?.strip_suffix('\'')?;
    parse_char_escape(inner)
}

fn parse_char_escape(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let first = chars.next()?;
    if first != '\\' {
        return if chars.next().is_none() {
            Some(first)
        } else {
            None
        };
    }
    match chars.next()? {
        'n' => Some('\n'),
        't' => Some('\t'),
        'r' => Some('\r'),
        '\\' => Some('\\'),
        '\'' => Some('\''),
        '"' => Some('"'),
        '0' => Some('\0'),
        'a' => Some('\x07'),
        'b' => Some('\x08'),
        'f' => Some('\x0c'),
        'v' => Some('\x0b'),
        kind @ ('x' | 'u' | 'U') => {
            let digits: String = chars.collect();
            let expected = match kind {
                'x' => 2,
                'u' => 4,
                _ => 8,
            };
            if digits.len() != expected {
                return None;
            }
            char::from_u32(u32::from_str_radix(&digits, 16).ok()?)
        }
        _ => None,
    }
}
