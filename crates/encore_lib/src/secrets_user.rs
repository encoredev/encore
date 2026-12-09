//! Reading `secrets.user.toml`, the user secrets: the developer's own secret
//! values, the way `<name>.user.config.<ext>` holds their own app config.
//!
//! An *override*, not the whole story: Encore Cloud supplies the values the team
//! shares — the ones `encore secret set --type local` writes — and this file
//! wins over them, per name within a scope. It lives at the app root and is normally
//! gitignored, the same way `.env.local` is. With no account, no network, or an
//! unlinked app it is the only source, which is why it must keep working alone.
//!
//! # Format
//!
//! `[shared]` for the app-wide secrets, shared and global alike, and a table
//! per service, named after it, for its own. No service is named `shared`
//! (parser ADR 0017). A secret name has one scope across the app, so a name is
//! in `[shared]` or in service tables, never both; several services may each
//! hold their own value of one name:
//!
//! ```toml
//! # The app's secrets (shared or global scope).
//! [shared]
//! SigningKey = "hunter2"
//!
//! # A service's own secrets (local scope), by the service's name.
//! [users]
//! APIKey = "users-key"
//!
//! [billing]
//! APIKey = "billing-key"
//! ```
//!
//! Every table is optional. Values are plain strings — this file is a
//! developer convenience, not a vault, so it deliberately has no indirection
//! (no env refs, no encodings); the infra config is where those belong.
//!
//! Nothing nests: a table within a table is refused rather than read, since a
//! file that silently lost its values would surface much later as missing
//! secrets. What is wrong with a file is said by its line and column and the
//! names involved, never with a value, nor with the line a TOML parser would
//! quote.
//!
//! # Test secrets
//!
//! `secrets.test.toml` ([`TEST_FILE`]), beside it and in the same format, holds
//! the values tests read: placeholders, committed with the app, so every
//! machine and CI see the same ones. Under test a value it holds wins over
//! everything else but the test user secrets; a secret it leaves out gets its
//! value as a run does (see [`load_test`]).
//!
//! `secrets.test.user.toml` ([`TEST_USER_FILE`]), the test user secrets, is to
//! `secrets.test.toml` what `secrets.user.toml` is to Encore Cloud's values: one
//! machine's own, gitignored, winning over the committed file. It is how a
//! developer gives the tests a real credential, as for a test against a real
//! external API, without it reaching the repository or anyone else's tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table, Value};

/// The file this module reads, relative to the app root.
pub const FILE: &str = "secrets.user.toml";

/// The test secrets, relative to the app root: committed, unlike [`FILE`].
pub const TEST_FILE: &str = "secrets.test.toml";

/// The test user secrets, relative to the app root: one machine's own values
/// for tests, over [`TEST_FILE`]'s, and gitignored like [`FILE`].
pub const TEST_USER_FILE: &str = "secrets.test.user.toml";

/// The table of the app-wide secrets; every other table is a service's.
pub const SHARED: &str = "shared";

/// User secret values, by namespace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserSecrets {
    /// App-wide secrets, by name: `[shared]`.
    pub shared: BTreeMap<String, String>,
    /// Service-scoped secrets, by service name then secret name: `[<service>]`.
    pub services: BTreeMap<String, BTreeMap<String, String>>,
}

impl UserSecrets {
    /// Whether the file supplied no values at all.
    pub fn is_empty(&self) -> bool {
        self.shared.is_empty() && self.services.values().all(BTreeMap::is_empty)
    }

    /// The value of `name`: a service's own when `service` is given, else the
    /// app-wide one.
    pub fn get(&self, service: Option<&str>, name: &str) -> Option<&String> {
        match service {
            Some(service) => self.services.get(service)?.get(name),
            None => self.shared.get(name),
        }
    }

