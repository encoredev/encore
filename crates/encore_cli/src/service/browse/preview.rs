//! What the picker shows of a template before it is added: its files, with the
//! service's name filled in, and what it would add to the app.
//!
//! "What it adds" comes from the same parse-and-diff `encore service new`
//! prints once the service exists ([`setup::added`]), run on the template on
//! its own: its files are written into a scratch directory, as the only
//! service of an otherwise empty app, and parsed there. Nothing is written
//! into the user's app.

use std::collections::BTreeMap;
use std::path::Path;

use encore_parser::ParseSession;
use encore_parser::ir::Resource;
use encore_platform::service_templates::FetchedTemplate;

use crate::app::template::{identifier, service_name};
use crate::service::catalog::{self, kebab};
use crate::service::setup::{self, Added, SDK_VERSION, Sdk};

/// A template as the picker previews it.
pub struct Preview {
    /// The name its files are shown with: the one suggested for it.
    pub name: String,
    pub fetched: FetchedTemplate,
    /// Its files, in [`tree`] order.
    pub files: Vec<PreviewFile>,
    /// The template's files as a tree, for listing them.
    pub tree: Vec<TreeRow>,
    /// What it adds, or why that couldn't be worked out.
    pub adds: Result<Added, String>,
}

impl Preview {
    /// How many lines its files have, together.
    pub fn line_count(&self) -> usize {
        self.files.iter().map(|f| f.lines.len()).sum()
    }
}

/// One file of a template, filled in for showing.
pub struct PreviewFile {
    /// Relative to the service's directory.
    pub path: String,
    pub lines: Vec<Vec<Segment>>,
    /// What the declaration on a line adds, by 0-based line.
    pub notes: BTreeMap<usize, Note>,
}

/// A run of a line's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    /// Whether it is the service's name, filled in for a placeholder.
    pub filled: bool,
}

/// What a declaration adds: "Postgres database stripe".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub kind: &'static str,
    pub name: String,
    /// A secret, which needs setting before the service can use it.
    pub secret: bool,
    /// For a secret that is the service's own, the service, as the parse
    /// scopes it: what its value is looked up under.
    pub service: Option<String>,
}

/// A row of a file tree: `├─ index.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    /// The branch lines before the name.
    pub prefix: String,
    /// The file's or directory's name; a directory's ends in `/`.
    pub name: String,
    /// The file's index in [`Preview::files`]; `None` for a directory.
    pub file: Option<usize>,
}

/// The name a template's service is suggested to have: its id without the
/// language it is written in, as a service name (`typescript-stripe` is
/// `stripe`, `go-hello-world` is `hello-world`).
pub fn suggested_name(id: &str) -> String {
    let rest = ["typescript-", "python-", "rust-", "go-"]
        .iter()
        .find_map(|prefix| id.strip_prefix(prefix))
        .unwrap_or(id);
    service_name(rest)
}

/// Builds the preview of `fetched`, with its service named `name`. Parses, so
/// it belongs off the async workers.
pub fn build(fetched: FetchedTemplate, name: &str, sdk: &Sdk) -> Preview {
    let ident = identifier(name);
    let paths: Vec<String> = fetched
        .files
        .iter()
        .map(|f| fill_plain(&f.path, name, &ident))
        .collect();
    let (tree, order) = tree(&paths);
    let (adds, mut notes) = match scratch_parse(&fetched, name, sdk) {
        Ok((adds, notes)) => (Ok(adds), notes),
        Err(err) => (Err(err), BTreeMap::new()),
    };
    let files = order
        .iter()
        .map(|&i| {
            let file = &fetched.files[i];
            let path = paths[i].clone();
            let version = sdk.version_in(&path);
            PreviewFile {
                lines: fill_lines(&file.contents, name, &ident, &version),
                notes: notes.remove(&path).unwrap_or_default(),
                path,
            }
        })
        .collect();
    Preview {
        name: name.to_owned(),
        fetched,
        files,
        tree,
        adds,
    }
}

/// `text` with the placeholders filled, as [`catalog`] writes it.
fn fill_plain(text: &str, name: &str, ident: &str) -> String {
    text.replace("{{kebab}}", &kebab(name))
        .replace("{{name}}", name)
        .replace("{{ident}}", ident)
}

