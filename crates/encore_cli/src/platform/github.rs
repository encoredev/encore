//! Deciding what `--github` will do, before it does any of it.
//!
//! Connecting an app to GitHub needs three answers: *which* GitHub account (an
//! App installation), *which* repository there, and whether that repository
//! already exists. This module works all three out from what is already known —
//! the account link, the local `origin` remote, the app's name — and asks only
//! for what genuinely cannot be derived.
//!
//! Kept apart from the mutations that act on it so the decision is testable on
//! its own. Every interesting failure here is a decision that could not be made,
//! not a request that went wrong.

use encore_platform::github::{AccountLink, Installation};

use super::prompt::Ask;
use crate::report::Hint;

/// What `--github` intends to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Create a repository that does not exist yet, in this installation.
    ///
    /// Nothing deploys until the first push: the repository starts empty, so
    /// the app's staging environment has nothing to build.
    Create {
        installation: i64,
        account: String,
        name: String,
    },
    /// Adopt a repository the installation already reaches.
    ///
    /// Deploys immediately: the platform reads the default branch's head and
    /// starts a rollout, so this is worth confirming before it happens.
    Adopt {
        installation: i64,
        account: String,
        name: String,
    },
}

impl Plan {
    /// `owner/name`, however the plan arrived at it.
    pub fn repo(&self) -> String {
        match self {
            Plan::Create { account, name, .. } | Plan::Adopt { account, name, .. } => {
                format!("{account}/{name}")
            }
        }
    }
}

/// Where the repository's name came from.
///
/// Matters because the repository list can prove a repository is *there* but
/// never that it is not — so when it is missing from the list, how it was named
/// is the only evidence left about whether it exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named {
    /// The `origin` remote — which is evidence in itself that the repository
    /// exists, whatever the list says.
    Origin,
    /// `--github <owner>/<name>`, where either reading is possible.
    Flag,
    /// The app's own name, so absence most likely means it is free.
    ///
    /// Also the one case where nothing the user said or did names this
    /// repository — a match between two names is all it is.
    AppName,
}

/// What to do, and how much of it was inferred.
///
/// The two travel together because acting on a guess is not the same as acting
/// on an instruction, and only [`Named`] tells them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub plan: Plan,
    pub named: Named,
}

/// Why `--github` could not decide what to do.
#[derive(Debug, thiserror::Error)]
pub enum GitHubError {
    /// The account link exists but the App is installed nowhere, so there is no
    /// account to create a repository in.
    #[error("the Encore GitHub App is not installed on any account")]
    NoInstallation,

    /// A repository was named in an account the App is not installed on.
    #[error("the Encore GitHub App is not installed on {account}")]
    UnknownAccount { account: String, known: Vec<String> },

    /// More than one installation and nothing said which.
    #[error("multiple GitHub accounts are available")]
    AmbiguousAccount { known: Vec<String> },

    #[error("invalid GitHub target {value:?}: expected <owner> or <owner>/<repo>")]
    MalformedRepo { value: String },
}

impl Hint for GitHubError {
    fn hint(&self) -> Option<&str> {
        match self {
            GitHubError::NoInstallation => Some(
                "install the Encore GitHub App on the account you want to deploy from, \
                 then try again",
            ),
            // The known accounts are already in the message, so the advice can
            // stay static and still be specific.
            GitHubError::UnknownAccount { .. } => Some(
                "specify one of the accounts above with `--github <owner>`, \
                 or grant the Encore GitHub App access to that account",
            ),
            GitHubError::AmbiguousAccount { .. } => {
                Some("specify an account with `--github <owner>`")
            }
            GitHubError::MalformedRepo { .. } => Some(
                "pass a GitHub account (`--github fredr`) or repository (`--github fredr/shop`)",
            ),
        }
    }
}

/// Reads what `--github` was given: an account, or an account and a repository.
///
/// A bare owner is worth accepting on its own. It answers the only question the
/// CLI cannot derive when several accounts are available — *which one* — while
/// leaving the repository named after the app, which is what it would have been
/// anyway. Two separate flags made that combination inexpressible.
///
/// ```text
/// owner        -> that account, repository named after the app
/// owner/name   -> that account, that repository
/// ```
fn split_repo(value: &str) -> Result<(String, Option<String>), GitHubError> {
    let malformed = || GitHubError::MalformedRepo {
        value: value.to_owned(),
    };

    match value.split_once('/') {
        None if value.is_empty() => Err(malformed()),
        // An account on its own.
        None => Ok((value.to_owned(), None)),
        Some((owner, name)) if owner.is_empty() || name.is_empty() || name.contains('/') => {
            Err(malformed())
        }
        Some((owner, name)) => Ok((owner.to_owned(), Some(name.to_owned()))),
    }
}

