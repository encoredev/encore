//! Splitting a script into statements. ClickHouse runs one statement per
//! request, so a migration file of several is run one at a time.

/// Splits `sql` at the semicolons that end statements: not those in string
/// literals (`'…'`), quoted identifiers (`"…"`, `` `…` ``), comments (`--`,
/// `#`, nested `/* */`) or heredocs (`$tag$…$tag$`). Statements are trimmed;
/// ones of only whitespace and comments are left out.
pub fn split_statements(sql: &str) -> Vec<String> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    // Whether the current statement has anything but whitespace and comments.
    let mut content = false;
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' | b'`' => {
                i = skip_quoted(b, i, c);
                content = true;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => i = skip_line(b, i),
            b'#' if is_comment_hash(b, i) => i = skip_line(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = skip_block(b, i),
            b'$' => match heredoc_tag(b, i) {
                Some(tag_len) => {
                    i = skip_heredoc(b, i, tag_len);
                    content = true;
                }
                None => {
                    i += 1;
                    content = true;
                }
            },
            b';' => {
                if content {
                    out.push(sql[start..i].trim().to_string());
                }
                i += 1;
                start = i;
                content = false;
            }
            c => {
                if !c.is_ascii_whitespace() {
                    content = true;
                }
                i += 1;
            }
        }
    }
    if content {
        out.push(sql[start..].trim().to_string());
    }
    out
}

/// `#` starts a comment only at a token's start: ClickHouse accepts `# ` and
/// `#!` comments; inside an identifier it's part of it.
fn is_comment_hash(b: &[u8], i: usize) -> bool {
    i == 0 || {
        let p = b[i - 1];
        !(p.is_ascii_alphanumeric() || p == b'_')
    }
}

fn skip_quoted(b: &[u8], mut i: usize, q: u8) -> usize {
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == q => {
                if b.get(i + 1) == Some(&q) {
                    i += 2;
                } else {
                    return i + 1;
                }
            }
            _ => i += 1,
        }
    }
    b.len()
}

fn skip_line(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    b.len()
}

/// The length of a heredoc opening tag (`$$` or `$name$`) at `i`, if one is.
fn heredoc_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    (b.get(j) == Some(&b'$')).then_some(j + 1 - i)
}

fn skip_heredoc(b: &[u8], i: usize, tag_len: usize) -> usize {
    let tag = &b[i..i + tag_len];
    let body = i + tag_len;
    b[body..]
        .windows(tag_len)
        .position(|w| w == tag)
        .map_or(b.len(), |p| body + p + tag_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits() {
        let sql = "
            -- a comment; with a semicolon
            CREATE TABLE a (x String DEFAULT ';') ENGINE = MergeTree ORDER BY x;
            /* block; /* nested; */ still; */
            INSERT INTO a VALUES ('it''s; fine'), ('\\';');
            # hash comment;
            SELECT `we;ird` FROM \"q;uoted\";
            SELECT $$heredoc; body$$, $t$ x; $t$;
            ;;
            -- trailing comment only
        ";
        let got = split_statements(sql);
        assert_eq!(
            got,
            vec![
                "-- a comment; with a semicolon\n            CREATE TABLE a (x String DEFAULT ';') ENGINE = MergeTree ORDER BY x",
                "/* block; /* nested; */ still; */\n            INSERT INTO a VALUES ('it''s; fine'), ('\\';')",
                "# hash comment;\n            SELECT `we;ird` FROM \"q;uoted\"",
                "SELECT $$heredoc; body$$, $t$ x; $t$",
            ]
        );
    }

    #[test]
    fn no_trailing_semicolon() {
        assert_eq!(split_statements("SELECT 1"), vec!["SELECT 1"]);
        assert!(split_statements("  -- nothing\n").is_empty());
    }
}