/// `contents` split into lines, with the placeholders filled and the service's
/// name marked where it was filled in.
fn fill_lines(contents: &str, name: &str, ident: &str, version: &str) -> Vec<Vec<Segment>> {
    let kebab = kebab(name);
    let fills: [(&str, &str, bool); 4] = [
        ("{{name}}", name, true),
        ("{{ident}}", ident, true),
        ("{{kebab}}", &kebab, true),
        (SDK_VERSION, version, false),
    ];
    contents
        .lines()
        .map(|line| {
            let mut segments: Vec<Segment> = Vec::new();
            let mut push = |text: &str, filled: bool| {
                if text.is_empty() {
                    return;
                }
                match segments.last_mut() {
                    Some(last) if last.filled == filled => last.text.push_str(text),
                    _ => segments.push(Segment {
                        text: text.to_owned(),
                        filled,
                    }),
                }
            };
            let mut rest = line;
            loop {
                let next = fills
                    .iter()
                    .filter_map(|(placeholder, value, filled)| {
                        rest.find(placeholder)
                            .map(|at| (at, *placeholder, *value, *filled))
                    })
                    .min_by_key(|(at, ..)| *at);
                let Some((at, placeholder, value, filled)) = next else {
                    push(rest, false);
                    break;
                };
                push(&rest[..at], false);
                push(value, filled);
                rest = &rest[at + placeholder.len()..];
            }
            segments
        })
        .collect()
}

/// Notes by file (relative to the service's directory), then 0-based line.
type Notes = BTreeMap<String, BTreeMap<usize, Note>>;

/// The gateways a service template declares: the one its service hosts,
/// named after the service, and those of the `encore.gateway.json` files the
/// parse of the scratch app at `root` finds, the template's written to `dir`
/// — found by discovery's own walk, so a file the template ignores counts as
/// it does for the parse: not at all. A file that doesn't read as JSON
/// declares none here; the parse says what is wrong with it.
fn template_gateways(root: &std::path::Path, dir: &std::path::Path, service: &str) -> Vec<String> {
    let mut gateways = Vec::new();
    if read_json(&dir.join("encore.service.json")).is_some_and(|c| c.get("gateway").is_some()) {
        gateways.push(service.to_owned());
    }
    let files = encore_parser::discover::app_walker(root)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name() == "encore.gateway.json");
    for entry in files {
        if let Some(config) = read_json(entry.path())
            && let Some(name) = config.get("name").and_then(serde_json::Value::as_str)
        {
            gateways.push(name.to_owned());
        }
    }
    gateways
}

/// The gateways the template's service names, in its expose rules and its
/// frontend's `gateways`: the user's app's, which the scratch app stands in
/// for.
fn named_gateways(dir: &std::path::Path) -> Vec<String> {
    let Some(config) = read_json(&dir.join("encore.service.json")) else {
        return Vec::new();
    };
    let names = |value: Option<&serde_json::Value>, key: Option<&str>| -> Vec<String> {
        value
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| match key {
                Some(key) => item.get(key),
                None => Some(item),
            })
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let mut gateways = names(config.pointer("/api/expose"), Some("gateway"));
    gateways.extend(names(config.pointer("/frontend/gateways"), None));
    gateways.sort();
    gateways.dedup();
    gateways
}

