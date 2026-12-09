//! Generates `db.query.summary` from Postgres SQL: its operations (`SELECT`,
//! `INSERT`, ...) and their targets (tables, procedures, schema objects), in
//! order and as written.

use super::lexer::Token;

/// Longest summary; truncation keeps whole operations and targets.
pub(crate) const MAX_LEN: usize = 255;

/// The query's operations and their targets, in order, as written, e.g.
/// `SELECT users orders`; `None` if it does not tokenize or has none.
#[cfg(test)]
fn summarize(query: &str) -> Option<String> {
    summarize_tokens(&super::lexer::tokenize(query)?)
}

/// The operations and their targets in a query's `tokens`; `None` if it has
/// none.
pub(super) fn summarize_tokens(tokens: &[(Token, &str)]) -> Option<String> {
    let toks: Vec<Tok> = tokens
        .iter()
        .filter_map(|&(token, text)| {
            Some(match token {
                Token::Space => return None,
                Token::Word => Tok::Word(text),
                Token::QuotedWord => Tok::Quoted(text),
                Token::LParen => Tok::LParen,
                Token::RParen => Tok::RParen,
                Token::Comma => Tok::Comma,
                Token::Period => Tok::Period,
                Token::Semicolon => Tok::Semicolon,
                _ => Tok::Other,
            })
        })
        .collect();
    join(&parts(&toks))
}

