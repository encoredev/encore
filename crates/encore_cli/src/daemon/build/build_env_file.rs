//! The file `encore build --build-env` names: the environment variables a
//! deployer gives the build commands of the app's services and static
//! frontends, over what the app's `.env` files set (ADR 0010).
//!
//! ```toml
//! # Every service and static frontend.
//! [all]
//! API_URL = "https://api.example.com"
//! LOG_LEVEL = "info"
//!
//! # A component's own, over [all]: a service or static frontend named <name>.
//! [billing]
//! LOG_LEVEL = "debug"
//!
//! [web]
//! "spring.profiles.active" = "prod"
//! ```
//!
//! Each top-level table is `[all]` or names a service or static frontend,
//! which share one namespace; no component may be named `all` (parser ADR
//! 0017). A component's own value replaces `[all]`'s of the same name for it,
//! as the runtime config's env vars do (`encore_runtimecfg::env_vars`). A
//! key is a variable's name; a value is a string, plain text: the deployer has
//! resolved whatever secret it holds.
//!
//! The values may be secrets, so no error or warning holds one, nor any of
//! the file's text that could: a problem is said by its line and column and
//! the names involved. Nor is the `toml_edit` error displayed, which quotes
//! the line it is on.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use encore_runtimecfg::env_vars::{is_reserved, is_valid_name};
use toml_edit::{Item, Value};

/// The table giving every service and static frontend its values.
pub(super) const ALL: &str = "all";

/// A `--build-env` file's variables, by name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct BuildEnvFile {
    vars: BTreeMap<String, Scoped>,
    /// The names it gives that Encore sets itself
    /// (`encore_runtimecfg::env_vars::is_reserved`), left out as the parser
    /// leaves them out of what the `.env` files set.
    pub left_out: BTreeSet<String>,
}

/// One variable's values: for every service and frontend (`[all]`), and for
/// those with tables of their own.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Scoped {
    every: Option<String>,
    named: BTreeMap<String, String>,
}

/// Where in the file a problem is: 1-based, the column in characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Position {
    pub line: usize,
    pub column: usize,
}

impl Position {
    /// The position of the character at `index` (counted in characters) in
    /// `text`.
    fn of_char(text: &str, index: usize) -> Self {
        let mut position = Position { line: 1, column: 1 };
        for c in text.chars().take(index) {
            if c == '\n' {
                position.line += 1;
                position.column = 1;
            } else {
                position.column += 1;
            }
        }
        position
    }

    /// The position of the byte at `offset` in `text`.
    fn of_byte(text: &str, offset: usize) -> Self {
        let chars = text
            .char_indices()
            .take_while(|(at, _)| *at < offset)
            .count();
        Self::of_char(text, chars)
    }
}

/// `at` as an error's prefix, when there is one.
fn prefix(at: &Option<Position>) -> String {
    at.map(|at| format!("line {}, column {}: ", at.line, at.column))
        .unwrap_or_default()
}

/// Why a `--build-env` file can't be used. Never holds a value.
#[derive(Debug, thiserror::Error)]
pub(super) enum BuildEnvFileError {
    #[error("failed to read file: {0}")]
    Read(#[from] std::io::Error),
    #[error("file is not valid UTF-8")]
    NotUtf8,
    #[error("{}{why}", prefix(at))]
    Invalid { at: Option<Position>, why: String },
}

impl BuildEnvFile {
    /// Reads the file at `path`.
    pub(super) async fn read(path: &Path) -> Result<Self, BuildEnvFileError> {
        Self::parse(&tokio::fs::read(path).await?)
    }

