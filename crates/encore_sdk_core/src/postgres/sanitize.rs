//! Replaces literal values in Postgres SQL with `?`, keeping the statement
//! shape, for `db.query.text`.

use super::lexer::Token;

/// Returns `query` with string, dollar-quoted, bit/hex string and numeric
/// literals replaced by `?`, or `None` if it does not tokenize.
#[cfg(test)]
fn sanitize(query: &str) -> Option<String> {
    Some(sanitize_tokens(
        query.len(),
        &super::lexer::tokenize(query)?,
    ))
}

/// Joins `tokens` of a `query_len`-byte query, literals replaced by `?`. A
/// unary minus folds into its number. Everything else is copied verbatim, so
/// the result is no longer than the query.
pub(super) fn sanitize_tokens(query_len: usize, tokens: &[(Token, &str)]) -> String {
    let mut out = String::with_capacity(query_len);
    // The previous token and the last non-whitespace token before it.
    let mut prev: Option<(Token, &str)> = None;
    let mut before_prev: Option<(Token, &str)> = None;
    for &(token, text) in tokens {
        if token == Token::Literal {
            if matches!(prev, Some((Token::Minus, _))) && before_prev.is_none_or(precedes_unary) {
                out.pop();
            }
            out.push('?');
        } else {
            out.push_str(text);
        }
        if let Some(p) = prev.filter(|(p, _)| *p != Token::Space) {
            before_prev = Some(p);
        }
        prev = Some((token, text));
    }
    out
}

/// Whether a `-` after `t` is a unary minus: `t` is an operator, opening
/// punctuation, or a keyword an expression follows, rather than an operand.
fn precedes_unary((token, text): (Token, &str)) -> bool {
    match token {
        Token::Word => EXPRESSION_AFTER
            .iter()
            .any(|k| k.eq_ignore_ascii_case(text)),
        Token::QuotedWord | Token::Literal | Token::Param | Token::RParen | Token::RBracket => {
            false
        }
        _ => true,
    }
}

