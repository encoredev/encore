//! Building the app's static frontends (build ADR 0009).
//!
//! A frontend an `encore.frontend.json` declares is static files (parser ADR
//! 0002), which a build delivers as files of their own: each into
//! `<frontends-out>/<name>/`, for a deployer to serve where it likes, as
//! `<frontends-out>/<name>.serving.json` says (its serving rules). One is
//! built on the build host, after its packages are installed as a TypeScript
//! service's are, by its `build` — its `build` package script by default, or
//! its `build.cmd` — in its root, and what it wrote to its `build.output`
//! (`dist` by default) is what is delivered, but for its dotfiles and what
//! its `build.exclude` leaves out ([`delivered`]). A build for an
//! environment gives it its gateways' URLs there (parser ADR 0018), as the
//! deployer says with `--gateway-url-template` and `--gateway-url`
//! ([`GatewayUrls`]), in the variables
//! `encore_parser::frontend::gateway_url_vars` names. A deployer's
//! `--build-env` file gives it what the file sets for it over those (ADR
//! 0010). What else it bakes into its files is the app's own.
//!
//! A frontend a service hosts is no part of this: it is built as its service
//! is.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use encore_lib::buildpb;
use sha2::{Digest as _, Sha256};

use super::hooks::{Hook, HookCx};
use super::{BuildStatus, BuildTx, TaskCx, strategy};

/// Which frontends a build builds, and where it writes them, as asked.
#[derive(Debug, Clone, Default)]
pub struct FrontendsParams {
    /// The directory each is written into, as `<out>/<name>/`. `None`:
    /// `dist`'s `<output>/frontends`, and none for an image output.
    pub out: Option<PathBuf>,
    /// The frontends to build, by name. Empty builds all of them.
    pub names: Vec<String>,
    /// Build none, where `dist` would.
    pub none: bool,
}

/// What a gateway URL template writes for the gateway's name.
pub const GATEWAY_PLACEHOLDER: &str = "{gateway}";

/// Where the gateways a build's static frontends call are reached, in the
/// environment the build is for: what their gateway URL variables are set
/// to (`encore_parser::frontend::gateway_url_vars`). A deployer's to say;
/// by default a gateway has no URL, and a frontend none of these variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayUrls {
    /// A gateway's URL, with [`GATEWAY_PLACEHOLDER`] for its name.
    pub template: Option<String>,
    /// A gateway's own URL by its name, over the template's: one reached at
    /// a URL of its own, such as a custom domain.
    pub overrides: BTreeMap<String, String>,
}

impl GatewayUrls {
    /// Gateway `gateway`'s URL: its own, else the template's, else none.
    pub fn url(&self, gateway: &str) -> Option<String> {
        if let Some(url) = self.overrides.get(gateway) {
            return Some(url.clone());
        }
        self.template
            .as_ref()
            .map(|t| t.replace(GATEWAY_PLACEHOLDER, gateway))
    }

    /// The gateway URL variables of a frontend that calls `gateways`.
    pub(super) fn env(&self, gateways: &[String]) -> BTreeMap<String, String> {
        let urls = gateways
            .iter()
            .filter_map(|g| Some((g.clone(), self.url(g)?)))
            .collect();
        encore_parser::frontend::gateway_url_vars(gateways, &urls)
            .into_iter()
            .collect()
    }

    /// Whether these make URLs: a template naming the gateway, and absolute
    /// http(s) URLs.
    pub fn check(&self) -> Result<(), String> {
        if let Some(template) = &self.template {
            if !template.contains(GATEWAY_PLACEHOLDER) {
                return Err(format!(
                    "the gateway URL template {template:?} has no {GATEWAY_PLACEHOLDER}, so every \
                     gateway would get the same URL: give one gateway's URL with --gateway-url \
                     <gateway>=<url> instead"
                ));
            }
            check_url(&template.replace(GATEWAY_PLACEHOLDER, "gateway"))
                .map_err(|e| format!("the gateway URL template {template:?} {e}"))?;
        }
        for (gateway, url) in &self.overrides {
            check_url(url).map_err(|e| format!("gateway {gateway:?}'s URL {url:?} {e}"))?;
        }
        Ok(())
    }
}

/// Why `url` is not an absolute http(s) URL, if it is not.
fn check_url(url: &str) -> Result<(), String> {
    match url::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host().is_some() => Ok(()),
        Ok(_) => Err("is not an http or https URL".to_string()),
        Err(e) => Err(format!("is not a URL: {e}")),
    }
}

