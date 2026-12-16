//! Produce portable SDK packages in staging, then check a clean installation:
//! `@encore.dev/sdk`, `@encore.dev/framework`, the TypeScript API Framework,
//! and `@encore.dev/frontend`, the runtime of the generated Gateway Clients.
//! None carries a native module: the CLI distribution ships the SDK's and the
//! API Framework's (`runtimes/js/`) and points apps at them, and the frontend
//! package is plain JavaScript.
use std::{fs, path::Path, process::Command};

use clap::Args;
use serde_json::{Value, json};

use crate::{
    BuildError, BuildTsRuntimeArgs, compile_native_module, copy_dir_all, log, run, typedefs,
};

const INFRA: &str = "sdk/ts/infra";
const API: &str = "sdk/ts-api/api";
const FRONTEND: &str = "sdk/frontend";
const NAPI: &str = "internal/runtime/napi";

pub(crate) fn command() -> Command {
    // Windows installs npm as a batch shim; Command needs its extension.
    Command::new(if cfg!(windows) { "npm.cmd" } else { "npm" })
}

#[derive(Args)]
pub(crate) struct PackNpmArgs {
    /// SDK release version, with an optional v prefix (for example v2.0.0-alpha.1).
    #[arg(long)]
    version: String,
    /// Build the native runtime used to generate bindings in release mode.
    #[arg(long)]
    release: bool,
    /// Directory for the npm tarballs.
    #[arg(long, default_value = "dist/npm")]
    output: std::path::PathBuf,
}

pub(crate) fn pack(repo: &Path, args: &PackNpmArgs) -> Result<(), BuildError> {
    let version = release_version(&args.version)?;
    let staging = tempfile::tempdir()?;
    let root = staging.path();
    // Only tracked package sources: never inherit stale dist, node_modules,
    // generated wrappers, or native libraries from a developer's checkout.
    let files = Command::new("git")
        .current_dir(repo)
        .args(["ls-files", "-z", "--", INFRA, API, FRONTEND])
        .output()?;
    if !files.status.success() {
        return Err(BuildError::CommandFailed(
            "git ls-files".into(),
            files.status,
        ));
    }
    for file in files.stdout.split(|b| *b == 0).filter(|b| !b.is_empty()) {
        let name = std::str::from_utf8(file).map_err(|e| BuildError::Npm(e.to_string()))?;
        let dest = root.join(name);
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::copy(repo.join(name), dest)?;
    }

    let defs = root.join("typedefs.ndjson");
    let runtime_version = format!("v{version}");
    // The gateway variant's: the plain runtime's functions and its gateway
    // functions, which `@encore.dev/sdk/gateway` calls. The packaged loader
    // picks the variant at runtime.
    let gateway = true;
    compile_native_module(
        repo,
        root,
        &defs,
        &BuildTsRuntimeArgs {
            release: args.release,
            version: runtime_version.clone(),
            no_gateway: !gateway,
        },
        gateway,
    )?;
    let ndjson = fs::read_to_string(&defs)?;
    if ndjson.trim().is_empty() {
        return Err(BuildError::Npm(
            "native build produced no type definitions".into(),
        ));
    }
    let (dts, cjs) = typedefs::render(&runtime_version, &ndjson)?;
    let infra = root.join(INFRA);
    fs::create_dir_all(infra.join(NAPI))?;
    fs::write(infra.join(NAPI).join("napi.d.cts"), dts)?;
    fs::write(infra.join(NAPI).join("napi.cjs"), cjs)?;

    // Build against the checked-in lockfile and local dependency layout first.
    run(command()
        .current_dir(&infra)
        .args(["ci", "--no-audit", "--no-fund"]))?;
    run(command().current_dir(&infra).args(["run", "build"]))?;
    copy_dir_all(&infra.join(NAPI), &infra.join("dist").join(NAPI))?;
    run(Command::new("node").current_dir(&infra).args([
        "node_modules/tsc-esm-fix/target/es6/cli.mjs",
        "--target=dist",
    ]))?;

    // The API Framework builds against the staged SDK (a `file:` devDependency).
    let api = root.join(API);
    run(command()
        .current_dir(&api)
        .args(["ci", "--no-audit", "--no-fund"]))?;
    run(command().current_dir(&api).args(["run", "build"]))?;
    run(Command::new("node").current_dir(&api).args([
        "node_modules/tsc-esm-fix/target/es6/cli.mjs",
        "--target=dist",
    ]))?;

    // The frontend package depends on neither: it builds on its own.
    let frontend = root.join(FRONTEND);
    run(command()
        .current_dir(&frontend)
        .args(["ci", "--no-audit", "--no-fund"]))?;
    run(command().current_dir(&frontend).args(["run", "build"]))?;

    let packed = root.join("packed");
    fs::create_dir(&packed)?;
    let sdk = pack_package(&infra, &packed, "@encore.dev/sdk", &version)?;
    let api = pack_package(&api, &packed, "@encore.dev/framework", &version)?;
    let frontend = pack_package(&frontend, &packed, "@encore.dev/frontend", &version)?;

    // Together: the API Framework's peer is this SDK, which isn't on npm yet.
    let consumer = root.join("consumer");
    fs::create_dir(&consumer)?;
    fs::write(
        consumer.join("package.json"),
        serde_json::to_vec(&json!({
            "name": "encore-package-check", "private": true, "type": "module"
        }))?,
    )?;
    run(command()
        .current_dir(&consumer)
        .args([
            "install",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--package-lock=false",
        ])
        .arg(&sdk)
        .arg(&api)
        .arg(&frontend))?;
    // A frontend's server code, or a test runner, can load the frontend
    // package with Node itself rather than a bundler: its ESM must resolve.
    run(Command::new("node").current_dir(&consumer).args([
        "--input-type=module",
        "--eval",
        "const m = await import('@encore.dev/frontend'); \
         if (typeof m.CallClient !== 'function') throw new Error('no CallClient');",
    ]))?;
    // Publish outputs only after the tarballs install successfully.
    fs::create_dir_all(&args.output)?;
    for archive in [sdk, api, frontend] {
        let dest = args.output.join(archive.file_name().unwrap());
        fs::copy(&archive, &dest)?;
        crate::checksum::write(&dest)?;
        log(&format!("packed npm package: {}", dest.display()));
    }
    Ok(())
}

