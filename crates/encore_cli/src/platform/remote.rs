//! The `encore` git remote — what `git push encore` pushes to.
//!
//! The remote exists for exactly one purpose: deploying by push. So it is added
//! only when pushing is both possible and the way the app deploys, never as a
//! matter of course. Deciding *whether* to add it is [`super`]'s job; this
//! module knows how, and what to do about whatever is already there.
//!
//! The remote is **derived state**, not a second place the app id is kept: its
//! URL is the scheme plus the id in `encore.app.json`. That is what makes a mismatch
//! something to repair rather than a configuration to respect — a manifest
//! naming one app while `git push encore` deploys to another is the worst of the
//! available states.
//!
//! Note that pushing needs the `git-remote-encore` helper on `PATH`. Writing
//! the remote is correct without it, but `git push encore` reports
//! `git: 'remote-encore' is not a git command` when git cannot find it, which
//! is why [`super::link`] checks before advising a push.

use std::path::Path;

use crate::git::{self, GitError};
use crate::report::Hint;

/// The remote's name.
///
/// Fixed, not configurable. There is only ever one, because the URL is derived
/// from the manifest — so `git push encore` is correct advice in every app
/// rather than something to look up. Anyone who wants a different name has
/// `git remote rename`. The Go CLI made this overridable at build time; only the
/// scheme actually needs to be, and that is [`SCHEME_ENV`].
pub const NAME: &str = "encore";

/// The name a GitHub remote goes by.
///
/// Fixed like [`NAME`], and for a weaker reason: this is git's own convention
/// rather than anything Encore decides. It is named here so the one place that
/// *reads* it agrees with the one place that suggests creating it — and reading
/// is all this CLI does with it, because a remote Encore did not write is not
/// Encore's to change.
pub const ORIGIN: &str = "origin";

/// The scheme a remote URL uses in production.
const DEFAULT_SCHEME: &str = "encore";

/// Points the remote at a locally hosted platform instead of `git.encore.dev`.
///
/// The Go CLI does this with `-ldflags`, which means a separate build. A runtime
/// variable matches how `ENCORE_PLATFORM_API_URL` already redirects the rest of
/// the CLI, so one environment redirects both.
const SCHEME_ENV: &str = "ENCORE_GIT_REMOTE_SCHEME";

/// The schemes that mean "Encore wrote this remote".
///
/// Both, regardless of which one is configured: a developer who has pointed a
/// checkout at a local platform and back should not find the remote from the
/// other run treated as a stranger's.
const OURS: &[&str] = &["encore", "encorelocal"];

/// The scheme to write, honoring [`SCHEME_ENV`].
///
/// Kept apart from the functions that use it so they take the scheme as an
/// argument: the environment is process-global, and a test that set it would
/// reach into every other test running beside it.
pub fn scheme() -> String {
    match std::env::var(SCHEME_ENV) {
        Ok(value) if is_scheme(&value) => value,
        Ok(value) if !value.is_empty() => {
            tracing::warn!(
                value = %value,
                "{SCHEME_ENV} is not a usable URL scheme; using {DEFAULT_SCHEME}"
            );
            DEFAULT_SCHEME.to_owned()
        }
        _ => DEFAULT_SCHEME.to_owned(),
    }
}

/// Whether `value` is something that can precede `://` in a URL.
///
/// Checked because the value goes straight into a URL: a scheme containing `/`
/// or `:` would build a remote pointing somewhere else entirely.
fn is_scheme(value: &str) -> bool {
    !value.is_empty()
        && value.starts_with(|c: char| c.is_ascii_alphabetic())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
}

/// The remote URL for `app_id`.
pub fn url(scheme: &str, app_id: &str) -> String {
    format!("{scheme}://{app_id}")
}

/// The app an Encore remote URL names, if it is one.
fn app_id_in(url: &str) -> Option<&str> {
    OURS.iter()
        .find_map(|scheme| url.strip_prefix(&format!("{scheme}://")))
}

/// The host and `owner/name` a git URL points at.
///
/// Enough of a parser for the question being asked — *is this the repository the
/// app deploys from?* — and no more. The two spellings of the same GitHub
/// repository have to compare equal:
///
/// ```text
/// git@github.com:fredr/shop.git       -> ("github.com", "fredr", "shop")
/// https://github.com/fredr/shop       -> ("github.com", "fredr", "shop")
/// ```
///
/// The host is part of the answer, not decoration: `fredr/shop` on gitlab.com is
/// not `fredr/shop` on github.com, and comparing only the path would call them
/// the same repository.
pub fn repo_in(url: &str) -> Option<(String, String, String)> {
    let rest = match url.split_once("://") {
        // A real URL: `scheme://[user@]host/owner/repo`.
        Some((_, rest)) => rest,
        // The scp-like form git accepts, `[user@]host:owner/repo`, which is not
        // a URL at all — the separator is a colon and there is no scheme.
        None => url,
    };

    let rest = rest.rsplit_once('@').map_or(rest, |(_, after)| after);
    let (host, path) = rest.split_once([':', '/'])?;

    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;

    // Exactly two segments. A deeper path is some other kind of URL, and a
    // shorter one names no repository.
    if host.is_empty() || owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some((host.to_owned(), owner.to_owned(), name.to_owned()))
}

