//! Coordinated crates.io release of the Rust SDK and its internal dependencies.
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::{Args, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::BuildError;

const PACKAGES: &[&str] = &[
    "encore-postgres-protocol",
    "encore-tokio-postgres",
    "encore-postgres-native-tls",
    "encore-postgres-rustls",
    "encore-os",
    "encore-appconfig",
    "encore-runtimecfg",
    "encore-macros",
    "encore-redis-commands",
    "encore-pubsub-filter",
    "encore-miniredis",
    "encore-sqlproxy",
    "encore-clickhouse",
    "encore-nsq",
    "encore-telemetry",
    "encore-reqauth",
    "encore-call-signing",
    "encore-pubsub-push",
    "encore-runtime-proxy",
    "encore-gateway",
    "encore-sdk-core",
    "encore-sdk-core-gateway",
    "encore-dev",
];

#[derive(Args)]
pub struct RustReleaseArgs {
    #[command(subcommand)]
    command: ReleaseCommand,
}

#[derive(Subcommand)]
enum ReleaseCommand {
    /// Print package names and manifest versions in publication order.
    Plan,
    /// Package the SDK for smoke fixtures, which compile the crates themselves.
    Package {
        /// Encore development version, including optional v prefix.
        #[arg(long)]
        version: String,
    },
    /// Verify all package archives and a standalone SDK consumer; never upload.
    Validate {
        /// Encore release version, including optional v prefix.
        #[arg(long)]
        version: String,
    },
}

#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    version: String,
    publish: Option<Vec<String>>,
    #[serde(default)]
    dependencies: Vec<Dependency>,
    #[serde(default)]
    manifest_path: PathBuf,
    source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
    path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleasePackage {
    name: String,
    version: String,
}

fn error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn cargo(repo: &Path) -> Command {
    let mut command = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(repo);
    command
}

fn checked(command: &mut Command) -> io::Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(error(format!(
            "{} failed: {status}",
            command.get_program().to_string_lossy()
        )));
    }
    Ok(())
}

fn output(command: &mut Command) -> io::Result<Vec<u8>> {
    let result = command.stderr(Stdio::inherit()).output()?;
    if !result.status.success() {
        return Err(error(format!(
            "{} failed: {}",
            command.get_program().to_string_lossy(),
            result.status
        )));
    }
    Ok(result.stdout)
}

fn metadata(repo: &Path, no_deps: bool) -> io::Result<Metadata> {
    let mut command = cargo(repo);
    command.args(["metadata", "--locked", "--format-version=1"]);
    if no_deps {
        command.arg("--no-deps");
    }
    serde_json::from_slice(&output(&mut command)?).map_err(io::Error::other)
}

fn plan(metadata: &Metadata, names: &[&str]) -> io::Result<Vec<ReleasePackage>> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for name in names {
        let matches: Vec<_> = metadata
            .packages
            .iter()
            .filter(|p| p.name == *name)
            .collect();
        let [package] = matches.as_slice() else {
            return Err(error(format!("Missing or ambiguous package: {name}")));
        };
        if !seen.insert(*name) {
            return Err(error(format!("Duplicate release package: {name}")));
        }
        if package
            .publish
            .as_ref()
            .is_some_and(|registries| !registries.iter().any(|r| r == "crates-io"))
        {
            return Err(error(format!(
                "Package cannot publish to crates.io: {name}"
            )));
        }
        semver::Version::parse(&package.version).map_err(io::Error::other)?;
        for dependency in &package.dependencies {
            if dependency.path.is_some()
                && dependency.kind.as_deref() != Some("dev")
                && (dependency.name == *name || !seen.contains(dependency.name.as_str()))
            {
                return Err(error(format!(
                    "{name} depends on {}, which must appear earlier in the release plan",
                    dependency.name
                )));
            }
        }
        result.push(ReleasePackage {
            name: package.name.clone(),
            version: package.version.clone(),
        });
    }
    Ok(result)
}

fn plan_tsv(packages: &[ReleasePackage]) -> String {
    packages
        .iter()
        .map(|p| format!("{}\t{}\n", p.name, p.version))
        .collect()
}

