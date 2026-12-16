//! `encore service`: the app's services — listing them as the latest parse
//! sees them, and adding one from a template.
//!
//! Templates come from the Encore platform, which serves the `services/`
//! directory of the public `encoredev/examples` repository. On a terminal they
//! are chosen in a full-screen picker ([`browse`]): a tab per category
//! (integrations, frameworks, examples), the language as its only filter, a
//! search that matches a description on the platform, and a preview of what
//! each template would add. Without a terminal the same categories are printed
//! instead ([`catalog::render_terminal`]), so an agent can choose an id, or
//! `--describe` takes the best match. No account is needed; a logged-in CLI
//! sends its token so the search is attributed. The daemon's MCP tools offer
//! the same through [`catalog`].

mod browse;
pub(crate) mod catalog;
pub(crate) mod setup;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use clap::{Subcommand, ValueEnum};
use console::style;
use encore_daemon_api as v3;
use encore_lib::metapb;
use encore_platform::service_templates::{MAX_QUERY_LEN, ServiceTemplate};
use serde::Serialize;

use self::catalog::{Category, Finder};
use crate::term::{TICK, escape_controls, theme, unanswered};
use crate::{api_error, daemon_api, find_app_root, print_table, runtime, workspace};

#[derive(Subcommand)]
pub enum ServiceCommands {
    /// List services
    #[command(alias = "ls")]
    List {
        /// Output services as JSON
        #[arg(long)]
        json: bool,
    },
    /// List or search service templates without creating a service
    ///
    /// Works outside an app. Combine filters, e.g. `encore service templates
    /// --lang python --category framework`, or search by description with
    /// `encore service templates --search "stripe webhook"`.
    Templates {
        /// Filter templates by language
        #[arg(short, long, value_enum)]
        lang: Option<Lang>,
        /// Filter templates by category
        #[arg(short, long, value_enum)]
        category: Option<Category>,
        /// Show the best matches first (only the first 100 characters are used)
        #[arg(short, long)]
        search: Option<String>,
        /// Output an array of template metadata, including descriptions and tags
        #[arg(long)]
        json: bool,
    },
    /// List a template's files or print one source file without creating a service
    Template {
        /// Template ID from `encore service templates`
        id: String,
        /// Exact file path in the template. Placeholders are shown as written.
        #[arg(long)]
        file: Option<String>,
    },
    /// Add a service from a template
    ///
    /// In an interactive terminal, opens a picker grouped by category,
    /// filterable by language, searchable by description, with a preview of
    /// each template's files and resources. Without a terminal (or with
    /// `--ui plain`/`--ui json`), lists templates by category so you can pass
    /// one with `--template`, or use `--describe` to pick the best match.
    New {
        /// Service name (lowercase letters, digits, and hyphens, e.g. `user-events`)
        ///
        /// Also used as the service directory unless `--dir` is provided.
        name: Option<String>,
        /// Template ID to use, skipping template search
        #[arg(short, long)]
        template: Option<String>,
        /// Describe what the service should do to match a template
        ///
        /// In a terminal, opens the picker with matching templates. Only the
        /// first 100 characters are used.
        #[arg(short, long, conflicts_with = "template")]
        describe: Option<String>,
        /// Filter templates by language
        #[arg(short, long, value_enum)]
        lang: Option<Lang>,
        /// Filter templates by category
        #[arg(short, long, value_enum)]
        category: Option<Category>,
        /// Directory to create the service in, relative to the current directory
        ///
        /// Defaults to a directory named after the service.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Output and template selection mode
        ///
        /// Use `tui` for the interactive picker, or `plain`/`json` to list
        /// templates for `--template`. `auto` uses `tui` in a terminal and
        /// `plain` otherwise. With `--template`, `json` also outputs the
        /// created service summary as JSON.
        #[arg(long, value_enum, default_value_t = Ui::Auto)]
        ui: Ui,
        /// Skip installing dependencies and print the install commands instead
        #[arg(long)]
        no_install: bool,
    },
}

/// A language templates are written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Lang {
    Go,
    #[value(alias = "ts")]
    Typescript,
    #[value(alias = "rs")]
    Rust,
    #[value(alias = "py")]
    Python,
}

impl Lang {
    /// As spelled in `encore.service.json`, and by the platform.
    fn as_str(self) -> &'static str {
        match self {
            Lang::Go => "go",
            Lang::Typescript => "typescript",
            Lang::Rust => "rust",
            Lang::Python => "python",
        }
    }
}