/// The `encore` remote as the repository currently has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Existing {
    /// No remote by that name.
    Absent,
    /// An Encore URL. `app_id` is what it names, which may not be this app.
    Encore { app_id: String, url: String },
    /// A remote called `encore` that Encore did not write. Someone else's, and
    /// the one case where this module stops rather than assuming.
    Foreign { url: String },
}

/// Reads the `encore` remote of the repository rooted at `repo_root`.
pub fn existing(repo_root: &Path) -> Result<Existing, GitError> {
    let Some((_, url)) = git::remotes(repo_root)?
        .into_iter()
        .find(|(name, _)| name == NAME)
    else {
        return Ok(Existing::Absent);
    };

    Ok(match app_id_in(&url) {
        Some(app_id) => Existing::Encore {
            app_id: app_id.to_owned(),
            url,
        },
        None => Existing::Foreign { url },
    })
}

/// What [`ensure`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ensured {
    /// There was none, and now there is.
    Added { url: String },
    /// There was one naming something else, and now it names this app.
    Repointed { from: String, to: String },
    /// It was already right, so nothing happened.
    Unchanged { url: String },
}

/// Why the remote could not be written.
#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    #[error("a git remote named {NAME} already points to {url}")]
    Foreign { url: String },

    #[error(transparent)]
    Git(#[from] GitError),
}

impl Hint for RemoteError {
    fn hint(&self) -> Option<&str> {
        match self {
            RemoteError::Foreign { .. } => Some(concat!(
                "this remote was not created by Encore and will not be modified; ",
                "rename it with `git remote rename encore <other-name>` and try again"
            )),
            RemoteError::Git(_) => None,
        }
    }
}

/// Points the `encore` remote of `repo_root` at `app_id`.
///
/// `repo_root` must be the **repository** root, not the app root: git remotes
/// are per-repository, and an app in a subdirectory is expressed to the platform
/// as its `AppRootDir` instead. Pushing the whole repository is then correct,
/// and the platform knows which subdirectory to look in.
///
/// A remote naming a *different* app is repointed rather than refused. The URL
/// is the app id, so whatever authorised changing the manifest authorised this
/// in the same breath — and changing one without the other is the state worth
/// avoiding. A remote that is not Encore's is a different matter and stops here.
pub fn ensure(repo_root: &Path, app_id: &str, scheme: &str) -> Result<Ensured, RemoteError> {
    let want = url(scheme, app_id);

    match existing(repo_root)? {
        Existing::Absent => {
            git::run(repo_root, &["remote", "add", NAME, &want])?;
            Ok(Ensured::Added { url: want })
        }
        // Compared by URL rather than by app id, so a scheme change counts as
        // something to fix: `encorelocal://shop` is not `encore://shop`.
        Existing::Encore { url: have, .. } if have == want => Ok(Ensured::Unchanged { url: have }),
        Existing::Encore { url: have, .. } => {
            git::run(repo_root, &["remote", "set-url", NAME, &want])?;
            Ok(Ensured::Repointed {
                from: have,
                to: want,
            })
        }
        Existing::Foreign { url } => Err(RemoteError::Foreign { url }),
    }
}

/// What [`remove`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// There was none.
    Absent,
    /// Ours, and now gone.
    Removed { url: String },
    /// Someone else's, so left exactly as it was.
    NotOurs { url: String },
}

