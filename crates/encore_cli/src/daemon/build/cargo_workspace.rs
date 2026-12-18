//! Building the Rust services of a cargo workspace with one `cargo build`.
//!
//! A Rust service built on its own runs a `cargo build` of its own. The
//! services of one workspace share its target directory, whose lock makes
//! their builds run one after another, and each build compiles again every
//! dependency its package's dependencies give other features: a build that
//! starts from no target directory, as a deployed one does, compiles the SDK
//! and all it depends on once for each such service. So the services of a
//! workspace that are built on this host are built by one
//! `cargo build -p <package>...`, which compiles each dependency once, with
//! the features all of them give it.
//!
//! Each of their binaries then has those features too. A service whose binary
//! must have only its own is left out of the workspace, or builds with a
//! `build.cmd` of its own. Built on their own too are services whose build
//! environments differ, which one build cannot run in, services whose
//! packages have binaries of the same name, which one target directory holds
//! only one of, and services with a cargo config or toolchain file of their
//! own, which a build in the workspace's root does not read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::process::Command;
use tokio::sync::OnceCell;

use super::{BuildEnv, BuildStatus, BuildTx, ServiceBuild, TaskCx};

/// The services of one workspace that one `cargo build` builds.
pub(super) struct Group {
    /// The workspace's root, which cargo runs in.
    dir: PathBuf,
    /// In the order of their names.
    members: Vec<Member>,
    /// What every member's build runs in, which is the same for all of them.
    env: BuildEnv,
    tx: BuildTx,
    /// The executables of each member's package, or why it failed, once the
    /// build has run.
    built: OnceCell<HashMap<String, Result<Vec<PathBuf>, String>>>,
}

struct Member {
    service: String,
    spec: ServiceBuild,
    /// The name of its package, which `-p` selects.
    package: String,
    /// Its package's manifest, canonical, which cargo's messages name.
    manifest: PathBuf,
    /// The features compiling the build's integrations into its runtime.
    features: Vec<String>,
}

/// The groups the Rust services among `services`, those built on this host,
/// are built in, by service name: the services of each workspace that build
/// in the same environment, but those built on their own. A workspace with
/// only one such service has no group.
pub(super) async fn plan<'a>(
    services: impl IntoIterator<Item = (&'a String, &'a ServiceBuild)>,
    cx: &TaskCx,
    tx: &BuildTx,
) -> HashMap<String, Arc<Group>> {
    let mut candidates: BTreeMap<_, Vec<(&String, &ServiceBuild)>> = BTreeMap::new();
    for (name, spec) in services {
        let encore_parser::ir::BuildConfig::Rust(_) = &spec.build else {
            continue;
        };
        // A service in a package's subdirectory is built as the package
        // above it is, which this does not select it by.
        if !spec.root_dir.join("Cargo.toml").is_file() {
            continue;
        }
        let Some(workspace) = crate::daemon::rust::workspace_manifest(&spec.root_dir) else {
            continue;
        };
        // Cargo and rustup read these from the directory they run in up,
        // so one in the service's directory, or between it and the
        // workspace's, applies to a build in it but not to one in the
        // workspace's.
        let own_config = spec
            .root_dir
            .ancestors()
            .take_while(|dir| Some(*dir) != workspace.parent())
            .any(|dir| {
                [
                    ".cargo/config.toml",
                    ".cargo/config",
                    "rust-toolchain.toml",
                    "rust-toolchain",
                ]
                .iter()
                .any(|file| dir.join(file).is_file())
            });
        if own_config {
            continue;
        }
        let dotenv = cx.dotenv.get(name).cloned().unwrap_or_default();
        candidates
            .entry((workspace, dotenv))
            .or_default()
            .push((name, spec));
    }

    let mut groups = HashMap::new();
    for ((workspace, dotenv), mut services) in candidates {
        if services.len() < 2 {
            continue;
        }
        services.sort_by_key(|(name, _)| *name);
        let dir = workspace
            .parent()
            .expect("a manifest is in a directory")
            .to_path_buf();
        let env = cx.env.with_dotenv(dotenv);
        // Without it, each builds on its own, and its build says what is
        // wrong with the workspace.
        let Some(packages) = metadata(&dir, &env).await else {
            continue;
        };
        let mut members: Vec<(&String, &ServiceBuild, &Package)> = services
            .into_iter()
            .filter_map(|(name, spec)| {
                let manifest = canonical(&spec.root_dir.join("Cargo.toml"));
                let package = packages
                    .iter()
                    .find(|p| canonical(&p.manifest_path) == manifest)?;
                Some((name, spec, package))
            })
            .collect();
        let mut bins: HashMap<&str, usize> = HashMap::new();
        for (_, _, package) in &members {
            for bin in package.bins() {
                *bins.entry(bin).or_default() += 1;
            }
        }
        members.retain(|(_, _, package)| package.bins().all(|bin| bins[bin] == 1));
        if members.len() < 2 {
            continue;
        }

        let mut grouped = Vec::new();
        for (name, spec, package) in members {
            let features =
                match crate::daemon::rust::integration_features(&spec.root_dir, &cx.integrations) {
                    Ok(features) => features,
                    Err(warning) => {
                        tx.service(name).errline(warning).await;
                        Vec::new()
                    }
                };
            grouped.push(Member {
                service: name.clone(),
                spec: spec.clone(),
                package: package.name.clone(),
                manifest: canonical(&package.manifest_path),
                features,
            });
        }
        let names: Vec<&str> = grouped.iter().map(|m| m.service.as_str()).collect();
        tx.status(format!(
            "==> building services {} with one cargo build in {}",
            names.join(", "),
            dir.display()
        ))
        .await;
        let group = Arc::new(Group {
            dir,
            members: grouped,
            env,
            tx: tx.clone(),
            built: OnceCell::new(),
        });
        for member in &group.members {
            groups.insert(member.service.clone(), Arc::clone(&group));
        }
    }
    groups
}

