//! The Rust SDK's (`encore-dev`) features, shared by the build/run/test strategies.
//!
//! The SDK compiles only the infrastructure providers its features name (see
//! `sdk/rs/encore/Cargo.toml`): `local` for what `encore run` and `encore test`
//! provide, a cloud for each deploy target. Cargo names a dependency's features
//! through the name the package depends on it by, and refuses a feature of a
//! dependency the package does not have, so that name is read from the
//! service's manifest first.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use encore_lib::settings::Integration;
use toml_edit::{DocumentMut, Item};

/// The Rust SDK's package name. Its library is still `encore`.
pub(crate) const SDK_PACKAGE: &str = "encore-dev";

/// The Rust SDK's feature compiling in `integration`.
pub(crate) fn feature(integration: Integration) -> &'static str {
    match integration {
        Integration::Aws => "aws",
        Integration::Gcp => "gcp",
    }
}

/// The `--features` argument enabling the Rust SDK's `features` for the
/// package in `root_dir`; `None` when it does not depend on `encore-dev` directly,
/// or its manifest cannot be read (and cargo will say why).
pub(crate) fn features_arg(root_dir: &Path, features: &[&str]) -> Option<String> {
    let dep = encore_dependency(root_dir)?;
    let features: Vec<String> = features.iter().map(|f| format!("{dep}/{f}")).collect();
    Some(format!("--features={}", features.join(",")))
}

/// The `--features` argument compiling `integrations` into the runtime of
/// the package in `root_dir`, as `encore build` does natively and in a
/// container; none without integrations. `Err` is the warning to give when
/// the package does not depend on `encore-dev` directly, so its own features
/// choose.
pub(crate) fn integrations_arg(
    root_dir: &Path,
    integrations: &BTreeSet<Integration>,
) -> Result<Option<String>, String> {
    let features = integration_features(root_dir, integrations)?;
    Ok((!features.is_empty()).then(|| format!("--features={}", features.join(","))))
}

/// The features compiling `integrations` into the runtime of the package in
/// `root_dir`, each named through the name it depends on the SDK by
/// (`encore-dev/aws`): what [`integrations_arg`] enables, with its warning.
pub(crate) fn integration_features(
    root_dir: &Path,
    integrations: &BTreeSet<Integration>,
) -> Result<Vec<String>, String> {
    if integrations.is_empty() {
        return Ok(Vec::new());
    }
    let Some(dep) = encore_dependency(root_dir) else {
        let integrations: Vec<String> = integrations.iter().map(ToString::to_string).collect();
        return Err(format!(
            "warning: this service does not depend on the Rust SDK \
             (`encore-dev`) directly, so its runtime will be built with the integrations \
             enabled by its own features rather than {}",
            integrations.join(", ")
        ));
    };
    Ok(integrations
        .iter()
        .map(|&i| format!("{dep}/{}", feature(i)))
        .collect())
}

/// The name the package in `root_dir` depends on the Rust SDK, the
/// `encore-dev` package, by.
pub(crate) fn encore_dependency(root_dir: &Path) -> Option<String> {
    let manifest = read(&root_dir.join("Cargo.toml"))?;
    let package = manifest.get("package")?.as_table_like()?;
    // Found lazily: only a dependency inherited from it needs it.
    let mut workspace = None;
    let mut workspace_dep = |key: &str| -> Option<Item> {
        let ws = workspace.get_or_insert_with(|| {
            let explicit = package
                .get("workspace")
                .and_then(Item::as_str)
                .map(|path| root_dir.join(path).join("Cargo.toml"));
            explicit
                .or_else(|| workspace_manifest(root_dir))
                .and_then(|path| read(&path))
        });
        ws.as_ref()?
            .get("workspace")?
            .get("dependencies")?
            .get(key)
            .cloned()
    };

    let mut tables: Vec<&Item> = manifest.get("dependencies").into_iter().collect();
    if let Some(targets) = manifest.get("target").and_then(Item::as_table_like) {
        tables.extend(targets.iter().filter_map(|(_, t)| t.get("dependencies")));
    }
    for table in tables {
        let Some(table) = table.as_table_like() else {
            continue;
        };
        for (key, dep) in table.iter() {
            let inherited = dep
                .get("workspace")
                .and_then(Item::as_bool)
                .unwrap_or(false);
            let renamed = |dep: &Item| {
                dep.get("package")
                    .and_then(Item::as_str)
                    .map(str::to_string)
            };
            let package_name = if inherited {
                workspace_dep(key).and_then(|d| renamed(&d))
            } else {
                renamed(dep)
            };
            if package_name.as_deref().unwrap_or(key) == SDK_PACKAGE {
                return Some(key.to_string());
            }
        }
    }
    None
}