/// How `encore service new` presents the templates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Ui {
    /// Interactive picker in a terminal, plain text otherwise
    #[default]
    Auto,
    /// Interactive prompts and full-screen picker (falls back to plain without a terminal)
    Tui,
    /// Non-interactive plain text listing by category
    Plain,
    /// Non-interactive JSON output
    Json,
}

impl Ui {
    /// What `self` comes to on this terminal, or the lack of one.
    fn resolve(self, interactive: bool) -> Ui {
        match self {
            Ui::Auto if interactive => Ui::Tui,
            Ui::Auto => Ui::Plain,
            Ui::Tui if !interactive => {
                eprintln!("warning: --ui tui requires a terminal; listing templates instead");
                Ui::Plain
            }
            ui => ui,
        }
    }
}

pub fn run(cmd: ServiceCommands) -> anyhow::Result<()> {
    match cmd {
        ServiceCommands::List { json } => ls(json),
        ServiceCommands::Templates {
            lang,
            category,
            search,
            json,
        } => templates(lang, category, search.as_deref().unwrap_or_default(), json),
        ServiceCommands::Template { id, file } => {
            let fetched =
                runtime()?.block_on(async { Finder::connect(None).await?.fetch(&id).await })?;
            print!("{}", catalog::preview(&fetched, file.as_deref())?);
            Ok(())
        }
        ServiceCommands::New {
            name,
            template,
            describe,
            lang,
            category,
            dir,
            ui,
            no_install,
        } => {
            let mut noted = Noted::default();
            let result = new(
                NewArgs {
                    name,
                    template,
                    describe,
                    lang,
                    category,
                    dir,
                    ui,
                    no_install,
                },
                &mut noted,
            );
            crate::telemetry::send_sync("service.create", noted.properties("cli"));
            result
        }
    }
}

fn templates(
    lang: Option<Lang>,
    category: Option<Category>,
    query: &str,
    json: bool,
) -> anyhow::Result<()> {
    let query = shorten_query(query);
    let found = runtime()?.block_on(async {
        let finder = Finder::connect(lang.map(|l| l.as_str().to_owned())).await?;
        finder.search(&query, category).await
    })?;
    if json {
        println!("{}", serde_json::to_string_pretty(&found)?);
    } else if found.is_empty() {
        println!("No matching templates. Run `encore service templates` to list all templates.");
    } else {
        print_table(
            &["ID", "LANG", "CATEGORY", "TITLE"],
            found
                .into_iter()
                .map(|t| {
                    vec![
                        escape_controls(&t.id),
                        escape_controls(&t.lang),
                        escape_controls(&t.category),
                        escape_controls(&t.title),
                    ]
                })
                .collect(),
        );
        println!(
            "\nInspect with `encore service template <id>` or create with `encore service new <name> --template <id>`."
        );
    }
    Ok(())
}

// --- telemetry --------------------------------------------------------------

/// How an `encore service new` (or the `service_create` MCP tool) ended, as the
/// `service.create` event says.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A service was written. Its dependencies may still have failed to
    /// install: see [`Noted::install`].
    Created,
    /// No template was asked for, so they were listed instead.
    Listed,
    /// The picker was closed without picking one.
    Cancelled,
    /// Nothing matched `--describe`.
    NoMatch,
    /// Anything else: a bad name, a template that would not fetch, a failed
    /// write. The default, so a command that gives up anywhere says this.
    #[default]
    Failed,
}

/// What the `service.create` event says, noted as the command goes. Only
/// names that come from the template catalog are reported: never the
/// description searched for, nor the service's name.
#[derive(Debug, Default)]
pub(crate) struct Noted {
    pub outcome: Outcome,
    /// `picker`, `template` (`--template`) or `describe` (`--describe`'s best
    /// match).
    pub picked_by: Option<&'static str>,
    /// How many templates matched `--describe`.
    pub matches: Option<usize>,
    /// The `--lang` and `--category` filters.
    pub filter_lang: Option<&'static str>,
    pub filter_category: Option<&'static str>,
    /// The template written, once it was.
    pub template: Option<ServiceTemplate>,
    /// `done`, `failed` or `skipped` (`--no-install`); unset when the
    /// template has nothing to install.
    pub install: Option<&'static str>,
}

