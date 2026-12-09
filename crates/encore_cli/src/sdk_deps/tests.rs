use std::path::{Path, PathBuf};

use encore_parser::ir::ServiceLang;

use super::*;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn released(version: &str) -> SdkTarget {
    SdkTarget::Released {
        version: version.to_string(),
    }
}

/// A checkout with the SDK sources where a checkout has them.
fn checkout(root: &Path) -> SdkTarget {
    for dir in [
        "sdk/ts/infra",
        "sdk/ts-api/api",
        "sdk/py/infra",
        "sdk/rs/encore",
    ] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    write(
        &root.join("sdk/py/infra/pyproject.toml"),
        "[project]\nname = \"encore-dev\"\nversion = \"0.1.0\"\n",
    );
    SdkTarget::Checkout {
        root: root.to_path_buf(),
    }
}

/// The bundle of a distribution installed in `installation`, of version
/// `0.1.0-dev.42`, holding all three SDKs.
fn bundle(installation: &Path) -> SdkTarget {
    let dir = &installation.join("sdk");
    write(&dir.join("npm/encore.dev-sdk-0.1.0-dev.42.tgz"), "");
    write(&dir.join("npm/encore.dev-framework-0.1.0-dev.42.tgz"), "");
    write(
        &dir.join("pypi/encore_dev-0.1.0.dev42-py3-none-any.whl"),
        "",
    );
    for name in ["encore-dev", "encore-sdk-core"] {
        write(
            &dir.join(format!("crates/{name}-0.1.0-dev.42/Cargo.toml")),
            "[package]\n",
        );
    }
    SdkTarget::Bundled {
        dir: dir.to_path_buf(),
        version: "0.1.0-dev.42".to_string(),
    }
}

fn align_in(dir: &Path, lang: ServiceLang, target: &SdkTarget) -> Aligned {
    align(dir, dir.parent().unwrap(), lang, target, None).unwrap()
}

fn align_in_err(dir: &Path, lang: ServiceLang, target: &SdkTarget) -> Error {
    align(dir, dir.parent().unwrap(), lang, target, None).unwrap_err()
}

// --- TypeScript ---------------------------------------------------------------

const PACKAGE_JSON: &str = r#"{
  "name": "svc",
  "dependencies": {
    "@encore.dev/sdk": "^2.0.0-beta.3",
    "@encore.dev/framework":   "2.0.0-beta.3",
    "hono": "^4"
  },
  "devDependencies": {
    "@encore.dev/sdk": "^2.0.0-beta.3"
  }
}
"#;

#[test]
fn a_release_pins_typescript_packages_exactly_keeping_the_file() {
    let app = tempfile::tempdir().unwrap();
    let svc = app.path().join("svc");
    write(&svc.join("package.json"), PACKAGE_JSON);

    let aligned = align_in(&svc, ServiceLang::TypeScript, &released("2.0.0-beta.6"));
    // The same dependency in both sections is one change.
    assert_eq!(aligned.changes.len(), 2);
    assert_eq!(
        read(&svc.join("package.json")),
        PACKAGE_JSON
            .replace("\"^2.0.0-beta.3\"", "\"2.0.0-beta.6\"")
            .replace("\"2.0.0-beta.3\"", "\"2.0.0-beta.6\"")
    );
    // Its install is planned with the other services' (see
    // `typescript_services_sharing_a_package_install_it_once`).
    assert_eq!(aligned.install, None);

    // Done: nothing more to change.
    let aligned = align_in(&svc, ServiceLang::TypeScript, &released("2.0.0-beta.6"));
    assert!(aligned.changes.is_empty());
    assert_eq!(aligned.install, None);
}

#[test]
fn a_newer_typescript_sdk_is_an_error() {
    let app = tempfile::tempdir().unwrap();
    let svc = app.path().join("svc");
    write(
        &svc.join("package.json"),
        r#"{"dependencies": {"@encore.dev/sdk": "^2.0.0-beta.7"}}"#,
    );
    let message =
        align_in_err(&svc, ServiceLang::TypeScript, &released("2.0.0-beta.6")).to_string();
    assert!(
        message.contains("@encore.dev/sdk ^2.0.0-beta.7"),
        "{message}"
    );
    assert!(
        message.contains("newer than this version of Encore (2.0.0-beta.6)"),
        "{message}"
    );
    assert!(message.contains("encore version upgrade"), "{message}");
    assert!(
        message.contains("pin the SDK to the builder version (2.0.0-beta.6)"),
        "{message}"
    );
}