/// Sets the built package's release metadata and packs it into `packed`,
/// returning the tarball.
fn pack_package(
    dir: &Path,
    packed: &Path,
    name: &str,
    version: &str,
) -> Result<std::path::PathBuf, BuildError> {
    let path = dir.join("package.json");
    let mut metadata: Value = serde_json::from_slice(&fs::read(&path)?)?;
    prepare_metadata(&mut metadata, name, version)?;
    fs::write(path, serde_json::to_vec_pretty(&metadata)?)?;
    let result = command()
        .current_dir(dir)
        .args(["pack", "--ignore-scripts", "--json", "--pack-destination"])
        .arg(packed)
        .output()?;
    if !result.status.success() {
        return Err(BuildError::Npm(
            String::from_utf8_lossy(&result.stderr).into_owned(),
        ));
    }
    let info: Value = serde_json::from_slice(&result.stdout)?;
    let filename = packed_filename(&info)
        .ok_or_else(|| BuildError::Npm("npm pack returned no filename".into()))?;
    if Path::new(filename).file_name().and_then(|s| s.to_str()) != Some(filename) {
        return Err(BuildError::Npm("unexpected npm archive filename".into()));
    }
    Ok(packed.join(filename))
}

/// The tarball's name from `npm pack --json`: an array of packages up to
/// npm 10, an object keyed by package name in later versions.
fn packed_filename(info: &Value) -> Option<&str> {
    let package = match info {
        Value::Array(packages) => packages.first(),
        Value::Object(packages) => packages.values().next(),
        _ => None,
    };
    package?["filename"].as_str()
}

fn release_version(input: &str) -> Result<String, BuildError> {
    let version = semver::Version::parse(input.strip_prefix('v').unwrap_or(input))
        .map_err(|e| BuildError::Npm(e.to_string()))?;
    if !version.build.is_empty() {
        return Err(BuildError::Npm(
            "npm release versions must not contain build metadata".into(),
        ));
    }
    Ok(version.to_string())
}