impl Group {
    /// The executables of service `name`'s package, or why it failed, once
    /// the group's build has run. The first member to ask runs it, which
    /// takes a permit of its own: a member must not hold one while it waits,
    /// or members holding every permit would wait for each other.
    pub(super) async fn built(&self, name: &str, cx: &TaskCx) -> Result<Vec<PathBuf>, String> {
        self.built
            .get_or_init(|| self.run(cx))
            .await
            .get(name)
            .cloned()
            .expect("asked by a member of the group")
    }

    /// Runs each member's `build.before`, in its fresh staging directory,
    /// then one `cargo build` of the members whose hook succeeded. Cargo's
    /// output goes to the first of them, each member's own diagnostics to
    /// it. One that fails fails them all, as one cargo build stops at it.
    async fn run(&self, cx: &TaskCx) -> HashMap<String, Result<Vec<PathBuf>, String>> {
        let _permit = Arc::clone(&cx.sem)
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        let mut results = HashMap::new();
        let mut building = Vec::new();
        for member in &self.members {
            let tx = self.tx.service(&member.service);
            tx.state(BuildStatus::Building, None).await;
            let dest = cx.release.join(&member.service);
            match super::prepare(&member.service, &member.spec, &dest, &self.env, cx, &tx).await {
                Ok(()) => building.push(member),
                Err(reason) => {
                    results.insert(member.service.clone(), Err(reason));
                }
            }
        }
        let Some(lead) = building.first() else {
            return results;
        };
        let names: Vec<&str> = building.iter().map(|m| m.service.as_str()).collect();
        let names = names.join(", ");
        for member in &building[1..] {
            self.tx
                .service(&member.service)
                .status(format!(
                    "built by one cargo build of {names}, whose output is {}'s",
                    lead.service
                ))
                .await;
        }

        let mut args = vec![
            "build".to_string(),
            "--release".to_string(),
            "--message-format=json".to_string(),
        ];
        let mut features: Vec<&str> = Vec::new();
        for member in &building {
            args.extend(["-p".to_string(), member.package.clone()]);
            features.extend(member.features.iter().map(String::as_str));
        }
        features.sort_unstable();
        features.dedup();
        if !features.is_empty() {
            args.push(format!("--features={}", features.join(",")));
        }
        let routes: HashMap<PathBuf, (String, BuildTx)> = building
            .iter()
            .map(|m| {
                let route = (m.service.clone(), self.tx.service(&m.service));
                (m.manifest.clone(), route)
            })
            .collect();
        let lead_tx = self.tx.service(&lead.service);
        let fail = |reason: String| {
            building
                .iter()
                .map(|m| (m.service.clone(), Err(reason.clone())))
                .collect::<Vec<_>>()
        };

        let read = |mut lines: super::strategy::CargoStdout| async move {
            let mut executables: HashMap<String, Vec<PathBuf>> = HashMap::new();
            let mut erred: HashSet<String> = HashSet::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(built) = crate::daemon::rust::BuiltBinary::from_message(&line) {
                    if let Some((service, _)) = routes.get(&canonical(&built.manifest_path)) {
                        executables
                            .entry(service.clone())
                            .or_default()
                            .push(built.executable);
                    }
                } else if let Some(diagnostic) = Diagnostic::from_message(&line) {
                    let route = routes.get(&canonical(&diagnostic.manifest_path));
                    if let (Some((service, _)), true) = (route, diagnostic.error) {
                        erred.insert(service.clone());
                    }
                    let tx = route.map_or(&lead_tx, |(_, tx)| tx);
                    tx.out(Vec::new(), diagnostic.rendered.into_bytes()).await;
                }
            }
            (executables, erred)
        };
        let ran = super::strategy::run_cargo(
            &self.env,
            &self.dir,
            &args,
            self.tx.service(&lead.service),
            &cx.cancel,
            read,
        )
        .await;
        match ran {
            Err(e) => results.extend(fail(format!("build failed: {e}"))),
            Ok((status, (mut executables, _))) if status.success() => {
                for member in &building {
                    let built = executables.remove(&member.service).unwrap_or_default();
                    results.insert(member.service.clone(), Ok(built));
                }
            }
            Ok((status, (_, erred))) => {
                let code = status.code().unwrap_or(1);
                for member in &building {
                    let reason = if erred.contains(&member.service) {
                        format!(
                            "build failed: it does not compile (the cargo build of {names} \
                             exited with code {code})"
                        )
                    } else {
                        format!("build failed: the cargo build of {names} exited with code {code}")
                    };
                    results.insert(member.service.clone(), Err(reason));
                }
            }
        }
        results
    }
}

