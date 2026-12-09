//! What a command tells the user: its result, its remarks about it, and its
//! failures.
//!
//! Two shapes for the result, because commands come in two kinds. One that
//! finishes and then reports returns an [`Outcome`]; one that reports as it goes
//! writes to an [`Out`]. Both keep the result on stdout and remarks on stderr,
//! so redirecting one does not pick up the other. A failure goes through
//! [`fail`], which adds the [`Hint`] saying what to do next.

use std::error::Error;

/// What a command did, and anything that went wrong without stopping it.
///
/// Warnings are separate from the report because they belong on stderr: the
/// command succeeded, and a script reading stdout should not have to filter out
/// the fact that `git` is not installed.
#[derive(Debug)]
pub struct Outcome {
    /// Lines for stdout.
    pub report: String,
    /// Lines for stderr, each prefixed with `warning:` when printed.
    pub warnings: Vec<String>,
}

impl Outcome {
    pub fn new(report: String) -> Self {
        Outcome {
            report,
            warnings: Vec::new(),
        }
    }
}

/// An error that knows what the user should do about it.
pub trait Hint {
    /// What to try, when there is anything worth saying. `None` when the
    /// message already says everything there is to say.
    fn hint(&self) -> Option<&str>;
}

/// Prints `err` and exits non-zero.
pub fn fail<E: Error + Hint>(err: &E) -> ! {
    eprint!("{}", render(err));
    crate::exit(1);
}

/// Prints an [`anyhow::Error`] and exits non-zero, with a hint when one of the
/// errors in its chain knows one.
///
/// The fallback for the commands that are `anyhow` all the way to `main`, where
/// the type is erased and a downcast is the only way back to a hint. A typed
/// error going through [`fail`] needs none of that, which is what keeps
/// [`anyhow_hint`]'s list of downcasts from having to grow.
pub fn fail_anyhow(err: &anyhow::Error) -> ! {
    eprint!("{}", render_anyhow(err));
    crate::exit(1);
}

/// The text [`fail_anyhow`] writes to stderr.
pub fn render_anyhow(err: &anyhow::Error) -> String {
    let mut out = format!("error: {err}\n");
    for cause in err.chain().skip(1) {
        out.push_str(&format!("  caused by: {cause}\n"));
    }
    if let Some(hint) = anyhow_hint(err) {
        out.push_str(&format!("hint: {hint}\n"));
    }
    out
}

/// The hint carried by any error in `err`'s chain.
///
/// One arm per type that both reaches `main` untyped and has something useful to
/// say. Keep it short: a new command family should carry its own typed error and
/// go through [`fail`] rather than being added here.
fn anyhow_hint(err: &anyhow::Error) -> Option<&str> {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<encore_lib::paths::RootError>())
        .find_map(Hint::hint)
}

/// Being outside an Encore app is the most common way for a command to fail, and
/// the one where the next step is least obvious — the message says what is
/// missing but not that a command exists to create it.
impl Hint for encore_lib::paths::RootError {
    fn hint(&self) -> Option<&str> {
        match self {
            encore_lib::paths::RootError::NoEncoreApp { .. } => Some(
                "run `encore app init` to make this directory an Encore app, \
                 or `encore app new <name>` to create one",
            ),
            // Most likely an Encore v2 app from before the manifest was
            // renamed, so the rename comes first. An Encore v1 app is the
            // other reading: its own commands run on Encore v1 (crate::v1)
            // when it requires Encore v1's SDK, so this is mostly one only
            // Encore v2 has.
            encore_lib::paths::RootError::LegacyManifest { beside: false, .. } => Some(
                "if this is an Encore v2 app, rename encore.app to encore.app.json. \
                 For Encore v1 apps, Encore v1 handles standard commands (`encore run`, `encore test`, …), \
                 `encore v1 <command>` runs any other on Encore v1, \
                 and `encore migrate` migrates to Encore v2",
            ),
            encore_lib::paths::RootError::LegacyManifest { beside: true, .. } => Some(
                "if this is an Encore v2 app, remove encore.app; \
                 an Encore v1 app is built and run with Encore v1 (`encore v1 run`, …)",
            ),
            // A directory called `encore.app.json` is a mistake with no
            // standard remedy; saying "delete it" would be guessing at how it
            // got there.
            encore_lib::paths::RootError::EncoreAppIsDir { .. }
            | encore_lib::paths::RootError::Io { .. } => None,
        }
    }
}