/// `path`'s contents, read as JSON.
fn read_json(path: &std::path::Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

/// What the template adds, read from a parse of it on its own, and where in
/// its files each thing is declared.
fn scratch_parse(
    fetched: &FetchedTemplate,
    name: &str,
    sdk: &Sdk,
) -> Result<(Added, Notes), String> {
    let tmp = tempfile::tempdir().map_err(|err| format!("make a scratch directory: {err}"))?;
    let root = encore_lib::paths::canonicalize(tmp.path())
        .map_err(|err| format!("resolve the scratch directory: {err}"))?;
    let dir = root.join(name);
    catalog::write_template(fetched, &dir, name, sdk).map_err(|err| format!("{err:#}"))?;
    // The user's app declares its gateways; the scratch app stands in with
    // one of each the template names but doesn't declare, for its expose
    // rules and its frontend to name.
    let declared = template_gateways(&root, &dir, name);
    let scratch_gateways: Vec<String> = named_gateways(&dir)
        .into_iter()
        .filter(|gateway| gateway != name && !declared.contains(gateway))
        .collect();
    for gateway in &scratch_gateways {
        let gateway_dir = root.join(".scratch-gateways").join(gateway);
        std::fs::create_dir_all(&gateway_dir)
            .and_then(|()| {
                std::fs::write(
                    gateway_dir.join("encore.gateway.json"),
                    format!(r#"{{ "name": "{gateway}" }}"#),
                )
            })
            .map_err(|err| format!("write the scratch gateway: {err}"))?;
    }

    let session = ParseSession::seed(root.clone());
    let out = session.output();
    let rendered = crate::daemon::parser::render(&out, session.files_by_id(), &root, false);
    if rendered.error_count > 0 {
        let first = rendered
            .diagnostics
            .iter()
            .flat_map(|d| d.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("the template does not parse")
            .trim()
            .to_owned();
        return Err(first);
    }
    let mut resources = std::sync::Arc::unwrap_or_clone(rendered.meta)
        .data
        .resources
        .unwrap_or_default();
    // The scratch gateways aren't the template's to add.
    for gateway in &scratch_gateways {
        resources.gateways.remove(gateway);
    }
    let added = setup::added(&Default::default(), &resources, name, |_, _| false);

    let mut notes = Notes::new();
    for (info, at) in out
        .metadata
        .resources
        .iter()
        .zip(&out.definitions.resources)
    {
        let Some(mut note) = note(&info.resource) else {
            continue;
        };
        if note.secret {
            note.service = added
                .secrets
                .iter()
                .find(|s| s.name == note.name)
                .and_then(|s| s.service.clone());
        }
        let Ok(path) = Path::new(&at.path).strip_prefix(&dir) else {
            continue;
        };
        let path = path.to_string_lossy().replace('\\', "/");
        let line = at.line_start.saturating_sub(1) as usize;
        notes.entry(path).or_default().insert(line, note);
    }
    Ok((added, notes))
}

/// What declaring `resource` adds, said as [`setup::render`] says it.
fn note(resource: &Resource) -> Option<Note> {
    let (kind, name, secret) = match resource {
        Resource::SqlDatabase(r) => ("Postgres database", &r.name, false),
        Resource::ClickHouseDatabase(r) => ("ClickHouse database", &r.name, false),
        Resource::PubSubTopic(r) => ("Pub/Sub topic", &r.name, false),
        Resource::PubSubSubscription(r) => ("Pub/Sub subscription", &r.name, false),
        Resource::Bucket(r) => ("Object storage bucket", &r.name, false),
        Resource::CronJob(r) => ("Cron job", &r.name, false),
        Resource::Secret(r) => ("Secret", &r.name, true),
        Resource::RedisDatabase(r) => ("Redis database", &r.name, false),
        Resource::Config(r) => ("Config", &r.name, false),
        Resource::Metric(r) => ("Metric", &r.name, false),
        Resource::ContextField(_) => return None,
    };
    Some(Note {
        kind,
        name: name.clone(),
        secret,
        service: None,
    })
}

/// `paths` as a tree, and the indices of `paths` in the tree's order. Each
/// directory's entries are sorted by name, ignoring case, with dotfiles last.
pub fn tree(paths: &[String]) -> (Vec<TreeRow>, Vec<usize>) {
    #[derive(Default)]
    struct Dir {
        dirs: BTreeMap<String, Dir>,
        files: Vec<(String, usize)>,
    }

    let mut root = Dir::default();
    for (i, path) in paths.iter().enumerate() {
        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let Some(file) = parts.pop() else {
            continue;
        };
        let mut dir = &mut root;
        for part in parts {
            dir = dir.dirs.entry(part.to_owned()).or_default();
        }
        dir.files.push((file.to_owned(), i));
    }

    fn sort_key(name: &str) -> (bool, String) {
        (name.starts_with('.'), name.to_lowercase())
    }

    fn walk(dir: &Dir, indent: &str, rows: &mut Vec<TreeRow>, order: &mut Vec<usize>) {
        enum Entry<'a> {
            Dir(&'a str, &'a Dir),
            File(&'a str, usize),
        }
        let mut entries: Vec<Entry> = dir
            .dirs
            .iter()
            .map(|(name, d)| Entry::Dir(name, d))
            .chain(dir.files.iter().map(|(name, i)| Entry::File(name, *i)))
            .collect();
        entries.sort_by_key(|e| match e {
            Entry::Dir(name, _) | Entry::File(name, _) => sort_key(name),
        });
        let count = entries.len();
        for (n, entry) in entries.into_iter().enumerate() {
            let last = n + 1 == count;
            let branch = if last { "└─ " } else { "├─ " };
            match entry {
                Entry::Dir(name, d) => {
                    rows.push(TreeRow {
                        prefix: format!("{indent}{branch}"),
                        name: format!("{name}/"),
                        file: None,
                    });
                    let deeper = format!("{indent}{}", if last { "   " } else { "│  " });
                    walk(d, &deeper, rows, order);
                }
                Entry::File(name, i) => {
                    rows.push(TreeRow {
                        prefix: format!("{indent}{branch}"),
                        name: name.to_owned(),
                        file: Some(order.len()),
                    });
                    order.push(i);
                }
            }
        }
    }

    let mut rows = Vec::new();
    let mut order = Vec::new();
    walk(&root, "", &mut rows, &mut order);
    (rows, order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::setup::SdkSource;
    use encore_platform::service_templates::{ServiceTemplate, TemplateFile};

    fn sdk() -> Sdk {
        Sdk {
            version: "2.0.0-alpha.9".into(),
            source: SdkSource::Released,
        }
    }

    fn template(files: &[(&str, &str)]) -> FetchedTemplate {
        FetchedTemplate {
            template: ServiceTemplate {
                id: "typescript-notes".into(),
                title: "Notes".into(),
                description: String::new(),
                lang: "typescript".into(),
                category: "demo".into(),
                framework: String::new(),
                tags: vec![],
            },
            files: files
                .iter()
                .map(|(path, contents)| TemplateFile {
                    path: (*path).into(),
                    contents: (*contents).into(),
                    executable: false,
                })
                .collect(),
        }
    }

    #[test]
    fn suggests_a_name_without_the_language() {
        assert_eq!(suggested_name("typescript-stripe"), "stripe");
        assert_eq!(suggested_name("go-hello-world"), "hello-world");
        assert_eq!(suggested_name("python-fastapi"), "fastapi");
        assert_eq!(suggested_name("custom"), "custom");
    }

    #[test]
    fn marks_the_name_where_it_is_filled_in() {
        let lines = fill_lines(
            "const db = new Database(\"{{ident}}\");\n\"sdk\": \"{{sdk_version}}\"\nplain",
            "user-events",
            "user_events",
            "2.0.0",
        );
        assert_eq!(
            lines[0],
            vec![
                Segment {
                    text: "const db = new Database(\"".into(),
                    filled: false
                },
                Segment {
                    text: "user_events".into(),
                    filled: true
                },
                Segment {
                    text: "\");".into(),
                    filled: false
                },
            ]
        );
        // The SDK version is filled in too, but isn't the name.
        assert_eq!(
            lines[1],
            vec![Segment {
                text: "\"sdk\": \"2.0.0\"".into(),
                filled: false
            }]
        );
        assert_eq!(lines[2].len(), 1);
    }

    #[test]
    fn lists_files_as_a_tree() {
        let paths: Vec<String> = [
            "index.ts",
            ".gitignore",
            "migrations/1_create.up.sql",
            "README.md",
            "package.json",
        ]
        .map(String::from)
        .to_vec();
        let (rows, order) = tree(&paths);
        let shown: Vec<String> = rows
            .iter()
            .map(|r| format!("{}{}", r.prefix, r.name))
            .collect();
        assert_eq!(
            shown,
            vec![
                "├─ index.ts",
                "├─ migrations/",
                "│  └─ 1_create.up.sql",
                "├─ package.json",
                "├─ README.md",
                "└─ .gitignore",
            ]
        );
        assert_eq!(order, vec![0, 2, 4, 3, 1]);
        assert_eq!(rows[2].file, Some(1));
        assert_eq!(rows[1].file, None);
    }

    /// A template's own gateways are previewed as what it adds; one it only
    /// names, in an expose rule, is the user's app's, and isn't.
    #[test]
    fn a_templates_own_gateways_do_not_clash_with_the_scratch_ones() {
        let gateways_with = |extra: &[(&str, &str)], gateway: &str| {
            let config = format!(
                r#"{{"name": "{{{{name}}}}", "lang": "typescript", "api": {{"specs": [{{"type": "http", "prefix": "/{{{{name}}}}", "name": "{{{{ident}}}}"}}], "expose": [{{"gateway": "{gateway}", "path": "/{{{{name}}}}"}}]}}}}"#
            );
            let mut files = vec![
                ("encore.service.json", config.as_str()),
                (
                    "package.json",
                    r#"{"name": "{{ident}}", "dependencies": {"@encore.dev/sdk": "{{sdk_version}}"}}"#,
                ),
            ];
            files.extend_from_slice(extra);
            let preview = build(template(&files), "notes", &sdk());
            let adds = preview.adds.expect("parses");
            adds.resources
                .into_iter()
                .filter(|r| r.kind == "Gateway")
                .map(|r| r.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            gateways_with(&[("encore.gateway.json", r#"{ "name": "edge" }"#)], "edge"),
            ["edge"]
        );
        // Named only: the user's app has it.
        assert_eq!(gateways_with(&[], "api"), Vec::<String>::new());
        // One the template ignores is no gateway of its own: the parse
        // skips it, so the scratch one stands in.
        assert_eq!(
            gateways_with(
                &[
                    (".gitignore", "gw/\n"),
                    ("gw/encore.gateway.json", r#"{ "name": "edge" }"#),
                ],
                "edge",
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reads_what_a_template_adds_from_its_own_parse() {
        let preview = build(
            template(&[
                (
                    "encore.service.json",
                    r#"{"name": "{{name}}", "lang": "typescript", "api": {"specs": [{"type": "http", "prefix": "/{{name}}", "name": "{{ident}}"}], "expose": [{"gateway": "api", "path": "/{{name}}/{*rest}"}]}}"#,
                ),
                (
                    "index.ts",
                    "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
                     import { secret } from \"@encore.dev/sdk/config\";\n\
                     \n\
                     const db = new Database(\"{{ident}}\", { migrations: \"./migrations\" });\n\
                     const key = secret(\"NotesKey\");\n",
                ),
                (
                    "package.json",
                    r#"{"name": "{{ident}}", "dependencies": {"@encore.dev/sdk": "{{sdk_version}}"}}"#,
                ),
                ("migrations/1_init.up.sql", "CREATE TABLE note (id TEXT);"),
            ]),
            "notes",
            &sdk(),
        );
        let adds = preview.adds.as_ref().expect("parses");
        assert!(
            adds.resources
                .iter()
                .any(|r| r.kind == "Postgres database" && r.name == "notes"),
            "{:?}",
            adds.resources
        );
        // The scratch app's gateway isn't the template's to add.
        assert!(
            !adds.resources.iter().any(|r| r.kind == "Gateway"),
            "{:?}",
            adds.resources
        );
        assert_eq!(adds.secrets.len(), 1, "{:?}", adds.secrets);
        assert_eq!(adds.secrets[0].name, "NotesKey");

        let index = preview.files.iter().find(|f| f.path == "index.ts").unwrap();
        assert_eq!(
            index.notes.get(&3).map(|n| n.kind),
            Some("Postgres database")
        );
        // A secret the template declares is the service's own.
        let secret = index.notes.get(&4).expect("a note on the secret");
        assert!(secret.secret);
        assert_eq!(secret.service.as_deref(), Some("notes"));
    }
}

/// Parses every template of a local checkout of the examples repository on its
/// own, as the picker does: `EXAMPLES_SERVICES_DIR=../examples/services cargo
/// test -p encore-cli every_local_template -- --ignored --nocapture`.
#[cfg(test)]
#[test]
#[ignore = "needs a checkout of the examples repository"]
fn every_local_template_previews() {
    let Some(root) = std::env::var_os("EXAMPLES_SERVICES_DIR") else {
        panic!("set EXAMPLES_SERVICES_DIR to an examples checkout's services/");
    };
    let root = std::path::PathBuf::from(root);
    let sdk = Sdk {
        version: "2.0.0-alpha.9".into(),
        source: setup::SdkSource::Released,
    };
    let mut failed = Vec::new();
    for t in catalog::local::list(&root).unwrap() {
        let fetched = catalog::local::fetch(&root, &t.id).unwrap();
        let name = suggested_name(&t.id);
        let preview = build(fetched, &name, &sdk);
        match &preview.adds {
            Ok(adds) => {
                let notes: usize = preview.files.iter().map(|f| f.notes.len()).sum();
                println!(
                    "{:32} {} resources, {} secrets, {notes} notes",
                    t.id,
                    adds.resources.len(),
                    adds.secrets.len()
                );
            }
            Err(err) => {
                println!("{:32} FAILED: {err}", t.id);
                failed.push(t.id.clone());
            }
        }
    }
    assert!(failed.is_empty(), "{failed:?}");
}
