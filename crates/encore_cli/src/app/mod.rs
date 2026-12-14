//! `encore app` — creating an Encore app, and adopting a directory as one.
//!
//! Two commands, `new` makes the directory, `init` adopts the one that is already
//! there. Both are local by default. Neither contacts Encore Cloud, needs an
//! account or writes an app id on its own, that is `encore platform link`'s job,
//! and keeping it out of here is what lets an app exist without one. The
//! exception is `--attach`, which runs that link for you; `new` does it before
//! the first commit, so the commit records the app id.
//!
//! Both also make the directory a repository when it is not one already, and
//! both add Encore's ignore rules. Neither is essential to the app working, so
//! neither failing stops the command: the manifest is the deliverable, and a
//! repository is a convenience.

mod agent_setup;
pub(crate) mod examples;
pub mod gitignore;
pub(crate) mod llm_rules;
mod prompt;
pub(crate) mod template;

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;
use encore_lib::manifest::{AppManifest, ManifestError};
use encore_lib::paths::{RootError, find_app_root};
use encore_lib::settings::{
    LlmRules, ResolvedSettings, SettingsGetError, StackedSettings, UnknownLlmRules,
};

use crate::git::{self, GitError};
use crate::platform::link::LinkError;
use crate::report::{self, Hint, Outcome};
use crate::term;
use encore_platform::app_templates::FetchedAppTemplate;
use examples::{AppTemplates, Start};
use prompt::Ask;

/// The `encore app` subcommands.
///
/// Declared in alphabetical order because clap lists them in declaration order,
/// so this is what `encore app --help` shows. Keep new ones in place rather than
/// appending them.
#[derive(Subcommand)]
pub enum AppCommands {
    /// Initialize an Encore app in an existing directory
    ///
    /// Writes `encore.app.json` without modifying your existing code. Use this for
    /// an existing repository, or `encore app new` to start from scratch.
    Init {
        /// Directory to initialize (defaults to the current directory)
        dir: Option<PathBuf>,

        /// Agent instruction files to write: `agentsmd`, `cursor`, `claudecode`, `vscode`, `zed`, or `none` (repeatable)
        ///
        /// Uses `bootstrap.llm-rules` or asks on a terminal. Existing files are
        /// preserved. Pass `none` to skip agent instructions, skills and MCP setup.
        #[arg(long, value_name = "TOOL")]
        llm_rules: Vec<String>,

        /// Link the app to an app on the Encore Platform, as `encore platform link
        /// --attach` does.
        ///
        /// Give its id or slug, as the Platform Dashboard shows it. Logs in
        /// first when you are logged out and there is a terminal to do it on.
        /// Nothing is committed: commit `encore.app.json` before you push.
        #[arg(long, value_name = "APP_ID")]
        attach: Option<String>,
    },

    /// Create a new Encore app
    ///
    /// Creates a new directory for the app (must not already contain files). Run
    /// inside an existing git repository to add the app as a subdirectory.
    // `create` is Encore v1's name for it.
    #[command(alias = "create")]
    New {
        /// App name and directory to create (single directory name, not a path)
        name: Option<String>,

        /// Start from a template, by its ID
        ///
        /// Without it, a terminal is asked whether to start from an example or
        /// empty; anything else gets an empty app. An unknown ID lists the
        /// available ones.
        #[arg(long, value_name = "ID")]
        template: Option<String>,

        /// Agent instruction files to write: `agentsmd`, `cursor`, `claudecode`, `vscode`, `zed`, or `none` (repeatable)
        ///
        /// Uses `bootstrap.llm-rules` or asks on a terminal. Existing files are
        /// preserved. Pass `none` to skip agent instructions, skills and MCP setup.
        #[arg(long, value_name = "TOOL")]
        llm_rules: Vec<String>,

        /// Link the new app to an app on the Encore Platform, as `encore platform link
        /// --attach` does.
        ///
        /// Give its id or slug, as the Platform Dashboard shows it. Logs in
        /// first when you are logged out and there is a terminal to do it on.
        #[arg(long, value_name = "APP_ID")]
        attach: Option<String>,
    },
}

/// Names the available agent tools from their definitions.
static LLM_RULES_HINT: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("--llm-rules takes one of:\n{}", llm_rules::listing()));

/// Where `encore app init` would act, and what it found there.
#[derive(Debug, PartialEq, Eq)]
enum InitTarget {
    /// A directory with no `encore.app.json` above or at it. The manifest goes here.
    Fresh(PathBuf),
    /// Already an Encore app. Plain init leaves the project alone and can
    /// offer to finish setting up the user's coding agent.
    Initialised(PathBuf),
}