/// The manifest of the workspace `root_dir` is in, as cargo finds it: the
/// nearest `Cargo.toml` at or above it with a `[workspace]` table.
pub(crate) fn workspace_manifest(root_dir: &Path) -> Option<PathBuf> {
    root_dir
        .ancestors()
        .map(|dir| dir.join("Cargo.toml"))
        .find(|path| read(path).is_some_and(|m| m.get("workspace").is_some()))
}

/// A binary cargo built, as an artifact message of its
/// `--message-format=json` output reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltBinary {
    /// The binary target's name: its `[[bin]]`'s, or the package's for the
    /// default one.
    pub name: String,
    /// The executable cargo wrote, in its target directory.
    pub executable: PathBuf,
    /// The manifest of the package the binary is of.
    pub manifest_path: PathBuf,
}

impl BuiltBinary {
    /// The binary the line `line` of cargo's JSON output reports built, if
    /// it is an artifact message for one: not for a library or a build
    /// script, nor any other message.
    pub(crate) fn from_message(line: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Message {
            reason: String,
            #[serde(default)]
            target: Option<Target>,
            #[serde(default)]
            executable: Option<PathBuf>,
            #[serde(default)]
            manifest_path: PathBuf,
        }
        #[derive(serde::Deserialize)]
        struct Target {
            #[serde(default)]
            name: String,
            #[serde(default)]
            kind: Vec<String>,
        }
        let msg: Message = serde_json::from_str(line).ok()?;
        let target = msg.target?;
        if msg.reason != "compiler-artifact" || !target.kind.iter().any(|k| k == "bin") {
            return None;
        }
        Some(Self {
            name: target.name,
            executable: msg.executable?,
            manifest_path: msg.manifest_path,
        })
    }
}

/// The binary `cargo run` runs in the package in `root_dir` when it is
/// given none and the package has several: its `default-run`.
pub(crate) fn default_run(root_dir: &Path) -> Option<String> {
    let manifest = read(&root_dir.join("Cargo.toml"))?;
    Some(
        manifest
            .get("package")?
            .get("default-run")?
            .as_str()?
            .to_string(),
    )
}