/// Removes the `encore` remote from `repo_root`, if it is Encore's to remove.
///
/// For the app that has moved to deploying through GitHub: the remote exists
/// exactly when the app deploys by push, so once it does not, the remote should
/// not be there. Safe to delete because the URL is `encore://`, which means the
/// CLI wrote it.
///
/// Note the asymmetry with [`ensure`], which *errors* on a foreign remote where
/// this reports and moves on. Overwriting someone's configuration needs their
/// attention; declining to delete it does not.
pub fn remove(repo_root: &Path) -> Result<Removal, GitError> {
    match existing(repo_root)? {
        Existing::Absent => Ok(Removal::Absent),
        Existing::Encore { url, .. } => {
            git::run(repo_root, &["remote", "remove", NAME])?;
            Ok(Removal::Removed { url })
        }
        Existing::Foreign { url } => Ok(Removal::NotOurs { url }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_repo::Repo;

    /// The production scheme, spelled out so a test never depends on the
    /// environment the suite happens to run in.
    const SCHEME: &str = "encore";

    fn remote_url(repo: &Repo) -> Option<String> {
        git::remotes(repo.path())
            .unwrap()
            .into_iter()
            .find(|(name, _)| name == NAME)
            .map(|(_, url)| url)
    }

    #[test]
    fn the_url_is_the_scheme_and_the_app_id() {
        assert_eq!(url("encore", "shop-a4b2"), "encore://shop-a4b2");
        assert_eq!(url("encorelocal", "shop-a4b2"), "encorelocal://shop-a4b2");
    }

    #[test]
    fn a_repository_with_no_remote_gets_one() {
        let repo = Repo::new();

        let done = ensure(repo.path(), "shop-a4b2", SCHEME).unwrap();

        assert_eq!(
            done,
            Ensured::Added {
                url: "encore://shop-a4b2".into()
            }
        );
        assert_eq!(remote_url(&repo).as_deref(), Some("encore://shop-a4b2"));
    }

    #[test]
    fn a_github_origin_does_not_stop_the_remote_being_added() {
        // The most common case, and the one the Go CLI silently skips: it adds a
        // remote only to a repository with *zero* remotes, so a checkout with an
        // origin never gets one.
        let repo = Repo::new();
        repo.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/fredr/shop.git",
        ]);

        ensure(repo.path(), "shop-a4b2", SCHEME).unwrap();

        assert_eq!(remote_url(&repo).as_deref(), Some("encore://shop-a4b2"));
        // And the existing remote is untouched.
        assert_eq!(
            repo.git(&["remote", "get-url", "origin"]),
            "https://github.com/fredr/shop.git"
        );
    }

    #[test]
    fn running_twice_changes_nothing_the_second_time() {
        let repo = Repo::new();
        ensure(repo.path(), "shop-a4b2", SCHEME).unwrap();

        let again = ensure(repo.path(), "shop-a4b2", SCHEME).unwrap();

        assert_eq!(
            again,
            Ensured::Unchanged {
                url: "encore://shop-a4b2".into()
            }
        );
    }

    #[test]
    fn a_remote_naming_another_app_is_repointed() {
        // The remote *is* the app id, so it follows the manifest. Leaving it
        // behind would mean `git push encore` deploying to somebody else's app.
        let repo = Repo::new();
        repo.git(&["remote", "add", NAME, "encore://other-x9y1"]);

        let done = ensure(repo.path(), "shop-a4b2", SCHEME).unwrap();

        assert_eq!(
            done,
            Ensured::Repointed {
                from: "encore://other-x9y1".into(),
                to: "encore://shop-a4b2".into(),
            }
        );
        assert_eq!(remote_url(&repo).as_deref(), Some("encore://shop-a4b2"));
    }

    #[test]
    fn a_change_of_scheme_is_something_to_fix() {
        // Same app, different platform. Comparing app ids rather than URLs would
        // leave this checkout pushing to the local server forever.
        let repo = Repo::new();
        repo.git(&["remote", "add", NAME, "encorelocal://shop-a4b2"]);

        let done = ensure(repo.path(), "shop-a4b2", SCHEME).unwrap();

        assert!(matches!(done, Ensured::Repointed { .. }), "{done:?}");
        assert_eq!(remote_url(&repo).as_deref(), Some("encore://shop-a4b2"));
    }

    #[test]
    fn a_remote_we_did_not_write_is_never_touched() {
        let repo = Repo::new();
        repo.git(&["remote", "add", NAME, "git@github.com:someone/else.git"]);

        let err = ensure(repo.path(), "shop-a4b2", SCHEME).unwrap_err();

        assert!(matches!(err, RemoteError::Foreign { .. }), "{err:?}");
        assert_eq!(
            remote_url(&repo).as_deref(),
            Some("git@github.com:someone/else.git"),
            "the remote was modified despite the refusal"
        );
        // And the refusal says what to do about it.
        assert!(err.hint().unwrap().contains("git remote rename"));
    }

    #[test]
    fn the_remote_belongs_to_the_repository_not_the_app_directory() {
        // An app in a subfolder: the remote goes on the repository, so a later
        // read from anywhere in it finds the same one.
        let repo = Repo::new();
        let app = repo.path().join("services").join("api");
        std::fs::create_dir_all(&app).unwrap();
        let root = git::repo_root(&app).unwrap().unwrap();

        ensure(&root, "shop-a4b2", SCHEME).unwrap();

        assert_eq!(
            existing(&app).unwrap(),
            Existing::Encore {
                app_id: "shop-a4b2".into(),
                url: "encore://shop-a4b2".into()
            }
        );
    }

    #[test]
    fn an_absent_remote_reads_as_absent() {
        let repo = Repo::new();
        assert_eq!(existing(repo.path()).unwrap(), Existing::Absent);

        // ...and so does a repository with other remotes but not this one.
        repo.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/fredr/shop.git",
        ]);
        assert_eq!(existing(repo.path()).unwrap(), Existing::Absent);
    }

    #[test]
    fn both_encore_schemes_read_as_ours() {
        for (url, id) in [
            ("encore://shop-a4b2", "shop-a4b2"),
            ("encorelocal://shop-a4b2", "shop-a4b2"),
        ] {
            let repo = Repo::new();
            repo.git(&["remote", "add", NAME, url]);
            assert_eq!(
                existing(repo.path()).unwrap(),
                Existing::Encore {
                    app_id: id.into(),
                    url: url.into()
                }
            );
        }
    }

    #[test]
    fn anything_else_reads_as_someone_elses() {
        for url in [
            "git@github.com:someone/else.git",
            "https://github.com/someone/else.git",
            "/srv/git/shop.git",
            "encoreish://shop-a4b2",
            "encore:/shop-a4b2",
        ] {
            let repo = Repo::new();
            repo.git(&["remote", "add", NAME, url]);
            assert_eq!(
                existing(repo.path()).unwrap(),
                Existing::Foreign { url: url.into() },
                "{url}"
            );
        }
    }

    #[test]
    fn removing_takes_only_what_is_ours() {
        let repo = Repo::new();
        assert_eq!(remove(repo.path()).unwrap(), Removal::Absent);

        repo.git(&["remote", "add", NAME, "encore://shop-a4b2"]);
        assert_eq!(
            remove(repo.path()).unwrap(),
            Removal::Removed {
                url: "encore://shop-a4b2".into()
            }
        );
        assert_eq!(remote_url(&repo), None);
    }

    #[test]
    fn removing_declines_rather_than_errors_on_a_foreign_remote() {
        // The asymmetry with `ensure`: overwriting someone's configuration needs
        // their attention, declining to delete it does not.
        let repo = Repo::new();
        repo.git(&["remote", "add", NAME, "git@github.com:someone/else.git"]);

        let done = remove(repo.path()).unwrap();

        assert_eq!(
            done,
            Removal::NotOurs {
                url: "git@github.com:someone/else.git".into()
            }
        );
        assert!(remote_url(&repo).is_some(), "it was removed anyway");
    }

    #[test]
    fn the_two_spellings_of_a_repository_read_the_same() {
        // The whole point: git accepts both, people use both, and they name one
        // repository — so comparing URLs as text would report a mismatch that
        // is not one.
        let want = Some((
            "github.com".to_owned(),
            "fredr".to_owned(),
            "shop".to_owned(),
        ));
        for url in [
            "git@github.com:fredr/shop.git",
            "git@github.com:fredr/shop",
            "https://github.com/fredr/shop.git",
            "https://github.com/fredr/shop",
            "https://fredr@github.com/fredr/shop.git",
            "ssh://git@github.com/fredr/shop.git",
            "git://github.com/fredr/shop.git",
            "https://github.com/fredr/shop/",
        ] {
            assert_eq!(repo_in(url), want, "{url}");
        }
    }

    #[test]
    fn the_host_is_part_of_which_repository_it_is() {
        // `fredr/shop` on one host is not `fredr/shop` on another, so comparing
        // paths alone would call an enterprise repository a match for a public
        // one of the same name.
        let public = repo_in("git@github.com:fredr/shop.git").unwrap();
        let elsewhere = repo_in("git@gitlab.com:fredr/shop.git").unwrap();
        let enterprise = repo_in("git@github.corp.example:fredr/shop.git").unwrap();

        assert_ne!(public, elsewhere);
        assert_ne!(public, enterprise);
        assert_eq!(enterprise.0, "github.corp.example");
    }

    #[test]
    fn a_url_that_names_no_repository_is_not_read_as_one() {
        // Answering `None` matters as much as answering correctly: the caller
        // treats "cannot tell" the same as "wrong repository", so a guess here
        // would turn into a confident and false report.
        for url in [
            "",
            "github.com",
            "https://github.com/",
            "https://github.com/fredr",
            "https://github.com/fredr/shop/tree/main",
            "/srv/git/shop.git",
            "encore://shop-a4b2",
        ] {
            assert_eq!(repo_in(url), None, "{url} was read as a repository");
        }
    }

    #[test]
    fn only_a_usable_scheme_is_accepted_from_the_environment() {
        for good in ["encore", "encorelocal", "encore-dev", "a"] {
            assert!(is_scheme(good), "{good:?}");
        }
        // Each of these would build a URL pointing somewhere else.
        for bad in [
            "",
            "encore://",
            "en/core",
            "en:core",
            "1encore",
            "-encore",
            " encore",
        ] {
            assert!(!is_scheme(bad), "{bad:?}");
        }
    }
}