/// Keywords an expression follows, never an operand.
const EXPRESSION_AFTER: &[&str] = &[
    "SELECT",
    "DISTINCT",
    "WHERE",
    "HAVING",
    "ON",
    "AND",
    "OR",
    "NOT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "LIKE",
    "ILIKE",
    "BETWEEN",
    "IN",
    "BY",
    "LIMIT",
    "OFFSET",
    "RETURNING",
];

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[track_caller]
    fn check(query: &str, want: &str) {
        assert_eq!(sanitize(query).as_deref(), Some(want), "query: {query}");
    }

    #[test]
    fn strings() {
        check(
            "SELECT * FROM t WHERE a = 'x'",
            "SELECT * FROM t WHERE a = ?",
        );
        check("SELECT 'it''s', ''", "SELECT ?, ?");
        check(r"SELECT E'a\'b', e'\\'", "SELECT ?, ?");
        check(r"SELECT 'a\', 1", "SELECT ?, ?");
        check("SELECT B'101', X'ff', N'x'", "SELECT ?, ?, ?");
        check("SELECT U&'d\\0061t'", "SELECT ?");
        check("SELECT '2020-01-01'::date", "SELECT ?::date");
        check("SELECT interval '1 day'", "SELECT interval ?");
        check("SELECT 'é' || 'ö', \"ü\"", "SELECT ? || ?, \"ü\"");
        // A line comment ends at a bare carriage return, so the statement
        // after it is redacted too.
        check("SELECT 1;--x\rSELECT 'secret'", "SELECT ?;--x\rSELECT ?");
    }

    #[test]
    fn dollar_quoted() {
        check("SELECT $$a 'b' 1$$", "SELECT ?");
        check("SELECT $tag$ $$ $tag$, 2", "SELECT ?, ?");
        check("SELECT $q$it's\n$q$ FROM t", "SELECT ? FROM t");
    }

    #[test]
    fn numbers() {
        check("SELECT * FROM t LIMIT 1", "SELECT * FROM t LIMIT ?");
        check(
            "SELECT 1.5, .5, 1e10, 2.5E-3, 0x1F, 1_000",
            "SELECT ?, ?, ?, ?, ?, ?",
        );
        check(
            "SELECT a FROM t WHERE b = -1 AND c IN (-2, 3)",
            "SELECT a FROM t WHERE b = ? AND c IN (?, ?)",
        );
        check("SELECT a - 1, a-1, -1", "SELECT a - ?, a-?, ?");
        check("SELECT arr[1:2]", "SELECT arr[?:?]");
        check("SELECT a=-1, (-1), - 1", "SELECT a=?, (?), - ?");
        check("SELECT a = -/* c-d */1", "SELECT a = -/* c-d */?");
    }

    #[test]
    fn a_minus_ending_an_operator_is_split_off_as_postgres_does() {
        check("SELECT a<=-1, a<>-2", "SELECT a<=?, a<>?");
        // Unless the operator holds one of `~!@#%^&|``?`: then it is its own.
        check("SELECT data #- '{a}'", "SELECT data #- ?");
        check("SELECT r -|- '[1,2)'", "SELECT r -|- ?");
    }

    #[test]
    fn a_minus_after_a_keyword_is_unary() {
        check("SELECT -1", "SELECT ?");
        check("SELECT (-1)", "SELECT (?)");
        check(
            "SELECT CASE WHEN a THEN -1 ELSE -2 END FROM t WHERE -3 < b AND -4 < c",
            "SELECT CASE WHEN a THEN ? ELSE ? END FROM t WHERE ? < b AND ? < c",
        );
        check(
            "SELECT * FROM t LIMIT -1 OFFSET -2",
            "SELECT * FROM t LIMIT ? OFFSET ?",
        );
        // After an identifier, or a quoted one, it is binary.
        check("SELECT a -1, \"select\" -1", "SELECT a -?, \"select\" -?");
    }

    #[test]
    fn prefixed_and_underscored_integers() {
        check(
            "SELECT 0b101, 0B101, 0o17, 0O17, 0x1F, 0X1F",
            "SELECT ?, ?, ?, ?, ?, ?",
        );
        check(
            "SELECT 1_000, 0b_1010, 0o_17, 0x_1F, 0x1_F",
            "SELECT ?, ?, ?, ?, ?",
        );
        check(
            "SELECT 1_000.5_5, 1_0e1_0, .5_5, 1.5e-1_0",
            "SELECT ?, ?, ?, ?",
        );
        check(
            "SELECT a FROM t WHERE b = -0b101",
            "SELECT a FROM t WHERE b = ?",
        );
        check("SELECT a FROM t LIMIT 0x10", "SELECT a FROM t LIMIT ?");
        check("SELECT 0b101+1, (0x1F)", "SELECT ?+?, (?)");
        check(
            "SELECT a0x_1, \"0x_1\" FROM t0x_",
            "SELECT a0x_1, \"0x_1\" FROM t0x_",
        );
    }

    #[test]
    fn kept_verbatim() {
        check(
            "INSERT INTO t1 (a2, b) VALUES ($1, $2)",
            "INSERT INTO t1 (a2, b) VALUES ($1, $2)",
        );
        check(
            "SELECT \"col 1\", \"a\"\"1\" FROM s.t_2",
            "SELECT \"col 1\", \"a\"\"1\" FROM s.t_2",
        );
        check("SELECT a$1 FROM t", "SELECT a$1 FROM t");
        check("SELECT 1 -- id 2\nFROM t", "SELECT ? -- id 2\nFROM t");
        check("SELECT /* 'x' /* 3 */ */ 4", "SELECT /* 'x' /* 3 */ */ ?");
        check("SELECT true, NULL, now()", "SELECT true, NULL, now()");
        check(
            "SELECT\ta,\r\n  b ->> 'k'\nFROM t",
            "SELECT\ta,\r\n  b ->> ?\nFROM t",
        );
    }

    #[test]
    fn untokenizable_is_none() {
        assert_eq!(sanitize("SELECT 'unterminated"), None);
        assert_eq!(sanitize("SELECT $$unterminated"), None);
        assert_eq!(sanitize("SELECT \"unterminated"), None);
        assert_eq!(sanitize("SELECT /* unterminated"), None);
    }
}