    /// Parses a file's contents.
    pub(super) fn parse(contents: &[u8]) -> Result<Self, BuildEnvFileError> {
        let text = std::str::from_utf8(contents).map_err(|_| BuildEnvFileError::NotUtf8)?;
        let doc = toml_edit::ImDocument::parse(text).map_err(|e| {
            // The message says what was expected and names keys, but never
            // quotes the text; its span counts characters.
            let why = e
                .message()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("; ");
            BuildEnvFileError::Invalid {
                at: e.span().map(|span| Position::of_char(text, span.start)),
                why: format!("invalid TOML: {why}"),
            }
        })?;
        let invalid =
            |span: Option<std::ops::Range<usize>>, why: String| BuildEnvFileError::Invalid {
                at: span.map(|span| Position::of_byte(text, span.start)),
                why,
            };

        let mut file = Self::default();
        let root = doc.as_table();
        for (unit, item) in root.iter() {
            let key_span = root.get_key_value(unit).and_then(|(key, _)| key.span());
            let table = match item {
                Item::ArrayOfTables(_) => {
                    return Err(invalid(
                        key_span,
                        format!(
                            "[[{unit}]] is an array of tables; define its variables under [{unit}] instead"
                        ),
                    ));
                }
                item => match item.as_table_like() {
                    Some(table) => table,
                    None => {
                        return Err(invalid(
                            key_span,
                            format!(
                                "{unit:?} must be inside a table; place variables under [{ALL}] \
                                 (for all services and static frontends) or under [<name>]"
                            ),
                        ));
                    }
                },
            };
            for (name, item) in table.iter() {
                let span = table.get_key_value(name).and_then(|(key, _)| key.span());
                let value = match item {
                    Item::Value(Value::String(value)) => value.value(),
                    item if item.is_table_like() => {
                        return Err(invalid(
                            span,
                            format!(
                                "[{unit}] {name:?} cannot be a nested table; quote dotted variable \
                                 names like \"spring.profiles.active\" = \"...\""
                            ),
                        ));
                    }
                    item => {
                        return Err(invalid(
                            span,
                            format!(
                                "[{unit}] {name:?} must be a string, not {}; wrap its value in \
                                 quotes",
                                with_article(item.type_name())
                            ),
                        ));
                    }
                };
                if !is_valid_name(name) {
                    return Err(invalid(
                        span,
                        format!(
                            "[{unit}] {name:?} is not a valid variable name; use ASCII letters, \
                             digits, '_', and '.', starting with a letter or '_'"
                        ),
                    ));
                }
                if value.contains('\0') {
                    return Err(invalid(
                        span,
                        format!(
                            "[{unit}] {name:?} contains a NUL byte, which is not allowed in \
                             environment variables"
                        ),
                    ));
                }
                if is_reserved(name) {
                    file.left_out.insert(name.to_string());
                    continue;
                }
                let scoped = file.vars.entry(name.to_string()).or_default();
                if unit == ALL {
                    scoped.every = Some(value.to_string());
                } else {
                    scoped.named.insert(unit.to_string(), value.to_string());
                }
            }
        }
        Ok(file)
    }

    /// What it gives the build commands of the service or static frontend
    /// `unit`: the values of its own table, and of `[all]`'s, the ones its
    /// own has none of.
    pub(super) fn for_unit(&self, unit: &str) -> BTreeMap<String, String> {
        self.vars
            .iter()
            .filter_map(|(name, scoped)| {
                let value = scoped.named.get(unit).or(scoped.every.as_ref())?;
                Some((name.clone(), value.clone()))
            })
            .collect()
    }

    /// `dotenv`, what the app's `.env` files set for `unit`, with what this
    /// file gives it over it.
    pub(super) fn over(
        &self,
        unit: &str,
        mut dotenv: BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        dotenv.extend(self.for_unit(unit));
        dotenv
    }