#[test]
fn a_checkout_points_typescript_at_its_sources() {
    let dir = tempfile::tempdir().unwrap();
    let target = checkout(&dir.path().join("encore"));
    let svc = dir.path().join("app/svc");
    // Already there by a relative path, as the checkout's own test apps are.
    write(
        &svc.join("package.json"),
        r#"{"dependencies": {"@encore.dev/sdk": "file:../../encore/sdk/ts/infra", "@encore.dev/framework": "2.0.0"}}"#,
    );
    let aligned = align_in(&svc, ServiceLang::TypeScript, &target);
    assert_eq!(aligned.changes.len(), 1, "{:?}", aligned.changes);
    let api = dir
        .path()
        .join("encore")
        .join("sdk")
        .join("ts-api")
        .join("api");
    assert_eq!(
        aligned.changes[0].to,
        format!("\"@encore.dev/framework\": \"file:{}\"", api.display())
    );
    assert!(read(&svc.join("package.json")).contains("file:../../encore/sdk/ts/infra"));
}

#[test]
fn a_bundle_points_typescript_at_its_tarballs() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("app/svc");
    write(
        &svc.join("package.json"),
        r#"{"dependencies": {"@encore.dev/sdk": "2.0.0-beta.6"}}"#,
    );

    // A bundle without the TypeScript SDK cannot.
    let empty = SdkTarget::Bundled {
        dir: dir.path().join("empty"),
        version: "0.1.0-dev.42".into(),
    };
    assert!(matches!(
        align_in_err(&svc, ServiceLang::TypeScript, &empty),
        Error::Missing { .. }
    ));

    let target = bundle(&dir.path().join("bundle"));
    align_in(&svc, ServiceLang::TypeScript, &target);
    let tarball = dir
        .path()
        .join("bundle")
        .join("sdk")
        .join("npm")
        .join("encore.dev-sdk-0.1.0-dev.42.tgz");
    // As JSON writes it: a Windows path's `\`s escaped.
    let spec = serde_json::to_string(&format!("file:{}", tarball.display())).unwrap();
    assert!(read(&svc.join("package.json")).contains(&spec));
}

