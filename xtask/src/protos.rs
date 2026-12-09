//! Generate the Rust SDK's protobuf types from the repository's shared schemas.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use clap::Args;
use heck::{ToSnakeCase, ToUpperCamelCase};
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FieldDescriptorProto};

use crate::BuildError;

#[derive(Args)]
pub struct GenerateSdkProtosArgs {
    /// Check that committed generated sources match the schemas without writing them.
    #[arg(long)]
    check: bool,
}

type ProtoGenerator = fn(&Path, &Path) -> io::Result<()>;

pub fn generate(repo: &Path, args: &GenerateSdkProtosArgs) -> Result<(), BuildError> {
    let staging = tempfile::tempdir()?;
    let root = repo.join("proto");
    // Each generator's output directory, under crates/.
    let generators: [(&str, ProtoGenerator); 3] = [
        ("encore_runtimecfg/src/generated", runtimecfg),
        ("encore_telemetry/src/otlp/generated", otlp),
        ("encore_sdk_core/src/generated", sdk_core),
    ];
    // Generate everything before updating checked-in files, so protoc errors
    // cannot leave only part of the SDK updated.
    for (name, generate) in generators {
        let output = staging.path().join(name);
        fs::create_dir_all(&output)?;
        generate(&root, &output)?;
    }
    let mut stale = false;
    for (name, _) in generators {
        let output = staging.path().join(name);
        let destination = repo.join("crates").join(name);
        stale |= sync(&output, &destination, args.check)?;
    }
    if args.check && stale {
        return Err(io::Error::other(
            "SDK protobuf types are stale; run cargo xtask generate-sdk-protos",
        )
        .into());
    }
    Ok(())
}

fn sources(dir: &Path) -> io::Result<BTreeMap<std::ffi::OsString, Vec<u8>>> {
    let mut result = BTreeMap::new();
    if dir.exists() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "rs") {
                result.insert(entry.file_name(), fs::read(entry.path())?);
            }
        }
    }
    Ok(result)
}

fn sync(output: &Path, destination: &Path, check: bool) -> io::Result<bool> {
    let expected = sources(output)?;
    let existing = sources(destination)?;
    let mut stale = false;
    for (name, content) in &expected {
        if existing.get(name) == Some(content) {
            continue;
        }
        stale = true;
        eprintln!(
            "{}: {}",
            if check { "stale" } else { "generate" },
            destination.join(name).display()
        );
        if !check {
            fs::create_dir_all(destination)?;
            fs::write(destination.join(name), content)?;
        }
    }
    for name in existing.keys().filter(|name| !expected.contains_key(*name)) {
        stale = true;
        eprintln!("obsolete: {}", destination.join(name).display());
        if !check {
            fs::remove_file(destination.join(name))?;
        }
    }
    Ok(stale)
}

