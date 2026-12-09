//! Strongly-typed values for well-known settings.

use serde::Deserialize;

/// How `encore run` opens the local development dashboard in a browser.
///
/// Deserializes the `run.dashboard.browser` setting, so callers can read a
/// validated value (`settings.get::<Browser>("run.dashboard.browser")`) instead
/// of a raw string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Browser {
    /// Open the dashboard automatically (the default).
    #[default]
    Auto,
    /// Always open the dashboard.
    Always,
    /// Never open the dashboard.
    Never,
}

/// An editor or agent that Encore can write instruction files for.
///
/// Deserializes an entry of the `bootstrap.llm-rules` setting, and parses a
/// `--llm-rules` value via [`FromStr`], so the flag and the setting cannot drift
/// apart into two spellings of the same choice.
///
/// The names match the Go CLI's, which is the only reason they are not spelled
/// the way each tool spells itself: someone with `agentsmd` in a script should
/// not have to rewrite it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmRules {
    /// Write nothing. The default, and what a non-interactive run gets.
    #[default]
    None,
    /// `AGENTS.md` (<https://agents.md>).
    AgentsMd,
    /// Cursor.
    Cursor,
    /// Claude Code.
    ClaudeCode,
    /// VS Code / GitHub Copilot.
    VsCode,
    /// Zed.
    Zed,
}

impl LlmRules {
    /// Every choice a user can make, `None` included.
    pub const ALL: &'static [LlmRules] = &[
        LlmRules::None,
        LlmRules::AgentsMd,
        LlmRules::Cursor,
        LlmRules::ClaudeCode,
        LlmRules::VsCode,
        LlmRules::Zed,
    ];

    /// The value's spelling in a flag or a settings file.
    pub fn as_str(self) -> &'static str {
        match self {
            LlmRules::None => "none",
            LlmRules::AgentsMd => "agentsmd",
            LlmRules::Cursor => "cursor",
            LlmRules::ClaudeCode => "claudecode",
            LlmRules::VsCode => "vscode",
            LlmRules::Zed => "zed",
        }
    }

    /// The tool's own name, for a listing a person reads.
    pub fn display_name(self) -> &'static str {
        match self {
            LlmRules::None => "None",
            LlmRules::AgentsMd => "AGENTS.md",
            LlmRules::Cursor => "Cursor",
            LlmRules::ClaudeCode => "Claude Code",
            LlmRules::VsCode => "VS Code",
            LlmRules::Zed => "Zed",
        }
    }
}

impl std::fmt::Display for LlmRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error from parsing a `--llm-rules` value.
#[derive(Debug, thiserror::Error)]
#[error("unknown value {value:?}, expected one of: {}", LlmRules::ALL.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", "))]
pub struct UnknownLlmRules {
    value: String,
}

impl std::str::FromStr for LlmRules {
    type Err = UnknownLlmRules;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        LlmRules::ALL
            .iter()
            .copied()
            .find(|r| r.as_str() == s)
            .ok_or_else(|| UnknownLlmRules {
                value: s.to_string(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_round_trips_through_its_spelling() {
        for &rules in LlmRules::ALL {
            assert_eq!(rules.as_str().parse::<LlmRules>().unwrap(), rules);
        }
    }

    #[test]
    fn the_settings_spelling_is_the_flag_spelling() {
        // One name per choice, so `bootstrap.llm-rules = ["agentsmd"]` and
        // `--llm-rules agentsmd` cannot mean different things.
        for &rules in LlmRules::ALL {
            let from_settings: LlmRules =
                serde_json::from_str(&format!("\"{}\"", rules.as_str())).unwrap();
            assert_eq!(from_settings, rules);
        }
    }

    #[test]
    fn an_unknown_value_lists_the_known_ones() {
        let err = "emacs".parse::<LlmRules>().unwrap_err().to_string();
        for &rules in LlmRules::ALL {
            assert!(err.contains(rules.as_str()), "{err}");
        }
    }

    #[test]
    fn none_is_the_default() {
        assert_eq!(LlmRules::default(), LlmRules::None);
    }
}
