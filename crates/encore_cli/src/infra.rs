//! `encore build infracfg` — configuring an environment Encore Cloud does not
//! deploy.
//!
//! A self-hosted environment is configured by an infra config: a JSON file the
//! supervisor reads through `ENCORE_INFRA_CONFIG_PATH`, following
//! `crates/encore_runtimecfg/resources/infra.schema.json`. `generate` writes
//! one per image from the metadata `encore build --metadata-out` wrote, naming
//! the services the image's containers run, and doing what Encore Cloud's
//! deployer does for its own environments: each gateway's route table is the
//! union of the routes of the images being deployed, and refused when two of
//! them claim the same route. Each hosted service gets the routes of every
//! endpoint it declares, from its build's API specs, which its gateway names
//! and captures the requests it hands the service by. Each config the app
//! declares gets its value for the environment: the one the build resolved
//! and wrote to `config_values`, as Encore Cloud's deployer takes it. A build
//! from before builds wrote them has its values resolved from the checkout's
//! config files as the daemon resolves them (`daemon::config`), without the
//! user overrides, which are a developer's own `encore run`'s. Each hosted
//! service gets the environment variables the app's `.env` files set for it,
//! as the build's metadata records them (parser ADR 0012): the app root's,
//! with the service's own over them, as `encore run` gives them. The
//! supervisor sets them in its processes' environments (build ADR 0008).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use encore_appconfig::files::{EnvType, Target};
use encore_gateway::{Route, Router};

use encore_lib::{buildpb, metapb, runtimepb};
use encore_parser::AppProto;
use encore_runtimecfg::infracfg::{EnvString, ServiceConfig};
use prost::Message;

use crate::report::{self, Hint};

/// The schema a generated config names, for editors to check it against:
/// `crates/encore_runtimecfg/resources/infra.schema.json`, which the
/// `encoredev/www` repository publishes as `public/schemas/v2/infra.schema.json`.
/// A change to the schema has to be copied there too. Encore v1's infra
/// config schema keeps `https://encore.dev/schemas/infra.schema.json`.
const SCHEMA_URL: &str = "https://encore.dev/schemas/v2/infra.schema.json";

/// Where the signing key is read from, unless `--auth-key-env` says.
const DEFAULT_AUTH_KEY_ENV: &str = "ENCORE_SERVICE_AUTH_KEY";

/// How calls between containers are authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Signing {
    /// Signed with key 1, read from this environment variable.
    Key { env: String },
    /// Not signed.
    Unsigned,
}

impl Signing {
    /// The infra config's `auth` list for it.
    fn auth(&self) -> serde_json::Value {
        match self {
            Signing::Key { env } => {
                serde_json::json!([{ "type": "key", "id": 1, "key": { "$env": env } }])
            }
            Signing::Unsigned => serde_json::json!([{ "type": "noop" }]),
        }
    }
}

/// The `encore build infracfg` arguments.
#[derive(clap::Args)]
pub struct Generate {
    /// Build metadata directories produced by `encore build --metadata-out`
    #[arg(required = true, value_name = "DIR")]
    metadata: Vec<PathBuf>,

    /// URL template for reaching each image's services (`{image}` is replaced with the image name)
    ///
    /// The default works with Docker Compose and Kubernetes services named
    /// after their images.
    #[arg(long, value_name = "URL", default_value = "http://{image}:8080")]
    service_url: String,

    /// Environment variable holding the signing key for inter-container calls
    ///
    /// Read only by containers hosting a gateway.
    #[arg(long, value_name = "VAR", default_value = DEFAULT_AUTH_KEY_ENV)]
    auth_key_env: String,

    /// Leave inter-container calls unsigned
    ///
    /// Containers hosting a gateway treat unsigned calls as public requests
    /// (only public endpoints are reachable). Containers without a gateway
    /// trust incoming calls and their declared caller, so anything able to
    /// reach the container can call any endpoint on its services.
    #[arg(long)]
    unsigned: bool,

    /// Output file path instead of stdout (`{image}` is required when generating multiple configs)
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,

    /// Target environment type: development, preview, or production
    ///
    /// Selects which `<config>.<type>.config.*` overlay files apply.
    #[arg(long, value_name = "TYPE", default_value = "production")]
    env_type: String,

    /// Target environment name (selects which `<config>.@<name>.config.*` overlays apply)
    #[arg(long, value_name = "NAME", default_value = "self-hosted")]
    env: String,
}

/// The environment a config is generated for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Environment {
    env_type: EnvType,
    name: String,
}

impl Environment {
    /// The environment `--env-type` and `--env` name: one a self-hosted app
    /// is deployed to, so neither a local run's nor a test's.
    fn new(env_type: &str, name: &str) -> Result<Self, GenerateError> {
        let env_type = EnvType::parse(env_type)
            .filter(|t| !matches!(t, EnvType::Local | EnvType::Test))
            .ok_or_else(|| GenerateError::EnvType(env_type.to_string()))?;
        Ok(Self {
            env_type,
            name: name.to_string(),
        })
    }

    /// What the files are resolved for: never with the user overrides.
    fn target(&self) -> Target {
        Target {
            env_type: self.env_type,
            env_name: self.name.clone(),
            user_override: false,
        }
    }

    /// The infra config's `metadata.env_type`: a preview environment is an
    /// ephemeral one.
    fn metadata_type(&self) -> &'static str {
        match self.env_type {
            EnvType::Preview => "ephemeral",
            other => other.as_str(),
        }
    }
}

/// Why no config was generated.
#[derive(Debug, thiserror::Error)]
pub enum GenerateError {
    #[error("{0}")]
    Metadata(String),

    #[error("build info contains invalid image name {0:?} (must be a plain file name)")]
    ImageName(String),

    #[error("service {service:?} appears in multiple images: {first} and {second}")]
    ServiceInTwoImages {
        service: String,
        first: String,
        second: String,
    },

    #[error("route conflict on gateway {gateway:?}:\n  {}", .conflicts.join("\n  "))]
    RouteConflicts {
        gateway: String,
        conflicts: Vec<String>,
    },

    #[error("{0} images each need their own config; pass --output with a `{{image}}` placeholder")]
    OutputPerImage(usize),

    #[error("invalid environment type `{0}`: expected development, preview, or production")]
    EnvType(String),

    #[error("could not locate the app checkout needed to resolve config files: {0}")]
    NoApp(String),

    #[error("failed to resolve config values for build in {}: {errors}", .build.display())]
    Configs { build: PathBuf, errors: String },

    #[error("failed to write {}: {source}", .path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl Hint for GenerateError {
    fn hint(&self) -> Option<&str> {
        match self {
            Self::ServiceInTwoImages { .. } | Self::RouteConflicts { .. } => Some(
                "each service must belong to a single image and each route to a single service; \
                 pass build metadata directories with no overlapping services",
            ),
            Self::Metadata(_) | Self::ImageName(_) => {
                Some("pass metadata directories generated by `encore build --metadata-out`")
            }
            Self::OutputPerImage(_) => Some("for example: --output 'infra.{image}.json'"),
            Self::NoApp(_) => Some("run this command inside the app's repository"),
            Self::Configs { .. } => {
                Some("fix the config files or check them with `encore config check`")
            }
            Self::EnvType(_) | Self::Write { .. } => None,
        }
    }
}

/// Runs `encore build infracfg`.
pub fn run(args: Generate) -> anyhow::Result<()> {
    if let Err(err) = generate_to(&args) {
        report::fail(&err);
    }
    Ok(())
}

fn generate_to(args: &Generate) -> Result<(), GenerateError> {
    let env = Environment::new(&args.env_type, &args.env)?;
    // Found when a build declares configs and has not resolved them: one
    // that has, or declares none, needs no checkout.
    let mut app_root: Option<PathBuf> = None;
    let mut images = Vec::new();
    for dir in &args.metadata {
        let mut built = read_images(dir)?;
        let app = read_app(dir)?;
        if !crate::daemon::config::declared(&app.data).is_empty() {
            let configs = match read_built_config_values(dir)? {
                Some(values) => built_config_values(dir, &values, &env)?,
                None => {
                    if app_root.is_none() {
                        let root = crate::find_app_root()
                            .map_err(|e| GenerateError::NoApp(format!("{e:#}")))?;
                        app_root = Some(root);
                    }
                    let root = app_root.as_deref().expect("found above");
                    config_values(dir, root, &app, &env)?
                }
            };
            for image in &mut built {
                image.configs.clone_from(&configs);
            }
        }
        images.extend(built);
    }
    let signing = if args.unsigned {
        Signing::Unsigned
    } else {
        Signing::Key {
            env: args.auth_key_env.clone(),
        }
    };
    let configs = generate(&images, &args.service_url, &signing, &env)?;
    write_configs(&configs, args.output.as_deref())
}