/// Everything `--github` was told, or can see.
pub struct Inputs<'a> {
    /// What `--github` was given, if anything: an account, or an account and a
    /// repository. The account half is why there is no separate account flag.
    pub flag: Option<&'a str>,
    /// The `owner/name` the local `origin` remote points at, when it points at
    /// a repository on the same host as the installation.
    pub origin: Option<(String, String)>,
    /// The app's name, which a created repository is named after.
    pub app_name: &'a str,
}

/// Works out what `--github` should do.
///
/// The order is deliberate: the most explicit answer wins, and asking is last.
///
/// 1. `--github <owner>/<name>` — said outright
/// 2. the `origin` remote — this directory already belongs to a repository
/// 3. the only installation there is — no choice to make
/// 4. a picker, on a terminal
/// 5. otherwise an error naming the flag
pub fn plan(
    link: &AccountLink,
    inputs: &Inputs<'_>,
    ask: &dyn Ask,
) -> Result<Planned, GitHubError> {
    if link.installations.is_empty() {
        return Err(GitHubError::NoInstallation);
    }

    let (account, name, named) = target(link, inputs, ask)?;

    let installation = link
        .installations
        .iter()
        .find(|inst| inst.account_name == account)
        .ok_or_else(|| GitHubError::UnknownAccount {
            account: account.clone(),
            known: accounts(link),
        })?;

    // The list proves presence, never absence. It is the platform's view of the
    // installation, which may be paginated, stale, or narrower than what the
    // mutation itself reaches — the mutation resolves the repository against
    // GitHub directly, so it sees repositories the list does not. Reading a gap
    // as "does not exist" told people the App was not installed on an account it
    // plainly was.
    //
    // Where the list cannot answer, `origin` can: it points at a repository, so
    // that repository is there. Failing both, assume the name is free and let
    // the platform be the authority — it resolves the repository against GitHub
    // directly, so it knows what no list can tell us.
    let exists = installation.repository(&name).is_some() || named == Named::Origin;

    let plan = if exists {
        Plan::Adopt {
            installation: installation.id,
            account,
            name,
        }
    } else {
        Plan::Create {
            installation: installation.id,
            account,
            name,
        }
    };

    Ok(Planned { plan, named })
}

/// The account and repository to act on, and where they came from.
fn target(
    link: &AccountLink,
    inputs: &Inputs<'_>,
    ask: &dyn Ask,
) -> Result<(String, String, Named), GitHubError> {
    if let Some(flag) = inputs.flag {
        let (owner, named_repo) = split_repo(flag)?;
        return Ok(match named_repo {
            Some(name) => (owner, name, Named::Flag),
            // The account was chosen but the repository was not, so it takes the
            // app's name — and its absence there means the name is free, exactly
            // as if nothing had been given.
            None => (owner, inputs.app_name.to_owned(), Named::AppName),
        });
    }

    if let Some((owner, name)) = inputs.origin.clone() {
        return Ok((owner, name, Named::Origin));
    }

    // Nothing names a repository, so it will be created under the app's name.
    // All that is left is which account to create it in.
    let name = inputs.app_name.to_owned();

    if let [only] = link.installations.as_slice() {
        return Ok((only.account_name.clone(), name, Named::AppName));
    }

    match ask.github_account(&link.installations) {
        Some(account) => Ok((account, name, Named::AppName)),
        None => Err(GitHubError::AmbiguousAccount {
            known: accounts(link),
        }),
    }
}

/// The accounts the App is installed on, for a message that names them.
fn accounts(link: &AccountLink) -> Vec<String> {
    link.installations
        .iter()
        .map(|inst| inst.account_name.clone())
        .collect()
}

