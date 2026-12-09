//! Reading the `go.mod` and `go.work` files of an application: the Encore
//! modules it requires and replaces, its `go` version, the directories its
//! workspace uses.
//!
//! An application's Go modules require the SDK (`sdk.encore.dev/v2`) as any
//! other module, from the module proxy, at the version the CLI keeps them on
//! (see the CLI's `sdk_deps`); a build of Encore whose SDK isn't published
//! replaces it with its own directory. Encore writes no workspace of its own:
//! the application's own `go.work`, if it has one, is the go command's to use.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::paths::normalize;

/// The Infra SDK's module path.
pub const INFRA_SDK_MODULE: &str = "sdk.encore.dev/v2";

/// The Go API framework's module path: its own module, built on the Infra
/// SDK, which only a service declaring its endpoints in code needs.
pub const API_FRAMEWORK_MODULE: &str = "framework.encore.dev/v2";

/// The `replace` directives of a `go.mod` or `go.work` at `path` (its
/// `contents`), each as a line after the keyword, `from => to`, with a local
/// directory made absolute: what carries them over to a file elsewhere.
pub fn absolute_replaces(path: &Path, contents: &str) -> Vec<String> {
    let base = path.parent().unwrap_or(Path::new(""));
    replace_entries(contents)
        .map(|(from, to)| {
            let from = from.join(" ");
            match value(to[0]).filter(|target| is_local_path(target)) {
                Some(target) => format!("{from} => {}", quote(&normalize(&base.join(&*target)))),
                None => format!("{from} => {}", to.join(" ")),
            }
        })
        .collect()
}

/// The line after the keyword of a `replace` of `module` with the directory
/// `dir`, as [`absolute_replaces`] has them.
pub fn replace_with_dir(module: &str, dir: &Path) -> String {
    format!("{module} => {}", quote(dir))
}

/// The path of the module whose `go.mod` holds `contents`.
pub fn module_path(contents: &str) -> Option<Cow<'_, str>> {
    directive_entries(contents, "module")
        .next()
        .and_then(|entry| value(entry[0]))
}

