use std::path::{Path, PathBuf};

use super::*;

/// The conformance suite's protos (`tests/conformance/grpc-clients/proto`).
fn conformance_protos() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/grpc-clients/proto")
}

/// `files` under `root` compiled as the parser stores a gRPC entry's: with
/// their imports, `descriptor.proto` first, and source info for the files
/// under `root` alone.
fn stored_set(root: &Path, files: &[&str]) -> Vec<u8> {
    let mut resolver = protox::file::ChainFileResolver::new();
    resolver.add(protox::file::IncludeFileResolver::new(root.to_path_buf()));
    resolver.add(protox::file::GoogleFileResolver::new());
    let mut compiler = protox::Compiler::with_file_resolver(resolver);
    compiler.include_imports(true);
    compiler.include_source_info(true);
    compiler
        .open_files(
            std::iter::once("google/protobuf/descriptor.proto").chain(files.iter().copied()),
        )
        .unwrap();
    let own: HashSet<String> = compiler
        .files()
        .filter(|f| f.path().is_some_and(|p| p.starts_with(root)))
        .map(|f| f.name().to_string())
        .collect();
    let mut set = FileSet::decode(compiler.encode_file_descriptor_set().as_slice()).unwrap();
    for file in &mut set.file {
        let name = prost_types::FileDescriptorProto::decode(file.as_slice())
            .unwrap()
            .name()
            .to_string();
        if !own.contains(&name)
            && let Some(stripped) = without_field(file, SOURCE_CODE_INFO)
        {
            *file = stripped;
        }
    }
    set.encode_to_vec()
}

