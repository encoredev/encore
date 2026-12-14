//! Asking, when there is a terminal to ask on.
//!
//! Three rules, and they are the reason this is a trait rather than a handful of
//! `dialoguer` calls at the point of use:
//!
//! * **Only on a terminal.** Nothing here runs unless stdin is a TTY. A prompt
//!   an agent cannot see is a hang, and a hang is the worst failure a bootstrap
//!   command has.
//! * **Never the only way.** Every question has a flag that answers it, so a
//!   declined or impossible prompt falls back to the error naming that flag
//!   rather than to a guess.
//! * **Only for what cannot be worked out.** Which editor someone uses is not
//!   derivable. Which package manager to run is, so it is not asked.
//!
//! The trait exists so the *decision* logic — when a question is asked, what
//! happens to the answer — is testable without a terminal. [`Silent`] is what a
//! pipe gets, and the tests use a scripted double.

use std::path::Path;

use encore_lib::settings::LlmRules;
use encore_platform::app_templates::AppTemplate;

use super::examples::{self, Start};
use crate::term::{Answer, theme, unanswered};

/// The questions a bootstrap command may need answered.
///
/// Every method returns `None` for "not answered", whatever the reason — no
/// terminal, the user pressed escape, the terminal broke. The caller turns that
/// into the error that names the flag, so the three cases converge on the one
/// piece of advice that helps.
pub trait Ask {
    /// Whether questions are put at all: a terminal is asked, a pipe isn't.
    fn interactive(&self) -> bool;

    /// What to call the app.
    fn name(&self) -> Option<String>;

    /// Whether to start from one of `templates` or empty.
    fn starting_point(&self, templates: &[AppTemplate]) -> Option<Start>;

    /// Whether to create an empty app, since the example apps could not be
    /// listed for `problem`.
    fn empty_instead(&self, problem: &str) -> bool;

    /// Which agent instruction files to write. An empty vec is a real answer:
    /// it means the user chose `none`.
    fn llm_rules(&self) -> Option<Vec<LlmRules>>;

    /// Whether to save `tools` as `bootstrap.llm-rules`, so the question is
    /// asked once rather than for every app.
    fn remember_llm_rules(&self, tools: &[LlmRules]) -> bool;

    /// Offer optional user-level integrations after the app is ready.
    fn agent_setup(&self, root: &Path, tools: &[LlmRules], prompt: bool);
}

/// Answers nothing. What a pipe, a CI job, and an agent get.
pub struct Silent;

impl Ask for Silent {
    fn interactive(&self) -> bool {
        false
    }
    fn name(&self) -> Option<String> {
        None
    }
    fn starting_point(&self, _templates: &[AppTemplate]) -> Option<Start> {
        None
    }
    fn empty_instead(&self, _problem: &str) -> bool {
        false
    }
    fn llm_rules(&self) -> Option<Vec<LlmRules>> {
        None
    }
    fn remember_llm_rules(&self, _tools: &[LlmRules]) -> bool {
        false
    }
    fn agent_setup(&self, _root: &Path, _tools: &[LlmRules], _prompt: bool) {}
}

/// Asks on the terminal.
pub struct Terminal;

/// Whether there is a terminal to ask on; see [`crate::term::interactive`].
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

    fn starting_point(&self, templates: &[AppTemplate]) -> Option<Start> {
        let labels: Vec<String> = std::iter::once("No, empty app".to_owned())
            .chain(templates.iter().map(examples::label))
            .collect();
        match dialoguer::Select::with_theme(&theme())
            .with_prompt("Start from a template?")
            .items(&labels)
            // The first example, since someone new to Encore is best served by one.
            .default(usize::from(!templates.is_empty()))
            .interact_opt()
        {
            Ok(Some(0)) => Some(Start::Empty),
            Ok(Some(index)) => templates
                .get(index - 1)
                .map(|t| Start::Template(t.id.clone())),
            Ok(None) => None,
            Err(err) => unanswered("starting_point", err),
        }
    }

    fn empty_instead(&self, problem: &str) -> bool {
        eprintln!("Couldn't load the templates: {problem}");
        crate::term::confirm_expecting_yes("empty_instead", "Create an empty app instead?")
            == Answer::Yes
    }

    fn name(&self) -> Option<String> {
        match dialoguer::Input::<String>::with_theme(&theme())
            .with_prompt("App name")
            // Validated here as well as after, so a rejected name is corrected
            // in place instead of ending the command.
            .validate_with(|input: &String| super::check_name(input).map_err(|err| err.to_string()))
            .interact_text()
        {
            Ok(name) => Some(name),
            Err(err) => unanswered("name", err),
        }
    }

    fn llm_rules(&self) -> Option<Vec<LlmRules>> {
        // Multi-select because `AGENTS.md` alongside a tool-specific file is a
        // normal answer, and because the flag is repeatable — the picker should
        // not be able to express less than the flag can.
        let choices: Vec<LlmRules> = LlmRules::ALL
            .iter()
            .copied()
            .filter(|t| *t != LlmRules::None)
            .collect();
        let labels: Vec<&str> = choices
            .iter()
            .map(|t| match t {
                LlmRules::AgentsMd => "AGENTS.md (Codex and other agents)",
                _ => t.display_name(),
            })
            .collect();

        eprintln!(
            "Select your agent for project instructions and recommended Encore skills and local MCP setup."
        );
        match dialoguer::MultiSelect::with_theme(&theme())
            .with_prompt("Agent instruction files (space to select, enter to skip)")
            .items(&labels)
            .interact_opt()
        {
            // Nothing selected is a real answer — `none` — and it is what enter
            // gives you, so declining costs one keystroke.
            Ok(Some(indexes)) => Some(
                indexes
                    .into_iter()
                    .filter_map(|i| choices.get(i).copied())
                    .collect(),
            ),
            Ok(None) => None,
            Err(err) => unanswered("llm_rules", err),
        }
    }

    fn agent_setup(&self, root: &Path, tools: &[LlmRules], prompt: bool) {
        super::agent_setup::offer(root, tools, prompt);
    }

    fn remember_llm_rules(&self, tools: &[LlmRules]) -> bool {
        // Not asked for `none`: saving "write nothing" is indistinguishable from
        // the default, so the question would buy the user nothing.
        if tools.is_empty() {
            return false;
        }
        let names: Vec<&str> = tools.iter().map(|t| t.as_str()).collect();
        // Not saving is the harmless answer: the choice still applies to this
        // app either way.
        crate::term::confirm(
            "remember_llm_rules",
            &format!(
                "Always use {}? (saves bootstrap.llm-rules)",
                names.join(", ")
            ),
        ) == Answer::Yes
    }
}

