//! A module the build list names but the module cache lacks is downloaded
//! when an import needs it, the build list listed again, and its packages
//! found through it.
//!
//! A test binary of its own: it sets the Go environment for the whole
//! process. Modules come from a proxy on disk, so nothing is fetched from the
//! network; the module cache starts empty; and the SDK is a stand-in with no
//! requirements of its own, which the proxy would otherwise have to serve.

use std::fs;
use std::path::Path;
use std::process::Command;

use encore_parser::ParseSession;
use encore_parser::go_workspace::golist_facts::{kept_packages, module_graph};

const DEP_GO_MOD: &str = "module example.com/dep\n\ngo 1.21\n";
const DEP_GO: &str = "package dep\n\nfunc Hello() string { return \"hello\" }\n";

/// Writes `files` as the zip a module proxy serves for `module@version`:
/// each file under `module@version/`. Made by Go's own `archive/zip`.
fn write_module_zip(scratch: &Path, zip: &Path, prefix: &str, files: &[(&str, &str)]) {
    let program = r#"package main

import (
	"archive/zip"
	"os"
)

// zip <out> <prefix> (<name> <contents>)...
func main() {
	out, err := os.Create(os.Args[1])
	if err != nil {
		panic(err)
	}
	w := zip.NewWriter(out)
	for i := 3; i+1 < len(os.Args); i += 2 {
		f, err := w.Create(os.Args[2] + "/" + os.Args[i])
		if err != nil {
			panic(err)
		}
		if _, err := f.Write([]byte(os.Args[i+1])); err != nil {
			panic(err)
		}
	}
	if err := w.Close(); err != nil {
		panic(err)
	}
	if err := out.Close(); err != nil {
		panic(err)
	}
}
"#;
    fs::create_dir_all(scratch).unwrap();
    fs::write(scratch.join("main.go"), program).unwrap();
    let mut cmd = Command::new("go");
    cmd.args(["run", "main.go"]).arg(zip).arg(prefix);
    for (name, contents) in files {
        cmd.args([name, contents]);
    }
    let out = cmd
        .current_dir(scratch)
        .env("GOWORK", "off")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "making the module zip: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The `go.sum` lines of `module@version`, as downloading it reports them.
/// Leaves it in the module cache.
fn go_sum_lines(scratch: &Path, module: &str, version: &str) -> String {
    let out = Command::new("go")
        .args(["mod", "download", "-json", &format!("{module}@{version}")])
        .current_dir(scratch)
        .env("GOWORK", "off")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "downloading from the proxy: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    format!(
        "{module} {version} {}\n{module} {version}/go.mod {}\n",
        info["Sum"].as_str().unwrap(),
        info["GoModSum"].as_str().unwrap()
    )
}

#[test]
fn a_module_an_import_needs_is_downloaded_and_its_packages_found() {
    if Command::new("go").arg("version").output().is_err() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = encore_lib::paths::canonicalize(tmp.path()).unwrap();
    let modcache = root.join("modcache");

    // The proxy: the layout `GOPROXY=file://…` reads.
    let versions = root.join("proxy/example.com/dep/@v");
    fs::create_dir_all(&versions).unwrap();
    fs::write(versions.join("list"), "v1.0.0\n").unwrap();
    fs::write(
        versions.join("v1.0.0.info"),
        r#"{"Version":"v1.0.0","Time":"2024-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    fs::write(versions.join("v1.0.0.mod"), DEP_GO_MOD).unwrap();
    write_module_zip(
        &root.join("zipgen"),
        &versions.join("v1.0.0.zip"),
        "example.com/dep@v1.0.0",
        &[("go.mod", DEP_GO_MOD), ("dep.go", DEP_GO)],
    );

    let sdk = root.join("sdk");
    fs::create_dir_all(&sdk).unwrap();
    fs::write(sdk.join("go.mod"), "module sdk.encore.dev/v2\n\ngo 1.21\n").unwrap();

    // Set before anything here reads the environment, and only in this
    // binary's one test.
    // `file:///C:/…` on Windows, `file:///tmp/…` elsewhere.
    let proxy = root.join("proxy").display().to_string().replace('\\', "/");
    let proxy = format!(
        "file://{}{proxy}",
        if proxy.starts_with('/') { "" } else { "/" }
    );
    // SAFETY: see above.
    unsafe {
        std::env::set_var("GOPROXY", proxy);
        std::env::set_var("GOSUMDB", "off");
        std::env::set_var("GOMODCACHE", &modcache);
        // So the module cache can be removed, below and with the temp dir.
        std::env::set_var("GOFLAGS", "-modcacherw");
        std::env::set_var("GOTOOLCHAIN", "local");
        std::env::set_var("ENCORE_SDK_PATH", &sdk);
    }

    // The app's go.sum, from a download that is then thrown away: the
    // module is in the build list, and not on disk.
    let sums = go_sum_lines(&root, "example.com/dep", "v1.0.0");
    fs::remove_dir_all(&modcache).unwrap();

    let app = root.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("go.mod"),
        "module example.com/app\n\ngo 1.21\n\nrequire example.com/dep v1.0.0\n",
    )
    .unwrap();
    fs::write(app.join("go.sum"), sums).unwrap();
    fs::write(
        app.join("main.go"),
        "package main\n\nimport \"example.com/dep\"\n\nfunc main() { println(dep.Hello()) }\n",
    )
    .unwrap();

    let out = ParseSession::seed(app.clone()).output();
    assert_eq!(out.warnings, Vec::<String>::new());

    // Listed again once downloaded: the module is on disk, in the cache.
    let listing = module_graph(std::slice::from_ref(&app), false).expect("go list -m");
    let dep = listing
        .modules
        .iter()
        .find(|m| m.path == "example.com/dep")
        .expect("the module is in the build list");
    let dir = dep.dir.as_deref().expect("the module was downloaded");
    assert!(Path::new(dir).starts_with(&modcache), "{dir}");

    // And its package found through it, which the session kept.
    let kept = kept_packages(&app, &listing);
    let pkg = kept.get("example.com/dep").expect("the package was found");
    assert_eq!(&*pkg.name, "dep");
    assert_eq!(
        pkg.go_files.iter().map(|f| &**f).collect::<Vec<_>>(),
        ["dep.go"]
    );

    // The module cache cleaned: the listing kept on disk still says the
    // module is there. The next seed lists again, and downloads it again.
    fs::remove_dir_all(&modcache).unwrap();
    let out = ParseSession::seed(app.clone()).output();
    assert_eq!(out.warnings, Vec::<String>::new());
    assert!(Path::new(dir).is_dir(), "downloaded again: {dir}");
    let listing = module_graph(std::slice::from_ref(&app), false).expect("go list -m");
    assert!(kept_packages(&app, &listing).contains_key("example.com/dep"));
}