/// A significant token: whitespace and comments are dropped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tok<'a> {
    /// An unquoted keyword or identifier.
    Word(&'a str),
    /// A quoted identifier, quotes included.
    Quoted(&'a str),
    LParen,
    RParen,
    Comma,
    Period,
    Semicolon,
    /// Literals, placeholders and operators.
    Other,
}

/// DML keywords; each occurrence is an operation.
const OPERATIONS: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE", "MERGE"];

/// Words after which an operation keyword is part of a clause, not an
/// operation: `DO UPDATE`, `FOR UPDATE`, `ON DELETE`, `THEN INSERT`, ...
const NOT_AFTER: &[&str] = &[
    "DO", "FOR", "KEY", "ON", "THEN", "BEFORE", "AFTER", "OR", "OF",
];

/// Statement keywords whose operation includes a following object type:
/// `CREATE TABLE`, `DROP INDEX`.
const DDL: &[&str] = &["CREATE", "ALTER", "DROP"];

/// Words between a DDL keyword and its object type: `CREATE OR REPLACE VIEW`.
const DDL_MODIFIERS: &[&str] = &[
    "OR",
    "REPLACE",
    "UNIQUE",
    "TEMP",
    "TEMPORARY",
    "UNLOGGED",
    "MATERIALIZED",
    "GLOBAL",
    "LOCAL",
];

/// DDL object types.
const DDL_OBJECTS: &[&str] = &[
    "TABLE",
    "INDEX",
    "VIEW",
    "SEQUENCE",
    "SCHEMA",
    "FUNCTION",
    "PROCEDURE",
    "TYPE",
    "EXTENSION",
    "TRIGGER",
    "DATABASE",
];

/// Words skipped before an expected target: `FROM ONLY t`,
/// `DROP TABLE IF EXISTS t`.
const BEFORE_TARGET: &[&str] = &[
    "ONLY",
    "LATERAL",
    "IF",
    "NOT",
    "EXISTS",
    "CONCURRENTLY",
    "TABLE",
];

/// Clause keywords that end a `FROM` or `USING` list.
const LIST_END: &[&str] = &[
    "WHERE",
    "ON",
    "SET",
    "VALUES",
    "DEFAULT",
    "GROUP",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "HAVING",
    "WINDOW",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "RETURNING",
    "FOR",
    "FETCH",
];

/// Keywords that are never a target.
const NOT_TARGET: &[&str] = &[
    "FROM", "JOIN", "INTO", "USING", "AS", "WITH", "INNER", "LEFT", "RIGHT", "FULL", "CROSS",
    "NATURAL",
];

fn is(set: &[&str], word: &str) -> bool {
    set.iter().any(|k| k.eq_ignore_ascii_case(word))
}

/// A parenthesized level, or the statement.
#[derive(Default)]
struct Scope {
    /// Holds a query, so `FROM` and `JOIN` introduce targets (unlike in
    /// `EXTRACT(YEAR FROM ts)`).
    query: bool,
    /// In a `FROM` or `USING` list, so a comma introduces a target.
    list: bool,
}

/// A target expected as the next token.
#[derive(Clone, Copy)]
struct Expect {
    /// Drop a name followed by `(`: a function call, as in
    /// `FROM generate_series(1, 3)`.
    drop_call: bool,
}

/// A target of any kind.
const TARGET: Expect = Expect { drop_call: false };
/// A relation in `FROM`, `JOIN` or `USING`.
const RELATION: Expect = Expect { drop_call: true };

fn parts(toks: &[Tok]) -> Vec<String> {
    let mut out = Vec::new();
    let mut scopes = vec![Scope::default()];
    let mut expect: Option<Expect> = None;
    let mut start = true;
    let mut ops_allowed = true;
    let mut prev: Option<&str> = None;
    let mut i = 0;
    while i < toks.len() {
        let tok = toks[i];
        if let Some(e) = expect.take() {
            match tok {
                Tok::Word(w) if is(BEFORE_TARGET, w) => {
                    expect = Some(e);
                    prev = Some(w);
                    i += 1;
                    continue;
                }
                Tok::Word(w) if is_keyword(w) => {}
                Tok::Word(_) | Tok::Quoted(_) => {
                    let (name, next) = read_name(toks, i);
                    if !(e.drop_call && toks.get(next) == Some(&Tok::LParen)) {
                        out.push(name);
                    }
                    prev = None;
                    i = next;
                    continue;
                }
                _ => {}
            }
        }
        let scope = scopes.last_mut().expect("statement scope");
        if std::mem::take(&mut start)
            && let Tok::Word(w) = tok
        {
            if is(DDL, w) {
                let (op, next, object) = ddl_operation(toks, i);
                out.push(op);
                scope.query = true;
                if object {
                    expect = Some(TARGET);
                }
                prev = None;
                i = next;
                continue;
            }
            if !is(OPERATIONS, w) && !w.eq_ignore_ascii_case("WITH") {
                out.push(w.to_string());
                scope.query = true;
                match w.to_ascii_uppercase().as_str() {
                    "TRUNCATE" | "LOCK" => {
                        expect = Some(TARGET);
                        scope.list = true;
                    }
                    // `FROM` names a file, a program or `STDIN`.
                    "COPY" => {
                        expect = Some(TARGET);
                        scope.query = false;
                    }
                    "CALL" => expect = Some(TARGET),
                    "GRANT" | "REVOKE" => ops_allowed = false,
                    _ => {}
                }
                prev = Some(w);
                i += 1;
                continue;
            }
        }
        match tok {
            Tok::LParen => scopes.push(Scope::default()),
            Tok::RParen => {
                if scopes.len() > 1 {
                    scopes.pop();
                }
            }
            Tok::Semicolon => {
                scopes = vec![Scope::default()];
                start = true;
                ops_allowed = true;
            }
            Tok::Comma if scope.list => expect = Some(RELATION),
            Tok::Word(w) if is(OPERATIONS, w) => {
                if ops_allowed && !prev.is_some_and(|p| is(NOT_AFTER, p)) {
                    out.push(w.to_string());
                    scope.query = true;
                    scope.list = false;
                    if w.eq_ignore_ascii_case("UPDATE") {
                        expect = Some(TARGET);
                    }
                }
            }
            Tok::Word(w) if scope.query => match w.to_ascii_uppercase().as_str() {
                "FROM" if !prev.is_some_and(|p| p.eq_ignore_ascii_case("DISTINCT")) => {
                    expect = Some(RELATION);
                    scope.list = true;
                }
                "JOIN" => expect = Some(RELATION),
                "USING" => {
                    expect = Some(RELATION);
                    scope.list = true;
                }
                "INTO" => expect = Some(TARGET),
                _ if is(LIST_END, w) => scope.list = false,
                _ => {}
            },
            _ => {}
        }
        prev = match tok {
            Tok::Word(w) => Some(w),
            _ => None,
        };
        i += 1;
    }
    out
}
/// Whether `word` is a keyword that is never a target.
fn is_keyword(word: &str) -> bool {
    is(OPERATIONS, word) || is(LIST_END, word) || is(NOT_TARGET, word)
}

/// Reads a possibly qualified name, `schema.table`, at `i`; returns it and
/// the index after it.
fn read_name(toks: &[Tok], mut i: usize) -> (String, usize) {
    let mut name = text(toks[i]).to_string();
    while let (Some(Tok::Period), Some(&part @ (Tok::Word(_) | Tok::Quoted(_)))) =
        (toks.get(i + 1), toks.get(i + 2))
    {
        name.push('.');
        name.push_str(text(part));
        i += 2;
    }
    (name, i + 1)
}

fn text<'a>(tok: Tok<'a>) -> &'a str {
    match tok {
        Tok::Word(t) | Tok::Quoted(t) => t,
        _ => "",
    }
}