fn consumer_manifest(packages: &[ReleasePackage]) -> String {
    let mut manifest = String::from(
        "[package]\nname = \"encore-release-consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[workspace]\n[dependencies]\npgvector = { version = \"0.4\", features = [\"postgres\"] }\n",
    );
    for p in packages {
        match p.name.as_str() {
            "encore-dev" => {
                manifest += &format!(
                    "encore-dev = {{ version = \"={}\", features = [\"protobuf\", \"gateway\"] }}\n",
                    p.version
                )
            }
            "encore-tokio-postgres" | "encore-postgres-native-tls" => {
                manifest += &format!(
                    "\"{}\" = {{ package = \"{}\", version = \"={}\" }}\n",
                    p.name.trim_start_matches("encore-"),
                    p.name,
                    p.version
                )
            }
            _ => (),
        }
    }
    manifest += "\n[patch.crates-io]\n";
    for p in packages {
        manifest += &format!(
            "\"{}\" = {{ path = \"../packages/{}-{}\" }}\n",
            p.name, p.name, p.version
        );
    }
    manifest
}

fn check_consumer_sources(metadata: &Metadata, archives: &Path, project: &Path) -> io::Result<()> {
    for package in &metadata.packages {
        match &package.source {
            Some(source) if source.starts_with("registry+") => (),
            None if package.manifest_path.starts_with(archives) => (),
            None if package.manifest_path == project.join("Cargo.toml") => (),
            _ => {
                return Err(error(format!(
                    "Consumer resolved {} outside the archives/registry",
                    package.name
                )));
            }
        }
    }
    Ok(())
}

// Read Cargo's normalized manifest, so inherited fields and dependency aliases
// are exactly those shipped in the verified archive.
fn upload_metadata(root: &Path) -> io::Result<Value> {
    let manifest: Value = toml_edit::de::from_str(&fs::read_to_string(root.join("Cargo.toml"))?)
        .map_err(io::Error::other)?;
    let package = &manifest["package"];
    let mut result = json!({
        "name": package["name"], "vers": package["version"],
        "deps": [], "features": manifest.get("features").cloned().unwrap_or(json!({})),
        "badges": manifest.get("badges").cloned().unwrap_or(json!({}))
    });
    for field in ["authors", "keywords", "categories"] {
        result[field] = package.get(field).cloned().unwrap_or(json!([]));
    }
    for field in [
        "description",
        "documentation",
        "homepage",
        "license",
        "repository",
        "links",
    ] {
        result[field] = package[field].clone();
    }
    result["license_file"] = package["license-file"].clone();
    result["rust_version"] = package["rust-version"].clone();
    result["readme"] = Value::Null;
    result["readme_file"] = Value::Null;
    if let Some(readme) = package["readme"].as_str() {
        result["readme"] = json!(fs::read_to_string(root.join(readme))?);
        result["readme_file"] = json!(readme);
    }
    let mut deps = Vec::new();
    add_dependencies(&manifest, None, &mut deps)?;
    if let Some(targets) = manifest["target"].as_object() {
        for (target, table) in targets {
            add_dependencies(table, Some(target), &mut deps)?;
        }
    }
    // Cargo exposes optional dependencies as implicit features unless an
    // explicit feature or a dep: reference suppresses that implicit feature.
    let features = result["features"]
        .as_object_mut()
        .ok_or_else(|| error("Invalid features table"))?;
    let explicit_deps: HashSet<String> = features
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|value| value.strip_prefix("dep:"))
        .map(str::to_owned)
        .collect();
    for dep in &deps {
        if dep["optional"] == true {
            let alias = dep["explicit_name_in_toml"]
                .as_str()
                .or_else(|| dep["name"].as_str())
                .unwrap();
            if !features.contains_key(alias) && !explicit_deps.contains(alias) {
                features.insert(alias.to_owned(), json!([format!("dep:{alias}")]));
            }
        }
    }
    result["deps"] = json!(deps);
    Ok(result)
}

