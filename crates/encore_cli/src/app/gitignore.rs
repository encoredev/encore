//! The ignore rules Encore owns, and adding them without disturbing anyone
//! else's.
//!
//! `encore app init` runs in a directory somebody already keeps their code in,
//! so this appends and never rewrites: existing content is preserved byte for
//! byte, and an entry already present is left alone rather than repeated.

use std::io::{Read, Write};
use std::path::Path;

use encore_lib::secrets_user;

/// The entries Encore adds.
///
/// Everything here is generated or private — nothing a language or a template
/// owns. `node_modules/` and a Go binary's name are the template's business, not
/// this list's.
///
/// A negated entry follows the rule it re-includes from: it only works after
/// that rule, and [`missing`] keeps them in that order.
pub const ENTRIES: &[&str] = &[
    // The daemon's per-app state: local cluster data, build caches, sockets.
    // Its contents rather than the directory, so Git still looks inside and
    // `migration/`, the record of `encore migrate`, can be committed.
    "/.encore/*",
    "!/.encore/migration/",
    // Where `encore build dist` lands by default.
    "/dist",
    // User secrets. The one entry here whose absence actually costs
    // something, since committing it leaks credentials — and the one that no
    // fixture in this repo currently has.
    secrets_user::FILE,
    // The same for tests: one machine's own secret values for its tests, such
    // as a real credential for a test against a real API.
    secrets_user::TEST_USER_FILE,
    // A developer's own config values, over the app's in `encore run`: a
    // `<name>.user.config.toml` beside each config's file.
    encore_appconfig::files::USER_GITIGNORE,
];

/// The name of the file, relative to the directory it governs.
pub const FILE: &str = ".gitignore";

/// Which of `entries` `existing` does not already address.
///
/// "Address" is deliberately broader than "contain": the opposite rule is a
/// considered decision, and appending ours after it would silently reverse
/// that — later rules win in gitignore. So `!/dist` addresses `/dist`, and
/// `/.encore/migration/` addresses `!/.encore/migration/`.
///
/// A negated entry present already is repeated when the rule before it in
/// `entries` is appended, since it only works after that rule.
///
/// Matching is on exact trimmed lines. Recognizing that `dist/` and `/dist`
/// overlap would mean implementing gitignore's pattern semantics, and guessing
/// wrong in that direction means failing to ignore something that matters.
fn missing<'a>(existing: &str, entries: &[&'a str]) -> Vec<&'a str> {
    let present: Vec<&str> = rules(existing).collect();
    let has = |rule: &str| present.contains(&rule);

    let mut missing = Vec::new();
    for (i, &entry) in entries.iter().enumerate() {
        let addressed = match entry.strip_prefix('!') {
            Some(positive) => {
                let base_appended = i
                    .checked_sub(1)
                    .is_some_and(|before| missing.contains(&entries[before]));
                has(positive) || (has(entry) && !base_appended)
            }
            None => has(entry) || has(&format!("!{entry}")),
        };
        if !addressed {
            missing.push(entry);
        }
    }
    missing
}