/// A path as a Go string literal, as `go.work` accepts one: quoted, so spaces
/// survive, with backslashes (Windows separators) and quotes escaped — what
/// [`value`] (and Go's `strconv.Unquote`) reads back as the path.
fn quote(path: &Path) -> String {
    let escaped = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// The modules a `go.mod` (or `go.work`) replaces with a local directory:
/// `(module path, directory)` for every `replace` whose target is a path —
/// `./x`, `../x` or absolute — rather than another module. Directories are as
/// written, relative to the file's own directory.
pub fn local_replacements(contents: &str) -> Vec<(String, String)> {
    replace_entries(contents)
        .filter_map(|(from, to)| {
            let module = value(from[0])?;
            let target = value(to[0])?;
            is_local_path(&target).then(|| (module.into_owned(), target.into_owned()))
        })
        .collect()
}

/// Every `replace` directive's two sides, as written tokens: `module
/// [version]` and `target [version]`, neither empty.
fn replace_entries(contents: &str) -> impl Iterator<Item = (Vec<&str>, Vec<&str>)> {
    directive_entries(contents, "replace").filter_map(|mut from| {
        let arrow = from.iter().position(|token| *token == "=>")?;
        let to = from.split_off(arrow + 1);
        from.pop();
        (!from.is_empty() && !to.is_empty()).then_some((from, to))
    })
}

/// The `go.work` the go command uses in `dir`, run with `gowork` for its
/// `GOWORK`: the file that names, or none when it is `off`; unset or empty, the
/// nearest `go.work` in `dir` or a directory above it.
pub fn find_go_work(dir: &Path, gowork: Option<&OsStr>) -> Option<PathBuf> {
    match gowork {
        Some(value) if value == "off" => None,
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        _ => dir
            .ancestors()
            .map(|d| d.join("go.work"))
            .find(|candidate| candidate.is_file()),
    }
}

/// The module directories a `go.work` uses, as written (relative to the
/// `go.work`'s own directory).
pub fn work_uses(contents: &str) -> Vec<String> {
    directive_entries(contents, "use")
        .filter_map(|entry| value(entry[0]).map(Cow::into_owned))
        .collect()
}

/// Whether a `replace` target is a directory rather than a module path. Go's
/// own rule (`modfile.IsDirectoryPath`), the same on every platform, since a
/// `go.mod` moves between them: it is `.` or `..`, begins with `./`, `../`,
/// `.\` or `..\`, is rooted (`/`, `\`), or names a drive (`C:`).
fn is_local_path(target: &str) -> bool {
    let bytes = target.as_bytes();
    target == "."
        || target == ".."
        || ["./", ".\\", "../", "..\\", "/", "\\"]
            .iter()
            .any(|prefix| target.starts_with(prefix))
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
}

/// The versions of `module` a `go.mod` requires.
///
/// Both spellings: a single directive (`require x v1`) and a member of a block.
pub fn required_versions(contents: &str, module: &str) -> Vec<String> {
    directive_entries(contents, "require")
        .filter_map(|entry| {
            let (path, version) = (value(entry[0])?, value(entry.get(1)?)?);
            (path == module).then(|| version.into_owned())
        })
        .collect()
}

/// Every module a `go.mod` requires, with the version it requires, in the
/// order they are written.
pub fn requirements(contents: &str) -> Vec<(String, String)> {
    directive_entries(contents, "require")
        .filter_map(|entry| {
            let (path, version) = (value(entry[0])?, value(entry.get(1)?)?);
            Some((path.into_owned(), version.into_owned()))
        })
        .collect()
}

/// The version on a `go.mod`'s or `go.work`'s `go` line.
pub fn go_directive(contents: &str) -> Option<&str> {
    directive_entries(contents, "go")
        .next()
        .map(|entry| entry[0])
}

/// Compares two Go versions the way Go does:
/// `1.21 < 1.21rc1 < 1.21.0 < 1.21.3`.
pub fn compare_go_versions(a: &str, b: &str) -> std::cmp::Ordering {
    // A missing patch or pre-release sorts first; pre-releases sort by name
    // (alpha, beta, rc).
    fn key(version: &str) -> (u64, u64, Option<u64>, &str, u64) {
        let pre = version.find(|c: char| c.is_ascii_alphabetic());
        let (release, pre) = version.split_at(pre.unwrap_or(version.len()));
        let (kind, number) =
            pre.split_at(pre.find(|c: char| c.is_ascii_digit()).unwrap_or(pre.len()));
        let mut parts = release.split('.').map(|part| part.parse().unwrap_or(0));
        (
            parts.next().unwrap_or(0),
            parts.next().unwrap_or(0),
            parts.next(),
            kind,
            number.parse().unwrap_or(0),
        )
    }
    key(a).cmp(&key(b))
}

/// Reports whether a `go.mod` or `go.work` replaces `module`.
///
/// Both spellings: a single directive (`replace x => y`) and a member of a block.
pub fn replaces(contents: &str, module: &str) -> bool {
    directive_entries(contents, "replace")
        .any(|entry| value(entry[0]).is_some_and(|name| name == module))
}

/// The arguments of every instance of a directive, as [`tokens`]: those after
/// the keyword of a single directive, or each member line of a block. Never
/// empty.
///
/// Handles the block form, because that is what `go mod tidy` writes:
///
/// ```text
/// require (
///     example.com/a v1.0.0
///     example.com/b v1.0.0
/// )
/// ```
fn directive_entries<'a>(
    contents: &'a str,
    directive: &'a str,
) -> impl Iterator<Item = Vec<&'a str>> {
    let mut in_block = false;
    contents.lines().filter_map(move |line| {
        let mut tokens = tokens(line);
        if in_block {
            if tokens == [")"] {
                in_block = false;
                return None;
            }
            return (!tokens.is_empty()).then_some(tokens);
        }
        // A whole token, so `requirefoo` is not the directive.
        if tokens.first() != Some(&directive) {
            return None;
        }
        tokens.remove(0);
        if tokens == ["("] {
            in_block = true;
            return None;
        }
        (!tokens.is_empty()).then_some(tokens)
    })
}