    /// Layers this file over values that came from somewhere else.
    ///
    /// `base` is what Encore Cloud supplies, in the same shape: app-wide values,
    /// and each service's own. This file then wins name by name within each
    /// scope, which is what makes it an override rather than an alternative.
    ///
    /// The scopes never fall back to one another: a name has one scope, so an
    /// app-wide value is never one for a service's own secret, nor one service's
    /// value another's.
    pub fn over(mut self, base: UserSecrets) -> Self {
        let mut shared = base.shared;
        shared.extend(std::mem::take(&mut self.shared));
        self.shared = shared;
        let mut services = base.services;
        for (service, values) in std::mem::take(&mut self.services) {
            services.entry(service).or_default().extend(values);
        }
        self.services = services;
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// `problem` never holds a value: the file holds credentials.
    #[error("failed to parse {}: {problem}", path.display())]
    Parse { path: PathBuf, problem: String },
    #[error("failed to write {}: {source}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Reads `secrets.user.toml` from `app_root`.
///
/// An absent file is not an error — most apps have no user secrets — and
/// yields an empty set. A malformed one *is* an error: silently ignoring it
/// would surface later as a missing secret, a long way from the typo.
pub fn load(app_root: &Path) -> Result<UserSecrets, Error> {
    load_from(app_root.join(FILE))
}

/// Reads the values tests read in place of a run's from `app_root`:
/// `secrets.test.user.toml` over `secrets.test.toml`, both in the same format
/// as `secrets.user.toml`. As with that file, an absent one is empty and a
/// malformed one an error.
pub fn load_test(app_root: &Path) -> Result<UserSecrets, Error> {
    let committed = load_from(app_root.join(TEST_FILE))?;
    Ok(load_from(app_root.join(TEST_USER_FILE))?.over(committed))
}

fn load_from(path: PathBuf) -> Result<UserSecrets, Error> {
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(UserSecrets::default()),
        Err(source) => return Err(Error::Read { path, source }),
    };
    parse(&text).map_err(|problem| Error::Parse { path, problem })
}

/// Reads a file's `text`, or says what is wrong with it, by line and column
/// and without a value.
fn parse(text: &str) -> Result<UserSecrets, String> {
    let doc = toml_edit::ImDocument::parse(text).map_err(|e| {
        // The message says what was expected and names keys, but never quotes
        // the text, as the error's `Display` does; its span counts characters.
        let why = e
            .message()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        let at = e.span().map(|span| Position::of_char(text, span.start));
        format!("{}it is not TOML: {why}", prefix(at))
    })?;
    let invalid = |span: Option<std::ops::Range<usize>>, why: String| {
        let at = span.map(|span| Position::of_byte(text, span.start));
        format!("{}{why}", prefix(at))
    };

    let mut secrets = UserSecrets::default();
    let root = doc.as_table();
    for (table_name, item) in root.iter() {
        let key_span = root
            .get_key_value(table_name)
            .and_then(|(key, _)| key.span());
        let table = match item {
            Item::ArrayOfTables(_) => {
                return Err(invalid(
                    key_span,
                    format!("[[{table_name}]] is an array of tables: write [{table_name}]"),
                ));
            }
            item => match item.as_table_like() {
                Some(table) => table,
                None => {
                    return Err(invalid(
                        key_span,
                        format!(
                            "{table_name:?} is outside any table: put an app-wide secret under \
                             [{SHARED}], and a service's own under [<service>]"
                        ),
                    ));
                }
            },
        };
        let mut values = BTreeMap::new();
        for (name, item) in table.iter() {
            let span = table.get_key_value(name).and_then(|(key, _)| key.span());
            match item {
                Item::Value(Value::String(value)) => {
                    values.insert(name.to_string(), value.value().to_string());
                }
                item if item.is_table_like() => {
                    return Err(invalid(
                        span,
                        format!(
                            "[{table_name}] {name:?} is a table, and the secrets' tables don't \
                             nest: [{SHARED}] holds the app-wide secrets and [<service>] a \
                             service's own; a name with dots is written quoted"
                        ),
                    ));
                }
                item => {
                    return Err(invalid(
                        span,
                        format!(
                            "[{table_name}] {name:?} is {}, not a string: write its value in \
                             quotes",
                            with_article(item.type_name())
                        ),
                    ));
                }
            }
        }
        if table_name == SHARED {
            secrets.shared = values;
        } else {
            secrets.services.insert(table_name.to_string(), values);
        }
    }
    Ok(secrets)
}

/// Where in a file a problem is: 1-based, the column in characters.
#[derive(Debug, Clone, Copy)]
struct Position {
    line: usize,
    column: usize,
}

impl Position {
    /// The position of the character at `index` (counted in characters).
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

