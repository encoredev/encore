//! `//go:embed` directives: the files a Go package compiles in beside its
//! sources, so an edit to one must restart the services built from it (ADR
//! 0005).
//!
//! Reading the directives is pure — [`directive_patterns`] over a file's text.
//! Expanding their patterns to files is filesystem work — [`expand`] — done by
//! the session, which owns the disk, since embedded files are arbitrary
//! assets rather than parser inputs.
//!
//! The pattern rules are Go's own: each pattern is a `path.Match` glob,
//! segment by segment, relative to the package directory. A pattern matching
//! a file embeds it; one matching a directory embeds every file below it,
//! except those whose names begin with `.` or `_` — unless the pattern is
//! prefixed `all:`.

use std::path::{Path, PathBuf};

/// The patterns of every `//go:embed` directive in a Go source file, as
/// written (an `all:` prefix kept). A directive is a line comment beginning
/// exactly `//go:embed`; its patterns are space-separated, and may be quoted
/// (`"…"` or `` `…` ``) to hold spaces.
pub fn directive_patterns(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix("//go:embed") else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            continue;
        }
        let mut chars = rest.trim().chars().peekable();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() {
                chars.next();
                continue;
            }
            let mut pattern = String::new();
            match c {
                // An interpreted string literal: backslash escapes.
                '"' => {
                    chars.next();
                    let mut escaped = false;
                    for c in chars.by_ref() {
                        if escaped {
                            pattern.push(c);
                            escaped = false;
                        } else if c == '\\' {
                            escaped = true;
                        } else if c == '"' {
                            break;
                        } else {
                            pattern.push(c);
                        }
                    }
                }
                // A raw string literal: verbatim.
                '`' => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '`' {
                            break;
                        }
                        pattern.push(c);
                    }
                }
                _ => {
                    while let Some(&c) = chars.peek() {
                        if c.is_whitespace() {
                            break;
                        }
                        pattern.push(c);
                        chars.next();
                    }
                }
            }
            if !pattern.is_empty() {
                out.push(pattern);
            }
        }
    }
    out
}