fn add_dependencies(table: &Value, target: Option<&str>, deps: &mut Vec<Value>) -> io::Result<()> {
    for (section, kind) in [
        ("dependencies", "normal"),
        ("build-dependencies", "build"),
        ("dev-dependencies", "dev"),
    ] {
        if let Some(entries) = table[section].as_object() {
            for (alias, dep) in entries {
                let req = dep
                    .as_str()
                    .or_else(|| dep["version"].as_str())
                    .ok_or_else(|| error(format!("Missing registry version for {alias}")))?;
                semver::VersionReq::parse(req).map_err(io::Error::other)?;
                if ["path", "git", "registry", "registry-index"]
                    .iter()
                    .any(|key| dep.get(key).is_some())
                {
                    return Err(error(format!(
                        "Non-crates.io dependency in normalized archive: {alias}"
                    )));
                }
                deps.push(json!({
                    "name": dep.get("package").and_then(Value::as_str).unwrap_or(alias),
                    "version_req": req,
                    "features": dep.get("features").cloned().unwrap_or(json!([])),
                    "optional": dep.get("optional").cloned().unwrap_or(json!(false)),
                    "default_features": dep.get("default-features").cloned().unwrap_or(json!(true)),
                    "target": target, "kind": kind, "registry": null,
                    "explicit_name_in_toml": if dep.get("package").is_some() { Some(alias) } else { None },
                }));
            }
        }
    }
    Ok(())
}

fn bundle(
    repo: &Path,
    packages: &[ReleasePackage],
    extracted: &Path,
    artifacts: &Path,
) -> io::Result<()> {
    let source_sha = String::from_utf8(output(
        Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", "HEAD"]),
    )?)
    .map_err(io::Error::other)?;
    let mut entries = Vec::new();
    let mut files = vec!["manifest.json".to_owned()];
    for p in packages {
        let archive = format!("{}-{}.crate", p.name, p.version);
        let metadata = upload_metadata(&extracted.join(format!("{}-{}", p.name, p.version)))?;
        if metadata["name"] != p.name || metadata["vers"] != p.version {
            return Err(error("Archive identity differs from release plan"));
        }
        let sha256 = format!("{:x}", Sha256::digest(fs::read(artifacts.join(&archive))?));
        entries.push(json!({"archive": archive, "sha256": sha256, "metadata": metadata}));
        files.push(archive);
    }
    fs::write(
        artifacts.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1, "source_sha": source_sha.trim(), "packages": entries
        }))?,
    )?;
    let archive = artifacts.join("rust-sdk.tar.gz");
    checked(
        Command::new("tar")
            // Do not add macOS AppleDouble metadata files to the portable bundle.
            .env("COPYFILE_DISABLE", "1")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(artifacts)
            .args(files),
    )?;
    crate::checksum::write(&archive)
}

fn package(
    repo: &Path,
    target: &Path,
    packages: &[ReleasePackage],
    verify: bool,
) -> io::Result<()> {
    let artifacts = target.join("rust-release");
    if artifacts.exists() {
        fs::remove_dir_all(&artifacts)?;
    }
    fs::create_dir_all(&artifacts)?;
    fs::write(artifacts.join("plan.tsv"), plan_tsv(packages))?;
    let mut command = cargo(repo);
    command
        .env("CARGO_TARGET_DIR", target)
        .args(["package", "--locked", "--allow-dirty"]);
    for p in packages {
        command.args(["-p", &p.name]);
    }
    if !verify {
        command.arg("--no-verify");
    }
    checked(&mut command)?;

    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    let archives = root.join("packages");
    // Keep archives beside the consumer, outside its workspace ownership.
    let project = root.join("project");
    fs::create_dir_all(&archives)?;
    fs::create_dir_all(project.join("src"))?;
    for p in packages {
        let file = format!("{}-{}.crate", p.name, p.version);
        fs::copy(target.join("package").join(&file), artifacts.join(&file))?;
        checked(
            Command::new("tar")
                .arg("-xzf")
                .arg(artifacts.join(file))
                .arg("-C")
                .arg(&archives),
        )?;
    }
    if !verify {
        return bundle(repo, packages, &archives, &artifacts);
    }
    fs::write(project.join("Cargo.toml"), consumer_manifest(packages))?;
    fs::write(
        project.join("src/lib.rs"),
        r#"
use encore::storage::postgres::{Database, types::ToSql};
use postgres_native_tls::MakeTlsConnector;
use tokio_postgres::{tls::MakeTlsConnect, Socket};
pub static DB: Database = Database::new("release-check");
pub fn vector_parameter(value: &pgvector::Vector) -> &(dyn ToSql + Sync) { value }
fn assert_tls<T: MakeTlsConnect<Socket>>() {}
pub fn tls_compatibility() { assert_tls::<MakeTlsConnector>(); }
"#,
    )?;
    checked(
        cargo(&project)
            .arg("check")
            .env("PROTOC", "/nonexistent/protoc")
            .env("CARGO_TARGET_DIR", target.join("rust-release-consumer")),
    )?;
    check_consumer_sources(&metadata(&project, false)?, &archives, &project)?;
    bundle(repo, packages, &archives, &artifacts)
}