/// The tokens of one line of a `go.mod` or `go.work`, as written, the way Go's
/// `modfile` lexer splits it: a quoted string (`"..."`, in which `\` escapes
/// the next character, or `` `...` ``) is one token, spaces and all; each of
/// `( ) [ ] { } ,` is a token of its own; anything else runs to the next
/// space or one of those; and `//` outside a string starts a comment, which
/// runs to the end of the line. [`value`] reads a token.
///
/// `go work use` and `go mod edit` quote a path that needs it, so a Windows
/// directory with a space in it is written `"C:\\Users\\Jane Doe\\lib"`: one
/// token, not two.
fn tokens(line: &str) -> Vec<&str> {
    const PUNCTUATION: [char; 7] = ['(', ')', '[', ']', '{', '}', ','];
    let mut tokens = Vec::new();
    let mut rest = line;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with("//") {
            return tokens;
        }
        let mut chars = rest.char_indices();
        let end = match chars.next() {
            Some((_, c)) if PUNCTUATION.contains(&c) => c.len_utf8(),
            // Up to the closing quote; one that never comes is an error to Go,
            // and here the string runs to the end of the line.
            Some((_, quote @ ('"' | '`'))) => {
                let mut escaped = false;
                chars
                    .find(|&(_, c)| {
                        let closes = c == quote && !escaped;
                        escaped = quote == '"' && c == '\\' && !escaped;
                        closes
                    })
                    .map_or(rest.len(), |(i, _)| i + 1)
            }
            _ => rest
                .char_indices()
                .find(|&(i, c)| {
                    c.is_whitespace() || PUNCTUATION.contains(&c) || rest[i..].starts_with("//")
                })
                .map_or(rest.len(), |(i, _)| i),
        };
        let (token, after) = rest.split_at(end);
        tokens.push(token);
        rest = after;
    }
}

/// A token's value, as `modfile` reads a string argument (`parseString`): an
/// interpreted string unquoted, its Go escapes decoded (`"C:\\Users\\Jane Doe"`
/// is `C:\Users\Jane Doe`), and a bare token as written.
///
/// `None` for what Go refuses there: a raw string (`` `...` ``) or another
/// bare token holding a quote, which it reserves, and an invalid string.
fn value(token: &str) -> Option<Cow<'_, str>> {
    if token.starts_with('"') {
        return unquote(token).map(Cow::Owned);
    }
    (!token.contains(['"', '\'', '`'])).then_some(Cow::Borrowed(token))
}

/// A Go interpreted string literal's value (`strconv.Unquote`), or `None` if
/// it is not a valid one.
fn unquote(literal: &str) -> Option<String> {
    let inner = literal.strip_prefix('"')?.strip_suffix('"')?;
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.chars();
    let digits = |chars: &mut std::str::Chars<'_>, n: usize, radix: u32| {
        (0..n).try_fold(0u32, |acc, _| {
            Some(acc * radix + chars.next()?.to_digit(radix)?)
        })
    };
    while let Some(c) = chars.next() {
        let decoded = match c {
            '"' | '\n' => return None,
            '\\' => match chars.next()? {
                'a' => '\x07',
                'b' => '\x08',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\x0b',
                c @ ('\\' | '"') => c,
                // A byte, which need not be UTF-8 on its own.
                'x' => {
                    bytes.push(u8::try_from(digits(&mut chars, 2, 16)?).ok()?);
                    continue;
                }
                first @ '0'..='7' => {
                    let rest = digits(&mut chars, 2, 8)?;
                    bytes.push(u8::try_from(first.to_digit(8)? * 64 + rest).ok()?);
                    continue;
                }
                'u' => char::from_u32(digits(&mut chars, 4, 16)?)?,
                'U' => char::from_u32(digits(&mut chars, 8, 16)?)?,
                _ => return None,
            },
            c => c,
        };
        bytes.extend_from_slice(decoded.encode_utf8(&mut [0; 4]).as_bytes());
    }
    String::from_utf8(bytes).ok()
}