/// What building a static frontend needs of its declaration.
#[derive(Debug, Clone)]
pub(super) struct FrontendBuild {
    pub build: encore_parser::ir::BuildConfig,
    /// The commands run before and after `build` (ADR 0011).
    pub hooks: encore_parser::ir::BuildHooks,
    pub lang: encore_parser::ir::ServiceLang,
    /// Its directory, absolute: where its build runs.
    pub root_dir: PathBuf,
    /// What its build writes, relative to `root_dir`: its `build.output`.
    pub output: String,
    /// The files of `output` not delivered: its `build.exclude`.
    pub exclude: Vec<String>,
    /// How its files are served, recorded beside them ([`ServingManifest`]).
    pub serving: encore_parser::ir::Serving,
    /// The gateways it calls, which its serving rules may name.
    pub gateways: Vec<String>,
}

impl FrontendBuild {
    /// Whether a build installs its packages first: those a TypeScript
    /// service's install would, for a frontend built by a package script or
    /// in TypeScript.
    pub(super) fn installs_packages(&self) -> bool {
        matches!(self.build, encore_parser::ir::BuildConfig::Script(_))
            || self.lang == encore_parser::ir::ServiceLang::TypeScript
    }
}

/// Where the frontends are written: where `params` says, else `dist`'s
/// `<dist_base>/frontends`, else nowhere, when none are built.
pub(super) fn out_dir(
    params: &FrontendsParams,
    dist_base: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if params.none {
        return Ok(None);
    }
    match (&params.out, dist_base) {
        (Some(out), _) => Ok(Some(out.clone())),
        (None, Some(base)) => Ok(Some(base.join("frontends"))),
        (None, None) if !params.names.is_empty() => Err(
            "frontends were named to build, but not where to write them: give --frontends-out"
                .to_string(),
        ),
        (None, None) => Ok(None),
    }
}