// Change only package identities and dependency requirements, preserving aliases,
// features, paths, workspace inheritance, and target-specific dependency tables.
fn version_manifest(text: &str, names: &HashSet<&str>, version: &str) -> io::Result<String> {
    use toml_edit::{DocumentMut, Item, TableLike, value};

    fn dependencies(table: &mut dyn TableLike, names: &HashSet<&str>, version: &str) {
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(deps) = table.get_mut(section).and_then(Item::as_table_like_mut) {
                for (alias, dep) in deps.iter_mut() {
                    if let Some(detail) = dep.as_table_like_mut() {
                        // Inherited requirements are rewritten in workspace.dependencies.
                        if detail.get("workspace").and_then(Item::as_bool) == Some(true) {
                            continue;
                        }
                        // Cargo drops path-only dev dependencies when packaging.
                        // Adding a version would turn self/test dependencies into
                        // registry requirements before their first publication.
                        if section == "dev-dependencies"
                            && detail.get("path").is_some()
                            && detail.get("version").is_none()
                        {
                            continue;
                        }
                        let name = detail
                            .get("package")
                            .and_then(Item::as_str)
                            .unwrap_or(&alias);
                        if names.contains(name) {
                            detail.insert("version", value(format!("={version}")));
                        }
                    } else if names.contains(alias.get()) {
                        *dep = value(format!("={version}"));
                    }
                }
            }
        }
    }

    let mut doc = text.parse::<DocumentMut>().map_err(io::Error::other)?;
    if let Some(package) = doc.get_mut("package").and_then(Item::as_table_like_mut)
        && package
            .get("name")
            .and_then(Item::as_str)
            .is_some_and(|n| names.contains(n))
    {
        package.insert("version", value(version));
    }
    dependencies(doc.as_table_mut(), names, version);
    if let Some(workspace) = doc.get_mut("workspace").and_then(Item::as_table_like_mut) {
        dependencies(workspace, names, version);
    }
    if let Some(targets) = doc.get_mut("target").and_then(Item::as_table_like_mut) {
        for (_, target) in targets.iter_mut() {
            if let Some(table) = target.as_table_like_mut() {
                dependencies(table, names, version);
            }
        }
    }
    Ok(doc.to_string())
}

fn release_version(input: &str) -> io::Result<String> {
    let version = semver::Version::parse(input.strip_prefix('v').unwrap_or(input))
        .map_err(io::Error::other)?;
    if !version.build.is_empty() {
        return Err(error("release versions must not contain build metadata"));
    }
    Ok(version.to_string())
}

fn stage_release(
    repo: &Path,
    names: &HashSet<&str>,
    version: &str,
) -> io::Result<tempfile::TempDir> {
    // Preserve HEAD for bundle provenance and Cargo's VCS metadata. Never edit
    // the caller's manifests/lockfile, and do not include uncommitted sources.
    let temporary = tempfile::tempdir()?;
    let staged = temporary.path().join("source");
    checked(
        Command::new("git")
            .args(["clone", "--quiet", "--shared", "--no-checkout"])
            .arg(repo)
            .arg(&staged),
    )?;
    let sha = String::from_utf8(output(
        Command::new("git")
            .current_dir(repo)
            .args(["rev-parse", "HEAD"]),
    )?)
    .map_err(io::Error::other)?;
    checked(Command::new("git").current_dir(&staged).args([
        "checkout",
        "--quiet",
        "--detach",
        sha.trim(),
    ]))?;
    let tracked = output(
        Command::new("git")
            .current_dir(&staged)
            .args(["ls-files", "-z"]),
    )?;
    for name in tracked.split(|b| *b == 0).filter(|b| !b.is_empty()) {
        let path = staged.join(std::str::from_utf8(name).map_err(io::Error::other)?);
        if path.file_name().is_some_and(|name| name == "Cargo.toml") {
            let old = fs::read_to_string(&path)?;
            let new = version_manifest(&old, names, version)?;
            if old != new {
                fs::write(path, new)?;
            }
        }
    }
    // Update local package identities while retaining locked external versions.
    checked(cargo(&staged).args(["update", "--workspace"]))?;
    Ok(temporary)
}