#[test]
fn a_service_without_a_package_json_of_its_own_shares_its_apps() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    // As the API framework's apps have it: one package.json, at the root.
    write(
        &app.join("package.json"),
        r#"{"dependencies": {"@encore.dev/framework": "2.0.0-beta.3"}}"#,
    );
    let svc = app.join("users");
    std::fs::create_dir_all(&svc).unwrap();
    let aligned = align(
        &svc,
        &app,
        ServiceLang::TypeScript,
        &released("2.0.0-beta.6"),
        None,
    )
    .unwrap();
    assert_eq!(aligned.changes.len(), 1);
    assert!(read(&app.join("package.json")).contains(r#""@encore.dev/framework": "2.0.0-beta.6""#));

    // One of its own without the SDK leaves it to the app's.
    write(
        &svc.join("package.json"),
        r#"{"dependencies": {"hono": "^4"}}"#,
    );
    let aligned = align(
        &svc,
        &app,
        ServiceLang::TypeScript,
        &released("2.0.0-beta.7"),
        None,
    )
    .unwrap();
    assert_eq!(aligned.changes.len(), 1);
    assert!(read(&app.join("package.json")).contains(r#""@encore.dev/framework": "2.0.0-beta.7""#));
    assert_eq!(
        read(&svc.join("package.json")),
        r#"{"dependencies": {"hono": "^4"}}"#
    );
}

#[test]
fn overrides_are_aligned_with_the_dependencies() {
    let app = tempfile::tempdir().unwrap();
    let svc = app.path().join("svc");
    write(
        &svc.join("package.json"),
        r#"{
  "dependencies": { "@encore.dev/sdk": "2.0.0-beta.3" },
  "overrides": { "@encore.dev/sdk": "2.0.0-beta.3" },
  "resolutions": { "@encore.dev/sdk": "2.0.0-beta.2" },
  "pnpm": { "overrides": { "@encore.dev/sdk": "2.0.0-beta.1" } }
}
"#,
    );
    let aligned = align_in(&svc, ServiceLang::TypeScript, &released("2.0.0-beta.6"));
    // A change for each value: the dependency and npm's override share one.
    assert_eq!(aligned.changes.len(), 3, "{:?}", aligned.changes);
    let text = read(&svc.join("package.json"));
    assert_eq!(text.matches(r#""2.0.0-beta.6""#).count(), 4, "{text}");
}

// --- Python -------------------------------------------------------------------

fn pyproject(deps: &[&str], sources: &str) -> String {
    let deps: Vec<String> = deps.iter().map(|d| format!("    \"{d}\",\n")).collect();
    format!(
        "[project]\nname = \"svc\"\nversion = \"0.1.0\"\ndependencies = [\n{}]\n{sources}",
        deps.concat()
    )
}

/// An app whose service `svc` depends on its local package `shared`, both
/// requiring the SDK, and on `lib`, outside the app.
fn python_app(root: &Path, requirement: &str, sdk_source: &str) -> PathBuf {
    let svc = root.join("app/svc");
    write(
        &svc.join("pyproject.toml"),
        &pyproject(
            &[requirement, "shared", "lib"],
            &format!(
                "\n[tool.uv.sources]\nshared = {{ path = \"../shared\" }}\nlib = {{ path = \"../../lib\" }}\n{sdk_source}"
            ),
        ),
    );
    write(&svc.join("uv.lock"), "");
    for dir in ["app/shared", "lib"] {
        write(
            &root.join(dir).join("pyproject.toml"),
            &pyproject(&["encore-dev==2.0.0a15"], ""),
        );
    }
    svc
}

fn requirements_of(path: &Path) -> Vec<String> {
    let doc: toml_edit::DocumentMut = read(path).parse().unwrap();
    doc["project"]["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

fn sdk_source(path: &Path) -> Option<String> {
    let doc: toml_edit::DocumentMut = read(path).parse().unwrap();
    doc.get("tool")?
        .get("uv")?
        .get("sources")?
        .get("encore-dev")
        .map(|s| s.to_string().trim().to_string())
}

#[test]
fn a_release_pins_python_and_the_apps_local_packages() {
    let dir = tempfile::tempdir().unwrap();
    let svc = python_app(
        dir.path(),
        "encore-dev[httpx]==2.0.0a15; python_version >= '3.10'",
        "encore-dev = { path = \"/old/checkout/sdk/py/infra\", editable = true }\n",
    );
    let app = dir.path().join("app");
    let aligned = align(
        &svc,
        &app,
        ServiceLang::Python,
        &released("2.0.0-beta.6"),
        None,
    )
    .unwrap();
    assert_eq!(
        aligned.install.map(|i| i.command),
        Some(vec!["uv".into(), "lock".into()])
    );
    assert_eq!(
        requirements_of(&svc.join("pyproject.toml"))[0],
        "encore-dev[httpx]==2.0.0b6; python_version >= '3.10'"
    );
    // From PyPI now.
    assert_eq!(sdk_source(&svc.join("pyproject.toml")), None);
    assert!(read(&svc.join("pyproject.toml")).contains("shared = { path = \"../shared\" }"));
    // uv resolves the app's local package with it; one outside the app is left.
    assert_eq!(
        requirements_of(&dir.path().join("app/shared/pyproject.toml")),
        ["encore-dev==2.0.0b6"]
    );
    assert_eq!(
        requirements_of(&dir.path().join("lib/pyproject.toml")),
        ["encore-dev==2.0.0a15"]
    );

    let again = align(
        &svc,
        &app,
        ServiceLang::Python,
        &released("2.0.0-beta.6"),
        None,
    )
    .unwrap();
    assert!(again.changes.is_empty(), "{:?}", again.changes);
}

#[test]
fn a_newer_python_sdk_is_an_error() {
    for requirement in ["encore-dev==2.0.0b7", "encore-dev>=2.0.0"] {
        let dir = tempfile::tempdir().unwrap();
        let svc = dir.path().join("svc");
        write(&svc.join("pyproject.toml"), &pyproject(&[requirement], ""));
        let err = align_in_err(&svc, ServiceLang::Python, &released("2.0.0-beta.6"));
        assert!(matches!(err, Error::Newer { .. }), "{requirement}: {err}");
    }
}

#[test]
fn a_checkout_points_python_at_its_sources() {
    let dir = tempfile::tempdir().unwrap();
    let target = checkout(&dir.path().join("encore"));
    let svc = python_app(dir.path(), "encore-dev==2.0.0a15", "");
    align(
        &svc,
        &dir.path().join("app"),
        ServiceLang::Python,
        &target,
        None,
    )
    .unwrap();
    assert_eq!(
        requirements_of(&svc.join("pyproject.toml"))[0],
        "encore-dev"
    );
    let sources = dir
        .path()
        .join("encore")
        .join("sdk")
        .join("py")
        .join("infra");
    // As TOML writes it: a Windows path in a literal string, for its `\`s.
    let path = toml_edit::Value::from(sources.display().to_string());
    assert_eq!(
        sdk_source(&svc.join("pyproject.toml")),
        Some(format!("{{ path = {path}, editable = true }}"))
    );
    assert_eq!(
        requirements_of(&dir.path().join("app/shared/pyproject.toml")),
        ["encore-dev"]
    );

    // A relative path to the checkout, as its own test apps have, is it.
    let test_app = dir.path().join("encore/tests/py/app");
    write(
        &test_app.join("pyproject.toml"),
        &pyproject(
            &["encore-dev"],
            "\n[tool.uv.sources]\nencore-dev = { path = \"../../../sdk/py/infra\", editable = true }\n",
        ),
    );
    assert!(
        align_in(&test_app, ServiceLang::Python, &target)
            .changes
            .is_empty()
    );
}

#[test]
fn a_bundle_points_python_at_its_wheel() {
    let dir = tempfile::tempdir().unwrap();
    let target = bundle(&dir.path().join("bundle"));
    let svc = python_app(dir.path(), "encore-dev[httpx]==2.0.0a15", "");
    align(
        &svc,
        &dir.path().join("app"),
        ServiceLang::Python,
        &target,
        None,
    )
    .unwrap();
    assert_eq!(
        requirements_of(&svc.join("pyproject.toml"))[0],
        "encore-dev[httpx]==0.1.0.dev42"
    );
    let wheel = dir
        .path()
        .join("bundle")
        .join("sdk")
        .join("pypi")
        .join("encore_dev-0.1.0.dev42-py3-none-any.whl");
    // As TOML writes it: a Windows path in a literal string, for its `\`s.
    let path = toml_edit::Value::from(wheel.display().to_string());
    assert_eq!(
        sdk_source(&svc.join("pyproject.toml")),
        Some(format!("{{ path = {path} }}"))
    );
    // The local package takes the service's path: only its version changes.
    let shared = dir.path().join("app/shared/pyproject.toml");
    assert_eq!(requirements_of(&shared), ["encore-dev==0.1.0.dev42"]);
    assert_eq!(sdk_source(&shared), None);
}

#[test]
fn a_service_without_the_sdk_gets_no_source() {
    let dir = tempfile::tempdir().unwrap();
    let target = bundle(&dir.path().join("bundle"));
    let svc = dir.path().join("svc");
    let text = pyproject(&["fastapi"], "");
    write(&svc.join("pyproject.toml"), &text);
    assert!(
        align_in(&svc, ServiceLang::Python, &target)
            .changes
            .is_empty()
    );
    assert_eq!(read(&svc.join("pyproject.toml")), text);
}

#[test]
fn requirements_files_are_aligned_by_line() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("app/svc");
    write(
        &svc.join("requirements.txt"),
        "# deps\nfastapi>=0.110\nencore-dev[httpx]==2.0.0a15\n",
    );
    align_in(&svc, ServiceLang::Python, &released("2.0.0-beta.6"));
    assert_eq!(
        read(&svc.join("requirements.txt")),
        "# deps\nfastapi>=0.110\nencore-dev[httpx]==2.0.0b6\n"
    );

    let target = bundle(&dir.path().join("bundle"));
    let aligned = align_in(&svc, ServiceLang::Python, &target);
    // Installed with pip: nothing to lock.
    assert_eq!(aligned.install, None);
    // By its file URL: `file:///C:/...` on Windows.
    let url = |path: &Path| url::Url::from_file_path(path).unwrap();
    let wheel = dir
        .path()
        .join("bundle/sdk/pypi/encore_dev-0.1.0.dev42-py3-none-any.whl");
    assert!(
        read(&svc.join("requirements.txt"))
            .contains(&format!("encore-dev[httpx] @ {}\n", url(&wheel)))
    );

    let target = checkout(&dir.path().join("encore"));
    align_in(&svc, ServiceLang::Python, &target);
    let sources = dir.path().join("encore/sdk/py/infra");
    assert!(
        read(&svc.join("requirements.txt"))
            .contains(&format!("encore-dev[httpx] @ {}\n", url(&sources)))
    );
    assert!(
        align_in(&svc, ServiceLang::Python, &target)
            .changes
            .is_empty()
    );

    // An editable line to the SDK is recognized as its, and made a path.
    write(
        &svc.join("requirements.txt"),
        &format!("-e {}[httpx]\n", sources.display()),
    );
    let aligned = align_in(&svc, ServiceLang::Python, &target);
    assert_eq!(aligned.changes.len(), 1);
    assert!(
        read(&svc.join("requirements.txt"))
            .contains(&format!("encore-dev[httpx] @ {}\n", url(&sources)))
    );
}

#[test]
fn requirements_files_keep_comments_and_line_endings() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("app/svc");
    write(
        &svc.join("requirements.txt"),
        "fastapi>=0.110\r\nencore-dev[httpx]==2.0.0a15  # the SDK\r\n# end\r\n",
    );
    let aligned = align_in(&svc, ServiceLang::Python, &released("2.0.0-beta.6"));
    assert_eq!(aligned.changes[0].from, "encore-dev[httpx]==2.0.0a15");
    assert_eq!(
        read(&svc.join("requirements.txt")),
        "fastapi>=0.110\r\nencore-dev[httpx]==2.0.0b6  # the SDK\r\n# end\r\n"
    );

    // A newer one is found behind its comment too.
    write(
        &svc.join("requirements.txt"),
        "encore-dev==2.0.0b9 # pinned\n",
    );
    assert!(matches!(
        align_in_err(&svc, ServiceLang::Python, &released("2.0.0-beta.6")),
        Error::Newer { .. }
    ));
}

// --- Rust -----------------------------------------------------------------------

#[test]
fn a_release_pins_rust_exactly_keeping_features() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("svc");
    write(
        &svc.join("Cargo.toml"),
        "[package]\nname = \"svc\"\n\n[dependencies]\n\
         encore = { package = \"encore-dev\", path = \"../sdk\", version = \"2.0.0-beta.3\", features = [\"aws\"] }\n\
         tokio = \"1\"\n",
    );
    let aligned = align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"));
    assert_eq!(aligned.install, None);
    assert_eq!(
        read(&svc.join("Cargo.toml")),
        "[package]\nname = \"svc\"\n\n[dependencies]\n\
         encore = { package = \"encore-dev\", version = \"=2.0.0-beta.6\", features = [\"aws\"] }\n\
         tokio = \"1\"\n"
    );
    assert!(
        align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"))
            .changes
            .is_empty()
    );
}

#[test]
fn a_rust_dependency_inherited_from_the_workspace_is_aligned_there() {
    let dir = tempfile::tempdir().unwrap();
    write(
        &dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"svc\"]\n\n[workspace.dependencies]\nencore-dev = \"2.0.0-beta.3\"\n",
    );
    let svc = dir.path().join("svc");
    let member = "[package]\nname = \"svc\"\n\n[dependencies]\nencore-dev = { workspace = true }\n";
    write(&svc.join("Cargo.toml"), member);
    align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"));
    assert!(read(&dir.path().join("Cargo.toml")).contains("encore-dev = \"=2.0.0-beta.6\""));
    assert_eq!(read(&svc.join("Cargo.toml")), member);
}

#[test]
fn an_exact_older_rust_pin_survives_a_build() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path();
    let member = app.join("service");
    let workspace = "[workspace]\nmembers = [\"service\"]\n[workspace.dependencies]\nencore = { package = \"encore-dev\", version = \"=2.0.0-beta.19\" }\n";
    let manifest = "[package]\nname = \"service\"\n[dependencies]\nencore = { workspace = true }\n";
    write(&app.join("Cargo.toml"), workspace);
    write(&member.join("Cargo.toml"), manifest);
    write(&app.join("Cargo.lock"), "# existing lockfile\n");
    let error = align_in_err(&member, ServiceLang::Rust, &released("2.0.0-beta.20")).to_string();
    assert!(
        error.contains("Use Encore 2.0.0-beta.19 to keep the pin"),
        "{error}"
    );
    assert_eq!(read(&app.join("Cargo.toml")), workspace);
    assert_eq!(read(&member.join("Cargo.toml")), manifest);
    assert_eq!(read(&app.join("Cargo.lock")), "# existing lockfile\n");
}

#[test]
fn a_newer_rust_sdk_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("svc");
    write(
        &svc.join("Cargo.toml"),
        "[package]\nname = \"svc\"\n\n[dependencies]\nencore-dev = \"^2.0.0\"\n",
    );
    assert!(matches!(
        align_in_err(&svc, ServiceLang::Rust, &released("2.0.0-beta.6")),
        Error::Newer { .. }
    ));
}

#[test]
fn a_checkout_points_rust_at_its_sdk_crate() {
    let dir = tempfile::tempdir().unwrap();
    let target = checkout(&dir.path().join("encore"));
    // The checkout's own test app, by a relative path: already it.
    let test_app = dir.path().join("encore/tests/rs/app");
    let text = "[package]\nname = \"app\"\n\n[dependencies]\nencore-dev = { path = \"../../../sdk/rs/encore\" }\n";
    write(&test_app.join("Cargo.toml"), text);
    assert!(
        align_in(&test_app, ServiceLang::Rust, &target)
            .changes
            .is_empty()
    );

    let svc = dir.path().join("app/svc");
    write(
        &svc.join("Cargo.toml"),
        "[package]\nname = \"svc\"\n\n[dependencies]\nencore-dev = \"2.0.0-beta.3\"\n",
    );
    align_in(&svc, ServiceLang::Rust, &target);
    let sdk = dir
        .path()
        .join("encore")
        .join("sdk")
        .join("rs")
        .join("encore");
    // As TOML writes it: a Windows path in a literal string, for its `\`s.
    let path = toml_edit::Value::from(sdk.display().to_string());
    assert!(read(&svc.join("Cargo.toml")).contains(&format!("encore-dev = {{ path = {path} }}")));

    // In place of the version, ahead of the features.
    write(
        &svc.join("Cargo.toml"),
        "[package]\nname = \"svc\"\n\n[dependencies]\nencore-dev = { version = \"2.0.0-beta.3\", features = [\"local\"] }\n",
    );
    align_in(&svc, ServiceLang::Rust, &target);
    assert!(read(&svc.join("Cargo.toml")).contains(&format!(
        "encore-dev = {{ path = {path}, features = [\"local\"] }}"
    )));
}

#[test]
fn a_bundle_patches_its_rust_crates_in_until_a_release_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let target = bundle(&dir.path().join("bundle"));
    let svc = dir.path().join("svc");
    write(
        &svc.join("Cargo.toml"),
        "[package]\nname = \"svc\"\n\n[dependencies]\nencore-dev = { version = \"2.0.0-beta.3\", features = [\"local\"] }\n",
    );
    let aligned = align_in(&svc, ServiceLang::Rust, &target);
    assert_eq!(aligned.changes.len(), 2, "{:?}", aligned.changes);
    let doc: toml_edit::DocumentMut = read(&svc.join("Cargo.toml")).parse().unwrap();
    assert_eq!(
        doc["dependencies"]["encore-dev"]["version"].as_str(),
        Some("=0.1.0-dev.42")
    );
    let crates = dir.path().join("bundle").join("sdk").join("crates");
    for name in ["encore-dev", "encore-sdk-core"] {
        let path = crates.join(format!("{name}-0.1.0-dev.42"));
        assert_eq!(
            doc["patch"]["crates-io"][name]["path"].as_str(),
            Some(path.to_str().unwrap())
        );
    }
    assert!(
        align_in(&svc, ServiceLang::Rust, &target)
            .changes
            .is_empty()
    );

    // A release's crates come from crates.io: the patches go.
    align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"));
    let text = read(&svc.join("Cargo.toml"));
    assert!(!text.contains("patch"), "{text}");
    assert!(text.contains("version = \"=2.0.0-beta.6\""), "{text}");
}