/// The `CodeGeneratorRequest` `protoc` gives a plugin for `files` under
/// `root` with `parameter`, captured by a plugin that writes it down. `None`
/// without a `protoc` to run.
#[cfg(unix)]
fn protocs_request(root: &Path, files: &[&str], parameter: &str) -> Option<CodeGeneratorRequest> {
    use std::os::unix::fs::PermissionsExt as _;
    if std::process::Command::new("protoc")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("no protoc on PATH: not comparing with its request");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let captured = dir.path().join("request.bin");
    let plugin = dir.path().join("protoc-gen-capture");
    // Answers that it supports proto3 optional, with no files.
    std::fs::write(
        &plugin,
        format!(
            "#!/bin/sh\ncat > '{}'\nprintf '\\020\\001'\n",
            captured.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let status = std::process::Command::new("protoc")
        .arg(format!("--plugin=protoc-gen-capture={}", plugin.display()))
        .arg(format!("--capture_out={parameter}:{}", out.display()))
        .arg("-I")
        .arg(root)
        .args(files)
        .status()
        .unwrap();
    assert!(status.success(), "protoc failed");
    let bytes = std::fs::read(captured).unwrap();
    Some(CodeGeneratorRequest::decode(bytes.as_slice()).unwrap())
}

/// A file's bytes without its source info.
fn without_source(file: &[u8]) -> Vec<u8> {
    without_field(file, SOURCE_CODE_INFO).unwrap_or_else(|| file.to_vec())
}

/// Each source location's path and comments, of those with comments, by
/// path.
fn comments(file: &[u8]) -> BTreeMap<Vec<i32>, (String, String, Vec<String>)> {
    let file = prost_types::FileDescriptorProto::decode(file).unwrap();
    file.source_code_info
        .unwrap_or_default()
        .location
        .into_iter()
        .filter(|l| {
            l.leading_comments.is_some()
                || l.trailing_comments.is_some()
                || !l.leading_detached_comments.is_empty()
        })
        .map(|l| {
            (
                l.path.clone(),
                (
                    l.leading_comments().to_string(),
                    l.trailing_comments().to_string(),
                    l.leading_detached_comments.clone(),
                ),
            )
        })
        .collect()
}

fn name_of(file: &[u8]) -> String {
    prost_types::FileDescriptorProto::decode(file)
        .unwrap()
        .name()
        .to_string()
}

/// Checks `ours` is `protoc`'s request but for what the module docs say
/// differs: no compiler version, and no source info for the files that are
/// not generated (which `protoc` gives every file).
fn assert_protocs(ours: &CodeGeneratorRequest, protocs: &CodeGeneratorRequest) {
    assert_eq!(ours.file_to_generate, protocs.file_to_generate);
    let generated = &ours.file_to_generate;
    assert_eq!(ours.parameter, protocs.parameter);
    assert_eq!(ours.compiler_version, None);
    let names = |files: &[Vec<u8>]| files.iter().map(|f| name_of(f)).collect::<Vec<_>>();
    assert_eq!(names(&ours.proto_file), names(&protocs.proto_file));
    // protoc sends source_file_descriptors from 26 on, and an older one none
    // (CI's is 23): ours are then the files to generate, in proto_file's order.
    let protoc_sends_sources = !protocs.source_file_descriptors.is_empty();
    if protoc_sends_sources {
        assert_eq!(
            names(&ours.source_file_descriptors),
            names(&protocs.source_file_descriptors)
        );
    } else {
        let in_order: Vec<String> = names(&ours.proto_file)
            .into_iter()
            .filter(|name| generated.contains(name))
            .collect();
        assert_eq!(names(&ours.source_file_descriptors), in_order);
    }
    let mut compared = vec![("proto_file", &ours.proto_file, &protocs.proto_file)];
    if protoc_sends_sources {
        compared.push((
            "source_file_descriptors",
            &ours.source_file_descriptors,
            &protocs.source_file_descriptors,
        ));
    }
    for (field, ours, protocs) in compared {
        for (a, b) in ours.iter().zip(protocs) {
            let name = name_of(a);
            if generated.contains(&name) {
                // protox's source info is not protoc's to the byte, but has
                // the same comments where protoc has them.
                assert_eq!(without_source(a), without_source(b), "{field} {name}");
                assert_eq!(comments(a), comments(b), "{field} {name}");
            } else if name.starts_with("google/protobuf/") {
                // protox bundles the well-known types of another protobuf
                // release than protoc's.
            } else {
                assert_eq!(without_source(a), without_source(b), "{field} {name}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn the_request_is_the_one_protoc_builds() {
    let root = conformance_protos();
    let files = [
        "conformance/v1/conformance.proto",
        "conformance/v1/presence.proto",
    ];
    let set = stored_set(&root, &files);
    let to_generate: Vec<String> = files.iter().map(|f| f.to_string()).collect();
    let built = build_request(&Request {
        descriptor_set: &set,
        files: &to_generate,
        parameter: "target=ts",
    })
    .unwrap();
    // The conformance proto has proto3 optional fields; presence.proto is
    // proto2.
    assert_eq!(built.optional, ["conformance/v1/conformance.proto"]);
    let ours = CodeGeneratorRequest::decode(built.encoded.as_slice()).unwrap();
    // descriptor.proto is in the set, but nothing generated imports it.
    assert!(
        !ours
            .proto_file
            .iter()
            .any(|f| name_of(f) == "google/protobuf/descriptor.proto")
    );
    if let Some(protocs) = protocs_request(&root, &files, "target=ts") {
        assert_protocs(&ours, &protocs);
    }
}

/// A file with custom options, one of them of source retention, which
/// `proto_file` has without (and without its source locations), and
/// `source_file_descriptors` with.
#[cfg(unix)]
#[test]
fn options_of_source_retention_are_stripped_as_protoc_strips_them() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("opts/v1")).unwrap();
    std::fs::write(
        dir.path().join("opts/v1/options.proto"),
        r#"syntax = "proto3";
package opts.v1;
import "google/protobuf/descriptor.proto";

extend google.protobuf.FieldOptions {
  // Kept: of runtime retention.
  string tag = 50001;
  // Stripped from proto_file.
  string note = 50002 [retention = RETENTION_SOURCE];
}

extend google.protobuf.MessageOptions {
  bool internal = 50003 [retention = RETENTION_SOURCE];
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("opts/v1/item.proto"),
        r#"syntax = "proto3";
package opts.v1;
import "opts/v1/options.proto";

// An item.
message Item {
  option (opts.v1.internal) = true;
  // Its name.
  string name = 1 [(opts.v1.tag) = "n", (opts.v1.note) = "only for the compiler"];
  optional int32 count = 2 [(opts.v1.note) = "x"];
}
"#,
    )
    .unwrap();
    let files = ["opts/v1/item.proto"];
    let set = stored_set(dir.path(), &files);
    let to_generate = vec![files[0].to_string()];
    let built = build_request(&Request {
        descriptor_set: &set,
        files: &to_generate,
        parameter: "",
    })
    .unwrap();
    let ours = CodeGeneratorRequest::decode(built.encoded.as_slice()).unwrap();
    assert_eq!(ours.parameter, None);
    let item = |files: &[Vec<u8>]| {
        files
            .iter()
            .find(|f| name_of(f) == "opts/v1/item.proto")
            .cloned()
            .unwrap()
    };
    // The source-retention options are gone from proto_file, the other kept;
    // all are in source_file_descriptors.
    let has = |file: &[u8], value: &[u8]| file.windows(value.len()).any(|w| w == value);
    let stripped = item(&ours.proto_file);
    assert!(has(&stripped, b"n"));
    assert!(!has(&stripped, b"only for the compiler"));
    assert!(has(
        &item(&ours.source_file_descriptors),
        b"only for the compiler"
    ));
    // Compared with a protoc that strips them from proto_file itself, as
    // protoc does from 26 on; an older one (CI's is 23) sends them, and its
    // request is not the one this builds.
    if let Some(protocs) = protocs_request(dir.path(), &files, "") {
        if has(&item(&protocs.proto_file), b"only for the compiler") {
            eprintln!("protoc keeps options of source retention in proto_file: not comparing");
        } else {
            assert_protocs(&ours, &protocs);
        }
    }
}

fn response(r: CodeGeneratorResponse) -> Vec<u8> {
    r.encode_to_vec()
}

fn file(name: Option<&str>, content: &str) -> ResponseFile {
    ResponseFile {
        name: name.map(str::to_string),
        content: Some(content.to_string()),
        ..Default::default()
    }
}

#[test]
fn a_response_s_files_are_read_and_its_error_is_surfaced() {
    let ok = response(CodeGeneratorResponse {
        supported_features: Some(FEATURE_PROTO3_OPTIONAL),
        file: vec![file(Some("a_pb.ts"), "one"), file(None, " two")],
        ..Default::default()
    });
    let files = read_response(Plugin::Es, &ok, &["a.proto".to_string()]).unwrap();
    assert_eq!(
        files,
        [GeneratedFile {
            path: "a_pb.ts".into(),
            contents: "one two".into()
        }]
    );

    let failed = response(CodeGeneratorResponse {
        error: Some("a.proto: something is wrong".into()),
        ..Default::default()
    });
    let err = read_response(Plugin::Go, &failed, &[])
        .unwrap_err()
        .to_string();
    assert_eq!(err, "protoc-gen-go: a.proto: something is wrong");
}

#[test]
fn a_plugin_without_proto3_optional_is_refused_for_a_file_using_it() {
    let old = response(CodeGeneratorResponse {
        file: vec![file(Some("a_pb2.py"), "")],
        ..Default::default()
    });
    // Fine for a file that does not use it.
    assert!(read_response(Plugin::Py, &old, &[]).is_ok());
    let err = read_response(Plugin::Py, &old, &["a.proto".to_string()])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("a.proto is a proto3 file that contains optional fields"),
        "{err}"
    );
}

#[test]
fn insertion_points_are_refused() {
    let inserting = response(CodeGeneratorResponse {
        supported_features: Some(FEATURE_PROTO3_OPTIONAL),
        file: vec![ResponseFile {
            name: Some("a_pb.ts".into()),
            insertion_point: Some("imports".into()),
            content: Some("x".into()),
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(read_response(Plugin::Es, &inserting, &[]).is_err());
}

#[test]
fn a_set_without_source_info_is_as_it_was() {
    let root = conformance_protos();
    let set = stored_set(&root, &["conformance/v1/conformance.proto"]);
    let stripped = without_source_info(&set).unwrap();
    assert!(stripped.len() < set.len());
    let decoded = prost_types::FileDescriptorSet::decode(stripped.as_slice()).unwrap();
    assert!(decoded.file.iter().all(|f| f.source_code_info.is_none()));
    // And once stripped, stripping changes nothing.
    assert_eq!(without_source_info(&stripped).unwrap(), stripped);
}

#[test]
fn a_command_s_failure_says_what_it_said() {
    #[cfg(unix)]
    {
        let cmd = Command::new(["sh", "-c", "cat >/dev/null; echo broken >&2; exit 3"]);
        let err = cmd.run(Plugin::Go, b"request").unwrap_err();
        assert!(
            err.contains("protoc-gen-go failed") && err.contains("broken"),
            "{err}"
        );
        let echo = Command::new(["cat"]);
        assert_eq!(echo.run(Plugin::Go, b"request").unwrap(), b"request");
    }
    let err = NoPlugins.run(Plugin::Es, b"").unwrap_err();
    assert_eq!(err, "protoc-gen-es is not available here");
}

#[test]
fn a_long_chain_of_imports_takes_no_more_of_the_stack() {
    // f0 imports f1, which imports f2, … : on a thread with a small stack,
    // a frame per import would overflow it.
    const DEPTH: usize = 20_000;
    let file = (0..DEPTH)
        .map(|i| prost_types::FileDescriptorProto {
            name: Some(format!("f{i}.proto")),
            package: Some(format!("p{i}")),
            dependency: (i + 1 < DEPTH)
                .then(|| format!("f{}.proto", i + 1))
                .into_iter()
                .collect(),
            syntax: Some("proto3".to_string()),
            ..Default::default()
        })
        .collect();
    let set = prost_types::FileDescriptorSet { file }.encode_to_vec();
    let encoded = std::thread::Builder::new()
        .stack_size(256 << 10)
        .spawn(move || {
            let files = ["f0.proto".to_string()];
            let request = Request {
                descriptor_set: &set,
                files: &files,
                parameter: "",
            };
            build_request(&request).map(|built| built.encoded)
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
    let request = CodeGeneratorRequest::decode(encoded.as_slice()).unwrap();
    // Dependencies first: the end of the chain, then each file importing it.
    assert_eq!(request.proto_file.len(), DEPTH);
    assert_eq!(
        name_of(&request.proto_file[0]),
        format!("f{}.proto", DEPTH - 1)
    );
    assert_eq!(name_of(&request.proto_file[DEPTH - 1]), "f0.proto");
}
