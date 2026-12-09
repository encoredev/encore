//! Asking, when there is a terminal to ask on.
//!
//! The questions exist for two opposite reasons. The pickers save you looking
//! something up — an app id, an account name. The confirmations exist because
//! linking has consequences nobody expects: local infrastructure is named after
//! the app id, so changing the id leaves the old databases behind rather than
//! moving them, and pointing an app at a repository decides where every future
//! deploy of it comes from.
//!
//! The rules are [`crate::app`]'s: only on a terminal, never the only way, and
//! only for what cannot be worked out. A trait rather than `dialoguer` calls at
//! the point of use, so *when* a question is asked and what happens to the
//! answer are testable without one.

use encore_platform::app::App;

use crate::term::{Answer, theme, unanswered};

/// The questions linking may need answered.
pub trait Ask {
    /// Whether questions can be asked at all.
    ///
    /// Lets a caller skip the work of *preparing* a question nobody will see —
    /// the app picker needs the account's apps listed, and that is a network
    /// round trip worth not making on a path already known to fail.
    fn interactive(&self) -> bool;

    /// Which app to link to, out of those this account can reach.
    ///
    /// `None` for "not answered", whatever the reason — no terminal, escape
    /// pressed, terminal broke. The caller turns that into the error naming
    /// `--new`, so the cases converge on the one piece of advice that helps.
    fn app(&self, apps: &[App]) -> Option<String>;

    /// Which organization to create the app in: the index of one of `orgs`,
    /// which are what to call each.
    ///
    /// Only asked when the account can create apps somewhere other than its
    /// personal organization and `--org` did not say where. `None` for "not
    /// answered".
    fn org(&self, orgs: &[String]) -> Option<usize>;

    /// Which GitHub account to create the repository in.
    ///
    /// Only asked when more than one is available and nothing named one — the
    /// account is the owner half of `--github <owner>[/<name>]`, so a flag
    /// answers it.
    fn github_account(
        &self,
        installations: &[encore_platform::github::Installation],
    ) -> Option<String>;

    /// Whether to go to GitHub and widen what the Encore App can reach.
    ///
    /// Asked rather than assumed because the commonest reason to land here is a
    /// mistyped account name, and opening a browser at a typo is worse than
    /// saying which accounts exist.
    fn install_github(&self, account: Option<&str>, known: &[String]) -> bool;

    /// Sends the user to `url`, printing it when no browser opened.
    ///
    /// Not a question, but the same seam: the other thing linking does to the
    /// machine in front of it, and a test suite must not do it for real.
    fn open_browser(&self, url: &str);

    /// Whether to connect a repository that nothing named.
    ///
    /// Only asked when the repository was arrived at by matching the app's name:
    /// no flag named it, no `origin` remote pointed at it. Connecting decides
    /// where every future deploy of the app comes from, which is too much to
    /// infer from two names agreeing.
    fn connect_repo(&self, repo: &str, app_name: &str) -> bool;

    /// Whether to adopt a repository that already exists.
    ///
    /// Worth asking because adopting *deploys*: the platform reads the default
    /// branch's head and starts a rollout. Nobody asked for that in so many
    /// words, so it is confirmed rather than announced afterwards.
    fn adopt_repo(&self, repo: &str, app_name: &str) -> bool;

    /// Whether to replace the recorded id, knowing what that re-keys locally.
    ///
    /// `replacement` is `None` when the new app has yet to be created, so it has
    /// no id to name yet.
    fn replace_id(&self, current: &str, replacement: Option<&str>) -> bool;
}

/// Answers nothing, and consents to what the flags already asked for.
///
/// What a pipe, a CI job and an agent get. The line runs between inference and
/// consent, not between safe and unsafe: a replacement goes ahead, because
/// `--force` or `--new` said so in as many words and stopping would make those
/// flags useless in exactly the places they are needed — while nothing that
/// would have to be *guessed* is, so no app is chosen, no account is picked, and
/// no repository is matched to the app by name alone.
pub struct Silent;

impl Ask for Silent {
    fn interactive(&self) -> bool {
        false
    }

    fn app(&self, _apps: &[App]) -> Option<String> {
        None
    }

    fn org(&self, _orgs: &[String]) -> Option<usize> {
        // Unreachable: off a terminal the organizations are not listed.
        None
    }

    fn github_account(
        &self,
        _installations: &[encore_platform::github::Installation],
    ) -> Option<String> {
        None
    }

    fn install_github(&self, _account: Option<&str>, _known: &[String]) -> bool {
        // Nothing to open a browser with, so the caller reports the URL instead.
        false
    }

    fn open_browser(&self, _url: &str) {
        // Unreachable: off a terminal the URL goes back in the error, rather
        // than to a browser nobody is sitting in front of.
    }