#[test]
fn a_rust_dependency_keeps_its_comment_and_spacing() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("svc");
    let manifest = |deps: &str| format!("[package]\nname = \"svc\"\n\n[dependencies]\n{deps}");
    write(
        &svc.join("Cargo.toml"),
        &manifest("encore-dev = \"2.0.0-beta.3\" # the SDK\ntokio = \"1\" # runtime\n"),
    );
    align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"));
    assert_eq!(
        read(&svc.join("Cargo.toml")),
        manifest("encore-dev = \"=2.0.0-beta.6\" # the SDK\ntokio = \"1\" # runtime\n")
    );

    // An inline table keeps its spacing, also when the key it ended with goes.
    write(
        &svc.join("Cargo.toml"),
        &manifest(
            "encore = {  package = \"encore-dev\", version = \"2.0.0-beta.3\", \
             features = [\"aws\"],  path = \"../sdk\"  } # keep aws\n",
        ),
    );
    align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"));
    assert_eq!(
        read(&svc.join("Cargo.toml")),
        manifest(
            "encore = {  package = \"encore-dev\", version = \"=2.0.0-beta.6\", \
             features = [\"aws\"]  } # keep aws\n"
        )
    );
}

#[test]
fn the_users_own_patch_of_an_sdk_crate_stays() {
    let dir = tempfile::tempdir().unwrap();
    let svc = dir.path().join("svc");
    let text = "[package]\nname = \"svc\"\n\n[dependencies]\nencore-dev = \"=2.0.0-beta.6\"\n\n\
                [patch.crates-io]\nencore-dev = { path = \"../encore/sdk/rs/encore\" }\n";
    write(&svc.join("Cargo.toml"), text);
    assert!(
        align_in(&svc, ServiceLang::Rust, &released("2.0.0-beta.6"))
            .changes
            .is_empty()
    );
    assert_eq!(read(&svc.join("Cargo.toml")), text);
}