/// The files `patterns` embed from the package directory `dir`, sorted. A
/// pattern that matches nothing embeds nothing (the Go compiler reports it).
pub fn expand(dir: &Path, patterns: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for pattern in patterns {
        let (all, pattern) = match pattern.strip_prefix("all:") {
            Some(rest) => (true, rest),
            None => (false, pattern.as_str()),
        };
        let segments: Vec<&str> = pattern.split('/').collect();
        // Go rejects these outright; they would escape the package.
        if segments
            .iter()
            .any(|s| s.is_empty() || *s == "." || *s == "..")
        {
            continue;
        }
        expand_segments(dir, &segments, all, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

fn expand_segments(dir: &Path, segments: &[&str], all: bool, out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = segments.split_first() else {
        return;
    };
    let matches: Vec<PathBuf> = if is_literal(first) {
        let path = dir.join(first);
        if path.exists() {
            vec![path]
        } else {
            Vec::new()
        }
    } else {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| glob_segment(first, &e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .collect()
    };
    for path in matches {
        if !rest.is_empty() {
            if path.is_dir() {
                expand_segments(&path, rest, all, out);
            }
        } else if path.is_dir() {
            embed_dir(&path, all, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// Every file below a directory an embed pattern names, skipping names that
/// begin with `.` or `_` unless the pattern was `all:`.
fn embed_dir(dir: &Path, all: bool, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !all && (name.starts_with('.') || name.starts_with('_')) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            embed_dir(&path, all, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// The directory a pattern's matches all lie under: its leading segments up
/// to the first with a glob metacharacter. Where a new embedded file can
/// appear, so the watcher must wake on changes under it.
pub fn pattern_base(dir: &Path, pattern: &str) -> PathBuf {
    let pattern = pattern.strip_prefix("all:").unwrap_or(pattern);
    let mut base = dir.to_path_buf();
    let segments: Vec<&str> = pattern.split('/').collect();
    for (i, segment) in segments.iter().enumerate() {
        if !is_literal(segment) {
            return base;
        }
        base.push(segment);
        // The last literal segment may be a file; its directory is the base.
        if i == segments.len() - 1 && !base.is_dir() {
            base.pop();
        }
    }
    base
}

/// Could a change at `relative`, under the package directory, affect this
/// pattern? Either path can end first: a directory can arrive with all its
/// contents in one event, and a matched directory embeds its descendants.
pub fn may_match(pattern: &str, relative: &Path) -> bool {
    let pattern = pattern.strip_prefix("all:").unwrap_or(pattern);
    pattern.split('/').zip(relative).all(|(segment, name)| {
        let name = name.to_string_lossy();
        if is_literal(segment) {
            // Expansion looks literals up on disk, which may fold case or
            // normalize Unicode. Be conservative about alternate spellings.
            !segment.is_ascii() || !name.is_ascii() || segment.eq_ignore_ascii_case(&name)
        } else {
            glob_segment(segment, &name)
        }
    })
}

fn is_literal(segment: &str) -> bool {
    !segment.contains(['*', '?', '[', '\\'])
}

/// Go's `path.Match` for one path segment: `*` matches any run of characters,
/// `?` any one, `[…]` a class (`^` negates, `a-z` ranges), `\` escapes.
fn glob_segment(pattern: &str, name: &str) -> bool {
    fn matches(p: &[char], n: &[char]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some(('*', rest)) => (0..=n.len()).any(|i| matches(rest, &n[i..])),
            Some(('?', rest)) => !n.is_empty() && matches(rest, &n[1..]),
            Some(('[', rest)) => {
                let Some((&c, n_rest)) = n.split_first() else {
                    return false;
                };
                let (negated, mut class) = match rest.split_first() {
                    Some(('^', r)) => (true, r),
                    _ => (false, rest),
                };
                let mut matched = false;
                let mut first = true;
                loop {
                    match class.split_first() {
                        None => return false,
                        Some((']', r)) if !first => {
                            class = r;
                            break;
                        }
                        Some((&lo, r)) => {
                            let (lo, r) = if lo == '\\' {
                                match r.split_first() {
                                    Some((&e, r2)) => (e, r2),
                                    None => return false,
                                }
                            } else {
                                (lo, r)
                            };
                            if let Some(('-', r2)) = r.split_first()
                                && let Some((&hi, r3)) = r2.split_first()
                                && hi != ']'
                            {
                                matched |= lo <= c && c <= hi;
                                class = r3;
                                first = false;
                                continue;
                            }
                            matched |= lo == c;
                            class = r;
                        }
                    }
                    first = false;
                }
                matched != negated && matches(class, n_rest)
            }
            Some(('\\', rest)) => match (rest.split_first(), n.split_first()) {
                (Some((pc, prest)), Some((nc, nrest))) => pc == nc && matches(prest, nrest),
                _ => false,
            },
            Some((pc, rest)) => n.first() == Some(pc) && matches(rest, &n[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    matches(&p, &n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, rel).unwrap();
    }

    #[test]
    fn directives_are_line_comments_with_space_separated_or_quoted_patterns() {
        let text = concat!(
            "package web\n\n",
            "import \"embed\"\n\n",
            "//go:embed static/* templates\n",
            "//go:embed \"with space.txt\" `raw name.txt`\n",
            "var files embed.FS\n\n",
            "// go:embed not-a-directive\n",
            "//go:embedded neither\n",
            "\t//go:embed all:hidden\n",
            "var more embed.FS\n",
        );
        assert_eq!(
            directive_patterns(text),
            vec![
                "static/*",
                "templates",
                "with space.txt",
                "raw name.txt",
                "all:hidden"
            ]
        );
    }

    #[test]
    fn segments_match_like_path_match() {
        assert!(glob_segment("*.html", "index.html"));
        assert!(glob_segment("*", ".hidden"));
        assert!(!glob_segment("*.html", "index.css"));
        assert!(glob_segment("?.txt", "a.txt"));
        assert!(glob_segment("[a-c]x", "bx"));
        assert!(!glob_segment("[^a-c]x", "bx"));
        assert!(glob_segment("\\*", "*"));
        assert!(!glob_segment("\\*", "a"));
    }

    #[test]
    fn directories_embed_their_files_except_hidden_ones_unless_all() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "static/app.js",
            "static/.env",
            "static/_draft.css",
            "static/img/logo.png",
            "templates/page.html",
            "hidden/.config",
            "schema.json",
            "notes.txt",
        ] {
            write(root, rel);
        }
        let got = |patterns: &[&str]| -> Vec<PathBuf> {
            let patterns: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
            expand(root, &patterns)
                .into_iter()
                .map(|p| p.strip_prefix(root).unwrap().to_path_buf())
                .collect()
        };
        let want = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();

        // A directory skips `.` and `_` names; a glob matching them does not.
        assert_eq!(
            got(&["static"]),
            want(&["static/app.js", "static/img/logo.png"])
        );
        assert_eq!(
            got(&["static/*"]),
            want(&[
                "static/.env",
                "static/_draft.css",
                "static/app.js",
                "static/img/logo.png"
            ])
        );
        assert_eq!(got(&["hidden"]), Vec::<PathBuf>::new());
        assert_eq!(got(&["all:hidden"]), want(&["hidden/.config"]));
        assert_eq!(got(&["*.json"]), want(&["schema.json"]));
        assert_eq!(got(&["../escape", "missing/*"]), Vec::<PathBuf>::new());
    }

    #[test]
    fn changes_must_match_the_shared_prefix_of_an_embed_pattern() {
        assert!(!may_match("*.html", Path::new("web.go")));
        assert!(!may_match("base.html", Path::new("web.go")));
        assert!(!may_match(
            "templates/*.html",
            Path::new("templates/notes.txt")
        ));
        assert!(may_match("templates/*.html", Path::new("templates")));
        assert!(may_match("all:*/[a-z].html", Path::new("templates/a.html")));
        assert!(may_match("static*", Path::new("static/img/logo.png")));
        assert!(may_match("base.html", Path::new("BASE.html")));
    }

    #[test]
    fn a_patterns_base_is_its_literal_directory_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "static/app.js");
        write(root, "schema.json");
        assert_eq!(pattern_base(root, "static/*.js"), root.join("static"));
        assert_eq!(pattern_base(root, "static"), root.join("static"));
        assert_eq!(pattern_base(root, "schema.json"), root.to_path_buf());
        assert_eq!(pattern_base(root, "*.json"), root.to_path_buf());
    }
}
