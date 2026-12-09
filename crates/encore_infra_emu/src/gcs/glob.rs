//! Cloud Storage `matchGlob` patterns (port of `glob.go`).

use regex::Regex;

/// A `matchGlob` pattern that could not be compiled.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("glob {pattern:?}: {reason}")]
pub struct GlobError {
    pattern: String,
    reason: &'static str,
}

/// Translates a Cloud Storage `matchGlob` pattern into an anchored regex.
///
/// The supported syntax mirrors the `matchGlob` parameter:
///
/// - `?` matches exactly one character other than `/`
/// - `*` matches any number of characters within a path segment (never `/`)
/// - `**` matches any number of characters, including `/`
/// - `[abc]` matches one character from the set; ranges (`a-z`) and negation
///   (`[!abc]`, `[^abc]`) are supported
/// - `{a,b}` matches any one of the comma-separated alternatives, and may nest.
///   As Cloud Storage requires, it may contain neither `/` nor `**`.
/// - `\x` matches the literal character `x`
///
/// Use [`escape_glob_literal`] to splice a literal object key into a pattern.
pub fn compile_glob(pattern: &str) -> Result<Regex, GlobError> {
    let err = |reason| GlobError {
        pattern: pattern.to_string(),
        reason,
    };
    let pat: Vec<char> = pattern.chars().collect();

    let mut re = String::from("^");
    let mut depth = 0usize;

    // Whether the pattern is at a directory boundary, which Cloud Storage
    // defines as "the beginning of the pattern and immediately after each
    // slash". Only "**/" appearing at one may collapse to nothing.
    let mut at_boundary = true;

    let mut i = 0;
    while i < pat.len() {
        // Whether what follows this construct sits at a boundary; only a literal
        // '/' puts it there.
        let mut next_at_boundary = false;

        match pat[i] {
            '\\' => {
                i += 1;
                let Some(&c) = pat.get(i) else {
                    return Err(err("trailing backslash"));
                };
                re.push_str(&regex::escape(&c.to_string()));
                // An escaped character carries no structural role, so an escaped
                // slash opens no directory boundary, just as it doesn't count as
                // one for the brace restrictions.
            }
            '*' => {
                // "**" crosses path segments, a single "*" does not.
                if pat.get(i + 1) == Some(&'*') {
                    if depth > 0 {
                        return Err(err("brace expansion must not contain '**'"));
                    }
                    i += 1;
                    if at_boundary && pat.get(i + 1) == Some(&'/') {
                        // "**/" at a directory boundary matches zero characters
                        // too, so "a/**/b" matches "a/b" as well as "a/x/b".
                        i += 1;
                        re.push_str("(?:.*/)?");
                        next_at_boundary = true;
                    } else {
                        re.push_str(".*");
                    }
                } else {
                    re.push_str("[^/]*");
                }
            }
            '?' => re.push_str("[^/]"),
            '[' => {
                let (end, class) = char_class(&pat, i).map_err(err)?;
                re.push_str(&class);
                i = end;
            }
            '{' => {
                depth += 1;
                re.push_str("(?:");
            }
            '}' => {
                if depth == 0 {
                    return Err(err("unmatched '}'"));
                }
                depth -= 1;
                re.push(')');
            }
            // Only a separator inside an alternation; a literal comma elsewhere.
            ',' => re.push(if depth > 0 { '|' } else { ',' }),
            c => {
                if c == '/' && depth > 0 {
                    return Err(err("brace expansion must not contain '/'"));
                }
                re.push_str(&regex::escape(&c.to_string()));
                next_at_boundary = c == '/';
            }
        }

        at_boundary = next_at_boundary;
        i += 1;
    }

    if depth != 0 {
        return Err(err("unmatched '{'"));
    }
    re.push('$');
    Regex::new(&re).map_err(|_| err("invalid pattern"))
}