/// The static frontends of `declared` that `requested` names, sorted: all of
/// them when it names none. A name of no static frontend is an error listing
/// them; a frontend a service hosts (of `hosted`) is built as its service
/// is.
pub(super) fn select(
    declared: &BTreeMap<String, FrontendBuild>,
    hosted: &[String],
    requested: &[String],
) -> Result<Vec<String>, String> {
    if requested.is_empty() {
        return Ok(declared.keys().cloned().collect());
    }
    let mut selected = Vec::new();
    for name in requested {
        if declared.contains_key(name) {
            if !selected.contains(name) {
                selected.push(name.clone());
            }
            continue;
        }
        let known = match declared.len() {
            0 => "the app has no static frontends".to_string(),
            _ => format!(
                "its static frontends are: {}",
                declared.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        };
        return Err(if hosted.contains(name) {
            format!(
                "frontend {name:?} is hosted by its service, which builds it as a service: \
                 --frontends names static frontends (encore.frontend.json); {known}"
            )
        } else {
            format!("the app has no static frontend {name:?}; {known}")
        });
    }
    selected.sort();
    Ok(selected)
}

/// Why a frontend failed to build.
#[derive(Debug, thiserror::Error)]
pub(super) enum FrontendError {
    #[error(
        "a frontend is built by a package script or a command, not a {0} build: \
         set \"build\" in its encore.frontend.json to {{ \"script\": \"build\" }} or \
         {{ \"cmd\": [...] }}"
    )]
    Strategy(&'static str),
    #[error("{0}")]
    Build(#[from] strategy::BuildError),
    #[error(transparent)]
    Deliver(#[from] DeliverError),
    #[error("delivering its files failed: {0}")]
    Join(String),
    #[error(
        "\"not_found\" file {0:?} was not found in the build output (either the build did not \
         write it, or \"build\".\"exclude\" excluded it)"
    )]
    NotFoundFile(String),
    #[error("writing its serving rules to {}: {source}", path.display())]
    Serving {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Builds the frontend `name` and writes its files into `<out>/<name>/`,
/// under the build's concurrency limit, saying so as a service's build does.
/// What the build records of it, or `None` when it failed and said why.
pub(super) async fn build(
    name: String,
    spec: FrontendBuild,
    out: Arc<PathBuf>,
    cx: TaskCx,
    tx: BuildTx,
) -> Option<buildpb::Frontend> {
    let _permit = Arc::clone(&cx.sem)
        .acquire_owned()
        .await
        .expect("semaphore is never closed");
    tx.state(BuildStatus::Building, None).await;
    match build_one(&name, &spec, &out, &cx, &tx).await {
        Ok(built) => {
            tx.state(BuildStatus::Done, None).await;
            Some(built)
        }
        Err(e) => {
            let reason = e.to_string();
            tx.errline(format!("error: {reason}")).await;
            tx.state(BuildStatus::Failed, Some(reason)).await;
            None
        }
    }
}

async fn build_one(
    name: &str,
    spec: &FrontendBuild,
    out: &Path,
    cx: &TaskCx,
    tx: &BuildTx,
) -> Result<buildpb::Frontend, FrontendError> {
    use encore_parser::ir::BuildConfig;
    let cmd = match &spec.build {
        BuildConfig::Script(script) => {
            crate::daemon::js::JsTool::detect(&spec.root_dir).script_command(&script.script)
        }
        // An empty command builds nothing: the files are there as they are.
        BuildConfig::Custom(custom) => custom.cmd.clone(),
        BuildConfig::Go(_) => return Err(FrontendError::Strategy("go")),
        BuildConfig::TypeScript(_) => return Err(FrontendError::Strategy("typescript")),
        BuildConfig::Rust(_) => return Err(FrontendError::Strategy("rust")),
        BuildConfig::Python(_) => return Err(FrontendError::Strategy("python")),
    };
    // The build's environment, less what Encore sets in it, over what a
    // deployer's `--build-env` file gives the frontend.
    let env = cx
        .env
        .without(crate::daemon::APP_ROOT_ENV)
        .with_dotenv(cx.dotenv.get(name).cloned().unwrap_or_default());
    // Its hooks run around its command in the same environment, the
    // `build.after` before its files are delivered, so that what it changes
    // of them is.
    let hooks = HookCx {
        unit: format!("frontend {name:?}"),
        dir: &spec.root_dir,
        env: &env,
        encore_env: Vec::new(),
        tx,
        cancel: &cx.cancel,
    };
    hooks.run(Hook::Prebuild, &spec.hooks).await?;
    if let Some((program, args)) = cmd.split_first() {
        tx.status(format!("running {}", cmd.join(" "))).await;
        strategy::run_in(&spec.root_dir, &env, tx, &cx.cancel, program, args, &[]).await?;
    }
    hooks.run(Hook::Postbuild, &spec.hooks).await?;
    let from = spec.root_dir.join(&spec.output);
    let to = out.join(name);
    tx.status(format!("{} -> {}", from.display(), to.display()))
        .await;
    // An earlier build's rules go first: a build that fails leaves none.
    let serving = serving_path(out, name);
    match std::fs::remove_file(&serving) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(FrontendError::Serving {
                path: serving,
                source: e,
            });
        }
        _ => {}
    }
    let delivered = {
        let (from, to, exclude) = (from.clone(), to.clone(), spec.exclude.clone());
        tokio::task::spawn_blocking(move || deliver(&from, &to, &exclude))
            .await
            .map_err(|e| FrontendError::Join(e.to_string()))??
    };
    if delivered.excluded > 0 {
        tx.status(format!(
            "excluded {} file(s) ({})",
            delivered.excluded,
            crate::components::install::human_size(delivered.excluded_bytes)
        ))
        .await;
    }
    if let Some(not_found) = &spec.serving.not_found
        && delivered.files.binary_search(&not_found.file).is_err()
    {
        return Err(FrontendError::NotFoundFile(not_found.file.clone()));
    }
    let manifest = ServingManifest {
        gateways: &spec.gateways,
        serving: &spec.serving,
    };
    write_serving(&serving, &manifest).map_err(|source| FrontendError::Serving {
        path: serving.clone(),
        source,
    })?;
    Ok(buildpb::Frontend {
        name: name.to_string(),
        path: to.to_string_lossy().into_owned(),
        digest: delivered.digest,
        serving: serving.to_string_lossy().into_owned(),
    })
}

/// Where the serving rules of the frontend `name` are written:
/// `<out>/<name>.serving.json`, beside its files rather than among them, so
/// that nothing serves them. A frontend's name is a DNS label, so no other
/// frontend's directory has that name.
pub(super) fn serving_path(out: &Path, name: &str) -> PathBuf {
    out.join(format!("{name}.serving.json"))
}