impl Noted {
    pub(crate) fn created(
        &mut self,
        created: &catalog::Created,
        installed: Option<&setup::Installed>,
    ) {
        self.outcome = Outcome::Created;
        self.template = Some(created.template.clone());
        self.install = installed.map(|installed| match (installed.ran, &installed.error) {
            (false, _) => "skipped",
            (true, None) => "done",
            (true, Some(_)) => "failed",
        });
    }

    pub(crate) fn properties(&self, via: &str) -> crate::telemetry::Properties {
        let outcome = match self.outcome {
            Outcome::Created => "created",
            Outcome::Listed => "listed",
            Outcome::Cancelled => "cancelled",
            Outcome::NoMatch => "no_match",
            Outcome::Failed => "failed",
        };
        let template = self.template.as_ref();
        let non_empty = |s: &String| (!s.is_empty()).then(|| s.clone());
        let serde_json::Value::Object(properties) = serde_json::json!({
            "outcome": outcome,
            "picked_by": self.picked_by,
            "matches": self.matches,
            "filter_lang": self.filter_lang,
            "filter_category": self.filter_category,
            "template": template.map(|t| t.id.clone()),
            "lang": template.map(|t| t.lang.clone()),
            "category": template.and_then(|t| non_empty(&t.category)),
            "framework": template.and_then(|t| non_empty(&t.framework)),
            "install": self.install,
            "via": via,
        }) else {
            unreachable!("an object literal");
        };
        properties
    }
}

// --- ls ---------------------------------------------------------------------

/// A service, as `encore service list --json` and the `services_list` MCP tool
/// show it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Listed {
    name: String,
    lang: &'static str,
    /// Relative to the app root, `.` for the root itself.
    dir: String,
    /// The APIs it declares, one per entry of its `api` array.
    apis: Vec<String>,
}

fn ls(json: bool) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;

    let meta = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .workspaces
            .get_metadata(v3::GetMetadataRequest {
                workspace: workspace(&app_root, None),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("Workspaces.GetMetadata", err))?;
        anyhow::Ok(resp.into_owned())
    })?;

    use prost::Message as _;
    let data = metapb::Data::decode(meta.data.as_slice()).context("decode the app's metadata")?;
    let repo = metapb::RepoInfo::decode(meta.repo_info.as_slice())
        .context("decode the app's source information")?;
    let services = listed(&data, &repo, &app_root);

    if json {
        println!("{}", serde_json::to_string_pretty(&services)?);
        return Ok(());
    }
    if services.is_empty() {
        println!("No services. Add one with `encore service new`.");
        return Ok(());
    }
    print_table(
        &["NAME", "LANG", "DIR", "API"],
        services
            .into_iter()
            .map(|s| vec![s.name, s.lang.to_owned(), s.dir, s.apis.join(", ")])
            .collect(),
    );
    Ok(())
}

/// The services in `data`, sorted by name.
pub(crate) fn listed(data: &metapb::Data, repo: &metapb::RepoInfo, app_root: &Path) -> Vec<Listed> {
    let Some(resources) = data.resources.as_ref() else {
        return Vec::new();
    };
    let canonical_root = encore_lib::paths::canonicalize(app_root).ok();

    let mut services: Vec<Listed> = resources
        .services
        .values()
        .map(|svc| {
            let def = svc.def.as_ref();
            let dir = def
                .and_then(|def| def.root_dir.as_ref())
                .zip(repo.source_index.as_ref())
                .and_then(|(dir, index)| encore_lib::source_index::resolve(index, dir))
                .map(|dir| relative_dir(&dir, app_root, canonical_root.as_deref()))
                .unwrap_or_default();
            Listed {
                name: svc.name.clone(),
                lang: lang_name(def.map(|def| def.language).unwrap_or_default()),
                dir,
                apis: svc.api_specs.iter().filter_map(describe_api).collect(),
            }
        })
        .collect();
    services.sort_by(|a, b| a.name.cmp(&b.name));
    services
}

/// `dir` relative to the app root, however the daemon spelled the root.
fn relative_dir(dir: &Path, app_root: &Path, canonical_root: Option<&Path>) -> String {
    let relative = dir
        .strip_prefix(app_root)
        .ok()
        .or_else(|| canonical_root.and_then(|root| dir.strip_prefix(root).ok()))
        .unwrap_or(dir);
    if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        relative.display().to_string()
    }
}