/// The text [`fail`] writes to stderr, including its trailing newline.
///
/// Split out so the shape can be asserted directly; a test has no business
/// spawning a process to find out where the colons go.
pub fn render<E: Error + Hint>(err: &E) -> String {
    let mut out = format!("error: {err}\n");
    let mut source = Error::source(err);
    while let Some(cause) = source {
        out.push_str(&format!("  caused by: {cause}\n"));
        source = cause.source();
    }
    if let Some(hint) = err.hint() {
        out.push_str(&format!("hint: {hint}\n"));
    }
    out
}

// -- naming what was not found ---------------------------------------------
//
// Shared, so a mistyped name gets the same answer wherever it is typed.

/// The most names a message will list before it stops being readable. Past
/// this, the name the reader wants is in the line but unfindable.
const LISTED: usize = 8;

/// Renders a list of names, naming at most [`LISTED`] of them.
pub(crate) fn listed(names: &[String]) -> String {
    if names.len() <= LISTED {
        return names.join(", ");
    }
    format!(
        "{}, and {} more",
        names[..LISTED].join(", "),
        names.len() - LISTED
    )
}

/// The candidate `wanted` was most likely meant to be.
///
/// Jaro-Winkler at this threshold is what clap uses for a mistyped subcommand,
/// so a mistyped name gets the same treatment wherever it appears.
fn closest(wanted: &str, candidates: &[String]) -> Option<String> {
    /// Below this, the suggestion is noise rather than help.
    const CLOSE_ENOUGH: f64 = 0.8;

    // Differing only in case is not really a typo: named outright, not scored.
    if let Some(same) = candidates
        .iter()
        .find(|name| name.eq_ignore_ascii_case(wanted))
    {
        return Some(same.clone());
    }

    let mut best: Option<(f64, &String)> = None;
    for candidate in candidates {
        let score = strsim::jaro_winkler(wanted, candidate);
        if score >= CLOSE_ENOUGH && best.is_none_or(|(top, _)| score > top) {
            best = Some((score, candidate));
        }
    }
    best.map(|(_, name)| name.clone())
}

/// Reports a name that was not found, suggesting what it was probably meant to
/// be.
///
/// `subject` is the clause the name completes; `found` is what there was to
/// choose from, empty when there was nothing. In a message rather than a
/// [`Hint`], which returns a borrowed string and so cannot assemble a list.
pub(crate) fn no_such(subject: &str, wanted: &str, found: &[String]) -> String {
    if found.is_empty() {
        return format!("{subject} {wanted:?}, and none were found");
    }
    if let Some(meant) = closest(wanted, found) {
        return format!("{subject} {wanted:?} — did you mean {meant:?}?");
    }
    format!("{subject} {wanted:?} — it has {}", listed(found))
}

/// The same for an environment, which three commands report identically. Names
/// the app too: without `--app` it comes from `encore.app.json` rather than from
/// anything the user typed, so this could as easily be the wrong app.
pub(crate) fn no_such_env(app: &str, env: &str, found: &[String]) -> String {
    no_such(&format!("{app} has no environment named"), env, found)
}

// -- reporting as the command goes ------------------------------------------

/// Whether each output channel can carry styling.
///
/// Two decisions, not one: stdout and stderr are redirected independently, so a
/// tick on stdout and a note on stderr cannot share an answer. Carried as a
/// value rather than consulted at the point of use so rendering stays pure and
/// testable.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Styling {
    pub out: bool,
    pub err: bool,
}

impl Styling {
    /// What this terminal allows.
    pub(crate) fn detect() -> Self {
        Styling {
            out: crate::term::colors_enabled_stdout(),
            err: crate::term::colors_enabled_stderr(),
        }
    }
}

/// Where a command writes as it runs. A trait so a test reads what was written
/// instead of the terminal.
pub(crate) trait Out {
    /// A line of the command's result, on stdout.
    fn line(&mut self, text: &str);
    /// A remark about the result, on stderr.
    fn notice(&mut self, text: &str);
    /// Whether each channel can carry styling.
    fn styling(&self) -> Styling;

    /// A remark the command wants read as a warning.
    fn warn(&mut self, text: &str) {
        self.notice(&format!("warning: {text}"));
    }

    /// The success marker, for the start of a [`line`](Self::line).
    fn tick(&self) -> String {
        styled(
            console::Style::new().green(),
            self.styling().out,
            crate::term::TICK,
        )
    }

