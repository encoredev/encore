//! The `docker buildx` image backend (ADR 0004).
//!
//! Unlike the daemonless assembly, this builds the image **inside a Linux
//! container**: a generated multi-stage Dockerfile compiles the service in a
//! language build image (natively for `linux/<host-arch>` in Docker's Linux VM,
//! or under QEMU for a foreign arch) and copies the result onto the base. That
//! sidesteps cross-compilation entirely.
//!
//! The image has the same layout as a daemonless one (see [`packaging`]): the
//! service at `/app/<service>`, and Encore's binaries and the container spec
//! under `/encore`, which reach the build as a second, named build context.
//!
//! Handles single-service images of Go, Rust, Python and TypeScript; images of
//! several services fall back to the daemonless backend.
//!
//! # Podman
//!
//! When Docker is not installed, Encore falls back to `podman` (see
//! [`encore_docker_build::engine`]). Podman aliases `buildx build` to its own
//! `build`, but accepts none of the flags that decide *where* the built image
//! goes — `--load`, `--push`, and `--output`. Those are translated to separate
//! follow-up commands by [`delivery`]; the rest of the invocation is identical.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use encore_docker_build::{Engine, engine_in};
use encore_parser::ir::BuildConfig;

use super::images::Image;
use super::packaging;
use super::runtime_image;
use super::strategy::{self, NativeModule};
use super::{BuildTx, PackageStep, ServiceBuild};

