//! Splits Postgres SQL into tokens, by Postgres's lexical rules, for
//! [`super::sanitize`] and [`super::summary`]: they tell tokens apart by kind
//! and copy their text, so nothing here parses.

/// What a token is, as far as sanitizing and summarizing tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Token {
    /// Whitespace or a comment.
    Space,
    /// An unquoted keyword or identifier.
    Word,
    /// A quoted identifier: `"…"` or `U&"…"`.
    QuotedWord,
    /// A constant: a string (`'…'`, `E'…'`, `B'…'`, `X'…'`, `N'…'`, `U&'…'`,
    /// dollar-quoted) or a number, which runs to the end of the word it starts
    /// (`0x1F`, `1_000`).
    Literal,
    /// A positional parameter: `$1`.
    Param,
    /// `-` alone.
    Minus,
    /// Any other operator: `=`, `->>`, `::`, `#-`.
    Operator,
    LParen,
    RParen,
    /// `]` or `}`.
    RBracket,
    Comma,
    Period,
    Semicolon,
    /// Anything else: `[`, `{`, `:`, a stray `$` or `\`.
    Other,
}

/// Tokenizes `query`, pairing each token with its text; together they are the
/// whole query. `None` if a string, quoted identifier, dollar quote or block
/// comment is not terminated.
pub(super) fn tokenize(query: &str) -> Option<Vec<(Token, &str)>> {
    let bytes = query.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let (token, end) = next(query, i)?;
        out.push((token, &query[i..end]));
        i = end;
    }
    Some(out)
}

/// The tokens of `query`, as [`tokenize`] splits them, one at a time: a last
/// `None` where it stops tokenizing, as `tokenize` returns `None`.
pub(super) fn tokens(query: &str) -> impl Iterator<Item = Option<(Token, &str)>> {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i >= query.len() {
            return None;
        }
        let Some((token, end)) = next(query, i) else {
            i = query.len();
            return Some(None);
        };
        let text = &query[i..end];
        i = end;
        Some(Some((token, text)))
    })
}