    /// The position of the byte at `offset`.
    fn of_byte(text: &str, offset: usize) -> Self {
        let chars = text
            .char_indices()
            .take_while(|(at, _)| *at < offset)
            .count();
        Self::of_char(text, chars)
    }
}

/// `at` as a problem's prefix, when there is one.
fn prefix(at: Option<Position>) -> String {
    at.map(|at| format!("line {}, column {}: ", at.line, at.column))
        .unwrap_or_default()
}

/// `kind`, a TOML type's name, with its article.
fn with_article(kind: &str) -> String {
    match kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
        true => format!("an {kind}"),
        false => format!("a {kind}"),
    }
}

/// Which of the file's two namespaces a value belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// `[shared]` — given to every service that reads the secret: a shared or
    /// global one.
    Shared,
    /// `[<name>]` — visible only to that service.
    Service(String),
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Scope::Shared => f.write_str("shared"),
            Scope::Service(name) => write!(f, "service {name}"),
        }
    }
}

/// An editable `secrets.user.toml`.
///
/// Backed by `toml_edit`, so an edit rewrites one value and leaves the rest of
/// the file — comments, ordering, spacing — exactly as the developer wrote it.
/// That matters more here than in most config files: this one is hand-maintained
/// and often annotated with where a value came from.
pub struct Editor {
    path: PathBuf,
    doc: DocumentMut,
}

impl Editor {
    /// Opens the file at `app_root`, starting from an empty document when there
    /// is none, so the first [`set`](Self::set) plus [`save`](Self::save)
    /// creates it.
    ///
    /// A file that does not parse as this schema is refused rather than edited:
    /// writing into a document we have misread risks discarding a value, and the
    /// developer would rather hear about the typo.
    pub fn open(app_root: &Path) -> Result<Self, Error> {
        let path = app_root.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(source) => return Err(Error::Read { path, source }),
        };

        // Parse twice on purpose: once to check the file means what this module
        // thinks it means, and once to get a document that can be edited in
        // place. Only the first knows the schema, so only it refuses a table
        // that nests.
        parse(&text).map_err(|problem| Error::Parse {
            path: path.clone(),
            problem,
        })?;
        let doc = text.parse::<DocumentMut>().map_err(|_| Error::Parse {
            path: path.clone(),
            problem: "it is not TOML".to_string(),
        })?;

