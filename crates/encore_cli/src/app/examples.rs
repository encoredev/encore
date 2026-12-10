//! The example apps `encore app new` can start from: listed and fetched from
//! the platform (or a local directory), and written into the new app.
//!
//! The platform serves them from the examples repository's `apps/` directory,
//! next to the service templates in `services/`, and an app template's files
//! are written by the same code as a service template's: the placeholders and
//! the path checks are the same, with `{{name}}` the app's name.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::bail;
use encore_platform::app_templates::{self, AppTemplate, FetchedAppTemplate};
use encore_platform::{PlatformClient, PlatformError, Secret};

use crate::service::catalog;
use crate::service::setup::{self, Sdk};

/// A directory of app templates laid out as the examples repository's
/// `apps/` is, used instead of the platform's: for trying one before it is
/// merged.
pub const LOCAL_APP_TEMPLATES_ENV: &str = "ENCORE_APP_TEMPLATES_DIR";

/// How a new app starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// With nothing but its manifest.
    Empty,
    /// From the app template with this id.
    Template(String),
}

/// The template asked for does not exist. Typed, so the caller can tell it
/// from a fetch that failed and list the templates there are.
#[derive(Debug, thiserror::Error)]
#[error("there is no template {id:?}{}", .root.as_ref().map(|r| format!(" in {}", r.display())).unwrap_or_default())]
pub struct NoSuchTemplate {
    pub id: String,
    /// The local directory it was looked for in ([`LOCAL_APP_TEMPLATES_ENV`]).
    pub root: Option<PathBuf>,
}

/// Where the app templates come from.
pub trait AppTemplates {
    /// Every template, by id. Empty when the platform offers none, including
    /// a platform too old to serve them.
    fn list(&self) -> anyhow::Result<Vec<AppTemplate>>;

    /// A template with its files.
    fn fetch(&self, id: &str) -> anyhow::Result<FetchedAppTemplate>;
}

/// The templates of the platform this CLI is pointed at, or of
/// [`LOCAL_APP_TEMPLATES_ENV`] when it is set. Connects on first use, so a
/// command that never asks costs nothing.
#[derive(Default)]
pub struct PlatformTemplates {
    connection: std::sync::OnceLock<Result<Connection, String>>,
}

struct Connection {
    runtime: tokio::runtime::Runtime,
    client: PlatformClient,
    token: Option<Secret>,
}

impl PlatformTemplates {
    fn local() -> Option<PathBuf> {
        std::env::var_os(LOCAL_APP_TEMPLATES_ENV)
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
    }

    fn connection(&self) -> anyhow::Result<&Connection> {
        let connection = self.connection.get_or_init(|| {
            let connect = || -> anyhow::Result<Connection> {
                let runtime = crate::runtime()?;
                let client: PlatformClient = crate::session::client::<anyhow::Error>()?;
                // Templates need no account; a token only attributes the request.
                let token = runtime.block_on(crate::session::optional_token(&client));
                Ok(Connection {
                    runtime,
                    client,
                    token,
                })
            };
            connect().map_err(|err| format!("{err:#}"))
        });
        connection.as_ref().map_err(|err| anyhow::anyhow!("{err}"))
    }
}

