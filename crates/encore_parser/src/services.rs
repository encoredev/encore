//! Which services an app has, without paying for a whole parse.
//!
//! The salsa `queries::app_services` is the authority, but reaching it means
//! reading every source file, mirroring the Go and TypeScript workspaces and
//! resolving third-party imports. Every service is declared in an
//! `encore.service.json`, though, so reading those with
//! [`crate::service::parse_config`] — the function the salsa `service` query
//! wraps — is exact, and no source file is opened.
//!
//! [`service_names`] is exact or it is an error. A short list would read as
//! "the app has no such service" where it means "nothing could be read".

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::discover::app_walker;
use crate::{FileRole, file_role};

/// Why an app's services could not be established.
///
/// Never "this app has no services" — that is `Ok` of an empty set.
#[derive(Debug, thiserror::Error)]
pub enum ServicesError {
    /// A path that could not be read, which may hold a service.
    #[error("could not read {}: {reason}", path.display())]
    Unreadable { path: PathBuf, reason: String },

    /// A service config the parser rejects, so the name it declares is unknown.
    #[error("{}: {reason}", path.display())]
    Malformed { path: PathBuf, reason: String },
}

/// Every service the app rooted at `app_root` has: the ones its
/// `encore.service.json` files declare.
///
/// Walks with [`app_walker`], so the directories read are the ones a real parse
/// reads: `SKIP_DIRS` pruned, `.gitignore`/`.encoreignore` honored.
pub fn service_names(app_root: &Path) -> Result<BTreeSet<String>, ServicesError> {
    let mut found = BTreeSet::new();
    for result in app_walker(app_root).build() {
        let entry = result.map_err(|err| ServicesError::Unreadable {
            path: walk_error_path(&err).unwrap_or(app_root).to_path_buf(),
            // The io error's message; `ignore`'s repeats the path.
            reason: err
                .io_error()
                .map(std::string::ToString::to_string)
                .unwrap_or_else(|| err.to_string()),
        })?;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if file_role(path) != Some(FileRole::EncoreService) {
            continue;
        }
        let text = std::fs::read_to_string(path).map_err(|err| ServicesError::Unreadable {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
        let service =
            crate::service::parse_config(&text, &path.to_string_lossy()).map_err(|reason| {
                ServicesError::Malformed {
                    path: path.to_path_buf(),
                    reason,
                }
            })?;
        found.insert(service.name);
    }
    Ok(found)
}

/// The path a walk error is about, when it names one. `ignore` nests its errors:
/// a path inside a depth inside a soft-error collection.
fn walk_error_path(err: &ignore::Error) -> Option<&Path> {
    match err {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::Loop { child, .. } => Some(child),
        ignore::Error::WithLineNumber { err, .. } | ignore::Error::WithDepth { err, .. } => {
            walk_error_path(err)
        }
        ignore::Error::Partial(errs) => errs.iter().find_map(walk_error_path),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `contents` at `root/rel`, creating parent dirs.
    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// An app root with `services` as `(path, contents)`.
    fn app(services: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "encore.app.json", r#"{"id": "app"}"#);
        for (path, contents) in services {
            write(tmp.path(), path, contents);
        }
        tmp
    }

    /// A valid config for a service called `name`.
    fn declaring(name: &str) -> String {
        format!(r#"{{"name": "{name}", "lang": "go"}}"#)
    }

    /// The services of the app at `root`.
    fn services(root: &Path) -> Result<BTreeSet<String>, ServicesError> {
        service_names(root)
    }

    /// The names as a `Vec`, to compare against a literal.
    fn names(root: &Path) -> Vec<String> {
        services(root).unwrap().into_iter().collect()
    }

    /// A single-service app keeps its config next to `encore.app.json`.
    #[test]
    fn finds_a_service_declared_at_the_app_root() {
        let dir = app(&[("encore.service.json", &declaring("hello-world"))]);
        assert_eq!(names(dir.path()), vec!["hello-world"]);
    }

    #[test]
    fn finds_every_declared_service_at_any_depth() {
        let dir = app(&[
            ("users/encore.service.json", &declaring("users")),
            ("backend/billing/encore.service.json", &declaring("billing")),
        ]);
        assert_eq!(names(dir.path()), vec!["billing", "users"]);
    }

    /// The name comes from the config and need not match the directory: it is
    /// the name the runtime config gives the service.
    #[test]
    fn takes_the_name_from_the_config_not_the_directory() {
        let dir = app(&[("backend/svc/encore.service.json", &declaring("users"))]);
        assert_eq!(names(dir.path()), vec!["users"]);
    }

    #[test]
    fn an_app_with_no_services_has_none() {
        let dir = app(&[]);
        assert!(names(dir.path()).is_empty());
    }

    /// No source file is opened on this path.
    #[test]
    fn answers_from_configs_alone() {
        let dir = app(&[("users/encore.service.json", &declaring("users"))]);
        write(dir.path(), "go.mod", "this is not a go.mod at all {{{");
        write(dir.path(), "users/svc.go", "package  <<< not go >>>");
        assert_eq!(names(dir.path()), vec!["users"]);
    }

    /// A vendored copy of another Encore app is not this app's service.
    #[test]
    fn skips_the_directories_a_parse_skips() {
        let dir = app(&[("users/encore.service.json", &declaring("users"))]);
        let skipped = crate::discover::SKIP_DIRS
            .iter()
            .chain(crate::discover::ENVIRONMENT_DIRS);
        for skipped in skipped {
            write(
                dir.path(),
                &format!("{skipped}/vendored/encore.service.json"),
                &declaring("vendored"),
            );
        }
        assert_eq!(names(dir.path()), vec!["users"]);
    }

    /// What the app excludes from itself is excluded here.
    #[test]
    fn skips_ignored_directories() {
        let dir = app(&[("users/encore.service.json", &declaring("users"))]);
        write(dir.path(), ".gitignore", "generated/\n");
        write(
            dir.path(),
            "generated/copy/encore.service.json",
            &declaring("copy"),
        );
        assert_eq!(names(dir.path()), vec!["users"]);
    }

    /// Gitignore syntax has no parse errors to speak of: the walker reads this
    /// pattern as a literal, so only an unreadable directory stops the walk.
    #[test]
    fn a_malformed_ignore_pattern_is_not_a_problem() {
        let dir = app(&[("users/encore.service.json", &declaring("users"))]);
        write(dir.path(), ".gitignore", "[unclosed\n");
        assert_eq!(names(dir.path()), vec!["users"]);
    }

    /// A directory that cannot be listed may hold a service, so the walk has
    /// no answer to give.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_read_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = app(&[("users/encore.service.json", &declaring("users"))]);
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let err = services(dir.path()).unwrap_err();
        // Restored so the tempdir can be cleaned up.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        match err {
            ServicesError::Unreadable { ref path, .. } => assert_eq!(path, &locked),
            other => panic!("expected the unreadable directory to be reported, got {other:?}"),
        }
        assert!(err.to_string().contains("locked"), "{err}");
    }

    /// A config the parser rejects is not a shorter service list.
    #[test]
    fn a_config_the_parser_rejects_is_reported_as_such() {
        for contents in [
            "{ not json",
            "{}",
            r#"{"name": ""}"#,
            // Valid name, no `lang`.
            r#"{"name": "users"}"#,
        ] {
            let dir = app(&[("users/encore.service.json", contents)]);
            let err = services(dir.path()).unwrap_err();
            assert!(
                matches!(err, ServicesError::Malformed { .. }),
                "{contents:?}: {err:?}"
            );
            // The message names the file, since that is what has to be fixed.
            assert!(err.to_string().contains("encore.service.json"), "{err}");
        }
    }
}