    /// A command the reader could run, for a [`notice`](Self::notice) —
    /// emphasised rather than quoted.
    ///
    /// Bold instead of backticks: a terminal renders emphasis, where backticks
    /// are just two more characters to read.
    fn command(&self, text: &str) -> String {
        styled(console::Style::new().bold(), self.styling().err, text)
    }

    /// An aside within a [`notice`](Self::notice), played down.
    fn dimmed(&self, text: &str) -> String {
        styled(console::Style::new().dim(), self.styling().err, text)
    }
}

/// Applies `style` to `text`, or not, so the same call reads correctly whether
/// the channel it is bound for is a terminal or a pipe.
fn styled(style: console::Style, on: bool, text: &str) -> String {
    style.force_styling(on).apply_to(text).to_string()
}

/// This process's own streams, styled as far as they allow.
pub(crate) struct Streams(Styling);

impl Streams {
    pub(crate) fn detect() -> Self {
        Streams(Styling::detect())
    }
}

impl Out for Streams {
    fn line(&mut self, text: &str) {
        println!("{text}");
    }

    fn notice(&mut self, text: &str) {
        eprintln!("{text}");
    }

    fn styling(&self) -> Styling {
        self.0
    }
}

/// The [`Out`] every command's tests write to.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Collected {
    pub(crate) lines: Vec<String>,
    pub(crate) notices: Vec<String>,
}

#[cfg(test)]
impl Out for Collected {
    fn line(&mut self, text: &str) {
        self.lines.push(text.to_owned());
    }

    fn notice(&mut self, text: &str) {
        self.notices.push(text.to_owned());
    }

    /// Unstyled, so assertions match on the words rather than on escapes.
    fn styling(&self) -> Styling {
        Styling::default()
    }
}

