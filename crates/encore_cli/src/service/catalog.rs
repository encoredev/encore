//! The service templates as `encore service new` and the MCP server offer
//! them: searched by description, or browsed by category, and written into an
//! app.
//!
//! Shared by the CLI and the daemon's MCP tools, so a template is found,
//! checked and written the same way whichever asks.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use clap::ValueEnum;
use encore_platform::service_templates::{
    self, FetchedTemplate, MAX_QUERY_LEN, ServiceTemplate, TemplateFile,
};
use encore_platform::{PlatformClient, Secret};
use serde::Serialize;

use super::setup::{SDK_VERSION, Sdk};
use crate::app::template::{identifier, substitute};
use crate::term::{escape_controls, escape_multiline};

/// The section of the picker a template is listed in, as its `meta.json`
/// declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    /// Third-party services (payments, email, auth, monitoring)
    #[value(alias = "integrations")]
    Integration,
    /// Web frameworks and libraries
    #[value(alias = "frameworks")]
    Framework,
    /// Encore feature demos and examples
    #[value(alias = "demos")]
    Demo,
}

impl Category {
    /// Every category, in the order the picker shows them.
    pub const ALL: [Category; 3] = [Category::Integration, Category::Framework, Category::Demo];

    /// As the platform and `meta.json` spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Integration => "integration",
            Category::Framework => "framework",
            Category::Demo => "demo",
        }
    }

    /// The section's heading.
    pub fn title(self) -> &'static str {
        match self {
            Category::Integration => "Integrations",
            Category::Framework => "Frameworks",
            Category::Demo => "Demos",
        }
    }

    /// What the section holds, in a line.
    pub fn blurb(self) -> &'static str {
        match self {
            Category::Integration => {
                "third-party services such as Stripe, Resend, Slack, and Clerk"
            }
            Category::Framework => {
                "web frameworks and libraries such as FastAPI, Django, and Prisma"
            }
            Category::Demo => {
                "Encore building blocks: databases, Pub/Sub, cron, and object storage"
            }
        }
    }

    /// `template`'s category; a template from a newer catalog, with a
    /// category this CLI does not know, is listed as a demo.
    pub fn of(template: &ServiceTemplate) -> Category {
        match template.category.as_str() {
            "integration" => Category::Integration,
            "framework" => Category::Framework,
            _ => Category::Demo,
        }
    }
}

/// One section of the picker: a category and its templates.
#[derive(Debug, Serialize)]
pub struct Section {
    pub category: Category,
    pub title: &'static str,
    pub templates: Vec<ServiceTemplate>,
}

/// Only `category`'s section of `sections`, when one is given: what a listing
/// narrowed to a category shows, rather than empty sections around it.
pub fn only(mut sections: Vec<Section>, category: Option<Category>) -> Vec<Section> {
    if let Some(category) = category {
        sections.retain(|s| s.category == category);
    }
    sections
}

/// The templates grouped into the picker's sections, in the picker's order,
/// each sorted by title and then language. Every section is there, empty or
/// not, so the picker's tabs do not move.
pub fn sections(templates: &[ServiceTemplate]) -> Vec<Section> {
    Category::ALL
        .into_iter()
        .map(|category| {
            let mut templates: Vec<ServiceTemplate> = templates
                .iter()
                .filter(|t| Category::of(t) == category)
                .cloned()
                .collect();
            templates.sort_by(|a, b| (&a.title, &a.lang, &a.id).cmp(&(&b.title, &b.lang, &b.id)));
            Section {
                category,
                title: category.title(),
                templates,
            }
        })
        .collect()
}

/// Escape only the terminal's copy, before measuring columns and wrapping.
/// MCP and JSON callers keep the original template identifiers.
pub fn render_terminal(mut sections: Vec<Section>) -> String {
    for t in sections.iter_mut().flat_map(|s| &mut s.templates) {
        t.id = escape_controls(&t.id);
        t.lang = escape_controls(&t.lang);
        t.title = escape_controls(&t.title);
        t.description = escape_controls(&t.description);
    }
    render_plain(&sections)
}