/// Reads the DDL operation at `i`: the keyword, with its modifiers and
/// object type if it has one (`CREATE UNIQUE INDEX`). Returns it, the index
/// after it, and whether it has an object type.
fn ddl_operation(toks: &[Tok], i: usize) -> (String, usize, bool) {
    let mut end = i + 1;
    while let Some(Tok::Word(w)) = toks.get(end) {
        if is(DDL_OBJECTS, w) {
            let words: Vec<&str> = toks[i..=end].iter().map(|&t| text(t)).collect();
            return (words.join(" "), end + 1, true);
        }
        if !is(DDL_MODIFIERS, w) {
            break;
        }
        end += 1;
    }
    (text(toks[i]).to_string(), i + 1, false)
}

/// Joins `parts` with spaces, dropping those past [`MAX_LEN`].
fn join(parts: &[String]) -> Option<String> {
    let mut out = String::new();
    for part in parts {
        let sep = usize::from(!out.is_empty());
        if out.len() + sep + part.len() > MAX_LEN {
            break;
        }
        if sep == 1 {
            out.push(' ');
        }
        out.push_str(part);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::{MAX_LEN, summarize};

    #[track_caller]
    fn check(query: &str, want: &str) {
        assert_eq!(summarize(query).as_deref(), Some(want), "query: {query}");
    }

    #[test]
    fn upstream_examples() {
        check(
            "SELECT *\nFROM   wuser_table\nWHERE  username = $1",
            "SELECT wuser_table",
        );
        check(
            "INSERT INTO shipping_details\n(order_id, address)\nSELECT order_id, address\nFROM orders\nWHERE order_id = $1",
            "INSERT shipping_details SELECT orders",
        );
        check(
            "SELECT * FROM songs, artists WHERE songs.artist_id = artists.id",
            "SELECT songs artists",
        );
        check(
            "SELECT order_date FROM (SELECT * FROM orders o JOIN customers c ON o.customer_id = c.customer_id)",
            "SELECT SELECT orders customers",
        );
        check(
            "SELECT * FROM \"song list\", artists",
            "SELECT \"song list\" artists",
        );
    }

    #[test]
    fn select() {
        check("select * from users", "select users");
        check("SELECT 1", "SELECT");
        check("(SELECT 1)", "SELECT");
        check(
            "SELECT * FROM public.users u LEFT JOIN orders AS o ON o.uid = u.id",
            "SELECT public.users orders",
        );
        check(
            "SELECT a FROM t WHERE x IN (SELECT y FROM u)",
            "SELECT t SELECT u",
        );
        check("SELECT a FROM t UNION SELECT b FROM u", "SELECT t SELECT u");
        check("SELECT * FROM a, b ORDER BY a.x, b.y", "SELECT a b");
        check("SELECT * FROM t FOR UPDATE", "SELECT t");
        check("SELECT EXTRACT(YEAR FROM ts) FROM t", "SELECT t");
        check("SELECT a IS DISTINCT FROM b FROM t", "SELECT t");
        check("SELECT * FROM generate_series(1, 3) g", "SELECT");
        check(
            "SELECT * FROM ONLY t JOIN LATERAL (SELECT 1) x ON true",
            "SELECT t SELECT",
        );
        check("/* x */ SELECT -- c\n * FROM t", "SELECT t");
    }

    #[test]
    fn insert() {
        check(
            "INSERT INTO users (name) VALUES ($1) RETURNING id, name",
            "INSERT users",
        );
        check(
            "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = excluded.a",
            "INSERT t",
        );
    }

    #[test]
    fn update() {
        check(
            "UPDATE users SET name = $1, age = $2 WHERE id = $3",
            "UPDATE users",
        );
        check(
            "UPDATE ONLY t SET a = b.a FROM b WHERE t.id = b.id",
            "UPDATE t b",
        );
    }

    #[test]
    fn delete() {
        check("DELETE FROM users WHERE id = $1", "DELETE users");
        check("DELETE FROM t USING a, b WHERE t.id = a.id", "DELETE t a b");
    }

    #[test]
    fn cte() {
        check(
            "WITH recent AS (SELECT * FROM orders), u AS (SELECT 1) SELECT * FROM recent JOIN users ON true",
            "SELECT orders SELECT SELECT recent users",
        );
        check(
            "WITH d AS (DELETE FROM t RETURNING *) INSERT INTO archive SELECT * FROM d",
            "DELETE t INSERT archive SELECT d",
        );
    }

    #[test]
    fn prefixed_integers() {
        check("SELECT 0b101 FROM t", "SELECT t");
        check("SELECT * FROM t LIMIT 0x10", "SELECT t");
        check("SELECT 0o17, 1_000 FROM t, u", "SELECT t u");
        check(
            "SELECT * FROM t WHERE a = 0x_1F UNION SELECT 1 FROM u",
            "SELECT t SELECT u",
        );
    }

    #[test]
    fn multiple_statements() {
        check("SELECT 1; DELETE FROM t;", "SELECT DELETE t");
    }

    #[test]
    fn other_statements() {
        check(
            "CREATE TABLE IF NOT EXISTS users (id int REFERENCES orgs ON DELETE CASCADE)",
            "CREATE TABLE users",
        );
        check(
            "CREATE UNIQUE INDEX CONCURRENTLY idx ON t (a, b)",
            "CREATE UNIQUE INDEX idx",
        );
        check("CREATE INDEX ON t (a)", "CREATE INDEX");
        check(
            "ALTER TABLE t ADD COLUMN a int, ADD COLUMN b int",
            "ALTER TABLE t",
        );
        check("DROP TABLE IF EXISTS users", "DROP TABLE users");
        check("CREATE VIEW v AS SELECT * FROM t", "CREATE VIEW v SELECT t");
        check("TRUNCATE TABLE t, u RESTART IDENTITY", "TRUNCATE t u");
        check("CALL refresh($1)", "CALL refresh");
        check("COPY t (a) FROM STDIN", "COPY t");
        check("COPY s.t FROM PROGRAM 'cat f'", "COPY s.t");
        check("COPY (SELECT * FROM t) TO STDOUT", "COPY SELECT t");
        check("GRANT SELECT, INSERT ON t TO r", "GRANT");
        check("BEGIN", "BEGIN");
        check("EXPLAIN ANALYZE SELECT * FROM t", "EXPLAIN SELECT t");
    }

    #[test]
    fn truncated_between_parts() {
        let tables: Vec<String> = (0..40).map(|i| format!("table_{i:02}")).collect();
        let query = format!("SELECT * FROM {}", tables.join(", "));
        let got = summarize(&query).unwrap();
        assert!(got.len() <= MAX_LEN, "{}", got.len());
        assert!(got.ends_with(&tables[26]), "{got}");
        assert_eq!(got.split(' ').count(), 28);
    }

    #[test]
    fn none_without_summary() {
        assert_eq!(summarize("SELECT 'unterminated"), None);
        assert_eq!(summarize("SELECT * FROM t WHERE a = $$x"), None);
        assert_eq!(summarize("SELECT \"unterminated"), None);
        assert_eq!(summarize("SELECT /* unterminated"), None);
        assert_eq!(summarize(""), None);
        assert_eq!(summarize("-- comment"), None);
    }
}