fn runtimecfg(root: &Path, output: &Path) -> io::Result<()> {
    let protos = [
        root.join("encore/runtime/v1/runtime.proto"),
        root.join("encore/runtime/v1/infra.proto"),
        root.join("encore/runtime/v1/redaction.proto"),
        root.join("encore/runtime/v1/secretdata.proto"),
        root.join("encore/runtime/v1/container.proto"),
    ];

    let mut config = prost_build::Config::new();
    config.out_dir(output);
    // Secret header Debug is redacted in encore_runtimecfg::observability.
    config.skip_debug([
        ".encore.runtime.v1.HeaderAuth",
        ".encore.runtime.v1.OtlpHttp",
        ".encore.runtime.v1.OtlpGrpc",
    ]);
    // Runtime-config maps stay HashMap, matching the code that builds them. The
    // exception is the container spec: it is baked into an image layer, which
    // must be byte-identical across builds of the same app, and prost encodes
    // HashMaps in arbitrary order.
    config.btree_map([
        ".encore.runtime.v1.Process",
        ".encore.runtime.v1.Endpoint.tags",
        ".encore.runtime.v1.ContainerSpec.gateway_cors",
        ".encore.runtime.v1.ContainerSpec.gateway_paths",
        ".encore.runtime.v1.ContainerSpec.gateway_csrf",
    ]);

    // A runtime config can also be written as JSON (see `encoding`): every
    // type deserializes, with its fields and variants in snake_case. A message
    // leaves out what it doesn't set, as in protobuf, and an unknown field is
    // an error rather than silently ignored.
    config.type_attribute(".", "#[derive(serde::Deserialize)]");
    config.type_attribute(".", "#[serde(rename_all = \"snake_case\")]");
    config.message_attribute(".", "#[serde(default, deny_unknown_fields)]");
    config.type_attribute(
        ".encore.runtime.v1.HeaderAuth",
        "#[serde(from = \"crate::observability::JsonHeaderAuth\")]",
    );
    for message in ["OtlpHttp", "OtlpGrpc"] {
        config.field_attribute(
            format!(".encore.runtime.v1.{message}.headers"),
            "#[deprecated]",
        );
        config.field_attribute(
            format!(".encore.runtime.v1.{message}.headers"),
            "#[serde(deserialize_with = \"crate::observability::secret_headers\")]",
        );
    }
    // Infra configs serialize typed JSON scrub paths.
    config.type_attribute(
        ".encore.runtime.v1.ScrubPath",
        "#[derive(serde::Serialize)]",
    );

    // The fields serde can't read as prost generates them get a reader of
    // their own (in `crate::json`): enums are `i32`s, `bytes` would be arrays
    // of numbers, and the well-known types implement no serde at all.
    let fds = config.load_fds(&protos, &[root])?;
    for file in &fds.file {
        let package = file.package();
        for message in &file.message_type {
            json_readers(&mut config, package, &format!(".{package}"), message);
        }
    }
    config.compile_fds(fds)?;

    // The service a process takes Pub/Sub pushes on, at the socket its
    // runtime config names: served by the SDK core, called by the gateway.
    // And the one a gateway program has its calls signed and verified on:
    // served by the supervisor, called by the program. Not config, so none
    // of the JSON readers above.
    tonic_prost_build::configure()
        .out_dir(output)
        .emit_rerun_if_changed(false)
        .build_client(true)
        .build_server(true)
        .compile_protos(
            &[
                root.join("encore/runtime/push/v1/push.proto"),
                root.join("encore/runtime/signing/v1/signing.proto"),
            ],
            &[root.to_path_buf()],
        )
}

/// Adds a JSON reader to each field of `message`, and of the messages nested
/// in it, that needs one.
fn json_readers(
    config: &mut prost_build::Config,
    package: &str,
    parent: &str,
    message: &DescriptorProto,
) {
    let path = format!("{parent}.{}", message.name());
    for field in &message.field {
        let Some(reader) = reader(package, field) else {
            continue;
        };
        // A variant of a oneof is matched by the oneof's path.
        let oneof = field
            .oneof_index
            .filter(|_| !field.proto3_optional())
            .map(|i| message.oneof_decl[i as usize].name());
        let (field_path, shape) = match oneof {
            Some(oneof) => (format!("{path}.{oneof}.{}", field.name()), ""),
            None => (format!("{path}.{}", field.name()), shape(field)),
        };
        config.field_attribute(
            field_path,
            format!("#[serde(deserialize_with = \"crate::json::{shape}{reader}\")]"),
        );
    }
    for nested in &message.nested_type {
        json_readers(config, package, &path, nested);
    }
}

