//! Who runs a CLI command: a person at a terminal, a coding agent, CI, a
//! script, or the daemon on someone's behalf.
//!
//! Every event a client command sends says so, as `driver`, and names the
//! agent as `agent` when it is one we recognise. The daemon's own events do
//! not: its environment is whichever shell happened to start it, so the
//! events it sends say who asked for the work themselves (see `via` on them).

use super::Properties;

/// Who runs this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Driver {
    /// A command the daemon ran as a job, for an MCP tool or the dev dash.
    Daemon,
    /// A coding agent's shell.
    Agent(Agent),
    /// A CI run.
    Ci,
    /// Someone at a terminal.
    Terminal,
    /// Anything else: a script, a pipe, an editor task.
    Script,
}

/// A coding agent, from the variables it sets for the commands it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Agent {
    ClaudeCode,
    Codex,
    GeminiCli,
    Cursor,
}

impl Driver {
    /// The driver from the environment and whether stdin is a terminal.
    ///
    /// An agent comes before CI, since an agent in a CI job (a review bot, say)
    /// is still an agent; and both before the terminal, since agents give
    /// their commands a pseudo-terminal too.
    pub(super) fn detect(var: impl Fn(&str) -> Option<String>, terminal: bool) -> Driver {
        let set = |name: &str| var(name).is_some_and(|value| !value.is_empty());
        if set(crate::agent_hint::DAEMON_JOB) {
            Driver::Daemon
        } else if set("CLAUDECODE") {
            Driver::Agent(Agent::ClaudeCode)
        } else if set("CODEX_THREAD_ID") || set("CODEX_SANDBOX") {
            Driver::Agent(Agent::Codex)
        } else if set("GEMINI_CLI") {
            Driver::Agent(Agent::GeminiCli)
        } else if set("CURSOR_AGENT") {
            Driver::Agent(Agent::Cursor)
        } else if var("CI").is_some_and(|value| !value.is_empty() && value != "false") {
            Driver::Ci
        } else if terminal {
            Driver::Terminal
        } else {
            Driver::Script
        }
    }

    /// What every event this process sends says about it.
    pub(super) fn properties(self) -> Properties {
        let mut properties = Properties::new();
        let driver = match self {
            Driver::Daemon => "daemon",
            Driver::Agent(_) => "agent",
            Driver::Ci => "ci",
            Driver::Terminal => "terminal",
            Driver::Script => "script",
        };
        properties.insert("driver".to_owned(), driver.into());
        if let Driver::Agent(agent) = self {
            let agent = match agent {
                Agent::ClaudeCode => "claude_code",
                Agent::Codex => "codex",
                Agent::GeminiCli => "gemini_cli",
                Agent::Cursor => "cursor",
            };
            properties.insert("agent".to_owned(), agent.into());
        }
        properties
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(vars: &[(&str, &str)], terminal: bool) -> Driver {
        Driver::detect(
            |name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            },
            terminal,
        )
    }

    #[test]
    fn tells_the_drivers_apart() {
        assert_eq!(detect(&[], true), Driver::Terminal);
        assert_eq!(detect(&[], false), Driver::Script);
        assert_eq!(detect(&[("CI", "true")], false), Driver::Ci);
        assert_eq!(detect(&[("CI", "false")], true), Driver::Terminal);
        assert_eq!(
            detect(&[("CLAUDECODE", "1")], true),
            Driver::Agent(Agent::ClaudeCode)
        );
        assert_eq!(
            detect(&[("CODEX_SANDBOX", "seatbelt")], false),
            Driver::Agent(Agent::Codex)
        );
        assert_eq!(
            detect(&[("GEMINI_CLI", "1")], true),
            Driver::Agent(Agent::GeminiCli)
        );
        assert_eq!(
            detect(&[("CURSOR_AGENT", "1")], true),
            Driver::Agent(Agent::Cursor)
        );
    }

    #[test]
    fn an_agent_in_ci_is_an_agent() {
        assert_eq!(
            detect(&[("CI", "true"), ("CLAUDECODE", "1")], false),
            Driver::Agent(Agent::ClaudeCode)
        );
    }

    #[test]
    fn a_daemon_job_is_the_daemon_whoever_started_it() {
        assert_eq!(
            detect(
                &[(crate::agent_hint::DAEMON_JOB, "1"), ("CLAUDECODE", "1")],
                true
            ),
            Driver::Daemon
        );
    }

    #[test]
    fn names_the_agent_only_for_an_agent() {
        let agent = Driver::Agent(Agent::Codex).properties();
        assert_eq!(agent["driver"], "agent");
        assert_eq!(agent["agent"], "codex");
        let terminal = Driver::Terminal.properties();
        assert_eq!(terminal["driver"], "terminal");
        assert!(!terminal.contains_key("agent"));
    }
}