/// The rules in a `.gitignore`'s text: trimmed lines, without blanks and
/// comments.
fn rules(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// The rule in `dir`'s `.gitignore` that ignores `.encore/` as a whole, if
/// there is one. Git does not look inside an ignored directory, so behind it
/// the record of `encore migrate` stays ignored whatever comes after.
pub fn rule_hiding_migration_record(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
    directory_rule(&text).map(str::to_string)
}

fn directory_rule(text: &str) -> Option<&str> {
    rules(text).find(|rule| {
        let pattern = rule.strip_suffix('/').unwrap_or(rule);
        let pattern = pattern
            .strip_prefix("**/")
            .or_else(|| pattern.strip_prefix('/'))
            .unwrap_or(pattern);
        pattern == ".encore"
    })
}

/// The text to write, given what is already in the file.
///
/// Returns `None` when there is nothing to add, so the caller can leave the
/// file's mtime alone rather than rewriting identical bytes.
fn merge(existing: &str, entries: &[&str]) -> Option<String> {
    let missing = missing(existing, entries);
    if missing.is_empty() {
        return None;
    }

    let mut out = existing.to_string();
    if !out.is_empty() {
        // Someone else's last line may have no newline of its own, and a
        // blank line keeps our block from reading as part of theirs.
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    // Says where the block came from, which is worth a line in a file the
    // author did not write this part of.
    out.push_str("# Encore\n");
    for entry in missing {
        out.push_str(entry);
        out.push('\n');
    }
    Some(out)
}

/// Ensures `dir`'s `.gitignore` addresses every entry in [`ENTRIES`], creating
/// the file if it is absent.
///
/// Returns the entries it added, empty when the file already covered them all.
pub fn ensure(dir: &Path) -> std::io::Result<Vec<&'static str>> {
    ensure_entries(dir, ENTRIES)
}

/// As [`ensure`], but for a chosen subset of [`ENTRIES`].
pub fn ensure_entries(dir: &Path, entries: &[&'static str]) -> std::io::Result<Vec<&'static str>> {
    let path = dir.join(FILE);
    super::reject_symlink(&path)?;
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut existing = String::new();
    match options.read(true).open(&path) {
        Ok(mut file) => {
            file.read_to_string(&mut existing)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let added = missing(&existing, entries);
    if let Some(text) = merge(&existing, entries) {
        options
            .read(false)
            .append(true)
            .create(true)
            .open(&path)?
            .write_all(&text.as_bytes()[existing.len()..])?;
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_file_gets_every_entry() {
        let text = merge("", ENTRIES).unwrap();
        assert_eq!(
            text,
            "# Encore\n/.encore/*\n!/.encore/migration/\n/dist\nsecrets.user.toml\nsecrets.test.user.toml\n*.user.config.*\n",
            "got {text:?}"
        );
    }

    #[test]
    fn an_existing_file_is_preserved_byte_for_byte() {
        let existing = "node_modules/\n/dist\n";
        let text = merge(existing, ENTRIES).unwrap();

        assert!(text.starts_with(existing), "got {text:?}");
        // `/dist` was already there, so it is not repeated.
        assert_eq!(text.matches("/dist").count(), 1, "got {text:?}");
        assert!(text.contains("/.encore/*"), "got {text:?}");
    }

    #[test]
    fn a_file_with_no_trailing_newline_is_not_joined_onto() {
        let text = merge("node_modules/", ENTRIES).unwrap();
        assert!(
            text.starts_with("node_modules/\n\n# Encore\n"),
            "got {text:?}"
        );
    }

    #[test]
    fn nothing_to_add_is_no_write_at_all() {
        let existing = "/.encore/*\n!/.encore/migration/\n/dist\nsecrets.user.toml\nsecrets.test.user.toml\n*.user.config.*\n";
        assert_eq!(merge(existing, ENTRIES), None);
    }

    #[test]
    fn a_negated_entry_is_left_negated() {
        // `!/dist` says "do track dist". Appending `/dist` after it would undo
        // that, because the later rule wins.
        let existing = "/.encore/*\n!/.encore/migration/\n!/dist\nsecrets.user.toml\nsecrets.test.user.toml\n*.user.config.*\n";
        assert_eq!(
            merge(existing, ENTRIES),
            None,
            "a negation must not be overridden"
        );
    }

    #[test]
    fn a_reinclude_is_repeated_after_the_rule_it_follows() {
        // `!/.encore/migration/` before `/.encore/*` is undone by it, so the
        // pair is appended whole.
        let missing = missing("!/.encore/migration/\n", ENTRIES);
        assert_eq!(missing[..2], ["/.encore/*", "!/.encore/migration/"]);
    }

    #[test]
    fn a_reinclude_already_after_its_rule_is_not_repeated() {
        let missing = missing("/.encore/*\n!/.encore/migration/\n", ENTRIES);
        assert!(
            !missing.iter().any(|e| e.contains(".encore")),
            "got {missing:?}"
        );
    }

    #[test]
    fn ignoring_the_migration_record_is_left_alone() {
        // Someone chose not to commit the record; re-including it after that
        // line would reverse the choice.
        let missing = missing("/.encore/migration/\n", ENTRIES);
        assert!(missing.contains(&"/.encore/*"), "got {missing:?}");
        assert!(
            !missing.contains(&"!/.encore/migration/"),
            "got {missing:?}"
        );
    }

    #[test]
    fn a_rule_ignoring_all_of_encore_is_found() {
        for rule in [".encore", ".encore/", "/.encore", "/.encore/", "**/.encore"] {
            assert_eq!(directory_rule(&format!("dist\n  {rule}\n")), Some(rule));
        }
        for text in [
            "/.encore/*\n",
            "/.encore/cache\n",
            "# /.encore\n",
            ".encores\n",
        ] {
            assert_eq!(directory_rule(text), None, "{text:?}");
        }
        assert_eq!(directory_rule(&merge("", ENTRIES).unwrap()), None);
    }

    #[test]
    fn comments_and_blank_lines_do_not_count_as_entries() {
        let existing = "# /dist is handled elsewhere\n\n";
        let missing = missing(existing, ENTRIES);
        assert!(missing.contains(&"/dist"), "got {missing:?}");
    }

    #[test]
    fn indented_entries_still_count() {
        let existing = "  /dist  \n";
        assert!(!missing(existing, ENTRIES).contains(&"/dist"));
    }

    #[test]
    fn running_twice_changes_nothing_the_second_time() {
        let tmp = tempfile::tempdir().unwrap();

        let first = ensure(tmp.path()).unwrap();
        assert_eq!(first, ENTRIES);
        let after_first = std::fs::read_to_string(tmp.path().join(FILE)).unwrap();

        let second = ensure(tmp.path()).unwrap();
        assert!(second.is_empty(), "got {second:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(FILE)).unwrap(),
            after_first
        );
    }

    #[test]
    fn the_secrets_file_is_named_from_its_own_module() {
        // Not spelled out here, so renaming the file cannot leave this list
        // ignoring a name nothing writes any more.
        assert!(ENTRIES.contains(&secrets_user::FILE));
        assert!(ENTRIES.contains(&secrets_user::TEST_USER_FILE));
    }

    #[test]
    fn user_config_overrides_are_ignored_wherever_they_are() {
        assert!(ENTRIES.contains(&encore_appconfig::files::USER_GITIGNORE));
        // An unanchored pattern, so it covers every service's directory.
        assert!(!encore_appconfig::files::USER_GITIGNORE.contains('/'));
    }
}
