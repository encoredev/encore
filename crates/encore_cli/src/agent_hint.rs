//! A hint for a coding agent that runs `encore run`, `encore test` or `encore
//! check` from its shell: the daemon's MCP server (see
//! [`mcp`](crate::daemon::mcp)) does what those commands do as tools, and
//! without a terminal to keep open. An agent that lacks the server is told how
//! the user adds it, to suggest it to them.
//!
//! The hint goes to stderr, before the command's own output: `encore check`'s
//! and `encore test`'s stdout is for their results.

/// Set on child CLI commands launched by the daemon's job registry.
pub(crate) const DAEMON_JOB: &str = "ENCORE_INTERNAL_DAEMON_JOB";

/// A coding agent whose shell we may be running in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Agent {
    ClaudeCode,
    Codex,
}

impl Agent {
    /// The agent, from the variables it sets for the commands it runs: Claude
    /// Code sets `CLAUDECODE`, Codex `CODEX_THREAD_ID`, and `CODEX_SANDBOX` when
    /// sandboxed. An agent started from another's shell inherits that one's
    /// variables too; Claude Code is then the guess.
    fn detect(var: impl Fn(&str) -> Option<String>) -> Option<Agent> {
        let set = |name: &str| var(name).is_some_and(|value| !value.is_empty());
        if set(DAEMON_JOB) {
            None
        } else if set("CLAUDECODE") {
            Some(Agent::ClaudeCode)
        } else if set("CODEX_THREAD_ID") || set("CODEX_SANDBOX") {
            Some(Agent::Codex)
        } else {
            None
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "Claude Code",
            Agent::Codex => "Codex",
        }
    }

    /// The command that adds the server to the agent, for every project.
    pub(crate) fn setup_command(self) -> &'static [&'static str] {
        match self {
            Agent::ClaudeCode => &[
                "claude",
                "mcp",
                "add",
                "--transport",
                "stdio",
                "--scope",
                "user",
                "encore",
                "--",
                "encore",
                "mcp",
            ],
            Agent::Codex => &["codex", "mcp", "add", "encore", "--", "encore", "mcp"],
        }
    }
}

/// Prints the hint to stderr when an agent runs `encore <command>`.
pub fn print(command: &str) {
    let Some(agent) = Agent::detect(|name| std::env::var(name).ok()) else {
        return;
    };
    eprint!("{}", hint(agent, command));
}

fn hint(agent: Agent, command: &str) -> String {
    let name = agent.name();
    let setup = agent.setup_command().join(" ");
    format!(
        "\
hint: you are running `encore {command}` from {name}. Encore includes an MCP
  server for agents that can call endpoints, read logs and traces, run tests,
  query databases, and inspect build errors without keeping a terminal open or
  scraping output. If you have access to the `encore` MCP server tools, prefer
  using them instead of this command. Otherwise, ask the user to configure it
  by running:

    {setup}

  and starting a new {name} session. The same server also serves the Encore
  Cloud tools, which need their own browser authorization on first use (not
  your Encore CLI login); `encore mcp login` grants or changes it.

"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(vars: &[(&str, &str)]) -> Option<Agent> {
        Agent::detect(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn detects_the_agent_from_its_variables() {
        assert_eq!(detect(&[]), None);
        assert_eq!(detect(&[(DAEMON_JOB, "1"), ("CLAUDECODE", "1")]), None);
        assert_eq!(detect(&[(DAEMON_JOB, "1"), ("CODEX_THREAD_ID", "t")]), None);
        assert_eq!(detect(&[("CLAUDECODE", "1")]), Some(Agent::ClaudeCode));
        assert_eq!(detect(&[("CODEX_THREAD_ID", "t-1")]), Some(Agent::Codex));
        assert_eq!(detect(&[("CODEX_SANDBOX", "seatbelt")]), Some(Agent::Codex));
        assert_eq!(detect(&[("CLAUDECODE", "")]), None);
    }

    #[test]
    fn the_hint_names_the_command_and_how_to_set_up() {
        let claude = hint(Agent::ClaudeCode, "run");
        assert!(claude.contains("`encore run` from Claude Code"));
        assert!(
            claude.contains("claude mcp add --transport stdio --scope user encore -- encore mcp")
        );
        let codex = hint(Agent::Codex, "test");
        assert!(codex.contains("codex mcp add encore -- encore mcp"));
    }
}
