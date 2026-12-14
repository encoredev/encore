//! Decoding the literal values of Rust resource declarations into typed
//! values — the Rust analogue of [`crate::go::litparse`]. Reads `syn`
//! expressions directly, keeping only the value shapes the resources need:
//! ints, enum-constant paths, `std::time::Duration` constructor calls, and
//! duration strings (`"30s"`, `"24h"`).

/// A plain integer-literal expression's value (honoring an optional unary minus).
pub fn as_int(expr: &syn::Expr) -> Option<i64> {
    match expr {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Int(i),
            ..
        }) => i.base10_parse::<i64>().ok(),
        syn::Expr::Unary(u) if matches!(u.op, syn::UnOp::Neg(_)) => as_int(&u.expr).map(|v| -v),
        _ => None,
    }
}

/// An integer written as a literal or a product of them (`24 * 60 * 60`),
/// through parentheses.
pub fn int_value(expr: &syn::Expr) -> Option<i64> {
    match expr {
        syn::Expr::Binary(b) if matches!(b.op, syn::BinOp::Mul(_)) => {
            int_value(&b.left)?.checked_mul(int_value(&b.right)?)
        }
        syn::Expr::Paren(p) => int_value(&p.expr),
        syn::Expr::Group(g) => int_value(&g.expr),
        _ => as_int(expr),
    }
}

/// A duration written as a call of one of `std::time::Duration`'s
/// constructors on an [`int_value`] — `Duration::from_secs(30)`,
/// `Duration::from_millis(500)` — in milliseconds.
pub fn duration_ms(expr: &syn::Expr) -> Option<u64> {
    let syn::Expr::Call(call) = expr else {
        return None;
    };
    let syn::Expr::Path(func) = call.func.as_ref() else {
        return None;
    };
    let mut segments = func.path.segments.iter().rev();
    let unit_ms: u64 = match segments.next()?.ident.to_string().as_str() {
        "from_millis" => 1,
        "from_secs" => 1000,
        _ => return None,
    };
    if segments.next()?.ident != "Duration" || call.args.len() != 1 {
        return None;
    }
    u64::try_from(int_value(&call.args[0])?)
        .ok()?
        .checked_mul(unit_ms)
        .filter(|&ms| ms <= crate::ir::MAX_SUBSCRIPTION_DURATION_MS)
}

/// Parse a humantime-style duration string (a sequence of `<number><unit>` terms,
/// e.g. `"24h"`, `"1h30m"`, `"100ms"`) into whole milliseconds. Units: `ms`, `s`,
/// `m`, `h`, `d`. `None` on malformed input.
pub fn parse_duration_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total: u64 = 0;
    let mut saw_term = false;
    while i < bytes.len() {
        // number
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let n: u64 = s[start..i].parse().ok()?;
        // unit
        let ustart = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[ustart..i];
        let ms = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(ms)?)?;
        saw_term = true;
    }
    saw_term.then_some(total)
}