/// A package of a workspace, as `cargo metadata` describes it.
#[derive(serde::Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}

#[derive(serde::Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

impl Package {
    /// The names of its binaries, which cargo writes to the target directory
    /// under them.
    fn bins(&self) -> impl Iterator<Item = &str> {
        self.targets
            .iter()
            .filter(|t| t.kind.iter().any(|k| k == "bin"))
            .map(|t| t.name.as_str())
    }
}

/// The packages of the workspace in `dir`; `None` when cargo cannot say.
async fn metadata(dir: &Path, env: &BuildEnv) -> Option<Vec<Package>> {
    #[derive(serde::Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    let mut cmd = Command::new("cargo");
    env.apply(&mut cmd);
    let out = cmd
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let metadata: Metadata = serde_json::from_slice(&out.stdout).ok()?;
    Some(metadata.packages)
}

/// A diagnostic of rustc's, as cargo's `--message-format=json` reports it.
struct Diagnostic {
    /// The manifest of the package it is about.
    manifest_path: PathBuf,
    error: bool,
    rendered: String,
}

impl Diagnostic {
    fn from_message(line: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Message {
            reason: String,
            #[serde(default)]
            manifest_path: PathBuf,
            message: Option<Inner>,
        }
        #[derive(serde::Deserialize)]
        struct Inner {
            level: String,
            rendered: Option<String>,
        }
        let msg: Message = serde_json::from_str(line).ok()?;
        if msg.reason != "compiler-message" {
            return None;
        }
        let inner = msg.message?;
        Some(Self {
            manifest_path: msg.manifest_path,
            error: inner.level == "error",
            rendered: inner.rendered?,
        })
    }
}