/// Excludes from the build context (as a Dockerfile-adjacent `.dockerignore`,
/// which BuildKit reads in place of the app's own): dependency/build/VCS/cache
/// dirs the in-container build recreates, and the files a developer keeps to
/// themselves, which no build reads (`strategy::is_local_file`): a Go or Rust
/// build copies the whole context into its build stage. The TypeScript host
/// bundle is staged under `.encore-buildx/`, which is *not* excluded.
const DOCKERIGNORE: &str = "\
**/node_modules
**/target
**/.git
**/__pycache__
**/.venv
**/.mypy_cache
**/.pytest_cache
**/.ruff_cache
dist
.encore
**/secrets.user.toml
**/.secrets.user.toml
**/secrets.test.toml
**/secrets.test.user.toml
**/.env.local
**/*.user.config.*
";

#[derive(Debug, thiserror::Error)]
pub(super) enum BuildxError {
    #[error(transparent)]
    Base(#[from] packaging::PackagingError),
    // These stay engine-neutral: the backend runs `docker buildx` or `podman
    // buildx` depending on what is installed, and naming the wrong one in a
    // failure message sends people looking in the wrong place.
    #[error("i/o running the container build: {0}")]
    Io(std::io::Error),
    #[error("failed to start the container build (is the container runtime running?): {0}")]
    Spawn(std::io::Error),
    #[error("the container build exited with code {0}")]
    Failed(i32),
    #[error("waiting for the container build: {0}")]
    Wait(String),
    #[error("the service directory is not under the app root")]
    BadContext,
    #[error("copying the Python service's source: {0}")]
    PythonSource(String),
    #[error("bundling the TypeScript service: {0}")]
    Bundle(String),
    #[error("finding the TypeScript SDK's native runtime: {0}")]
    Runtime(String),
    #[error(
        "this TypeScript service has multiple entrypoints, but buildx supports only one; \
         configure a single entrypoint or use --native"
    )]
    MultiEntry,
    #[error(
        "no package.json found in this TypeScript service's directory or any parent directory in the app"
    )]
    NoPackageJson,
    #[error(
        "package.json's \"packageManager\" is \"{field}\", which names no exact version; \
         pin one, such as \"{name}@1.2.3\""
    )]
    PackageManagerVersion { field: String, name: String },
    #[error(
        "no container runtime found (`docker` or `podman` not in PATH); install Docker or \
         Podman, or use --native"
    )]
    NoEngine,
    #[error("`{0}` failed: {1}")]
    Step(String, String),
    #[error(
        "worker {service}.{worker}: no command to run it with; set its target (its \
         \"package\", \"bin\", \"module\" or \"entry\"), or its \"start\": [\"...\"]"
    )]
    NoWorkerEntrypoint { service: String, worker: String },
}

/// Whether the buildx backend can build this service into this output —
/// Go/Rust/Python/TypeScript, into a Docker (`--load`/`--push`) or OCI layout.
pub(super) fn supports(build: &BuildConfig, step: &PackageStep) -> bool {
    matches!(
        build,
        BuildConfig::Go(_)
            | BuildConfig::Rust(_)
            | BuildConfig::Python(_)
            | BuildConfig::TypeScript(_)
    ) && matches!(step, PackageStep::Docker { .. } | PackageStep::Oci { .. })
}

/// Inputs to a container build and its output destination.
pub(super) struct BuildParams<'a> {
    pub infra_config: Option<&'a str>,
    pub app_root: &'a Path,
    pub name: &'a str,
    pub spec: &'a ServiceBuild,
    /// The image the service is alone in.
    pub image: &'a Image,
    pub step: &'a PackageStep,
    pub platform: &'a str,
    /// The optional integrations to compile into the service's runtime.
    pub integrations: &'a std::collections::BTreeSet<encore_lib::settings::Integration>,
    /// Encore's binaries, built for `platform`.
    pub bins: &'a packaging::EncoreBins,
    pub labels: &'a BTreeMap<String, String>,
    /// Whether the app has SQL databases.
    pub app_has_sql: bool,
    /// The metrics the app declares.
    pub metrics: &'a [encore_lib::runtimepb::Metric],
    /// The Request Context fields the app declares.
    pub reqctx_fields: &'a [encore_lib::runtimepb::ReqctxField],
    /// The configs the app declares, with their schemas.
    pub app_configs: &'a [encore_lib::runtimepb::AppConfig],
    /// The gateways the app declares with code, by name.
    pub gateways_with_code: &'a [String],
    /// The CORS policy each gateway the app declares is served with, by name.
    pub gateway_cors: &'a BTreeMap<String, encore_lib::runtimepb::DeclaredGatewayCors>,
    /// The path-handling policy each gateway the app declares is served with, by name.
    pub gateway_paths: &'a BTreeMap<String, encore_lib::runtimepb::gateway::Paths>,
    /// The CSRF check each gateway the app declares is served with, by name.
    pub gateway_csrf: &'a BTreeMap<String, encore_lib::runtimepb::gateway::Csrf>,
    /// The subscriptions the app assigns to Workers.
    pub worker_subscriptions: &'a [encore_lib::runtimepb::WorkerSubscription],
    pub topics: &'a [encore_lib::runtimepb::Topic],
    pub env: &'a super::BuildEnv,
    /// What the app's `.env` files and a deployer's `--build-env` file set for
    /// the service, which its build steps in the container run with
    /// ([`Dotenv`]).
    pub dotenv: &'a BTreeMap<String, String>,
    pub tx: &'a BuildTx,
    pub cancel: &'a CancellationToken,
}

/// The name of the build context carrying Encore's files.
const ENCORE_CONTEXT: &str = "encore";

/// The name of the build context carrying a Python service's release source,
/// copied as the daemonless backend copies it (`strategy::copy_python_release`),
/// so both ship the same files and neither what the developer keeps to
/// themselves.
const PYTHON_SOURCE_CONTEXT: &str = "python-source";

/// Builds `spec`'s service into an image with `docker buildx` and delivers it per
/// `step`.
pub(super) async fn build(params: BuildParams<'_>) -> Result<(), BuildxError> {
    let BuildParams {
        infra_config,
        app_root,
        name,
        spec,
        image,
        step,
        platform,
        integrations,
        bins,
        labels,
        app_has_sql,
        metrics,
        reqctx_fields,
        app_configs,
        gateways_with_code,
        gateway_cors,
        gateway_paths,
        gateway_csrf,
        worker_subscriptions,
        topics,
        env,
        dotenv,
        tx,
        cancel,
    } = params;
    let dotenv = Dotenv::new(dotenv, env, DigestKey::kept());
    for name in &dotenv.skipped {
        tx.errline(format!(
            "warning: skipping {name:?} from `.env` or `--build-env` in container build steps \
             (not a valid shell variable name)"
        ))
        .await;
    }
    let base = packaging::resolve_base_image(spec);
    // TypeScript can't be bundled inside the container (Encore bundles with the
    // Rust `rolldown`), so bundle on the host first; deps are still installed
    // in-container by the generated Dockerfile.
    let host_bundle = match &spec.build {
        BuildConfig::TypeScript(ts) => Some(ts_bundle_on_host(app_root, name, spec, ts, tx).await?),
        _ => None,
    };
    // A Rust service compiles its integrations in as a native build does.
    let features = match &spec.build {
        BuildConfig::Rust(_) => {
            match crate::daemon::rust::integrations_arg(&spec.root_dir, integrations) {
                Ok(features) => features,
                Err(warning) => {
                    tx.errline(warning).await;
                    None
                }
            }
        }
        _ => None,
    };
    let infra_proxy = packaging::infra_proxy_bin(image, app_has_sql, bins)?;
    // The SDK's Python package holds no native runtime either: the image gets
    // the one for its platform, where a native build's image keeps it.
    let python_runtime = match &spec.build {
        BuildConfig::Python(_) => Some(
            strategy::image_python_runtime(env, platform, spec.hosts_gateway)
                .await
                .map_err(|e| BuildxError::Runtime(e.to_string()))?,
        ),
        _ => None,
    };
    let dockerfile = installs_as_root(
        &format!(
            "{}{}",
            dockerfile(
                app_root,
                name,
                spec,
                &base,
                host_bundle.as_ref(),
                features.as_deref(),
                dotenv.digest.as_deref(),
            )?,
            epilogue(
                labels,
                infra_config.is_some(),
                infra_proxy.is_some(),
                python_runtime.as_ref().map(|(_, var)| var),
            )
        ),
        &base,
    );
    let mut processes = Vec::new();
    if spec.main {
        processes.push(packaging::known_service_process(
            name,
            service_command(name, spec, host_bundle.as_ref())?,
            spec,
        ));
    }
    for worker in &spec.workers {
        let command = worker_command(name, spec, worker, host_bundle.as_ref())?;
        processes.push(packaging::known_worker_process(name, spec, worker, command));
    }
    let container_spec = packaging::container_spec(
        processes,
        infra_proxy.is_some(),
        metrics,
        reqctx_fields,
        app_configs,
        gateways_with_code,
        gateway_cors,
        gateway_paths,
        gateway_csrf,
        worker_subscriptions,
        topics,
    );

    // Write the Dockerfile + its `.dockerignore` to a temp dir *outside* the
    // build context. BuildKit honors `<Dockerfile>.dockerignore`, so the user's
    // app is never touched. The directory is this build's alone, randomly
    // named and readable by its owner only: builds at once, of services of
    // the same name in one app or two, never see, replace or remove each
    // other's files, the `.env` values among them. It is removed when it
    // drops, however the build ends.
    let dir = tempfile::Builder::new()
        .prefix(&format!("encore-buildx-{}-", sanitize(name)))
        .tempdir()
        .map_err(BuildxError::Io)?;
    let workdir = dir.path();
    let df = workdir.join("Dockerfile");
    std::fs::write(&df, &dockerfile).map_err(BuildxError::Io)?;
    std::fs::write(workdir.join("Dockerfile.dockerignore"), DOCKERIGNORE)
        .map_err(BuildxError::Io)?;
    // Encore's files, as their own build context: its binaries live outside
    // the app, and the container spec is written here.
    let encore = workdir.join(ENCORE_CONTEXT);
    std::fs::create_dir_all(&encore).map_err(BuildxError::Io)?;
    std::fs::copy(&bins.supervisor, encore.join("supervisor")).map_err(BuildxError::Io)?;
    if let Some(infra_proxy) = infra_proxy {
        std::fs::copy(infra_proxy, encore.join("infra-proxy")).map_err(BuildxError::Io)?;
        for (path, contents) in packaging::infra_proxy_licenses() {
            let path = encore.join(path);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(BuildxError::Io)?;
            }
            std::fs::write(path, contents).map_err(BuildxError::Io)?;
        }
    }
    // The SDK's npm package holds no native runtime: the image gets the one
    // for its platform, as `encore run` gives a service the installation's.
    for module in ts_native_modules(spec) {
        let path = strategy::native_module(env, platform, module)
            .await
            .map_err(|e| BuildxError::Runtime(e.to_string()))?;
        let dest = encore.join(TS_RUNTIMES_DIR).join(module.file);
        std::fs::create_dir_all(encore.join(TS_RUNTIMES_DIR)).map_err(BuildxError::Io)?;
        std::fs::copy(path, dest).map_err(BuildxError::Io)?;
    }
    for runtime in python_runtime.iter().flat_map(|(runtimes, _)| runtimes) {
        let dest = encore.join(RUNTIMES_DIR).join(&runtime.path);
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir).map_err(BuildxError::Io)?;
        }
        std::fs::copy(&runtime.source, dest).map_err(BuildxError::Io)?;
    }
    if let Some(config) = infra_config {
        std::fs::write(encore.join(packaging::INFRA_FILE), config).map_err(BuildxError::Io)?;
    }
    std::fs::write(
        encore.join(packaging::CONTAINER_SPEC_FILE),
        prost::Message::encode_to_vec(&container_spec),
    )
    .map_err(BuildxError::Io)?;
    let python_source =
        matches!(spec.build, BuildConfig::Python(_)).then(|| workdir.join(PYTHON_SOURCE_CONTEXT));
    if let Some(source) = &python_source {
        let (app_root, root, source) = (
            app_root.to_path_buf(),
            spec.root_dir.clone(),
            source.clone(),
        );
        tokio::task::spawn_blocking(move || {
            strategy::copy_python_release(&app_root, &root, &source)
        })
        .await
        .map_err(|e| BuildxError::PythonSource(e.to_string()))?
        .map_err(|e| BuildxError::PythonSource(e.to_string()))?;
    }

    // Against the client's PATH, so the engine we probe for is the one its
    // invocations will actually find.
    let cli = engine_in(env.var("PATH").as_deref()).ok_or(BuildxError::NoEngine)?;

    let mut args: Vec<String> = vec![
        "buildx".into(),
        "build".into(),
        "--platform".into(),
        platform.to_string(),
        "--file".into(),
        df.to_string_lossy().into_owned(),
        "--build-context".into(),
        format!("{ENCORE_CONTEXT}={}", encore.to_string_lossy()),
    ];
    if let Some(source) = &python_source {
        args.push("--build-context".into());
        args.push(format!(
            "{PYTHON_SOURCE_CONTEXT}={}",
            source.to_string_lossy()
        ));
    }
    let delivery = delivery(cli, step)?;
    args.extend(delivery.build_args.iter().cloned());
    tx.status(format!("{} with {cli} buildx", delivery.what))
        .await;
    if dotenv.digest.is_some() {
        // Owner-only, and removed with the rest of the directory below.
        let script = workdir.join(DOTENV_SECRET);
        write_private(&script, dotenv.script.as_bytes()).map_err(BuildxError::Io)?;
        args.push("--secret".into());
        args.push(format!(
            "id={DOTENV_SECRET},src={}",
            script.to_string_lossy()
        ));
    }

    // Build context = the app root (so go.mod and all service sources are present).
    args.push(app_root.to_string_lossy().into_owned());

    let result = run_buildx(cli, &args, env, tx, cancel).await;
    drop(dir);
    if host_bundle.is_some() {
        let _ = tokio::fs::remove_dir_all(app_root.join(".encore-buildx").join(name)).await;
    }
    result?;

    // Podman cannot deliver from the build itself, so its follow-up commands run
    // here. On Docker this list is empty — `--load`/`--push`/`--output` already
    // did the work.
    for step in &delivery.after {
        run_step(cli, step, env).await?;
    }

    // Unpack the OCI archive into a layout directory (matching the daemonless
    // `oci` output shape).
    if let Some((out_dir, tar)) = delivery.oci_out {
        unpack_oci(&out_dir, &tar, env).await?;
        tx.status(format!("wrote OCI image -> {}", out_dir.display()))
            .await;
    }
    Ok(())
}

/// How the built image reaches its destination: flags to pass to the build, plus
/// any commands to run afterwards.
struct Delivery {
    /// Progress-message fragment, e.g. `building foo:latest`.
    what: String,
    /// Output flags appended to the build invocation.
    build_args: Vec<String>,
    /// Commands to run after a successful build (Podman only).
    after: Vec<Vec<String>>,
    /// Set for the OCI output: the layout dir and the archive to unpack into it.
    oci_out: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

/// Builds the [`Delivery`] for `step` under `cli`.
///
/// Docker delivers from the build itself via `--load`/`--push`/`--output`.
/// Podman's `build` accepts none of those: it always writes the built image into
/// local container storage, so `--load` is simply unnecessary, and pushing or
/// exporting is a separate command against the freshly-tagged image.
fn delivery(cli: Engine, step: &PackageStep) -> Result<Delivery, BuildxError> {
    Ok(match (cli, step) {
        (Engine::Docker, PackageStep::Docker { tag, push, .. }) => Delivery {
            what: format!("building {tag}"),
            build_args: vec![
                "--tag".into(),
                tag.clone(),
                if *push {
                    "--push".into()
                } else {
                    "--load".into()
                },
            ],
            after: vec![],
            oci_out: None,
        },

        (Engine::Podman, PackageStep::Docker { tag, push, .. }) => Delivery {
            what: format!("building {tag}"),
            // No --load: the build already lands in local storage.
            build_args: vec!["--tag".into(), tag.clone()],
            after: if *push {
                vec![vec!["push".into(), tag.clone()]]
            } else {
                vec![]
            },
            oci_out: None,
        },

        (Engine::Docker, PackageStep::Oci { out_dir, tag, .. }) => {
            std::fs::create_dir_all(out_dir).map_err(BuildxError::Io)?;
            let tar = out_dir.join("image.tar");
            let mut build_args = vec![format!("--output=type=oci,dest={}", tar.to_string_lossy())];
            if let Some(tag) = tag {
                build_args.push("--tag".into());
                build_args.push(tag.clone());
            }
            Delivery {
                what: "building OCI image".into(),
                build_args,
                after: vec![],
                oci_out: Some((out_dir.clone(), tar)),
            }
        }

        (Engine::Podman, PackageStep::Oci { out_dir, tag, .. }) => {
            std::fs::create_dir_all(out_dir).map_err(BuildxError::Io)?;
            let tar = out_dir.join("image.tar");
            // `podman save` exports an image from local storage, so the build
            // must name one. Use the caller's tag when given so the archive
            // carries it, and leave that image in place — a podman user expects
            // `--tag` to be theirs. When unnamed, invent a tag and clean it up,
            // so an anonymous OCI build doesn't litter local storage.
            let staged = tag.clone().unwrap_or_else(staging_tag);
            let mut after = vec![vec![
                "save".into(),
                "--format".into(),
                "oci-archive".into(),
                "-o".into(),
                tar.to_string_lossy().into_owned(),
                staged.clone(),
            ]];
            if tag.is_none() {
                after.push(vec!["rmi".into(), staged.clone()]);
            }
            Delivery {
                what: "building OCI image".into(),
                build_args: vec!["--tag".into(), staged],
                after,
                oci_out: Some((out_dir.clone(), tar)),
            }
        }
    })
}

/// A local-storage tag for an OCI build the caller did not name. Unique per
/// process and invocation so concurrent builds cannot collide or delete each
/// other's staging image.
fn staging_tag() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "localhost/encore-build-staging:{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Runs one delivery follow-up command, surfacing its stderr on failure.
async fn run_step(cli: Engine, args: &[String], env: &super::BuildEnv) -> Result<(), BuildxError> {
    let mut cmd = Command::new(cli.binary());
    env.apply(&mut cmd);
    let out = cmd.args(args).output().await.map_err(BuildxError::Spawn)?;
    if !out.status.success() {
        return Err(BuildxError::Step(
            format!("{cli} {}", args.join(" ")),
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// A filesystem-safe form of `name` for the temp working directory.
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Unpacks the OCI archive `tar` into the layout directory `out_dir`, then
/// removes the archive.
async fn unpack_oci(out_dir: &Path, tar: &Path, env: &super::BuildEnv) -> Result<(), BuildxError> {
    let mut cmd = Command::new("tar");
    env.apply(&mut cmd);
    let status = cmd
        .arg("-xf")
        .arg(tar)
        .arg("-C")
        .arg(out_dir)
        .status()
        .await
        .map_err(BuildxError::Io)?;
    if !status.success() {
        return Err(BuildxError::Failed(status.code().unwrap_or(1)));
    }
    let _ = tokio::fs::remove_file(tar).await;
    Ok(())
}

/// Generates the Dockerfile for `spec`'s language.
/// What every image ends with, whatever built its service: the supervisor as
/// the entrypoint and the container's edge, with its container spec and — if
/// the image runs it — the infra proxy with its licenses, the labels and the
/// external port. A Python service's image holds the SDK's runtime too, where
/// `python_runtime`, the variable its loader reads, says.
/// `dockerfile`, whose stages on `base` install and copy as the base's user, run
/// them as root on a runtime image that runs as nonroot (the package managers
/// write to `/usr/local` and the app's directory), and the image as nonroot
/// again. Any other base runs it as it says.
fn installs_as_root(dockerfile: &str, base: &str) -> String {
    if !runtime_image::runs_as_nonroot(base) {
        return dockerfile.to_string();
    }
    let from = format!("FROM {base}\n");
    let mut out = dockerfile.replace(&from, &format!("{from}USER root\n"));
    out.push_str(&format!("USER {}\n", runtime_image::NONROOT_USER));
    out
}

fn epilogue(
    labels: &BTreeMap<String, String>,
    embedded: bool,
    infra_proxy: bool,
    python_runtime: Option<&(String, String)>,
) -> String {
    // The binaries are made executable here, whatever their mode where they
    // were copied from: a download that keeps no modes (a CI artifact, say)
    // or a Windows host, which has none, would leave the entrypoint one the
    // container can't run.
    let mut out = format!(
        "COPY --from={ENCORE_CONTEXT} --chmod=0755 supervisor {supervisor}\n",
        supervisor = packaging::SUPERVISOR_PATH,
    );
    if infra_proxy {
        out.push_str(&format!(
            "COPY --from={ENCORE_CONTEXT} --chmod=0755 infra-proxy {}\n\
             COPY --from={ENCORE_CONTEXT} {licenses} /encore/{licenses}\n",
            packaging::INFRA_PROXY_PATH,
            licenses = packaging::INFRA_PROXY_LICENSES,
        ));
    }
    if let Some((var, value)) = python_runtime {
        out.push_str(&format!(
            "COPY --from={ENCORE_CONTEXT} {PYTHON_RUNTIMES_DIR} /encore/{PYTHON_RUNTIMES_DIR}\n\
             ENV {var}={value}\n"
        ));
    }
    out.push_str(&format!(
        "COPY --from={ENCORE_CONTEXT} {spec_file} /encore/{spec_file}\n\
         WORKDIR /app\n\
         EXPOSE {port}\n",
        spec_file = packaging::CONTAINER_SPEC_FILE,
        port = packaging::EXTERNAL_PORT,
    ));
    if embedded {
        out.push_str(&format!(
            "COPY --from={ENCORE_CONTEXT} --chmod=0644 {file} {path}\nENV {var}={path}\n",
            file = packaging::INFRA_FILE,
            path = packaging::INFRA_PATH,
            var = encore_runtimecfg::INFRA_CONFIG_PATH_ENV,
        ));
    }
    for (key, value) in labels {
        out.push_str(&format!("LABEL {}={}\n", quote(key), quote(value)));
    }
    out.push_str(&format!(
        "ENTRYPOINT [{}]\n",
        quote(packaging::SUPERVISOR_PATH)
    ));
    out
}

/// The id of the BuildKit secret that carries a service's `.env` values.
const DOTENV_SECRET: &str = "encore-dotenv";

/// What the app's `.env` files and a deployer's `--build-env` file set for a
/// service (ADR 0010), as the build steps in its container get them. Those steps run in no environment of the client's, so
/// the values are handed to them: a shell script of `export`s, mounted as a
/// BuildKit secret into each step that runs a build tool ([`run`]) and sourced
/// before it. A secret, unlike `ENV` or `--build-arg`, leaves them out of the
/// image, its history and the build cache.
///
/// The environment a build runs in wins over the files, as for the
/// daemonless backend's build commands: a variable the client's environment
/// sets gives its value, and one the container's already has (the base
/// image's, or the Dockerfile's own, such as `PATH` or uv's project
/// environment) is left as it is, so the files cannot redirect the build.
struct Dotenv {
    script: String,
    /// The script's digest, which the steps that source it declare
    /// ([`run`]): the cache does not see a secret, so a changed value would
    /// otherwise not run them again. An HMAC with a key of this machine's
    /// ([`DigestKey`]), not a plain hash. `None` with nothing to hand over.
    digest: Option<String>,
    /// The names no shell can set, which the steps go without.
    skipped: Vec<String>,
}

impl Dotenv {
    fn new(vars: &BTreeMap<String, String>, env: &super::BuildEnv, key: &DigestKey) -> Self {
        let mut script = String::new();
        let mut skipped = Vec::new();
        for (name, value) in vars {
            if !is_shell_name(name) {
                skipped.push(name.clone());
                continue;
            }
            let value = env
                .var(name)
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or_else(|| value.clone());
            // Exported only where the container has no value of its own.
            script.push_str(&format!(
                "[ -n \"${{{name}+set}}\" ] || export {name}='{}'\n",
                value.replace('\'', "'\\''")
            ));
        }
        let digest = (!script.is_empty()).then(|| {
            let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key.0);
            hex::encode(ring::hmac::sign(&key, script.as_bytes()))
        });
        Self {
            script,
            digest,
            skipped,
        }
    }
}

/// The key [`Dotenv`]'s digest is an HMAC with: random, made the first time a
/// build needs it and kept in Encore's cache directory
/// ([`encore_lib::paths::cache_dir`], under `ENCORE_HOME` when that is set:
/// `<cache>/build/dotenv-digest.key`), readable by its owner only.
///
/// The digest is an `ARG`, so it is in the build cache and, where the step
/// that declares it is in the image's last stage (a Python service's, a
/// TypeScript service's install), in the image's history too, for whoever
/// can pull it. A plain hash of the script would let them test guesses at
/// the values in it, secrets among them, since the rest of the script is
/// predictable. Keyed, the digest tells nobody without the key anything about
/// them, and it is still the same for the same values on this machine, so its
/// builds keep reusing the steps' cache. Another machine's key is its own, so
/// a builder shared by machines runs those steps again for each one's builds.
/// Losing the key costs one more run of them; a key that cannot be kept, or
/// that has no cache directory to be kept in, is made for this process
/// alone.
struct DigestKey([u8; 32]);

impl DigestKey {
    /// This machine's, kept as the type's docs say.
    fn kept() -> &'static Self {
        static KEY: OnceLock<DigestKey> = OnceLock::new();
        KEY.get_or_init(|| Self::kept_in(encore_lib::paths::cache_dir().as_deref()))
    }

    /// The key kept in Encore's cache directory `cache`. Without one it is
    /// made for this process alone, never kept in a directory other users can
    /// write to, such as the system's temporary one: whoever put a key there
    /// first would know the digests' key.
    fn kept_in(cache: Option<&Path>) -> Self {
        let Some(cache) = cache else {
            tracing::warn!(
                "no user cache directory to keep the key the .env values' digest is made \
                 with in; the steps that read them run again in the next process's builds"
            );
            return Self::random().expect("the system's random number generator works");
        };
        let path = cache.join("build").join("dotenv-digest.key");
        Self::kept_at(&path).unwrap_or_else(|err| {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "could not keep the key the .env values' digest is made with; \
                 the steps that read them run again in the next process's builds"
            );
            Self::random().expect("the system's random number generator works")
        })
    }

    /// The key kept at `path`, made there if there is none, or none of the
    /// right length.
    fn kept_at(path: &Path) -> std::io::Result<Self> {
        use std::io::Write;
        let replace = match std::fs::read(path) {
            Ok(bytes) => match <[u8; 32]>::try_from(bytes.as_slice()) {
                Ok(key) => return Ok(Self(key)),
                Err(_) => true,
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(err),
        };
        let key = Self::random()?;
        let dir = path
            .parent()
            .ok_or_else(|| std::io::Error::other("the key's path has no directory"))?;
        std::fs::create_dir_all(dir)?;
        // Made owner-only, and moved into place whole: a build reading it
        // meanwhile finds none, or all of it.
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&key.0)?;
        if replace {
            file.persist(path).map_err(|err| err.error)?;
            return Ok(key);
        }
        match file.persist_noclobber(path) {
            Ok(_) => Ok(key),
            // Another build made one first: theirs, so both digest alike.
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let bytes = std::fs::read(path)?;
                <[u8; 32]>::try_from(bytes.as_slice())
                    .map(Self)
                    .map_err(|_| std::io::Error::other("the kept key is not 32 bytes"))
            }
            Err(err) => Err(err.error),
        }
    }

    fn random() -> std::io::Result<Self> {
        use ring::rand::SecureRandom;
        let mut key = [0; 32];
        ring::rand::SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| std::io::Error::other("the system's random number generator failed"))?;
        Ok(Self(key))
    }
}

/// Whether `name` is one a POSIX shell can `export`.
fn is_shell_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Writes `contents` to a new file at `path` that only its owner can read.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(contents)
}

/// A `RUN` of the shell command `cmd` with `mounts`, in the service's `.env`
/// values when it has some: `dotenv` is their digest ([`Dotenv`]).
fn run(dotenv: Option<&str>, mounts: &[&str], cmd: &str) -> String {
    let flags: String = mounts.iter().map(|m| format!("{m} ")).collect();
    let Some(digest) = dotenv else {
        return format!("RUN {flags}{cmd}\n");
    };
    let script = format!("/run/secrets/{DOTENV_SECRET}");
    format!(
        "ARG ENCORE_DOTENV_DIGEST={digest}\n\
         RUN {flags}--mount=type=secret,id={DOTENV_SECRET},target={script},required=true \
         . {script} && {cmd}\n"
    )
}

/// A Dockerfile double-quoted string.
fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The command the supervisor runs the service with, as the Dockerfile lays
/// it out under `/app`: an explicit `start` (`docker.entrypoint`), else the
/// per-language default, with the service's `args`.
fn service_command(
    name: &str,
    spec: &ServiceBuild,
    host_bundle: Option<&HostBundle>,
) -> Result<Vec<String>, BuildxError> {
    if let Some(entrypoint) = spec.docker.as_ref().and_then(|d| d.entrypoint.clone())
        && !entrypoint.is_empty()
    {
        return Ok(entrypoint);
    }
    let mut command = match &spec.build {
        BuildConfig::Go(_) | BuildConfig::Rust(_) => vec![format!("/app/{name}")],
        // The entry its `run` names, else a conventional one, as the native
        // backend runs it.
        BuildConfig::Python(_) => match &spec.python_entry {
            Some(entry) => strategy::python_command(entry),
            None => {
                let entry = detect_python_entry(&spec.root_dir).unwrap_or_else(|| "main.py".into());
                vec!["python".into(), entry]
            }
        },
        BuildConfig::TypeScript(_) => vec![
            strategy::js_program(spec.bun).into(),
            host_bundle
                .and_then(|b| b.entry.clone())
                .ok_or(BuildxError::MultiEntry)?,
        ],
        // supports() gates the languages we reach here.
        _ => return Err(BuildxError::BadContext),
    };
    command.extend(spec.args.iter().cloned());
    Ok(command)
}

/// The command of `service`'s Worker `worker` (parser ADR 0014), as its
/// `start` (`docker_entrypoint`) gives it, else as the Dockerfile builds it,
/// with its `args`: a Go or Rust Worker's binary at `bin/<worker>`, a Python
/// Worker's entry, a TypeScript Worker's bundled entry.
fn worker_command(
    service: &str,
    spec: &ServiceBuild,
    worker: &encore_parser::ir::Worker,
    host_bundle: Option<&HostBundle>,
) -> Result<Vec<String>, BuildxError> {
    if let Some(entrypoint) = worker.docker_entrypoint.clone().filter(|ep| !ep.is_empty()) {
        return Ok(entrypoint);
    }
    let missing = || BuildxError::NoWorkerEntrypoint {
        service: service.to_string(),
        worker: worker.name.clone(),
    };
    let entry = worker.entry.as_deref().ok_or_else(missing)?;
    let mut command = match &spec.build {
        BuildConfig::Go(_) | BuildConfig::Rust(_) => vec![format!("/app/bin/{}", worker.name)],
        BuildConfig::Python(_) => strategy::python_command(entry),
        BuildConfig::TypeScript(_) => {
            let file = host_bundle
                .and_then(|b| b.workers.get(&worker.name))
                .ok_or_else(missing)?;
            vec![
                strategy::js_program(spec.bun).into(),
                format!("/app/{file}"),
            ]
        }
        _ => return Err(missing()),
    };
    command.extend(worker.args.iter().cloned());
    Ok(command)
}

/// The build and runtime stages for the service, leaving it under
/// `/app/<service>` on the base. [`epilogue`] follows. `features` is the
/// `--features` argument of a Rust service's build; `dotenv` the digest of the
/// service's `.env` values, when it has some ([`Dotenv`]).
fn dockerfile(
    app_root: &Path,
    name: &str,
    spec: &ServiceBuild,
    base: &str,
    host_bundle: Option<&HostBundle>,
    features: Option<&str>,
    dotenv: Option<&str>,
) -> Result<String, BuildxError> {
    match &spec.build {
        BuildConfig::Go(_) => go_dockerfile(app_root, name, spec, base, dotenv),
        BuildConfig::Rust(_) => rust_dockerfile(app_root, name, spec, base, features, dotenv),
        BuildConfig::Python(_) => Ok(python_dockerfile(name, spec, base, dotenv)),
        BuildConfig::TypeScript(_) => ts_dockerfile(
            app_root,
            name,
            spec,
            base,
            host_bundle.ok_or(BuildxError::BadContext)?,
            dotenv,
        ),
        // supports() gates the languages we reach here.
        _ => Err(BuildxError::BadContext),
    }
}

/// A host-side TypeScript bundle staged under the build context, plus its entry
/// output filename.
struct HostBundle {
    staging_rel: String,
    /// The service's own entry; `None` for a service with no main process.
    entry: Option<String>,
    /// Each Worker's bundled entry, by name.
    workers: BTreeMap<String, String>,
}

/// Bundles a TypeScript service on the host (rolldown) into a staging directory
/// under the app root (so it's in the build context), returning its
/// context-relative path and entry filename.
async fn ts_bundle_on_host(
    app_root: &Path,
    name: &str,
    spec: &ServiceBuild,
    ts: &encore_parser::ir::TsBuild,
    tx: &BuildTx,
) -> Result<HostBundle, BuildxError> {
    let staging = app_root.join(".encore-buildx").join(name);
    if staging.exists() {
        let _ = tokio::fs::remove_dir_all(&staging).await;
    }
    tokio::fs::create_dir_all(&staging)
        .await
        .map_err(BuildxError::Io)?;

    let external = strategy::ts_external(&spec.root_dir, ts, spec.ts_entry.is_some(), spec.bun)
        .map_err(|e| BuildxError::Bundle(e.to_string()))?;
    // The entry Encore generates for a framework service, else the
    // configured (or detected) ones.
    let entrypoints = match &spec.ts_entry {
        Some(entry) => vec![entry.to_string_lossy().into_owned()],
        None => ts.entrypoints.clone(),
    };

    tx.status("bundling with rolldown").await;
    let workers: Vec<(String, String)> = spec
        .workers
        .iter()
        .filter_map(|w| Some((w.name.clone(), w.entry.clone()?)))
        .collect();
    let main = spec.main.then_some(entrypoints.as_slice());
    let bundled =
        encore_ts_build::bundle_with_workers(&spec.root_dir, &staging, main, &workers, &external)
            .await
            .map_err(|e| BuildxError::Bundle(format!("{e}")))?;
    if spec.main && bundled.main.is_none() {
        return Err(BuildxError::MultiEntry);
    }

    // Prisma's client loads what `prisma generate` wrote, which installing in
    // the container can't make without the schema: the host's goes along,
    // over what the install left.
    if external.iter().any(|p| p == "@prisma/client") {
        let root = spec.root_dir.clone();
        let node_modules = staging.join("node_modules");
        let generated = tokio::task::spawn_blocking(move || {
            encore_ts_build::assemble(&root, &node_modules, &[".prisma/client".to_string()])
        })
        .await
        .map_err(|e| BuildxError::Bundle(e.to_string()))?
        .map_err(|e| BuildxError::Bundle(e.to_string()))?;
        if !generated.unresolved.is_empty() {
            tx.errline("warning: @prisma/client has not been generated; run `prisma generate`")
                .await;
        } else if !has_linux_query_engine(&staging.join("node_modules/.prisma/client")) {
            tx.errline(
                "warning: the generated Prisma client only includes a query engine for this host; \
                 add a Linux target to `binaryTargets` (such as \"debian-openssl-3.0.x\")",
            )
            .await;
        }
    }

    let staging_rel = staging
        .strip_prefix(app_root)
        .map_err(|_| BuildxError::BadContext)?
        .to_string_lossy()
        .into_owned();
    Ok(HostBundle {
        staging_rel,
        entry: bundled.main,
        workers: bundled.workers,
    })
}

/// Whether a generated Prisma client at `dir` can run on Linux: it has a
/// Linux query engine, or none at all (one made with the query compiler,
/// which needs no engine).
fn has_linux_query_engine(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    let engines: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("libquery_engine-") || name.starts_with("query-engine-"))
        .collect();
    engines.is_empty()
        || engines
            .iter()
            .any(|name| name.contains("debian") || name.contains("linux") || name.contains("rhel"))
}

/// TypeScript: install deps in-container with the service's package manager and
/// run the host-produced ESM bundle. The package is the service's own, else the
/// nearest one above it in the app, as when all services share the app's. Installing in-container means any native
/// modules match the target platform. The manager comes from `package.json`'s
/// `packageManager` field: npm is the image's own, the version of pnpm or Yarn
/// it pins is installed with that npm (not corepack, which Node no longer ships
/// from 25 on), and Bun installs in a separate `oven/bun` stage whose
/// `node_modules` is copied over.
/// The manager is not the runtime: that is Node, or Bun for a service whose
/// `runtime` is Bun, which every runtime image has (build ADR 0012).
fn ts_dockerfile(
    app_root: &Path,
    name: &str,
    spec: &ServiceBuild,
    base: &str,
    bundle: &HostBundle,
    dotenv: Option<&str>,
) -> Result<String, BuildxError> {
    let root = &ts_package_dir(app_root, &spec.root_dir).ok_or(BuildxError::NoPackageJson)?;
    let rel = root
        .strip_prefix(app_root)
        .map_err(|_| BuildxError::BadContext)?
        .to_string_lossy()
        .into_owned();
    let src = if rel.is_empty() { ".".to_string() } else { rel };

    // The deps setup ends with node_modules at /app/<service> and that WORKDIR
    // on the runtime base.
    let deps = match ts_package_manager(root)? {
        // Install in the official bun image and copy node_modules onto the
        // node base.
        TsPackageManager::Bun => {
            let lock = if root.join("bun.lockb").exists() {
                copy_lock(&src, "bun.lockb")
            } else {
                copy_lock_if(&src, root, "bun.lock")
            };
            format!(
                "FROM oven/bun:1 AS deps\nWORKDIR /app\nCOPY {src}/package.json ./\n{lock}\
                 {install}\
                 FROM {base}\nWORKDIR /app/{name}\nCOPY --from=deps /app/node_modules ./node_modules\n",
                install = run(dotenv, &[], "bun install --production"),
            )
        }
        // npm/pnpm/yarn: the image's npm installs the pinned pnpm or Yarn first,
        // in a layer of its own that outlives changes to package.json.
        pm => {
            let (lockfile, install) = match pm {
                TsPackageManager::Pnpm(_) => ("pnpm-lock.yaml", "pnpm install --prod".to_string()),
                TsPackageManager::Yarn(ref version) => {
                    ("yarn.lock", yarn_install(version).to_string())
                }
                TsPackageManager::Npm | TsPackageManager::Bun => {
                    let cmd = if root.join("package-lock.json").exists() {
                        "npm ci --omit=dev"
                    } else {
                        "npm install --omit=dev"
                    };
                    ("package-lock.json", cmd.to_string())
                }
            };
            let lock = copy_lock_if(&src, root, lockfile);
            // `--force` replaces a `yarn` an image already has, as Node's own
            // images up to 25 bundle Yarn 1.
            let manager = pm
                .npm_package()
                .map(|pkg| run(dotenv, &[], &format!("npm install --global --force {pkg}")))
                .unwrap_or_default();
            // Yarn's settings, such as `nodeLinker: node-modules`, without which
            // Yarn 2 and later install no node_modules (Plug'n'Play). Mounted
            // for the install only, as it may hold a registry token, which
            // would otherwise stay in the image.
            let yarnrc = format!(
                "--mount=type=bind,source={src}/.yarnrc.yml,target=/app/{name}/.yarnrc.yml"
            );
            let mounts: &[&str] = match pm {
                TsPackageManager::Yarn(_) if root.join(".yarnrc.yml").is_file() => &[&yarnrc],
                _ => &[],
            };
            format!(
                "FROM {base}\nWORKDIR /app/{name}\n{manager}\
                 COPY {src}/package.json ./\n{lock}{install}",
                install = run(dotenv, mounts, &install),
            )
        }
    };

    // The native modules the SDK and the framework load, where they are told
    // to find them.
    let mut runtimes = String::new();
    for module in ts_native_modules(spec) {
        runtimes.push_str(&format!(
            "COPY --from={ENCORE_CONTEXT} {TS_RUNTIMES_DIR}/{file} /encore/{TS_RUNTIMES_DIR}/{file}\n\
             ENV {env}=/encore/{TS_RUNTIMES_DIR}/{file}\n",
            file = module.file,
            env = module.env,
        ));
    }

    Ok(format!(
        "# syntax=docker/dockerfile:1\n\
         {deps}\
         {runtimes}\
         COPY {bundle_rel}/ /app/{name}/\n",
        bundle_rel = bundle.staging_rel,
    ))
}

/// The directory holding the `package.json` a TypeScript service in
/// `service_dir` installs from: its own, else the nearest one above it within
/// the app.
fn ts_package_dir(app_root: &Path, service_dir: &Path) -> Option<std::path::PathBuf> {
    service_dir
        .ancestors()
        .take_while(|dir| dir.starts_with(app_root))
        .find(|dir| dir.join("package.json").is_file())
        .map(Path::to_path_buf)
}

/// Where the image keeps the SDK runtimes, under `/encore` and in Encore's
/// build context alike: [`packaging::RUNTIMES_ROOT`].
const RUNTIMES_DIR: &str = "runtimes";

/// Where the image keeps the TypeScript native modules, as [`RUNTIMES_DIR`].
const TS_RUNTIMES_DIR: &str = "runtimes/js";

/// Where the image keeps the Python runtime, as [`RUNTIMES_DIR`].
const PYTHON_RUNTIMES_DIR: &str = "runtimes/python";

/// The native modules a TypeScript service loads: the SDK's runtime, a
/// framework service's request decoder, and the runtime's gateway variant,
/// which a gateway service's program loads instead of the runtime.
fn ts_native_modules(spec: &ServiceBuild) -> Vec<&'static NativeModule> {
    let BuildConfig::TypeScript(_) = spec.build else {
        return Vec::new();
    };
    let mut modules = vec![&strategy::SDK_RUNTIME];
    if spec.ts_entry.is_some() {
        modules.push(&strategy::API_RUNTIME);
    }
    if spec.hosts_gateway {
        modules.push(&strategy::SDK_GATEWAY_RUNTIME);
    }
    modules
}

/// The package manager a TypeScript service's packages install with.
#[derive(Debug, PartialEq, Eq)]
enum TsPackageManager {
    Npm,
    Bun,
    /// pnpm, at the version `packageManager` pins.
    Pnpm(semver::Version),
    /// Yarn, at the version `packageManager` pins.
    Yarn(semver::Version),
}

impl TsPackageManager {
    /// The npm package that installs this manager at its pinned version, for
    /// pnpm and Yarn (npm and Bun come with their images).
    fn npm_package(&self) -> Option<String> {
        match self {
            Self::Pnpm(version) => Some(format!("pnpm@{version}")),
            Self::Yarn(version) if version.major < 2 => Some(format!("yarn@{version}")),
            // Yarn 2 and later are published as `@yarnpkg/cli-dist`: the
            // `yarn` package is Yarn 1 only.
            Self::Yarn(version) => Some(format!("@yarnpkg/cli-dist@{version}")),
            Self::Npm | Self::Bun => None,
        }
    }
}

/// Yarn's install of what the image runs, leaving out `devDependencies` as
/// the other managers' installs do. Yarn 1 has a flag for it. Later ones
/// install a production set with `workspaces focus`, which is a plugin a
/// project adds itself before Yarn 4: Yarn 2 and 3 install everything, since
/// an install without the plugin would fail.
fn yarn_install(version: &semver::Version) -> &'static str {
    match version.major {
        0 | 1 => "yarn install --production=true",
        2 | 3 => "yarn install",
        _ => "yarn workspaces focus --all --production",
    }
}

/// The package manager from `package.json`'s `packageManager` field (e.g.
/// `"pnpm@9.1.0"` is pnpm 9.1.0), else Bun for a Bun lockfile. Defaults to npm
/// otherwise, so pnpm and Yarn need the field, and it must pin an exact
/// version, as corepack requires too. Its `+sha512.<hash>` suffix, which
/// corepack checks, is left to the integrity check npm makes of what the
/// registry serves.
fn ts_package_manager(root: &Path) -> Result<TsPackageManager, BuildxError> {
    let field = std::fs::read_to_string(root.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| {
            v.get("packageManager")
                .and_then(|p| p.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let (manager, version) = field.split_once('@').unwrap_or((field.as_str(), ""));
    // Only a parsed version reaches the Dockerfile, so the field can't add
    // to the command it is interpolated into.
    let pinned = || {
        let version = version
            .split_once('+')
            .map_or(version, |(version, _)| version);
        semver::Version::parse(version).map_err(|_| BuildxError::PackageManagerVersion {
            field: field.clone(),
            name: manager.to_string(),
        })
    };
    Ok(match manager {
        "pnpm" => TsPackageManager::Pnpm(pinned()?),
        "yarn" => TsPackageManager::Yarn(pinned()?),
        "bun" => TsPackageManager::Bun,
        _ if root.join("bun.lock").exists() || root.join("bun.lockb").exists() => {
            TsPackageManager::Bun
        }
        _ => TsPackageManager::Npm,
    })
}

/// A `COPY <src>/<lockfile> ./` line.
fn copy_lock(src: &str, lockfile: &str) -> String {
    format!("COPY {src}/{lockfile} ./\n")
}

/// A `COPY` line for `lockfile` if it exists in `root`, else empty (so a glob
/// that matches nothing doesn't fail the build).
fn copy_lock_if(src: &str, root: &Path, lockfile: &str) -> String {
    if root.join(lockfile).exists() {
        copy_lock(src, lockfile)
    } else {
        String::new()
    }
}

/// The service directory inside the build context (`/src/<rel>`), or `/src` when
/// the service *is* the app root.
fn service_workdir(app_root: &Path, spec: &ServiceBuild) -> Result<String, BuildxError> {
    let rel = service_rel(app_root, spec)?;
    Ok(if rel.is_empty() {
        "/src".to_string()
    } else {
        format!("/src/{rel}")
    })
}

/// The service directory relative to the app root (the build context).
fn service_rel(app_root: &Path, spec: &ServiceBuild) -> Result<String, BuildxError> {
    Ok(spec
        .root_dir
        .strip_prefix(app_root)
        .map_err(|_| BuildxError::BadContext)?
        .to_string_lossy()
        .into_owned())
}

/// Go: compile in `golang:<version>` with cgo, which the SDK requires, from the
/// app's own `go.mod`, which a release keeps on its SDK (see `sdk_deps`): the
/// toolchain downloads the SDK and its platform's runtime module, and links
/// the SDK core statically from the archive in that, untagged, as a release's
/// native build does; `encore_gateway` for a service hosting a gateway. The
/// installation's SDK, which a build that is no release links, isn't in the
/// container.
fn go_dockerfile(
    app_root: &Path,
    name: &str,
    spec: &ServiceBuild,
    base: &str,
    dotenv: Option<&str>,
) -> Result<String, BuildxError> {
    let go_version =
        detect_go_version(app_root, &spec.root_dir).unwrap_or_else(|| "1.23".to_string());
    let workdir = service_workdir(app_root, spec)?;
    let package = match &spec.build {
        BuildConfig::Go(g) => g.package.clone(),
        _ => ".".to_string(),
    };
    let mut builds = Vec::new();
    if spec.main {
        let tags = super::strategy::go_build_tags(spec.hosts_gateway);
        builds.push(format!(
            "CGO_ENABLED=1 go build{} -o /out/{name} {package}",
            tags_flag(&tags)
        ));
    }
    // Each Worker's main package, into `bin/<worker>`, linking the plain
    // core: a Worker is no gateway program.
    let tags = super::strategy::go_build_tags(false);
    for worker in &spec.workers {
        if let Some(entry) = &worker.entry {
            builds.push(format!(
                "CGO_ENABLED=1 go build{} -o /out/bin/{w} {entry}",
                tags_flag(&tags),
                w = worker.name,
            ));
        }
    }
    let build = run(dotenv, &[], &builds.join(" && "));
    Ok(format!(
        "# syntax=docker/dockerfile:1\n\
         FROM golang:{go_version} AS build\n\
         WORKDIR /src\n\
         COPY . .\n\
         WORKDIR {workdir}\n\
         {build}\
         \n\
         FROM {base}\n\
         COPY --from=build /out/ /app/{name}/\n"
    ))
}

/// ` -tags a,b`, or nothing for no tags.
fn tags_flag(tags: &[&str]) -> String {
    if tags.is_empty() {
        String::new()
    } else {
        format!(" -tags {}", tags.join(","))
    }
}

/// Rust: `cargo build --release` in `rust:1`, with `features` (the
/// integrations' `--features`, see [`integrations_arg`]), copying the produced
/// binary onto the (glibc) base.
///
/// [`integrations_arg`]: crate::daemon::rust::integrations_arg
fn rust_dockerfile(
    app_root: &Path,
    name: &str,
    spec: &ServiceBuild,
    base: &str,
    features: Option<&str>,
    dotenv: Option<&str>,
) -> Result<String, BuildxError> {
    let workdir = service_workdir(app_root, spec)?;
    let features = features.map(|f| format!(" {f}")).unwrap_or_default();
    let build = run(dotenv, &[], &format!("cargo build --release{features}"));
    // Each Worker's `[[bin]]` into `bin/<worker>`; the service's own is its
    // `bin`, or else the binary left.
    let bins: Vec<(&str, &str)> = spec
        .workers
        .iter()
        .filter_map(|w| Some((w.name.as_str(), w.entry.as_deref()?)))
        .collect();
    let mut copies = vec!["mkdir -p /out/bin".to_string()];
    for (worker, bin) in &bins {
        copies.push(format!("cp target/release/{bin} /out/bin/{worker}"));
    }
    let own = match &spec.build {
        BuildConfig::Rust(rust) => rust.bin.as_deref(),
        _ => None,
    };
    match (spec.main, own) {
        (false, _) => {}
        (true, Some(bin)) => copies.push(format!("cp target/release/{bin} /out/{name}")),
        (true, None) => {
            let others: String = bins
                .iter()
                .map(|(_, bin)| format!(" ! -name {bin}"))
                .collect();
            copies.push(format!(
                "cp \"$(find target/release -maxdepth 1 -type f -executable{others} | head -1)\" /out/{name}"
            ));
        }
    }
    let copies = copies.join(" && ");
    Ok(format!(
        "# syntax=docker/dockerfile:1\n\
         FROM rust:1 AS build\n\
         WORKDIR /src\n\
         COPY . .\n\
         WORKDIR {workdir}\n\
         {build}\
         RUN {copies}\n\
         \n\
         FROM {base}\n\
         COPY --from=build /out/ /app/{name}/\n"
    ))
}

/// Python: install project dependencies with uv, or retain pip for a service
/// that only supplies requirements.txt. A checked-in uv lock must stay current.
fn python_dockerfile(name: &str, spec: &ServiceBuild, base: &str, dotenv: Option<&str>) -> String {
    let locked = if spec.root_dir.join("uv.lock").is_file() {
        " --locked"
    } else {
        Default::default()
    };

    let install = if spec.root_dir.join("pyproject.toml").is_file() {
        // The base supplies Python for the target platform. Do not let uv
        // download another interpreter or copy the host's virtualenv into it.
        // Mount uv only while installing; startup needs just the environment.
        format!(
            "ENV UV_PROJECT_ENVIRONMENT=/app/{name}/.venv\n\
             ENV PATH=\"/app/{name}/.venv/bin:$PATH\"\n\
             {sync}",
            sync = run(
                dotenv,
                &["--mount=from=ghcr.io/astral-sh/uv:0.13.5,source=/uv,target=/bin/uv"],
                &format!(
                    "uv sync{locked} --no-dev --no-editable --no-managed-python --no-python-downloads --no-cache"
                ),
            ),
        )
    } else {
        run(
            dotenv,
            &[],
            "if [ -f requirements.txt ]; then pip install --no-cache-dir -r requirements.txt; fi",
        )
    };
    format!(
        "# syntax=docker/dockerfile:1\n\
         FROM {base}\n\
         WORKDIR /app/{name}\n\
         COPY --from={PYTHON_SOURCE_CONTEXT} . /app/{name}/\n\
         {install}"
    )
}

/// Detects the Python entry module (relative to the service root).
fn detect_python_entry(root: &Path) -> Option<String> {
    ["main.py", "app.py", "__main__.py"]
        .into_iter()
        .find(|c| root.join(c).exists())
        .map(String::from)
}

/// The `go X.Y` version from the go.mod of the module `service_root` is in,
/// as a `golang:` image tag: the nearest one from `service_root` up to
/// `app_root`, since a service may be its own module.
fn detect_go_version(app_root: &Path, service_root: &Path) -> Option<String> {
    let go_mod = service_root
        .ancestors()
        .take_while(|dir| dir.starts_with(app_root))
        .map(|dir| dir.join("go.mod"))
        .find(|go_mod| go_mod.is_file())?;
    let text = std::fs::read_to_string(go_mod).ok()?;
    for line in text.lines() {
        if let Some(v) = line.trim().strip_prefix("go ") {
            let mut parts = v.trim().split('.');
            let major = parts.next()?;
            let minor = parts.next()?;
            if !major.is_empty() && !minor.is_empty() {
                return Some(format!("{major}.{minor}"));
            }
        }
    }
    None
}

/// Spawns `<cli> <args>`, streaming output to the client and honoring build
/// cancellation.
async fn run_buildx(
    cli: Engine,
    args: &[String],
    env: &super::BuildEnv,
    tx: &BuildTx,
    cancel: &CancellationToken,
) -> Result<(), BuildxError> {
    let mut cmd = Command::new(cli.binary());
    env.apply(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(BuildxError::Spawn)?;

    let out = tokio::spawn(super::pump(
        child.stdout.take().expect("stdout piped"),
        tx.clone(),
        false,
    ));
    let err = tokio::spawn(super::pump(
        child.stderr.take().expect("stderr piped"),
        tx.clone(),
        true,
    ));

    let status = tokio::select! {
        s = child.wait() => s,
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            child.wait().await
        }
    };
    let _ = out.await;
    let _ = err.await;

    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(BuildxError::Failed(s.code().unwrap_or(1))),
        Err(e) => Err(BuildxError::Wait(e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No build reads what a developer keeps to themselves, so none is sent:
    /// what the release leaves out, the context does too.
    #[test]
    fn the_context_leaves_out_the_developers_own_files() {
        let mut builder = globset::GlobSetBuilder::new();
        for pattern in DOCKERIGNORE.lines().filter(|l| !l.is_empty()) {
            builder.add(globset::Glob::new(pattern).unwrap());
        }
        let ignored = builder.build().unwrap();
        for file in [
            "secrets.user.toml",
            "secrets.test.toml",
            "secrets.test.user.toml",
            ".env.local",
            "users/checkout.user.config.toml",
        ] {
            let name = file.rsplit('/').next().unwrap();
            assert!(strategy::is_local_file(name), "{file}");
            assert!(ignored.is_match(file), "{file} is sent");
        }
        assert!(!ignored.is_match("users/main.go"));
        assert!(!ignored.is_match(".env"));
    }

    fn oci_step(tag: Option<&str>) -> PackageStep {
        PackageStep::Oci {
            out_dir: std::env::temp_dir().join("encore-buildx-delivery-test"),
            tag: tag.map(str::to_string),
            native: false,
        }
    }

    fn docker_step(push: bool) -> PackageStep {
        PackageStep::Docker {
            tag: "example.com/app:v1".into(),
            push,
            native: false,
        }
    }

    #[test]
    fn docker_delivers_from_the_build_itself() {
        let load = delivery(Engine::Docker, &docker_step(false)).unwrap();
        assert_eq!(load.build_args, ["--tag", "example.com/app:v1", "--load"]);
        assert!(load.after.is_empty(), "docker needs no follow-up commands");

        let push = delivery(Engine::Docker, &docker_step(true)).unwrap();
        assert_eq!(push.build_args, ["--tag", "example.com/app:v1", "--push"]);
        assert!(push.after.is_empty());
    }

    #[test]
    fn podman_drops_load_and_pushes_separately() {
        // `--load` is meaningless to podman: the build already writes into local
        // container storage. Passing it is an error, so it must not appear.
        let load = delivery(Engine::Podman, &docker_step(false)).unwrap();
        assert_eq!(load.build_args, ["--tag", "example.com/app:v1"]);
        assert!(load.after.is_empty());

        let push = delivery(Engine::Podman, &docker_step(true)).unwrap();
        assert_eq!(push.build_args, ["--tag", "example.com/app:v1"]);
        assert_eq!(push.after, [["push", "example.com/app:v1"]]);
    }

    #[test]
    fn docker_exports_oci_via_output_flag() {
        let d = delivery(Engine::Docker, &oci_step(None)).unwrap();
        assert!(
            d.build_args[0].starts_with("--output=type=oci,dest="),
            "got {:?}",
            d.build_args
        );
        assert!(d.after.is_empty());
        assert!(d.oci_out.is_some());
    }

    #[test]
    fn podman_exports_oci_by_saving_the_tagged_image() {
        // Podman has no --output, so it builds to a tag then `save`s from it.
        let d = delivery(Engine::Podman, &oci_step(None)).unwrap();
        assert_eq!(d.build_args[0], "--tag");
        let staged = d.build_args[1].clone();
        assert!(
            !d.build_args.iter().any(|a| a.starts_with("--output")),
            "podman must not be given --output"
        );

        let save = &d.after[0];
        assert_eq!(save[0], "save");
        assert_eq!(save[1..4], ["--format", "oci-archive", "-o"]);
        assert_eq!(save[5], staged, "save must export the image just built");

        // An unnamed build invents a tag, so it must clean it up.
        assert_eq!(d.after[1], ["rmi", &staged]);
    }

    #[test]
    fn podman_keeps_a_caller_supplied_oci_tag() {
        let d = delivery(Engine::Podman, &oci_step(Some("example.com/app:v1"))).unwrap();
        assert_eq!(d.build_args, ["--tag", "example.com/app:v1"]);
        // Exactly one follow-up: save. The tag was asked for, so it is not removed.
        assert_eq!(d.after.len(), 1, "must not rmi a tag the caller wanted");
        assert_eq!(d.after[0][0], "save");
        assert_eq!(d.after[0][5], "example.com/app:v1");
    }

    #[test]
    fn staging_tags_are_unique_so_concurrent_builds_cannot_collide() {
        assert_ne!(staging_tag(), staging_tag());
    }

    fn go_service(
        app_root: &Path,
        docker: Option<encore_parser::ir::DockerConfig>,
    ) -> ServiceBuild {
        ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::Go(encore_parser::ir::GoBuild {
                package: ".".into(),
            }),
            lang: encore_parser::ir::ServiceLang::Go,
            root_dir: app_root.join("users"),
            docker,
            ts_entry: None,
            bun: false,
            routes: Vec::new(),
            hosts_gateway: false,
            named: Default::default(),
            workers: Vec::new(),
            main: true,
            python_entry: None,
            args: Vec::new(),
        }
    }

    #[test]
    fn python_dependency_manifests_select_the_installer() {
        for (files, uses_uv, locked) in [
            (vec!["pyproject.toml", "uv.lock"], true, true),
            (vec!["pyproject.toml"], true, false),
            (
                vec!["pyproject.toml", "uv.lock", "requirements.txt"],
                true,
                true,
            ),
            (vec!["requirements.txt"], false, false),
            (vec![], false, false),
        ] {
            let app = tempfile::tempdir().unwrap();
            let root_dir = app.path().join("users");
            std::fs::create_dir_all(&root_dir).unwrap();
            for file in &files {
                std::fs::write(root_dir.join(file), "").unwrap();
            }
            let spec = ServiceBuild {
                hooks: Default::default(),
                build: BuildConfig::Python(encore_parser::ir::PythonBuild {}),
                lang: encore_parser::ir::ServiceLang::Python,
                root_dir,
                docker: None,
                ts_entry: None,
                bun: false,
                routes: Vec::new(),
                hosts_gateway: false,
                named: Default::default(),
                workers: Vec::new(),
                main: true,
                python_entry: None,
                args: Vec::new(),
            };
            let df = python_dockerfile("users", &spec, "python:3.14-slim", None);
            assert_eq!(df.contains("uv sync"), uses_uv, "{files:?}: {df}");
            assert_eq!(df.contains("--locked"), locked, "{files:?}: {df}");
            assert_eq!(df.contains("pip install"), !uses_uv, "{files:?}: {df}");
            if uses_uv {
                assert!(df.contains("--no-dev --no-editable"), "{df}");
                assert!(
                    df.contains("--no-managed-python --no-python-downloads"),
                    "{df}"
                );
                assert!(
                    df.contains("ENV PATH=\"/app/users/.venv/bin:$PATH\""),
                    "{df}"
                );
            }
            assert!(
                df.contains("COPY --from=python-source . /app/users/"),
                "{df}"
            );
        }
    }

    #[test]
    fn every_image_ends_with_the_supervisor_its_spec_labels_and_port() {
        let labels = BTreeMap::from([
            ("dev.encore.services".to_string(), "users".to_string()),
            ("odd".to_string(), "a \"quoted\" \\ value".to_string()),
        ]);
        let epilogue = epilogue(&labels, false, false, None);
        assert_eq!(
            epilogue,
            "COPY --from=encore --chmod=0755 supervisor /encore/bin/supervisor\n\
             COPY --from=encore container.pb /encore/container.pb\n\
             WORKDIR /app\n\
             EXPOSE 8080\n\
             LABEL \"dev.encore.services\"=\"users\"\n\
             LABEL \"odd\"=\"a \\\"quoted\\\" \\\\ value\"\n\
             ENTRYPOINT [\"/encore/bin/supervisor\"]\n"
        );
    }

    #[test]
    fn an_image_that_runs_the_infra_proxy_carries_it() {
        let epilogue = epilogue(&BTreeMap::new(), false, true, None);
        assert!(
            epilogue.contains(
                "COPY --from=encore --chmod=0755 supervisor /encore/bin/supervisor\n\
                 COPY --from=encore --chmod=0755 infra-proxy /encore/bin/infra-proxy\n\
                 COPY --from=encore licenses/infra-proxy /encore/licenses/infra-proxy\n"
            ),
            "{epilogue}"
        );
    }

    #[test]
    fn a_python_service_s_image_holds_the_sdk_runtime() {
        let var = (
            "ENCORE_PYTHON_RUNTIME_DIR".to_string(),
            "/encore/runtimes/python".to_string(),
        );
        let epilogue = epilogue(&BTreeMap::new(), false, false, Some(&var));
        assert!(
            epilogue.contains(
                "COPY --from=encore runtimes/python /encore/runtimes/python\n\
                 ENV ENCORE_PYTHON_RUNTIME_DIR=/encore/runtimes/python\n"
            ),
            "{epilogue}"
        );
    }

    #[test]
    fn a_go_service_hosting_a_gateway_is_built_with_the_gateway_runtime() {
        let app = tempfile::tempdir().unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            hosts_gateway: true,
            named: Default::default(),
            ..go_service(app.path(), None)
        };
        let dockerfile = go_dockerfile(app.path(), "edge", &spec, "scratch", None).unwrap();
        assert!(
            dockerfile.contains("RUN CGO_ENABLED=1 go build -tags encore_gateway -o /out/edge ."),
            "{dockerfile}"
        );
    }

    /// A fixed [`DigestKey`], for the tests' digests.
    const KEY: DigestKey = DigestKey([7; 32]);

    /// The digest is no plain hash of the script, which anyone who can read it
    /// could test guesses of the values against: it is an HMAC with the
    /// machine's key, the same for the same values under one key and unlike
    /// under another.
    #[test]
    fn the_dotenv_digest_is_keyed_by_the_machine_s_key() {
        let vars: BTreeMap<String, String> = [("STRIPE_KEY".to_string(), "sk_1".to_string())]
            .into_iter()
            .collect();
        let env = super::super::BuildEnv::new(BTreeMap::new());
        let dotenv = Dotenv::new(&vars, &env, &KEY);
        let digest = dotenv.digest.clone().unwrap();

        use sha2::Digest;
        let plain = hex::encode(sha2::Sha256::digest(dotenv.script.as_bytes()));
        assert_ne!(digest, plain);
        let expected = hex::encode(ring::hmac::sign(
            &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[7; 32]),
            dotenv.script.as_bytes(),
        ));
        assert_eq!(digest, expected);

        assert_eq!(Dotenv::new(&vars, &env, &KEY).digest, Some(digest.clone()));
        let other = DigestKey([8; 32]);
        assert_ne!(Dotenv::new(&vars, &env, &other).digest, Some(digest));
    }

    /// The key is made once and kept, owner-only, so later builds' digests
    /// match; a file of the wrong length is replaced.
    #[test]
    fn the_digest_key_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("build").join("dotenv-digest.key");
        let made = DigestKey::kept_at(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), made.0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        assert_eq!(DigestKey::kept_at(&path).unwrap().0, made.0);

        std::fs::write(&path, b"short").unwrap();
        let replaced = DigestKey::kept_at(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), replaced.0);
        assert_ne!(replaced.0, made.0);
    }

    /// The key is kept in Encore's cache directory, and without one it is
    /// this process's alone: never kept in a directory others can write to,
    /// where whoever put a key first would know it.
    #[test]
    fn the_digest_key_is_kept_in_encore_s_cache_directory_or_nowhere() {
        // Encore's cache directory, as `encore_lib::paths::cache_dir` names
        // it: `encore` in the user's, or `$ENCORE_HOME/cache`.
        let cache = tempfile::tempdir().unwrap();
        let kept = DigestKey::kept_in(Some(cache.path()));
        let path = cache.path().join("build/dotenv-digest.key");
        assert_eq!(std::fs::read(&path).unwrap(), kept.0);
        assert_eq!(DigestKey::kept_in(Some(cache.path())).0, kept.0);

        // Read from no file: each is new.
        assert_ne!(DigestKey::kept_in(None).0, DigestKey::kept_in(None).0);
    }

    #[test]
    fn a_service_s_dotenv_values_are_a_script_the_client_s_environment_wins_over() {
        let vars: BTreeMap<String, String> = [
            ("GOFLAGS", "-mod=mod"),
            ("QUOTED", "it's $HOME"),
            ("SHELL_SET", "from the file"),
            ("not.a-name", "x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let env = super::super::BuildEnv::new(
            [("SHELL_SET".to_string(), "from the shell".to_string())]
                .into_iter()
                .collect(),
        );
        let dotenv = Dotenv::new(&vars, &env, &KEY);
        assert_eq!(
            dotenv.script,
            "[ -n \"${GOFLAGS+set}\" ] || export GOFLAGS='-mod=mod'\n\
             [ -n \"${QUOTED+set}\" ] || export QUOTED='it'\\''s $HOME'\n\
             [ -n \"${SHELL_SET+set}\" ] || export SHELL_SET='from the shell'\n"
        );
        assert_eq!(dotenv.skipped, ["not.a-name"]);
        assert_eq!(dotenv.digest.as_ref().map(String::len), Some(64));

        // Nothing to hand over: the steps are as they were.
        let none = Dotenv::new(&BTreeMap::new(), &env, &KEY);
        assert!(none.digest.is_none(), "{:?}", none.digest);
    }

    /// A deployer's `--build-env` values reach the steps as the `.env` files'
    /// do: in the secret's script, over the files', and in its digest, so a
    /// changed value runs the steps again.
    #[test]
    fn a_deployer_s_build_env_values_are_in_the_dotenv_script_and_its_digest() {
        use super::super::build_env_file::BuildEnvFile;
        let file = |key: &str| {
            BuildEnvFile::parse(
                format!("[all]\nAPI_URL = \"https://api\"\n[users]\nSTRIPE_KEY = \"{key}\"\n")
                    .as_bytes(),
            )
            .unwrap()
        };
        let dotenv: BTreeMap<String, String> = [("API_URL", "from-dotenv"), ("LOG", "debug")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let env = super::super::BuildEnv::new(BTreeMap::new());

        let files_alone = Dotenv::new(&dotenv, &env, &KEY);
        let with = Dotenv::new(&file("sk_1").over("users", dotenv.clone()), &env, &KEY);
        assert_eq!(
            with.script,
            "[ -n \"${API_URL+set}\" ] || export API_URL='https://api'\n\
             [ -n \"${LOG+set}\" ] || export LOG='debug'\n\
             [ -n \"${STRIPE_KEY+set}\" ] || export STRIPE_KEY='sk_1'\n"
        );
        assert_ne!(with.digest, files_alone.digest);
        let changed = Dotenv::new(&file("sk_2").over("users", dotenv.clone()), &env, &KEY);
        assert_ne!(changed.digest, with.digest);

        // A service the file gives only [all]'s values gets those alone.
        let other = Dotenv::new(&file("sk_1").over("billing", BTreeMap::new()), &env, &KEY);
        assert_eq!(
            other.script,
            "[ -n \"${API_URL+set}\" ] || export API_URL='https://api'\n"
        );
    }

    #[test]
    fn a_service_s_build_steps_source_its_dotenv_values_from_a_secret() {
        let app = tempfile::tempdir().unwrap();
        let spec = go_service(app.path(), None);
        let dockerfile =
            go_dockerfile(app.path(), "users", &spec, "scratch", Some("abc123")).unwrap();
        assert!(
            dockerfile.contains(
                "ARG ENCORE_DOTENV_DIGEST=abc123\n\
                 RUN --mount=type=secret,id=encore-dotenv,target=/run/secrets/encore-dotenv,required=true \
                 . /run/secrets/encore-dotenv && CGO_ENABLED=1 go build -o /out/users .\n"
            ),
            "{dockerfile}"
        );

        // A step with mounts of its own keeps them.
        std::fs::create_dir_all(app.path().join("users")).unwrap();
        std::fs::write(
            app.path().join("users").join("pyproject.toml"),
            "[project]\nname = \"users\"\n",
        )
        .unwrap();
        let mut python = spec.clone();
        python.build = BuildConfig::Python(encore_parser::ir::PythonBuild {});
        let dockerfile = python_dockerfile("users", &python, "python:3.14-slim", Some("abc123"));
        assert!(
            dockerfile.contains(
                "RUN --mount=from=ghcr.io/astral-sh/uv:0.13.5,source=/uv,target=/bin/uv \
                 --mount=type=secret,id=encore-dotenv,"
            ),
            "{dockerfile}"
        );
    }

    /// A Worker of a service, run from `entry`.
    fn worker(name: &str, entry: &str) -> encore_parser::ir::Worker {
        encore_parser::ir::Worker {
            name: name.into(),
            doc: None,
            entry: Some(entry.into()),
            run: encore_parser::ir::RunConfig::Custom(Default::default()),
            dev_hooks: Default::default(),
            args: Vec::new(),
            docker_entrypoint: None,
            instances: Default::default(),
            shutdown_timeout_ms: None,
        }
    }

    #[test]
    fn a_go_services_workers_are_built_beside_it() {
        let app = tempfile::tempdir().unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            workers: vec![worker("indexer", "./cmd/indexer")],
            ..go_service(app.path(), None)
        };
        let dockerfile = go_dockerfile(app.path(), "users", &spec, "scratch", None).unwrap();
        assert!(
            dockerfile.contains(
                "RUN CGO_ENABLED=1 go build -o /out/users . && \
                 CGO_ENABLED=1 go build -o /out/bin/indexer ./cmd/indexer"
            ),
            "{dockerfile}"
        );
        let command = worker_command("users", &spec, &spec.workers[0], None).unwrap();
        let process = packaging::known_worker_process("users", &spec, &spec.workers[0], command);
        assert_eq!(process.command, ["/app/users/bin/indexer"]);

        // Without a main process, the Workers alone.
        let spec = ServiceBuild {
            hooks: Default::default(),
            main: false,
            ..spec
        };
        let dockerfile = go_dockerfile(app.path(), "users", &spec, "scratch", None).unwrap();
        assert!(!dockerfile.contains("-o /out/users"), "{dockerfile}");
        assert!(dockerfile.contains("-o /out/bin/indexer"), "{dockerfile}");
    }

    #[test]
    fn a_python_service_runs_the_entry_its_run_names() {
        let app = tempfile::tempdir().unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::Python(Default::default()),
            lang: encore_parser::ir::ServiceLang::Python,
            python_entry: Some("-m orders.server".into()),
            args: Vec::new(),
            ..go_service(app.path(), None)
        };
        let process = packaging::known_service_process(
            "orders",
            service_command("orders", &spec, None).unwrap(),
            &spec,
        );
        assert_eq!(process.command, ["python", "-m", "orders.server"]);

        let spec = ServiceBuild {
            hooks: Default::default(),
            python_entry: Some("server.py".into()),
            args: Vec::new(),
            ..spec
        };
        let process = packaging::known_service_process(
            "orders",
            service_command("orders", &spec, None).unwrap(),
            &spec,
        );
        assert_eq!(process.command, ["python", "/app/orders/server.py"]);
    }

    #[test]
    fn a_rust_services_workers_are_its_bins() {
        let app = tempfile::tempdir().unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::Rust(encore_parser::ir::RustBuild::default()),
            workers: vec![worker("indexer", "indexer-bin")],
            ..go_service(app.path(), None)
        };
        let dockerfile =
            rust_dockerfile(app.path(), "users", &spec, "scratch", None, None).unwrap();
        assert!(
            dockerfile.contains("cp target/release/indexer-bin /out/bin/indexer"),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains("-executable ! -name indexer-bin | head -1)\" /out/users"),
            "{dockerfile}"
        );
    }

    #[test]
    fn a_rust_services_bin_is_the_binary_it_ships() {
        let app = tempfile::tempdir().unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::Rust(encore_parser::ir::RustBuild {
                bin: Some("server".into()),
            }),
            workers: vec![worker("indexer", "indexer-bin")],
            ..go_service(app.path(), None)
        };
        let dockerfile =
            rust_dockerfile(app.path(), "users", &spec, "scratch", None, None).unwrap();
        assert!(
            dockerfile.contains("cp target/release/server /out/users"),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains("cp target/release/indexer-bin /out/bin/indexer"),
            "{dockerfile}"
        );
        assert!(!dockerfile.contains("find target/release"), "{dockerfile}");
    }

    #[test]
    fn a_go_service_is_built_with_its_own_modules_go_version() {
        let app = tempfile::tempdir().unwrap();
        let spec = go_service(app.path(), None);
        std::fs::write(app.path().join("go.mod"), "module app\n\ngo 1.22\n").unwrap();
        let dockerfile = go_dockerfile(app.path(), "users", &spec, "scratch", None).unwrap();
        assert!(
            dockerfile.contains("FROM golang:1.22 AS build"),
            "{dockerfile}"
        );

        // A service that is its own module, nearer than the app's.
        std::fs::create_dir_all(&spec.root_dir).unwrap();
        std::fs::write(spec.root_dir.join("go.mod"), "module users\n\ngo 1.27.4\n").unwrap();
        let dockerfile = go_dockerfile(app.path(), "users", &spec, "scratch", None).unwrap();
        assert!(
            dockerfile.contains("FROM golang:1.27 AS build"),
            "{dockerfile}"
        );
    }

    #[test]
    fn a_go_service_is_built_into_its_own_root() {
        let app = tempfile::tempdir().unwrap();
        let spec = go_service(app.path(), None);
        let dockerfile = go_dockerfile(app.path(), "users", &spec, "scratch", None).unwrap();
        assert!(
            dockerfile.contains("RUN CGO_ENABLED=1 go build -o /out/users ."),
            "{dockerfile}"
        );
        assert!(
            dockerfile.contains("COPY --from=build /out/ /app/users/\n"),
            "{dockerfile}"
        );
        assert!(!dockerfile.contains("ENTRYPOINT"), "{dockerfile}");

        let process = packaging::known_service_process(
            "users",
            service_command("users", &spec, None).unwrap(),
            &spec,
        );
        assert_eq!(process.command, ["/app/users/users"]);
        assert_eq!(process.working_dir.as_deref(), Some("/app/users"));
    }

    /// TypeScript service `web` in a temporary app, with `package_json`, run
    /// on Bun if `bun`, with the Dockerfile and command buildx builds it into.
    fn ts_service_image(package_json: &str, bun: bool, ts_entry: bool) -> (String, Vec<String>) {
        ts_service_image_hosting(package_json, bun, ts_entry, false)
    }

    /// [`ts_service_image`], of a service hosting a gateway if `gateway`.
    fn ts_service_image_hosting(
        package_json: &str,
        bun: bool,
        ts_entry: bool,
        gateway: bool,
    ) -> (String, Vec<String>) {
        ts_service_image_with(&[("package.json", package_json)], bun, ts_entry, gateway)
    }

    /// [`ts_service_image_hosting`], of a service whose directory holds
    /// `files`, as (name, contents) pairs.
    fn ts_service_image_with(
        files: &[(&str, &str)],
        bun: bool,
        ts_entry: bool,
        gateway: bool,
    ) -> (String, Vec<String>) {
        let app = tempfile::tempdir().unwrap();
        let root_dir = app.path().join("web");
        std::fs::create_dir_all(&root_dir).unwrap();
        for (name, contents) in files {
            std::fs::write(root_dir.join(name), contents).unwrap();
        }
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::TypeScript(Default::default()),
            lang: encore_parser::ir::ServiceLang::TypeScript,
            root_dir,
            docker: None,
            ts_entry: ts_entry.then(|| app.path().join("entry.ts")),
            bun,
            routes: Vec::new(),
            hosts_gateway: gateway,
            named: Default::default(),
            workers: Vec::new(),
            main: true,
            python_entry: None,
            args: Vec::new(),
        };
        let bundle = HostBundle {
            workers: BTreeMap::new(),
            staging_rel: ".encore-buildx/web".into(),
            entry: Some("encore.main.mjs".into()),
        };
        let base = "node:24-trixie-slim";
        (
            dockerfile(app.path(), "web", &spec, base, Some(&bundle), None, None).unwrap(),
            service_command("web", &spec, Some(&bundle)).unwrap(),
        )
    }

    #[test]
    fn a_typescript_image_holds_the_sdk_runtime() {
        let (dockerfile, command) = ts_service_image("{}", false, false);
        assert!(dockerfile.contains(
            "COPY --from=encore runtimes/js/encore-runtime.node \
             /encore/runtimes/js/encore-runtime.node\n\
             ENV ENCORE_RUNTIME_LIB=/encore/runtimes/js/encore-runtime.node\n"
        ));
        assert!(!dockerfile.contains("encore-api.node"));
        assert!(!dockerfile.contains("encore-runtime-gateway.node"));
        assert!(!dockerfile.contains("oven/bun"));
        assert_eq!(command, ["node", "encore.main.mjs"]);

        // A framework service's decoder too.
        let (dockerfile, _) = ts_service_image("{}", false, true);
        assert!(
            dockerfile.contains("ENV ENCORE_API_RUNTIME_LIB=/encore/runtimes/js/encore-api.node")
        );
    }

    #[test]
    fn a_typescript_gateway_image_holds_the_runtime_s_gateway_variant() {
        let (dockerfile, command) = ts_service_image_hosting("{}", false, false, true);
        // Beside the runtime, which the SDK still loads where it is told.
        assert!(
            dockerfile.contains("ENV ENCORE_RUNTIME_LIB=/encore/runtimes/js/encore-runtime.node")
        );
        assert!(
            dockerfile.contains(
                "COPY --from=encore runtimes/js/encore-runtime-gateway.node \
                 /encore/runtimes/js/encore-runtime-gateway.node\n\
                 ENV ENCORE_GATEWAY_RUNTIME_LIB=/encore/runtimes/js/encore-runtime-gateway.node\n"
            ),
            "{dockerfile}"
        );
        assert_eq!(command, ["node", "encore.main.mjs"]);
    }

    #[test]
    fn a_typescript_service_installs_the_package_it_shares_with_the_app() {
        // No package.json of its own: the app's, with its lockfile.
        let app = tempfile::tempdir().unwrap();
        let root_dir = app.path().join("web");
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::write(app.path().join("package.json"), "{}").unwrap();
        std::fs::write(app.path().join("bun.lock"), "{}").unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::TypeScript(Default::default()),
            lang: encore_parser::ir::ServiceLang::TypeScript,
            root_dir,
            docker: None,
            ts_entry: None,
            bun: false,
            routes: Vec::new(),
            hosts_gateway: false,
            named: Default::default(),
            workers: Vec::new(),
            main: true,
            python_entry: None,
            args: Vec::new(),
        };
        let bundle = HostBundle {
            workers: BTreeMap::new(),
            staging_rel: ".encore-buildx/web".into(),
            entry: Some("encore.main.mjs".into()),
        };
        let dockerfile = dockerfile(
            app.path(),
            "web",
            &spec,
            "node:24-trixie-slim",
            Some(&bundle),
            None,
            None,
        )
        .unwrap();
        assert!(dockerfile.contains("COPY ./package.json ./\nCOPY ./bun.lock ./\n"));
        assert!(dockerfile.contains("RUN bun install --production"));
        assert!(!dockerfile.contains("web/package.json"));

        // Nor one in the app.
        std::fs::remove_file(app.path().join("package.json")).unwrap();
        assert!(matches!(
            super::dockerfile(
                app.path(),
                "web",
                &spec,
                "node:24-trixie-slim",
                Some(&bundle),
                None,
                None
            ),
            Err(BuildxError::NoPackageJson)
        ));
    }

    #[test]
    fn a_nonroot_runtime_image_installs_as_root_and_runs_as_nonroot() {
        let base = runtime_image::image("24", "3.14");
        let dockerfile = format!(
            "FROM golang:1 AS build\nRUN go build\nFROM {base}\nRUN npm ci\nCOPY x /app/\n"
        );
        assert_eq!(
            installs_as_root(&dockerfile, &base),
            format!(
                "FROM golang:1 AS build\nRUN go build\nFROM {base}\nUSER root\nRUN npm ci\n\
                 COPY x /app/\nUSER 65532:65532\n"
            )
        );
        // A `-root` runtime image, or any other base, runs as it says.
        for base in [
            "encoredotdev/runtime:node24-python3.14-root",
            "node:20-trixie-slim",
        ] {
            let dockerfile = format!("FROM {base}\nRUN npm ci\n");
            assert_eq!(installs_as_root(&dockerfile, base), dockerfile);
        }
    }

    #[test]
    fn a_typescript_service_on_bun_runs_on_bun() {
        // On a runtime image, which has Bun: nothing adds it.
        let (dockerfile, command) = ts_service_image("{}", true, false);
        // Installed with its own package manager.
        assert!(dockerfile.contains("RUN npm install --omit=dev"));
        assert!(!dockerfile.contains("/usr/local/bin/bun"));
        assert!(dockerfile.contains("ENV ENCORE_RUNTIME_LIB="));
        assert_eq!(command, ["bun", "encore.main.mjs"]);
    }

    #[test]
    fn a_typescript_service_managed_by_bun_runs_on_node() {
        let (dockerfile, command) =
            ts_service_image(r#"{ "packageManager": "bun@1.2.0" }"#, false, false);
        assert!(dockerfile.contains("RUN bun install --production"));
        assert!(!dockerfile.contains("/usr/local/bin/bun"));
        assert_eq!(command, ["node", "encore.main.mjs"]);
    }

    #[test]
    fn a_typescript_image_installs_the_pinned_package_manager_with_npm() {
        // npm is the image's own; nothing installs it, nor corepack.
        let (dockerfile, _) = ts_service_image("{}", false, false);
        assert!(!dockerfile.contains("corepack"), "{dockerfile}");
        assert!(!dockerfile.contains("npm install --global"), "{dockerfile}");
        assert!(
            dockerfile.contains("RUN npm install --omit=dev\n"),
            "{dockerfile}"
        );

        for (field, package, install) in [
            (
                "pnpm@9.1.0+sha512.0123abcdef",
                "pnpm@9.1.0",
                "RUN pnpm install --prod\n",
            ),
            (
                "pnpm@10.0.0-rc.1",
                "pnpm@10.0.0-rc.1",
                "RUN pnpm install --prod\n",
            ),
            // Yarn leaves out devDependencies as the others do, where it can
            // without a plugin: Yarn 1's flag, and Yarn 4's built-in focus.
            (
                "yarn@1.22.22",
                "yarn@1.22.22",
                "RUN yarn install --production=true\n",
            ),
            (
                "yarn@3.8.7",
                "@yarnpkg/cli-dist@3.8.7",
                "RUN yarn install\n",
            ),
            (
                "yarn@4.5.0+sha224.abc",
                "@yarnpkg/cli-dist@4.5.0",
                "RUN yarn workspaces focus --all --production\n",
            ),
        ] {
            let (dockerfile, _) = ts_service_image(
                &format!(r#"{{ "packageManager": "{field}" }}"#),
                false,
                false,
            );
            assert!(!dockerfile.contains("corepack"), "{dockerfile}");
            // Before package.json, so that its layer outlives edits to it.
            assert!(
                dockerfile.contains(&format!(
                    "WORKDIR /app/web\nRUN npm install --global --force {package}\n\
                     COPY web/package.json ./\n"
                )),
                "{dockerfile}"
            );
            assert!(dockerfile.contains(install), "{dockerfile}");
        }
    }

    #[test]
    fn yarn_installs_with_the_service_s_yarnrc_mounted() {
        let yarnrc = ("web/.yarnrc.yml", "");
        let mount = "--mount=type=bind,source=web/.yarnrc.yml,target=/app/web/.yarnrc.yml";
        let (dockerfile, _) = ts_service_image_with(
            &[
                ("package.json", r#"{ "packageManager": "yarn@4.5.0" }"#),
                (".yarnrc.yml", "nodeLinker: node-modules\n"),
            ],
            false,
            false,
            false,
        );
        // For the install only: it may hold a token, and isn't in the image.
        assert!(
            dockerfile.contains(&format!(
                "RUN {mount} yarn workspaces focus --all --production\n"
            )),
            "{dockerfile}"
        );
        assert!(
            !dockerfile.contains(&format!("COPY {}", yarnrc.0)),
            "{dockerfile}"
        );

        // None to mount.
        let (dockerfile, _) =
            ts_service_image(r#"{ "packageManager": "yarn@4.5.0" }"#, false, false);
        assert!(
            dockerfile.contains("RUN yarn workspaces focus --all --production\n"),
            "{dockerfile}"
        );
        // Nor for another manager.
        let (dockerfile, _) = ts_service_image_with(
            &[
                ("package.json", r#"{ "packageManager": "pnpm@10.0.0" }"#),
                (".yarnrc.yml", ""),
            ],
            false,
            false,
            false,
        );
        assert!(!dockerfile.contains(".yarnrc.yml"), "{dockerfile}");
    }

    #[test]
    fn a_typescript_package_manager_must_pin_an_exact_version() {
        let app = tempfile::tempdir().unwrap();
        for field in [
            "pnpm",
            "pnpm@",
            "pnpm@9",
            "pnpm@^9.1.0",
            "pnpm@latest",
            "yarn@1.22.22 && curl evil",
            "yarn@https://example.com/yarn.js",
        ] {
            std::fs::write(
                app.path().join("package.json"),
                serde_json::json!({ "packageManager": field }).to_string(),
            )
            .unwrap();
            let err = ts_package_manager(app.path()).unwrap_err();
            assert!(
                matches!(&err, BuildxError::PackageManagerVersion { field: f, .. } if f == field),
                "{field}: {err}"
            );
        }
        assert_eq!(
            ts_package_manager(app.path()).unwrap_err().to_string(),
            "package.json's \"packageManager\" is \"yarn@https://example.com/yarn.js\", which \
             names no exact version; pin one, such as \"yarn@1.2.3\""
        );

        // Bun's and npm's versions come with their images, and aren't checked.
        for (field, manager) in [
            ("bun", TsPackageManager::Bun),
            ("npm@latest", TsPackageManager::Npm),
        ] {
            std::fs::write(
                app.path().join("package.json"),
                serde_json::json!({ "packageManager": field }).to_string(),
            )
            .unwrap();
            assert_eq!(ts_package_manager(app.path()).unwrap(), manager);
        }
    }

    /// The Dockerfile of Rust service `users`, whose manifest is `manifest`,
    /// built with `integrations`.
    fn rust_service_dockerfile(
        manifest: &str,
        integrations: &[encore_lib::settings::Integration],
    ) -> String {
        let app = tempfile::tempdir().unwrap();
        let root_dir = app.path().join("users");
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::write(root_dir.join("Cargo.toml"), manifest).unwrap();
        let spec = ServiceBuild {
            hooks: Default::default(),
            build: BuildConfig::Rust(encore_parser::ir::RustBuild::default()),
            lang: encore_parser::ir::ServiceLang::Rust,
            root_dir,
            docker: None,
            ts_entry: None,
            bun: false,
            routes: Vec::new(),
            hosts_gateway: false,
            named: Default::default(),
            workers: Vec::new(),
            main: true,
            python_entry: None,
            args: Vec::new(),
        };
        let integrations = integrations.iter().copied().collect();
        let features = crate::daemon::rust::integrations_arg(&spec.root_dir, &integrations)
            .expect("the package depends on the SDK");
        dockerfile(
            app.path(),
            "users",
            &spec,
            "scratch",
            None,
            features.as_deref(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn a_rust_service_is_built_with_its_integrations() {
        use encore_lib::settings::Integration;
        let manifest = "[package]\nname = \"users\"\n[dependencies]\nencore-dev = \"1\"\n";
        let dockerfile = rust_service_dockerfile(manifest, &[Integration::Aws, Integration::Gcp]);
        assert!(
            dockerfile
                .contains("RUN cargo build --release --features=encore-dev/aws,encore-dev/gcp\n"),
            "{dockerfile}"
        );

        let dockerfile = rust_service_dockerfile(manifest, &[]);
        assert!(
            dockerfile.contains("RUN cargo build --release\n"),
            "{dockerfile}"
        );
    }

    #[test]
    fn a_rust_service_names_the_sdk_as_it_depends_on_it() {
        use encore_lib::settings::Integration;
        let manifest = "[package]\nname = \"users\"\n[dependencies]\nencore = { package = \"encore-dev\", version = \"1\" }\n";
        let dockerfile = rust_service_dockerfile(manifest, &[Integration::Aws]);
        assert!(
            dockerfile.contains("RUN cargo build --release --features=encore/aws\n"),
            "{dockerfile}"
        );
    }

    #[test]
    fn an_explicit_entrypoint_is_what_the_supervisor_runs() {
        let app = tempfile::tempdir().unwrap();
        let spec = go_service(
            app.path(),
            Some(encore_parser::ir::DockerConfig {
                base_image: None,
                entrypoint: Some(vec!["/app/users".into(), "--verbose".into()]),
            }),
        );
        let process = packaging::known_service_process(
            "users",
            service_command("users", &spec, None).unwrap(),
            &spec,
        );
        assert_eq!(process.command, ["/app/users/users", "--verbose"]);
    }

    /// A service's and its Workers' `args` end the commands the Dockerfile
    /// derives, and never a `start`.
    #[test]
    fn args_end_a_derived_command_and_not_an_explicit_one() {
        let app = tempfile::tempdir().unwrap();
        let mut indexer = worker("indexer", "./cmd/indexer");
        indexer.args = vec!["--once".into()];
        let spec = ServiceBuild {
            args: vec!["serve".into()],
            workers: vec![indexer],
            ..go_service(app.path(), None)
        };
        assert_eq!(
            service_command("users", &spec, None).unwrap(),
            ["/app/users", "serve"]
        );
        assert_eq!(
            worker_command("users", &spec, &spec.workers[0], None).unwrap(),
            ["/app/bin/indexer", "--once"]
        );

        let mut started = ServiceBuild {
            docker: Some(encore_parser::ir::DockerConfig {
                base_image: None,
                entrypoint: Some(vec!["/app/users".into(), "--verbose".into()]),
            }),
            ..spec
        };
        started.workers[0].docker_entrypoint = Some(vec!["/app/bin/indexer".into()]);
        assert_eq!(
            service_command("users", &started, None).unwrap(),
            ["/app/users", "--verbose"]
        );
        assert_eq!(
            worker_command("users", &started, &started.workers[0], None).unwrap(),
            ["/app/bin/indexer"]
        );
    }
}
