//! Each protoc plugin a gRPC client's messages are generated with, run
//! through `encore_clientgen::plugin` on the conformance suite's protos
//! (`tests/conformance/grpc-clients/proto`), as the parser stores them: it
//! generates their files, and, where `protoc` is installed, the very files it
//! generates under `protoc`.
//!
//! The plugins are the staged components (`cargo xtask stage-components`;
//! see `support/plugins.rs`).

#[path = "support/plugins.rs"]
mod plugins;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use encore_clientgen::plugin::{self, Plugin};
use prost::Message as _;

fn conformance_protos() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/grpc-clients/proto")
}

const FILES: [&str; 2] = [
    "conformance/v1/conformance.proto",
    "conformance/v1/presence.proto",
];

/// The suite's protos compiled as the parser stores a gRPC entry's: with
/// their imports, `descriptor.proto` first, the source info of the suite's
/// own files and none of the bundled ones'.
fn stored_set() -> Vec<u8> {
    let root = conformance_protos();
    let mut resolver = protox::file::ChainFileResolver::new();
    resolver.add(protox::file::IncludeFileResolver::new(root.clone()));
    resolver.add(protox::file::GoogleFileResolver::new());
    let mut compiler = protox::Compiler::with_file_resolver(resolver);
    compiler.include_imports(true);
    compiler.include_source_info(true);
    compiler
        .open_files(std::iter::once("google/protobuf/descriptor.proto").chain(FILES))
        .unwrap();
    let mut set =
        prost_types::FileDescriptorSet::decode(compiler.encode_file_descriptor_set().as_slice())
            .unwrap();
    // The bundled files have none in the stored set; prost_types keeps all
    // this set has, as it has no extension options.
    for file in &mut set.file {
        if !FILES.contains(&file.name()) {
            file.source_code_info = None;
        }
    }
    set.encode_to_vec()
}

/// What each plugin is given: Go needs the package the files are in.
fn parameter(plugin: Plugin) -> &'static str {
    match plugin {
        Plugin::Go => {
            "paths=source_relative,\
             Mconformance/v1/conformance.proto=example.com/conformance/v1;conformancev1,\
             Mconformance/v1/presence.proto=example.com/conformance/v1;conformancev1"
        }
        Plugin::Es => "target=ts",
        Plugin::Py => "",
    }
}

/// What `plugin` generates for the suite's protos under `protoc`, which runs
/// it with a script of its own. `None` without a `protoc`.
#[cfg(unix)]
fn under_protoc(plugin: Plugin) -> Option<BTreeMap<String, String>> {
    use std::os::unix::fs::PermissionsExt as _;
    if std::process::Command::new("protoc")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("no protoc on PATH: not comparing with what it generates");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let command = plugins::command(plugin);
    let quote = |s: &std::ffi::OsStr| format!("'{}'", s.to_string_lossy().replace('\'', r"'\''"));
    let script = dir.path().join("plugin.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec {}\n",
            command
                .argv
                .iter()
                .map(|a| quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let status = std::process::Command::new("protoc")
        .arg(format!("--plugin=protoc-gen-x={}", script.display()))
        .arg(format!("--x_out={}:{}", parameter(plugin), out.display()))
        .arg("-I")
        .arg(conformance_protos())
        .args(FILES)
        .status()
        .unwrap();
    assert!(status.success(), "protoc running {plugin} failed");
    let mut files = BTreeMap::new();
    collect(&out, &out, &mut files);
    Some(files)
}

#[cfg(unix)]
fn collect(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(base, &path, out);
        } else {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.insert(rel, std::fs::read_to_string(&path).unwrap());
        }
    }
}

#[test]
fn each_plugin_generates_the_conformance_messages() {
    let staged = plugins::staged();
    let set = stored_set();
    let files: Vec<String> = FILES.iter().map(|f| f.to_string()).collect();
    for plugin in Plugin::ALL {
        let generated = plugin::run(
            &staged,
            plugin,
            &plugin::Request {
                descriptor_set: &set,
                files: &files,
                parameter: parameter(plugin),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // A file of messages for each proto, with what the proto says of
        // them.
        let stems: BTreeSet<&str> = generated
            .iter()
            .filter_map(|f| f.path.rsplit('/').next())
            .map(|name| name.split(['.', '_']).next().unwrap_or(name))
            .collect();
        assert!(
            stems.contains("conformance") && stems.contains("presence"),
            "{plugin}: {:?}",
            generated.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        assert!(generated.iter().all(|f| !f.contents.is_empty()), "{plugin}");
        // Comments come through: the proto's own, from its source info.
        let conformance = generated
            .iter()
            .find(|f| f.path.contains("conformance") && !f.path.contains("presence"))
            .unwrap();
        assert!(
            conformance.contents.contains("only ever travels in an Any"),
            "{plugin} lost the proto's comments:\n{}",
            conformance.contents
        );

        #[cfg(unix)]
        if let Some(protocs) = under_protoc(plugin) {
            let ours: BTreeMap<String, String> = generated
                .into_iter()
                .map(|f| (f.path, f.contents))
                .collect();
            // protoc names itself in protoc-gen-go's header; Encore leaves
            // the compiler version unset (`protoc (unknown)`).
            let ours = ours
                .into_iter()
                .map(|(path, contents)| (path, without_protoc_version(&contents)))
                .collect::<BTreeMap<_, _>>();
            let protocs = protocs
                .into_iter()
                .map(|(path, contents)| (path, without_protoc_version(&contents)))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(ours, protocs, "{plugin} generates otherwise under protoc");
        }
    }
}

/// `contents` with protoc-gen-go's line naming the compiler taken out.
fn without_protoc_version(contents: &str) -> String {
    contents
        .lines()
        .filter(|l| !l.starts_with("// \tprotoc "))
        .collect::<Vec<_>>()
        .join("\n")
}