/// Why an `encore app` command refused.
///
/// Typed rather than `anyhow` so the hint survives to the top; see
/// [`crate::report`] for why that cannot be recovered from an `anyhow::Error`.
#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error("no such directory: {path}")]
    NoSuchDirectory { path: String },

    #[error("not a directory: {path}")]
    NotADirectory { path: String },

    #[error("{path} is inside the Encore app at {root}")]
    InsideAnApp { path: String, root: String },

    #[error("{path} already exists and is not empty")]
    NotEmpty { path: String },

    #[error("no app name provided")]
    NoName,

    #[error("invalid --llm-rules value")]
    LlmRules(#[from] UnknownLlmRules),

    #[error("could not read the bootstrap.llm-rules setting")]
    Settings(#[from] SettingsGetError),

    #[error("invalid app name {name:?}: {reason}")]
    InvalidName { name: String, reason: &'static str },

    #[error("could not read {path}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    /// The example app could not be listed, fetched or written.
    #[error("{message}")]
    Template { message: String },

    /// There is no template with the ID given. The hint lists the IDs there
    /// are, so it is stored.
    #[error("{message}")]
    NoSuchTemplate { message: String, hint: String },

    /// `--attach` set up the app but could not link it. The hint carries the
    /// command to finish the job, which names the app, so it is stored.
    #[error("set up the app, but could not link it to {id}")]
    Link {
        id: String,
        hint: String,
        #[source]
        source: LinkError,
    },
}

impl AppError {
    /// The error for a link that failed after the app was set up. `cd` is the
    /// directory to run the retry in, when it is not the current one.
    fn link(cd: Option<&Path>, id: &str, source: LinkError) -> Self {
        let retry = match cd {
            Some(dir) => format!(
                "then run `cd {} && encore platform link --attach {id}`",
                dir.display()
            ),
            None => format!("then run `encore platform link --attach {id}`"),
        };
        let hint = match source.hint() {
            Some(hint) => format!("{hint}, {retry}"),
            None => retry,
        };
        AppError::Link {
            id: id.to_owned(),
            hint,
            source,
        }
    }
}

impl Hint for AppError {
    fn hint(&self) -> Option<&str> {
        match self {
            // The rule people trip over, so the hint names the way out rather
            // than restating the rule.
            AppError::InsideAnApp { .. } => {
                Some("an Encore app cannot contain another; run this outside that app")
            }
            AppError::NotEmpty { .. } => Some(
                "choose a different name, or run `encore app init` \
                 to initialize the existing directory",
            ),
            AppError::NoName => Some("provide an app name: `encore app new <name>`"),
            AppError::LlmRules(_) => Some(&LLM_RULES_HINT),
            AppError::NoSuchDirectory { .. } => Some(
                "use `encore app init` for an existing directory, or `encore app new` to create one",
            ),
            // A manifest that appeared between the check and the write. Rare,
            // and re-running is genuinely the right move.
            AppError::Manifest(ManifestError::Exists { .. }) => {
                Some("run `encore app init` again to inspect the existing app")
            }
            // Inside or at an Encore v1 app, most of all, which says how to
            // get out of it.
            AppError::Root(err) => err.hint(),
            AppError::Link { hint, .. } => Some(hint),
            AppError::Template { .. } => Some(
                "check the template's ID and your connection and run it again, \
                 or leave out --template for an empty app",
            ),
            AppError::NoSuchTemplate { hint, .. } => Some(hint),
            AppError::InvalidName { .. }
            | AppError::NotADirectory { .. }
            | AppError::Io { .. }
            | AppError::Manifest(_)
            | AppError::Settings(_) => None,
        }
    }
}

/// Runs an `encore app` subcommand.
pub fn run(cmd: AppCommands) -> Result<()> {
    let cwd = std::env::current_dir().context("get current directory")?;
    let ask = prompt::asking();
    let settings = settings_for(&cwd);
    let templates = examples::PlatformTemplates::default();
    let mut created = Created::default();
    let result = execute_noting(&cwd, cmd, ask.as_ref(), &settings, &templates, &mut created);
    crate::telemetry::send_sync("app.create", created.properties("cli", result.is_ok()));
    match result {
        Ok(outcome) => {
            println!("{}", outcome.report);
            for warning in &outcome.warnings {
                eprintln!("warning: {warning}");
            }
            Ok(())
        }
        Err(err) => report::fail(&err),
    }
}

/// Bootstrap a local app from the daemon without prompting or attaching a cloud app.
pub(crate) fn bootstrap_local(dir: &Path, new_name: Option<String>) -> Result<Outcome> {
    let mut prefix = PathBuf::new();
    for component in dir.components() {
        prefix.push(component);
        if matches!(component, std::path::Component::Normal(_)) {
            reject_symlink(&prefix)?;
        }
    }
    if let Some(name) = &new_name {
        check_name(name)?;
        reject_symlink(&dir.join(name))?;
    }
    let cmd = match new_name {
        Some(name) => AppCommands::New {
            name: Some(name),
            template: None,
            llm_rules: vec![],
            attach: None,
        },
        None => AppCommands::Init {
            dir: None,
            llm_rules: vec![],
            attach: None,
        },
    };
    // Silent and without --template, so no template is listed or fetched.
    let templates = examples::PlatformTemplates::default();
    let mut created = Created::default();
    let result = execute_noting(
        dir,
        cmd,
        &prompt::Silent,
        &settings_for(dir),
        &templates,
        &mut created,
    );
    // From the daemon, which keeps running: no need to wait for it.
    crate::telemetry::send("app.create", created.properties("mcp", result.is_ok()));
    Ok(result?)
}

/// Bootstrap may write only inside the selected directory.
fn reject_symlink(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if is_link(&meta) => Err(std::io::Error::other(format!(
            "refusing to write through symlink {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Directory junctions are reparse points too.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// What the `app.create` event says about an `encore app new` or `init`,
/// noted as the command goes, so that a failure partway still says how far it
/// got.
///
/// Named as in the Go CLI's event where it has the same thing (`template`,
/// `lang`, `error`), so one query covers both.
#[derive(Debug, Default, PartialEq, Eq)]
struct Created {
    /// `template` or `empty` for `new`, `init` for `init`; unset when the
    /// command failed before it was known.
    source: Option<&'static str>,
    /// The template's id.
    template: Option<String>,
    /// The template's languages, the main one first. Nothing for `init`: what
    /// an existing repository is written in would take reading its files,
    /// which telemetry promises not to do.
    langs: Vec<String>,
    /// Whether the app went into a directory already under version control:
    /// an existing repository, as opposed to one the command started.
    in_repository: bool,
    /// Whether `init` found an Encore app there already, and did nothing.
    already_an_app: bool,
    /// Whether `--attach` asked to link it to an app on Encore Cloud. Whether
    /// that worked is `error`: a link that fails fails the command.
    attach: bool,
    /// The agent instruction files written, by the flag, the setting or the
    /// picker.
    llm_rules: Vec<&'static str>,
}

impl Created {
    fn note_llm_rules(&mut self, tools: &[LlmRules]) {
        self.llm_rules = tools.iter().map(|tool| tool.as_str()).collect();
    }

    /// The event's properties: `via` is `cli` or `mcp`, and `ok` whether the
    /// command succeeded.
    fn properties(&self, via: &str, ok: bool) -> crate::telemetry::Properties {
        let serde_json::Value::Object(properties) = serde_json::json!({
            "source": self.source,
            "template": self.template,
            "lang": self.langs.first(),
            "langs": self.langs,
            "in_repository": self.in_repository,
            "already_an_app": self.already_an_app,
            "attach": self.attach,
            "llm_rules": self.llm_rules,
            "via": via,
            "error": !ok,
        }) else {
            unreachable!("an object literal");
        };
        properties
    }
}

/// Whether `dir` is in a repository already, of any version control system.
fn under_version_control(dir: &Path) -> bool {
    git::VCS_MARKERS
        .iter()
        .any(|marker| git::has_ancestor(dir, marker))
}

/// The settings the saved preferences are read from: the app's when `cwd` is
/// inside one, otherwise the user's own.
///
/// Falls back to the built-in defaults, which hold no preference, so unreadable
/// settings leave the question to be asked rather than answered.
fn settings_for(cwd: &Path) -> ResolvedSettings {
    ResolvedSettings::for_app(cwd)
        .or_else(|_| ResolvedSettings::for_user())
        .unwrap_or_else(|err| {
            tracing::debug!(error = %err, "no readable settings");
            ResolvedSettings::from_stack(StackedSettings::with_defaults())
        })
}

/// [`execute_noting`], for the tests that don't look at what it noted.
#[cfg(test)]
fn execute_with(
    cwd: &Path,
    cmd: AppCommands,
    ask: &dyn Ask,
    settings: &ResolvedSettings,
    templates: &dyn AppTemplates,
) -> Result<Outcome, AppError> {
    execute_noting(cwd, cmd, ask, settings, templates, &mut Created::default())
}

/// Performs the subcommand, returning what to print on success, and noting in
/// `created` what telemetry is told about it.
///
/// Takes the working directory and the settings rather than reading either, so
/// the whole of this is reachable from a test without touching the process's own
/// cwd or the machine's settings files.
fn execute_noting(
    cwd: &Path,
    cmd: AppCommands,
    ask: &dyn Ask,
    settings: &ResolvedSettings,
    templates: &dyn AppTemplates,
    created: &mut Created,
) -> Result<Outcome, AppError> {
    match cmd {
        AppCommands::Init {
            dir,
            llm_rules,
            attach,
        } => {
            created.source = Some("init");
            created.attach = attach.is_some();
            let (path, mut outcome, tools) = match resolve_init(cwd, dir.as_deref())? {
                InitTarget::Initialised(path) => {
                    created.already_an_app = true;
                    let mut outcome =
                        Outcome::new(format!("{} is already an Encore app", path.display()));
                    // Plain init never writes rules in an existing app. It can
                    // still offer user-level setup without changing the app.
                    let tools = if llm_rules.is_empty() {
                        settings
                            .bootstrap_llm_rules_preference()
                            .unwrap_or_default()
                    } else {
                        let (tools, _) = resolve_llm_rules(&llm_rules, settings, ask)?;
                        created.note_llm_rules(&tools);
                        add_llm_rules(&path, &tools, &mut outcome);
                        Some(tools)
                    };
                    (path, outcome, tools)
                }
                InitTarget::Fresh(path) => {
                    // Before `init` makes it a repository, and adds files.
                    created.in_repository = under_version_control(&path);
                    // Resolved before anything is written, so a typo in the flag
                    // fails before the directory has been changed.
                    let (tools, remember) = resolve_llm_rules(&llm_rules, settings, ask)?;
                    created.note_llm_rules(&tools);
                    let mut outcome = init(&path, &tools)?;
                    remember_llm_rules(remember, &tools, &mut outcome);
                    (path, outcome, Some(tools))
                }
            };
            if let Some(id) = attach {
                attach_after_init(&path, dir.as_deref(), &id, &mut outcome)?;
            }
            offer_agent_setup(ask, &path, tools.as_deref(), &llm_rules);
            Ok(outcome)
        }
        AppCommands::New {
            name,
            template,
            llm_rules,
            attach,
        } => {
            // Refused before anything is asked: questions followed by
            // "you cannot do this here" wastes the answers and the user's time.
            ensure_not_nested(cwd)?;
            created.attach = attach.is_some();
            created.in_repository = under_version_control(cwd);

            let name = match name {
                Some(name) => name,
                None => ask.name().ok_or(AppError::NoName)?,
            };
            let target = resolve_new(cwd, Some(&name))?;
            // Fetched before anything is written, so a failure leaves nothing behind.
            let template = resolve_start(template, ask, templates)?;
            match &template {
                Some(fetched) => {
                    created.source = Some("template");
                    created.template = Some(fetched.template.id.clone());
                    created.langs = fetched.template.langs.clone();
                }
                None => created.source = Some("empty"),
            }
            let (tools, remember) = resolve_llm_rules(&llm_rules, settings, ask)?;
            created.note_llm_rules(&tools);

            let mut outcome = new(&target, &name, &tools, attach.as_deref(), template.as_ref())?;
            remember_llm_rules(remember, &tools, &mut outcome);
            offer_agent_setup(ask, &target, Some(&tools), &llm_rules);
            Ok(outcome)
        }
    }
}

/// A flag can select files without enrolling the user in another prompt.
/// An empty choice (including a saved `none`) skips agent setup altogether.
fn offer_agent_setup(ask: &dyn Ask, root: &Path, tools: Option<&[LlmRules]>, flags: &[String]) {
    if ask.interactive() && tools != Some(&[]) {
        ask.agent_setup(root, tools.unwrap_or_default(), flags.is_empty());
    }
}

/// Saves the agent-rules choice when the user asked for it to be remembered.
///
/// A failure here is a warning, never fatal: the app is already made, and not
/// persisting a preference is a small loss next to failing the command over it.
fn remember_llm_rules(remember: bool, tools: &[LlmRules], outcome: &mut Outcome) {
    if !remember {
        return;
    }
    match prompt::save_llm_rules(tools) {
        Ok(path) => outcome.report.push_str(&format!(
            "\n  settings: saved bootstrap.llm-rules to {}",
            path.display()
        )),
        // `{err:#}` rather than `{err}`: a warning gets one line, and the
        // alternate form puts the whole cause chain on it instead of only the
        // outermost message, which on its own would say nothing useful.
        Err(err) => outcome
            .warnings
            .push(format!("could not save bootstrap.llm-rules: {err:#}")),
    }
}

/// Refuses when `cwd` is inside an Encore app.
///
/// Split out of [`resolve_new`] so the check can run before any prompt; that
/// function still makes it too, for callers that reach it directly.
fn ensure_not_nested(cwd: &Path) -> Result<(), AppError> {
    match find_enclosing_app(cwd) {
        Ok((root, _)) => Err(AppError::InsideAnApp {
            path: cwd.display().to_string(),
            root: root.display().to_string(),
        }),
        Err(RootError::NoEncoreApp { .. }) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// [`find_app_root`] from `dir`, and then, when that finds no app, from where
/// `dir` really is.
///
/// The walk follows lexical parents, so a symlink on the way to `dir` that
/// points into an app steps around that app's root. The lexical walk's answer
/// comes first because its paths are the ones the user typed.
fn find_enclosing_app(dir: &Path) -> Result<(PathBuf, PathBuf), RootError> {
    let lexical = find_app_root(dir);
    if !matches!(lexical, Err(RootError::NoEncoreApp { .. })) {
        return lexical;
    }
    match encore_lib::paths::canonicalize(dir) {
        Ok(real) if real != dir => match find_app_root(&real) {
            Err(RootError::NoEncoreApp { .. }) => lexical,
            found => found,
        },
        // Already real, or unresolvable. This guards against mistakes rather
        // than being a security boundary, so the lexical walk's answer stands.
        _ => lexical,
    }
}

/// The example app to start from, fetched; `None` for an empty app.
///
/// `--template` decides when given. Otherwise a terminal is asked, unless the
/// platform offers no examples; anything else gets an empty app without the
/// platform being contacted. Examples that can't be listed are reported and
/// an empty app offered instead.
fn resolve_start(
    template: Option<String>,
    ask: &dyn Ask,
    templates: &dyn AppTemplates,
) -> Result<Option<FetchedAppTemplate>, AppError> {
    let failed = |err: anyhow::Error| AppError::Template {
        message: format!("{err:#}"),
    };
    let id = match template {
        Some(id) => id,
        None if !ask.interactive() => return Ok(None),
        None => {
            let listed = match templates.list() {
                Ok(listed) => listed,
                Err(err) => {
                    let problem = format!("{err:#}");
                    if ask.empty_instead(&problem) {
                        return Ok(None);
                    }
                    return Err(AppError::Template {
                        message: format!("could not list the templates: {problem}"),
                    });
                }
            };
            if listed.is_empty() {
                return Ok(None);
            }
            match ask.starting_point(&listed) {
                Some(Start::Template(id)) => id,
                // Escape is no refusal here: empty is what no answer means.
                Some(Start::Empty) | None => return Ok(None),
            }
        }
    };
    templates.fetch(&id).map(Some).map_err(|err| {
        match err.downcast_ref::<examples::NoSuchTemplate>() {
            Some(missing) => no_such_template(missing, templates),
            None => failed(err),
        }
    })
}

/// The error for a template that does not exist, naming the ones that do.
/// Without a terminal there is no picker, so this is how a script or an
/// agent finds the IDs. Still says the template is missing when they can't
/// be listed.
fn no_such_template(missing: &examples::NoSuchTemplate, templates: &dyn AppTemplates) -> AppError {
    let hint = match templates.list() {
        Ok(listed) if !listed.is_empty() => format!(
            "choose one of these with --template, or leave it out for an empty app:\n{}",
            examples::listing(&listed)
        ),
        Ok(_) => "no templates are available; leave out --template for an empty app".to_owned(),
        Err(err) => format!(
            "could not list the templates ({err:#}); check your connection and run it again, \
             or leave out --template for an empty app"
        ),
    };
    AppError::NoSuchTemplate {
        message: missing.to_string(),
        hint,
    }
}

/// Which agent instruction files to write, and whether to remember the choice.
///
/// Precedence is the flag, then the `bootstrap.llm-rules` setting, then the
/// picker — which only a terminal gets, so `none` is what a script and an agent
/// get.
fn resolve_llm_rules(
    flags: &[String],
    settings: &ResolvedSettings,
    ask: &dyn Ask,
) -> Result<(Vec<LlmRules>, bool), AppError> {
    if !flags.is_empty() {
        let tools: Vec<LlmRules> = flags
            .iter()
            .map(|value| value.parse::<LlmRules>())
            .collect::<Result<_, _>>()?;
        // An explicit `none` wins over anything listed beside it; the other
        // reading ("everything except none") is not what anyone means by it.
        if tools.contains(&LlmRules::None) {
            return Ok((Vec::new(), false));
        }
        // Nothing to remember: the flag said it for this run, and persisting a
        // one-off would make the next run behave differently for no reason the
        // user asked for.
        return Ok((tools, false));
    }

    if let Some(saved) = settings.bootstrap_llm_rules_preference()? {
        return Ok((saved, false));
    }

    match ask.llm_rules() {
        Some(tools) => {
            let remember = ask.remember_llm_rules(&tools);
            Ok((tools, remember))
        }
        None => Ok((Vec::new(), false)),
    }
}

/// Adds the instruction files to `outcome`, reporting rather than failing: an app
/// whose `AGENTS.md` could not be written is still an app.
fn add_llm_rules(app_root: &Path, tools: &[LlmRules], outcome: &mut Outcome) {
    let done = match llm_rules::write(app_root, tools) {
        Ok(done) => done,
        Err(err) => {
            outcome
                .warnings
                .push(format!("could not write agent instruction files: {err}"));
            return;
        }
    };

    let created: Vec<_> = done
        .iter()
        .filter(|w| matches!(w, llm_rules::Wrote::Created(_)))
        .map(|w| w.path())
        .collect();
    if !created.is_empty() {
        outcome
            .report
            .push_str(&format!("\n  agent rules: wrote {}", created.join(" ")));
    }

    // Said out loud rather than passed over: someone who asked for a file and
    // did not get one needs to know which.
    let skipped: Vec<_> = done
        .iter()
        .filter(|w| matches!(w, llm_rules::Wrote::Skipped(_)))
        .map(|w| w.path())
        .collect();
    if !skipped.is_empty() {
        outcome.report.push_str(&format!(
            "\n  agent rules: skipped {} (already exists)",
            skipped.join(" ")
        ));
    }
}

/// Adopts `app_root` as an Encore app.
///
/// Order matters: the manifest is written first because it is the only thing
/// that must succeed. Everything after it is a convenience whose failure is
/// reported rather than fatal — an app with no `.gitignore` still runs.
fn init(app_root: &Path, tools: &[LlmRules]) -> Result<Outcome, AppError> {
    AppManifest::create(app_root)?;

    let mut outcome = Outcome::new(format!(
        "Initialized the Encore app in {}",
        app_root.display()
    ));

    match gitignore::ensure(app_root) {
        Ok(added) if !added.is_empty() => outcome.report.push_str(&format!(
            "\n  {}: added {}",
            gitignore::FILE,
            added.join(" ")
        )),
        Ok(_) => {}
        Err(err) => outcome
            .warnings
            .push(format!("could not update {}: {err}", gitignore::FILE)),
    }
    if let Some(rule) = gitignore::rule_hiding_migration_record(app_root) {
        outcome.warnings.push(format!(
            "{} has {rule:?}, which keeps .encore/migration/ (the record of `encore migrate`) out of Git; \
             remove it to commit the record",
            gitignore::FILE
        ));
    }

    add_llm_rules(app_root, tools, &mut outcome);

    // No commit. Creating a repository is a setup step; writing a commit over
    // code somebody else already wrote is not ours to do.
    match git::ensure_repository(app_root) {
        Ok(true) => outcome
            .report
            .push_str("\n  git: initialized a git repository (nothing committed)"),
        Ok(false) => {}
        Err(err) => outcome.warnings.push(err.to_string()),
    }

    Ok(outcome)
}

/// Creates an app, empty or from `template`, then adds agent rules,
/// installs the template's dependencies, initializes its repository and, with
/// `attach`, links it to that app on Encore Cloud.
fn new(
    target: &Path,
    name: &str,
    tools: &[LlmRules],
    attach: Option<&str>,
    template: Option<&FetchedAppTemplate>,
) -> Result<Outcome, AppError> {
    std::fs::create_dir_all(target).map_err(|source| AppError::Io {
        path: target.display().to_string(),
        source,
    })?;
    AppManifest::create(target)?;
    let mut outcome = Outcome::new(format!(
        "Created the Encore app {name} in {}\n  wrote {}",
        target.display(),
        AppManifest::RELATIVE_PATH,
    ));

    // Before the agent rules, which are written for the languages it uses.
    let services = match template {
        Some(fetched) => {
            let sdk = crate::service::setup::Sdk::current();
            let written = examples::write(fetched, target, name, &sdk).map_err(|err| {
                // Nothing of a half-written app is worth keeping.
                let _ = std::fs::remove_dir_all(target);
                AppError::Template {
                    message: format!("could not write the template: {err:#}"),
                }
            })?;
            outcome.report.push_str(&format!(
                "\n  template: {} ({}), {} files",
                fetched.template.title,
                fetched.template.id,
                written.len()
            ));
            examples::service_dirs(&written)
        }
        None => Vec::new(),
    };

    add_llm_rules(target, tools, &mut outcome);

    if let Err(err) = gitignore::ensure(target) {
        outcome
            .warnings
            .push(format!("could not update {}: {err}", gitignore::FILE));
    }

    if !services.is_empty() {
        let sdk = crate::service::setup::Sdk::current();
        let installed = examples::install(target, &services, &sdk);
        if !installed.done.is_empty() {
            outcome.report.push_str(&format!(
                "\n  dependencies: installed in {}",
                installed.done.join(" ")
            ));
        }
        outcome.warnings.extend(installed.warnings);
    }

    let repository = git::ensure_repository(target);

    // Linked before the first commit, so the commit records the app id and the
    // tree is clean for `git push encore`.
    let linked = attach.map(|id| (id, crate::platform::link::attach(target, id)));
    let cd = Path::new(".").join(name);

    let mut committed = false;
    match repository {
        Ok(true) => match commit_all(target) {
            Ok(()) => {
                committed = true;
                outcome
                    .report
                    .push_str("\n  git: initialized a git repository and committed");
            }
            Err(err) => {
                outcome
                    .report
                    .push_str("\n  git: initialized a git repository (nothing committed)");
                outcome.warnings.push(err.to_string());
            }
        },
        // Inside somebody's existing repository: their history, so the files are
        // left staged-or-not for them to commit alongside whatever else they
        // are doing.
        Ok(false) => outcome
            .report
            .push_str("\n  git: using existing git repository (nothing committed)"),
        Err(err) => outcome.warnings.push(err.to_string()),
    }

    match linked {
        Some((_, Ok((link, _next)))) => {
            outcome.report.push_str(&format!("\n\n{}", link.report));
            outcome.warnings.extend(link.warnings);
            // The repository is ours, so its branch can track the push remote
            // and the first `git push encore` needs no `-u`.
            if committed {
                track_push_remote(target, &mut outcome);
            }
        }
        Some((id, Err(source))) => return Err(AppError::link(Some(&cd), id, source)),
        None => {}
    }

    outcome.report.push_str(&format!(
        "\n\n{}",
        next_step(name, !services.is_empty(), term::colors_enabled_stdout())
    ));
    Ok(outcome)
}

/// Makes the current branch track the `encore` remote, when linking added one.
fn track_push_remote(dir: &Path, outcome: &mut Outcome) {
    let name = crate::platform::remote::NAME;
    let has_remote = git::remotes(dir).is_ok_and(|remotes| remotes.iter().any(|(r, _)| r == name));
    if !has_remote {
        return;
    }
    match git::set_upstream(dir, name) {
        Ok(branch) => outcome.report.push_str(&format!(
            "\n  git              {branch} tracks {name}/{branch}"
        )),
        Err(err) => outcome.warnings.push(err.to_string()),
    }
}

/// Links the app `init` set up at `path` to `id`, adding the link's report.
///
/// `init` never commits, so a manifest the link leaves uncommitted is called
/// out: a push before committing it would deploy a tree without it.
fn attach_after_init(
    path: &Path,
    dir: Option<&Path>,
    id: &str,
    outcome: &mut Outcome,
) -> Result<(), AppError> {
    let (link, next) = crate::platform::link::attach(path, id)
        .map_err(|source| AppError::link(dir, id, source))?;
    outcome.report.push_str(&format!("\n\n{}", link.report));
    outcome.warnings.extend(link.warnings);
    if manifest_uncommitted(path) {
        outcome.report.push_str(&format!(
            "\n  note             {} is not committed yet; commit it before you push",
            AppManifest::RELATIVE_PATH
        ));
    }
    if let Some(next) = next {
        outcome.report.push_str(&format!("\n\n{next}"));
    }
    Ok(())
}

/// Whether git sees the manifest in `app_root` as new or changed. Outside a
/// repository there is nothing to commit, so that is `false`.
fn manifest_uncommitted(app_root: &Path) -> bool {
    git::run(
        app_root,
        &["status", "--porcelain", "--", AppManifest::RELATIVE_PATH],
    )
    .is_ok_and(|status| !status.trim().is_empty())
}

/// The line telling someone what to run next.
///
/// The path is relative because that is what the reader has to type, and because
/// an absolute one wraps: a home directory plus a couple of parents can push the
/// interesting part — `encore service new` — onto a second line. `name` is always a
/// single directory component created inside the working directory, so `./name`
/// is the whole of it.
///
/// An app made from an example has services to run; an empty one needs one
/// added first.
///
/// `styled` is passed in rather than read from the global so the text is
/// deterministic in tests.
fn next_step(name: &str, has_services: bool, styled: bool) -> String {
    let command = console::Style::new().bold().force_styling(styled);
    let then = if has_services {
        "encore run"
    } else {
        "encore service new"
    };
    format!(
        "Next: {}",
        command.apply_to(format!("cd ./{name} && {then}"))
    )
}

/// Stages everything in `dir` and makes the first commit.
///
/// Errors are returned as a warning message: an app that exists but is not
/// committed is fine, and `git` refusing for want of a configured identity is
/// the user's own setup rather than a failure of this command.
fn commit_all(dir: &Path) -> Result<(), GitError> {
    git::run(dir, &["add", "--all"])?;
    git::run(dir, &["commit", "--quiet", "--message", "Initial commit"])?;
    Ok(())
}

/// Resolves and checks where `encore app init` would act.
///
/// `dir` is taken relative to `cwd`, and an absolute `dir` replaces it — which
/// is what `Path::join` already does.
fn resolve_init(cwd: &Path, dir: Option<&Path>) -> Result<InitTarget, AppError> {
    let target = match dir {
        Some(dir) => cwd.join(dir),
        None => cwd.to_path_buf(),
    };
    let display = target.display().to_string();

    match std::fs::metadata(&target) {
        Ok(meta) if !meta.is_dir() => return Err(AppError::NotADirectory { path: display }),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::NoSuchDirectory { path: display });
        }
        Err(source) => {
            return Err(AppError::Io {
                path: display,
                source,
            });
        }
    }

    // `find_app_root` reports the path from the root it found down to where it
    // started, so a relative path of "." means the target *is* the app root.
    // Comparing that beats comparing the paths themselves, which would need
    // canonicalising both — and canonical paths are the wrong thing to put in a
    // message, especially on Windows. The walk uses them only when the target
    // is reached through a symlink into an app.
    match find_enclosing_app(&target) {
        Ok((_, rel)) if rel == Path::new(".") => Ok(InitTarget::Initialised(target)),
        Ok((root, _)) => Err(AppError::InsideAnApp {
            path: display,
            root: root.display().to_string(),
        }),
        Err(RootError::NoEncoreApp { .. }) => Ok(InitTarget::Fresh(target)),
        Err(err) => Err(err.into()),
    }
}

/// Resolves and checks where `encore app new` would create the app.
fn resolve_new(cwd: &Path, name: Option<&str>) -> Result<PathBuf, AppError> {
    let name = name.ok_or(AppError::NoName)?;
    check_name(name)?;
    let target = cwd.join(name);
    let display = target.display().to_string();

    // An existing directory is only usable if it holds nothing. Checked before
    // the nesting walk so that `encore app new x` inside an app whose `x` is
    // already populated complains about the directory in front of it rather
    // than about the app enclosing it.
    let exists = match std::fs::read_dir(&target) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(AppError::NotEmpty { path: display });
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
            return Err(AppError::NotEmpty { path: display });
        }
        Err(source) => {
            return Err(AppError::Io {
                path: display,
                source,
            });
        }
    };

    // Walk from `cwd`: the target may not exist, and an app root at `cwd`
    // itself still forbids creating another inside it. A target that does
    // exist is walked too, since it may be a symlink into an app.
    let found = match find_enclosing_app(cwd) {
        Err(RootError::NoEncoreApp { .. }) if exists => find_enclosing_app(&target),
        other => other,
    };
    match found {
        Ok((root, _)) => Err(AppError::InsideAnApp {
            path: display,
            root: root.display().to_string(),
        }),
        Err(RootError::NoEncoreApp { .. }) => Ok(target),
        Err(err) => Err(err.into()),
    }
}

/// Checks that a name can be a directory beside the caller, on every platform.
///
/// One plain component, so `../x`, `/x`, `a/b` and `.` are all out. The
/// separator check is explicit because a `\` is only a separator on Windows, and
/// a name that works on Linux and breaks on Windows is worse than one rejected
/// everywhere.
fn check_name(name: &str) -> Result<(), AppError> {
    let invalid = |reason| {
        Err(AppError::InvalidName {
            name: name.to_string(),
            reason,
        })
    };

    if name.trim().is_empty() {
        return invalid("cannot be empty");
    }
    if name.contains('/') || name.contains('\\') {
        return invalid("must be a single directory name, not a path");
    }
    if name.trim() != name {
        return invalid("cannot have leading or trailing whitespace");
    }

    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => invalid("must be a single directory name, not a path"),
    }
}

#[cfg(test)]
mod tests {
    use super::examples::test_double::{self, Fake};
    use super::prompt::test_double::Scripted;
    use super::*;
    use encore_lib::settings::{SettingsLayer, SettingsSource};

    /// `execute` as a pipe sees it: no terminal, so no question is ever put.
    /// The tests that care about prompting pass a [`Scripted`] instead.
    fn execute(cwd: &Path, cmd: AppCommands) -> Result<Outcome, AppError> {
        execute_with(cwd, cmd, &prompt::Silent, &no_settings(), &Fake::default())
    }

    /// Settings holding no preferences, so nothing on the machine running the
    /// tests can answer a question for them.
    fn no_settings() -> ResolvedSettings {
        ResolvedSettings::from_stack(StackedSettings::with_defaults())
    }

    /// Settings with `bootstrap.llm-rules` set to `tools`.
    fn settings_saving(tools: &str) -> ResolvedSettings {
        let mut stack = StackedSettings::with_defaults();
        stack.add_layer(
            SettingsLayer::parse(
                SettingsSource::User,
                &format!("[bootstrap]\nllm-rules = [{tools}]\n"),
            )
            .unwrap(),
        );
        ResolvedSettings::from_stack(stack)
    }

    /// The agent-rules resolution a pipe gets.
    fn rules_without_a_terminal(
        flags: &[String],
        settings: &ResolvedSettings,
    ) -> Result<Vec<LlmRules>, AppError> {
        resolve_llm_rules(flags, settings, &prompt::Silent).map(|(tools, _)| tools)
    }

    /// A directory holding an `encore.app.json`, i.e. an app root.
    fn app_at(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("encore.app.json"), "{}\n").unwrap();
    }

    // --- init ---

    #[test]
    fn init_adopts_a_directory_with_no_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_init(tmp.path(), None).unwrap(),
            InitTarget::Fresh(tmp.path().to_path_buf())
        );
    }

    #[test]
    fn init_takes_dir_relative_to_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();

        assert_eq!(
            resolve_init(tmp.path(), Some(Path::new("sub"))).unwrap(),
            InitTarget::Fresh(tmp.path().join("sub"))
        );
    }

    #[test]
    fn init_in_an_app_is_a_no_op_not_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        app_at(tmp.path());

        assert_eq!(
            resolve_init(tmp.path(), None).unwrap(),
            InitTarget::Initialised(tmp.path().to_path_buf())
        );
    }

    #[test]
    fn init_refuses_a_directory_inside_an_app() {
        let tmp = tempfile::tempdir().unwrap();
        app_at(tmp.path());
        let nested = tmp.path().join("services").join("users");
        std::fs::create_dir_all(&nested).unwrap();

        let err = resolve_init(tmp.path(), Some(Path::new("services/users"))).unwrap_err();
        assert!(
            matches!(err, AppError::InsideAnApp { .. }),
            "got {err:?} for {}",
            nested.display()
        );
        assert!(err.hint().unwrap().contains("cannot contain another"));
    }

    /// An Encore v1 app (or a v2 app from before the manifest was renamed):
    /// `init` must not write an `encore.app.json` beside its `encore.app`, nor
    /// adopt a directory under it, and says how to get out.
    #[test]
    fn init_refuses_at_or_under_a_legacy_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("encore.app"), "{}\n").unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();

        for dir in [None, Some(Path::new("sub"))] {
            let err = resolve_init(tmp.path(), dir).unwrap_err();
            assert!(
                matches!(err, AppError::Root(RootError::LegacyManifest { .. })),
                "{err:?}"
            );
            assert!(
                err.hint()
                    .unwrap()
                    .contains("rename encore.app to encore.app.json"),
                "{:?}",
                err.hint()
            );
        }
        assert!(!tmp.path().join("encore.app.json").exists());
    }

    /// `work/<name>` points at the empty `legacy/sub`. Walking up from
    /// `work/<name>` passes through `work`, never `legacy`, so only where the
    /// link leads shows the app around it.
    #[cfg(unix)]
    fn link_into(tmp: &Path, name: &str) -> (PathBuf, PathBuf) {
        let legacy = tmp.join("legacy");
        let work = tmp.join("work");
        std::fs::create_dir_all(legacy.join("sub")).unwrap();
        std::fs::create_dir(&work).unwrap();
        std::os::unix::fs::symlink(legacy.join("sub"), work.join(name)).unwrap();
        (legacy, work)
    }

    #[cfg(unix)]
    #[test]
    fn init_refuses_a_symlink_into_a_legacy_app() {
        let tmp = tempfile::tempdir().unwrap();
        let (legacy, work) = link_into(tmp.path(), "link");
        std::fs::write(legacy.join("encore.app"), "{}\n").unwrap();

        let err = resolve_init(&work, Some(Path::new("link"))).unwrap_err();
        assert!(
            matches!(err, AppError::Root(RootError::LegacyManifest { .. })),
            "{err:?}"
        );
        assert!(!legacy.join("sub").join("encore.app.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn init_refuses_a_symlink_into_an_app() {
        let tmp = tempfile::tempdir().unwrap();
        let (legacy, work) = link_into(tmp.path(), "link");
        app_at(&legacy);

        let err = resolve_init(&work, Some(Path::new("link"))).unwrap_err();
        assert!(matches!(err, AppError::InsideAnApp { .. }), "{err:?}");
    }

    #[test]
    fn init_refuses_a_missing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let err = resolve_init(tmp.path(), Some(Path::new("nope"))).unwrap_err();
        assert!(matches!(err, AppError::NoSuchDirectory { .. }), "{err:?}");
    }

    #[test]
    fn init_refuses_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a-file"), "").unwrap();

        let err = resolve_init(tmp.path(), Some(Path::new("a-file"))).unwrap_err();
        assert!(matches!(err, AppError::NotADirectory { .. }), "{err:?}");
    }

    // --- new ---

    #[test]
    fn new_resolves_the_name_beside_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_new(tmp.path(), Some("shop")).unwrap(),
            tmp.path().join("shop")
        );
    }

    #[test]
    fn new_accepts_an_existing_empty_directory() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("shop")).unwrap();

        assert_eq!(
            resolve_new(tmp.path(), Some("shop")).unwrap(),
            tmp.path().join("shop")
        );
    }

    #[test]
    fn new_refuses_a_directory_that_holds_anything() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("shop")).unwrap();
        std::fs::write(tmp.path().join("shop").join("README.md"), "").unwrap();

        let err = resolve_new(tmp.path(), Some("shop")).unwrap_err();
        assert!(matches!(err, AppError::NotEmpty { .. }), "{err:?}");
        // The hint is the one that points at the other command.
        assert!(err.hint().unwrap().contains("encore app init"));
    }

    #[test]
    fn new_refuses_a_name_taken_by_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("shop"), "").unwrap();

        let err = resolve_new(tmp.path(), Some("shop")).unwrap_err();
        assert!(matches!(err, AppError::NotEmpty { .. }), "{err:?}");
    }

    #[test]
    fn new_refuses_to_nest_an_app_inside_an_app() {
        let tmp = tempfile::tempdir().unwrap();
        app_at(tmp.path());

        let err = resolve_new(tmp.path(), Some("shop")).unwrap_err();
        assert!(matches!(err, AppError::InsideAnApp { .. }), "{err:?}");
    }

    #[test]
    fn new_refuses_to_nest_from_a_subdirectory_of_an_app() {
        let tmp = tempfile::tempdir().unwrap();
        app_at(tmp.path());
        let sub = tmp.path().join("services");
        std::fs::create_dir(&sub).unwrap();

        let err = resolve_new(&sub, Some("shop")).unwrap_err();
        assert!(matches!(err, AppError::InsideAnApp { .. }), "{err:?}");
    }

    #[test]
    fn new_refuses_to_nest_an_app_in_a_legacy_app() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("encore.app"), "{}\n").unwrap();

        let err = resolve_new(tmp.path(), Some("shop")).unwrap_err();
        assert!(
            matches!(err, AppError::Root(RootError::LegacyManifest { .. })),
            "{err:?}"
        );
        assert!(err.hint().is_some());
    }

    /// An empty `shop` that is a symlink into an app: `cwd` is clear, but the
    /// app would be created where the link leads.
    #[cfg(unix)]
    #[test]
    fn new_refuses_a_symlinked_target_inside_an_app() {
        let tmp = tempfile::tempdir().unwrap();
        let (legacy, work) = link_into(tmp.path(), "shop");
        std::fs::write(legacy.join("encore.app"), "{}\n").unwrap();

        let err = resolve_new(&work, Some("shop")).unwrap_err();
        assert!(
            matches!(err, AppError::Root(RootError::LegacyManifest { .. })),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_preserves_symlink_destinations() {
        let work = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), work.path().join("shop")).unwrap();
        assert!(bootstrap_local(work.path(), Some("shop".into())).is_err());
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);

        let file = other.path().join("ignore");
        std::fs::write(&file, "existing").unwrap();
        std::os::unix::fs::symlink(&file, work.path().join(".gitignore")).unwrap();
        assert!(gitignore::ensure(work.path()).is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "existing");
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_requires_real_directories_for_init_and_new() {
        let work = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let link = work.path().canonicalize().unwrap().join("alias");
        std::fs::create_dir(other.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(other.path(), &link).unwrap();
        for dir in [link.clone(), link.join("sub")] {
            for name in [None, Some("orders".to_owned())] {
                assert!(bootstrap_local(&dir, name).is_err());
            }
        }
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_dir(other.path().join("sub")).unwrap().count(),
            0
        );
    }

    #[test]
    fn new_allows_a_subfolder_of_a_plain_repository() {
        // A git repo that is not an Encore app is a perfectly good place to add
        // one — that is the "app as a subfolder" case, and it must not be
        // confused with nesting.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();

        assert_eq!(
            resolve_new(tmp.path(), Some("shop")).unwrap(),
            tmp.path().join("shop")
        );
    }

    #[test]
    fn new_without_a_name_names_the_argument_that_would_have_answered_it() {
        let tmp = tempfile::tempdir().unwrap();
        let err = resolve_new(tmp.path(), None).unwrap_err();
        assert!(matches!(err, AppError::NoName), "{err:?}");
        assert!(err.hint().unwrap().contains("encore app new <name>"));
    }

    // --- new: scaffolding ---

    #[test]
    fn parses_a_template() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: AppCommands,
        }

        let parse = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            AppCommands::New { template, .. } => template,
            AppCommands::Init { .. } => unreachable!(),
        };
        assert_eq!(parse(&["app", "new", "shop"]), None);
        assert_eq!(
            parse(&["app", "new", "shop", "--template", "uptime"]).as_deref(),
            Some("uptime")
        );
        // No short form, and no --empty: empty is the default.
        assert!(Cli::try_parse_from(["app", "new", "shop", "-t", "uptime"]).is_err());
        assert!(Cli::try_parse_from(["app", "new", "shop", "--empty"]).is_err());
    }

    // --- new: example apps ---

    /// A template with a gateway and one TypeScript service, nothing to install.
    fn hello_template() -> Fake {
        Fake::with(&[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "hello/encore.service.json",
                r#"{ "name": "hello", "lang": "typescript" }"#,
            ),
            ("README.md", "# {{name}}"),
        ])
    }

    fn new_with(
        cwd: &Path,
        template: Option<&str>,
        ask: &Scripted,
        templates: &Fake,
    ) -> Result<Outcome, AppError> {
        execute_with(
            cwd,
            AppCommands::New {
                name: Some("shop".to_string()),
                template: template.map(str::to_owned),
                llm_rules: Vec::new(),
                attach: None,
            },
            ask,
            &no_settings(),
            templates,
        )
    }

    fn interactive() -> Scripted {
        Scripted {
            interactive: true,
            ..Default::default()
        }
    }

    #[test]
    fn silent_creates_an_empty_app_without_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake {
            fail_list: true,
            ..hello_template()
        };
        new_with(tmp.path(), None, &Scripted::default(), &templates).unwrap();
        assert!(!templates.listed.get());
        assert!(tmp.path().join("shop/encore.app.json").is_file());
        assert!(!tmp.path().join("shop/hello").exists());
    }

    #[test]
    fn asks_after_the_name_and_before_agent_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            name: Some("shop".into()),
            start: Some(Start::Template("hello".into())),
            llm_rules: Some(Vec::new()),
            ..interactive()
        };
        execute_with(
            tmp.path(),
            AppCommands::New {
                name: None,
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
            &ask,
            &no_settings(),
            &hello_template(),
        )
        .unwrap();
        assert_eq!(
            ask.asked.borrow()[..3],
            ["name", "starting_point", "llm_rules"]
        );
        assert!(tmp.path().join("shop/hello/encore.service.json").is_file());
    }

    #[test]
    fn choosing_empty_in_the_picker_creates_an_empty_app() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            start: Some(Start::Empty),
            ..interactive()
        };
        let outcome = new_with(tmp.path(), None, &ask, &hello_template()).unwrap();
        assert!(ask.asked("starting_point"));
        assert!(!tmp.path().join("shop/hello").exists());
        assert!(outcome.report.contains("encore service new"));
    }

    #[test]
    fn listing_failure_offers_an_empty_app() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            empty_instead: true,
            ..interactive()
        };
        let templates = Fake {
            fail_list: true,
            ..hello_template()
        };
        new_with(tmp.path(), None, &ask, &templates).unwrap();
        assert!(ask.asked("empty_instead"));
        assert!(!ask.asked("starting_point"));
        assert!(tmp.path().join("shop/encore.app.json").is_file());
        assert!(!tmp.path().join("shop/hello").exists());
    }

    #[test]
    fn listing_failure_declined_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake {
            fail_list: true,
            ..hello_template()
        };
        let err = new_with(tmp.path(), None, &interactive(), &templates).unwrap_err();
        assert!(matches!(err, AppError::Template { .. }), "{err:?}");
        assert!(err.to_string().contains("connection refused"), "{err}");
        assert!(!tmp.path().join("shop").exists());
    }

    #[test]
    fn no_templates_skips_the_question() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = interactive();
        new_with(tmp.path(), None, &ask, &Fake::default()).unwrap();
        assert!(!ask.asked("starting_point"));
        assert!(!ask.asked("empty_instead"));
        assert!(tmp.path().join("shop/encore.app.json").is_file());
    }

    #[test]
    fn fetch_failure_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake {
            fail_fetch: true,
            ..hello_template()
        };
        let err =
            new_with(tmp.path(), Some("hello"), &Scripted::default(), &templates).unwrap_err();
        assert!(matches!(err, AppError::Template { .. }), "{err:?}");
        assert!(!tmp.path().join("shop").exists());
    }

    #[test]
    fn unknown_template_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = interactive();
        let err = new_with(tmp.path(), Some("nope"), &ask, &hello_template()).unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
        assert!(ask.asked.borrow().is_empty());
        assert!(!tmp.path().join("shop").exists());
    }

    #[test]
    fn unknown_template_lists_the_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake {
            templates: vec![
                test_double::template("hello-world-go", "Hello World", &["go"]),
                test_double::template("hello-world-ts", "Hello World", &["typescript"]),
            ],
            ..Fake::default()
        };
        let err =
            new_with(tmp.path(), Some("bogus"), &Scripted::default(), &templates).unwrap_err();
        assert_eq!(err.to_string(), r#"there is no template "bogus""#);
        let hint = err.hint().unwrap();
        assert!(hint.contains("hello-world-go  Hello World (Go)"), "{hint}");
        assert!(
            hint.contains("hello-world-ts  Hello World (TypeScript)"),
            "{hint}"
        );
    }

    #[test]
    fn unknown_template_still_says_so_when_listing_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake {
            fail_list: true,
            ..hello_template()
        };
        let err =
            new_with(tmp.path(), Some("bogus"), &Scripted::default(), &templates).unwrap_err();
        assert_eq!(err.to_string(), r#"there is no template "bogus""#);
        let hint = err.hint().unwrap();
        assert!(hint.contains("could not list the templates"), "{hint}");
        assert!(hint.contains("connection refused"), "{hint}");
    }

    #[test]
    fn a_template_with_an_app_manifest_creates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake::with(&[("encore.app.json", "{}")]);
        let err =
            new_with(tmp.path(), Some("hello"), &Scripted::default(), &templates).unwrap_err();
        assert!(matches!(err, AppError::Template { .. }), "{err:?}");
        assert!(!tmp.path().join("shop").exists());
    }

    #[test]
    fn writes_the_template_before_the_first_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = new_with(
            tmp.path(),
            Some("hello"),
            &Scripted::default(),
            &hello_template(),
        )
        .unwrap();
        let root = tmp.path().join("shop");
        assert_eq!(
            std::fs::read_to_string(root.join("README.md")).unwrap(),
            "# shop"
        );
        assert!(
            outcome
                .report
                .contains("template: Hello World (hello), 3 files")
        );
        assert!(outcome.report.contains("cd ./shop && encore run"));
        if outcome.report.contains("committed") && !outcome.report.contains("nothing committed") {
            let tracked = git::run(&root, &["ls-files"]).unwrap();
            assert!(tracked.contains("gateway/encore.gateway.json"), "{tracked}");
            assert!(tracked.contains("hello/encore.service.json"), "{tracked}");
        }
    }

    #[test]
    fn agent_rules_match_the_template_language() {
        let tmp = tempfile::tempdir().unwrap();
        execute_with(
            tmp.path(),
            AppCommands::New {
                name: Some("shop".to_string()),
                template: Some("hello".into()),
                llm_rules: vec!["agentsmd".into()],
                attach: None,
            },
            &prompt::Silent,
            &no_settings(),
            &hello_template(),
        )
        .unwrap();
        let rules = std::fs::read_to_string(tmp.path().join("shop/AGENTS.md")).unwrap();
        assert!(rules.contains("\n## TypeScript\n"));
        assert!(!rules.contains("\n## Go\n"));
    }

    #[test]
    fn install_failure_is_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        // Fails whether or not uv is installed.
        let templates = Fake::with(&[
            (
                "api/encore.service.json",
                r#"{ "name": "api", "lang": "python" }"#,
            ),
            ("api/pyproject.toml", "this is [not toml"),
        ]);
        let outcome =
            new_with(tmp.path(), Some("hello"), &Scripted::default(), &templates).unwrap();
        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("could not install dependencies in api")),
            "{:?}",
            outcome.warnings
        );
        assert!(tmp.path().join("shop/api/pyproject.toml").is_file());
        assert!(!outcome.report.contains("dependencies: installed"));
    }

    /// `execute` for `app new`, without a terminal.
    fn new_app(cwd: &Path, name: &str) -> Result<Outcome, AppError> {
        execute(
            cwd,
            AppCommands::New {
                name: Some(name.to_string()),
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
    }

    #[test]
    fn new_creates_an_empty_app() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = new_app(tmp.path(), "shop").unwrap();

        let root = tmp.path().join("shop");
        assert!(AppManifest::load(&root).is_ok());
        assert!(!root.join("main.go").exists());
        assert!(!root.join("encore.service.json").exists());
        assert!(!outcome.report.contains("template"), "{:?}", outcome.report);
    }

    #[test]
    fn new_writes_encore_gitignore_rules() {
        let tmp = tempfile::tempdir().unwrap();
        new_app(tmp.path(), "shop").unwrap();

        let text = std::fs::read_to_string(tmp.path().join("shop").join(".gitignore")).unwrap();
        for entry in gitignore::ENTRIES {
            assert!(text.contains(entry), "{entry} missing from {text:?}");
        }
    }

    #[test]
    fn new_tells_you_what_to_run_next() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = new_app(tmp.path(), "shop").unwrap();
        assert!(
            outcome.report.contains("encore service new"),
            "{:?}",
            outcome.report
        );
    }

    #[test]
    fn the_next_step_is_a_relative_path() {
        // An absolute path is what the command has, but not what the reader has
        // to type — and a deep one pushes `encore service new` onto a second line.
        assert_eq!(
            next_step("shop", false, false),
            "Next: cd ./shop && encore service new"
        );
    }

    #[test]
    fn only_the_next_step_line_is_relative() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = new_app(tmp.path(), "shop").unwrap();
        let absolute = tmp.path().join("shop").display().to_string();

        let next = outcome
            .report
            .lines()
            .find(|line| line.starts_with("Next:"))
            .expect("no next-step line");
        assert_eq!(next, "Next: cd ./shop && encore service new");
        assert!(!next.contains(&absolute), "got {next:?}");

        // The header keeps the absolute path on purpose: it says where the app
        // landed, which is the one place the full path is the useful answer.
        assert!(
            outcome.report.lines().next().unwrap().contains(&absolute),
            "{:?}",
            outcome.report
        );
    }

    #[test]
    fn the_next_step_bolds_the_whole_command() {
        // Bold covers the whole command, so the reader can
        // select the command without picking up the label.
        let styled = next_step("shop", false, true);
        assert!(
            styled.contains("\u{1b}[1mcd ./shop && encore service new"),
            "{styled:?}"
        );
        assert!(styled.starts_with("Next: \u{1b}["), "{styled:?}");
        // And nothing is emitted when styling is off, so a pipe stays clean.
        assert!(!next_step("shop", false, false).contains('\u{1b}'));
    }

    #[test]
    fn new_does_not_commit_into_a_repository_it_did_not_create() {
        // Adding an app to somebody's existing repo. Their history is theirs;
        // the files are left for them to commit with whatever else they are
        // doing.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();

        let outcome = new_app(tmp.path(), "shop").unwrap();

        assert!(
            !tmp.path().join("shop").join(".git").exists(),
            "no nested repository"
        );
        assert!(
            outcome.report.contains("nothing committed"),
            "{:?}",
            outcome.report
        );
    }

    // --- agent rules ---

    /// `execute` for `app new`, with `--llm-rules` values.
    fn new_with_rules(cwd: &Path, rules: &[&str]) -> Result<Outcome, AppError> {
        execute(
            cwd,
            AppCommands::New {
                name: Some("shop".to_string()),
                template: None,
                llm_rules: rules.iter().map(|r| r.to_string()).collect(),
                attach: None,
            },
        )
    }

    #[test]
    fn the_flag_selects_the_files() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = new_with_rules(tmp.path(), &["agentsmd"]).unwrap();

        assert!(tmp.path().join("shop").join("AGENTS.md").is_file());
        assert!(outcome.report.contains("AGENTS.md"), "{:?}", outcome.report);
    }

    #[test]
    fn the_flag_is_repeatable() {
        let tmp = tempfile::tempdir().unwrap();
        new_with_rules(tmp.path(), &["agentsmd", "cursor"]).unwrap();

        let root = tmp.path().join("shop");
        assert!(root.join("AGENTS.md").is_file());
        assert!(
            root.join(".cursor")
                .join("rules")
                .join("encore.mdc")
                .is_file()
        );
    }

    #[test]
    fn none_beside_a_tool_still_means_none() {
        // The safe reading of a contradictory request: the explicit opt-out
        // wins, because "everything except none" is not what anyone means.
        let tmp = tempfile::tempdir().unwrap();
        new_with_rules(tmp.path(), &["agentsmd", "none"]).unwrap();

        assert!(!tmp.path().join("shop").join("AGENTS.md").exists());
    }

    #[test]
    fn no_flag_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        new_with_rules(tmp.path(), &[]).unwrap();

        let root = tmp.path().join("shop");
        for absent in ["AGENTS.md", ".rules", ".cursor", ".claude", ".github"] {
            assert!(!root.join(absent).exists(), "{absent} was written");
        }
    }

    #[test]
    fn a_bad_flag_value_lists_the_real_ones_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let err = new_with_rules(tmp.path(), &["emacs"]).unwrap_err();

        assert!(matches!(err, AppError::LlmRules(_)), "{err:?}");
        let hint = err.hint().unwrap();
        for tool in LlmRules::ALL {
            assert!(
                hint.contains(tool.as_str()),
                "{} missing from {hint:?}",
                tool
            );
        }
    }

    #[test]
    fn init_writes_agent_rules_too() {
        let tmp = tempfile::tempdir().unwrap();
        execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: vec!["zed".to_string()],
                attach: None,
            },
        )
        .unwrap();

        assert!(tmp.path().join(".rules").is_file());
    }

    #[test]
    fn init_adds_language_instructions_to_an_existing_app() {
        let tmp = tempfile::tempdir().unwrap();
        AppManifest::create(tmp.path()).unwrap();
        std::fs::write(tmp.path().join("pyproject.toml"), "").unwrap();
        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: vec!["agentsmd".to_string()],
                attach: None,
            },
        )
        .unwrap();
        assert!(outcome.report.contains("agent rules: wrote AGENTS.md"));
        let instructions = std::fs::read_to_string(tmp.path().join("AGENTS.md")).unwrap();
        assert!(instructions.contains("## Python\n"));
        assert!(!instructions.contains("## Rust\n"));
    }

    #[test]
    fn init_never_replaces_instructions_that_are_already_there() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("AGENTS.md"), "our house rules\n").unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: vec!["agentsmd".to_string()],
                attach: None,
            },
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("AGENTS.md")).unwrap(),
            "our house rules\n"
        );
        assert!(
            outcome.report.contains("already exists"),
            "a skipped file has to be reported: {:?}",
            outcome.report
        );
    }

    #[test]
    fn the_setting_supplies_the_default() {
        let settings = settings_saving("\"agentsmd\"");
        assert_eq!(
            rules_without_a_terminal(&[], &settings).unwrap(),
            vec![LlmRules::AgentsMd]
        );
    }

    #[test]
    fn the_flag_overrides_the_setting() {
        let settings = settings_saving("\"agentsmd\"");
        assert_eq!(
            rules_without_a_terminal(&["zed".to_string()], &settings).unwrap(),
            vec![LlmRules::Zed]
        );
        // And `none` turns the setting off for one run.
        assert_eq!(
            rules_without_a_terminal(&["none".to_string()], &settings).unwrap(),
            vec![]
        );
    }

    // --- prompting ---

    #[test]
    fn a_terminal_is_asked_for_what_the_flags_did_not_say() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            name: Some("shop".to_string()),
            llm_rules: Some(vec![LlmRules::AgentsMd]),
            remember: false,
            ..Default::default()
        };

        let outcome = execute_with(
            tmp.path(),
            AppCommands::New {
                name: None,
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
            &ask,
            &no_settings(),
            &Fake::default(),
        )
        .unwrap();

        let root = tmp.path().join("shop");
        assert!(
            !root.join("encore.service.json").exists(),
            "app creation must not create a service"
        );
        assert!(
            root.join("AGENTS.md").is_file(),
            "the picked rules were used"
        );
        assert!(outcome.report.contains("shop"), "{:?}", outcome.report);
    }

    #[test]
    fn a_flag_means_the_question_is_not_asked() {
        // "Never a prompt for something already answered" — the rule that keeps
        // a fully-flagged invocation non-interactive even on a terminal.
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            name: Some("wrong".to_string()),
            llm_rules: Some(vec![LlmRules::Zed]),
            ..Default::default()
        };

        execute_with(
            tmp.path(),
            AppCommands::New {
                name: Some("shop".to_string()),
                template: None,
                llm_rules: vec!["agentsmd".to_string()],
                attach: None,
            },
            &ask,
            &no_settings(),
            &Fake::default(),
        )
        .unwrap();

        assert!(!ask.asked("name"));
        assert!(!ask.asked("llm_rules"));

        let root = tmp.path().join("shop");
        assert!(
            AppManifest::load(&root).is_ok(),
            "the named app was created"
        );
        assert!(root.join("AGENTS.md").is_file());
        assert!(!root.join(".rules").exists());
    }

    #[test]
    fn nothing_is_asked_before_the_command_is_known_to_be_possible() {
        // Inside an app, `new` refuses. Asking questions first and then
        // refusing would waste every answer.
        let tmp = tempfile::tempdir().unwrap();
        app_at(tmp.path());
        let ask = Scripted {
            name: Some("shop".to_string()),
            ..Default::default()
        };

        let err = execute_with(
            tmp.path(),
            AppCommands::New {
                name: None,
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
            &ask,
            &no_settings(),
            &Fake::default(),
        )
        .unwrap_err();

        assert!(matches!(err, AppError::InsideAnApp { .. }), "{err:?}");
        assert!(
            ask.asked.borrow().is_empty(),
            "asked {:?} before refusing",
            ask.asked.borrow()
        );
    }

    #[test]
    fn a_declined_picker_falls_back_to_the_flag_that_would_have_answered_it() {
        // A declined name prompt must not create an app.
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted::default();

        let err = execute_with(
            tmp.path(),
            AppCommands::New {
                name: None,
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
            &ask,
            &no_settings(),
            &Fake::default(),
        )
        .unwrap_err();

        assert!(matches!(err, AppError::NoName), "{err:?}");
        assert!(err.hint().unwrap().contains("encore app new <name>"));
    }

    #[test]
    fn declining_the_rules_picker_writes_nothing_and_is_not_an_error() {
        // Agent rules have a safe default, so escape means
        // "none" rather than "stop".
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            name: Some("shop".to_string()),
            llm_rules: None,
            ..Default::default()
        };

        execute_with(
            tmp.path(),
            AppCommands::New {
                name: None,
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
            &ask,
            &no_settings(),
            &Fake::default(),
        )
        .unwrap();

        assert!(!tmp.path().join("shop").join("AGENTS.md").exists());
    }

    #[test]
    fn choosing_none_in_the_picker_is_an_answer_not_a_refusal() {
        let ask = Scripted {
            llm_rules: Some(Vec::new()),
            ..Default::default()
        };

        let (tools, remember) = resolve_llm_rules(&[], &no_settings(), &ask).unwrap();

        assert_eq!(tools, vec![]);
        assert!(ask.asked("llm_rules"));
        // Nothing worth remembering: saving "write nothing" is the default.
        assert!(!remember);
    }

    #[test]
    fn a_saved_setting_means_the_picker_is_not_shown() {
        // The whole point of remembering: asked once, not once per app.
        let ask = Scripted {
            llm_rules: Some(vec![LlmRules::AgentsMd]),
            ..Default::default()
        };
        let (tools, remember) = resolve_llm_rules(&[], &settings_saving("\"zed\""), &ask).unwrap();

        assert_eq!(tools, vec![LlmRules::Zed]);
        assert!(!ask.asked("llm_rules"), "the saved answer was re-asked");
        assert!(!remember, "nothing new to save");
    }

    #[test]
    fn a_flagged_choice_is_never_offered_for_saving() {
        // A one-off flag must not change what the next run does.
        let ask = Scripted {
            remember: true,
            ..Default::default()
        };

        let (tools, remember) =
            resolve_llm_rules(&["cursor".to_string()], &no_settings(), &ask).unwrap();

        assert_eq!(tools, vec![LlmRules::Cursor]);
        assert!(!remember);
        assert!(!ask.asked("remember_llm_rules"));
    }

    #[test]
    fn the_picker_offers_to_remember_a_real_choice() {
        let ask = Scripted {
            llm_rules: Some(vec![LlmRules::Cursor]),
            remember: true,
            ..Default::default()
        };

        let (tools, remember) = resolve_llm_rules(&[], &no_settings(), &ask).unwrap();

        assert_eq!(tools, vec![LlmRules::Cursor]);
        assert!(remember);
        assert!(ask.asked("remember_llm_rules"));
    }

    #[test]
    fn agent_setup_follows_successful_creation_and_can_be_revisited() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            llm_rules: Some(vec![LlmRules::AgentsMd]),
            ..interactive()
        };
        new_with(tmp.path(), None, &ask, &Fake::default()).unwrap();
        assert!(ask.asked("agent_setup"));
        let root = tmp.path().join("shop");
        let init = |ask: &Scripted, flags: &[&str], settings: &ResolvedSettings| {
            execute_with(
                &root,
                AppCommands::Init {
                    dir: None,
                    llm_rules: flags.iter().map(|s| s.to_string()).collect(),
                    attach: None,
                },
                ask,
                settings,
                &Fake::default(),
            )
            .unwrap();
        };
        let ask = interactive();
        init(&ask, &[], &no_settings());
        assert_eq!(*ask.asked.borrow(), ["agent_setup"]);
        let ask = interactive();
        init(&ask, &["agentsmd"], &no_settings());
        assert_eq!(*ask.asked.borrow(), ["agent_hint"]);
        let ask = interactive();
        init(&ask, &["none"], &no_settings());
        init(&ask, &[], &settings_saving("\"none\""));
        assert!(ask.asked.borrow().is_empty());
    }

    #[test]
    fn saved_opt_out_skips_both_pickers_when_adopting_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let ask = interactive();
        execute_with(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: vec![],
                attach: None,
            },
            &ask,
            &settings_saving("\"none\""),
            &Fake::default(),
        )
        .unwrap();
        assert!(ask.asked.borrow().is_empty());
        assert!(tmp.path().join("encore.app.json").is_file());
    }

    #[test]
    fn init_asks_only_about_agent_rules() {
        // There is nothing else to choose: it writes `encore.app.json` into the
        // directory it was pointed at.
        let tmp = tempfile::tempdir().unwrap();
        let ask = Scripted {
            name: Some("nope".to_string()),
            llm_rules: Some(vec![LlmRules::AgentsMd]),
            ..Default::default()
        };

        execute_with(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
            &ask,
            &no_settings(),
            &Fake::default(),
        )
        .unwrap();

        assert!(ask.asked("llm_rules"));
        assert!(!ask.asked("name"), "init takes no name");
        assert!(tmp.path().join("AGENTS.md").is_file());
    }

    #[test]
    fn a_pipe_is_never_asked_anything() {
        let tmp = tempfile::tempdir().unwrap();
        // Fully flagged, so it succeeds without a terminal.
        execute(
            tmp.path(),
            AppCommands::New {
                name: Some("shop".to_string()),
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        // And unflagged, it fails naming the flag rather than hanging.
        let err = execute(
            tmp.path(),
            AppCommands::New {
                name: None,
                template: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap_err();
        assert!(matches!(err, AppError::NoName), "{err:?}");
    }

    // --- names ---

    #[test]
    fn a_name_must_be_one_plain_component() {
        for bad in [
            "", "   ", ".", "..", "/", "a/b", "../a", "/abs", "a\\b", "..\\a", " shop", "shop ",
        ] {
            assert!(
                check_name(bad).is_err(),
                "expected {bad:?} to be rejected as a name"
            );
        }
        for good in ["shop", "my-app", "my_app", "app.v2", "Shop2"] {
            assert!(check_name(good).is_ok(), "expected {good:?} to be accepted");
        }
    }

    // --- messages ---

    #[test]
    fn init_reports_an_already_initialised_app_as_success() {
        let tmp = tempfile::tempdir().unwrap();
        app_at(tmp.path());

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();
        assert!(
            outcome.report.ends_with("is already an Encore app"),
            "got {:?}",
            outcome.report
        );
    }

    #[test]
    fn init_writes_a_manifest() {
        let tmp = tempfile::tempdir().unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();
        assert!(
            outcome.report.starts_with("Initialized the Encore app"),
            "got {:?}",
            outcome.report
        );
        assert!(AppManifest::load(tmp.path()).is_ok());
    }

    #[test]
    fn init_never_touches_the_code_it_adopts() {
        // `init` runs in a directory somebody else's code lives in. It may add
        // its own files; it may not change theirs.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("main.go"), "package main\n").unwrap();

        execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("main.go")).unwrap(),
            "package main\n"
        );
    }

    #[test]
    fn init_warns_when_a_rule_keeps_the_migration_record_out_of_git() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), ".encore/\n").unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        assert!(
            outcome
                .warnings
                .iter()
                .any(|w| w.contains("\".encore/\"") && w.contains(".encore/migration/")),
            "got {:?}",
            outcome.warnings
        );
    }

    #[test]
    fn init_appends_to_an_existing_gitignore_without_rewriting_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".gitignore"), "/dist\n").unwrap();

        execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert!(text.starts_with("/dist\n"), "got {text:?}");
        assert!(text.contains("/.encore/*"), "got {text:?}");
        assert_eq!(text.matches("/dist").count(), 1, "got {text:?}");
    }

    #[test]
    fn init_writes_the_ignore_rules_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        let text = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        for entry in gitignore::ENTRIES {
            assert!(text.contains(entry), "{entry} missing from {text:?}");
        }
        assert!(
            outcome.report.contains(".gitignore"),
            "the report should name what it wrote: {:?}",
            outcome.report
        );
    }

    #[test]
    fn init_makes_a_repository_when_there_is_none() {
        let tmp = tempfile::tempdir().unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        // Skipped rather than failed when git is absent: the warning path is
        // the point, and a machine without git still gets a working app.
        if outcome.warnings.is_empty() {
            assert!(tmp.path().join(".git").exists(), "no .git created");
            assert!(
                outcome.report.contains("nothing committed"),
                "init must not commit: {:?}",
                outcome.report
            );
        }
    }

    #[test]
    fn init_leaves_an_existing_repository_alone() {
        let tmp = tempfile::tempdir().unwrap();
        // A `.git` file, as a linked worktree or submodule has.
        std::fs::write(tmp.path().join(".git"), "gitdir: /elsewhere\n").unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".git")).unwrap(),
            "gitdir: /elsewhere\n",
            "an existing repository marker must survive"
        );
        assert!(!outcome.report.contains("initialized a git repository"));
    }

    #[test]
    fn init_is_idempotent_and_does_not_rewrite_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        // Someone edits the manifest, then runs init again — as an agent
        // retrying, or a human who forgot. Their edit has to survive.
        let path = tmp.path().join("encore.app.json");
        let edited = "{\n  // mine\n  \"id\": \"mine-a4b2\",\n}\n";
        std::fs::write(&path, edited).unwrap();

        let outcome = execute(
            tmp.path(),
            AppCommands::Init {
                dir: None,
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();
        assert!(
            outcome.report.ends_with("is already an Encore app"),
            "got {:?}",
            outcome.report
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn init_writes_into_the_directory_it_was_given() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();

        execute(
            tmp.path(),
            AppCommands::Init {
                dir: Some(PathBuf::from("sub")),
                llm_rules: Vec::new(),
                attach: None,
            },
        )
        .unwrap();

        assert!(tmp.path().join("sub").join("encore.app.json").is_file());
        assert!(
            !tmp.path().join("encore.app.json").exists(),
            "the manifest must not land beside the target"
        );
    }

    /// What `execute` notes for the `app.create` event.
    fn noted(cwd: &Path, cmd: AppCommands, templates: &Fake) -> (bool, Created) {
        let mut created = Created::default();
        let result = execute_noting(
            cwd,
            cmd,
            &prompt::Silent,
            &no_settings(),
            templates,
            &mut created,
        );
        (result.is_ok(), created)
    }

    #[test]
    fn notes_the_template_an_app_starts_from() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = AppCommands::New {
            name: Some("shop".to_string()),
            template: Some("hello".to_string()),
            llm_rules: vec!["agentsmd".to_string()],
            attach: None,
        };
        let (ok, created) = noted(tmp.path(), cmd, &hello_template());
        assert!(ok);
        assert_eq!(created.source, Some("template"));
        assert_eq!(created.template.as_deref(), Some("hello"));
        assert_eq!(created.langs, ["typescript"]);
        assert_eq!(created.llm_rules, ["agentsmd"]);
        assert!(!created.in_repository);

        let properties = created.properties("cli", ok);
        assert_eq!(properties["source"], "template");
        assert_eq!(properties["lang"], "typescript");
        assert_eq!(properties["via"], "cli");
        assert_eq!(properties["error"], false);
        // The app's name is the user's, and is not sent.
        assert!(!serde_json::to_string(&properties).unwrap().contains("shop"));
    }

    #[test]
    fn notes_an_empty_app() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = AppCommands::New {
            name: Some("shop".to_string()),
            template: None,
            llm_rules: Vec::new(),
            attach: None,
        };
        let (_, created) = noted(tmp.path(), cmd, &Fake::default());
        assert_eq!(created.source, Some("empty"));
        assert_eq!(created.template, None);
    }

    #[test]
    fn notes_a_template_that_would_not_fetch_as_a_failure_without_its_id() {
        let tmp = tempfile::tempdir().unwrap();
        let templates = Fake {
            fail_fetch: true,
            ..hello_template()
        };
        let cmd = AppCommands::New {
            name: Some("shop".to_string()),
            template: Some("anything someone typed".to_string()),
            llm_rules: Vec::new(),
            attach: None,
        };
        let (ok, created) = noted(tmp.path(), cmd, &templates);
        assert!(!ok);
        assert_eq!(created.source, None);
        assert_eq!(created.template, None);
        assert_eq!(created.properties("cli", ok)["error"], true);
    }

    #[test]
    fn notes_an_existing_repository_without_reading_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"dependencies":{"hono":"4"}}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("tsconfig.json"), "{}").unwrap();
        let cmd = AppCommands::Init {
            dir: None,
            llm_rules: Vec::new(),
            attach: None,
        };
        let (ok, created) = noted(tmp.path(), cmd, &Fake::default());
        assert!(ok);
        assert_eq!(created.source, Some("init"));
        assert!(created.in_repository);
        assert!(created.langs.is_empty());
        let sent = serde_json::to_string(&created.properties("cli", ok)).unwrap();
        assert!(
            !sent.contains("hono") && !sent.contains("typescript"),
            "{sent}"
        );
        assert!(!created.already_an_app);

        // Again: it is an app now, and nothing is done.
        let cmd = AppCommands::Init {
            dir: None,
            llm_rules: Vec::new(),
            attach: None,
        };
        let (ok, created) = noted(tmp.path(), cmd, &Fake::default());
        assert!(ok);
        assert!(created.already_an_app);
    }
}