/// An image to deploy: its name, the routes each of its services serves, by
/// gateway, the routes of the endpoints each declares, the gateways with code
/// its build's app declares, and its build's config values.
#[derive(Debug, Clone, PartialEq)]
struct DeployedImage {
    image: String,
    services: BTreeMap<String, BTreeMap<String, Vec<ServedRoute>>>,
    /// The routes of every endpoint each of its services declares, by
    /// service name; a service without any is absent.
    declared: BTreeMap<String, Vec<runtimepb::hosted_service::Route>>,
    /// The service hosting each gateway with code (parser ADR 0008), by the
    /// gateway's name: only a container running that service has the
    /// gateway's program, which serves it with its Middleware.
    programs: BTreeMap<String, String>,
    /// The infra config's `app_configs` entries, as [`config_values`] makes
    /// them.
    configs: Vec<serde_json::Value>,
    /// The frontends its build's app declares — `encore.frontend.json`
    /// frontends and services hosting one — sorted.
    frontends: Vec<String>,
    /// Its build's app's only gateway, when it has exactly one: the config
    /// makes it the catch-all. An app with several has no default (parser
    /// ADR 0020), so none is.
    default_gateway: Option<String>,
    /// The Workers of its services (parser ADR 0014), as
    /// `<service>.<worker>`, sorted: an image runs them where it runs their
    /// services.
    workers: Vec<String>,
    /// The longest `shutdown_timeout` its Workers declare, if any declares
    /// one: its config's graceful shutdown has to give them that long.
    worker_shutdown: Option<std::time::Duration>,
    /// What the app's `.env` files set for each of its services, by
    /// service: the app root's, and the service's own over them. A service
    /// they set nothing for is absent.
    env: BTreeMap<String, BTreeMap<String, String>>,
}

/// A route a service serves on a gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ServedRoute {
    path: String,
    /// The uppercase methods it answers; none answers all of them.
    methods: Vec<String>,
    /// Where on the service a request is sent, when the route rewrites it;
    /// empty: at its own path.
    service_path: String,
}

/// The images of the build whose metadata `dir` holds: its `build_info` names
/// them and their services, its `meta` has the routes each service serves,
/// and its API specs, with the documents in its `repo_info`, the endpoints
/// each declares.
fn read_images(dir: &Path) -> Result<Vec<DeployedImage>, GenerateError> {
    let info: buildpb::BuildInfo = read(dir, "build_info")?;
    let meta: metapb::Data = read(dir, "meta")?;
    let repo: metapb::RepoInfo = read(dir, "repo_info")?;
    let derived = encore_parser::routes::from_meta(&meta, repo.type_set.as_ref());
    if !derived.unread.is_empty() {
        return Err(GenerateError::Metadata(format!(
            "reading the API specs in {}: {}",
            dir.display(),
            derived.unread.join("; ")
        )));
    }
    let mut frontends: Vec<String> = meta
        .resources
        .as_ref()
        .map(|r| r.frontends.keys().cloned().collect())
        .unwrap_or_default();
    frontends.sort();
    let workers_of: BTreeMap<String, Vec<String>> = meta
        .resources
        .iter()
        .flat_map(|r| &r.services)
        .map(|(name, service)| {
            let workers = service.def.iter().flat_map(|d| &d.workers);
            let ids = workers.map(|w| format!("{name}.{}", w.name)).collect();
            (name.clone(), ids)
        })
        .collect();
    // The longest shutdown_timeout each service's Workers declare.
    let shutdown_of: BTreeMap<String, std::time::Duration> = meta
        .resources
        .iter()
        .flat_map(|r| &r.services)
        .filter_map(|(name, service)| {
            let workers = service.def.iter().flat_map(|d| &d.workers);
            let longest = workers.filter_map(|w| w.shutdown_timeout).max()?;
            let longest = std::time::Duration::from_nanos(u64::try_from(longest).unwrap_or(0));
            Some((name.clone(), longest))
        })
        .collect();
    let env = dotenv(&meta, info.images.iter().flat_map(|i| &i.services));
    let gateways = meta.resources.map(|r| r.gateways).unwrap_or_default();
    let programs: BTreeMap<String, String> = gateways
        .iter()
        .filter_map(|(name, def)| Some((name.clone(), def.service.clone()?)))
        .collect();
    let default_gateway = match gateways.len() {
        1 => gateways.keys().next().cloned(),
        _ => None,
    };

    Ok(info
        .images
        .into_iter()
        .map(|image| {
            let mut services: BTreeMap<String, BTreeMap<String, Vec<ServedRoute>>> = image
                .services
                .into_iter()
                .map(|service| (service, BTreeMap::new()))
                .collect();
            for (gateway, def) in &gateways {
                for route in &def.routes {
                    if let Some(by_gateway) = services.get_mut(&route.service) {
                        by_gateway
                            .entry(gateway.clone())
                            .or_default()
                            .push(ServedRoute {
                                path: route.path.clone(),
                                methods: route.methods.clone(),
                                service_path: route.service_path.clone(),
                            });
                    }
                }
            }
            let declared = services
                .keys()
                .filter_map(|service| {
                    let routes = derived.services.get(service)?;
                    (!routes.is_empty()).then(|| (service.clone(), routes.clone()))
                })
                .collect();
            let mut workers: Vec<String> = services
                .keys()
                .flat_map(|service| workers_of.get(service).into_iter().flatten().cloned())
                .collect();
            workers.sort();
            let worker_shutdown = services
                .keys()
                .filter_map(|service| shutdown_of.get(service).copied())
                .max();
            let env = services
                .keys()
                .filter_map(|service| Some((service.clone(), env.get(service)?.clone())))
                .collect();
            DeployedImage {
                image: image.name,
                services,
                declared,
                programs: programs.clone(),
                configs: Vec::new(),
                frontends: frontends.clone(),
                default_gateway: default_gateway.clone(),
                workers,
                worker_shutdown,
                env,
            }
        })
        .collect())
}

/// What the `.env` files `meta` records set for each of `services`, as
/// `encore run` gives it them ([`crate::daemon::meta_dotenv`]), by service; a
/// service they set nothing for is absent. A name the runtime keeps for
/// itself (`ENCORE_*`, `PORT`), which the supervisor would refuse, is left
/// out, with a warning, as `encore run` sets the variables it sets over the
/// files'. A value reading a secret is written as it reads it,
/// `${secret:<name>}`, which the infra config reads the same way; its text is
/// written as the infra config reads it back (`\${secret:` for that text).
fn dotenv<'a>(
    meta: &metapb::Data,
    services: impl IntoIterator<Item = &'a String>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    use encore_runtimecfg::env_vars::template_text;
    use encore_runtimecfg::env_vars::{is_reserved, is_valid_name};
    let mut left_out = std::collections::BTreeSet::new();
    let mut unwritable = std::collections::BTreeSet::new();
    let env = services
        .into_iter()
        .filter_map(|service| {
            let dotenv = crate::daemon::meta_dotenv(Some(meta), Some(service));
            let mut env: BTreeMap<String, String> = dotenv
                .into_iter()
                .filter_map(
                    |(name, value)| match template_text(&value.to_runtime_template()) {
                        Some(text) => {
                            Some((name, encore_runtimecfg::infracfg::escape_literal(&text)))
                        }
                        None => {
                            unwritable.insert(name);
                            None
                        }
                    },
                )
                .collect();
            env.retain(|name, _| {
                let usable = is_valid_name(name) && !is_reserved(name);
                if !usable {
                    left_out.insert(name.clone());
                }
                usable
            });
            (!env.is_empty()).then(|| (service.clone(), env))
        })
        .collect();
    for name in left_out {
        eprintln!(
            "warning: skipping {name} from .env files: `PORT` and `ENCORE_*` variables are \
             reserved by Encore and omitted from the infra config"
        );
    }
    for name in unwritable {
        eprintln!(
            "warning: skipping {name} from .env files: a backslash directly before \
             `${{secret:…}}` is escaped in infra configs. Set this variable directly in the \
             service's env config"
        );
    }
    env
}