fn lang_name(lang: i32) -> &'static str {
    match metapb::Lang::try_from(lang) {
        Ok(metapb::Lang::Go) => "go",
        Ok(metapb::Lang::Typescript) => "typescript",
        Ok(metapb::Lang::Rust) => "rust",
        Ok(metapb::Lang::Python) => "python",
        _ => "unknown",
    }
}

fn describe_api(spec: &encore_lib::apipb::ApiSpec) -> Option<String> {
    use encore_lib::apipb::api_spec::Spec;
    Some(match spec.spec.as_ref()? {
        Spec::Http(http) => format!("http {}", http.prefix),
        Spec::Openapi(_) => "openapi".to_owned(),
        Spec::Graphql(gql) => format!("graphql {}", gql.path),
        Spec::Grpc(grpc) if grpc.services.is_empty() => "grpc".to_owned(),
        Spec::Grpc(grpc) => format!("grpc {}", grpc.services.join(" ")),
        Spec::Encore(encore) => match encore.endpoints.len() {
            1 => "1 endpoint".to_owned(),
            n => format!("{n} endpoints"),
        },
    })
}

// --- new --------------------------------------------------------------------

struct NewArgs {
    name: Option<String>,
    template: Option<String>,
    describe: Option<String>,
    lang: Option<Lang>,
    category: Option<Category>,
    dir: Option<PathBuf>,
    ui: Ui,
    no_install: bool,
}