impl AppTemplates for PlatformTemplates {
    fn list(&self) -> anyhow::Result<Vec<AppTemplate>> {
        if let Some(root) = Self::local() {
            return local::list(&root);
        }
        let conn = self.connection()?;
        match conn
            .runtime
            .block_on(app_templates::list(&conn.client, conn.token.as_ref(), None))
        {
            Ok(templates) => Ok(templates),
            // A platform that predates app templates has no such endpoint.
            Err(err) if is_not_found(&err) => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    fn fetch(&self, id: &str) -> anyhow::Result<FetchedAppTemplate> {
        if let Some(root) = Self::local() {
            return local::fetch(&root, id);
        }
        let conn = self.connection()?;
        conn.runtime
            .block_on(app_templates::fetch(&conn.client, conn.token.as_ref(), id))
            .map_err(|err| match err.code() {
                Some("template_not_found") => NoSuchTemplate {
                    id: id.to_owned(),
                    root: None,
                }
                .into(),
                _ => anyhow::Error::new(err).context(format!("fetch the template {id:?}")),
            })
    }
}

fn is_not_found(err: &PlatformError) -> bool {
    match err {
        // An unknown route may answer without the platform's envelope.
        PlatformError::Malformed { status, .. } => *status == 404,
        _ => err.http_status() == Some(404),
    }
}

/// App templates read from a directory ([`LOCAL_APP_TEMPLATES_ENV`]) the way
/// the platform reads the examples repository: one directory per template,
/// named by its id, described by its `meta.json`, which isn't one of its files.
mod local {
    use std::path::Path;

    use anyhow::{Context, bail};
    use encore_platform::app_templates::{AppTemplate, FetchedAppTemplate};

    use super::NoSuchTemplate;
    use crate::service::catalog::local::collect;

    pub fn list(root: &Path) -> anyhow::Result<Vec<AppTemplate>> {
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
        found.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(found)
    }

    fn template(root: &Path, id: &str) -> anyhow::Result<AppTemplate> {
        let path = root.join(id).join("meta.json");
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let meta: serde_json::Value =
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        let field = |name: &str| meta[name].as_str().unwrap_or_default().to_owned();
        let strings = |name: &str| -> Vec<String> {
            meta[name]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|t| t.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok(AppTemplate {
            id: id.to_owned(),
            title: field("title"),
            description: field("description"),
            langs: strings("langs"),
            tags: strings("tags"),
        })
    }

    pub fn fetch(root: &Path, id: &str) -> anyhow::Result<FetchedAppTemplate> {
        if id.is_empty() || id.contains(['/', '\\', '.']) {
            bail!("{id:?} is not a valid template ID");
        }
        let dir = root.join(id);
        if !dir.join("meta.json").is_file() {
            return Err(NoSuchTemplate {
                id: id.to_owned(),
                root: Some(root.to_owned()),
            }
            .into());
        }
        let mut files = Vec::new();
        collect(&dir, &dir, &mut files)?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(FetchedAppTemplate {
            template: template(root, id)?,
            files,
        })
    }
}

/// Writes the template's files into the app at `app_root`, named `name`, on
/// `sdk`, and returns the paths written, relative to `app_root`.
pub fn write(
    fetched: &FetchedAppTemplate,
    app_root: &Path,
    name: &str,
    sdk: &Sdk,
) -> anyhow::Result<Vec<String>> {
    let manifest = encore_lib::manifest::AppManifest::RELATIVE_PATH;
    if fetched.files.iter().any(|f| f.path == manifest) {
        bail!("the template has its own {manifest}");
    }
    catalog::write_files(&fetched.files, app_root, name, sdk)
}

/// The directories of the services among `written`, relative to the app's
/// root: those with an `encore.service.json`.
pub fn service_dirs(written: &[String]) -> Vec<String> {
    let dirs: BTreeSet<String> = written
        .iter()
        .filter_map(|path| {
            let dir = path.strip_suffix("encore.service.json")?;
            Some(dir.trim_end_matches('/').to_owned())
        })
        .collect();
    dirs.into_iter().collect()
}

/// What installing the services' dependencies did.
#[derive(Debug, Default)]
pub struct Installed {
    /// The services whose dependencies were installed, as shown.
    pub done: Vec<String>,
    /// One for each service whose dependencies could not be.
    pub warnings: Vec<String>,
}

/// Installs the dependencies of each service in `dirs`, relative to
/// `app_root`. A Go module is also put on this CLI's SDK and tidied, since a
/// template ships no `go.sum`.
pub fn install(app_root: &Path, dirs: &[String], sdk: &Sdk) -> Installed {
    let mut result = Installed::default();
    let runtime = match crate::runtime() {
        Ok(runtime) => runtime,
        Err(err) => {
            result
                .warnings
                .push(format!("could not install dependencies: {err:#}"));
            return result;
        }
    };
    for dir in dirs {
        let path = app_root.join(dir);
        let shown = if dir.is_empty() { "." } else { dir.as_str() };
        let mut errors = Vec::new();
        if let Some(installed) = runtime.block_on(setup::install(&path, sdk, true))
            && let Some(error) = installed.error
        {
            errors.push(error);
        }
        if path.join("go.mod").is_file()
            && let Err(error) = crate::sdk_deps::complete_go_module(&path, app_root)
        {
            errors.push(error.to_string());
        }
        if errors.is_empty() {
            result.done.push(shown.to_owned());
        }
        result.warnings.extend(
            errors
                .into_iter()
                .map(|error| format!("could not install dependencies in {shown}: {error}")),
        );
    }
    result
}

/// Picker label for a template: its title and languages.
pub fn label(template: &AppTemplate) -> String {
    let langs: Vec<&str> = template.langs.iter().map(|l| lang_name(l)).collect();
    format!("{} ({})", template.title, langs.join(", "))
}

/// One line per template, its ID and then its [`label`], for naming the
/// templates in a message.
pub fn listing(templates: &[AppTemplate]) -> String {
    let width = templates.iter().map(|t| t.id.len()).max().unwrap_or(0);
    templates
        .iter()
        .map(|t| format!("  {:<width$}  {}", t.id, label(t)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn lang_name(lang: &str) -> &str {
    match lang {
        "go" => "Go",
        "typescript" => "TypeScript",
        "python" => "Python",
        "rust" => "Rust",
        other => other,
    }
}

#[cfg(test)]
pub(super) mod test_double {
    use super::*;
    use encore_platform::service_templates::TemplateFile;

    /// Templates held in memory.
    #[derive(Default)]
    pub struct Fake {
        pub templates: Vec<AppTemplate>,
        pub files: Vec<TemplateFile>,
        pub fail_list: bool,
        pub fail_fetch: bool,
        pub listed: std::cell::Cell<bool>,
    }

    impl Fake {
        /// One template, `hello`, with `files`.
        pub fn with(files: &[(&str, &str)]) -> Fake {
            Fake {
                templates: vec![template("hello", "Hello World", &["typescript"])],
                files: files
                    .iter()
                    .map(|(path, contents)| TemplateFile {
                        path: (*path).to_owned(),
                        contents: (*contents).to_owned(),
                        executable: false,
                    })
                    .collect(),
                ..Fake::default()
            }
        }
    }

    pub fn template(id: &str, title: &str, langs: &[&str]) -> AppTemplate {
        AppTemplate {
            id: id.to_owned(),
            title: title.to_owned(),
            description: String::new(),
            langs: langs.iter().map(|l| (*l).to_owned()).collect(),
            tags: Vec::new(),
        }
    }

    impl AppTemplates for Fake {
        fn list(&self) -> anyhow::Result<Vec<AppTemplate>> {
            self.listed.set(true);
            if self.fail_list {
                bail!("connection refused");
            }
            Ok(self.templates.clone())
        }

        fn fetch(&self, id: &str) -> anyhow::Result<FetchedAppTemplate> {
            if self.fail_fetch {
                bail!("connection reset");
            }
            let template = self
                .templates
                .iter()
                .find(|t| t.id == id)
                .cloned()
                .ok_or_else(|| NoSuchTemplate {
                    id: id.to_owned(),
                    root: None,
                })?;
            Ok(FetchedAppTemplate {
                template,
                files: self.files.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_double::Fake;
    use super::*;
    use crate::service::setup::SdkSource;

    fn sdk() -> Sdk {
        Sdk {
            version: "2.0.0-beta.9".into(),
            source: SdkSource::Released,
        }
    }

    fn fetched(files: &[(&str, &str)]) -> FetchedAppTemplate {
        Fake::with(files).fetch("hello").unwrap()
    }

    #[test]
    fn writes_files_with_the_app_name() {
        let tmp = tempfile::tempdir().unwrap();
        let written = write(
            &fetched(&[
                ("README.md", "# {{name}}"),
                ("hello/package.json", r#"{"v": "{{sdk_version}}"}"#),
                ("hello/pyproject.toml", "encore-dev=={{sdk_version}}"),
            ]),
            tmp.path(),
            "myapp",
            &sdk(),
        )
        .unwrap();
        assert_eq!(
            written,
            ["README.md", "hello/package.json", "hello/pyproject.toml"]
        );
        let read = |p: &str| std::fs::read_to_string(tmp.path().join(p)).unwrap();
        assert_eq!(read("README.md"), "# myapp");
        assert_eq!(read("hello/package.json"), r#"{"v": "2.0.0-beta.9"}"#);
        assert_eq!(read("hello/pyproject.toml"), "encore-dev==2.0.0b9");
    }

    #[test]
    fn refuses_paths_outside_the_app() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        std::fs::create_dir(&app).unwrap();
        let err = write(&fetched(&[("../x", "x")]), &app, "myapp", &sdk()).unwrap_err();
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(!tmp.path().join("x").exists());
    }

    #[test]
    fn refuses_an_app_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let err = write(
            &fetched(&[("a.txt", "a"), ("encore.app.json", "{}")]),
            tmp.path(),
            "myapp",
            &sdk(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("encore.app.json"), "{err}");
        assert!(!tmp.path().join("a.txt").exists());
    }

    #[test]
    fn reads_a_local_template_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("uptime");
        std::fs::create_dir_all(app.join("site/node_modules/x")).unwrap();
        std::fs::write(
            app.join("meta.json"),
            r#"{"title": "Uptime", "description": "D", "langs": ["typescript", "go"]}"#,
        )
        .unwrap();
        std::fs::write(app.join("site/encore.service.json"), "{}").unwrap();
        std::fs::write(app.join("site/node_modules/x/index.js"), "").unwrap();
        // Not a template: no meta.json.
        std::fs::create_dir(tmp.path().join("notes")).unwrap();

        let listed = local::list(tmp.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "uptime");
        assert_eq!(listed[0].langs, ["typescript", "go"]);

        let fetched = local::fetch(tmp.path(), "uptime").unwrap();
        let paths: Vec<&str> = fetched.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["site/encore.service.json"]);

        assert!(local::fetch(tmp.path(), "../uptime").is_err());
        assert!(local::fetch(tmp.path(), "notes").is_err());
    }

    #[test]
    fn finds_the_service_dirs() {
        let written: Vec<String> = [
            "README.md",
            "gateway/encore.gateway.json",
            "monitor/encore.service.json",
            "monitor/main.go",
            "site/encore.service.json",
            "encore.service.json",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(service_dirs(&written), ["", "monitor", "site"]);
    }

    #[test]
    fn labels_name_the_languages() {
        let t = test_double::template("uptime", "Uptime Monitor", &["typescript", "go"]);
        assert_eq!(label(&t), "Uptime Monitor (TypeScript, Go)");
    }
}