    fn connect_repo(&self, _repo: &str, _app_name: &str) -> bool {
        // Unlike the two below, this one is *not* consent to what a flag asked
        // for: no flag named this repository, its name merely matches the app's.
        // Guessing that with nobody to check it is the same overreach as picking
        // an account, so the caller reports what to pass instead.
        false
    }

    fn adopt_repo(&self, _repo: &str, _app_name: &str) -> bool {
        // As `replace_id`: `--github` was typed, and refusing off a terminal
        // would make the flag useless in CI.
        true
    }

    fn replace_id(&self, _current: &str, _replacement: Option<&str>) -> bool {
        true
    }
}

/// Asks on the terminal.
pub struct Terminal;

/// Whether there is a terminal to ask on.
pub fn asking() -> Box<dyn Ask> {
    if crate::term::interactive() {
        Box::new(Terminal)
    } else {
        Box::new(Silent)
    }
}

impl Ask for Terminal {
    fn interactive(&self) -> bool {
        true
    }

    fn app(&self, apps: &[App]) -> Option<String> {
        if apps.is_empty() {
            return None;
        }

        // Sorted, so the same account offers the same order twice running — the
        // platform makes no promise about how it lists them.
        let mut apps: Vec<&App> = apps.iter().collect();
        apps.sort_by(|a, b| a.slug.cmp(&b.slug));

        let labels: Vec<String> = apps
            .iter()
            .map(|app| {
                // The slug is what gets recorded, so it leads; the name is what
                // the person recognizes, so it follows.
                if app.name.is_empty() {
                    app.slug.clone()
                } else {
                    format!("{}  ({})", app.slug, app.name)
                }
            })
            .collect();

        match dialoguer::Select::with_theme(&theme())
            .with_prompt("Which app?")
            .items(&labels)
            .default(0)
            .interact_opt()
        {
            Ok(Some(index)) => apps.get(index).map(|app| app.slug.clone()),
            Ok(None) => None,
            Err(err) => unanswered("app", err),
        }
    }

    fn org(&self, orgs: &[String]) -> Option<usize> {
        match dialoguer::Select::with_theme(&theme())
            .with_prompt("Create the app in?")
            .items(orgs)
            .default(0)
            .interact_opt()
        {
            Ok(index) => index,
            Err(err) => unanswered("organization", err),
        }
    }

    fn github_account(
        &self,
        installations: &[encore_platform::github::Installation],
    ) -> Option<String> {
        let labels: Vec<String> = installations.iter().map(super::github::describe).collect();

        match dialoguer::Select::with_theme(&theme())
            .with_prompt("Which GitHub account?")
            .items(&labels)
            .default(0)
            .interact_opt()
        {
            Ok(Some(index)) => installations
                .get(index)
                .map(|inst| inst.account_name.clone()),
            Ok(None) => None,
            Err(err) => unanswered("github_account", err),
        }
    }

    fn install_github(&self, account: Option<&str>, known: &[String]) -> bool {
        match account {
            Some(account) => {
                eprintln!("The Encore GitHub App is not installed on {account}.");
            }
            None => {
                eprintln!("The Encore GitHub App is not installed on any account yet.");
            }
        }
        if !known.is_empty() {
            eprintln!("It is installed on: {}", known.join(", "));
        }

        crate::term::confirm_expecting_yes("install_github", "Open GitHub to install it?")
            == Answer::Yes
    }

    fn open_browser(&self, url: &str) {
        if crate::browser::open(url) {
            eprintln!("Opened {url}");
        } else {
            // Printed either way: a browser that did not launch leaves a URL
            // that can still be copied, which works on a headless machine.
            eprintln!("Open this URL to continue: {url}");
        }
    }

    fn connect_repo(&self, repo: &str, app_name: &str) -> bool {
        eprintln!("No repository was specified, so {repo} was matched to {app_name} by name.");
        eprintln!("Connecting it sets that repository as the deployment source for this app.");

        crate::term::confirm("connect_repo", &format!("Connect {repo}?")) == Answer::Yes
    }

    fn adopt_repo(&self, repo: &str, app_name: &str) -> bool {
        eprintln!(
            "{repo} already exists, so {app_name} will deploy from it instead of creating a new \
             repository."
        );
        eprintln!(
            "Connecting it immediately triggers a deploy from the repository's default branch."
        );

        crate::term::confirm("adopt_repo", &format!("Connect {repo}?")) == Answer::Yes
    }