/// The reader of one value of `field`, if it needs one: a function in
/// `crate::json`, with the enum it reads for an enum field.
fn reader(package: &str, field: &FieldDescriptorProto) -> Option<String> {
    match field.r#type() {
        Type::Enum => Some(format!(
            "enumeration::<{}, _>",
            rust_type(package, field.type_name())
        )),
        Type::Bytes => Some("bytes".to_string()),
        Type::Message => match field.type_name() {
            ".google.protobuf.Duration" => Some("duration".to_string()),
            ".google.protobuf.Timestamp" => Some("timestamp".to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// How a field outside a oneof holds its value, as the module of
/// `crate::json` its reader is in: a repeated field holds a `Vec`, and a
/// message field or an explicitly optional one an `Option`.
fn shape(field: &FieldDescriptorProto) -> &'static str {
    if field.label() == Label::Repeated {
        "repeated::"
    } else if field.r#type() == Type::Message || field.proto3_optional() {
        "optional::"
    } else {
        ""
    }
}

/// The Rust path prost generates for the type a field names: its enclosing
/// messages become snake_case modules under `crate::pb`, and the type itself
/// is UpperCamelCase.
fn rust_type(package: &str, type_name: &str) -> String {
    let relative = type_name
        .strip_prefix(&format!(".{package}."))
        .unwrap_or_else(|| panic!("{type_name} is outside package {package}"));
    let mut parts: Vec<&str> = relative.split('.').collect();
    let name = parts.pop().expect("a type name has a last part");
    let mut path = String::from("crate::pb::");
    for module in parts {
        path.push_str(&module.to_snake_case());
        path.push_str("::");
    }
    path.push_str(&name.to_upper_camel_case());
    path
}

fn otlp(root: &Path, output: &Path) -> io::Result<()> {
    let protos = [
        root.join("opentelemetry/proto/common/v1/common.proto"),
        root.join("opentelemetry/proto/resource/v1/resource.proto"),
        root.join("opentelemetry/proto/trace/v1/trace.proto"),
        root.join("opentelemetry/proto/logs/v1/logs.proto"),
        root.join("opentelemetry/proto/metrics/v1/metrics.proto"),
        root.join("opentelemetry/proto/collector/trace/v1/trace_service.proto"),
        root.join("opentelemetry/proto/collector/logs/v1/logs_service.proto"),
        root.join("opentelemetry/proto/collector/metrics/v1/metrics_service.proto"),
    ];

    tonic_prost_build::configure()
        .out_dir(output)
        .emit_rerun_if_changed(false)
        .build_client(true)
        .build_server(true)
        .compile_protos(&protos, &[root.to_path_buf()])
}

fn sdk_core(root: &Path, output: &Path) -> io::Result<()> {
    let protos = [
        // Parser metadata closure (meta v2), consumed from ENCORE_APP_META.
        root.join("encore/parser/meta/v2/meta.proto"),
        root.join("encore/parser/meta/v2/resource.proto"),
        root.join("encore/parser/api/v1/api.proto"),
        root.join("encore/parser/schema/v2/schema.proto"),
        root.join("encore/parser/source/v1/source.proto"),
    ];

    // Parser-metadata map fields generate BTreeMap so serialized metadata is
    // deterministic, matching encore_lib's generation of the same protos.
    let mut config = prost_build::Config::new();
    config.out_dir(output);
    config.btree_map([".encore.parser"]);
    // Descriptor sets in metadata stay encoded, keeping the options
    // prost-types does not declare.
    config.extern_path(
        ".google.protobuf.FileDescriptorSet",
        "::encore_runtimecfg::descriptor_set::EncodedDescriptorSet",
    );
    config.compile_protos(&protos, &[root])?;

    // Generate the daemon client even when the consumer disables test-orchestration.
    // Its inclusion in the library remains feature-gated. This is the
    // gRPC client for the `TestOrchestration` stream. The daemon proto imports
    // the runtime/parser protos; `extern_path` points those references at the
    // modules `prost_build` already generated above (re-included in lib.rs under
    // `crate::encore::...`), so they are not regenerated and the client shares
    // sdk_core's `RuntimeConfig`/`AppData` types.
    {
        let daemon_proto = root.join("encore/daemon/v2/daemon.proto");
        tonic_prost_build::configure()
            .out_dir(output)
            .emit_rerun_if_changed(false)
            .build_server(false)
            .extern_path(".encore.runtime.v1", "crate::encore::runtime::v1")
            .extern_path(".encore.parser.meta.v2", "crate::encore::parser::meta::v2")
            .extern_path(".encore.parser.api.v1", "crate::encore::parser::api::v1")
            .extern_path(
                ".encore.parser.schema.v2",
                "crate::encore::parser::schema::v2",
            )
            .extern_path(
                ".encore.parser.source.v1",
                "crate::encore::parser::source::v1",
            )
            .compile_protos(&[daemon_proto], &[root.to_path_buf()])?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otlp_wire_fields_preserve_legacy_and_add_public_and_auth_maps() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("proto");
        let fds = prost_build::Config::new()
            .load_fds(&[root.join("encore/runtime/v1/infra.proto")], &[root])
            .unwrap();
        let file = fds
            .file
            .iter()
            .find(|f| f.name() == "encore/runtime/v1/infra.proto")
            .unwrap();
        let message = |name: &str| file.message_type.iter().find(|m| m.name() == name).unwrap();
        let field = |m: &DescriptorProto, name: &str, number, ty| {
            assert!(
                m.field
                    .iter()
                    .any(|f| f.name() == name && f.number() == number && f.r#type() == ty)
            );
        };
        for name in ["OtlpHttp", "OtlpGrpc"] {
            let m = message(name);
            assert!(m.reserved_range.is_empty());
            assert!(m.reserved_name.is_empty());
            assert_eq!(m.field.len(), 4);
            field(m, "endpoint", 1, Type::String);
            field(m, "headers", 2, Type::Message);
            field(m, "auth", 3, Type::Message);
            let auth = m.field.iter().find(|f| f.name() == "auth").unwrap();
            assert_eq!(auth.type_name(), ".encore.runtime.v1.RequestAuth");
            field(m, "public_headers", 4, Type::Message);
            let legacy = m.field.iter().find(|f| f.name() == "headers").unwrap();
            assert!(legacy.options.as_ref().unwrap().deprecated());
            for (field_name, entry_name, ty) in [
                ("headers", "HeadersEntry", Type::Message),
                ("public_headers", "PublicHeadersEntry", Type::String),
            ] {
                let map_field = m.field.iter().find(|f| f.name() == field_name).unwrap();
                assert_eq!(
                    map_field.type_name(),
                    format!(".encore.runtime.v1.{name}.{entry_name}")
                );
                let entry = m
                    .nested_type
                    .iter()
                    .find(|m| m.name() == entry_name)
                    .unwrap();
                assert!(entry.options.as_ref().unwrap().map_entry());
                field(entry, "key", 1, Type::String);
                field(entry, "value", 2, ty);
                if ty == Type::Message {
                    assert_eq!(entry.field[1].type_name(), ".encore.runtime.v1.SecretData");
                }
            }
        }
        let auth = message("RequestAuth");
        field(auth, "header", 1, Type::Message);
        field(auth, "aws_sigv4", 2, Type::Message);
        field(auth, "google_access_token", 3, Type::Message);
        assert_eq!(auth.field.len(), 3);
        assert!(auth.reserved_range.is_empty());
        assert!(auth.reserved_name.is_empty());
        assert_eq!(auth.oneof_decl.len(), 1);
        assert_eq!(auth.oneof_decl[0].name(), "method");
        assert!(auth.field.iter().all(|f| f.oneof_index == Some(0)));
        for (name, message) in [
            ("header", "HeaderAuth"),
            ("aws_sigv4", "AwsSigV4Auth"),
            ("google_access_token", "GoogleAccessTokenAuth"),
        ] {
            let method = auth.field.iter().find(|f| f.name() == name).unwrap();
            assert_eq!(method.type_name(), format!(".encore.runtime.v1.{message}"));
        }
        assert!(
            !file
                .message_type
                .iter()
                .any(|m| m.name() == "HeaderMapAuth")
        );
        let map = message("HeaderAuth");
        assert_eq!(map.field.len(), 3);
        field(map, "name", 1, Type::String);
        field(map, "value", 2, Type::Message);
        assert_eq!(map.field[1].type_name(), ".encore.runtime.v1.SecretData");
        field(map, "headers", 3, Type::Message);
        for name in ["name", "value"] {
            let field = map.field.iter().find(|field| field.name() == name).unwrap();
            assert!(
                field
                    .options
                    .as_ref()
                    .is_some_and(|options| options.deprecated()),
                "{name} must be deprecated"
            );
        }
        assert!(
            !map.field[2]
                .options
                .as_ref()
                .is_some_and(|options| options.deprecated())
        );
        assert_eq!(
            map.field[2].type_name(),
            ".encore.runtime.v1.HeaderAuth.HeadersEntry"
        );
        assert!(map.reserved_name.is_empty());
        assert!(map.reserved_range.is_empty());
        let entry = &map.nested_type[0];
        assert!(entry.options.as_ref().unwrap().map_entry());
        field(entry, "key", 1, Type::String);
        field(entry, "value", 2, Type::Message);
        assert_eq!(entry.field[1].type_name(), ".encore.runtime.v1.SecretData");
    }

    #[test]
    fn standalone_collector_schema_is_removed_and_tags_reserved() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../proto");
        let output = tempfile::tempdir().unwrap();
        let fds = prost_build::Config::new()
            .out_dir(output.path())
            .load_fds(
                &[
                    root.join("encore/runtime/v1/infra.proto"),
                    root.join("encore/runtime/v1/runtime.proto"),
                ],
                &[root],
            )
            .unwrap();
        let messages: Vec<_> = fds
            .file
            .iter()
            .filter(|file| file.package() == "encore.runtime.v1")
            .flat_map(|file| &file.message_type)
            .collect();
        let deployment = messages.iter().find(|m| m.name() == "Deployment").unwrap();
        let infrastructure = messages
            .iter()
            .find(|m| m.name() == "Infrastructure")
            .unwrap();
        let resources = infrastructure
            .nested_type
            .iter()
            .find(|m| m.name() == "Resources")
            .unwrap();
        for (message, tag, name) in [
            (resources, 8, "trace_collectors"),
            (*deployment, 12, "hosted_trace_collectors"),
        ] {
            assert!(
                message
                    .field
                    .iter()
                    .all(|f| f.number() != tag && f.name() != name)
            );
            assert!(message.reserved_name.iter().any(|n| n == name));
            assert!(
                message
                    .reserved_range
                    .iter()
                    .any(|range| range.start() <= tag && tag < range.end())
            );
        }
        for name in [
            "TraceCollector",
            "TraceSampling",
            "TracePolicy",
            "TraceCollectorTuning",
        ] {
            assert!(messages.iter().all(|m| m.name() != name), "{name} remains");
        }
        // Exporters consume these types independently of collector config.
        for name in [
            "TelemetryDestination",
            "OtlpGrpc",
            "OtlpHttp",
            "RequestAuth",
        ] {
            assert!(messages.iter().any(|m| m.name() == name), "{name} missing");
        }
    }

    #[test]
    fn check_preserves_stale_sources_and_generation_reconciles_them() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("output");
        let destination = tmp.path().join("generated");
        fs::create_dir_all(&output).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(output.join("types.rs"), "new types").unwrap();
        fs::write(destination.join("types.rs"), "old types").unwrap();
        fs::write(destination.join("obsolete.rs"), "obsolete").unwrap();

        assert!(sync(&output, &destination, true).unwrap());
        assert_eq!(
            fs::read_to_string(destination.join("types.rs")).unwrap(),
            "old types"
        );
        assert!(destination.join("obsolete.rs").exists());
        assert!(sync(&output, &destination, false).unwrap());
        assert_eq!(
            fs::read_to_string(destination.join("types.rs")).unwrap(),
            "new types"
        );
        assert!(!destination.join("obsolete.rs").exists());
        assert!(!sync(&output, &destination, true).unwrap());
    }
}
