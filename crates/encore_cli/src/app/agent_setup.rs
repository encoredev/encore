//! Optional user-level setup. Only the agent's own CLI or the interactive
//! skills installer writes anything, after the user selects its command.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::Command;

use encore_lib::settings::LlmRules;
use serde_json::Value;

use crate::agent_hint::Agent;
use crate::term;

const SKILLS: &[&str] = &["npx", "skills", "add", "encoredev/skills", "-g"];
const MANUAL: &str =
    "If your agent lacks Encore, add `encore mcp` as a user-level stdio server named encore.";
const DOCS: &str = "https://encore.dev/docs/ai-integration";

struct Homes {
    user: PathBuf,
    codex: PathBuf,
    claude: PathBuf,
}

impl Homes {
    fn detect() -> Option<Self> {
        let user = dirs::home_dir()?;
        let dir = |key, default| {
            std::env::var_os(key)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| user.join(default))
        };
        Some(Self {
            codex: dir("CODEX_HOME", ".codex"),
            claude: dir("CLAUDE_CONFIG_DIR", ".claude"),
            user,
        })
    }

    fn has_skills(&self, root: &Path, tools: &[LlmRules]) -> bool {
        // The installer can symlink a shared install into agent-specific
        // directories. A subset is a valid choice too.
        let installed = |dir: &Path| {
            std::fs::read_dir(dir.join("skills")).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry.file_name().to_string_lossy().starts_with("encore-")
                        && entry.path().join("SKILL.md").is_file()
                })
            })
        };
        let in_project = |name: &str| root.ancestors().any(|dir| installed(&dir.join(name)));
        let shared = installed(&self.user.join(".agents")) || in_project(".agents");
        let has = |tool: &LlmRules| match tool {
            LlmRules::ClaudeCode => installed(&self.claude) || in_project(".claude"),
            LlmRules::AgentsMd => shared || installed(&self.codex) || in_project(".codex"),
            LlmRules::Cursor => {
                shared || installed(&self.user.join(".cursor")) || in_project(".cursor")
            }
            LlmRules::VsCode => {
                shared || installed(&self.user.join(".copilot")) || in_project(".github")
            }
            LlmRules::Zed => shared,
            LlmRules::None => false,
        };
        // A plain init in an existing app may have no editor preference.
        if tools.is_empty() {
            LlmRules::ALL.iter().any(has)
        } else {
            tools.iter().all(has)
        }
    }

    // Reading the files avoids launching an agent or connecting to any of
    // its servers during discovery. Never offer an add on an uncertain read.
    fn has_mcp(&self, root: &Path, agent: Agent) -> Result<bool, ()> {
        let (user, project) = match agent {
            Agent::Codex => (self.codex.join("config.toml"), ".codex/config.toml"),
            Agent::ClaudeCode => {
                let config = self.claude.join(".claude.json");
                let user = if config.try_exists().map_err(|_| ())? {
                    config
                } else {
                    self.user.join(".claude.json")
                };
                (user, ".mcp.json")
            }
        };
        let mut files = std::iter::once(user).chain(root.ancestors().map(|dir| dir.join(project)));
        files.try_fold(false, |found, path| {
            // Project config can come from an arbitrary checkout. Never read
            // a pipe, device, or unbounded file to decide what to suggest.
            match std::fs::metadata(&path) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(found),
                Ok(meta) if meta.is_file() && meta.len() <= 8 * 1024 * 1024 => {}
                _ => return Err(()),
            }
            let text = std::fs::read_to_string(path).map_err(|_| ())?;
            let config: Value = match agent {
                Agent::Codex => toml_edit::de::from_str(&text).map_err(|_| ())?,
                Agent::ClaudeCode => serde_json::from_str(&text).map_err(|_| ())?,
            };
            let mut configured = local_server(&config)?;
            // Claude Code also stores local-scope servers by project path.
            if let Some(projects) = config.get("projects").and_then(Value::as_object) {
                for dir in root.ancestors() {
                    if let Some(project) = projects.get(dir.to_string_lossy().as_ref()) {
                        configured |= local_server(project)?;
                    }
                }
            }
            Ok(found || configured)
        })
    }
}