/// Translates the character class starting at `pat[start]` (which must be '['),
/// returning the index of its closing ']' and the equivalent regex class.
fn char_class(pat: &[char], start: usize) -> Result<(usize, String), &'static str> {
    let mut i = start + 1;
    let mut class = String::from("[");

    let negated = matches!(pat.get(i), Some('!' | '^'));
    if negated {
        class.push('^');
        i += 1;
    }

    // A ']' in the first position is a literal rather than the terminator.
    if pat.get(i) == Some(&']') {
        class.push_str(r"\]");
        i += 1;
    }

    while i < pat.len() && pat[i] != ']' {
        let c = if pat[i] == '\\' {
            i += 1;
            *pat.get(i).ok_or("trailing backslash")?
        } else if pat[i] == '-' {
            // Range separator; pass through unescaped.
            class.push('-');
            i += 1;
            continue;
        } else {
            pat[i]
        };
        class.push_str(&escape_class_char(c));
        i += 1;
    }

    if i >= pat.len() {
        return Err("unterminated '['");
    }

    // Character classes never match the path separator.
    if negated {
        class.push('/');
    }
    class.push(']');
    Ok((i, class))
}

/// Escapes a character for use inside a regex class. Beyond Go's set, the regex
/// crate reads `&&`, `--` and `~~` as class set operations, so `&` and `~` are
/// escaped too.
fn escape_class_char(c: char) -> String {
    match c {
        '\\' | ']' | '^' | '-' | '[' | '&' | '~' => format!("\\{c}"),
        c => c.to_string(),
    }
}

/// The characters an escape may precede, which Cloud Storage documents as
/// exactly `?`, `*`, `\`, `[`, `]`, `{` and `}`.
///
/// A comma is deliberately absent: it separates alternatives only inside
/// braces, and since every brace is escaped, a comma in escaped text can never
/// sit inside one.
const GLOB_META: &str = r"\*?[]{}";