fn read(path: &Path) -> Option<DocumentMut> {
    std::fs::read_to_string(path).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(dir: &Path, manifest: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    }

    #[test]
    fn a_binary_is_read_from_its_artifact_message() {
        let bin = r#"{"reason":"compiler-artifact","package_id":"path+file:///app/svc#0.1.0","manifest_path":"/app/svc/Cargo.toml","target":{"kind":["bin"],"crate_types":["bin"],"name":"svc","src_path":"/app/svc/src/main.rs"},"filenames":["/app/target/debug/svc"],"executable":"/app/target/debug/svc","fresh":true}"#;
        assert_eq!(
            BuiltBinary::from_message(bin),
            Some(BuiltBinary {
                name: "svc".to_string(),
                executable: PathBuf::from("/app/target/debug/svc"),
                manifest_path: PathBuf::from("/app/svc/Cargo.toml"),
            })
        );
        for other in [
            r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"svc"},"executable":null}"#,
            r#"{"reason":"compiler-artifact","target":{"kind":["custom-build"],"name":"build-script-build"},"executable":null}"#,
            r#"{"reason":"build-finished","success":true}"#,
            "warning: not json",
        ] {
            assert_eq!(BuiltBinary::from_message(other), None, "{other}");
        }
    }

    #[test]
    fn a_packages_default_run_is_read_from_its_manifest() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), "[package]\nname = \"svc\"\n");
        assert_eq!(default_run(dir.path()), None);
        package(
            dir.path(),
            "[package]\nname = \"svc\"\ndefault-run = \"server\"\n",
        );
        assert_eq!(default_run(dir.path()).as_deref(), Some("server"));
    }

    #[test]
    fn a_direct_dependency_is_named_as_depended_on() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            "[package]\nname = \"svc\"\n[dependencies]\nencore-dev = { path = \"../sdk\" }\n",
        );
        assert_eq!(encore_dependency(dir.path()).as_deref(), Some("encore-dev"));
        assert_eq!(
            features_arg(dir.path(), &["aws", "local"]).as_deref(),
            Some("--features=encore-dev/aws,encore-dev/local")
        );
    }

    #[test]
    fn a_renamed_dependency_is_named_by_its_rename() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            "[package]\nname = \"svc\"\n[dependencies]\nencore = { package = \"encore-dev\", version = \"1\" }\n",
        );
        assert_eq!(encore_dependency(dir.path()).as_deref(), Some("encore"));
    }

    #[test]
    fn a_target_dependency_counts() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            "[package]\nname = \"svc\"\n[target.'cfg(unix)'.dependencies]\nencore-dev = \"1\"\n",
        );
        assert_eq!(encore_dependency(dir.path()).as_deref(), Some("encore-dev"));
    }

    #[test]
    fn a_workspace_dependency_is_looked_up_in_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            "[workspace]\nmembers = [\"svc\"]\n[workspace.dependencies]\nsdk = { package = \"encore-dev\", path = \"sdk\" }\nencore-dev = { path = \"other\", package = \"not-encore\" }\n",
        );
        let svc = dir.path().join("svc");
        package(
            &svc,
            "[package]\nname = \"svc\"\n[dependencies]\nencore-dev = { workspace = true }\nsdk = { workspace = true }\n",
        );
        assert_eq!(encore_dependency(&svc).as_deref(), Some("sdk"));
    }

    #[test]
    fn a_dev_dependency_or_none_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            "[package]\nname = \"svc\"\n[dependencies]\naxum = \"0.7\"\n[dev-dependencies]\nencore-dev = \"1\"\n",
        );
        assert_eq!(encore_dependency(dir.path()), None);
        assert_eq!(features_arg(dir.path(), &["local"]), None);
    }

    #[test]
    fn integrations_are_features_of_the_sdk_dependency() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            "[package]\nname = \"svc\"\n[dependencies]\nsdk = { package = \"encore-dev\", version = \"1\" }\n",
        );
        let all = BTreeSet::from(Integration::ALL);
        assert_eq!(
            integrations_arg(dir.path(), &all),
            Ok(Some("--features=sdk/aws,sdk/gcp".to_string()))
        );
        assert_eq!(integrations_arg(dir.path(), &BTreeSet::new()), Ok(None));

        // Without a direct dependency there is only the warning.
        package(dir.path(), "[package]\nname = \"svc\"\n");
        let warning = integrations_arg(dir.path(), &all).unwrap_err();
        assert!(
            warning.contains("rather than cloud:aws, cloud:gcp"),
            "{warning}"
        );
        assert_eq!(integrations_arg(dir.path(), &BTreeSet::new()), Ok(None));
    }

    #[test]
    fn a_virtual_manifest_or_none_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(encore_dependency(dir.path()), None);
        package(
            dir.path(),
            "[workspace]\nmembers = []\n[dependencies]\nencore-dev = \"1\"\n",
        );
        assert_eq!(encore_dependency(dir.path()), None);
    }
}