/// Where validation builds the staged copy: `CARGO_TARGET_DIR` when it names
/// a directory, as CI does so that it can cache the dependencies' builds
/// across runs (crates.io's build the same wherever the copy is), else the
/// copy's own `target/`, which goes with it.
fn validation_target(staged: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| staged.join("target"))
}

fn package_release(repo: &Path, input: &str, verify: bool) -> io::Result<()> {
    let version = release_version(input)?;
    let names = PACKAGES.iter().copied().collect();
    let temporary = stage_release(repo, &names, &version)?;
    let staged = temporary.path().join("source");
    let packages = plan(&metadata(&staged, true)?, PACKAGES)?;
    if packages.iter().any(|p| p.version != version) {
        return Err(error(
            "Rust release package version differs from release version",
        ));
    }
    let target = validation_target(&staged);
    package(&staged, &target, &packages, verify)?;
    let destination = repo.join("target/rust-release");
    fs::create_dir_all(&destination)?;
    for name in ["rust-sdk.tar.gz", "rust-sdk.tar.gz.sha256", "plan.tsv"] {
        fs::copy(
            target.join("rust-release").join(name),
            destination.join(name),
        )?;
    }
    Ok(())
}

pub fn run(repo: &Path, args: &RustReleaseArgs) -> Result<(), BuildError> {
    match args.command {
        ReleaseCommand::Plan => print!("{}", plan_tsv(&plan(&metadata(repo, true)?, PACKAGES)?)),
        ReleaseCommand::Package { ref version } => package_release(repo, version, false)?,
        ReleaseCommand::Validate { ref version } => package_release(repo, version, true)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str) -> ReleasePackage {
        ReleasePackage {
            name: name.into(),
            version: "0.1.0".into(),
        }
    }

    #[test]
    fn aligned_manifest_preserves_dependency_options_and_external_versions() {
        let text = r#"
[package]
name = "encore-dev"
version.workspace = true
[dependencies]
encore-os = "0.1"
serde = "1"
renamed = { package = "encore-sdk-core", version = "0.1", path = "../core", optional = true, features = ["protobuf"] }
inherited = { workspace = true }
[build-dependencies.encore-os]
version = "0.1"
path = "../os"
[dev-dependencies]
encore-dev = { path = ".", features = ["test"] }
encore-sdk-core = { version = "0.1", path = "../core" }
[target.'cfg(unix)'.dependencies]
encore-os = { version = "0.1", path = "../os", default-features = false }
[workspace.dependencies]
inherited = { package = "encore-os", version = "0.1", path = "../os" }
"#;
        let names = HashSet::from(["encore-dev", "encore-os", "encore-sdk-core"]);
        let updated = version_manifest(text, &names, "2.0.0-alpha.9").unwrap();
        let doc: Value = toml_edit::de::from_str(&updated).unwrap();
        assert_eq!(doc["package"]["version"], "2.0.0-alpha.9");
        assert_eq!(doc["dependencies"]["encore-os"], "=2.0.0-alpha.9");
        assert_eq!(doc["dependencies"]["serde"], "1");
        assert_eq!(
            doc["dev-dependencies"]["encore-dev"],
            json!({"path": ".", "features": ["test"]})
        );
        let renamed = &doc["dependencies"]["renamed"];
        assert_eq!(renamed["version"], "=2.0.0-alpha.9");
        assert_eq!(renamed["package"], "encore-sdk-core");
        assert_eq!(renamed["path"], "../core");
        assert_eq!(renamed["optional"], true);
        assert_eq!(renamed["features"], json!(["protobuf"]));
        assert_eq!(doc["dependencies"]["inherited"], json!({"workspace": true}));
        for dep in [
            &doc["build-dependencies"]["encore-os"],
            &doc["dev-dependencies"]["encore-sdk-core"],
            &doc["target"]["cfg(unix)"]["dependencies"]["encore-os"],
            &doc["workspace"]["dependencies"]["inherited"],
        ] {
            assert_eq!(dep["version"], "=2.0.0-alpha.9");
        }
        assert_eq!(
            doc["target"]["cfg(unix)"]["dependencies"]["encore-os"]["default-features"],
            false
        );
        assert_eq!(
            version_manifest(&updated, &names, "2.0.0-alpha.9").unwrap(),
            updated
        );
    }

    #[test]
    fn release_version_accepts_channels_and_rejects_invalid_identity() {
        for v in [
            "2.0.0-alpha.9",
            "2.0.0-beta.1",
            "2.0.0-nightly.20261020",
            "2.0.0",
        ] {
            assert_eq!(release_version(&format!("v{v}")).unwrap(), v);
            assert_eq!(release_version(v).unwrap(), v);
        }
        for v in ["", "2.0", "v2.0.0+sha", "v2.0.0-alpha.01"] {
            assert!(release_version(v).is_err());
        }
    }

    #[test]
    fn staged_checkout_resolves_aligned_prereleases_without_modifying_source() {
        let original = tempfile::tempdir().unwrap();
        let repo = original.path();
        fs::write(
            repo.join("Cargo.toml"),
            r#"
[workspace]
members = ["core", "sdk"]
resolver = "2"
[workspace.dependencies]
core-alias = { package = "example-core", version = "0.1.0", path = "core" }
"#,
        )
        .unwrap();
        for (dir, name, deps) in [
            ("core", "example-core", ""),
            (
                "sdk",
                "example-sdk",
                "[dependencies]\ncore-alias.workspace = true\n",
            ),
        ] {
            fs::create_dir_all(repo.join(dir).join("src")).unwrap();
            fs::write(repo.join(dir).join("src/lib.rs"), "").unwrap();
            fs::write(
                repo.join(dir).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{deps}"
                ),
            )
            .unwrap();
        }
        checked(cargo(repo).args(["generate-lockfile", "--offline"])).unwrap();
        checked(
            Command::new("git")
                .current_dir(repo)
                .args(["init", "--quiet"]),
        )
        .unwrap();
        checked(Command::new("git").current_dir(repo).args(["add", "."])).unwrap();
        checked(Command::new("git").current_dir(repo).args([
            "-c",
            "user.name=Release Test",
            "-c",
            "user.email=release@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ]))
        .unwrap();
        let original_lock = fs::read(repo.join("Cargo.lock")).unwrap();
        // Uncommitted changes must not sneak into the release.
        fs::write(repo.join("core/src/lib.rs"), "uncommitted").unwrap();
        let names = HashSet::from(["example-core", "example-sdk"]);
        let staged = stage_release(repo, &names, "2.0.0-alpha.9").unwrap();
        let source = staged.path().join("source");
        let data = metadata(&source, false).unwrap();
        assert!(data.packages.iter().all(|p| p.version == "2.0.0-alpha.9"));
        assert_eq!(
            fs::read_to_string(source.join("core/src/lib.rs")).unwrap(),
            ""
        );
        assert_eq!(fs::read(repo.join("Cargo.lock")).unwrap(), original_lock);
        assert!(
            fs::read_to_string(repo.join("core/Cargo.toml"))
                .unwrap()
                .contains("0.1.0")
        );
    }

    #[test]
    fn upload_metadata_preserves_aliases_targets_features_and_readme() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("README.md"), "Package readme").unwrap();
        fs::write(
            root.path().join("Cargo.toml"),
            r#"
[package]
name = "example"
version = "1.2.3"
readme = "README.md"
license = "MIT"
rust-version = "1.85"
[features]
default = ["dep:alias"]
[dependencies.alias]
package = "real-name"
version = "0.1"
optional = true
default-features = false
features = ["special"]
[dependencies.implicit]
version = "1"
optional = true
[target.'cfg(unix)'.build-dependencies]
builder = "2"
[dev-dependencies]
tester = "3"
"#,
        )
        .unwrap();
        let meta = upload_metadata(root.path()).unwrap();
        assert_eq!(meta["name"], "example");
        assert_eq!(meta["vers"], "1.2.3");
        assert_eq!(meta["readme"], "Package readme");
        assert_eq!(meta["rust_version"], "1.85");
        assert_eq!(meta["authors"], json!([]));
        assert_eq!(meta["features"]["default"], json!(["dep:alias"]));
        assert!(meta["features"].get("alias").is_none());
        assert_eq!(meta["features"]["implicit"], json!(["dep:implicit"]));
        let deps = meta["deps"].as_array().unwrap();
        let dep = deps.iter().find(|d| d["name"] == "real-name").unwrap();
        assert_eq!(dep["explicit_name_in_toml"], "alias");
        assert_eq!(dep["optional"], true);
        assert_eq!(dep["default_features"], false);
        assert_eq!(dep["features"], json!(["special"]));
        let dep = deps.iter().find(|d| d["name"] == "builder").unwrap();
        assert_eq!(dep["target"], "cfg(unix)");
        assert_eq!(dep["kind"], "build");
        assert!(
            deps.iter()
                .any(|d| d["name"] == "tester" && d["kind"] == "dev")
        );
        for dep in [
            json!({"version":"1", "path":"../local"}),
            json!({"git":"https://example.com"}),
            json!({"version":"1", "registry":"private"}),
        ] {
            assert!(
                add_dependencies(&json!({"dependencies":{"bad":dep}}), None, &mut vec![]).is_err()
            );
        }
    }

    #[test]
    fn plan_rejects_missing_unpublishable_and_unordered_dependencies() {
        let mut data: Metadata = serde_json::from_str(r#"{"packages":[
          {"name":"first","version":"0.1.0","publish":null},
          {"name":"second","version":"0.1.0","publish":null,"dependencies":[{"name":"first","path":"/first","kind":null}]}
        ]}"#).unwrap();
        assert_eq!(
            plan(&data, &["first", "second"]).unwrap(),
            vec![package("first"), package("second")]
        );
        for names in [&["second", "first"][..], &["missing"], &["first", "first"]] {
            assert!(plan(&data, names).is_err());
        }
        data.packages[0].publish = Some(vec![]);
        assert!(plan(&data, &["first"]).is_err());
        data.packages[0].publish = Some(vec!["private".into()]);
        assert!(plan(&data, &["first"]).is_err());
    }

    #[test]
    fn plan_rejects_missing_transitive_optional_and_build_dependencies() {
        for dependency in [
            json!({"name": "leaf", "path": "/leaf", "kind": null}),
            json!({"name": "leaf", "path": "/leaf", "kind": null, "optional": true}),
            json!({"name": "leaf", "path": "/leaf", "kind": "build"}),
            json!({"name": "leaf", "path": "/leaf", "kind": null, "target": "cfg(windows)"}),
        ] {
            let data: Metadata = serde_json::from_value(json!({"packages": [
                {"name": "leaf", "version": "0.1.0", "publish": null},
                {"name": "middle", "version": "0.1.0", "publish": null,
                 "dependencies": [dependency]},
                {"name": "sdk", "version": "0.1.0", "publish": null,
                 "dependencies": [{"name": "middle", "path": "/middle", "kind": null}]}
            ]}))
            .unwrap();
            let err = plan(&data, &["middle", "sdk"]).unwrap_err();
            assert!(err.to_string().contains("middle depends on leaf"), "{err}");
            assert_eq!(
                plan(&data, &["leaf", "middle", "sdk"]).unwrap(),
                vec![package("leaf"), package("middle"), package("sdk")]
            );
        }
    }

    #[test]
    fn consumer_manifest_uses_only_archives_and_registry_dependencies() {
        let packages = PACKAGES
            .iter()
            .map(|name| package(name))
            .collect::<Vec<_>>();
        let manifest: toml_edit::DocumentMut = consumer_manifest(&packages).parse().unwrap();
        assert_eq!(
            manifest["patch"]["crates-io"].as_table().unwrap().len(),
            PACKAGES.len()
        );
        let features = manifest["dependencies"]["encore-dev"]["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(features, ["protobuf", "gateway"]);
        assert_eq!(
            manifest["dependencies"]["tokio-postgres"]["package"].as_str(),
            Some("encore-tokio-postgres")
        );
        let mut metadata: Metadata = serde_json::from_str(r#"{"packages":[{"name":"first","version":"0.1.0","manifest_path":"/archives/first/Cargo.toml","source":null}]}"#).unwrap();
        check_consumer_sources(&metadata, Path::new("/archives"), Path::new("/consumer")).unwrap();
        metadata.packages[0].manifest_path = "/checkout/first/Cargo.toml".into();
        assert!(
            check_consumer_sources(&metadata, Path::new("/archives"), Path::new("/consumer"))
                .is_err()
        );
        metadata.packages[0].source = Some("git+https://example.com/repo".into());
        assert!(
            check_consumer_sources(&metadata, Path::new("/archives"), Path::new("/consumer"))
                .is_err()
        );
    }
}