/// What a deployer is told of how a static frontend's files are served (build
/// ADR 0009): the JSON of its serving rules ([`encore_parser::ir::Serving`],
/// with the defaults left out but `trailing_slash`) and the gateways it calls,
/// which its rewrites and its `content_security_policy`'s `encore://gateways`
/// sources name.
#[derive(Debug, serde::Serialize)]
pub(super) struct ServingManifest<'a> {
    pub gateways: &'a [String],
    #[serde(flatten)]
    pub serving: &'a encore_parser::ir::Serving,
}

/// Writes `manifest` to `path`, pretty-printed. Blocking, but small.
fn write_serving(path: &Path, manifest: &ServingManifest<'_>) -> std::io::Result<()> {
    let mut json = serde_json::to_vec_pretty(manifest).map_err(std::io::Error::other)?;
    json.push(b'\n');
    std::fs::write(path, json)
}

/// Whether the file at `rel` (its path in a frontend's output, without the
/// leading `/`) is delivered, of a frontend whose `build.exclude` is
/// `exclude`: no dotfile, nor anything in a dot-directory, is but
/// `/.well-known/**`; then each entry of `exclude` in order leaves out what
/// its glob matches, or, `!`-prefixed, takes back what it matches. A later
/// entry wins over an earlier one.
pub(super) fn delivered(rel: &str, exclude: &[String]) -> bool {
    let path = format!("/{rel}");
    let mut keep = !rel.split('/').any(|segment| segment.starts_with('.'))
        || glob_matches("/.well-known/**", &path);
    for entry in exclude {
        match entry.strip_prefix('!') {
            Some(glob) => keep = keep || glob_matches(glob, &path),
            None => keep = keep && !glob_matches(entry, &path),
        }
    }
    keep
}

/// Whether `glob` matches the whole of `path`, both `/`-rooted: `*` matches
/// any run of characters within a segment, a `**` segment any number of
/// segments, none included; every other character matches itself, case
/// sensitively.
pub(super) fn glob_matches(glob: &str, path: &str) -> bool {
    let (Some(glob), Some(path)) = (glob.strip_prefix('/'), path.strip_prefix('/')) else {
        return false;
    };
    let glob: Vec<&str> = glob.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    segments_match(&glob, &path)
}

fn segments_match(glob: &[&str], path: &[&str]) -> bool {
    match glob.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| segments_match(rest, &path[skip..])),
        Some((segment, rest)) => path.split_first().is_some_and(|(name, path)| {
            segment_matches(segment, name) && segments_match(rest, path)
        }),
    }
}

/// Whether the glob segment `glob` matches the segment `name`.
fn segment_matches(glob: &str, name: &str) -> bool {
    let mut parts = glob.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        // No `*`: the whole segment is literal.
        return rest.is_empty();
    };
    // Each part between two `*`s at its first place: the earliest leaves the
    // most for the rest.
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// Why a frontend's files couldn't be delivered.
#[derive(Debug, thiserror::Error)]
pub(super) enum DeliverError {
    #[error(
        "build wrote no files to {0}; set \"build\".\"output\" in encore.frontend.json to \
         the build output directory"
    )]
    NoOutput(PathBuf),
    #[error(
        "no files remain to deliver from the {count} file(s) written to {} (dotfiles and \
         patterns in \"build\".\"exclude\" excluded all of them)",
        dir.display()
    )]
    AllExcluded { dir: PathBuf, count: usize },
    #[error("cannot copy build output from {from} to {to} because the directories overlap")]
    Overlaps { from: PathBuf, to: PathBuf },
    #[error("{} links back to a directory it is in", .0.display())]
    Loop(PathBuf),
    #[error("{} has a name that is not UTF-8", .0.display())]
    Name(PathBuf),
    #[error("{} changed while it was copied", .0.display())]
    Changed(PathBuf),
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> DeliverError + '_ {
    move |source| DeliverError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// What [`deliver`] delivered.
#[derive(Debug)]
pub(super) struct Delivered {
    /// The digest of the files delivered (see `encore.build.v1.Frontend.digest`).
    pub digest: String,
    /// Their paths relative to where they were written, `/`-separated, sorted.
    pub files: Vec<String>,
    /// How many files of the output were left out, and their size.
    pub excluded: usize,
    pub excluded_bytes: u64,
}