        Ok(Self { path, doc })
    }

    /// Where this file is, for reporting what was edited.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sets `name` within `scope`, returning the value it replaced.
    pub fn set(&mut self, scope: &Scope, name: &str, value: &str) -> Option<String> {
        let table = self.table_mut(scope);
        let previous = table.get(name).and_then(Item::as_str).map(str::to_owned);
        table.insert(name, toml_edit::value(value));
        previous
    }

    /// Removes `name` from `scope`, returning the value it held.
    ///
    /// A service's `[<name>]` table left empty is removed too — an editor that
    /// accumulated empty sections would slowly turn the file into a list of
    /// services that once had a secret.
    pub fn unset(&mut self, scope: &Scope, name: &str) -> Option<String> {
        let removed = self
            .table_mut(scope)
            .remove(name)
            .and_then(|item| item.as_str().map(str::to_owned));

        if let Scope::Service(service) = scope
            && self
                .doc
                .get(service)
                .and_then(Item::as_table_like)
                .is_some_and(|table| table.is_empty())
        {
            self.doc.remove(service);
        }
        removed
    }

    /// Writes the document back, readable only by its owner.
    ///
    /// The mode is part of the *creation*, not applied afterwards: writing first
    /// and tightening second would leave the file world-readable for as long as
    /// that takes, and what it holds is plaintext credentials. It is then set
    /// again, because a file that already existed keeps its own mode — and a
    /// pre-existing world-readable one is worth tightening rather than
    /// preserving.
    pub fn save(&self) -> Result<(), Error> {
        use std::io::Write;

        let failed = |source| Error::Write {
            path: self.path.clone(),
            source,
        };

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path).map_err(failed)?;
        file.write_all(self.doc.to_string().as_bytes())
            .map_err(failed)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))
                .map_err(failed)?;
        }
        Ok(())
    }

    /// The table a scope's values live in, `[shared]` or `[<service>]`,
    /// created if absent.
    fn table_mut(&mut self, scope: &Scope) -> &mut dyn toml_edit::TableLike {
        let name = match scope {
            Scope::Shared => SHARED,
            Scope::Service(service) => service,
        };
        self.doc
            .entry(name)
            .or_insert(Item::Table(Table::new()))
            .as_table_like_mut()
            .expect("every top-level item was parsed as a table")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, contents: &str) {
        std::fs::write(dir.join(FILE), contents).unwrap();
    }

    /// Tests read `secrets.test.user.toml` over `secrets.test.toml`, per name
    /// within a scope; either may be absent.
    #[test]
    fn test_user_secrets_win_over_test_secrets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_test(dir.path()).unwrap().is_empty());

        std::fs::write(
            dir.path().join(TEST_FILE),
            "[shared]\nToken = \"placeholder\"\nOther = \"committed\"\n[billing]\nKey = \"placeholder\"\n",
        )
        .unwrap();
        let committed = load_test(dir.path()).unwrap();
        assert_eq!(committed.shared["Token"], "placeholder");

        std::fs::write(
            dir.path().join(TEST_USER_FILE),
            "[shared]\nToken = \"mine\"\n[billing]\nKey = \"real\"\n",
        )
        .unwrap();
        let tests = load_test(dir.path()).unwrap();
        assert_eq!(tests.shared["Token"], "mine");
        assert_eq!(tests.shared["Other"], "committed");
        assert_eq!(tests.services["billing"]["Key"], "real");

        std::fs::remove_file(dir.path().join(TEST_FILE)).unwrap();
        let alone = load_test(dir.path()).unwrap();
        assert_eq!(alone.shared["Token"], "mine");
        assert!(!alone.shared.contains_key("Other"));
    }

    /// A malformed `secrets.test.user.toml` is an error naming it, as a
    /// malformed `secrets.test.toml` is.
    #[test]
    fn malformed_test_user_secrets_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(TEST_USER_FILE), "[shared\n").unwrap();
        let err = load_test(dir.path()).unwrap_err().to_string();
        assert!(err.contains(TEST_USER_FILE), "{err}");
    }

    #[test]
    fn absent_file_is_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = load(dir.path()).expect("absent file must not be an error");
        assert!(secrets.is_empty());
    }

    #[test]
    fn reads_both_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            r#"
[shared]
SigningKey = "shared-value"

[users]
APIKey = "users-value"

[billing]
APIKey = "billing-value"
"#,
        );
        let secrets = load(dir.path()).unwrap();
        assert_eq!(secrets.shared["SigningKey"], "shared-value");
        assert_eq!(secrets.services["users"]["APIKey"], "users-value");
        // The same name in two services holds different values — the whole
        // point of the per-service namespace.
        assert_eq!(secrets.services["billing"]["APIKey"], "billing-value");
    }

    #[test]
    fn a_name_may_be_both_shared_and_service_scoped() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            r#"
[shared]
APIKey = "shared-value"