    fn replace_id(&self, current: &str, replacement: Option<&str>) -> bool {
        // Said before the question rather than inside it, because it is the part
        // that changes the answer and a one-line prompt cannot hold it. stderr,
        // like the prompt itself, so a script reading the report is unaffected.
        let becoming = match replacement {
            Some(id) => format!("to {id}"),
            None => "to a newly created app".to_owned(),
        };
        eprintln!(
            "This app is already linked to {current}. Relinking it {becoming} will overwrite the app ID."
        );
        eprintln!(
            "Local databases, buckets, and traces are keyed by app ID. Existing local data under \
             {current} will remain orphaned, and the app will start with empty local state."
        );

        // Declining is the harmless answer: nothing has been written or created
        // at this point.
        crate::term::confirm("replace_id", "Replace the app ID?") == Answer::Yes
    }
}

#[cfg(test)]
pub(super) mod test_double {
    use super::*;
    use std::cell::RefCell;

    /// An [`Ask`] with the answers written down in advance.
    ///
    /// Records what was asked, so a test can assert a question was *not* put —
    /// which is most of what matters here.
    #[derive(Default)]
    pub struct Scripted {
        pub app: Option<String>,
        /// The index the organization picker answers with.
        pub org: Option<usize>,
        /// What the organization picker offered.
        pub orgs_offered: RefCell<Vec<String>>,
        pub github_account: Option<String>,
        pub install: bool,
        pub adopt: bool,
        pub connect: bool,
        pub replace: bool,
        pub asked: RefCell<Vec<&'static str>>,
    }

    impl Scripted {
        /// Answers the picker with `slug`.
        pub fn choosing(slug: &str) -> Self {
            Scripted {
                app: Some(slug.to_owned()),
                ..Default::default()
            }
        }

        /// Answers the account picker with `account`.
        pub fn choosing_account(account: &str) -> Self {
            Scripted {
                github_account: Some(account.to_owned()),
                ..Default::default()
            }
        }

        /// Consents to a replacement.
        pub fn consenting() -> Self {
            Scripted {
                replace: true,
                ..Default::default()
            }
        }

        /// Consents to adopting a repository.
        pub fn adopting() -> Self {
            Scripted {
                adopt: true,
                ..Default::default()
            }
        }

        /// Consents to connecting the repository whose name matches the app's.
        pub fn connecting() -> Self {
            Scripted {
                connect: true,
                ..Default::default()
            }
        }

        /// Agrees to go and install the App.
        pub fn installing() -> Self {
            Scripted {
                install: true,
                ..Default::default()
            }
        }

        pub fn asked(&self, what: &str) -> bool {
            self.asked.borrow().contains(&what)
        }
    }

    impl Ask for Scripted {
        fn interactive(&self) -> bool {
            true
        }

        fn app(&self, _apps: &[App]) -> Option<String> {
            self.asked.borrow_mut().push("app");
            self.app.clone()
        }

        fn org(&self, orgs: &[String]) -> Option<usize> {
            self.asked.borrow_mut().push("org");
            *self.orgs_offered.borrow_mut() = orgs.to_vec();
            self.org
        }

        fn github_account(
            &self,
            _installations: &[encore_platform::github::Installation],
        ) -> Option<String> {
            self.asked.borrow_mut().push("github_account");
            self.github_account.clone()
        }

        fn install_github(&self, _account: Option<&str>, _known: &[String]) -> bool {
            self.asked.borrow_mut().push("install_github");
            self.install
        }

        fn open_browser(&self, _url: &str) {
            self.asked.borrow_mut().push("open_browser");
        }

        fn connect_repo(&self, _repo: &str, _app_name: &str) -> bool {
            self.asked.borrow_mut().push("connect_repo");
            self.connect
        }

        fn adopt_repo(&self, _repo: &str, _app_name: &str) -> bool {
            self.asked.borrow_mut().push("adopt_repo");
            self.adopt
        }

        fn replace_id(&self, _current: &str, _replacement: Option<&str>) -> bool {
            self.asked.borrow_mut().push("replace_id");
            self.replace
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_chooses_nothing_but_consents_to_what_was_asked_for() {
        // The asymmetry is the point: a picker cannot be answered off a
        // terminal, while `--force` and `--new` have already been answered by
        // being typed — so CI is not blocked on a question it cannot see.
        assert_eq!(Silent.app(&[]), None);
        assert_eq!(Silent.github_account(&[]), None);
        assert!(Silent.replace_id("other-x9y1", Some("shop-a4b2")));
        assert!(Silent.replace_id("other-x9y1", None));
        // Named in as many words, so consented to; matched by name, so not.
        assert!(Silent.adopt_repo("fredr/shop", "shop"));
        assert!(!Silent.connect_repo("fredr/shop", "shop"));
    }

    #[test]
    fn an_empty_account_has_nothing_to_pick_from() {
        // Offering an empty list would be a prompt with no answer in it.
        assert_eq!(Terminal.app(&[]), None);
    }
}