fn prepare_metadata(metadata: &mut Value, name: &str, version: &str) -> Result<(), BuildError> {
    if metadata["name"] != name {
        return Err(BuildError::Npm(format!("expected package {name}")));
    }
    metadata["version"] = json!(version);
    // A package built against the SDK (the API Framework uses its internals)
    // needs the SDK it was released with.
    if metadata["peerDependencies"]
        .get("@encore.dev/sdk")
        .is_some()
    {
        metadata["peerDependencies"]["@encore.dev/sdk"] = json!(version);
    }
    for field in ["dependencies", "optionalDependencies", "peerDependencies"] {
        if let Some(deps) = metadata[field].as_object() {
            for (dep, value) in deps {
                let spec = value.as_str().unwrap_or_default();
                if spec.starts_with("file:")
                    || spec.starts_with("link:")
                    || spec.starts_with("workspace:")
                {
                    return Err(BuildError::Npm(format!(
                        "unpublishable dependency {dep}: {spec}"
                    )));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontend_export_conditions_keep_their_priority() {
        let path = crate::repo_root().join(FRONTEND).join("package.json");
        let mut metadata: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        prepare_metadata(&mut metadata, "@encore.dev/frontend", "2.0.6").unwrap();

        let conditions = metadata["exports"]["."].as_object().unwrap();
        assert_eq!(
            conditions.keys().collect::<Vec<_>>(),
            ["types", "bun", "default"]
        );
    }

    #[test]
    fn version_is_prepared_without_local_paths() {
        assert_eq!(release_version("v2.0.0-alpha.1").unwrap(), "2.0.0-alpha.1");
        assert!(release_version("v2.0.0+commit").is_err());
        let mut m = json!({"name":"@encore.dev/sdk", "dependencies":{"other":"^1.0.0"}});
        prepare_metadata(&mut m, "@encore.dev/sdk", "2.0.0-alpha.1").unwrap();
        assert_eq!(m["version"], "2.0.0-alpha.1");
        assert!(prepare_metadata(&mut m, "encore.dev", "2.0.0-alpha.1").is_err());
        m["dependencies"]["other"] = json!("workspace:*");
        assert!(prepare_metadata(&mut m, "@encore.dev/sdk", "2.0.0-alpha.1").is_err());
    }

    #[test]
    fn pack_output_of_old_and_new_npm_names_the_tarball() {
        let array = json!([{"name": "@encore.dev/framework", "filename": "encore.dev-framework-2.0.0.tgz"}]);
        let object =
            json!({"@encore.dev/framework": {"filename": "encore.dev-framework-2.0.0.tgz"}});
        for info in [array, object] {
            assert_eq!(
                packed_filename(&info),
                Some("encore.dev-framework-2.0.0.tgz")
            );
        }
        assert_eq!(packed_filename(&json!([])), None);
    }

    #[test]
    fn the_api_framework_needs_the_sdk_it_was_released_with() {
        let mut m = json!({
            "name": "@encore.dev/framework",
            "peerDependencies": {"@encore.dev/sdk": "*", "@opentelemetry/api": "^1.9.0"},
            "devDependencies": {"@encore.dev/sdk": "file:../../ts/infra"},
        });
        prepare_metadata(&mut m, "@encore.dev/framework", "2.0.0-alpha.1").unwrap();
        assert_eq!(m["peerDependencies"]["@encore.dev/sdk"], "2.0.0-alpha.1");
        assert_eq!(m["peerDependencies"]["@opentelemetry/api"], "^1.9.0");
    }

    // The API Framework builds against the SDK's checkout, whose types resolve
    // its peers from its own node_modules: a peer locked at another version
    // there is another type, and the framework fails to build on it.
    #[test]
    fn the_api_framework_locks_the_sdks_peers_at_the_sdks_versions() {
        let root = crate::repo_root();
        let read = |path: &str| -> Value {
            serde_json::from_str(&fs::read_to_string(root.join(path)).unwrap()).unwrap()
        };
        let sdk = read(&format!("{INFRA}/package.json"));
        let infra_lock = read(&format!("{INFRA}/package-lock.json"));
        let api_lock = read(&format!("{API}/package-lock.json"));
        let peers = sdk["peerDependencies"].as_object().unwrap();
        assert!(!peers.is_empty());
        for name in peers.keys() {
            let key = format!("node_modules/{name}");
            let api = &api_lock["packages"][&key]["version"];
            if api.is_null() {
                continue;
            }
            assert_eq!(
                api, &infra_lock["packages"][&key]["version"],
                "{name}: {API} and {INFRA} lock different versions; update both"
            );
        }
    }
}