/// `path` with its links resolved, as cargo and the parser may each give a
/// manifest's path through a different one.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use encore_lib::settings::Integration;
    use tokio::sync::{Semaphore, mpsc};
    use tokio_util::sync::CancellationToken;

    use super::super::{BuildStatus as Status, build_message};
    use super::*;

    /// A workspace in `dir` of a stand-in for the SDK, `encore-dev`, with an
    /// `aws` feature, and of `packages`: each a name and what its manifest
    /// holds after its `[package]`. Each package's binary prints its name and
    /// whether the SDK has `aws`.
    fn workspace(dir: &Path, packages: &[(&str, &str)]) {
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let mut members = vec!["\"sdk\"".to_string()];
        members.extend(packages.iter().map(|(name, _)| format!("\"{name}\"")));
        write(
            dir.join("Cargo.toml"),
            &format!(
                "[workspace]\nresolver = \"3\"\nmembers = [{}]\n",
                members.join(", ")
            ),
        );
        write(
            dir.join("sdk/Cargo.toml"),
            "[package]\nname = \"encore-dev\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             [lib]\nname = \"encore\"\n[features]\naws = []\n",
        );
        write(
            dir.join("sdk/src/lib.rs"),
            "pub fn aws() -> bool { cfg!(feature = \"aws\") }\n",
        );
        for (name, rest) in packages {
            write(
                dir.join(name).join("Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{rest}"
                ),
            );
            write(
                dir.join(name).join("src/main.rs"),
                &if rest.contains("[dependencies]") {
                    format!("fn main() {{ println!(\"{name} aws={{}}\", encore::aws()); }}\n")
                } else {
                    "fn main() {}\n".to_string()
                },
            );
        }
    }

    /// Depends on the SDK stand-in through `as_name`, by which its library is
    /// `encore` either way.
    fn sdk_dep(as_name: &str) -> String {
        let rename = if as_name == "encore-dev" {
            String::new()
        } else {
            "package = \"encore-dev\", ".to_string()
        };
        format!("[dependencies]\n{as_name} = {{ {rename}path = \"../sdk\" }}\n")
    }

    fn service(root_dir: PathBuf) -> ServiceBuild {
        ServiceBuild {
            build: encore_parser::ir::BuildConfig::Rust(encore_parser::ir::RustBuild { bin: None }),
            hooks: Default::default(),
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
        }
    }

    /// A service of the workspace built by a `build.cmd` of its own.
    fn custom(root_dir: PathBuf) -> ServiceBuild {
        ServiceBuild {
            build: encore_parser::ir::BuildConfig::Custom(encore_parser::ir::CustomCmd {
                cmd: vec!["make".to_string()],
                ..Default::default()
            }),
            ..service(root_dir)
        }
    }

    fn task_cx(
        dir: &Path,
        integrations: BTreeSet<Integration>,
        dotenv: HashMap<String, BTreeMap<String, String>>,
    ) -> TaskCx {
        TaskCx {
            sem: Arc::new(Semaphore::new(1)),
            platform: Arc::new(String::new()),
            integrations: Arc::new(integrations),
            app_root: dir.to_path_buf(),
            release: dir.join("dist/release"),
            env: BuildEnv::default(),
            dotenv: Arc::new(dotenv),
            app_has_sql: false,
            metrics: Default::default(),
            reqctx_fields: Default::default(),
            app_configs: Default::default(),
            gateways_with_code: Default::default(),
            gateway_cors: Default::default(),
            gateway_paths: Default::default(),
            gateway_csrf: Default::default(),
            worker_subscriptions: Default::default(),
            topics: Default::default(),
            cargo_groups: Default::default(),
            cancel: CancellationToken::new(),
        }
    }

    /// A build-level handle whose messages are kept for [`output`].
    fn channel() -> (
        BuildTx,
        mpsc::Receiver<Result<super::super::BuildMessage, tonic::Status>>,
    ) {
        let (tx, rx) = mpsc::channel(4096);
        (BuildTx::root(tx), rx)
    }

    /// What was written for each service ("" for the build) and the reason
    /// each failed.
    fn output(
        mut rx: mpsc::Receiver<Result<super::super::BuildMessage, tonic::Status>>,
    ) -> (HashMap<String, String>, HashMap<String, String>) {
        let (mut out, mut failed) = (HashMap::<String, String>::new(), HashMap::new());
        while let Ok(item) = rx.try_recv() {
            match item.unwrap().msg {
                Some(build_message::Msg::Output(o)) => {
                    let text = out.entry(o.service).or_default();
                    text.push_str(&String::from_utf8_lossy(&o.stdout));
                    text.push_str(&String::from_utf8_lossy(&o.stderr));
                }
                Some(build_message::Msg::ServiceState(s)) if s.status == Status::Failed as i32 => {
                    failed.insert(s.service, s.detail.unwrap_or_default());
                }
                _ => {}
            }
        }
        (out, failed)
    }

    fn names(groups: &HashMap<String, Arc<Group>>) -> BTreeMap<String, Vec<String>> {
        groups
            .iter()
            .map(|(name, group)| {
                let members = group.members.iter().map(|m| m.service.clone()).collect();
                (name.clone(), members)
            })
            .collect()
    }

    #[tokio::test]
    async fn the_services_of_a_workspace_are_built_together_but_those_that_cannot_be() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        workspace(
            &ws,
            &[
                ("a", ""),
                ("b", ""),
                ("custom", ""),
                ("other-env", ""),
                ("own-config", ""),
                ("toolchain", ""),
                // Its binary has the name of `b`'s.
                ("clash", "[[bin]]\nname = \"b\"\npath = \"src/main.rs\"\n"),
            ],
        );
        // A package of a workspace of its own.
        let alone = dir.path().join("alone");
        workspace(&alone, &[("c", "")]);
        // Packages in the workspace's directory that are not its members: one
        // it excludes, and one that is a workspace of its own.
        let mut manifest = std::fs::read_to_string(ws.join("Cargo.toml")).unwrap();
        manifest.push_str("exclude = [\"excluded\"]\n");
        std::fs::write(ws.join("Cargo.toml"), manifest).unwrap();
        for (name, extra) in [("excluded", ""), ("nested", "[workspace]\n")] {
            let package = ws.join(name);
            std::fs::create_dir_all(package.join("src")).unwrap();
            std::fs::write(
                package.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{extra}"
                ),
            )
            .unwrap();
            std::fs::write(package.join("src/main.rs"), "fn main() {}\n").unwrap();
        }
        std::fs::create_dir_all(ws.join("own-config/.cargo")).unwrap();
        std::fs::write(ws.join("own-config/.cargo/config.toml"), "").unwrap();
        std::fs::write(
            ws.join("toolchain/rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable\"\n",
        )
        .unwrap();
        // Packages of no workspace.
        for name in ["d", "e"] {
            let package = dir.path().join("plain").join(name);
            std::fs::create_dir_all(package.join("src")).unwrap();
            std::fs::write(
                package.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            )
            .unwrap();
            std::fs::write(package.join("src/main.rs"), "fn main() {}\n").unwrap();
        }

        let specs = [
            ("a", service(ws.join("a"))),
            ("b", service(ws.join("b"))),
            ("clash", service(ws.join("clash"))),
            ("custom", custom(ws.join("custom"))),
            ("other-env", service(ws.join("other-env"))),
            ("c", service(alone.join("c"))),
        ]
        .map(|(name, spec)| (name.to_string(), spec));
        let dotenv = HashMap::from([(
            "other-env".to_string(),
            BTreeMap::from([("RUSTFLAGS".to_string(), "-Dwarnings".to_string())]),
        )]);
        let cx = task_cx(dir.path(), BTreeSet::new(), dotenv);
        let (tx, rx) = channel();
        let groups = plan(specs.iter().map(|(n, s)| (n, s)), &cx, &tx).await;
        // `b` and `clash` share a binary's name, so only `a` is left of
        // them, and with no other to build with, it builds on its own.
        assert_eq!(names(&groups), BTreeMap::new());

        let specs = [
            ("a", service(ws.join("a"))),
            ("b", service(ws.join("b"))),
            ("custom", custom(ws.join("custom"))),
            ("other-env", service(ws.join("other-env"))),
            ("own-config", service(ws.join("own-config"))),
            ("toolchain", service(ws.join("toolchain"))),
            ("excluded", service(ws.join("excluded"))),
            ("nested", service(ws.join("nested"))),
            ("c", service(alone.join("c"))),
            ("d", service(dir.path().join("plain/d"))),
            ("e", service(dir.path().join("plain/e"))),
        ]
        .map(|(name, spec)| (name.to_string(), spec));
        let groups = plan(specs.iter().map(|(n, s)| (n, s)), &cx, &tx).await;
        let ab = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            names(&groups),
            BTreeMap::from([("a".to_string(), ab.clone()), ("b".to_string(), ab)])
        );
        drop(tx);
        let (out, _) = output(rx);
        assert!(
            out[""].contains(&format!(
                "==> building services a, b with one cargo build in {}",
                ws.display()
            )),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn one_cargo_build_builds_each_service_with_the_integrations_named_as_it_names_the_sdk() {
        let dir = tempfile::tempdir().unwrap();
        workspace(
            dir.path(),
            &[("a", &sdk_dep("encore-dev")), ("b", &sdk_dep("encore"))],
        );
        let specs = ["a", "b"].map(|name| (name.to_string(), service(dir.path().join(name))));
        let cx = task_cx(
            dir.path(),
            BTreeSet::from([Integration::Aws]),
            HashMap::new(),
        );
        let (tx, rx) = channel();
        let groups = plan(specs.iter().map(|(n, s)| (n, s)), &cx, &tx).await;
        for name in ["a", "b"] {
            let built = groups[name].built(name, &cx).await.unwrap();
            let [exe] = built.as_slice() else {
                panic!("{name} built {built:?}");
            };
            let ran = std::process::Command::new(exe).output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&ran.stdout),
                format!("{name} aws=true\n")
            );
            assert!(cx.release.join(name).is_dir(), "{name}'s staging directory");
        }
        drop(tx);
        let (out, failed) = output(rx);
        assert!(failed.is_empty(), "{failed:?}");
        assert!(
            out["b"].contains("built by one cargo build of a, b, whose output is a's"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn a_service_that_does_not_compile_fails_the_cargo_build_it_shares() {
        let dir = tempfile::tempdir().unwrap();
        let dep = sdk_dep("encore");
        workspace(dir.path(), &[("a", &dep), ("b", &dep), ("c", &dep)]);
        std::fs::write(dir.path().join("b/src/main.rs"), "fn main() { nope(); }\n").unwrap();
        let mut specs =
            ["a", "b", "c"].map(|name| (name.to_string(), service(dir.path().join(name))));
        // `c`'s build.before fails, so the cargo build is of `a` and `b`.
        specs[2].1.hooks.prebuild = Some(encore_parser::ir::BuildHook {
            command: "exit 3".to_string(),
            env: Default::default(),
        });
        let cx = task_cx(dir.path(), BTreeSet::new(), HashMap::new());
        let (tx, rx) = channel();
        let groups = plan(specs.iter().map(|(n, s)| (n, s)), &cx, &tx).await;
        let a = groups["a"].built("a", &cx).await.unwrap_err();
        let b = groups["b"].built("b", &cx).await.unwrap_err();
        let c = groups["c"].built("c", &cx).await.unwrap_err();
        assert_eq!(
            a,
            "build failed: the cargo build of a, b exited with code 101"
        );
        assert_eq!(
            b,
            "build failed: it does not compile (the cargo build of a, b exited with code 101)"
        );
        assert!(
            c.contains("build.before hook of service \"c\" failed"),
            "{c}"
        );
        drop(tx);
        let (out, _) = output(rx);
        // The error is in `b`'s output, cargo's in `a`'s.
        assert!(out["b"].contains("cannot find function `nope`"), "{out:?}");
        assert!(!out["a"].contains("cannot find function `nope`"), "{out:?}");
    }
}