/// The token at byte `i` of `query` and the offset after it.
fn next(query: &str, i: usize) -> Option<(Token, usize)> {
    let b = query.as_bytes();
    let at = |j: usize| b.get(j).copied().unwrap_or(0);
    let c = b[i];
    Some(match c {
        // A line comment ends at either line ending, as in PostgreSQL's
        // scanner: a bare `\r` ends it too.
        b'-' if at(i + 1) == b'-' => {
            let end = query[i..].find(['\n', '\r']).map_or(b.len(), |n| i + n);
            (Token::Space, end)
        }
        b'/' if at(i + 1) == b'*' => (Token::Space, block_comment(b, i)?),
        _ if is_space(c) => {
            let end = (i..b.len()).find(|&j| !is_space(b[j])).unwrap_or(b.len());
            (Token::Space, end)
        }
        b'\'' => (Token::Literal, quoted(b, i, b'\'', false)?),
        b'"' => (Token::QuotedWord, quoted(b, i, b'"', false)?),
        // Prefixed strings: escape, bit, hex and national.
        b'e' | b'E' if at(i + 1) == b'\'' => (Token::Literal, quoted(b, i + 1, b'\'', true)?),
        b'b' | b'B' | b'x' | b'X' | b'n' | b'N' if at(i + 1) == b'\'' => {
            (Token::Literal, quoted(b, i + 1, b'\'', false)?)
        }
        b'u' | b'U' if at(i + 1) == b'&' && at(i + 2) == b'\'' => {
            (Token::Literal, quoted(b, i + 2, b'\'', false)?)
        }
        b'u' | b'U' if at(i + 1) == b'&' && at(i + 2) == b'"' => {
            (Token::QuotedWord, quoted(b, i + 2, b'"', false)?)
        }
        b'$' if at(i + 1).is_ascii_digit() => {
            let end = (i + 1..b.len())
                .find(|&j| !b[j].is_ascii_digit())
                .unwrap_or(b.len());
            (Token::Param, end)
        }
        b'$' => match dollar_quote(query, i) {
            Some(end) => (Token::Literal, end?),
            None => (Token::Other, i + 1),
        },
        b'0'..=b'9' => (Token::Literal, number(b, i)),
        b'.' if at(i + 1).is_ascii_digit() => (Token::Literal, number(b, i)),
        _ if is_ident_start(c) => {
            let end = (i + 1..b.len())
                .find(|&j| !is_ident_char(b[j]))
                .unwrap_or(b.len());
            (Token::Word, end)
        }
        _ if is_op_char(c) => operator(b, i),
        b'(' => (Token::LParen, i + 1),
        b')' => (Token::RParen, i + 1),
        b']' | b'}' => (Token::RBracket, i + 1),
        b',' => (Token::Comma, i + 1),
        b'.' => (Token::Period, i + 1),
        b';' => (Token::Semicolon, i + 1),
        _ => {
            // One character, however many bytes it is.
            let len = query[i..].chars().next().map_or(1, char::len_utf8);
            (Token::Other, i + len)
        }
    })
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

/// Postgres identifiers start with a letter or `_`; any non-ASCII byte counts
/// as a letter, as it does in Postgres.
fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_char(c: u8) -> bool {
    is_ident_start(c) || c.is_ascii_digit() || c == b'$'
}

fn is_op_char(c: u8) -> bool {
    matches!(
        c,
        b'+' | b'-'
            | b'*'
            | b'/'
            | b'<'
            | b'>'
            | b'='
            | b'~'
            | b'!'
            | b'@'
            | b'#'
            | b'%'
            | b'^'
            | b'&'
            | b'|'
            | b'`'
            | b'?'
    )
}

/// The end of the `/* … */` comment at `i`, which nests; `None` if it is not
/// closed.
fn block_comment(b: &[u8], i: usize) -> Option<usize> {
    let mut depth = 0;
    let mut j = i;
    while j + 1 < b.len() {
        match (b[j], b[j + 1]) {
            (b'/', b'*') => {
                depth += 1;
                j += 2;
            }
            (b'*', b'/') => {
                depth -= 1;
                j += 2;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => j += 1,
        }
    }
    None
}

/// The end of the string or identifier opened by `quote` at `i`: a doubled
/// quote is one quote, and with `backslash` a backslash escapes the next
/// character. `None` if it is not closed.
fn quoted(b: &[u8], i: usize, quote: u8, backslash: bool) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' if backslash => j += 2,
            c if c == quote => {
                if b.get(j + 1) == Some(&quote) {
                    j += 2;
                } else {
                    return Some(j + 1);
                }
            }
            _ => j += 1,
        }
    }
    None
}

/// The dollar-quoted string at `i`, `$tag$ … $tag$`: `Some(Some(end))`, or
/// `Some(None)` if it is not closed. `None` if no dollar quote opens at `i`.
fn dollar_quote(query: &str, i: usize) -> Option<Option<usize>> {
    let b = query.as_bytes();
    let tag_end = (i + 1..b.len()).find(|&j| !(is_ident_start(b[j]) || b[j].is_ascii_digit()))?;
    if b[tag_end] != b'$' {
        return None;
    }
    let tag = &query[i..=tag_end];
    let body = tag_end + 1;
    Some(query[body..].find(tag).map(|n| body + n + tag.len()))
}

/// The end of the number at `i`. It runs to the end of the word it starts, so
/// prefixed and underscored integers (`0x1F`, `0b_101`, `1_000`) and a
/// number's trailing junk are one token, with a fraction and a signed
/// exponent in a decimal number.
fn number(b: &[u8], i: usize) -> usize {
    let prefixed =
        b[i] == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O'));
    let mut seen_dot = false;
    let mut seen_exp = false;
    // Only digits and underscores so far: a `.` here is a decimal point.
    let mut integer = true;
    let mut j = i;
    while j < b.len() {
        match b[j] {
            b'.' if !prefixed && !seen_dot && integer => {
                // `1..2` is two numbers around `..`, not `1.` and `.2`.
                if b.get(j + 1) == Some(&b'.') {
                    break;
                }
                seen_dot = true;
                j += 1;
            }
            b'e' | b'E' if !prefixed && !seen_exp => {
                seen_exp = true;
                integer = false;
                j += 1;
                if matches!(b.get(j), Some(b'+' | b'-'))
                    && b.get(j + 1).is_some_and(u8::is_ascii_digit)
                {
                    j += 1;
                }
            }
            c if is_ident_char(c) && c != b'$' => {
                integer &= c.is_ascii_digit() || c == b'_';
                j += 1;
            }
            _ => break,
        }
    }
    j
}