fn new(args: NewArgs, noted: &mut Noted) -> anyhow::Result<()> {
    noted.filter_lang = args.lang.map(Lang::as_str);
    noted.filter_category = args.category.map(Category::as_str);
    let app_root = find_app_root()?;
    let cwd = std::env::current_dir().context("determine current directory")?;
    let ui = args.ui.resolve(crate::term::interactive());
    let describe = args.describe.as_deref().map(shorten_query);

    let rt = runtime()?;
    let socket_path = crate::daemon::default_socket_path()?;
    let flow = Flow::of(
        ui,
        args.template.is_some(),
        describe.is_some(),
        ui == Ui::Tui && browse::fits(),
    );
    let picker = flow == Flow::Picker;
    // The picker filters by language itself, so its finder searches in every
    // language.
    let finder_lang = match picker {
        true => None,
        false => args.lang.map(|l| l.as_str().to_owned()),
    };
    let finder = Arc::new(rt.block_on(Finder::connect(finder_lang))?);

    if let Flow::List(listed_as) = flow {
        if ui == Ui::Tui {
            let (cols, rows) = browse::min_size();
            eprintln!(
                "Terminal is too small for the interactive picker (requires {cols}×{rows}); \
                 listing templates instead."
            );
        }
        let templates = rt.block_on(search(&finder, "", args.category))?;
        noted.outcome = Outcome::Listed;
        return list(&templates, args.category, listed_as);
    }

    let existing =
        encore_parser::services::service_names(&app_root).context("list the app's services")?;
    let (name, dir, id, prefetched) = if picker {
        let templates = rt.block_on(search(&finder, "", None))?;
        if templates.is_empty() {
            bail!("no service templates available");
        }
        let ctx = browse::Context {
            app_root: app_root.clone(),
            cwd: cwd.clone(),
            existing,
            name: args.name,
            dir: args.dir,
        };
        let start = browse::Start {
            lang: args.lang.map(|l| l.as_str().to_owned()),
            category: args.category,
            describe,
        };
        let Some(choice) = browse::run(
            &rt,
            finder.clone(),
            &templates,
            ctx,
            start,
            socket_path.clone(),
        )?
        else {
            noted.outcome = Outcome::Cancelled;
            bail!("no template selected; pass one with `--template <id>`");
        };
        noted.picked_by = Some("picker");
        let browse::Picked { id, name, dir } = choice.picked;
        (name, dir, id, choice.fetched)
    } else {
        // Everything that can be checked locally is checked before the
        // network is involved again, so a bad name costs no search.
        let name = match args.name {
            Some(name) => name,
            None if ui == Ui::Tui => ask_name(&existing)?,
            None => bail!("missing service name; run `encore service new <name>`"),
        };
        catalog::check_service_name(&name, &existing)?;
        let dir = cwd.join(args.dir.as_deref().unwrap_or(Path::new(&name)));
        catalog::check_dir(&dir, &app_root)?;

        let id = match (args.template, describe) {
            (Some(id), _) => {
                noted.picked_by = Some("template");
                id
            }
            (None, Some(describe)) => {
                noted.picked_by = Some("describe");
                let found = rt.block_on(search(&finder, &describe, args.category))?;
                noted.matches = Some(found.len());
                if found.is_empty() {
                    noted.outcome = Outcome::NoMatch;
                }
                let best = found.first().ok_or_else(|| {
                    anyhow!(
                        "no template matches {describe:?}; run `encore service templates` \
                         to list all templates"
                    )
                })?;
                eprintln!(
                    "Using best match: {} ({}).",
                    escape_controls(&best.title),
                    escape_controls(&best.id)
                );
                best.id.clone()
            }
            (None, None) => unreachable!("with nothing to go on the templates are listed above"),
        };
        (name, dir, id, None)
    };

    // The app as parsed before the service is added, to tell what it adds.
    // Asked for as it is now, so that the parse after sees the new files.
    let sdk = setup::Sdk::current();
    let (fetched, before) = match prefetched {
        Some(fetched) => {
            let _spinner = rt.block_on(async { crate::term::Spinner::start("Parsing the app") });
            (Ok(fetched), rt.block_on(resources(&socket_path, &app_root)))
        }
        None => {
            let _spinner =
                rt.block_on(async { crate::term::Spinner::start("Fetching the template") });
            rt.block_on(async {
                tokio::join!(finder.fetch(&id), resources(&socket_path, &app_root))
            })
        }
    };
    let created = catalog::write(fetched?, &app_root, &name, &dir, &sdk)?;

    // Where it was written, resolved; shown from the current directory.
    let cwd = encore_lib::paths::canonicalize(&cwd).unwrap_or(cwd);
    let shown = created
        .dir
        .strip_prefix(&cwd)
        .unwrap_or(&created.dir)
        .to_path_buf();
    if ui != Ui::Json {
        println!(
            "{} Created service {} in {} from the {} template ({}):",
            style(TICK).green(),
            style(&name).bold(),
            shown.display(),
            escape_controls(&created.template.title),
            escape_controls(&created.template.id),
        );
        for path in &created.files {
            println!("    {}", escape_controls(path));
        }
        if sdk.source == setup::SdkSource::Unreleased {
            eprintln!(
                "{} Development build outside an Encore checkout: no published SDK matches \
                 version {}, so dependencies cannot be installed.",
                style("!").yellow().bold(),
                sdk.version
            );
        }
    }

    let installed = {
        let label = setup::PackageManager::detect(&created.dir).map(|pm| pm.installing());
        let _spinner = match (label, args.no_install) {
            (Some(label), false) => Some(rt.block_on(async { crate::term::Spinner::start(label) })),
            _ => None,
        };
        rt.block_on(setup::install(&created.dir, &sdk, !args.no_install))
    };
    let go_module = {
        let _spinner = (!args.no_install && created.dir.join("go.mod").is_file()).then(|| {
            rt.block_on(async { crate::term::Spinner::start(setup::COMPLETING_GO_MODULE) })
        });
        rt.block_on(setup::complete_go_module(
            &created.dir,
            &app_root,
            !args.no_install,
        ))
    };
    noted.created(&created, installed.as_ref());

    let after = {
        let _spinner = rt.block_on(async { crate::term::Spinner::start("Parsing the app") });
        rt.block_on(resources(&socket_path, &app_root))
    };
    let (added, problem) = match (&before, &after) {
        (Ok(before), Ok(after)) => {
            let have = rt.block_on(secret_values(&socket_path, &app_root));
            let added = setup::added(before, after, &name, |secret, service| {
                have.iter()
                    .any(|(n, s)| n == secret && s.as_deref() == service)
            });
            (Some(added), None)
        }
        (_, Err(err)) => (None, Some(err.clone())),
        // An app that did not parse before: nothing to tell its additions from.
        (Err(_), Ok(_)) => (None, None),
    };

    if ui == Ui::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "service": created.name,
                "dir": shown,
                "template": created.template,
                "files": created.files,
                "install": installed,
                "go_module": go_module,
                "adds": added,
                "problem": problem,
            }))?
        );
        return Ok(());
    }

    print!(
        "{}",
        setup::render(
            installed.as_ref(),
            go_module.as_ref(),
            added.as_ref(),
            problem.as_deref(),
            &shown
        )
    );
    if created.files.iter().any(|f| f == "README.md") {
        println!(
            "\nSee {} for usage instructions.",
            shown.join("README.md").display()
        );
    }
    println!("\nRun `encore run` to start the service with your app.");
    if picker {
        let mut again = format!("encore service new {name} --template {id}");
        if created.dir != cwd.join(&name) {
            again.push_str(&format!(" --dir {}", shown.display()));
        }
        println!(
            "{}",
            style(format!(
                "Next time, skip the picker with: {}",
                escape_controls(&again)
            ))
            .dim()
        );
    }
    Ok(())
}