// --- Reporting ------------------------------------------------------------------

#[test]
fn errors_are_reported_by_service_name() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    write(
        &old.join("Cargo.toml"),
        "[package]\nname = \"old\"\n\n[dependencies]\nencore-dev = \"2.0.0-beta.3\"\n",
    );
    let new = dir.path().join("new");
    write(
        &new.join("Cargo.toml"),
        "[package]\nname = \"new\"\n\n[dependencies]\nencore-dev = \"2.0.0-beta.9\"\n",
    );
    let go = dir.path().join("go");
    let report = align_services_to(
        dir.path(),
        [
            service("old", &old, ServiceLang::Rust),
            service("new", &new, ServiceLang::Rust),
            service("go", &go, ServiceLang::Go),
        ],
        Some(Vec::new()),
        Some(&released("2.0.0-beta.6")),
        None,
    );
    assert!(
        read(&old.join("Cargo.toml")).contains("encore-dev = \"=2.0.0-beta.6\""),
        "the older dependency is made this Encore's"
    );
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].starts_with("service new: "),
        "{}",
        report.errors[0]
    );
}

/// Service `name` in `dir`, whose packages the build chooses how to install.
fn service<'a>(name: &'a str, dir: &'a Path, lang: ServiceLang) -> ServiceDir<'a> {
    ServiceDir {
        name,
        dir,
        lang,
        install: &None,
    }
}