/// The operator at `i`, as Postgres reads it: the longest run of operator
/// characters, stopping before a comment, less any trailing `+` and `-` unless
/// it holds one of ``~!@#%^&|`?`` — so `=-1` is `=` and `-`, but `#-` one
/// operator.
fn operator(b: &[u8], i: usize) -> (Token, usize) {
    let mut end = i;
    while end < b.len() && is_op_char(b[end]) {
        if end > i
            && matches!(
                (b[end], b.get(end + 1)),
                (b'-', Some(b'-')) | (b'/', Some(b'*'))
            )
        {
            break;
        }
        end += 1;
    }
    let op = &b[i..end];
    if op.len() > 1 && !op.iter().any(|c| b"~!@#%^&|`?".contains(c)) {
        while end > i + 1 && matches!(b[end - 1], b'+' | b'-') {
            end -= 1;
        }
    }
    let token = if &b[i..end] == b"-" {
        Token::Minus
    } else {
        Token::Operator
    };
    (token, end)
}

#[cfg(test)]
mod tests {
    use super::{Token, Token::*, tokenize};

    #[track_caller]
    fn check(query: &str, want: &[(Token, &str)]) {
        let got = tokenize(query).expect("tokenizes");
        let got: Vec<_> = got.into_iter().filter(|(t, _)| *t != Space).collect();
        assert_eq!(got, want, "query: {query}");
    }

    #[test]
    fn operators_split_as_postgres_splits_them() {
        check(
            "a=-1",
            &[(Word, "a"), (Operator, "="), (Minus, "-"), (Literal, "1")],
        );
        check(
            "a #- '{x}'",
            &[(Word, "a"), (Operator, "#-"), (Literal, "'{x}'")],
        );
        check(
            "a->>'k'",
            &[(Word, "a"), (Operator, "->>"), (Literal, "'k'")],
        );
        check(
            "a::int",
            &[(Word, "a"), (Other, ":"), (Other, ":"), (Word, "int")],
        );
        check(
            "a<=-1",
            &[(Word, "a"), (Operator, "<="), (Minus, "-"), (Literal, "1")],
        );
        check("a@-1", &[(Word, "a"), (Operator, "@-"), (Literal, "1")]);
        check("a+-- c\n1", &[(Word, "a"), (Operator, "+"), (Literal, "1")]);
    }

    #[test]
    fn a_line_comment_ends_at_a_carriage_return() {
        check("a--x\r'b'", &[(Word, "a"), (Literal, "'b'")]);
        check("a--x\r\n'b'", &[(Word, "a"), (Literal, "'b'")]);
    }

    #[test]
    fn numbers_end_where_postgres_ends_them() {
        check("1..10", &[(Literal, "1"), (Period, "."), (Literal, ".10")]);
        check("0x1E-3", &[(Literal, "0x1E"), (Minus, "-"), (Literal, "3")]);
        check("1e-3-2", &[(Literal, "1e-3"), (Minus, "-"), (Literal, "2")]);
        check("t.a", &[(Word, "t"), (Period, "."), (Word, "a")]);
        check("42s.t", &[(Literal, "42s"), (Period, "."), (Word, "t")]);
        check("1.5.t", &[(Literal, "1.5"), (Period, "."), (Word, "t")]);
    }

    #[test]
    fn identifiers_hold_dollars_and_any_letters() {
        check("a$1 é", &[(Word, "a$1"), (Word, "é")]);
        check(
            "$1, $foo",
            &[(Param, "$1"), (Comma, ","), (Other, "$"), (Word, "foo")],
        );
        check("U&\"x\"", &[(QuotedWord, "U&\"x\"")]);
    }
}