/// A differently named server can already run `encore mcp`. A conflicting
/// name, disabled server or legacy transport needs a user's review.
fn local_server(config: &Value) -> Result<bool, ()> {
    let Some(servers) = config
        .get("mcp_servers")
        .or_else(|| config.get("mcpServers"))
    else {
        return Ok(false);
    };
    let mut found = false;
    for (name, server) in servers.as_object().ok_or(())? {
        let command = server["command"].as_str().unwrap_or_default();
        let encore = Path::new(command)
            .file_stem()
            .is_some_and(|s| s == "encore");
        if encore
            && server["args"] == serde_json::json!(["mcp"])
            && server["enabled"] != false
            && server["disabled"] != true
        {
            found = true;
        } else if encore
            || matches!(name.as_str(), "encore" | "encore-cloud")
            || server["url"]
                .as_str()
                .is_some_and(|url| url.contains("api.encore.dev/mcp") || url.contains(":9400/mcp"))
        {
            return Err(());
        }
    }
    Ok(found)
}

#[derive(Default)]
struct Setup {
    commands: Vec<&'static [&'static str]>,
    notes: Vec<String>,
}

fn plan(homes: &Homes, root: &Path, tools: &[LlmRules], available: impl Fn(&str) -> bool) -> Setup {
    let mut setup = Setup::default();
    if !homes.has_skills(root, tools) {
        setup.commands.push(SKILLS);
    }
    let mut clients = false;
    for (agent, tool) in [
        (Agent::Codex, LlmRules::AgentsMd),
        (Agent::ClaudeCode, LlmRules::ClaudeCode),
    ] {
        let command = agent.setup_command();
        if !(tools.contains(&tool) || tools.is_empty() && available(command[0])) {
            continue;
        }
        clients = true;
        match homes.has_mcp(root, agent) {
            Ok(true) => {}
            Ok(false) => setup.commands.push(command),
            Err(()) => setup.notes.push(format!(
                "Review {} MCP settings. Found a conflicting entry or unreadable config.",
                agent.name()
            )),
        }
    }
    if !clients
        || tools
            .iter()
            .any(|tool| matches!(tool, LlmRules::Cursor | LlmRules::VsCode | LlmRules::Zed))
    {
        setup.notes.push(MANUAL.to_string());
    }
    setup
}