/// Copies the files under `from` that are [`delivered`] (of those `exclude`
/// leaves) into `to`, replacing what was there, and returns their digest
/// (see `encore.build.v1.Frontend.digest`): over each file in the order of
/// its path relative to `from`, its path, a NUL byte, its size (u64,
/// little-endian) and its contents. Symbolic links are followed: a CDN
/// serves files.
///
/// Blocking.
pub(super) fn deliver(
    from: &Path,
    to: &Path,
    exclude: &[String],
) -> Result<Delivered, DeliverError> {
    if !from.is_dir() {
        return Err(DeliverError::NoOutput(from.to_path_buf()));
    }
    if to.starts_with(from) || from.starts_with(to) {
        return Err(DeliverError::Overlaps {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        });
    }
    let mut files = Vec::new();
    walk(from, "", &mut Vec::new(), &mut files)?;
    if files.is_empty() {
        return Err(DeliverError::NoOutput(from.to_path_buf()));
    }
    let written = files.len();
    let (mut excluded, mut excluded_bytes) = (0, 0);
    files.retain(|(rel, path)| {
        let keep = delivered(rel, exclude);
        if !keep {
            excluded += 1;
            excluded_bytes += std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        }
        keep
    });
    if files.is_empty() {
        return Err(DeliverError::AllExcluded {
            dir: from.to_path_buf(),
            count: written,
        });
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    match std::fs::remove_dir_all(to) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_err(to)(e)),
        _ => {}
    }
    std::fs::create_dir_all(to).map_err(io_err(to))?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    for (rel, src) in &files {
        let dst = to.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(io_err(parent))?;
        }
        let mut input = std::fs::File::open(src).map_err(io_err(src))?;
        let size = input.metadata().map_err(io_err(src))?.len();
        let mut output = std::fs::File::create(&dst).map_err(io_err(&dst))?;
        digest.update(rel.as_bytes());
        digest.update([0]);
        digest.update(size.to_le_bytes());
        let mut copied = 0u64;
        loop {
            let n = input.read(&mut buf).map_err(io_err(src))?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
            output.write_all(&buf[..n]).map_err(io_err(&dst))?;
            copied += n as u64;
        }
        if copied != size {
            return Err(DeliverError::Changed(src.clone()));
        }
    }
    Ok(Delivered {
        digest: format!("sha256:{}", hex::encode(digest.finalize())),
        files: files.into_iter().map(|(rel, _)| rel).collect(),
        excluded,
        excluded_bytes,
    })
}