#[cfg(unix)]
#[test]
fn typescript_services_sharing_a_package_install_it_once() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    write(
        &app.join("package.json"),
        r#"{"dependencies": {"@encore.dev/sdk": "2.0.0-beta.3"}}"#,
    );
    // A lockfile, which no longer matches once the dependency is rewritten.
    write(&app.join("package-lock.json"), "{}");
    let (users, orders) = (app.join("users"), app.join("orders"));
    std::fs::create_dir_all(&users).unwrap();
    std::fs::create_dir_all(&orders).unwrap();
    // An npm that records how it was run, and where.
    let bin = dir.path().join("bin");
    write(
        &bin.join("npm"),
        &format!(
            "#!/bin/sh\necho \"$PWD $*\" >> {}\n",
            dir.path().join("ran").display()
        ),
    );
    std::fs::set_permissions(bin.join("npm"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = BTreeMap::from([(
        "PATH".to_string(),
        format!("{}:/bin:/usr/bin", bin.display()),
    )]);

    let report = align_services_to(
        &app,
        [
            service("users", &users, ServiceLang::TypeScript),
            service("orders", &orders, ServiceLang::TypeScript),
        ],
        Some(Vec::new()),
        Some(&released("2.0.0-beta.6")),
        Some(&env),
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // Once, at the package they share, and not from the stale lockfile.
    assert_eq!(
        read(&dir.path().join("ran")),
        format!(
            "{} install\n",
            encore_lib::paths::canonicalize(&app).unwrap().display()
        )
    );
    assert_eq!(
        read(&app.join("package.json")),
        r#"{"dependencies": {"@encore.dev/sdk": "2.0.0-beta.6"}}"#
    );
}

/// An app in `dir` whose `package.json` depends on `sdk`, with a lockfile, and
/// the environment of an npm that records how it was run, and where, in
/// `dir`'s `ran`, and then runs `script`.
#[cfg(unix)]
fn npm_app(dir: &Path, sdk: &str, script: &str) -> BTreeMap<String, String> {
    use std::os::unix::fs::PermissionsExt;

    let app = dir.join("app");
    write(
        &app.join("package.json"),
        &format!(r#"{{"dependencies": {{"@encore.dev/sdk": "{sdk}"}}}}"#),
    );
    write(&app.join("package-lock.json"), "{}");
    std::fs::create_dir_all(app.join("users")).unwrap();
    std::fs::create_dir_all(app.join("web")).unwrap();
    let bin = dir.join("bin");
    write(
        &bin.join("npm"),
        &format!(
            "#!/bin/sh\necho \"$PWD $*\" >> {}\n{script}\n",
            dir.join("ran").display()
        ),
    );
    std::fs::set_permissions(bin.join("npm"), std::fs::Permissions::from_mode(0o755)).unwrap();
    BTreeMap::from([(
        "PATH".to_string(),
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    )])
}

/// The JavaScript package of `name` in `dir`, as a test puts it in place.
#[cfg(unix)]
fn package<'a>(name: &'a str, dir: &'a Path) -> js_install::Service<'a> {
    js_install::Service {
        name,
        root_dir: dir,
        install: &None,
        stale: false,
    }
}

#[cfg(unix)]
#[test]
fn packages_are_installed_where_there_are_none() {
    let dir = tempfile::tempdir().unwrap();
    let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
    let env = npm_app(&dir, "2.0.0-beta.6", "mkdir -p node_modules");
    let (app, users) = (dir.join("app"), dir.join("app").join("users"));
    let prepare = || {
        let report = align_services_to(
            &app,
            [service("users", &users, ServiceLang::TypeScript)],
            Some(vec![package("users", &users)]),
            Some(&released("2.0.0-beta.6")),
            Some(&env),
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            report.not_installed.is_empty(),
            "{:?}",
            report.not_installed
        );
    };

    // Its dependency is this Encore's already: installed from the lockfile.
    prepare();
    assert_eq!(read(&dir.join("ran")), format!("{} ci\n", app.display()));
    // Then they are there, and not installed again.
    std::fs::remove_file(dir.join("ran")).unwrap();
    prepare();
    assert!(!dir.join("ran").exists());
}

#[cfg(unix)]
#[test]
fn a_package_installed_again_is_installed_once_with_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
    let env = npm_app(&dir, "2.0.0-beta.3", "");
    let app = dir.join("app");
    let (users, web) = (app.join("users"), app.join("web"));
    // Installed, but now stale.
    std::fs::create_dir_all(app.join("node_modules")).unwrap();

    let report = align_services_to(
        &app,
        [service("users", &users, ServiceLang::TypeScript)],
        Some(vec![package("users", &users), package("web", &web)]),
        Some(&released("2.0.0-beta.6")),
        Some(&env),
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // Once for both, and not from the stale lockfile.
    assert_eq!(
        read(&dir.join("ran")),
        format!("{} install\n", app.display())
    );
}

#[cfg(unix)]
#[test]
fn a_build_installs_the_packages_it_makes_stale_itself() {
    let dir = tempfile::tempdir().unwrap();
    let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
    let env = npm_app(&dir, "2.0.0-beta.3", "");
    let app = dir.join("app");
    let (users, web) = (app.join("users"), app.join("web"));

    let report = align_services_to(
        &app,
        [
            service("users", &users, ServiceLang::TypeScript),
            service("web", &web, ServiceLang::TypeScript),
        ],
        None,
        Some(&released("2.0.0-beta.6")),
        Some(&env),
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.stale, ["users"], "they share the package rewritten");
    assert!(!dir.join("ran").exists(), "{}", read(&dir.join("ran")));
    assert_eq!(
        read(&app.join("package.json")),
        r#"{"dependencies": {"@encore.dev/sdk": "2.0.0-beta.6"}}"#
    );
}

#[cfg(unix)]
#[test]
fn packages_that_fail_to_install_are_their_services_alone() {
    let dir = tempfile::tempdir().unwrap();
    let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
    let env = npm_app(&dir, "2.0.0-beta.6", "echo broken >&2; exit 1");
    let app = dir.join("app");
    let (users, web) = (app.join("users"), app.join("web"));

    let report = align_services_to(
        &app,
        [service("users", &users, ServiceLang::TypeScript)],
        Some(vec![package("users", &users), package("web", &web)]),
        Some(&released("2.0.0-beta.6")),
        Some(&env),
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let [failed] = report.not_installed.as_slice() else {
        panic!("{:?}", report.not_installed);
    };
    assert_eq!(failed.services, ["users", "web"]);
    assert!(failed.why.contains("`npm ci` failed"), "{}", failed.why);
    assert!(failed.why.contains("broken"), "{}", failed.why);
}

#[cfg(unix)]
#[test]
fn installs_run_side_by_side_each_with_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let job = |script: &str| Install {
        dir: dir.path().to_path_buf(),
        command: vec!["sh".into(), "-c".into(), script.into()],
    };
    // Each waits for the one after it to have started, which only side by
    // side installs get past.
    let installs = [
        job("touch a; while [ ! -e b ]; do sleep 0.01; done"),
        job("touch b; while [ ! -e c ]; do sleep 0.01; done"),
        job("touch c; echo broken >&2; exit 1"),
    ];
    let results = install_all(&installs, None);
    assert!(results[0].is_ok() && results[1].is_ok());
    let err = results[2].as_ref().unwrap_err().to_string();
    assert!(err.contains("broken"), "{err}");
}

#[cfg(unix)]
#[test]
fn installs_run_in_the_callers_environment() {
    let dir = tempfile::tempdir().unwrap();
    let install = Install {
        dir: dir.path().to_path_buf(),
        command: vec![
            "sh".into(),
            "-c".into(),
            // The caller's variable, and none of the daemon's: its HOME.
            r#"[ "$FROM_CALLER" = yes ] && [ -z "$HOME" ]"#.into(),
        ],
    };
    let env = BTreeMap::from([
        ("PATH".to_string(), std::env::var("PATH").unwrap()),
        ("FROM_CALLER".to_string(), "yes".to_string()),
    ]);
    let results = install_all([&install], Some(&env));
    assert!(results[0].is_ok(), "{:?}", results[0]);
    // Inheriting the daemon's has none of the caller's.
    assert!(install_all([&install], None)[0].is_err());
}