/// How `encore service new` gets to a template.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// The full-screen picker.
    Picker,
    /// The one named, or the best match for the description; the name is
    /// asked for on a terminal.
    Direct,
    /// Nothing to go on and nobody to pick, or a terminal too small for the
    /// picker: the templates are listed, as text or JSON.
    List(Ui),
}

impl Flow {
    /// The flow for `ui` (resolved), whether a template and a description
    /// were given, and whether the picker fits the terminal.
    fn of(ui: Ui, template: bool, describe: bool, fits: bool) -> Flow {
        match (template, describe) {
            (true, _) => Flow::Direct,
            (false, _) if ui == Ui::Tui && fits => Flow::Picker,
            // A description is enough to go on without the picker.
            (false, true) => Flow::Direct,
            (false, false) if ui == Ui::Tui => Flow::List(Ui::Plain),
            (false, false) => Flow::List(ui),
        }
    }
}

/// The app's resources as the daemon parses them now, files just written
/// included, or why it doesn't parse.
async fn resources(socket_path: &Path, app_root: &Path) -> Result<metapb::Resources, String> {
    use prost::Message as _;
    let api = daemon_api(socket_path)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let meta = api
        .workspaces
        .get_metadata(v3::GetMetadataRequest {
            workspace: workspace(app_root, None),
            ..Default::default()
        })
        .await
        .map_err(|err| match err.message {
            Some(message) => message,
            None => err.code.as_str().to_string(),
        })?
        .into_owned();
    let data = metapb::Data::decode(meta.data.as_slice())
        .map_err(|e| format!("decode the app's metadata: {e}"))?;
    Ok(data.resources.unwrap_or_default())
}

/// The app's secrets that have a value on this machine or in Encore Cloud: each
/// one's name, and its service for a service's own. Empty when they can't be
/// listed, so every new secret is shown as one to set.
async fn secret_values(socket_path: &Path, app_root: &Path) -> Vec<(String, Option<String>)> {
    let Ok(api) = daemon_api(socket_path).await else {
        return Vec::new();
    };
    match api
        .secrets
        .list(v3::ListSecretsRequest {
            workspace: workspace(app_root, None),
            ..Default::default()
        })
        .await
    {
        Ok(resp) => resp
            .into_owned()
            .secrets
            .into_iter()
            .filter(|s| s.user || s.cloud)
            .map(|s| (s.name, (!s.service.is_empty()).then_some(s.service)))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Prints the templates by category, for a reader who cannot drive the picker.
fn list(templates: &[ServiceTemplate], category: Option<Category>, ui: Ui) -> anyhow::Result<()> {
    let sections = catalog::only(catalog::sections(templates), category);
    if ui == Ui::Json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "sections": sections }))?
        );
        return Ok(());
    }
    print!("{}", catalog::render_terminal(sections));
    println!(
        "Create a service with `encore service new <name> --template <id>`, or match one by \
         description with `--describe \"...\"`."
    );
    Ok(())
}

async fn search(
    finder: &Finder,
    query: &str,
    category: Option<Category>,
) -> anyhow::Result<Vec<ServiceTemplate>> {
    let _spinner = crate::term::Spinner::start("Finding templates");
    finder.search(query, category).await
}

fn ask_name(existing: &std::collections::BTreeSet<String>) -> anyhow::Result<String> {
    match dialoguer::Input::<String>::with_theme(&theme())
        .with_prompt("Service name")
        .validate_with(|input: &String| {
            catalog::check_service_name(input, existing).map_err(|err| err.to_string())
        })
        .interact_text()
    {
        Ok(name) => Ok(name),
        Err(err) => unanswered::<String>("name", err)
            .ok_or_else(|| anyhow!("missing service name; run `encore service new <name>`")),
    }
}