/// The files under `dir`, whose path relative to the delivered directory is
/// `rel`, each with that path ('/'-separated) and where it is. `ancestors`
/// are the directories being walked, which a link may not lead back to.
fn walk(
    dir: &Path,
    rel: &str,
    ancestors: &mut Vec<PathBuf>,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), DeliverError> {
    let canonical = encore_lib::paths::canonicalize(dir).map_err(io_err(dir))?;
    if ancestors.contains(&canonical) {
        return Err(DeliverError::Loop(dir.to_path_buf()));
    }
    ancestors.push(canonical);
    for entry in std::fs::read_dir(dir).map_err(io_err(dir))? {
        let path = entry.map_err(io_err(dir))?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(DeliverError::Name(path));
        };
        let rel = match rel {
            "" => name.to_string(),
            rel => format!("{rel}/{name}"),
        };
        let meta = std::fs::metadata(&path).map_err(io_err(&path))?;
        if meta.is_dir() {
            walk(&path, &rel, ancestors, files)?;
        } else if meta.is_file() {
            files.push((rel, path));
        }
        // Anything else, such as a socket, is no file to serve.
    }
    ancestors.pop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frontend() -> FrontendBuild {
        FrontendBuild {
            build: encore_parser::ir::BuildConfig::Script(Default::default()),
            hooks: Default::default(),
            lang: encore_parser::ir::ServiceLang::TypeScript,
            root_dir: PathBuf::from("/app/web"),
            output: "dist".to_string(),
            exclude: Vec::new(),
            serving: Default::default(),
            gateways: Vec::new(),
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// A gateway's own URL goes over the template's, and with neither it
    /// has none, so its frontend gets none of its variables.
    #[test]
    fn a_gateways_url_is_its_own_else_the_templates() {
        let urls = GatewayUrls {
            template: Some("https://{gateway}-prod-shop.example.app".to_string()),
            overrides: [("api".to_string(), "https://api.shop.com".to_string())].into(),
        };
        assert_eq!(urls.url("api").as_deref(), Some("https://api.shop.com"));
        assert_eq!(
            urls.url("admin").as_deref(),
            Some("https://admin-prod-shop.example.app")
        );
        let env = urls.env(&names(&["admin"]));
        assert_eq!(
            env.get("VITE_ENCORE_GATEWAY_URL_ADMIN").map(String::as_str),
            Some("https://admin-prod-shop.example.app")
        );
        assert_eq!(env.len(), 6, "{env:?}");

        let none = GatewayUrls {
            template: None,
            overrides: [("api".to_string(), "https://api.shop.com".to_string())].into(),
        };
        assert_eq!(none.url("admin"), None);
        assert!(none.env(&names(&["admin"])).is_empty());
        assert!(GatewayUrls::default().env(&names(&["api"])).is_empty());
    }

    /// What cannot make a gateway's URL is refused: a template without the
    /// gateway's name in it, and what is not an absolute http(s) URL.
    #[test]
    fn gateway_urls_are_absolute_http_urls() {
        let template = |t: &str| GatewayUrls {
            template: Some(t.to_string()),
            ..Default::default()
        };
        let own = |url: &str| GatewayUrls {
            overrides: [("api".to_string(), url.to_string())].into(),
            ..Default::default()
        };
        assert_eq!(template("https://{gateway}.example.com").check(), Ok(()));
        assert_eq!(own("http://localhost:4000").check(), Ok(()));
        assert_eq!(GatewayUrls::default().check(), Ok(()));
        let err = |urls: GatewayUrls| urls.check().unwrap_err();
        assert!(err(template("https://api.example.com")).contains("has no {gateway}"));
        assert!(err(template("{gateway}.example.com")).contains("is not a URL"));
        assert!(err(own("ftp://api.example.com")).contains("is not an http or https URL"));
    }

    #[test]
    fn dist_writes_frontends_beside_its_release_unless_told_otherwise() {
        let base = Path::new("/out");
        let params = |out: Option<&str>, names: &[&str], none: bool| FrontendsParams {
            out: out.map(PathBuf::from),
            names: super::tests::names(names),
            none,
        };
        assert_eq!(
            out_dir(&params(None, &[], false), Some(base)),
            Ok(Some(PathBuf::from("/out/frontends")))
        );
        assert_eq!(
            out_dir(&params(Some("/fe"), &["web"], false), Some(base)),
            Ok(Some(PathBuf::from("/fe")))
        );
        assert_eq!(out_dir(&params(None, &[], true), Some(base)), Ok(None));
        // An image output builds them only when told where.
        assert_eq!(out_dir(&params(None, &[], false), None), Ok(None));
        assert_eq!(
            out_dir(&params(Some("/fe"), &[], false), None),
            Ok(Some(PathBuf::from("/fe")))
        );
        let err = out_dir(&params(None, &["web"], false), None).unwrap_err();
        assert!(err.contains("--frontends-out"), "{err}");
    }

    #[test]
    fn frontends_are_selected_by_their_exact_names() {
        let declared = BTreeMap::from([
            ("web".to_string(), frontend()),
            ("admin".to_string(), frontend()),
        ]);
        let hosted = names(&["shop"]);
        assert_eq!(
            select(&declared, &hosted, &[]).unwrap(),
            names(&["admin", "web"])
        );
        assert_eq!(
            select(&declared, &hosted, &names(&["web", "admin", "web"])).unwrap(),
            names(&["admin", "web"])
        );
        let err = select(&declared, &hosted, &names(&["Web"])).unwrap_err();
        assert_eq!(
            err,
            "the app has no static frontend \"Web\"; its static frontends are: admin, web"
        );
        let err = select(&declared, &hosted, &names(&["shop"])).unwrap_err();
        assert!(err.contains("hosted by its service"), "{err}");
        let err = select(&BTreeMap::new(), &[], &names(&["web"])).unwrap_err();
        assert!(err.ends_with("the app has no static frontends"), "{err}");
    }

    #[test]
    fn delivering_replaces_what_was_there_and_digests_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let built = dir.path().join("web/dist");
        std::fs::create_dir_all(built.join("assets")).unwrap();
        std::fs::write(built.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(built.join("assets/app.js"), "console.log(1)").unwrap();

        let out = dir.path().join("out/web");
        std::fs::create_dir_all(out.join("old")).unwrap();
        std::fs::write(out.join("old/stale.js"), "stale").unwrap();

        let digest = deliver(&built, &out, &[]).unwrap().digest;
        assert!(digest.starts_with("sha256:"), "{digest}");
        assert_eq!(
            std::fs::read_to_string(out.join("index.html")).unwrap(),
            "<h1>hi</h1>"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("assets/app.js")).unwrap(),
            "console.log(1)"
        );
        assert!(!out.join("old").exists(), "stale files are removed");

        // The same files make the same digest, wherever they are written.
        assert_eq!(
            deliver(&built, &dir.path().join("elsewhere"), &[])
                .unwrap()
                .digest,
            digest
        );
        // A change to a file, or to where it is, makes another.
        std::fs::write(built.join("assets/app.js"), "console.log(2)").unwrap();
        let changed = deliver(&built, &out, &[]).unwrap().digest;
        assert_ne!(changed, digest);
        std::fs::rename(built.join("assets/app.js"), built.join("app.js")).unwrap();
        assert_ne!(deliver(&built, &out, &[]).unwrap().digest, changed);
    }

    #[test]
    fn the_digest_is_of_the_files_in_order_of_their_paths() {
        let dir = tempfile::tempdir().unwrap();
        let built = dir.path().join("dist");
        std::fs::create_dir_all(built.join("a")).unwrap();
        std::fs::write(built.join("b.txt"), "bb").unwrap();
        std::fs::write(built.join("a/c.txt"), "c").unwrap();
        let mut want = Sha256::new();
        for (path, contents) in [("a/c.txt", "c"), ("b.txt", "bb")] {
            want.update(path.as_bytes());
            want.update([0]);
            want.update((contents.len() as u64).to_le_bytes());
            want.update(contents.as_bytes());
        }
        assert_eq!(
            deliver(&built, &dir.path().join("out"), &[])
                .unwrap()
                .digest,
            format!("sha256:{}", hex::encode(want.finalize()))
        );
    }

    #[test]
    fn nothing_written_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("dist");
        let err = deliver(&missing, &dir.path().join("out"), &[]).unwrap_err();
        assert!(matches!(err, DeliverError::NoOutput(_)), "{err}");
        std::fs::create_dir_all(missing.join("empty")).unwrap();
        let err = deliver(&missing, &dir.path().join("out"), &[]).unwrap_err();
        assert!(matches!(err, DeliverError::NoOutput(_)), "{err}");
        // Nor are the files written over themselves.
        std::fs::write(missing.join("index.html"), "x").unwrap();
        let err = deliver(&missing, &missing.join("out"), &[]).unwrap_err();
        assert!(matches!(err, DeliverError::Overlaps { .. }), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_but_not_round_in_circles() {
        let dir = tempfile::tempdir().unwrap();
        let built = dir.path().join("dist");
        std::fs::create_dir_all(&built).unwrap();
        std::fs::write(dir.path().join("shared.css"), "body{}").unwrap();
        std::os::unix::fs::symlink(dir.path().join("shared.css"), built.join("app.css")).unwrap();
        let out = dir.path().join("out");
        deliver(&built, &out, &[]).unwrap();
        let copied = out.join("app.css");
        assert!(!copied.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(copied).unwrap(), "body{}");

        std::os::unix::fs::symlink(&built, built.join("again")).unwrap();
        let err = deliver(&built, &out, &[]).unwrap_err();
        assert!(matches!(err, DeliverError::Loop(_)), "{err}");
    }

    #[test]
    fn a_glob_matches_whole_paths_segment_by_segment() {
        let yes = |glob: &str, path: &str| assert!(glob_matches(glob, path), "{glob} {path}");
        let no = |glob: &str, path: &str| assert!(!glob_matches(glob, path), "{glob} {path}");
        yes("/index.html", "/index.html");
        no("/index.html", "/a/index.html");
        no("/index.html", "/index.htm");
        no("/Index.html", "/index.html");
        // `*` within one segment, empty included.
        yes("/*.map", "/app.js.map");
        yes("/app*.js", "/app.js");
        yes("/*a*b*", "/xaybz");
        no("/*ab*ab", "/ab");
        yes("/*ab*ab", "/abab");
        no("/*.map", "/assets/app.js.map");
        no("/assets/*", "/assets/js/app.js");
        // `**` any number of segments, none included.
        yes("/**/*.map", "/app.js.map");
        yes("/**/*.map", "/assets/js/app.js.map");
        yes("/assets/**", "/assets/app.js");
        yes("/assets/**", "/assets/js/app.js");
        no("/assets/**", "/static/app.js");
        yes("/a/**/b/*.txt", "/a/b/c.txt");
        yes("/a/**/b/*.txt", "/a/x/y/b/c.txt");
        no("/a/**/b/*.txt", "/a/x/y/c.txt");
        yes("/**", "/anything/at/all");
        // Every other character is itself.
        yes("/[slug].js", "/[slug].js");
        no("/[slug].js", "/s.js");
        no("/?.js", "/a.js");
    }

    #[test]
    fn dotfiles_are_left_out_but_well_known_and_what_is_taken_back() {
        let none: &[String] = &[];
        assert!(delivered("index.html", none));
        assert!(!delivered(".env", none));
        assert!(!delivered(".DS_Store", none));
        assert!(!delivered("assets/.gitkeep", none));
        assert!(!delivered(".git/config", none));
        assert!(!delivered("a/.cache/b.js", none));
        assert!(delivered(".well-known/security.txt", none));
        assert!(delivered(".well-known/acme/.token", none));
        assert!(!delivered("a/.well-known/x", none));
        // `!` takes back what the dotfile rule or an earlier entry leaves out.
        assert!(delivered(".nojekyll", &names(&["!/.nojekyll"])));
        let exclude = names(&["/**/*.map", "!/vendor/**", "/vendor/secret/**"]);
        assert!(!delivered("assets/app.js.map", &exclude));
        assert!(delivered("assets/app.js", &exclude));
        assert!(delivered("vendor/lib.js.map", &exclude));
        assert!(!delivered("vendor/secret/key.js", &exclude));
        // Later entries win.
        assert!(delivered("a.map", &names(&["/*.map", "!/*.map"])));
        assert!(!delivered("a.map", &names(&["!/*.map", "/*.map"])));
        // A `!` entry takes back only what it matches.
        assert!(!delivered(".env", &names(&["!/*.js"])));
    }

    #[test]
    fn delivering_leaves_out_what_is_excluded_and_counts_it() {
        let dir = tempfile::tempdir().unwrap();
        let built = dir.path().join("dist");
        for (path, contents) in [
            ("index.html", "hi"),
            ("assets/app.js", "js"),
            ("assets/app.js.map", "0123456789"),
            (".env", "SECRET=1"),
            (".well-known/security.txt", "contact"),
        ] {
            let path = built.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let out = dir.path().join("out");
        let done = deliver(&built, &out, &names(&["/**/*.map"])).unwrap();
        assert_eq!(
            done.files,
            names(&[".well-known/security.txt", "assets/app.js", "index.html"])
        );
        assert_eq!((done.excluded, done.excluded_bytes), (2, 18));
        assert!(!out.join(".env").exists());
        assert!(!out.join("assets/app.js.map").exists());
        assert!(out.join(".well-known/security.txt").exists());
        // The digest is of what is delivered.
        let only = dir.path().join("only");
        for path in &done.files {
            let to = only.join(path);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(built.join(path), to).unwrap();
        }
        assert_eq!(
            deliver(&only, &dir.path().join("again"), &[])
                .unwrap()
                .digest,
            done.digest
        );

        // Nothing left is an error of its own.
        let err = deliver(&built, &out, &names(&["/**"])).unwrap_err();
        assert!(
            matches!(err, DeliverError::AllExcluded { count: 5, .. }),
            "{err}"
        );
        assert!(
            err.to_string().contains("no files remain to deliver"),
            "{err}"
        );
    }

    #[test]
    fn serving_rules_are_written_as_json_beside_the_files() {
        let fe = encore_parser::frontend::parse_config(
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"],
                "not_found": "404.html",
                "rewrites": [{ "src": "/api/{*rest}", "dst": { "gateway": "api" } }],
                "headers": { "X-Frame-Options": "DENY" } }"#,
            "web/encore.frontend.json",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = serving_path(dir.path(), "web");
        assert_eq!(path, dir.path().join("web.serving.json"));
        let manifest = ServingManifest {
            gateways: &fe.gateways,
            serving: &fe.serving,
        };
        write_serving(&path, &manifest).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "gateways": ["api"],
                "not_found": { "file": "404.html", "status": 404 },
                "trailing_slash": "auto",
                "rewrites": [{
                    "src": "/api/{*rest}",
                    "dst": { "gateway": { "gateway": "api", "path": null } }
                }],
                "headers": { "X-Frame-Options": "DENY" }
            })
        );
    }
}