pub(super) fn offer(root: &Path, tools: &[LlmRules], prompt: bool) {
    if !io::stderr().is_terminal() || std::env::var_os("CI").is_some() {
        return;
    }
    let Some(homes) = Homes::detect() else {
        eprintln!("We strongly recommend Encore skills and local MCP. See {DOCS}");
        return;
    };
    let available = |bin: &str| which::which(bin).is_ok();
    let setup = plan(&homes, root, tools, available);
    if setup.commands.is_empty() && setup.notes.is_empty() {
        return;
    }

    eprintln!(
        "We strongly recommend Encore skills for SDK guidance and local MCP to inspect your app and run tests."
    );
    let mut choices = Vec::new();
    for command in setup.commands {
        if !available(command[0]) {
            let tool = if command == SKILLS {
                "Node.js for npx"
            } else {
                command[0]
            };
            eprintln!("  Install {tool}, then run `{}`.", command.join(" "));
        } else if prompt {
            choices.push(command);
        } else {
            eprintln!("  {}", command.join(" "));
        }
    }
    for note in setup.notes {
        eprintln!("  {note}");
    }
    eprintln!("Setup guide: {DOCS}");
    if choices.is_empty() {
        return;
    }

    let labels: Vec<_> = choices.iter().map(|cmd| cmd.join(" ")).collect();
    let selected = dialoguer::MultiSelect::with_theme(&term::theme())
        .with_prompt("Run for your user account (Space selects, Enter runs selected, Esc skips)")
        .items(&labels)
        .interact_opt()
        .unwrap_or_else(|err| term::unanswered("agent_setup", err));
    let Some(selected) = selected else { return };
    let mut changed = false;
    for index in selected {
        let command = choices[index];
        // Run outside the app so npx can't resolve a project-local package.
        // Leave the skills installer's agent choices and confirmation intact.
        let result = Command::new(command[0])
            .args(&command[1..])
            .current_dir(&homes.user)
            .status();
        let reason = match result {
            Ok(status) if status.success() => {
                changed = true;
                continue;
            }
            Ok(status) => status.to_string(),
            Err(err) => err.to_string(),
        };
        eprintln!(
            "warning: setup failed ({reason}). Retry with `{}`.",
            labels[index]
        );
    }
    if changed {
        eprintln!("Start a new agent session to pick up changes.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn homes(dir: &Path) -> Homes {
        Homes {
            user: dir.join("home"),
            codex: dir.join("custom-codex"),
            claude: dir.join("custom-claude"),
        }
    }

    fn write(path: PathBuf, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn offers_each_missing_integration_once() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = homes(tmp.path());
        let root = tmp.path().join("app");
        let choices = [LlmRules::AgentsMd, LlmRules::ClaudeCode, LlmRules::AgentsMd];
        let setup = || plan(&homes, &root, &choices, |_| true);
        assert_eq!(
            setup().commands,
            [
                SKILLS,
                Agent::Codex.setup_command(),
                Agent::ClaudeCode.setup_command()
            ]
        );
        write(homes.user.join(".agents/skills/encore-api/SKILL.md"), "");
        write(
            homes.codex.join("config.toml"),
            r#"
            [mcp_servers.my_alias]
            command = "/usr/local/bin/encore"
            args = ["mcp"]
        "#,
        );
        assert_eq!(
            setup().commands,
            [SKILLS, Agent::ClaudeCode.setup_command()]
        );
        write(homes.claude.join("skills/encore-testing/SKILL.md"), "");
        assert_eq!(setup().commands, [Agent::ClaudeCode.setup_command()]);
        let config = homes.claude.join(".claude.json");
        let contents = r#"{"mcpServers":{"encore":{"command":"encore","args":["mcp"]}}}"#;
        write(config.clone(), contents);
        assert!(setup().commands.is_empty());
        assert!(setup().notes.is_empty());
        assert_eq!(fs::read_to_string(config).unwrap(), contents);
    }

    #[test]
    fn existing_app_respects_project_and_local_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = homes(tmp.path());
        let root = tmp.path().join("app");
        write(root.join(".claude/skills/encore-testing/SKILL.md"), "");
        let server =
            serde_json::json!({"mcpServers":{"custom":{"command":"encore","args":["mcp"]}}});
        let config = homes.user.join(".claude.json");
        write(
            config.clone(),
            &serde_json::json!({"projects": {root.to_str().unwrap(): server}}).to_string(),
        );
        let setup = || plan(&homes, &root, &[], |bin| bin == "claude");
        assert!(setup().commands.is_empty());
        fs::remove_file(config).unwrap();
        assert_eq!(setup().commands, [Agent::ClaudeCode.setup_command()]);
        write(root.join(".mcp.json"), &server.to_string());
        assert!(setup().commands.is_empty());
    }

    #[test]
    fn never_offers_to_replace_conflicting_disabled_or_unreadable_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = homes(tmp.path());
        let root = tmp.path().join("app");
        let file = root.join(".codex/config.toml");
        for text in [
            "[broken",
            "[mcp_servers.encore]\ncommand = 'custom'",
            "[mcp_servers.off]\ncommand = 'encore'\nargs = ['mcp']\nenabled = false",
            "[mcp_servers.old]\nurl = 'http://127.0.0.1:9400/mcp'",
        ] {
            write(file.clone(), text);
            let setup = plan(&homes, &root, &[LlmRules::AgentsMd], |_| true);
            assert_eq!(setup.commands, [SKILLS]);
            assert_eq!(setup.notes.len(), 1);
            assert!(setup.notes[0].contains("Codex"));
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }
    }

    #[test]
    fn other_editors_get_manual_stdio_instructions() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = plan(
            &homes(tmp.path()),
            tmp.path(),
            &[LlmRules::Cursor, LlmRules::Zed],
            |_| true,
        );
        assert_eq!(setup.commands, [SKILLS]);
        assert_eq!(setup.notes, [MANUAL]);
    }
}