/// The sections as plain text: the picker for a reader that cannot drive it,
/// such as an agent. Every template with the id that picks it.
pub fn render_plain(sections: &[Section]) -> String {
    let mut out = String::new();
    for section in sections {
        out.push_str(&format!(
            "{} ({}): {}\n",
            section.title,
            section.templates.len(),
            section.category.blurb()
        ));
        if section.templates.is_empty() {
            out.push_str("  (none yet)\n");
        }
        let width = section
            .templates
            .iter()
            .map(|t| t.id.chars().count())
            .max()
            .unwrap_or(0);
        for t in &section.templates {
            out.push_str(&format!(
                "  {:<width$}  {:<10}  {}\n",
                t.id,
                t.lang,
                t.title,
                width = width
            ));
            push_wrapped(&mut out, &t.description, width + 14);
        }
        out.push('\n');
    }
    out
}

/// How wide [`render_plain`] and [`render_matches`] wrap descriptions.
const WRAP_AT: usize = 100;

/// Appends `text`, word-wrapped at [`WRAP_AT`] and indented by `indent`.
fn push_wrapped(out: &mut String, text: &str, indent: usize) {
    let room = WRAP_AT.saturating_sub(indent).max(40);
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > room {
            out.push_str(&format!("{:indent$}{line}\n", ""));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push_str(&format!("{:indent$}{line}\n", ""));
    }
}