/// `query` as the platform searches it, saying so when it is cut. Cut here as
/// well so the request carries no more than is used.
fn shorten_query(query: &str) -> String {
    let (short, truncated) = catalog::normalize_query(query);
    if truncated {
        eprintln!("Note: only the first {MAX_QUERY_LEN} characters of the description are used.");
    }
    short
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn templates_combines_search_and_filters_without_creating_a_service() {
        let cli = crate::Cli::try_parse_from([
            "encore",
            "service",
            "templates",
            "--lang",
            "python",
            "--category",
            "framework",
            "--search",
            "notes api",
            "--json",
        ])
        .unwrap();
        let crate::Commands::Service(ServiceCommands::Templates {
            lang: Some(Lang::Python),
            category: Some(Category::Framework),
            search,
            json: true,
        }) = cli.command
        else {
            panic!("expected a filtered template search");
        };
        assert_eq!(search.as_deref(), Some("notes api"));
        assert!(
            crate::Cli::try_parse_from([
                "encore",
                "service",
                "templates",
                "--template",
                "python-flask"
            ])
            .is_err()
        );
    }

    #[test]
    fn lists_services_relative_to_the_app_root() {
        let root = Path::new("/work/app");
        assert_eq!(
            relative_dir(Path::new("/work/app/users"), root, None),
            "users"
        );
        assert_eq!(relative_dir(Path::new("/work/app"), root, None), ".");
        assert_eq!(
            relative_dir(
                Path::new("/private/work/app/a/b"),
                root,
                Some(Path::new("/private/work/app"))
            ),
            "a/b"
        );
        // Already relative, as a build's metadata has it.
        assert_eq!(relative_dir(Path::new("users"), root, None), "users");
    }

    #[test]
    fn a_description_is_enough_without_the_picker() {
        use Flow::*;
        // On a terminal the picker fits: it is used unless a template is named.
        assert_eq!(Flow::of(Ui::Tui, false, false, true), Picker);
        assert_eq!(Flow::of(Ui::Tui, false, true, true), Picker);
        assert_eq!(Flow::of(Ui::Tui, true, false, true), Direct);
        // Too small for it, a description still finds the template; without
        // one there is nothing to go on but the list.
        assert_eq!(Flow::of(Ui::Tui, false, true, false), Direct);
        assert_eq!(Flow::of(Ui::Tui, false, false, false), List(Ui::Plain));
        // Without a terminal, as before.
        assert_eq!(Flow::of(Ui::Plain, false, true, false), Direct);
        assert_eq!(Flow::of(Ui::Json, false, false, false), List(Ui::Json));
        assert_eq!(Flow::of(Ui::Plain, true, false, false), Direct);
    }

    #[test]
    fn service_create_says_how_it_ended_and_nothing_of_the_description() {
        let mut noted = Noted {
            picked_by: Some("describe"),
            matches: Some(0),
            outcome: Outcome::NoMatch,
            filter_lang: Some(Lang::Go.as_str()),
            ..Default::default()
        };
        let properties = noted.properties("cli");
        assert_eq!(properties["outcome"], "no_match");
        assert_eq!(properties["picked_by"], "describe");
        assert_eq!(properties["matches"], 0);
        assert_eq!(properties["filter_lang"], "go");
        assert_eq!(properties["template"], serde_json::Value::Null);

        noted.outcome = Outcome::Created;
        noted.template = Some(
            serde_json::from_value(serde_json::json!({
                "id": "stripe",
                "title": "Stripe",
                "description": "",
                "lang": "typescript",
                "category": "integration",
            }))
            .unwrap(),
        );
        let properties = noted.properties("mcp");
        assert_eq!(properties["outcome"], "created");
        assert_eq!(properties["template"], "stripe");
        assert_eq!(properties["category"], "integration");
        assert_eq!(properties["framework"], serde_json::Value::Null);
        assert_eq!(properties["via"], "mcp");
    }

    #[test]
    fn the_ui_falls_back_to_plain_without_a_terminal() {
        assert_eq!(Ui::Auto.resolve(true), Ui::Tui);
        assert_eq!(Ui::Auto.resolve(false), Ui::Plain);
        assert_eq!(Ui::Tui.resolve(false), Ui::Plain);
        assert_eq!(Ui::Json.resolve(true), Ui::Json);
    }
}