/// The app the build whose metadata `dir` holds was made from: its `meta`, and
/// its `repo_info`, whose paths are relative to the app root.
fn read_app(dir: &Path) -> Result<AppProto, GenerateError> {
    Ok(AppProto {
        data: read(dir, "meta")?,
        repo: read(dir, "repo_info")?,
    })
}

/// The message `name` in the build metadata directory `dir`.
fn read<M: Message + Default>(dir: &Path, name: &str) -> Result<M, GenerateError> {
    let path = dir.join(name);
    let bytes = std::fs::read(&path)
        .map_err(|e| GenerateError::Metadata(format!("reading {}: {e}", path.display())))?;
    M::decode(bytes.as_slice()).map_err(|e| {
        GenerateError::Metadata(format!(
            "{} is not a valid build {name} file: {e}",
            path.display()
        ))
    })
}

/// The config values the build whose metadata `dir` holds resolved for a
/// deployer, if it wrote them: a build from before builds did has none.
fn read_built_config_values(dir: &Path) -> Result<Option<buildpb::ConfigValues>, GenerateError> {
    match dir.join("config_values").exists() {
        true => read(dir, "config_values").map(Some),
        false => Ok(None),
    }
}

/// The infra config's `app_configs` from `values`, those the build whose
/// metadata `dir` holds resolved: its target for `env`'s type and name, or
/// for its type alone when no overlay names it, as Encore Cloud's deployer
/// takes them. Refused with the target's errors, as when they are resolved
/// here ([`config_values`]).
fn built_config_values(
    dir: &Path,
    values: &buildpb::ConfigValues,
    env: &Environment,
) -> Result<Vec<serde_json::Value>, GenerateError> {
    let env_type = env.env_type.as_str();
    let of = |name: &str| {
        values
            .targets
            .iter()
            .find(|t| t.env_type == env_type && t.env_name == name)
    };
    let target = of(&env.name).or_else(|| of("")).ok_or_else(|| {
        GenerateError::Metadata(format!(
            "{} has no config values for {env_type} environments",
            dir.join("config_values").display()
        ))
    })?;
    if !target.errors.is_empty() {
        return Err(GenerateError::Configs {
            build: dir.to_path_buf(),
            errors: format!("invalid config:\n{}", target.errors.join("\n")),
        });
    }
    target
        .values
        .iter()
        .map(|c| {
            let value: serde_json::Value = serde_json::from_slice(&c.value).map_err(|e| {
                GenerateError::Metadata(format!(
                    "config {} in {} contains invalid JSON: {e}",
                    c.name,
                    dir.join("config_values").display()
                ))
            })?;
            let mut entry = serde_json::json!({ "name": c.name });
            if let Some(service) = &c.service {
                entry["service"] = service.clone().into();
            }
            entry["value"] = value;
            Ok(entry)
        })
        .collect()
}

/// The infra config's `app_configs` for `app`, the build whose metadata `dir`
/// holds and which wrote no `config_values`: every config it declares,
/// resolved from the files of the app at `app_root` for `env`, as the daemon
/// resolves them for a run. Their
/// warnings are printed. Refused, with every error, if a value is wrong: the
/// services would refuse to start on it.
fn config_values(
    dir: &Path,
    app_root: &Path,
    app: &AppProto,
    env: &Environment,
) -> Result<Vec<serde_json::Value>, GenerateError> {
    let (configs, warnings) =
        crate::daemon::config::keyed_for_process(app_root, app, &env.target()).map_err(
            |errors| GenerateError::Configs {
                build: dir.to_path_buf(),
                errors,
            },
        )?;
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
    Ok(configs
        .into_iter()
        .map(|(key, c)| {
            let value: serde_json::Value =
                serde_json::from_slice(&c.value).expect("resolved values are JSON");
            let mut entry = serde_json::json!({ "name": c.encore_name });
            if let Some(service) = key.service {
                entry["service"] = service.into();
            }
            entry["value"] = value;
            entry
        })
        .collect())
}

/// Writes each image's config to `output`, with `{image}` standing for the
/// image's name, or a lone image's to stdout.
fn write_configs(
    configs: &BTreeMap<String, serde_json::Value>,
    output: Option<&Path>,
) -> Result<(), GenerateError> {
    let per_image = output
        .and_then(Path::to_str)
        .is_some_and(|path| path.contains("{image}"));
    if configs.len() > 1 && !per_image {
        return Err(GenerateError::OutputPerImage(configs.len()));
    }
    for (image, config) in configs {
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(config).expect("a JSON value serializes")
        );
        match output {
            Some(path) => write(&image_path(path, image), &text)?,
            None => print!("{text}"),
        }
    }
    Ok(())
}

/// Whether `image` can stand for `{image}` in --output: a name with no path
/// components, so its config stays in the directory --output names.
fn is_plain_name(image: &str) -> bool {
    !matches!(image, "" | "." | "..") && !image.contains(['/', '\\'])
}

/// `output` with `{image}` standing for `image`.
fn image_path(output: &Path, image: &str) -> PathBuf {
    match output.to_str() {
        Some(path) => PathBuf::from(path.replace("{image}", image)),
        None => output.to_path_buf(),
    }
}

fn write(path: &Path, text: &str) -> Result<(), GenerateError> {
    let written = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, text));
    written.map_err(|source| GenerateError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    eprintln!("wrote infra config to {}", path.display());
    Ok(())
}

/// Where `encore build infracfg` says the gateway or frontend `name`
/// is reached, for the environment to replace: a host under `example.com`,
/// which is for examples alone.
fn placeholder_origin(name: &str) -> String {
    format!("https://{name}.example.com")
}