[users]
APIKey = "users-value"
"#,
        );
        let secrets = load(dir.path()).unwrap();
        assert_eq!(secrets.shared["APIKey"], "shared-value");
        assert_eq!(secrets.services["users"]["APIKey"], "users-value");
    }

    #[test]
    fn either_section_may_be_omitted() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\nOnlyShared = \"v\"\n");
        let secrets = load(dir.path()).unwrap();
        assert_eq!(secrets.shared["OnlyShared"], "v");
        assert!(secrets.services.is_empty());
    }

    #[test]
    fn a_secret_name_may_need_quoting() {
        // Secret names are env-var-ish but not constrained, so a name TOML would
        // otherwise read as a dotted key must survive quoting.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\n\"my.key\" = \"v\"\n");
        let secrets = load(dir.path()).unwrap();
        assert_eq!(secrets.shared["my.key"], "v");
    }

    #[test]
    fn malformed_toml_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared\nbroken");
        assert!(matches!(load(dir.path()), Err(Error::Parse { .. })));
    }

    #[test]
    fn a_nested_table_is_an_error() {
        // A typo'd section would otherwise look like "no secrets set" much
        // later, at the point of use.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[service.users]\nAPIKey = \"v\"\n");
        let err = load(dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("line 1, column 10: [service] \"users\" is a table"),
            "{err}"
        );
        // The editor refuses it too, rather than write beside it.
        assert!(matches!(Editor::open(dir.path()), Err(Error::Parse { .. })));
    }

    /// The file holds credentials: what is wrong with it is said by line and
    /// column, never with a value, as a TOML parser's message would quote it.
    #[test]
    fn a_bad_file_is_reported_without_its_values() {
        let secret = "hunter2-secret";
        for (text, want) in [
            (format!("[shared]\nA = \"{secret}"), "line 2, column "),
            (
                format!("[shared]\nA = {secret}\n"),
                "line 2, column 5: it is not TOML",
            ),
            (
                format!("A = \"{secret}\"\n"),
                "line 1, column 1: \"A\" is outside any table",
            ),
            (
                format!("[[users]]\nA = \"{secret}\"\n"),
                "line 1, column 3: [[users]] is an array of tables",
            ),
            (
                "[shared]\nPort = 808080\n".to_string(),
                "line 2, column 1: [shared] \"Port\" is an integer, not a string",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &text);
            let err = load(dir.path()).unwrap_err().to_string();
            assert!(err.contains(want), "{text}: {err}");
            assert!(
                !err.contains(secret) && !err.contains("808080"),
                "{text}: {err}"
            );
        }
    }

    /// A table for a service the app does not have is read like any other:
    /// nothing asks for its values.
    #[test]
    fn a_table_of_any_other_name_is_a_services_own() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[gone]\nA = \"v\"\n");
        assert_eq!(load(dir.path()).unwrap().services["gone"]["A"], "v");
    }

    #[test]
    fn a_non_string_value_is_an_error() {
        // Secrets are strings; a bare number is almost certainly a forgotten
        // pair of quotes rather than an intended integer.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\nPort = 8080\n");
        assert!(matches!(load(dir.path()), Err(Error::Parse { .. })));
    }

    /// Reads back what an `Editor` wrote, which is the property that actually
    /// matters: every write here is read by [`load`].
    fn edited(dir: &Path, edit: impl FnOnce(&mut Editor)) -> UserSecrets {
        let mut editor = Editor::open(dir).unwrap();
        edit(&mut editor);
        editor.save().unwrap();
        load(dir).unwrap()
    }

    #[test]
    fn creates_the_file_on_the_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = edited(dir.path(), |e| {
            e.set(&Scope::Shared, "SigningKey", "hunter2");
        });
        assert_eq!(secrets.shared["SigningKey"], "hunter2");
    }

    #[test]
    fn writes_a_service_scoped_value_under_its_own_section() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = edited(dir.path(), |e| {
            e.set(&Scope::Service("users".into()), "APIKey", "users-key");
        });
        assert_eq!(secrets.services["users"]["APIKey"], "users-key");

        // The service's table is named after it alone.
        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert_eq!(text, "[users]\nAPIKey = \"users-key\"\n");
    }

    #[test]
    fn replacing_a_value_reports_what_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\nSigningKey = \"old\"\n");
        let mut editor = Editor::open(dir.path()).unwrap();
        assert_eq!(
            editor.set(&Scope::Shared, "SigningKey", "new"),
            Some("old".to_owned())
        );
        assert_eq!(editor.set(&Scope::Shared, "Fresh", "v"), None);
    }

    #[test]
    fn an_edit_keeps_the_comments_and_the_untouched_values() {
        // The whole reason for editing the document rather than re-serializing
        // it: this file is hand-maintained and often annotated.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "# from 1Password\n[shared]\nSigningKey = \"old\"\nOther = \"keep\"\n",
        );
        edited(dir.path(), |e| {
            e.set(&Scope::Shared, "SigningKey", "new");
        });

        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(text.contains("# from 1Password"), "got:\n{text}");
        assert!(text.contains("Other = \"keep\""), "got:\n{text}");
        assert!(text.contains("SigningKey = \"new\""), "got:\n{text}");
    }

    #[test]
    fn unset_removes_only_the_named_value() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\nGone = \"v\"\nKept = \"w\"\n");
        let secrets = edited(dir.path(), |e| {
            assert_eq!(e.unset(&Scope::Shared, "Gone"), Some("v".to_owned()));
        });
        assert!(!secrets.shared.contains_key("Gone"));
        assert_eq!(secrets.shared["Kept"], "w");
    }

    #[test]
    fn unsetting_an_absent_value_reports_nothing_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut editor = Editor::open(dir.path()).unwrap();
        assert_eq!(editor.unset(&Scope::Shared, "Missing"), None);
        assert_eq!(
            editor.unset(&Scope::Service("users".into()), "Missing"),
            None
        );
    }

    #[test]
    fn unset_takes_an_emptied_service_section_with_it() {
        // Otherwise the file slowly becomes a list of services that once had a
        // secret.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "[users]\nOnly = \"v\"\n\n[billing]\nKept = \"w\"\n",
        );
        edited(dir.path(), |e| {
            e.unset(&Scope::Service("users".into()), "Only");
        });

        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("[users]"), "got:\n{text}");
        assert!(text.contains("[billing]"), "got:\n{text}");
    }

    #[test]
    fn emptying_the_last_service_leaves_no_table() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[users]\nOnly = \"v\"\n");
        let secrets = edited(dir.path(), |e| {
            e.unset(&Scope::Service("users".into()), "Only");
        });
        assert!(secrets.is_empty());
        let text = std::fs::read_to_string(dir.path().join(FILE)).unwrap();
        assert!(!text.contains("users"), "got:\n{text}");
    }

    #[test]
    fn refuses_to_edit_a_file_it_cannot_read_correctly() {
        // Editing a document we have misread risks dropping a value, and the
        // developer would rather hear about the mistyped section.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[service.users]\nAPIKey = \"v\"\n");
        assert!(matches!(Editor::open(dir.path()), Err(Error::Parse { .. })));
    }

    #[test]
    fn a_written_name_that_needs_quoting_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = edited(dir.path(), |e| {
            e.set(&Scope::Shared, "my.key", "v");
        });
        assert_eq!(secrets.shared["my.key"], "v");
    }

    #[test]
    fn a_value_with_awkward_characters_round_trips() {
        // Secret values are arbitrary bytes-as-text: PEM keys carry newlines,
        // passwords carry quotes and backslashes.
        let dir = tempfile::tempdir().unwrap();
        let value = "-----BEGIN KEY-----\nline\"two\\three\n-----END KEY-----";
        let secrets = edited(dir.path(), |e| {
            e.set(&Scope::Shared, "Pem", value);
        });
        assert_eq!(secrets.shared["Pem"], value);
    }

    /// App-wide values from Encore Cloud.
    fn base(values: &[(&str, &str)]) -> UserSecrets {
        UserSecrets {
            shared: values
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            services: BTreeMap::new(),
        }
    }

    /// Values from Encore Cloud for `service`'s own secrets.
    fn base_for(service: &str, values: &[(&str, &str)]) -> UserSecrets {
        UserSecrets {
            shared: BTreeMap::new(),
            services: BTreeMap::from([(service.to_owned(), base(values).shared)]),
        }
    }

    #[test]
    fn a_platform_value_is_used_when_the_file_has_none() {
        let merged = UserSecrets::default().over(base(&[("SigningKey", "from-cloud")]));
        assert_eq!(merged.shared["SigningKey"], "from-cloud");
    }

    /// The whole point of the file: what is in it wins.
    #[test]
    fn the_file_overrides_a_platform_value() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\nSigningKey = \"mine\"\n");
        let merged = load(dir.path())
            .unwrap()
            .over(base(&[("SigningKey", "from-cloud")]));
        assert_eq!(merged.shared["SigningKey"], "mine");
    }

    #[test]
    fn values_from_both_sources_coexist() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[shared]\nMine = \"m\"\n");
        let merged = load(dir.path()).unwrap().over(base(&[("Theirs", "t")]));
        assert_eq!(merged.shared["Mine"], "m");
        assert_eq!(merged.shared["Theirs"], "t");
    }

    /// An app-wide value from Encore Cloud must not appear in a service's
    /// namespace, where it would satisfy a declaration nobody scoped to that
    /// service.
    #[test]
    fn a_platform_value_does_not_reach_a_service_namespace() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[users]\nAPIKey = \"svc\"\n");
        let merged = load(dir.path()).unwrap().over(base(&[("Shared", "s")]));
        assert_eq!(merged.shared["Shared"], "s");
        assert_eq!(merged.services["users"]["APIKey"], "svc");
        assert!(!merged.services["users"].contains_key("Shared"));
    }

    /// A service-scoped entry of the same name is untouched by a platform value,
    /// because the two namespaces do not fall back to one another.
    #[test]
    fn a_service_entry_is_not_shadowed_by_a_platform_value() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[users]\nAPIKey = \"svc\"\n");
        let merged = load(dir.path()).unwrap().over(base(&[("APIKey", "cloud")]));
        assert_eq!(merged.services["users"]["APIKey"], "svc");
        assert_eq!(merged.shared["APIKey"], "cloud");
    }

    /// A service's own value from Encore Cloud is that service's, and the file's
    /// entry for the service wins over it.
    #[test]
    fn a_platform_value_for_a_service_is_that_service_alone() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "[users]\nAPIKey = \"mine\"\n");
        let merged = load(dir.path())
            .unwrap()
            .over(base_for(
                "users",
                &[("APIKey", "users-cloud"), ("Token", "t")],
            ))
            .over(base_for("billing", &[("APIKey", "billing-cloud")]));
        assert_eq!(merged.get(Some("users"), "APIKey").unwrap(), "mine");
        assert_eq!(merged.get(Some("users"), "Token").unwrap(), "t");
        assert_eq!(
            merged.get(Some("billing"), "APIKey").unwrap(),
            "billing-cloud"
        );
        assert_eq!(merged.get(None, "APIKey"), None);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_file_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        // Pre-existing and world-readable: saving tightens it rather than
        // preserving it, because the file holds plaintext credentials.
        write(dir.path(), "[shared]\nA = \"v\"\n");
        std::fs::set_permissions(
            dir.path().join(FILE),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        edited(dir.path(), |e| {
            e.set(&Scope::Shared, "B", "w");
        });

        let mode = std::fs::metadata(dir.path().join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "got {:o}", mode & 0o777);
    }
}