/// Saves `tools` as the user's `bootstrap.llm-rules`.
///
/// User level rather than app level: the answer is about the person, so the next
/// app should not have to ask again. Written through `SettingsFile`, which is
/// `toml_edit`-backed, so an existing settings file keeps its comments and its
/// key order.
/// Four distinct error types reach this, and no caller branches on which — the
/// answer to every one is the same warning. `anyhow` is the shape for that: it
/// keeps each error as a cause rather than flattening it to text here, so the
/// message can still say *which* step failed and why.
pub fn save_llm_rules(tools: &[LlmRules]) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;
    use encore_lib::settings::{SettingsEnv, SettingsFile, SettingsNamePathBuf, SettingsSource};

    let path = SettingsEnv::from_environment()
        .new_user_settings_path()
        .context("could not determine user settings directory")?;

    let mut file = SettingsFile::load_or_empty(SettingsSource::User, path.clone())
        .with_context(|| format!("reading {}", path.display()))?;

    let name: SettingsNamePathBuf = "bootstrap.llm-rules"
        .parse()
        .context("bootstrap.llm-rules is not a valid setting name")?;
    let values: toml_edit::Array = tools.iter().map(|t| t.as_str()).collect();
    file.set_value(&name, values)
        .context("setting bootstrap.llm-rules")?;
    file.save()
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
pub(super) mod test_double {
    use super::*;
    use std::cell::RefCell;

    /// An [`Ask`] with the answers written down in advance.
    ///
    /// Records what was asked, so a test can assert that a question was *not*
    /// put — which is most of what matters here.
    #[derive(Default)]
    pub struct Scripted {
        pub interactive: bool,
        pub name: Option<String>,
        pub start: Option<Start>,
        pub empty_instead: bool,
        pub llm_rules: Option<Vec<LlmRules>>,
        pub remember: bool,
        pub asked: RefCell<Vec<&'static str>>,
    }

    impl Scripted {
        pub fn asked(&self, what: &str) -> bool {
            self.asked.borrow().contains(&what)
        }
    }

    impl Ask for Scripted {
        fn interactive(&self) -> bool {
            self.interactive
        }
        fn name(&self) -> Option<String> {
            self.asked.borrow_mut().push("name");
            self.name.clone()
        }
        fn starting_point(&self, _templates: &[AppTemplate]) -> Option<Start> {
            self.asked.borrow_mut().push("starting_point");
            self.start.clone()
        }
        fn empty_instead(&self, _problem: &str) -> bool {
            self.asked.borrow_mut().push("empty_instead");
            self.empty_instead
        }
        fn llm_rules(&self) -> Option<Vec<LlmRules>> {
            self.asked.borrow_mut().push("llm_rules");
            self.llm_rules.clone()
        }
        fn agent_setup(&self, root: &Path, _tools: &[LlmRules], prompt: bool) {
            assert!(root.join("encore.app.json").is_file());
            self.asked
                .borrow_mut()
                .push(if prompt { "agent_setup" } else { "agent_hint" });
        }
        fn remember_llm_rules(&self, _tools: &[LlmRules]) -> bool {
            self.asked.borrow_mut().push("remember_llm_rules");
            self.remember
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::llm_rules;
    use super::*;

    #[test]
    fn silent_answers_nothing() {
        assert!(!Silent.interactive());
        assert_eq!(Silent.name(), None);
        assert_eq!(Silent.starting_point(&[]), None);
        assert!(!Silent.empty_instead("offline"));
        assert_eq!(Silent.llm_rules(), None);
        assert!(!Silent.remember_llm_rules(&[LlmRules::AgentsMd]));
    }

    #[test]
    fn the_rules_picker_offers_every_tool_except_none() {
        // `none` is not an item because selecting nothing already means it.
        let offered = LlmRules::ALL
            .iter()
            .filter(|t| **t != LlmRules::None)
            .count();
        assert_eq!(offered, LlmRules::ALL.len() - 1);
        assert!(llm_rules::listing().contains("none"));
    }
}