/// The infra config of each of `images`, by image name, for `env`, reached at
/// `service_url`, with calls between them authenticated as `signing` says.
/// They differ only in the services they host and those services' routes,
/// the gateways with code among the gateways they host, and the config values
/// of the builds the images are from.
fn generate(
    images: &[DeployedImage],
    service_url: &str,
    signing: &Signing,
    env: &Environment,
) -> Result<BTreeMap<String, serde_json::Value>, GenerateError> {
    let mut image_of: BTreeMap<&str, &str> = BTreeMap::new();
    let mut services_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut configs_of: BTreeMap<&str, &[serde_json::Value]> = BTreeMap::new();
    let mut settings_of: BTreeMap<&str, serde_json::Map<String, serde_json::Value>> =
        BTreeMap::new();
    let mut routes: BTreeMap<&str, Vec<Route>> = BTreeMap::new();
    let mut programs: BTreeMap<&str, &str> = BTreeMap::new();
    let mut frontends: Vec<&str> = Vec::new();
    // The gateways routing each service, sorted.
    let mut routed_by: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut default_gateway: Option<&str> = None;
    let mut workers_of: BTreeMap<&str, &[String]> = BTreeMap::new();
    let mut worker_shutdown_of: BTreeMap<&str, std::time::Duration> = BTreeMap::new();
    for image in images {
        workers_of.insert(&image.image, &image.workers);
        if let Some(shutdown) = image.worker_shutdown {
            worker_shutdown_of.insert(&image.image, shutdown);
        }
        frontends.extend(image.frontends.iter().map(String::as_str));
        default_gateway = default_gateway.or(image.default_gateway.as_deref());
        programs.extend(
            image
                .programs
                .iter()
                .map(|(gateway, service)| (gateway.as_str(), service.as_str())),
        );
        if !is_plain_name(&image.image) {
            return Err(GenerateError::ImageName(image.image.clone()));
        }
        configs_of.insert(&image.image, &image.configs);
        let settings = settings_of.entry(&image.image).or_default();
        let configured: std::collections::BTreeSet<&String> =
            image.declared.keys().chain(image.env.keys()).collect();
        for service in configured {
            let config = ServiceConfig {
                routes: image
                    .declared
                    .get(service)
                    .into_iter()
                    .flatten()
                    .map(Into::into)
                    .collect(),
                env: image
                    .env
                    .get(service)
                    .into_iter()
                    .flatten()
                    .map(|(name, value)| (name.clone(), EnvString::String(value.clone())))
                    .collect(),
            };
            let config = serde_json::to_value(config).expect("a service config serializes");
            settings.insert(service.clone(), config);
        }
        let services = services_of.entry(&image.image).or_default();
        for (service, routes_by_gateway) in &image.services {
            services.push(service);
            if let Some(first) = image_of.insert(service, &image.image) {
                return Err(GenerateError::ServiceInTwoImages {
                    service: service.clone(),
                    first: first.to_string(),
                    second: image.image.clone(),
                });
            }
            for (gateway, served) in routes_by_gateway {
                if !served.is_empty() {
                    routed_by.entry(service).or_default().push(gateway);
                }
                routes
                    .entry(gateway)
                    .or_default()
                    .extend(served.iter().map(|r| Route {
                        path: r.path.clone(),
                        methods: r.methods.clone(),
                        service: service.clone(),
                        service_path: r.service_path.clone(),
                    }));
            }
        }
    }

    let mut gateways = serde_json::Map::new();
    for (gateway, mut routes) in routes {
        let (_, conflicts) = Router::build(&routes);
        if !conflicts.is_empty() {
            return Err(GenerateError::RouteConflicts {
                gateway: gateway.to_string(),
                conflicts,
            });
        }
        routes.sort_by(|a, b| (&a.path, &a.methods).cmp(&(&b.path, &b.methods)));
        let routes: Vec<_> = routes
            .into_iter()
            .map(|r| {
                let mut route = serde_json::json!({ "path": r.path, "methods": r.methods, "service": r.service });
                if !r.service_path.is_empty() {
                    route["service_path"] = serde_json::json!(r.service_path);
                }
                route
            })
            .collect();
        // Where it is reached is the environment's to say: a placeholder to
        // fill in. An app's only gateway is the catch-all, so the config
        // serves every host it is reached at until it is.
        let mut origins = vec![serde_json::json!(placeholder_origin(gateway))];
        if default_gateway == Some(gateway) {
            origins.push(serde_json::json!("*"));
        }
        gateways.insert(
            gateway.to_string(),
            serde_json::json!({ "origins": origins, "routes": routes }),
        );
    }
    // A frontend a service hosts is reached through the gateways routing
    // its service, as the service is (gateway ADR 0008), so it is at their
    // origins, the catch-all aside. Any other is at a placeholder of its
    // own, a gateway's name's taken: a static one, served from elsewhere, or
    // one whose service no gateway routes, which is reached by no host.
    frontends.sort_unstable();
    frontends.dedup();
    let frontends: BTreeMap<&str, serde_json::Value> = frontends
        .into_iter()
        .map(|name| {
            let mut origins: Vec<serde_json::Value> = routed_by
                .get(name)
                .into_iter()
                .flatten()
                .filter_map(|gateway| gateways.get(*gateway)?["origins"].as_array())
                .flatten()
                .filter(|origin| origin.as_str() != Some("*"))
                .cloned()
                .collect();
            origins.dedup();
            if origins.is_empty() {
                let own = if gateways.contains_key(name) {
                    format!("{name}-frontend")
                } else {
                    name.to_string()
                };
                origins.push(serde_json::json!(placeholder_origin(&own)));
            }
            (name, serde_json::json!({ "origins": origins }))
        })
        .collect();

    let discovery: serde_json::Map<String, serde_json::Value> = image_of
        .iter()
        .map(|(service, image)| {
            let location = serde_json::json!({
                "base_url": service_url.replace("{image}", image),
                "auth": signing.auth(),
            });
            (service.to_string(), location)
        })
        .collect();

    Ok(services_of
        .into_iter()
        .map(|(image, services)| {
            // A gateway with code only where its program runs.
            let hosted: Vec<&String> = gateways
                .keys()
                .filter(|gateway| {
                    programs
                        .get(gateway.as_str())
                        .is_none_or(|service| services.contains(service))
                })
                .collect();
            let mut config = serde_json::json!({
                "$schema": SCHEMA_URL,
                "metadata": {
                    "app_id": "",
                    "env_name": env.name,
                    "env_type": env.metadata_type(),
                },
                "auth": signing.auth(),
                "hosted_services": services,
                "hosted_gateways": hosted,
                "gateways": gateways,
                "service_discovery": discovery,
            });
            // Each Worker runs where its service does.
            let workers = workers_of.get(image).copied().unwrap_or_default();
            if !workers.is_empty() {
                config["hosted_workers"] = workers.into();
            }
            // The supervisor stops every process, a Worker's included, within
            // the config's graceful shutdown: as long as the longest a Worker
            // declares, when that is longer than the default the rest take.
            if let Some(shutdown) = worker_shutdown_of
                .get(image)
                .filter(|s| **s > encore_runtimecfg::DEFAULT_GRACEFUL_SHUTDOWN)
            {
                let secs = shutdown.as_secs() + u64::from(shutdown.subsec_nanos() > 0);
                config["graceful_shutdown"] = serde_json::json!({ "total": secs });
            }
            if let Some(settings) = settings_of.remove(image).filter(|s| !s.is_empty()) {
                config["services"] = settings.into();
            }
            if !frontends.is_empty() {
                config["frontends"] =
                    serde_json::to_value(&frontends).expect("frontends serialize");
            }
            let configs = configs_of.get(image).copied().unwrap_or_default();
            if !configs.is_empty() {
                config["app_configs"] = configs.into();
            }
            (image.to_string(), config)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_runtimecfg::infracfg;
    use encore_runtimecfg::pb;

    /// A route in a test image: its gateway, path and methods.
    type TestRoute<'a> = (&'a str, &'a str, &'a [&'a str]);

    fn image(image: &str, services: &[(&str, &[TestRoute])]) -> DeployedImage {
        DeployedImage {
            image: image.to_string(),
            services: services
                .iter()
                .map(|(service, routes)| {
                    let mut by_gateway: BTreeMap<String, Vec<ServedRoute>> = BTreeMap::new();
                    for (gateway, path, methods) in *routes {
                        by_gateway
                            .entry(gateway.to_string())
                            .or_default()
                            .push(ServedRoute {
                                path: path.to_string(),
                                methods: methods.iter().map(|m| m.to_string()).collect(),
                                service_path: String::new(),
                            });
                    }
                    (service.to_string(), by_gateway)
                })
                .collect(),
            declared: BTreeMap::new(),
            programs: BTreeMap::new(),
            configs: Vec::new(),
            frontends: Vec::new(),
            default_gateway: None,
            workers: Vec::new(),
            worker_shutdown: None,
            env: BTreeMap::new(),
        }
    }

    fn self_hosted() -> Environment {
        Environment::new("production", "self-hosted").unwrap()
    }

    #[test]
    fn reads_each_images_services_and_their_routes_from_a_builds_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let info = buildpb::BuildInfo {
            images: vec![buildpb::Image {
                name: "api".into(),
                services: vec!["users".into(), "jobs".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let route = |path: &str, service: &str| metapb::GatewayRoute {
            path: path.into(),
            methods: vec!["GET".into()],
            service: service.into(),
            service_path: String::new(),
        };
        // One that sends its requests elsewhere on users.
        let rewritten = metapb::GatewayRoute {
            service_path: "/users/{id}".into(),
            ..route("/u/{id}", "users")
        };
        // users' webhooks are a Sensitive Endpoint.
        let hooks = encore_lib::apipb::ApiSpec {
            spec: Some(encore_lib::apipb::api_spec::Spec::Http(
                encore_lib::apipb::HttpApi {
                    prefix: "/hooks".into(),
                    name: "Hooks".into(),
                    sensitive: true,
                    ..Default::default()
                },
            )),
        };
        let users = metapb::Service {
            name: "users".into(),
            api_specs: vec![hooks],
            ..Default::default()
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                services: BTreeMap::from([("users".to_string(), users)]),
                gateways: BTreeMap::from([
                    (
                        "api-gateway".to_string(),
                        metapb::Gateway {
                            name: "api-gateway".into(),
                            // billing is another build's.
                            routes: vec![
                                route("/users/{id}", "users"),
                                route("/billing", "billing"),
                                rewritten,
                            ],
                            ..Default::default()
                        },
                    ),
                    (
                        "edge".to_string(),
                        metapb::Gateway {
                            name: "edge".into(),
                            service: Some("edge".into()),
                            ..Default::default()
                        },
                    ),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        std::fs::write(dir.path().join("build_info"), info.encode_to_vec()).unwrap();
        std::fs::write(dir.path().join("meta"), meta.encode_to_vec()).unwrap();
        let repo = metapb::RepoInfo::default();
        std::fs::write(dir.path().join("repo_info"), repo.encode_to_vec()).unwrap();

        let mut want = image(
            "api",
            &[
                ("jobs", &[]),
                (
                    "users",
                    &[
                        ("api-gateway", "/users/{id}", &["GET"]),
                        ("api-gateway", "/u/{id}", &["GET"]),
                    ],
                ),
            ],
        );
        want.services
            .get_mut("users")
            .unwrap()
            .get_mut("api-gateway")
            .unwrap()[1]
            .service_path = "/users/{id}".into();
        // The gateways with code, wherever their programs run.
        want.programs = BTreeMap::from([("edge".to_string(), "edge".to_string())]);
        let images = read_images(dir.path()).unwrap();
        let declared = &images[0].declared;
        assert_eq!(declared.keys().collect::<Vec<_>>(), ["users"]);
        want.declared.clone_from(declared);
        assert_eq!(images, [want]);

        // Its config hands them to whatever hands users requests.
        let configs =
            generate(&images, "http://{image}:8080", &signed(), &self_hosted()).expect("generates");
        let deployment = runtime(&configs["api"]).deployment.unwrap();
        let users = deployment
            .hosted_services
            .iter()
            .find(|h| h.name == "users");
        let routes = &users.expect("hosted").routes;
        assert!(!routes.is_empty());
        for route in routes {
            let endpoint = route.endpoint.as_ref().expect("known");
            assert_eq!(endpoint.name, "Hooks");
            assert!(
                matches!(
                    endpoint.recording,
                    Some(encore_lib::runtimepb::endpoint::Recording::Sensitive(_))
                ),
                "{route:?}"
            );
        }
    }

    #[test]
    fn a_gateway_with_code_is_hosted_only_where_its_program_runs() {
        let mut edge = image(
            "edge",
            &[
                ("edge", &[]),
                ("users", &[("edge", "/users/{id}", &["GET"])]),
            ],
        );
        let mut shop = image(
            "shop",
            &[("orders", &[("api-gateway", "/orders", &["POST"])])],
        );
        for image in [&mut edge, &mut shop] {
            image.programs = BTreeMap::from([("edge".to_string(), "edge".to_string())]);
        }
        let configs = generate(
            &[edge, shop],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        // By name: the runtime config names them by rid.
        let hosted = |image: &str| {
            let runtime = runtime(&configs[image]);
            let resources = runtime.infra.as_ref().unwrap().resources.as_ref().unwrap();
            let mut hosted: Vec<String> = runtime
                .deployment
                .as_ref()
                .unwrap()
                .hosted_gateways
                .iter()
                .map(|rid| {
                    let gateway = resources.gateways.iter().find(|g| &g.rid == rid);
                    gateway.unwrap().encore_name.clone()
                })
                .collect();
            hosted.sort();
            hosted
        };
        assert_eq!(hosted("edge"), ["api-gateway", "edge"]);
        assert_eq!(hosted("shop"), ["api-gateway"]);
    }

    #[test]
    fn refuses_a_directory_without_a_builds_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_images(dir.path()).unwrap_err();
        assert!(matches!(err, GenerateError::Metadata(_)), "{err}");
    }

    /// The runtime config `config` loads as, which it does: its origins are
    /// usable as written.
    fn runtime(config: &serde_json::Value) -> pb::RuntimeConfig {
        let infra = infracfg::parse(&config.to_string(), |name| {
            panic!("unexpected lookup: {name}")
        })
        .expect("the config parses as an infra config");
        let runtime = infracfg::map_infra_to_runtime(infra).expect("maps");
        assert_eq!(encore_runtimecfg::check_origins(&runtime), Ok(()));
        runtime
    }

    /// A build directory whose metadata declares `gateways`, with an image
    /// running `users`, which none of them routes to.
    fn build_with_gateways(gateways: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let info = buildpb::BuildInfo {
            images: vec![buildpb::Image {
                name: "api".into(),
                services: vec!["users".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                gateways: gateways
                    .iter()
                    .map(|name| {
                        let gateway = metapb::Gateway {
                            name: name.to_string(),
                            ..Default::default()
                        };
                        (name.to_string(), gateway)
                    })
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        std::fs::write(dir.path().join("build_info"), info.encode_to_vec()).unwrap();
        std::fs::write(dir.path().join("meta"), meta.encode_to_vec()).unwrap();
        let repo = metapb::RepoInfo::default();
        std::fs::write(dir.path().join("repo_info"), repo.encode_to_vec()).unwrap();
        dir
    }

    /// The app's only gateway is the catch-all: an app with several has no
    /// default (parser ADR 0020), so none of them is.
    #[test]
    fn only_the_apps_sole_gateway_is_the_catch_all() {
        let sole = build_with_gateways(&["api-gateway"]);
        let images = read_images(sole.path()).unwrap();
        assert_eq!(images[0].default_gateway.as_deref(), Some("api-gateway"));

        let several = build_with_gateways(&["api-gateway", "admin"]);
        let images = read_images(several.path()).unwrap();
        assert_eq!(images[0].default_gateway, None);

        let none = build_with_gateways(&[]);
        let images = read_images(none.path()).unwrap();
        assert_eq!(images[0].default_gateway, None);
    }

    #[test]
    fn each_gateway_has_a_placeholder_origin_and_the_default_is_the_catch_all() {
        let mut users = image(
            "users",
            &[(
                "users",
                &[
                    ("api-gateway", "/users/{id}", &["GET"]),
                    ("admin", "/admin", &["GET"]),
                ],
            )],
        );
        users.default_gateway = Some("api-gateway".into());
        let configs = generate(&[users], "http://{image}:8080", &signed(), &self_hosted())
            .expect("generates");
        let config = &configs["users"];
        assert_eq!(
            config["gateways"]["api-gateway"]["origins"],
            serde_json::json!(["https://api-gateway.example.com", "*"])
        );
        assert_eq!(
            config["gateways"]["admin"]["origins"],
            serde_json::json!(["https://admin.example.com"])
        );
        assert!(config["metadata"].get("base_url").is_none());
        let runtime = runtime(config);
        let gateways = runtime.infra.unwrap().resources.unwrap().gateways;
        assert!(gateways.iter().all(|g| !g.origins.is_empty()));
    }

    /// A frontend a service hosts is reached through every gateway routing
    /// its service (gateway ADR 0008): it is at all their origins, by
    /// gateway name, but the catch-all, which is a gateway's alone.
    #[test]
    fn a_services_frontend_is_at_the_origins_of_the_gateways_routing_it() {
        let mut shop = image(
            "shop",
            &[(
                "shop",
                &[
                    ("api-gateway", "/{*path}", &[]),
                    ("admin", "/shop/admin", &["GET"]),
                ],
            )],
        );
        shop.default_gateway = Some("api-gateway".into());
        shop.frontends = vec!["shop".into()];
        let configs =
            generate(&[shop], "http://{image}:8080", &signed(), &self_hosted()).expect("generates");
        let config = &configs["shop"];
        assert_eq!(
            config["frontends"]["shop"]["origins"],
            serde_json::json!([
                "https://admin.example.com",
                "https://api-gateway.example.com"
            ])
        );
        runtime(config);
    }

    #[test]
    fn unions_every_images_routes_into_its_gateway() {
        let configs = generate(
            &[
                image(
                    "users",
                    &[("users", &[("api-gateway", "/users/{id}", &["GET"])])],
                ),
                image(
                    "shop",
                    &[
                        ("orders", &[("api-gateway", "/orders", &["POST"])]),
                        ("admin", &[("admin", "/admin", &["GET"])]),
                    ],
                ),
            ],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");

        let runtime = runtime(&configs["users"]);
        let gateways = &runtime
            .infra
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .gateways;
        let tables: BTreeMap<_, Vec<_>> = gateways
            .iter()
            .map(|g| {
                let routes = g
                    .routes
                    .iter()
                    .map(|r| format!("{} {} -> {}", r.methods.join(","), r.path, r.service))
                    .collect();
                (g.encore_name.as_str(), routes)
            })
            .collect();
        assert_eq!(
            tables,
            BTreeMap::from([
                ("admin", vec!["GET /admin -> admin".to_string()]),
                (
                    "api-gateway",
                    vec![
                        "POST /orders -> orders".to_string(),
                        "GET /users/{id} -> users".to_string(),
                    ]
                ),
            ])
        );

        let deployment = runtime.deployment.as_ref().unwrap();
        assert_eq!(
            deployment.hosted_gateways.len(),
            2,
            "every container can serve every gateway"
        );
        let discovery = &deployment.service_discovery.as_ref().unwrap().services;
        let urls: BTreeMap<_, _> = discovery
            .iter()
            .map(|(name, location)| (name.as_str(), location.base_url.as_str()))
            .collect();
        assert_eq!(
            urls,
            BTreeMap::from([
                ("admin", "http://shop:8080"),
                ("orders", "http://shop:8080"),
                ("users", "http://users:8080"),
            ])
        );
    }

    /// A route that rewrites keeps where on its service it sends requests
    /// (an expose rule's `dst`) through to the gateway's table; one that
    /// does not says nothing of it.
    #[test]
    fn a_routes_service_path_reaches_the_config() {
        let mut blog = image(
            "blog",
            &[(
                "blog",
                &[
                    ("api-gateway", "/api/blogpost/{id}/comments", &[]),
                    ("api-gateway", "/blogpost/{id}", &[]),
                ],
            )],
        );
        let served = blog.services.get_mut("blog").unwrap();
        served.get_mut("api-gateway").unwrap()[0].service_path = "/blogpost/comment/{id}".into();
        let configs =
            generate(&[blog], "http://{image}:8080", &signed(), &self_hosted()).expect("generates");
        let config = &configs["blog"];
        assert_eq!(
            config["gateways"]["api-gateway"]["routes"],
            serde_json::json!([
                {
                    "path": "/api/blogpost/{id}/comments",
                    "methods": [],
                    "service": "blog",
                    "service_path": "/blogpost/comment/{id}",
                },
                { "path": "/blogpost/{id}", "methods": [], "service": "blog" },
            ])
        );
        let runtime = runtime(config);
        let gateways = runtime.infra.unwrap().resources.unwrap().gateways;
        let sent: Vec<(&str, &str)> = gateways[0]
            .routes
            .iter()
            .map(|r| (r.path.as_str(), r.service_path.as_str()))
            .collect();
        assert_eq!(
            sent,
            [
                ("/api/blogpost/{id}/comments", "/blogpost/comment/{id}"),
                ("/blogpost/{id}", ""),
            ]
        );
    }

    #[test]
    fn each_images_config_hosts_its_services_and_is_otherwise_the_same() {
        let configs = generate(
            &[
                image("users", &[("users", &[])]),
                image("shop", &[("orders", &[]), ("admin", &[])]),
            ],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        let hosted = |image: &str| -> Vec<String> {
            let deployment = runtime(&configs[image]).deployment.unwrap();
            deployment
                .hosted_services
                .into_iter()
                .map(|h| h.name)
                .collect()
        };
        assert_eq!(hosted("users"), ["users"]);
        assert_eq!(hosted("shop"), ["admin", "orders"]);

        let without_hosted = |image: &str| {
            let mut config = configs[image].clone();
            config.as_object_mut().unwrap().remove("hosted_services");
            config.as_object_mut().unwrap().remove("services");
            config
        };
        assert_eq!(without_hosted("users"), without_hosted("shop"));
    }

    #[test]
    fn every_config_has_an_entry_to_fill_in_for_each_frontend() {
        let with_frontends = |name: &str, services: &[(&str, &[TestRoute])]| DeployedImage {
            frontends: vec!["shop".to_string(), "users".to_string(), "web".to_string()],
            ..image(name, services)
        };
        let configs = generate(
            &[
                with_frontends("users", &[("users", &[("web", "/users", &["GET"])])]),
                with_frontends("shop", &[("shop", &[])]),
            ],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        for config in configs.values() {
            // A service's at the origins of the gateway routing it, where
            // it is reached; the rest at a placeholder each, apart from the
            // gateway named as one.
            assert_eq!(
                config["frontends"],
                serde_json::json!({
                    "shop": {"origins": ["https://shop.example.com"]},
                    "users": {"origins": ["https://web.example.com"]},
                    "web": {"origins": ["https://web-frontend.example.com"]},
                })
            );
            // The ones services host name them.
            let runtime = runtime(config);
            let frontends = runtime.infra.unwrap().resources.unwrap().frontends;
            let service: Vec<_> = frontends
                .iter()
                .map(|f| (f.encore_name.as_str(), f.service.as_str()))
                .collect();
            assert_eq!(service, [("shop", "shop"), ("users", "users"), ("web", "")]);
        }

        // An app without frontends gets no entry.
        let configs = generate(
            &[image("users", &[("users", &[])])],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        assert!(configs["users"].get("frontends").is_none());
    }

    #[test]
    fn each_service_is_given_what_the_apps_env_files_set_for_it() {
        use encore_lib::metapb::{DotEnvVar, ServiceDef};
        let var = |name: &str, value: &str| DotEnvVar {
            name: name.to_string(),
            value: value.to_string(),
            ..Default::default()
        };
        let service = |name: &str, dotenv: Vec<DotEnvVar>| {
            let def = ServiceDef {
                dotenv,
                ..Default::default()
            };
            let service = metapb::Service {
                name: name.to_string(),
                def: Some(def),
                ..Default::default()
            };
            (name.to_string(), service)
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                // Encore's own names are left out, wherever they are set.
                dotenv: vec![
                    var("LOG_LEVEL", "info"),
                    var("REGION", "eu"),
                    var("ENCORE_LOG", "trace"),
                ],
                services: BTreeMap::from([
                    service("billing", vec![var("LOG_LEVEL", "debug"), var("PORT", "1")]),
                    service(
                        "users",
                        vec![var("USERS_ONLY", "1"), var("LITERAL", "user-${ID}")],
                    ),
                    service("orders", Vec::new()),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let info = buildpb::BuildInfo {
            images: vec![
                buildpb::Image {
                    name: "api".into(),
                    services: vec!["users".into(), "billing".into()],
                    ..Default::default()
                },
                buildpb::Image {
                    name: "shop".into(),
                    services: vec!["orders".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("build_info"), info.encode_to_vec()).unwrap();
        std::fs::write(dir.path().join("meta"), meta.encode_to_vec()).unwrap();
        let repo = metapb::RepoInfo::default();
        std::fs::write(dir.path().join("repo_info"), repo.encode_to_vec()).unwrap();

        let images = read_images(dir.path()).unwrap();
        let configs =
            generate(&images, "http://{image}:8080", &signed(), &self_hosted()).expect("generates");
        assert_eq!(
            configs["api"]["services"],
            serde_json::json!({
                "billing": {"routes": [], "env": {"LOG_LEVEL": "debug", "REGION": "eu"}},
                "users": {"routes": [], "env": {
                    "LOG_LEVEL": "info", "REGION": "eu", "USERS_ONLY": "1", "LITERAL": "user-$${ID}",
                }},
            })
        );
        assert_eq!(
            configs["shop"]["services"],
            serde_json::json!({
                "orders": {"routes": [], "env": {"LOG_LEVEL": "info", "REGION": "eu"}},
            })
        );

        // The supervisor gives each service its own, and nothing refuses them.
        let runtime = runtime(&configs["api"]);
        assert_eq!(
            encore_runtimecfg::env_vars::check(&runtime, ["users", "billing"]),
            Ok(())
        );
        let given = |service: &str| -> BTreeMap<String, String> {
            encore_runtimecfg::env_vars::given_to(&runtime, service)
                .map(|v| {
                    let value =
                        encore_runtimecfg::env_vars::resolve(&runtime, v, service, |_| None)
                            .unwrap();
                    (v.name.clone(), value)
                })
                .collect()
        };
        assert_eq!(
            given("billing"),
            BTreeMap::from([
                ("LOG_LEVEL".to_string(), "debug".to_string()),
                ("REGION".to_string(), "eu".to_string()),
            ])
        );
        assert_eq!(given("users")["USERS_ONLY"], "1");
        assert_eq!(given("users")["LITERAL"], "user-${ID}");
    }

    #[test]
    fn a_value_reading_a_secret_is_written_as_it_reads_it() {
        use encore_lib::dotenv::{Part, Value};
        use encore_lib::metapb::{DotEnvVar, ServiceDef};
        let var = |name: &str, value: Value| {
            let (value, template) = value.to_meta();
            DotEnvVar {
                name: name.to_string(),
                value,
                template,
                ..Default::default()
            }
        };
        let url = Value::from_parts([
            Part::Text("postgres://app:".into()),
            Part::Secret("DbPassword".into()),
            Part::Text("@db".into()),
        ]);
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                services: BTreeMap::from([(
                    "billing".to_string(),
                    metapb::Service {
                        name: "billing".into(),
                        def: Some(ServiceDef {
                            dotenv: vec![
                                var("DATABASE_URL", url),
                                // Text that reads like a secret, written so it reads as text.
                                var("LITERAL", Value::from("${secret:X}")),
                            ],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let info = buildpb::BuildInfo {
            images: vec![buildpb::Image {
                name: "api".into(),
                services: vec!["billing".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("build_info"), info.encode_to_vec()).unwrap();
        std::fs::write(dir.path().join("meta"), meta.encode_to_vec()).unwrap();
        let repo = metapb::RepoInfo::default();
        std::fs::write(dir.path().join("repo_info"), repo.encode_to_vec()).unwrap();

        let images = read_images(dir.path()).unwrap();
        let mut configs =
            generate(&images, "http://{image}:8080", &signed(), &self_hosted()).expect("generates");
        assert_eq!(
            configs["api"]["services"]["billing"]["env"],
            serde_json::json!({
                "DATABASE_URL": "postgres://app:${secret:DbPassword}@db",
                "LITERAL": "\\${secret:X}",
            })
        );

        // With the secret's value in the config, the supervisor gives it.
        configs.get_mut("api").unwrap()["secrets"] = serde_json::json!({"DbPassword": "pw"});
        let runtime = runtime(&configs["api"]);
        let given: BTreeMap<String, String> =
            encore_runtimecfg::env_vars::given_to(&runtime, "billing")
                .map(|v| {
                    let value =
                        encore_runtimecfg::env_vars::resolve(&runtime, v, "billing", |_| None)
                            .unwrap();
                    (v.name.clone(), value)
                })
                .collect();
        assert_eq!(given["DATABASE_URL"], "postgres://app:pw@db");
        assert_eq!(given["LITERAL"], "${secret:X}");
    }

    #[test]
    fn each_image_runs_the_workers_of_its_services() {
        let configs = generate(
            &[
                DeployedImage {
                    workers: vec!["orders.indexer".to_string()],
                    ..image("orders", &[("orders", &[])])
                },
                image("users", &[("users", &[])]),
            ],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        assert_eq!(
            configs["orders"]["hosted_workers"],
            serde_json::json!(["orders.indexer"])
        );
        assert!(configs["users"].get("hosted_workers").is_none());
        let runtime = runtime(&configs["orders"]);
        assert_eq!(
            runtime.deployment.unwrap().hosted_workers,
            ["orders.indexer"]
        );
    }

    #[test]
    fn an_image_gives_its_workers_the_longest_shutdown_they_declare() {
        let with_shutdown = |name: &str, shutdown: Option<std::time::Duration>| DeployedImage {
            workers: vec![format!("{name}.worker")],
            worker_shutdown: shutdown,
            ..image(name, &[(name, &[])])
        };
        let configs = generate(
            &[
                with_shutdown("long", Some(std::time::Duration::from_millis(600_500))),
                with_shutdown("short", Some(std::time::Duration::from_secs(2))),
                with_shutdown("none", None),
            ],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        // Rounded up to whole seconds, which the config counts in.
        assert_eq!(
            configs["long"]["graceful_shutdown"],
            serde_json::json!({ "total": 601 })
        );
        let total = runtime(&configs["long"])
            .deployment
            .and_then(|d| d.graceful_shutdown)
            .and_then(|g| g.total);
        assert_eq!(total.map(|t| t.seconds), Some(601));
        // No longer than the default, which the rest of the image takes: unset.
        assert!(configs["short"].get("graceful_shutdown").is_none());
        assert!(configs["none"].get("graceful_shutdown").is_none());
    }

    #[test]
    fn writes_each_images_config_where_output_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let configs = BTreeMap::from([
            (
                "users".to_string(),
                serde_json::json!({ "hosted_services": ["users"] }),
            ),
            (
                "shop".to_string(),
                serde_json::json!({ "hosted_services": ["orders"] }),
            ),
        ]);
        write_configs(&configs, Some(&dir.path().join("infra.{image}.json"))).expect("writes");
        for (image, service) in [("users", "users"), ("shop", "orders")] {
            let path = dir.path().join(format!("infra.{image}.json"));
            let config: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(config["hosted_services"], serde_json::json!([service]));
        }
    }

    #[test]
    fn several_images_need_output_to_name_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("infra.json");
        let configs = BTreeMap::from([
            ("users".to_string(), serde_json::json!({})),
            ("shop".to_string(), serde_json::json!({})),
        ]);
        for output in [None, Some(shared.as_path())] {
            let err = write_configs(&configs, output).unwrap_err();
            assert!(matches!(err, GenerateError::OutputPerImage(2)), "{err}");
        }
        assert!(!shared.exists());

        // A lone image's config may go to a file that does not name it.
        let one = BTreeMap::from([("users".to_string(), serde_json::json!({}))]);
        write_configs(&one, Some(&shared)).expect("writes");
        assert!(shared.exists());
    }

    fn signed() -> Signing {
        Signing::Key {
            env: DEFAULT_AUTH_KEY_ENV.to_string(),
        }
    }

    /// Every auth method a mapped config lists: the deployment's, and each
    /// service's.
    fn methods(runtime: &pb::RuntimeConfig) -> Vec<Option<pb::service_auth::AuthMethod>> {
        let deployment = runtime.deployment.as_ref().unwrap();
        let discovered = deployment
            .service_discovery
            .iter()
            .flat_map(|d| d.services.values())
            .flat_map(|l| &l.auth_methods);
        deployment
            .auth_methods
            .iter()
            .chain(discovered)
            .map(|a| a.auth_method.clone())
            .collect()
    }

    #[test]
    fn signs_calls_with_a_key_the_gateway_reads_from_its_environment() {
        use pb::secret_data::Source;
        use pb::service_auth::AuthMethod;
        let configs = generate(
            &[image("users", &[("users", &[])])],
            "http://{image}:8080",
            &Signing::Key {
                env: "MY_KEY".into(),
            },
            &self_hosted(),
        )
        .expect("generates");
        let methods = methods(&runtime(&configs["users"]));
        assert_eq!(methods.len(), 2, "the deployment's, and users'");
        for method in methods {
            let Some(AuthMethod::EncoreAuth(auth)) = method else {
                panic!("not signed: {method:?}");
            };
            let key = &auth.auth_keys[0];
            assert_eq!(key.id, 1);
            assert_eq!(
                key.data.as_ref().and_then(|d| d.source.clone()),
                Some(Source::Env("MY_KEY".into())),
                "a reference, not the key"
            );
        }
    }

    #[test]
    fn unsigned_leaves_calls_unsigned() {
        let configs = generate(
            &[image("users", &[("users", &[])])],
            "http://{image}:8080",
            &Signing::Unsigned,
            &self_hosted(),
        )
        .expect("generates");
        let noop = Some(pb::service_auth::AuthMethod::Noop(
            pb::service_auth::NoopAuth {},
        ));
        assert_eq!(methods(&runtime(&configs["users"])), [noop.clone(), noop]);
    }

    #[test]
    fn refuses_two_images_claiming_one_route() {
        let err = generate(
            &[
                image("a", &[("users", &[("api-gateway", "/users", &["GET"])])]),
                image("b", &[("people", &[("api-gateway", "/users", &["GET"])])]),
            ],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(
            matches!(&err, GenerateError::RouteConflicts { gateway, .. } if gateway == "api-gateway"),
            "{message}"
        );
        assert!(
            message.contains("users") && message.contains("people"),
            "{message}"
        );
    }

    /// Routes that differ only in parameter names are one path.
    #[test]
    fn accepts_routes_matching_apart_from_parameter_names() {
        let users = image(
            "users",
            &[(
                "users",
                &[
                    ("api-gateway", "/users/{id}", &["GET"]),
                    ("api-gateway", "/users/{userId}", &["DELETE"]),
                ],
            )],
        );

        let configs = generate(&[users], "http://{image}:8080", &signed(), &self_hosted())
            .expect("generates");
        let routes = configs["users"]["gateways"]["api-gateway"]["routes"]
            .as_array()
            .unwrap();
        assert_eq!(routes.len(), 2);
    }

    #[test]
    fn refuses_a_service_in_two_images() {
        let err = generate(
            &[image("a", &[("users", &[])]), image("b", &[("users", &[])])],
            "http://{image}:8080",
            &signed(),
            &self_hosted(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, GenerateError::ServiceInTwoImages { service, first, second }
                if service == "users" && first == "a" && second == "b"),
            "{err}"
        );
    }

    #[test]
    fn refuses_an_image_name_that_is_not_a_plain_file_name() {
        for name in ["../settings", "configs/../x", "a\\b", "..", ".", ""] {
            let err = generate(
                &[image(name, &[("users", &[])])],
                "http://{image}:8080",
                &signed(),
                &self_hosted(),
            )
            .unwrap_err();
            assert!(
                matches!(&err, GenerateError::ImageName(image) if image == name),
                "{name}: {err}"
            );
        }
    }

    #[test]
    fn the_service_url_template_names_the_image() {
        let configs = generate(
            &[image("users", &[("users", &[])])],
            "https://{image}.internal.example.com",
            &signed(),
            &self_hosted(),
        )
        .expect("generates");
        assert_eq!(
            configs["users"]["service_discovery"]["users"]["base_url"],
            "https://users.internal.example.com"
        );
    }

    /// A build of the app at `root` declaring `orders`' own `checkout` and the
    /// shared `flags` (see `daemon::config::tests::meta`), its metadata
    /// written to a directory of its own as `encore build --metadata-out`
    /// writes it: the paths under the app root relative to it.
    fn build_of(root: &Path) -> tempfile::TempDir {
        let mut app = crate::daemon::config::tests::meta(root);
        if let Some(index) = app.repo.source_index.as_mut() {
            encore_lib::source_index::make_relative(index, root);
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("meta"), app.data.encode_to_vec()).unwrap();
        std::fs::write(dir.path().join("repo_info"), app.repo.encode_to_vec()).unwrap();
        dir
    }

    fn values_for(app_root: &Path, env_type: &str, env: &str) -> Vec<serde_json::Value> {
        let build = build_of(app_root);
        let app = read_app(build.path()).unwrap();
        let env = Environment::new(env_type, env).unwrap();
        config_values(build.path(), app_root, &app, &env).unwrap()
    }

    #[test]
    fn every_declared_config_gets_its_value_for_the_environment() {
        use crate::daemon::config::tests::write;
        let app = tempfile::tempdir().unwrap();
        let root = app.path();
        write(root, "orders/checkout.config.toml", "max_items = 2\n");
        write(
            root,
            "orders/checkout.production.config.toml",
            "max_items = 3\n",
        );
        write(
            root,
            "orders/checkout.@prod-eu.config.toml",
            "max_items = 4\n",
        );
        // A developer's own, never a deployed environment's.
        write(root, "orders/checkout.user.config.toml", "max_items = 9\n");

        let checkout = |max_items: u32| {
            serde_json::json!({
                "name": "checkout", "service": "orders", "value": {"max_items": max_items},
            })
        };
        // `flags` has no file: it is listed, with no values of its own.
        let flags = serde_json::json!({ "name": "flags", "value": {} });
        assert_eq!(
            values_for(root, "production", "prod-eu"),
            [flags.clone(), checkout(4)]
        );
        assert_eq!(
            values_for(root, "production", "self-hosted"),
            [flags.clone(), checkout(3)]
        );
        assert_eq!(values_for(root, "development", "dev"), [flags, checkout(2)]);
    }

    /// A build that wrote its config values is deployed with them, whatever
    /// the checkout now has, or without one.
    #[test]
    fn a_build_s_own_config_values_are_used_without_the_checkout() {
        use crate::daemon::config::tests::write;
        let app = tempfile::tempdir().unwrap();
        let root = app.path();
        write(root, "orders/checkout.config.toml", "max_items = 2\n");
        write(
            root,
            "orders/checkout.production.config.toml",
            "max_items = 3\n",
        );
        write(
            root,
            "orders/checkout.@prod-eu.config.toml",
            "max_items = 4\n",
        );
        write(
            root,
            "orders/checkout.preview.config.toml",
            "max_items = 0\n",
        );
        let resolved = |env_type: &str, env: &str| values_for(root, env_type, env);
        let (prod_eu, prod) = (
            resolved("production", "prod-eu"),
            resolved("production", "self-hosted"),
        );
        let build = build_of(root);
        let meta = crate::daemon::config::tests::meta(root);
        let values = crate::daemon::config::deployable(root, &meta).expect("configs declared");
        std::fs::write(build.path().join("config_values"), values.encode_to_vec()).unwrap();
        std::fs::remove_dir_all(root.join("orders")).unwrap();

        let built = |env_type: &str, env: &str| {
            let values = read_built_config_values(build.path()).unwrap().unwrap();
            built_config_values(
                build.path(),
                &values,
                &Environment::new(env_type, env).unwrap(),
            )
        };
        assert_eq!(built("production", "prod-eu").unwrap(), prod_eu);
        assert_eq!(built("production", "self-hosted").unwrap(), prod);
        let err = built("preview", "pr-1").unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, GenerateError::Configs { .. }), "{message}");
        assert!(message.contains("must be at least 1"), "{message}");

        // A build from before builds wrote them has none.
        std::fs::remove_file(build.path().join("config_values")).unwrap();
        assert!(read_built_config_values(build.path()).unwrap().is_none());
    }

    #[test]
    fn refuses_a_config_value_its_schema_does_not_admit() {
        use crate::daemon::config::tests::write;
        let app = tempfile::tempdir().unwrap();
        let root = app.path();
        write(root, "orders/checkout.config.toml", "max_items = 2\n");
        write(
            root,
            "orders/checkout.preview.config.toml",
            "max_items = 0\n",
        );
        let build = build_of(root);
        let app_proto = read_app(build.path()).unwrap();
        let env = Environment::new("preview", "pr-1").unwrap();
        let err = config_values(build.path(), root, &app_proto, &env).unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, GenerateError::Configs { .. }), "{message}");
        assert!(
            message.contains("checkout.preview.config.toml"),
            "{message}"
        );
        assert!(message.contains("must be at least 1"), "{message}");

        // Required, and set nowhere.
        std::fs::remove_dir_all(root.join("orders")).unwrap();
        let err = config_values(build.path(), root, &app_proto, &env).unwrap_err();
        assert!(err.to_string().contains("max_items"), "{err}");
    }

    #[test]
    fn the_environment_is_a_deployed_one_and_named_in_the_metadata() {
        for env_type in ["local", "test", "staging"] {
            let err = Environment::new(env_type, "x").unwrap_err();
            assert!(
                matches!(&err, GenerateError::EnvType(t) if t == env_type),
                "{err}"
            );
        }
        let env = Environment::new("preview", "pr-7").unwrap();
        let configs = generate(
            &[image("users", &[("users", &[])])],
            "http://{image}:8080",
            &signed(),
            &env,
        )
        .expect("generates");
        assert_eq!(configs["users"]["metadata"]["env_type"], "ephemeral");
        assert_eq!(configs["users"]["metadata"]["env_name"], "pr-7");
        assert!(
            configs["users"].get("app_configs").is_none(),
            "no configs, no list"
        );
        let environment = runtime(&configs["users"]).environment.unwrap();
        assert_eq!(environment.env_type(), pb::environment::Type::Ephemeral);
    }

    /// What generate writes, mapped and given the image's schemas as the
    /// supervisor does, is what the services' runtime validates and reads.
    #[test]
    fn config_values_round_trip_to_the_services_runtime_config() {
        use crate::daemon::config::tests::write;
        let app = tempfile::tempdir().unwrap();
        let root = app.path();
        write(root, "orders/checkout.config.toml", "max_items = 5\n");
        write(root, "flags.config.json", "{\"on\": true}");
        let mut users = image("users", &[("orders", &[])]);
        users.configs = values_for(root, "production", "self-hosted");
        let configs = generate(&[users], "http://{image}:8080", &signed(), &self_hosted())
            .expect("generates");

        let runtime = runtime(&configs["users"]);
        let declared =
            crate::daemon::config::declared(&crate::daemon::config::tests::meta(root).data);
        let given = encore_runtimecfg::slice::app_configs(&runtime, &declared)
            .expect("every value is for a declared config");
        let got: Vec<_> = given
            .iter()
            .map(|c| {
                let schema: serde_json::Value = serde_json::from_str(&c.json_schema).unwrap();
                let value: serde_json::Value = serde_json::from_slice(&c.value).unwrap();
                let errors =
                    encore_appconfig::validate(&schema, &value, encore_appconfig::Mode::Full);
                assert!(errors.is_empty(), "{}: {errors:?}", c.encore_name);
                (c.encore_name.as_str(), c.services.clone(), value)
            })
            .collect();
        // A service's own config is given to its service; the shared one to
        // the services the image declares it for: none here, as none reads it.
        assert_eq!(
            got,
            [
                ("flags", vec![], serde_json::json!({"on": true})),
                (
                    "checkout",
                    vec!["orders".to_string()],
                    serde_json::json!({"max_items": 5})
                ),
            ]
        );
    }
}