/// Where a module's build work directory lives.
///
/// Outside the checkout, under the user's cache directory, and keyed by the
/// module's path so two apps do not share one — but *not* by run or by infra
/// namespace, so a second `encore run` of the same app reuses the `go.sum` the
/// first one tidied.
pub fn work_dir(module_dir: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    module_dir.hash(&mut hasher);

    // The name is for a human reading the directory listing; the hash is what
    // makes it unique.
    let name = module_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "app".to_string());

    crate::paths::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("encore"))
        .join("build")
        .join(format!("{name}-{:016x}", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The absolute path a test writes `/`-separated, as the platform spells
    /// it: on drive `C:`, with `\` separators, on Windows.
    fn abs(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{}", path.replace('/', "\\")))
        } else {
            PathBuf::from(path)
        }
    }

    /// [`abs`] as a Go string literal: quoted, its backslashes escaped.
    fn lit(path: &str) -> String {
        format!(
            "\"{}\"",
            abs(path).display().to_string().replace('\\', "\\\\")
        )
    }

    #[test]
    fn replaces_carry_over_with_local_directories_made_absolute() {
        let contents = concat!(
            "module example.com/app\n\n",
            "replace example.com/local => ./forks/local\n",
            "replace example.com/pinned v1.0.0 => example.com/fork v1.2.0\n",
            "replace (\n\texample.com/lib => \"../Jane Doe/lib\" // a fork\n)\n",
        );
        assert_eq!(
            absolute_replaces(&abs("/src/repo/app/go.mod"), contents),
            [
                format!("example.com/local => {}", lit("/src/repo/app/forks/local")),
                "example.com/pinned v1.0.0 => example.com/fork v1.2.0".to_string(),
                format!("example.com/lib => {}", lit("/src/repo/Jane Doe/lib")),
            ]
        );
    }

    #[test]
    fn paths_are_quoted_and_escaped() {
        let got = absolute_replaces(&abs("/x/go.mod"), "replace a => \"/my apps/a\\\"b\"\n");
        // The quote is escaped, and on Windows so is each separator.
        let want = lit("/my apps/a\"b").replace("a\"b", "a\\\"b");
        assert_eq!(got, [format!("a => {want}")]);
    }

    #[test]
    fn the_go_work_is_the_one_gowork_names_or_the_nearest_above() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("app/svc");
        std::fs::create_dir_all(&dir).unwrap();
        let work = root.path().join("app/go.work");
        std::fs::write(&work, "go 1.27\n").unwrap();
        let find = |gowork: Option<&str>| find_go_work(&dir, gowork.map(OsStr::new));
        assert_eq!(find(None), Some(work.clone()));
        assert_eq!(find(Some("")), Some(work));
        assert_eq!(find(Some("off")), None);
        assert_eq!(
            find(Some("/elsewhere/go.work")),
            Some("/elsewhere/go.work".into())
        );
    }

    #[test]
    fn required_versions_reads_single_and_block_requires() {
        let go_mod = concat!(
            "module example.com/app\n\n",
            "require sdk.encore.dev/v2 v2.0.0\n\n",
            "require (\n",
            "\tgithub.com/x/y v1.0.0 // indirect\n",
            "\t\"sdk.encore.dev/v2\" v2.2.0 // indirect\n",
            "\tsdk.encore.dev/v2/other v9.0.0\n",
            ")\n",
            "replace sdk.encore.dev/v2 v2.3.0 => ../sdk\n",
        );
        assert_eq!(
            required_versions(go_mod, INFRA_SDK_MODULE),
            ["v2.0.0", "v2.2.0"]
        );
        assert!(required_versions("module example.com/app\n", INFRA_SDK_MODULE).is_empty());
    }

    #[test]
    fn go_directive_is_the_go_line_alone() {
        let go_mod = "module example.com/app\n\ngo 1.27.3 // tidied\n\ntoolchain go1.27.5\n";
        assert_eq!(go_directive(go_mod), Some("1.27.3"));
        assert_eq!(go_directive("use ./app\n\ngo 1.24\n"), Some("1.24"));
        let without = "module example.com/app\n\ngodebug default=go1.21\n// go 1.22\n";
        assert_eq!(go_directive(without), None);
    }

    #[test]
    fn go_versions_order_as_the_go_command_orders_them() {
        let ascending = [
            "1.9", "1.20", "1.21", "1.21rc1", "1.21rc2", "1.21.0", "1.21.3", "1.27.0", "2.0",
        ];
        for pair in ascending.windows(2) {
            assert_eq!(
                compare_go_versions(pair[0], pair[1]),
                std::cmp::Ordering::Less,
                "{pair:?}"
            );
        }
        assert_eq!(
            compare_go_versions("1.27.3", "1.27.3"),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn replaces_sees_both_spellings_and_ignores_comments() {
        let single = "module example.com/app\n\nreplace sdk.encore.dev/v2 => ../../sdk/go\n";
        let block = "module example.com/app\n\nreplace (\n\tsdk.encore.dev/v2 => ../../sdk/go\n)\n";
        let commented = "module example.com/app\n\n// replace sdk.encore.dev/v2 => /elsewhere\n";
        // `replacements` is a plausible module path segment, not the keyword.
        let prefixed = "module example.com/app\n\nreplacements sdk.encore.dev/v2\n";
        assert!(replaces(single, INFRA_SDK_MODULE));
        assert!(replaces(block, INFRA_SDK_MODULE));
        assert!(!replaces(commented, INFRA_SDK_MODULE));
        assert!(!replaces(prefixed, INFRA_SDK_MODULE));
    }

    #[test]
    fn local_replacements_are_directory_targets_only() {
        let contents = concat!(
            "module example.com/app\n\ngo 1.24\n\n",
            "replace example.com/lib => ../lib\n",
            "replace example.com/pinned v1.2.3 => ./vendor/pinned\n",
            "replace example.com/fork => github.com/me/fork v1.0.0\n",
            "replace (\n",
            "\texample.com/abs => /src/abs\n",
            "\t\"example.com/quoted\" => \"../quoted\"\n",
            ")\n",
            // Windows' spellings, which Go reads on every platform.
            "replace example.com/win => ..\\win\n",
            "replace example.com/here => .\\here\n",
            "replace example.com/drive => C:\\src\\drive\n",
            "replace example.com/rooted => \\src\\rooted\n",
            "// replace example.com/commented => ../commented\n",
        );
        assert_eq!(
            local_replacements(contents),
            vec![
                ("example.com/lib".to_string(), "../lib".to_string()),
                (
                    "example.com/pinned".to_string(),
                    "./vendor/pinned".to_string()
                ),
                ("example.com/abs".to_string(), "/src/abs".to_string()),
                ("example.com/quoted".to_string(), "../quoted".to_string()),
                ("example.com/win".to_string(), "..\\win".to_string()),
                ("example.com/here".to_string(), ".\\here".to_string()),
                (
                    "example.com/drive".to_string(),
                    "C:\\src\\drive".to_string()
                ),
                (
                    "example.com/rooted".to_string(),
                    "\\src\\rooted".to_string()
                ),
            ]
        );
    }

    #[test]
    fn work_uses_reads_both_forms() {
        let contents = "go 1.24\n\nuse ./app\n\nuse (\n\t../lib\n\t\"./tools\"\n)\n";
        assert_eq!(work_uses(contents), vec!["./app", "../lib", "./tools"]);
    }

    /// What `go work use` and `go mod edit -replace` write for a Windows
    /// directory with a space in it: `strconv.Quote`d, so one string with its
    /// backslashes escaped.
    const JANE: &str = r#""C:\\Users\\Jane Doe\\lib""#;

    #[test]
    fn a_quoted_windows_path_is_one_path_with_its_escapes_decoded() {
        let go_work = format!(
            concat!(
                "go 1.24\n\n",
                "use {jane} // added by go work use\n",
                "use (\n",
                "\t./app\n",
                "\t\"./a//b\" // `//` in a string is not a comment\n",
                ")\n\n",
                "replace example.com/lib => {jane}\n",
                "replace (\n",
                "\t\"example.com/pinned\" v1.2.3 => \"../Jane Doe/pinned\" // pinned\n",
                "\texample.com/fork v1.0.0 => github.com/me/fork v1.2.0\n",
                ")\n",
            ),
            jane = JANE,
        );
        let jane = r"C:\Users\Jane Doe\lib".to_string();
        assert_eq!(work_uses(&go_work), [&*jane, "./app", "./a//b"]);
        assert_eq!(
            local_replacements(&go_work),
            [
                ("example.com/lib".to_string(), jane),
                (
                    "example.com/pinned".to_string(),
                    "../Jane Doe/pinned".to_string()
                ),
            ]
        );
        assert!(replaces(&go_work, "example.com/pinned"));
        assert!(!replaces(&go_work, "example.com/Jane"));
    }

    #[test]
    fn a_raw_string_is_one_token_which_go_refuses_as_a_path() {
        // The lexer reads it whole, but `parseString` reserves every quote but
        // `"`: Go errors on the file ("unquoted string cannot contain quote").
        let line = "use `./Jane Doe/lib` // raw";
        assert_eq!(tokens(line), ["use", "`./Jane Doe/lib`"]);
        assert_eq!(work_uses(line), Vec::<String>::new());
        let replace = "replace example.com/lib => `../Jane Doe/lib`\n";
        assert!(local_replacements(replace).is_empty());
    }

    #[test]
    fn lines_split_into_tokens_as_the_modfile_lexer_splits_them() {
        assert_eq!(
            tokens("\texample.com/a v1.0.0 => ./a // indirect"),
            ["example.com/a", "v1.0.0", "=>", "./a"]
        );
        assert_eq!(tokens(r#"use "a \" b"//c"#), ["use", r#""a \" b""#]);
        assert_eq!(tokens(r#""a\\" b"#), [r#""a\\""#, "b"]);
        assert_eq!(tokens("require("), ["require", "("]);
        assert_eq!(tokens("x//y"), ["x"]);
        assert_eq!(tokens("  // only a comment"), Vec::<&str>::new());
    }

    #[test]
    fn values_decode_go_escapes_as_strconv_unquote_does() {
        assert_eq!(value("./a").as_deref(), Some("./a"));
        assert_eq!(value(r#""a\tb\"c\\d""#).as_deref(), Some("a\tb\"c\\d"));
        assert_eq!(
            value(r#""\x41\102\u00e9\U0001F600\xc3\xa9""#).as_deref(),
            Some("ABé😀é")
        );
        // Invalid in a Go string, or reserved where a bare token is expected.
        for refused in [
            r#""\q""#,
            r#""\'""#,
            r#""\x4""#,
            r#""\400""#,
            "\"a",
            "a\"b",
            "'a'",
        ] {
            assert_eq!(value(refused), None, "{refused}");
        }
    }

    #[test]
    fn the_work_directory_is_outside_the_checkout_and_stable_for_a_module() {
        // Stable so a second `encore run` of the same app reuses the go.sum the
        // first one tidied; outside the checkout so a build never writes into
        // what the author has open.
        let app = Path::new("/home/dev/src/myapp");
        assert_eq!(work_dir(app), work_dir(app));
        assert_ne!(work_dir(app), work_dir(Path::new("/home/dev/src/other")));
        assert!(!work_dir(app).starts_with(app), "{:?}", work_dir(app));
        // Named after the module, so a directory listing is readable.
        assert!(
            work_dir(app)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("myapp-"),
            "{:?}",
            work_dir(app)
        );
    }
}