    /// The names of its tables that `known` says the app has no service or
    /// static frontend of, sorted: a variable may be for a service a commit
    /// no longer has, so they are ignored.
    pub(super) fn unknown(&self, known: impl Fn(&str) -> bool) -> BTreeSet<&str> {
        self.vars
            .values()
            .flat_map(|scoped| scoped.named.keys())
            .map(String::as_str)
            .filter(|unit| !known(unit))
            .collect()
    }
}

/// `kind`, a TOML type's name, with its article.
fn with_article(kind: &str) -> String {
    match kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
        true => format!("an {kind}"),
        false => format!("a {kind}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Result<BuildEnvFile, String> {
        BuildEnvFile::parse(toml.as_bytes()).map_err(|e| e.to_string())
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_unit_gets_its_own_values_over_alls() {
        let file = parse(
            r#"
            # Every service and static frontend.
            [all]
            API_URL = "https://api"
            LOG = "info"

            [billing]
            STRIPE_KEY = "sk_1"

            [web]
            STRIPE_KEY = "sk_1"
            API_URL = "https://web-api"
            "spring.profiles.active" = "prod"
            "#,
        )
        .unwrap();
        assert_eq!(
            file.for_unit("billing"),
            map(&[
                ("API_URL", "https://api"),
                ("LOG", "info"),
                ("STRIPE_KEY", "sk_1")
            ])
        );
        assert_eq!(
            file.for_unit("web"),
            map(&[
                ("API_URL", "https://web-api"),
                ("LOG", "info"),
                ("STRIPE_KEY", "sk_1"),
                ("spring.profiles.active", "prod"),
            ])
        );
        assert_eq!(
            file.for_unit("users"),
            map(&[("API_URL", "https://api"), ("LOG", "info")])
        );
    }

    #[test]
    fn inline_and_dotted_tables_are_tables() {
        let file = parse(
            r#"
            all = { A = "every" }
            web.B = "web"
            "#,
        )
        .unwrap();
        assert_eq!(file.for_unit("web"), map(&[("A", "every"), ("B", "web")]));
    }

    #[test]
    fn its_values_go_over_the_dotenv_files() {
        let file = parse(
            r#"
            [all]
            A = "every"
            [users]
            B = "own"
            "#,
        )
        .unwrap();
        let dotenv = map(&[("A", "root"), ("B", "service"), ("C", "service")]);
        assert_eq!(
            file.over("users", dotenv.clone()),
            map(&[("A", "every"), ("B", "own"), ("C", "service")])
        );
        assert_eq!(
            file.over("billing", dotenv),
            map(&[("A", "every"), ("B", "service"), ("C", "service")])
        );
        // An empty file changes nothing.
        let empty = parse("").unwrap();
        assert_eq!(empty.over("users", map(&[("A", "x")])), map(&[("A", "x")]));
    }

    #[test]
    fn names_of_no_unit_are_ignored_and_listed() {
        let file = parse(
            r#"
            [users]
            A = "1"
            [gone]
            A = "1"
            [all]
            B = "2"
            "#,
        )
        .unwrap();
        assert_eq!(
            file.unknown(|unit| unit == "users"),
            BTreeSet::from(["gone"])
        );
        assert_eq!(file.for_unit("users"), map(&[("A", "1"), ("B", "2")]));
    }

    #[test]
    fn encores_own_names_are_left_out() {
        let file = parse(
            r#"
            [all]
            PORT = "1"
            PORTAL = "3"
            [users]
            ENCORE_RUNTIME_CONFIG = "2"
            "#,
        )
        .unwrap();
        assert_eq!(file.for_unit("users"), map(&[("PORTAL", "3")]));
        assert_eq!(
            file.left_out,
            BTreeSet::from(["ENCORE_RUNTIME_CONFIG".to_string(), "PORT".to_string()])
        );
    }

    #[test]
    fn a_bad_file_says_where_and_never_a_value() {
        let secret = "sk_live_secret";
        let cases = [
            // Not TOML: the parser's message, without the line it quotes.
            (
                format!("[all]\nA = \"{secret}"),
                "line 2, ",
                "invalid TOML: ",
            ),
            (
                format!("[all]\nA = {secret}\n"),
                "line 2, ",
                "invalid TOML: ",
            ),
            (
                format!("[all]\nA = \"{secret}\"\nA = \"{secret}\"\n"),
                "line 3, ",
                "invalid TOML: duplicate key `A`",
            ),
            (
                format!("A = \"{secret}\"\n"),
                "line 1, column 1: ",
                "\"A\" must be inside a table",
            ),
            (
                format!("[[web]]\nA = \"{secret}\"\n"),
                "line 1, column 3: ",
                "[[web]] is an array of tables",
            ),
            (
                format!("[web]\nspring.profiles.active = \"{secret}\"\n"),
                "line 2, column 1: ",
                "[web] \"spring\" cannot be a nested table",
            ),
            (
                format!("[web.sub]\nA = \"{secret}\"\n"),
                "line 1, column 6: ",
                "[web] \"sub\" cannot be a nested table",
            ),
            (
                "[all]\nPORT_OFFSET = 54321\n".to_string(),
                "line 2, column 1: ",
                "[all] \"PORT_OFFSET\" must be a string, not an integer",
            ),
            (
                format!("[all]\nA = [\"{secret}\"]\n"),
                "line 2, column 1: ",
                "[all] \"A\" must be a string, not an array",
            ),
            (
                "[all]\nA = true\n".to_string(),
                "line 2, column 1: ",
                "[all] \"A\" must be a string, not a boolean",
            ),
            (
                format!("[all]\n\"1A\" = \"{secret}\"\n"),
                "line 2, column 1: ",
                "[all] \"1A\" is not a valid variable name",
            ),
            (
                format!("[all]\nA = \"{secret}\\u0000\"\n"),
                "line 2, column 1: ",
                "[all] \"A\" contains a NUL byte",
            ),
        ];
        for (toml, at, why) in cases {
            let err = parse(&toml).unwrap_err();
            assert!(err.starts_with(at), "{toml}: {err}");
            assert!(err.contains(why), "{toml}: {err}");
            assert!(!err.contains(secret), "{toml}: {err}");
            assert!(!err.contains("54321"), "{toml}: {err}");
        }
        assert_eq!(
            BuildEnvFile::parse(b"[all]\nA = \"\xff\"\n")
                .unwrap_err()
                .to_string(),
            "file is not valid UTF-8"
        );
    }
}