/// Escapes every character [`compile_glob`] reads as pattern syntax, so that a
/// literal object key (or key prefix) can be spliced into a glob pattern.
///
/// Object keys are opaque strings and routinely contain glob metacharacters,
/// so scoping a search to the folder "a[1]/" means escaping that prefix before
/// appending a pattern to it. Unescaped, it is read as a pattern of its own and
/// the search silently matches nothing.
pub fn escape_glob_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if GLOB_META.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_glob_matches() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "*.png",
                &["a.png", ".png"],
                &["a.jpg", "dir/a.png", "a.png.bak"],
            ),
            (
                "**.png",
                &["a.png", "dir/a.png", "a/b/c.png"],
                &["a.jpg", "dir/a.png/b"],
            ),
            // The shape the dev dash uses for a free-text search term.
            (
                "**report**",
                &[
                    "report",
                    "2024/q1-report.pdf",
                    "reports/x",
                    "a/b/annual_report_v2",
                ],
                &["summary.pdf", "Report"],
            ),
            (
                "photos/*/thumb.jpg",
                &["photos/2024/thumb.jpg"],
                &["photos/thumb.jpg", "photos/2024/06/thumb.jpg"],
            ),
            // "**/" at a directory boundary may also match nothing at all, as
            // Cloud Storage documents: "foo/**/bar can be used to match foo/bar
            // and foo/baz/bar".
            (
                "photos/**/thumb.jpg",
                &[
                    "photos/thumb.jpg",
                    "photos/2024/thumb.jpg",
                    "photos/2024/06/thumb.jpg",
                ],
                &["thumb.jpg", "photos/2024/thumb.jpeg"],
            ),
            // The same collapse at the very start, which is also a boundary.
            (
                "**/thumb.jpg",
                &["thumb.jpg", "photos/thumb.jpg", "photos/2024/thumb.jpg"],
                &["athumb.jpg"],
            ),
            // Not at a boundary, so no collapse: "**" is just "any characters".
            (
                "photos**/thumb.jpg",
                &[
                    "photos/thumb.jpg",
                    "photosX/thumb.jpg",
                    "photos/a/thumb.jpg",
                ],
                &["photos/thumbXjpg"],
            ),
            // An escaped slash opens no directory boundary.
            (
                r"photos\/**/thumb.jpg",
                &["photos/a/thumb.jpg"],
                &["photos/thumb.jpg"],
            ),
            ("a?c", &["abc", "a-c"], &["ac", "abbc", "a/c"]),
            (
                "img[0-9].png",
                &["img0.png", "img7.png"],
                &["imgx.png", "img10.png"],
            ),
            ("img[!0-9].png", &["imgx.png"], &["img0.png", "img/.png"]),
            ("img[^0-9].png", &["imgx.png"], &["img0.png", "img/.png"]),
            ("*.{png,jpg}", &["a.png", "a.jpg"], &["a.gif", "dir/a.png"]),
            // "a/y.png" matches: the "**/" follows a slash, so it collapses away.
            (
                "{a,b}/**/*.{png,jpg}",
                &["a/x/y.png", "b/x/y/z.jpg", "a/y.png"],
                &["c/x/y.png", "a/y.gif"],
            ),
            // Regex metacharacters outside of glob syntax are literal.
            ("a+b.c(d)", &["a+b.c(d)"], &["aab.c(d)", "a+bxc(d)"]),
            (r"a\*b", &["a*b"], &["axb", "ab"]),
            // A comma outside an alternation is literal.
            ("a,b", &["a,b"], &["a", "b"]),
            ("*", &["a", ""], &["a/b"]),
            ("**", &["a", "", "a/b/c"], &[]),
            (
                "räksmörgås/*.txt",
                &["räksmörgås/a.txt"],
                &["raksmorgas/a.txt"],
            ),
            // Class set operators of the regex crate are literal in a glob.
            ("[a&&b]", &["a", "&", "b"], &["ab"]),
            ("[a~~b]", &["~"], &["c"]),
        ];

        for (pattern, matches, no_matches) in cases {
            let re = compile_glob(pattern).unwrap_or_else(|e| panic!("{e}"));
            for s in *matches {
                assert!(re.is_match(s), "{pattern:?} [{re}] should match {s:?}");
            }
            for s in *no_matches {
                assert!(!re.is_match(s), "{pattern:?} [{re}] should not match {s:?}");
            }
        }
    }

    #[test]
    fn compile_glob_rejects_invalid_patterns() {
        for pattern in [
            r"a\",
            "a[bc",
            "a{b,c",
            "a}b",
            r"a[b\",
            // Cloud Storage: "Brace expansions ({}) cannot contain slashes (/) or
            // double asterisks (**)."
            "{a/b,c}",
            "{a,b/c}",
            "x/{a,b/c}/y",
            "{a,**}",
            "{a,b**c}",
            "x/{**,a}/y",
        ] {
            assert!(
                compile_glob(pattern).is_err(),
                "{pattern:?} should be rejected"
            );
        }
    }

    /// The brace restrictions apply only inside braces: a "/" or "**" elsewhere
    /// in the same pattern is ordinary syntax.
    #[test]
    fn compile_glob_scopes_brace_restrictions() {
        for pattern in ["{a,b}/**/c", "**/{a,b}.txt", "x/{a,b}/y", r"{a\/b,c}"] {
            assert!(
                compile_glob(pattern).is_ok(),
                "{pattern:?} should be accepted"
            );
        }
    }

    /// An escaped string matches itself and nothing else, which is what lets a
    /// literal key prefix be spliced into a caller's pattern.
    #[test]
    fn escape_glob_literal_matches_only_itself() {
        let literals = [
            "a[1]/",
            "a{x}/",
            "a*b/",
            "a?b/",
            "a,b/",
            "a}b/",
            r"a\b/",
            "a]b/",
            "plain/",
            "",
            "**",
            "[!a-z]",
            "räksmörgås[1]/",
        ];
        for literal in literals {
            let re = compile_glob(&escape_glob_literal(literal)).unwrap();
            assert!(
                re.is_match(literal),
                "{literal:?} [{re}] should match itself"
            );
            for other in literals {
                if other != literal {
                    assert!(
                        !re.is_match(other),
                        "{literal:?} [{re}] also matched {other:?}"
                    );
                }
            }
        }

        // An escaped prefix still composes with an unescaped pattern after it.
        let re = compile_glob(&(escape_glob_literal("a[1]/") + "**.png")).unwrap();
        assert!(re.is_match("a[1]/deep/photo.png"));
        assert!(!re.is_match("a1/deep/photo.png"));
    }
}