/// The ranked results of a search, as plain text, best first.
pub fn render_matches(templates: &[ServiceTemplate]) -> String {
    let width = templates
        .iter()
        .map(|t| t.id.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for t in templates {
        out.push_str(&format!(
            "  {:<width$}  {:<10}  {:<11}  {}\n",
            t.id,
            t.lang,
            Category::of(t).as_str(),
            t.title,
            width = width
        ));
        push_wrapped(&mut out, &t.description, width + 27);
    }
    out
}

/// Finds and fetches templates on the platform, as the logged-in user when
/// there is one.
pub struct Finder {
    client: PlatformClient,
    token: Option<Secret>,
    /// Only templates in this language, as `encore.service.json` spells it.
    lang: Option<String>,
    /// A local directory of templates to use instead of the platform's.
    local: Option<PathBuf>,
}

/// A directory of templates laid out as the examples repository's
/// `services/` is, used instead of the platform's: for trying a template
/// before it is merged.
pub const LOCAL_TEMPLATES_ENV: &str = "ENCORE_SERVICE_TEMPLATES_DIR";

impl Finder {
    /// A finder for the platform this CLI is pointed at. Being logged out is
    /// fine: templates need no account.
    pub async fn connect(lang: Option<String>) -> anyhow::Result<Finder> {
        let client: PlatformClient = crate::session::client::<anyhow::Error>()?;
        let local = std::env::var_os(LOCAL_TEMPLATES_ENV)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        let token = match local {
            Some(_) => None,
            None => crate::session::optional_token(&client).await,
        };
        Ok(Finder {
            client,
            token,
            lang,
            local,
        })
    }

    /// The templates best matching `query`, or every template when it is
    /// empty, in `category` if one is given. Local templates match by keyword.
    pub async fn search(
        &self,
        query: &str,
        category: Option<Category>,
    ) -> anyhow::Result<Vec<ServiceTemplate>> {
        self.search_in(query, self.lang.as_deref(), category).await
    }

    /// [`search`](Self::search) in `lang` rather than the finder's language.
    pub async fn search_in(
        &self,
        query: &str,
        lang: Option<&str>,
        category: Option<Category>,
    ) -> anyhow::Result<Vec<ServiceTemplate>> {
        if let Some(root) = &self.local {
            let mut found = local::list(root)?;
            let query = query.to_lowercase();
            found.retain(|t| {
                lang.is_none_or(|lang| t.lang == lang)
                    && category.is_none_or(|c| Category::of(t) == c)
                    && local::matches(t, &query)
            });
            return Ok(found);
        }
        let found = service_templates::search(
            &self.client,
            self.token.as_ref(),
            query,
            lang,
            category.map(Category::as_str),
        )
        .await
        .context("search the service templates")?;
        Ok(found.templates)
    }

    /// A template with its files.
    pub async fn fetch(&self, id: &str) -> anyhow::Result<FetchedTemplate> {
        if let Some(root) = &self.local {
            return local::fetch(root, id);
        }
        service_templates::fetch(&self.client, self.token.as_ref(), id)
            .await
            .with_context(|| format!("fetch the service template {id:?}"))
    }
}

/// Templates read from a directory ([`LOCAL_TEMPLATES_ENV`]) the way the
/// platform reads the examples repository: one directory per template, named
/// by its id, described by its `meta.json`, which isn't one of its files.
pub(crate) mod local {
    use std::path::Path;

    use anyhow::{Context, bail};
    use encore_platform::service_templates::{FetchedTemplate, ServiceTemplate, TemplateFile};

    /// Directories a local checkout may have that the repository doesn't.
    const SKIPPED: [&str; 6] = [
        ".git",
        "node_modules",
        ".venv",
        "target",
        "__pycache__",
        ".next",
    ];

    pub fn list(root: &Path) -> anyhow::Result<Vec<ServiceTemplate>> {
        let mut found = Vec::new();
        let entries =
            std::fs::read_dir(root).with_context(|| format!("read {}", root.display()))?;
        for entry in entries {
            let entry = entry?;
            if !entry.path().join("meta.json").is_file() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            found.push(template(root, &id)?);
        }
        found.sort_by(|a, b| a.title.cmp(&b.title));
        Ok(found)
    }

    /// Match each keyword in the metadata without sending unpublished templates
    /// to the platform. Keep the listing's order for equally matching templates.
    pub(super) fn matches(t: &ServiceTemplate, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let fields = [
            &t.id,
            &t.title,
            &t.description,
            &t.lang,
            &t.category,
            &t.framework,
        ];
        let metadata = fields
            .into_iter()
            .chain(&t.tags)
            .map(|s| s.to_lowercase())
            .collect::<Vec<_>>();
        query
            .split_whitespace()
            .all(|word| metadata.iter().any(|field| field.contains(word)))
    }

    fn template(root: &Path, id: &str) -> anyhow::Result<ServiceTemplate> {
        let path = root.join(id).join("meta.json");
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let meta: serde_json::Value =
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        let field = |name: &str| meta[name].as_str().unwrap_or_default().to_owned();
        Ok(ServiceTemplate {
            id: id.to_owned(),
            title: field("title"),
            description: field("description"),
            lang: field("lang"),
            category: field("category"),
            framework: field("framework"),
            tags: meta["tags"]
                .as_array()
                .map(|tags| {
                    tags.iter()
                        .filter_map(|t| t.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub fn fetch(root: &Path, id: &str) -> anyhow::Result<FetchedTemplate> {
        if id.is_empty() || id.contains(['/', '\\', '.']) {
            bail!("{id:?} is not a valid template ID");
        }
        let dir = root.join(id);
        if !dir.join("meta.json").is_file() {
            bail!("template {id:?} not found in {}", root.display());
        }
        let mut files = Vec::new();
        collect(&dir, &dir, &mut files)?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(FetchedTemplate {
            template: template(root, id)?,
            files,
        })
    }

    /// Every file under `dir` except `meta.json`, with paths relative to
    /// `base`, the template's directory.
    pub fn collect(base: &Path, dir: &Path, files: &mut Vec<TemplateFile>) -> anyhow::Result<()> {
        for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            if entry.file_type()?.is_dir() {
                if !SKIPPED.iter().any(|s| name == *s) {
                    collect(base, &path, files)?;
                }
                continue;
            }
            let relative = path
                .strip_prefix(base)
                .expect("under the template")
                .to_string_lossy()
                .replace('\\', "/");
            if relative == "meta.json" {
                continue;
            }
            // Binary files are skipped, as the platform skips them.
            let Ok(contents) = String::from_utf8(std::fs::read(&path)?) else {
                continue;
            };
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt as _;
                entry.metadata()?.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            files.push(TemplateFile {
                path: relative,
                contents,
                executable,
            });
        }
        Ok(())
    }
}

/// A service written from a template.
#[derive(Debug, Serialize)]
pub struct Created {
    pub name: String,
    /// Where it was written.
    pub dir: PathBuf,
    pub template: ServiceTemplate,
    /// The files written, relative to `dir`.
    pub files: Vec<String>,
}

/// Checks that a service called `name` can go in `dir` of the app at
/// `app_root`, before anything is fetched.
/// Returns where the service goes, as [`check_dir`] resolves `dir`.
pub fn check_new(app_root: &Path, name: &str, dir: &Path) -> anyhow::Result<PathBuf> {
    let existing =
        encore_parser::services::service_names(app_root).context("list the app's services")?;
    check_service_name(name, &existing)?;
    check_dir(dir, app_root)
}

/// Writes the fetched template into `dir` as the service `name`, on `sdk`.
pub fn write(
    fetched: FetchedTemplate,
    app_root: &Path,
    name: &str,
    dir: &Path,
    sdk: &Sdk,
) -> anyhow::Result<Created> {
    // Written where it was checked, which `dir` itself may not spell.
    let dir = check_new(app_root, name, dir)?;
    let files = write_template(&fetched, &dir, name, sdk)?;
    Ok(Created {
        name: name.to_owned(),
        dir,
        template: fetched.template,
        files,
    })
}

/// `query` as the platform searches it, and whether it had to be cut:
/// whitespace collapsed, then its first [`MAX_QUERY_LEN`] characters.
pub fn normalize_query(query: &str) -> (String, bool) {
    let collapsed = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_QUERY_LEN {
        return (collapsed, false);
    }
    let cut: String = collapsed.chars().take(MAX_QUERY_LEN).collect();
    (cut.trim_end().to_owned(), true)
}

/// The prefix the parser reserves for system databases (`encore_`), as a
/// service's name spells it: a template's database is named after the
/// service's [identifier](encore_parser::service::identifier).
const RESERVED_PREFIX: &str = "encore-";

/// Service names are DNS labels, as the parser requires
/// ([`is_valid_name`](encore_parser::service::is_valid_name)): a template
/// names its resources after the service, and its database after the
/// service's identifier, with `_` for `-`.
pub fn check_service_name(name: &str, existing: &BTreeSet<String>) -> anyhow::Result<()> {
    use encore_parser::service::{MAX_NAME_LEN, is_valid_name, normalize_name};
    if !is_valid_name(name) {
        let suggestion = normalize_name(name);
        let hint = if suggestion != name && is_valid_name(&suggestion) {
            format!("; try {suggestion:?}")
        } else {
            String::new()
        };
        bail!(
            "{name:?} is not a valid service name: use lowercase letters, digits, and single \
             hyphens, start with a letter, do not end with a hyphen, and keep it to at most \
             {MAX_NAME_LEN} characters (e.g. \"billing\" or \"user-events\"){hint}"
        );
    }
    if name.starts_with(RESERVED_PREFIX) {
        bail!("{name:?} is not a valid service name: the {RESERVED_PREFIX:?} prefix is reserved");
    }
    if encore_parser::service::is_reserved_component_name(name) {
        bail!("{name:?} is not a valid service name: this name is reserved by Encore");
    }
    if existing.contains(name) {
        bail!("the app already has a service named {name:?}");
    }
    Ok(())
}

/// `dir` must be inside the app, not exist yet (or be empty), and not be inside
/// another service: services never nest. Returns `dir` resolved, which is
/// where the service is to be written: the path checked, however `dir`
/// spells it.
pub fn check_dir(dir: &Path, app_root: &Path) -> anyhow::Result<PathBuf> {
    let resolved = resolve_dir(dir)?;
    let root = encore_lib::paths::canonicalize(app_root)
        .with_context(|| format!("resolve {}", app_root.display()))?;
    if !resolved.starts_with(&root) || resolved == root {
        bail!(
            "{} is not inside the app at {}; choose a directory within it",
            dir.display(),
            app_root.display()
        );
    }

    if resolved.is_dir()
        && std::fs::read_dir(&resolved)
            .with_context(|| format!("read {}", resolved.display()))?
            .next()
            .is_some()
    {
        bail!(
            "{} already exists and is not empty; choose another directory",
            dir.display()
        );
    } else if resolved.exists() && !resolved.is_dir() {
        bail!("{} already exists and is not a directory", dir.display());
    }

    let mut ancestor = resolved.parent();
    while let Some(parent) = ancestor {
        if parent.join("encore.service.json").exists() {
            let which = if parent == root {
                "the app's root directory is itself a service".to_owned()
            } else {
                let shown = parent.strip_prefix(&root).unwrap_or(parent);
                format!("{} is a service", shown.display())
            };
            bail!(
                "{which}, and services cannot be nested; move it into its own directory first \
                 or choose another location"
            );
        }
        if parent == root {
            break;
        }
        ancestor = parent.parent();
    }
    Ok(resolved)
}

/// `dir` as creating it would resolve it. Its nearest existing ancestor is
/// resolved by the filesystem (symlinks, `..`); the rest does not exist yet, so
/// it resolves as `create_dir_all` makes it: each name a new directory, `..`
/// back out of the one just made. Not lexically on the whole path: through a
/// symlink, `..` leads elsewhere than the path's text says.
fn resolve_dir(dir: &Path) -> anyhow::Result<PathBuf> {
    use std::path::Component;

    let mut existing = dir;
    let mut rest = Vec::new();
    while !existing.exists() {
        let last = existing
            .components()
            .next_back()
            .ok_or_else(|| anyhow!("{} is not inside the app", dir.display()))?;
        rest.push(last);
        existing = existing
            .parent()
            .ok_or_else(|| anyhow!("{} is not inside the app", dir.display()))?;
    }
    let mut resolved = encore_lib::paths::canonicalize(existing)
        .with_context(|| format!("resolve {}", existing.display()))?;
    for part in rest.into_iter().rev() {
        match part {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!("{} is not a directory path", dir.display())
            }
        }
    }
    Ok(resolved)
}

/// `name` in kebab-case, for the `{{kebab}}` placeholder: the resource names
/// that must be kebab-case.
pub fn kebab(name: &str) -> String {
    name.replace('_', "-")
}

/// Fills a template file's placeholders: the app templates' `{{name}}` and
/// `{{ident}}`, and `{{kebab}}`.
fn fill(text: &str, name: &str, ident: &str) -> String {
    substitute(&text.replace("{{kebab}}", &kebab(name)), name, ident)
}

/// The JSON schema each component config names, for editors to check it
/// against, by the config's file name. They are published from the
/// `public/schemas` directory of the `encoredev/www` repository.
const CONFIG_SCHEMAS: &[(&str, &str)] = &[
    (
        "encore.service.json",
        "https://encore.dev/schemas/service.schema.json",
    ),
    (
        "encore.gateway.json",
        "https://encore.dev/schemas/gateway.schema.json",
    ),
    (
        "encore.frontend.json",
        "https://encore.dev/schemas/frontend.schema.json",
    ),
];

/// `contents`, the file at `path`, naming its JSON schema if it is a
/// component config: a `"$schema"` key added first, or the one it has set to
/// Encore's. Any other file, or a config whose root is not an object, is left
/// as it is.
fn with_schema(path: &Path, contents: String) -> String {
    let name = path.file_name().and_then(|n| n.to_str());
    let Some((_, url)) = CONFIG_SCHEMAS.iter().find(|(file, _)| Some(*file) == name) else {
        return contents;
    };
    encore_appconfig::files::link::link(encore_appconfig::files::Format::Json, &contents, url)
        .unwrap_or(contents)
}

/// Read from the fetched file list only. A preview never resolves local paths.
pub fn preview(template: &FetchedTemplate, file: Option<&str>) -> anyhow::Result<String> {
    if let Some(path) = file {
        return template
            .files
            .iter()
            .find(|f| f.path == path)
            .map(|f| escape_multiline(&f.contents))
            .ok_or_else(|| anyhow!("no file {path:?} in template {:?}", template.template.id));
    }
    Ok(template
        .files
        .iter()
        .map(|f| format!("{}\n", escape_controls(&f.path)))
        .collect())
}

/// Writes the template's files into `dir`, filling in its placeholders, and
/// returns the paths written, relative to `dir`. A file's `{{sdk_version}}`
/// is `sdk`'s version, spelled for that file ([`Sdk::version_in`]), and a
/// component config names its JSON schema ([`with_schema`]).
pub fn write_template(
    fetched: &FetchedTemplate,
    dir: &Path,
    name: &str,
    sdk: &Sdk,
) -> anyhow::Result<Vec<String>> {
    write_files(&fetched.files, dir, name, sdk)
}

/// Writes template `files` into `dir` as [`write_template`] does, for any
/// template, a service's or an app's.
pub fn write_files(
    files: &[TemplateFile],
    dir: &Path,
    name: &str,
    sdk: &Sdk,
) -> anyhow::Result<Vec<String>> {
    let ident = identifier(name);
    let mut written = Vec::with_capacity(files.len());
    for file in files {
        let relative = fill(&file.path, name, &ident);
        let relative_path = Path::new(&relative);
        // The platform serves the paths, so they are checked like any input.
        if relative_path.is_absolute()
            || relative_path
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            bail!("the template has a file outside its directory: {relative:?}");
        }

        let path = dir.join(relative_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        let contents = with_schema(
            relative_path,
            fill(&file.contents, name, &ident).replace(SDK_VERSION, &sdk.version_in(&relative)),
        );
        std::fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
        #[cfg(unix)]
        if file.executable {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("make {} executable", path.display()))?;
        }
        written.push(relative);
    }
    written.sort();
    Ok(written)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use encore_platform::service_templates::TemplateFile;

    pub fn template(id: &str, title: &str, lang: &str, category: &str) -> ServiceTemplate {
        ServiceTemplate {
            id: id.into(),
            title: title.into(),
            description: format!("What {title} does."),
            lang: lang.into(),
            category: category.into(),
            framework: String::new(),
            tags: vec![],
        }
    }

    fn sdk() -> Sdk {
        Sdk {
            version: "2.0.0-alpha.9".into(),
            source: super::super::setup::SdkSource::Released,
        }
    }

    fn fetched(files: &[(&str, &str, bool)]) -> FetchedTemplate {
        FetchedTemplate {
            template: template("go-todo-api", "Todo REST API", "go", "demo"),
            files: files
                .iter()
                .map(|(path, contents, executable)| TemplateFile {
                    path: (*path).into(),
                    contents: (*contents).into(),
                    executable: *executable,
                })
                .collect(),
        }
    }

    #[test]
    fn local_search_matches_all_keywords_across_metadata() {
        let mut stripe = template(
            "typescript-stripe",
            "Stripe Checkout",
            "typescript",
            "integration",
        );
        stripe.tags.push("Webhooks".into());
        assert!(local::matches(&stripe, ""));
        assert!(local::matches(&stripe, "stripe webhook"));
        assert!(local::matches(&stripe, "typescript-stripe"));
        assert!(!local::matches(&stripe, "github webhook"));
        assert!(!local::matches(
            &template("python-flask", "Flask", "python", "framework"),
            "stripe webhook"
        ));
    }

    #[test]
    fn preview_lists_paths_and_returns_only_the_requested_source() {
        let template = fetched(&[
            ("src/main.rs", "fn main() {}", false),
            ("README.md", "other", false),
        ]);
        assert_eq!(
            preview(&template, None).unwrap(),
            "src/main.rs\nREADME.md\n"
        );
        assert_eq!(
            preview(&template, Some("src/main.rs")).unwrap(),
            "fn main() {}"
        );
        assert!(preview(&template, Some("../README.md")).is_err());
    }

    #[test]
    fn preview_escapes_controls_without_losing_source_layout() {
        let path = "src/\x1b[2J\nmain.rs";
        let source = "fn main() {\r\n\t// å\x1b]0;title\x07\r\u{9b}2J\n}\n";
        let template = fetched(&[(path, source, false)]);
        let names = preview(&template, None).unwrap();
        assert_eq!(names.lines().count(), 1);
        let text = preview(&template, Some(path)).unwrap();
        assert!(text.starts_with("fn main() {\n\t// å"));
        assert!(text.ends_with("\n}\n"));
        assert!(
            !names
                .chars()
                .chain(text.chars())
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        );
        assert_eq!(template.files[0].contents, source);
    }

    #[test]
    fn terminal_listing_escapes_all_remote_fields_before_wrapping() {
        let mut item = template("id\x1b[2J", "Title\r\nrow", "go\x07", "demo");
        item.description = "Description\u{9b}2J".into();
        let output = render_terminal(sections(&[item]));
        assert!(!output.chars().any(|c| c.is_control() && c != '\n'));
        for field in ["id\x1b[2J", "Title\r\nrow", "go\x07", "Description\u{9b}2J"] {
            assert!(output.contains(&escape_controls(field)));
        }
    }

    #[test]
    fn groups_templates_into_every_section_in_order() {
        let templates = vec![
            template("typescript-stripe", "Stripe", "typescript", "integration"),
            template("python-fastapi", "FastAPI", "python", "framework"),
            template("go-url-shortener", "URL Shortener", "go", "demo"),
            template("go-hello-world", "Hello World", "go", "demo"),
            template("future", "From a newer catalog", "go", "tutorial"),
        ];
        let sections = sections(&templates);
        let shown: Vec<(Category, Vec<&str>)> = sections
            .iter()
            .map(|s| {
                (
                    s.category,
                    s.templates.iter().map(|t| t.id.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            vec![
                (Category::Integration, vec!["typescript-stripe"]),
                (Category::Framework, vec!["python-fastapi"]),
                // Sorted by title; an unknown category is listed as a demo.
                (
                    Category::Demo,
                    vec!["future", "go-hello-world", "go-url-shortener"]
                ),
            ]
        );

        let plain = render_plain(&sections);
        assert!(
            plain.starts_with("Integrations (1): third-party services"),
            "{plain}"
        );
        assert!(
            plain.contains("  typescript-stripe  typescript  Stripe\n"),
            "{plain}"
        );
        assert!(plain.contains("What Stripe does."), "{plain}");
        assert_eq!(
            only(self::sections(&templates), Some(Category::Framework)).len(),
            1
        );

        let mut long = template("x", "Long", "go", "demo");
        long.description = "word ".repeat(60);
        let wrapped = render_plain(&self::sections(&[long]));
        assert!(
            wrapped.lines().all(|l| l.chars().count() <= WRAP_AT),
            "{wrapped}"
        );
        assert_eq!(wrapped.matches("word").count(), 60, "{wrapped}");

        let empty = render_plain(&self::sections(&[]));
        assert_eq!(empty.matches("(none yet)").count(), 3, "{empty}");
    }

    #[test]
    fn each_component_config_names_its_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("shop");
        write_template(
            &fetched(&[
                (
                    "encore.service.json",
                    "{\n  \"name\": \"{{name}}\",\n  \"lang\": \"go\"\n}\n",
                    false,
                ),
                (
                    "edge/encore.gateway.json",
                    r#"{"$schema": "https://example.com/old.json", "name": "api"}"#,
                    false,
                ),
                ("web/encore.frontend.json", "{}", false),
                ("config/encore.service.json.example", "{}", false),
                ("data.json", "[]", false),
            ]),
            &dir,
            "shop",
            &sdk(),
        )
        .unwrap();
        let read = |path: &str| std::fs::read_to_string(dir.join(path)).unwrap();

        // Added first, indented as the file is.
        assert_eq!(
            read("encore.service.json"),
            "{\n  \"$schema\": \"https://encore.dev/schemas/service.schema.json\",\n  \"name\": \"shop\",\n  \"lang\": \"go\"\n}\n"
        );
        // One the template names is replaced with Encore's.
        assert_eq!(
            read("edge/encore.gateway.json"),
            r#"{"$schema": "https://encore.dev/schemas/gateway.schema.json", "name": "api"}"#
        );
        assert_eq!(
            read("web/encore.frontend.json"),
            r#"{"$schema": "https://encore.dev/schemas/frontend.schema.json"}"#
        );
        // Any other file is written as it is.
        assert_eq!(read("config/encore.service.json.example"), "{}");
        assert_eq!(read("data.json"), "[]");
    }

    #[test]
    fn writes_the_template_with_its_placeholders_filled() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("todo-list");
        let written = write_template(
            &fetched(&[
                (
                    "encore.service.json",
                    r#"{"name": "{{name}}", "prefix": "/{{name}}"}"#,
                    false,
                ),
                ("go.mod", "module {{ident}}", false),
                ("topics.ts", r#"new Topic("{{kebab}}-events")"#, false),
                ("scripts/run.sh", "#!/bin/sh", true),
                (
                    "package.json",
                    r#"{"dependencies": {"@encore.dev/sdk": "{{sdk_version}}"}}"#,
                    false,
                ),
                (
                    "pyproject.toml",
                    r#"dependencies = ["encore-dev=={{sdk_version}}"]"#,
                    false,
                ),
            ]),
            &dir,
            "todo-list",
            &sdk(),
        )
        .unwrap();

        assert_eq!(
            written,
            vec![
                "encore.service.json",
                "go.mod",
                "package.json",
                "pyproject.toml",
                "scripts/run.sh",
                "topics.ts"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("encore.service.json")).unwrap(),
            r#"{"$schema": "https://encore.dev/schemas/service.schema.json", "name": "todo-list", "prefix": "/todo-list"}"#
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("topics.ts")).unwrap(),
            r#"new Topic("todo-list-events")"#
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("go.mod")).unwrap(),
            "module todo_list"
        );
        // The SDK version, as each ecosystem spells it.
        assert_eq!(
            std::fs::read_to_string(dir.join("package.json")).unwrap(),
            r#"{"dependencies": {"@encore.dev/sdk": "2.0.0-alpha.9"}}"#
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("pyproject.toml")).unwrap(),
            r#"dependencies = ["encore-dev==2.0.0a9"]"#
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.join("scripts/run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111);
        }
    }

    #[test]
    fn refuses_a_file_outside_the_service() {
        let tmp = tempfile::tempdir().unwrap();
        for path in ["../escape.txt", "/etc/passwd", "a/../../b"] {
            let err = write_template(
                &fetched(&[(path, "x", false)]),
                &tmp.path().join("svc"),
                "svc",
                &sdk(),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("outside its directory"),
                "{path}: {err}"
            );
        }
    }

    #[test]
    fn checks_the_service_name() {
        let existing: BTreeSet<String> = ["users".to_owned()].into();
        for good in ["billing", "user-events", "a1-b2", "x"] {
            assert!(check_service_name(good, &existing).is_ok(), "{good:?}");
        }
        let too_long = "a".repeat(encore_parser::service::MAX_NAME_LEN + 1);
        for bad in [
            "",
            "Billing",
            "2fa",
            "a/b",
            "a b",
            "../x",
            "user_events",
            "trailing-",
            "a--b",
            "encore-users",
            "all",
            "shared",
            too_long.as_str(),
        ] {
            assert!(check_service_name(bad, &existing).is_err(), "{bad:?}");
        }
        let err = check_service_name("users", &existing).unwrap_err();
        assert!(err.to_string().contains("already has a service"), "{err}");
        let err = check_service_name("UserEvents", &existing).unwrap_err();
        assert!(err.to_string().contains(r#"try "user-events""#), "{err}");
        assert_eq!(kebab("user_events"), "user-events");
    }

    #[test]
    fn cuts_the_query_like_the_platform_does() {
        let at_limit = "é".repeat(MAX_QUERY_LEN);
        assert_eq!(normalize_query(&at_limit), (at_limit.clone(), false));
        assert_eq!(
            normalize_query(&"é".repeat(MAX_QUERY_LEN + 5)),
            (at_limit, true)
        );
        assert_eq!(
            normalize_query("  a todo\n\tapi "),
            ("a todo api".to_owned(), false)
        );
        // Whitespace collapses first, and the cut leaves no trailing space.
        let (cut, truncated) = normalize_query(&format!("{}end", "a  ".repeat(60)));
        assert!(truncated);
        assert_eq!(cut, "a ".repeat(50).trim_end());
    }

    #[test]
    fn checks_where_the_service_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("users")).unwrap();
        std::fs::write(root.join("users/encore.service.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("full")).unwrap();
        std::fs::write(root.join("full/file"), "").unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();

        let canonical = encore_lib::paths::canonicalize(root).unwrap();
        assert_eq!(
            check_dir(&root.join("billing"), root).unwrap(),
            canonical.join("billing")
        );
        assert!(check_dir(&root.join("backend/billing"), root).is_ok());
        assert!(check_dir(&root.join("empty"), root).is_ok());
        // `..` and `.` resolve as creating the directory would, and what is
        // returned, the path written to, is the path checked.
        assert_eq!(
            check_dir(&root.join("users/../x/./billing"), root).unwrap(),
            canonical.join("x/billing")
        );
        assert_eq!(
            check_dir(&root.join("x/../billing"), root).unwrap(),
            canonical.join("billing")
        );

        let err = |dir: &Path| check_dir(dir, root).unwrap_err().to_string();
        assert!(err(&root.join("full")).contains("not empty"));
        // Through directories that do not exist yet, `..` still leads to the
        // existing service, or to the app root, and is refused there.
        assert!(err(&root.join("x/../users")).contains("not empty"));
        assert!(err(&root.join("x/y/../../users")).contains("not empty"));
        assert!(err(&root.join("x/..")).contains("not inside the app"));
        assert!(err(&root.join("x/../users/sub")).contains("users is a service"));
        assert!(err(&root.join("users/sub")).contains("users is a service"));
        assert!(err(&root.join("../outside")).contains("not inside the app"));
        assert!(err(root).contains("not inside the app"));

        // An app whose root is a service, as `encore app new` makes it, has no
        // room for another.
        std::fs::write(root.join("encore.service.json"), "{}").unwrap();
        assert!(err(&root.join("billing")).contains("root directory is itself a service"));
    }
}