/// Renders an installation the way a picker and a message both want it.
pub fn describe(installation: &Installation) -> String {
    let kind = if installation.is_org {
        "organization"
    } else {
        "personal"
    };
    let granted = installation.repositories.len();
    format!(
        "{}  ({kind}, {granted} repositor{})",
        installation.account_name,
        if granted == 1 { "y" } else { "ies" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::prompt::test_double::Scripted;
    use encore_platform::github::Repository;

    fn repo(owner: &str, name: &str) -> Repository {
        Repository {
            id: 1,
            owner: owner.to_owned(),
            name: name.to_owned(),
            private: true,
            default_branch: "main".to_owned(),
        }
    }

    fn installation(id: i64, account: &str, is_org: bool, repos: &[&str]) -> Installation {
        Installation {
            id,
            account_name: account.to_owned(),
            is_org,
            repositories: repos.iter().map(|name| repo(account, name)).collect(),
        }
    }

    fn link(installations: Vec<Installation>) -> AccountLink {
        AccountLink {
            id: "acl_1".to_owned(),
            username: "fredr".to_owned(),
            installations,
        }
    }

    /// One personal account holding `shop`.
    fn one_account() -> AccountLink {
        link(vec![installation(42, "fredr", false, &["shop"])])
    }

    /// A personal account and an organisation.
    fn two_accounts() -> AccountLink {
        link(vec![
            installation(42, "fredr", false, &["shop"]),
            installation(99, "encoredev", true, &["platform"]),
        ])
    }

    fn inputs<'a>(app_name: &'a str) -> Inputs<'a> {
        Inputs {
            flag: None,
            origin: None,
            app_name,
        }
    }

    #[test]
    fn one_installation_needs_no_asking() {
        let ask = Scripted::default();

        let plan = plan(&one_account(), &inputs("newthing"), &ask)
            .unwrap()
            .plan;

        assert_eq!(
            plan,
            Plan::Create {
                installation: 42,
                account: "fredr".into(),
                name: "newthing".into(),
            }
        );
        assert!(!ask.asked("github_account"), "asked with nothing to choose");
    }

    #[test]
    fn a_name_already_taken_there_is_adopted_rather_than_created() {
        // Creating would fail as a duplicate, and the repository being there is
        // the ordinary case for an app named after its directory.
        let plan = plan(&one_account(), &inputs("shop"), &Scripted::default())
            .unwrap()
            .plan;

        assert_eq!(
            plan,
            Plan::Adopt {
                installation: 42,
                account: "fredr".into(),
                name: "shop".into()
            }
        );
    }

    #[test]
    fn origin_decides_when_it_names_a_repository() {
        // The directory already belongs to a repository, so that is the one to
        // connect — not one named after the app.
        let mut given = inputs("something-else");
        given.origin = Some(("fredr".into(), "shop".into()));

        let plan = plan(&one_account(), &given, &Scripted::default())
            .unwrap()
            .plan;

        assert_eq!(plan.repo(), "fredr/shop");
        assert!(matches!(plan, Plan::Adopt { .. }), "{plan:?}");
    }

    #[test]
    fn a_repository_origin_names_is_adopted_even_when_the_list_omits_it() {
        // The list can omit repositories the account really has. Reading a gap
        // as "does not exist" is what told people the App was not installed on
        // an account it was — and `origin` pointing at a repository is evidence
        // enough that the repository is there.
        let mut given = inputs("shop");
        given.origin = Some(("fredr".into(), "beyond-page-one".into()));

        let plan = plan(&one_account(), &given, &Scripted::default())
            .unwrap()
            .plan;

        assert_eq!(
            plan,
            Plan::Adopt {
                installation: 42,
                account: "fredr".into(),
                name: "beyond-page-one".into()
            }
        );
    }

    #[test]
    fn the_same_absence_is_an_ordinary_creation_when_the_app_named_it() {
        // Same missing repository, different provenance, opposite answer.
        let planned = plan(
            &one_account(),
            &inputs("private-thing"),
            &Scripted::default(),
        )
        .unwrap();
        assert_eq!(planned.named, Named::AppName);
        assert!(matches!(planned.plan, Plan::Create { .. }), "{planned:?}");
    }

    #[test]
    fn the_flag_names_the_account_as_well_as_the_repository() {
        // One flag answers both questions, which is why there is no separate
        // account flag: the owner half *is* the account.
        let mut given = inputs("shop");
        given.flag = Some("encoredev/platform");

        let plan = plan(&two_accounts(), &given, &Scripted::default())
            .unwrap()
            .plan;

        assert_eq!(
            plan,
            Plan::Adopt {
                installation: 99,
                account: "encoredev".into(),
                name: "platform".into()
            }
        );
    }

    #[test]
    fn an_account_on_its_own_chooses_where_without_naming_the_repository() {
        // The combination two flags could not express: pick the account, leave
        // the repository named after the app. Which is what it would have been
        // anyway — the only thing that was ever ambiguous is *where*.
        let mut given = inputs("newthing");
        given.flag = Some("encoredev");

        let plan = plan(&two_accounts(), &given, &Scripted::default())
            .unwrap()
            .plan;

        assert_eq!(
            plan,
            Plan::Create {
                installation: 99,
                account: "encoredev".into(),
                name: "newthing".into(),
            }
        );
    }

    #[test]
    fn an_account_on_its_own_still_adopts_a_name_already_taken_there() {
        let mut given = inputs("platform");
        given.flag = Some("encoredev");

        let plan = plan(&two_accounts(), &given, &Scripted::default())
            .unwrap()
            .plan;

        assert!(matches!(plan, Plan::Adopt { .. }), "{plan:?}");
        assert_eq!(plan.repo(), "encoredev/platform");
    }

    #[test]
    fn the_flag_beats_origin() {
        let mut given = inputs("shop");
        given.flag = Some("encoredev/newthing");
        given.origin = Some(("fredr".into(), "shop".into()));

        let plan = plan(&two_accounts(), &given, &Scripted::default())
            .unwrap()
            .plan;

        assert_eq!(plan.repo(), "encoredev/newthing");
    }

    #[test]
    fn two_accounts_and_no_terminal_names_the_flag() {
        let err = plan(
            &two_accounts(),
            &inputs("newthing"),
            &super::super::prompt::Silent,
        )
        .unwrap_err();

        let GitHubError::AmbiguousAccount { known } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(known, &["fredr", "encoredev"]);
        assert!(err.hint().unwrap().contains("--github <owner>"));
    }

    #[test]
    fn two_accounts_on_a_terminal_are_offered() {
        let ask = Scripted::choosing_account("encoredev");

        let plan = plan(&two_accounts(), &inputs("newthing"), &ask)
            .unwrap()
            .plan;

        assert!(ask.asked("github_account"));
        assert_eq!(
            plan,
            Plan::Create {
                installation: 99,
                account: "encoredev".into(),
                name: "newthing".into(),
            }
        );
    }

    #[test]
    fn an_account_the_app_is_not_installed_on_names_the_ones_it_is() {
        let mut given = inputs("shop");
        given.flag = Some("someone-else/thing");

        let err = plan(&two_accounts(), &given, &Scripted::default()).unwrap_err();

        let GitHubError::UnknownAccount { account, known } = &err else {
            panic!("{err:?}");
        };
        assert_eq!(account, "someone-else");
        assert_eq!(known, &["fredr", "encoredev"]);
    }

    #[test]
    fn a_link_with_no_installation_anywhere_says_so() {
        // The App can be authorised while installed nowhere — an organisation
        // owner may not have approved it yet.
        let err = plan(&link(vec![]), &inputs("shop"), &Scripted::default()).unwrap_err();
        assert!(matches!(err, GitHubError::NoInstallation), "{err:?}");
    }

    #[test]
    fn a_repository_that_is_not_an_owner_name_pair_is_refused() {
        // `shop` is no longer malformed — it names an account now.
        for value in ["fredr/", "/shop", "a/b/c", ""] {
            let mut given = inputs("shop");
            given.flag = Some(value);
            let err = plan(&one_account(), &given, &Scripted::default()).unwrap_err();
            assert!(
                matches!(err, GitHubError::MalformedRepo { .. }),
                "{value:?} gave {err:?}"
            );
        }
    }

    #[test]
    fn an_installation_reads_as_something_a_person_can_choose_between() {
        let accounts = two_accounts();
        assert_eq!(
            describe(&accounts.installations[0]),
            "fredr  (personal, 1 repository)"
        );
        assert_eq!(
            describe(&accounts.installations[1]),
            "encoredev  (organization, 1 repository)"
        );
        assert_eq!(
            describe(&installation(1, "empty", false, &[])),
            "empty  (personal, 0 repositories)"
        );
    }
}