#[cfg(test)]
impl Collected {
    /// The whole of stdout, for asserting on what was shown.
    pub(crate) fn text(&self) -> String {
        self.lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Renders to whatever the channel it is destined for allows: a `notice`
    /// goes to stderr, so a command in one follows stderr's answer.
    struct Channel(Styling);

    impl Out for Channel {
        fn line(&mut self, _text: &str) {}
        fn notice(&mut self, _text: &str) {}
        fn styling(&self) -> Styling {
            self.0
        }
    }

    /// Backticks are two more characters to read; a terminal renders emphasis.
    #[test]
    fn a_command_is_emphasised_rather_than_quoted() {
        let plain = Channel(Styling::default());
        assert_eq!(plain.command("encore run"), "encore run");

        let styled = Channel(Styling {
            out: false,
            err: true,
        });
        let rendered = styled.command("encore run");
        assert!(rendered.contains("encore run"));
        assert_ne!(rendered, "encore run", "styling should have been applied");
        assert!(!rendered.contains('`'), "{rendered:?}");
    }

    /// Each channel decides for itself, since either may be redirected on its
    /// own — a tick on stdout must not take stderr's answer.
    #[test]
    fn each_channel_is_styled_on_its_own_answer() {
        let out_only = Channel(Styling {
            out: true,
            err: false,
        });
        assert_ne!(
            out_only.tick(),
            crate::term::TICK.to_string(),
            "stdout allows styling"
        );
        assert_eq!(out_only.command("encore run"), "encore run");
    }

    #[derive(Debug, thiserror::Error)]
    #[error("the inner thing")]
    struct Inner;

    #[derive(Debug, thiserror::Error)]
    #[error("the outer thing")]
    struct Outer(#[source] Inner);

    #[derive(Debug, thiserror::Error)]
    #[error("plain trouble")]
    struct Plain;

    impl Hint for Outer {
        fn hint(&self) -> Option<&str> {
            Some("try the other thing")
        }
    }

    impl Hint for Plain {
        fn hint(&self) -> Option<&str> {
            None
        }
    }

    #[test]
    fn renders_message_then_causes_then_hint() {
        assert_eq!(
            render(&Outer(Inner)),
            "error: the outer thing\n  caused by: the inner thing\nhint: try the other thing\n"
        );
    }

    #[test]
    fn omits_the_hint_line_when_there_is_no_hint() {
        assert_eq!(render(&Plain), "error: plain trouble\n");
    }

    // -- naming what was not found -----------------------------------------

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn a_short_list_is_named_in_full() {
        assert_eq!(listed(&names(&["prod"])), "prod");
        assert_eq!(listed(&names(&["prod", "staging"])), "prod, staging");
        assert_eq!(listed(&[]), "");
    }

    /// Exactly [`LISTED`] is still every one of them: the cap is the point at
    /// which listing stops helping, not one before it.
    #[test]
    fn the_cap_itself_is_not_truncated() {
        let full: Vec<String> = (0..LISTED).map(|i| format!("env{i}")).collect();
        let rendered = listed(&full);
        assert!(!rendered.contains("more"), "{rendered}");
        assert_eq!(rendered.matches(", ").count(), LISTED - 1);
    }

    /// A long list would otherwise be a single unreadable line, in which the
    /// name the reader wants is present but unfindable.
    #[test]
    fn a_long_list_is_cut_short_and_counted() {
        let many: Vec<String> = (0..LISTED + 3).map(|i| format!("env{i}")).collect();
        let rendered = listed(&many);
        assert!(rendered.ends_with(", and 3 more"), "{rendered}");
        assert!(rendered.starts_with("env0, env1, "), "{rendered}");
        assert!(!rendered.contains("env8"), "past the cap: {rendered}");

        // The point of the cap: an app with hundreds still gets one readable
        // line, whose first few names show the shape of the answer.
        let hundreds: Vec<String> = (0..300).map(|i| format!("service-{i:03}")).collect();
        let rendered = listed(&hundreds);
        assert!(rendered.len() < 200, "{} chars: {rendered}", rendered.len());
        assert!(rendered.contains("service-000"), "{rendered}");
        assert!(!rendered.contains("service-299"), "{rendered}");
    }

    #[test]
    fn a_typo_is_answered_with_the_name_it_probably_meant() {
        let found = names(&["prod", "staging"]);
        assert_eq!(closest("stging", &found).as_deref(), Some("staging"));
        assert_eq!(closest("prd", &found).as_deref(), Some("prod"));
    }

    /// Differing only in case is not really a typo, and is named outright
    /// rather than scored — a candidate that merely scores well must not beat
    /// the one that is the same word.
    #[test]
    fn case_alone_is_named_outright() {
        let found = names(&["staging", "stagingx"]);
        assert_eq!(closest("STAGING", &found).as_deref(), Some("staging"));
        assert_eq!(closest("Staging", &found).as_deref(), Some("staging"));
    }

    /// Below the threshold a suggestion is noise, and inventing one would send
    /// the reader to a name they never meant.
    #[test]
    fn nothing_close_is_not_guessed_at() {
        let found = names(&["prod", "staging"]);
        for wanted in ["qa", "x", "development", ""] {
            assert_eq!(closest(wanted, &found), None, "{wanted:?}");
        }
        assert_eq!(closest("prod", &[]), None);
    }

    /// When several are close, the closest wins rather than the first seen.
    #[test]
    fn the_best_candidate_wins_not_the_first() {
        let found = names(&["staging-old", "staging"]);
        assert_eq!(closest("stagin", &found).as_deref(), Some("staging"));
        let reversed = names(&["staging", "staging-old"]);
        assert_eq!(closest("stagin", &reversed).as_deref(), Some("staging"));
    }

    #[test]
    fn a_message_carries_the_suggestion_when_there_is_one() {
        assert_eq!(
            no_such(
                "shop has no environment named",
                "stging",
                &names(&["staging"])
            ),
            r#"shop has no environment named "stging" — did you mean "staging"?"#
        );
    }

    /// Nothing close enough to suggest, so the names themselves are the answer.
    #[test]
    fn a_message_falls_back_to_naming_them_all() {
        assert_eq!(
            no_such(
                "shop has no environment named",
                "qa",
                &names(&["prod", "staging"])
            ),
            r#"shop has no environment named "qa" — it has prod, staging"#
        );
    }

    /// An empty list is its own sentence: "it has " followed by nothing would
    /// read as a rendering bug, and there is genuinely nothing to suggest.
    #[test]
    fn a_message_says_so_when_there_was_nothing_to_choose_from() {
        assert_eq!(
            no_such("shop has no environment named", "prod", &[]),
            r#"shop has no environment named "prod", and none were found"#
        );
    }

    /// The name is quoted, so trailing whitespace or an empty name is visible
    /// rather than silently vanishing into the sentence.
    #[test]
    fn the_wanted_name_is_quoted() {
        let found = names(&["prod"]);
        assert!(no_such("no env named", "pr od ", &found).contains(r#""pr od ""#));
        assert!(no_such("no env named", "", &found).contains(r#""""#));
    }
}
