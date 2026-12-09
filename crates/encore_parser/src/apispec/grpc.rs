//! gRPC frontend: compiles a service's `.proto` sources to a
//! `FileDescriptorSet` (with protox, entirely in memory), resolves which gRPC
//! services the entry exposes, and extracts the per-method inventory.
//!
//! Import resolution is strict: an import path that resolves in more than one
//! source root (the entry's `protos` dir, or any app-level include root) is a
//! diagnostic rather than protoc's silent first-match-wins. User roots do
//! shadow protox's bundled well-known types (`google/protobuf/*.proto`),
//! matching protoc convention for vendored WKTs.
//!
//! Exposure defaults to the gRPC services *defined* in the entry's own dir —
//! never ones that arrive via imports from shared roots, which may define
//! services that aren't this service's to expose. An explicit `services` list
//! may name anything in the compiled set.
//!
//! Each method's sensitivity and Redaction come from [`redaction`].
//!
//! [`stored_endpoints`] extracts the same inventory from a stored descriptor
//! set, which keeps every mark.

mod redaction;

use std::collections::BTreeMap;

use encore_api_annotations::grpc::{PROTO_IMPORT_PATH, PROTO_SOURCE};
use prost::Message;
use prost_types::{FileDescriptorSet, SourceCodeInfo};
use protox::file::{ChainFileResolver, File, FileResolver};
use protox::prost_reflect::{DescriptorPool, MethodDescriptor};

use crate::ir::{Diagnostic, EndpointEncoding, ErrorCode, ExtractedEndpoint, SourceRange};

/// One source root's worth of `.proto` files.
#[derive(Debug, Clone)]
pub struct SourceSet {
    /// The root directory (workspace path), for ambiguity messages.
    pub origin: String,
    /// `(import path, file text)` for each `.proto` under the root. The import
    /// path is the file's path relative to the root, `/`-separated on every
    /// platform: protox names files, and resolves imports, that way.
    pub files: Vec<(String, String)>,
}

/// The compile result.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct Output {
    /// The encoded `FileDescriptorSet` (all compiled files including
    /// transitive imports), with source info for the app's own files alone
    /// (see [`compile`]).
    pub descriptor_set: Vec<u8>,
    /// The exposed gRPC services' fully-qualified names, sorted.
    pub services: Vec<String>,
    /// One endpoint per method of each exposed service (`spec_index` left 0).
    pub endpoints: Vec<ExtractedEndpoint>,
}

/// In-memory [`FileResolver`] over the merged source roots.
struct MemResolver {
    files: BTreeMap<String, String>,
}

impl FileResolver for MemResolver {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        match self.files.get(name) {
            Some(text) => File::from_source(name, text),
            None => Err(protox::Error::file_not_found(name)),
        }
    }
}

/// Serves Encore's annotations file (`encore/annotations.proto`), so protos
/// can mark Sensitive Endpoints without vendoring it. Sits below the user roots
/// in the chain — a user copy shadows it, like the well-known types.
struct AnnotationsResolver;

impl FileResolver for AnnotationsResolver {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        if name == PROTO_IMPORT_PATH {
            File::from_source(name, PROTO_SOURCE)
        } else {
            Err(protox::Error::file_not_found(name))
        }
    }
}

/// Compiles the entry's protos (with the include roots importable) and
/// resolves exposure. `anchor` is where set-level problems (ambiguous
/// imports, compile errors, unknown service names) are reported — the
/// service's config file.
pub fn compile(
    anchor: SourceRange,
    entry: &SourceSet,
    includes: &[SourceSet],
    config_services: Option<&[String]>,
) -> (Option<Output>, Vec<Diagnostic>) {
    let mut diags = Vec::new();

    // Merge the roots, entry first, detecting cross-root ambiguity. Insertion
    // order is the resolution order, so the first occurrence wins while the
    // diagnostic still fails the parse.
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_origin: BTreeMap<&str, &str> = BTreeMap::new();
    for set in std::iter::once(entry).chain(includes.iter()) {
        for (import_path, text) in &set.files {
            match seen_origin.get(import_path.as_str()) {
                Some(prev_origin) => {
                    diags.push(Diagnostic::error(
                        ErrorCode::InvalidApiSpec,
                        format!(
                            "import path {import_path:?} is ambiguous: it exists under both {prev_origin:?} and {:?}; every import path must resolve in exactly one root",
                            set.origin
                        ),
                        Some(anchor),
                    ));
                }
                None => {
                    seen_origin.insert(import_path, &set.origin);
                    merged.insert(import_path.clone(), text.clone());
                }
            }
        }
    }
    if !diags.is_empty() {
        return (None, diags);
    }

    // The app's own files, which keep their source info in the stored set.
    let own: std::collections::BTreeSet<String> = merged.keys().cloned().collect();
    let mut resolver = ChainFileResolver::new();
    resolver.add(MemResolver { files: merged });
    // Encore's annotations, then the bundled well-known types — both
    // shadowed by anything above.
    resolver.add(AnnotationsResolver);
    resolver.add(redaction::WellKnownResolver::new());

    let mut compiler = protox::Compiler::with_file_resolver(resolver);
    compiler.include_imports(true);
    compiler.include_source_info(true);
    // `descriptor.proto` first: options resolve against the pool's
    // `FieldOptions`, and only the one served declares `debug_redact`.
    let entry_paths: Vec<&str> = std::iter::once(redaction::DESCRIPTOR_PROTO)
        .chain(entry.files.iter().map(|(p, _)| p.as_str()))
        .collect();
    if let Err(err) = compiler.open_files(entry_paths) {
        diags.push(Diagnostic::error(
            ErrorCode::InvalidApiSpec,
            format!("failed to compile protos under {:?}: {err}", entry.origin),
            Some(anchor),
        ));
        return (None, diags);
    }
    let mut fds = compiler.file_descriptor_set();

    // Encore's options (`(encore.sensitive)`) are read from the compiler's
    // pool: prost_types drops extension options, so `fds` never sees them
    // (and the *stored* bytes must come from `encode_file_descriptor_set`,
    // below, for the same reason).
    let pool = compiler.descriptor_pool();

    // Doc comments come from source info.
    let source_info: BTreeMap<String, SourceCodeInfo> = fds
        .file
        .iter_mut()
        .filter_map(|f| {
            f.source_code_info
                .take()
                .map(|si| (f.name().to_string(), si))
        })
        .collect();

    // Every service FQN in the compiled set, and which are defined in the
    // entry's own files.
    let entry_files: std::collections::BTreeSet<&str> =
        entry.files.iter().map(|(p, _)| p.as_str()).collect();
    let mut all_services: std::collections::BTreeSet<String> = Default::default();
    let mut own_services: Vec<String> = Vec::new();
    for file in &fds.file {
        for svc in &file.service {
            let fqn = if file.package().is_empty() {
                svc.name().to_string()
            } else {
                format!("{}.{}", file.package(), svc.name())
            };
            if entry_files.contains(file.name()) {
                own_services.push(fqn.clone());
            }
            all_services.insert(fqn);
        }
    }
    own_services.sort();

    let exposed: Vec<String> = match config_services {
        Some(names) => {
            let mut exposed = Vec::new();
            for name in names {
                if all_services.contains(name) {
                    exposed.push(name.clone());
                } else {
                    diags.push(Diagnostic::error(
                        ErrorCode::InvalidApiSpec,
                        format!(
                            "\"services\" names {name:?}, but no such gRPC service exists in the compiled protos under {:?}",
                            entry.origin
                        ),
                        Some(anchor),
                    ));
                }
            }
            exposed.sort();
            exposed
        }
        None => own_services,
    };

    let endpoints = method_endpoints(&pool, &exposed, |method| {
        source_info
            .get(method.parent_file().name())
            .and_then(|si| method_doc(si, method.path()))
    });
    let output = Output {
        descriptor_set: encode_stored(&pool, &own),
        services: exposed,
        endpoints,
    };
    (Some(output), diags)
}

/// The stored descriptor set: every file of `pool`, dependencies first, as
/// the pool encodes it, not `prost_types`: extension options (the sensitivity
/// marks redaction re-reads) survive only that — a prost_types
/// round-trip drops them as unknown fields.
///
/// The files of the app's own, `own`, keep their source info: a protoc
/// plugin generating a client's messages from them writes their comments
/// from it (ADR 0019). The bundled files (descriptor.proto, the well-known
/// types, Encore's annotations), which no client generates, are stored
/// without. The metadata leaves it out of every file
/// ([`without_source_info`]), as it holds nothing a running app reads.
fn encode_stored(pool: &DescriptorPool, own: &std::collections::BTreeSet<String>) -> Vec<u8> {
    let file = pool
        .files()
        .map(|f| {
            let bytes = f.encode_to_vec();
            match own.contains(f.name()) {
                true => bytes,
                false => without_field(&bytes, SOURCE_CODE_INFO).unwrap_or(bytes),
            }
        })
        .collect();
    FileSet { file }.encode_to_vec()
}

/// `bytes`, a stored descriptor set ([`Output::descriptor_set`]), without
/// the source info it keeps for the app's own files: what the metadata
/// carries.
pub fn without_source_info(bytes: &[u8]) -> Vec<u8> {
    let Ok(mut set) = FileSet::decode(bytes) else {
        return bytes.to_vec();
    };
    let mut changed = false;
    for file in &mut set.file {
        if let Some(stripped) = without_field(file, SOURCE_CODE_INFO) {
            *file = stripped;
            changed = true;
        }
    }
    match changed {
        true => set.encode_to_vec(),
        false => bytes.to_vec(),
    }
}

/// A `google.protobuf.FileDescriptorSet`, its files as their bytes.
#[derive(Clone, PartialEq, prost::Message)]
struct FileSet {
    #[prost(bytes = "vec", repeated, tag = "1")]
    file: Vec<Vec<u8>>,
}

/// `FileDescriptorProto.source_code_info`.
const SOURCE_CODE_INFO: u64 = 9;

/// `msg`, an encoded message, without its field `number`, or `None` when it
/// has none (or holds a group, which descriptors never do). Client
/// generation has its own copy (`encore_clientgen::plugin`), as the parser
/// does not depend on it.
fn without_field(msg: &[u8], number: u64) -> Option<Vec<u8>> {
    fn varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *buf.get(*pos)?;
            *pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut out = Vec::with_capacity(msg.len());
    let mut pos = 0;
    let mut found = false;
    while pos < msg.len() {
        let start = pos;
        let key = varint(msg, &mut pos)?;
        match key & 7 {
            0 => {
                varint(msg, &mut pos)?;
            }
            1 => pos += 8,
            2 => {
                let len = usize::try_from(varint(msg, &mut pos)?).ok()?;
                pos = pos.checked_add(len)?;
            }
            5 => pos += 4,
            _ => return None,
        }
        if pos > msg.len() {
            return None;
        }
        if key >> 3 == number {
            found = true;
        } else {
            out.extend_from_slice(&msg[start..pos]);
        }
    }
    found.then_some(out)
}

/// The leading comment at source-info `path`, if any.
fn method_doc(si: &SourceCodeInfo, path: &[i32]) -> Option<String> {
    si.location
        .iter()
        .find(|loc| loc.path == path)
        .map(|loc| loc.leading_comments().trim().to_string())
        .filter(|s| !s.is_empty())
}

/// One endpoint per method of each of `services` in `pool`, its
/// sensitivity and Redaction from the pool's marks, and its doc from `doc`.
/// A service `pool` does not define contributes none.
fn method_endpoints(
    pool: &DescriptorPool,
    services: &[String],
    doc: impl Fn(&MethodDescriptor) -> Option<String>,
) -> Vec<ExtractedEndpoint> {
    let mut sensitivity = redaction::index(pool);
    let mut endpoints = Vec::new();
    for fqn in services {
        let Some(service) = pool.get_service_by_name(fqn) else {
            continue;
        };
        for method in service.methods() {
            let (sensitive, redaction) = sensitivity
                .remove(&format!("{fqn}.{}", method.name()))
                .unwrap_or_default();
            endpoints.push(ExtractedEndpoint {
                name: format!("{fqn}.{}", method.name()),
                doc: doc(&method),
                tags: Vec::new(),
                kv_tags: Default::default(),
                raw: false,
                stream: false,
                spec_index: 0,
                exposed_on: Vec::new(),
                exposed: Vec::new(),
                encoding: EndpointEncoding::Grpc {
                    path: format!("/{fqn}/{}", method.name()),
                    request_type: method.input().full_name().to_string(),
                    response_type: method.output().full_name().to_string(),
                    stream_in: method.is_client_streaming(),
                    stream_out: method.is_server_streaming(),
                },
                sensitive,
                redaction,
                handler: None,
                body_limit: None,
            });
        }
    }
    endpoints
}

/// The endpoints of `services` in a stored descriptor set
/// ([`Output::descriptor_set`]), as [`compile`] extracts them but for their
/// docs, which the stored set has no source info for.
pub fn stored_endpoints(
    descriptor_set: &[u8],
    services: &[String],
) -> Result<Vec<ExtractedEndpoint>, String> {
    let pool = DescriptorPool::decode(descriptor_set).map_err(|e| e.to_string())?;
    if let Some(missing) = services
        .iter()
        .find(|fqn| pool.get_service_by_name(fqn).is_none())
    {
        return Err(format!("no gRPC service {missing:?} in the descriptor set"));
    }
    Ok(method_endpoints(&pool, services, |_| None))
}

/// Decodes a stored descriptor set (the inverse of [`Output::descriptor_set`]).
pub fn decode_descriptor_set(bytes: &[u8]) -> Option<FileDescriptorSet> {
    FileDescriptorSet::decode(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{ProtoField, ProtoFieldPath, Redaction};
    use encore_lib::runtimepb::FieldType;

    fn anchor() -> SourceRange {
        SourceRange::new(0, 0, 0)
    }

    const USERS_PROTO: &str = r#"
syntax = "proto3";
package users.v1;

import "shared/common.proto";

service UserService {
  // Fetches a user by id.
  rpc GetUser(GetUserRequest) returns (User);
  rpc WatchUsers(GetUserRequest) returns (stream User);
}

message GetUserRequest { string id = 1; }
message User {
  string id = 1;
  shared.Pagination page = 2;
}
"#;

    const COMMON_PROTO: &str = r#"
syntax = "proto3";
package shared;
message Pagination { int32 limit = 1; }
"#;

    fn entry() -> SourceSet {
        SourceSet {
            origin: "users/proto".to_string(),
            files: vec![("users/v1/users.proto".to_string(), USERS_PROTO.to_string())],
        }
    }

    fn shared_include() -> SourceSet {
        SourceSet {
            origin: "proto".to_string(),
            files: vec![("shared/common.proto".to_string(), COMMON_PROTO.to_string())],
        }
    }

    #[test]
    fn compiles_and_extracts_methods() {
        let (out, diags) = compile(anchor(), &entry(), &[shared_include()], None);
        assert!(diags.is_empty(), "{diags:?}");
        let out = out.unwrap();

        assert_eq!(out.services, vec!["users.v1.UserService"]);
        assert_eq!(out.endpoints.len(), 2);
        let get = &out.endpoints[0];
        assert_eq!(get.name, "users.v1.UserService.GetUser");
        assert_eq!(get.doc.as_deref(), Some("Fetches a user by id."));
        match &get.encoding {
            EndpointEncoding::Grpc {
                path,
                request_type,
                response_type,
                stream_in,
                stream_out,
            } => {
                assert_eq!(path, "/users.v1.UserService/GetUser");
                assert_eq!(request_type, "users.v1.GetUserRequest");
                assert_eq!(response_type, "users.v1.User");
                assert!(!stream_in && !stream_out);
            }
            other => panic!("unexpected encoding: {other:?}"),
        }
        match &out.endpoints[1].encoding {
            EndpointEncoding::Grpc { stream_out, .. } => assert!(stream_out),
            other => panic!("unexpected encoding: {other:?}"),
        }

        // The descriptor set is complete (entry + import), with source info
        // for the app's files (the entry's and the include's), for a protoc
        // plugin's comments, and none for the bundled ones.
        let fds = decode_descriptor_set(&out.descriptor_set).unwrap();
        let names: Vec<&str> = fds.file.iter().map(|f| f.name()).collect();
        assert!(names.contains(&"users/v1/users.proto"));
        assert!(names.contains(&"shared/common.proto"));
        for f in &fds.file {
            let own = matches!(f.name(), "users/v1/users.proto" | "shared/common.proto");
            assert_eq!(f.source_code_info.is_some(), own, "{}", f.name());
        }
        // The metadata's copy has none.
        let meta = decode_descriptor_set(&without_source_info(&out.descriptor_set)).unwrap();
        assert!(meta.file.iter().all(|f| f.source_code_info.is_none()));
        assert_eq!(
            meta.file.iter().map(|f| f.name()).collect::<Vec<_>>(),
            names
        );
    }

    #[test]
    fn services_defined_in_includes_are_not_exposed_by_default() {
        let mut include = shared_include();
        include.files.push((
            "shared/admin.proto".to_string(),
            r#"
syntax = "proto3";
package shared;
import "shared/common.proto";
service AdminService { rpc Reset(Pagination) returns (Pagination); }
"#
            .to_string(),
        ));
        // The entry imports shared/common.proto only; AdminService is present
        // in the include root but must not be exposed by default...
        let (out, diags) = compile(anchor(), &entry(), &[include.clone()], None);
        assert!(diags.is_empty(), "{diags:?}");
        assert_eq!(out.unwrap().services, vec!["users.v1.UserService"]);

        // ...but CAN be exposed explicitly (when its file is imported).
        let mut entry = entry();
        entry.files[0].1 = entry.files[0].1.replace(
            "import \"shared/common.proto\";",
            "import \"shared/common.proto\";\nimport \"shared/admin.proto\";",
        );
        let services = vec!["shared.AdminService".to_string()];
        let (out, diags) = compile(anchor(), &entry, &[include], Some(&services));
        assert!(diags.is_empty(), "{diags:?}");
        let out = out.unwrap();
        assert_eq!(out.services, vec!["shared.AdminService"]);
        assert_eq!(out.endpoints[0].name, "shared.AdminService.Reset");
    }

    #[test]
    fn ambiguous_import_paths_are_rejected() {
        let mut other = shared_include();
        other.origin = "vendor/proto".to_string();
        let (out, diags) = compile(anchor(), &entry(), &[shared_include(), other], None);
        assert!(out.is_none());
        assert!(diags[0].message.contains("ambiguous"));
        assert!(diags[0].message.contains("vendor/proto"));
    }

    #[test]
    fn unknown_service_names_are_diagnosed() {
        let services = vec!["users.v1.NoSuchService".to_string()];
        let (out, diags) = compile(anchor(), &entry(), &[shared_include()], Some(&services));
        // The compile still succeeds; the unknown name is dropped.
        assert!(out.unwrap().services.is_empty());
        assert!(diags[0].message.contains("NoSuchService"));
    }

    #[test]
    fn unresolved_imports_fail_compilation() {
        let (out, diags) = compile(anchor(), &entry(), &[], None);
        assert!(out.is_none());
        assert!(diags[0].message.contains("failed to compile"));
    }

    fn single(source: &str) -> Output {
        let entry = SourceSet {
            origin: "svc/proto".to_string(),
            files: vec![("svc.proto".to_string(), source.to_string())],
        };
        let (out, diags) = compile(anchor(), &entry, &[], None);
        assert!(diags.is_empty(), "{diags:?}");
        out.unwrap()
    }

    /// A step through the field `number` named `name`, its proto JSON key
    /// `json_name`, of type `ty`.
    fn field(number: i32, name: &str, json_name: &str, ty: FieldType) -> ProtoField {
        ProtoField {
            number,
            name: name.to_string(),
            json_name: json_name.to_string(),
            field_type: ty as i32,
            value_type: None,
            repeated: false,
        }
    }

    /// A step through the repeated field `number`.
    fn repeated(number: i32, name: &str, json_name: &str, ty: FieldType) -> ProtoField {
        ProtoField {
            repeated: true,
            ..field(number, name, json_name, ty)
        }
    }

    /// A step through the map field `number`, its values of type `values`.
    fn map(number: i32, name: &str, json_name: &str, values: FieldType) -> ProtoField {
        ProtoField {
            value_type: Some(values as i32),
            ..field(number, name, json_name, FieldType::Unspecified)
        }
    }

    fn path<const N: usize>(fields: [ProtoField; N]) -> ProtoFieldPath {
        ProtoFieldPath {
            fields: fields.to_vec(),
        }
    }

    /// The request and response paths of `ep`.
    fn paths(ep: &ExtractedEndpoint) -> (Vec<ProtoFieldPath>, Vec<ProtoFieldPath>) {
        match ep.redaction.clone() {
            Some(Redaction::Protobuf { request, response }) => (request, response),
            Some(other) => panic!("not a gRPC Redaction: {other:?}"),
            None => (Vec::new(), Vec::new()),
        }
    }

    #[test]
    fn a_marked_method_is_a_sensitive_endpoint() {
        let out = single(
            r#"
syntax = "proto3";
package auth.v1;
import "encore/annotations.proto";
message Empty {}
message Secret { string token = 1 [debug_redact = true]; }
service Auth {
  rpc Login(Secret) returns (Empty) { option (encore.sensitive) = true; }
  rpc List(Secret) returns (Empty);
  rpc Health(Empty) returns (Empty) { option (encore.sensitive) = false; }
}
"#,
        );
        let by_name: std::collections::HashMap<&str, &ExtractedEndpoint> =
            out.endpoints.iter().map(|e| (e.name.as_str(), e)).collect();
        assert!(by_name["auth.v1.Auth.Login"].sensitive);
        assert!(!by_name["auth.v1.Auth.List"].sensitive);
        assert!(!by_name["auth.v1.Auth.Health"].sensitive);
        // A Sensitive Endpoint records no values, so locates none.
        assert_eq!(by_name["auth.v1.Auth.Login"].redaction, None);
        assert_eq!(
            paths(by_name["auth.v1.Auth.List"]).0,
            [path([field(1, "token", "token", FieldType::String)])]
        );
    }

    #[test]
    fn unmarked_is_not_sensitive() {
        let out = single(
            r#"
syntax = "proto3";
message Empty { string id = 1; }
service S { rpc Do(Empty) returns (Empty); }
"#,
        );
        assert!(!out.endpoints[0].sensitive);
        assert_eq!(out.endpoints[0].redaction, None);
    }

    #[test]
    fn debug_redact_fields_become_field_paths() {
        let out = single(
            r#"
syntax = "proto3";
package shop.v1;
message Card {
  string card_number = 1 [debug_redact = true];
  string holder = 2;
}
message Order {
  repeated Card cards = 1;
  map<string, Card> by_name = 2;
  map<string, string> secrets = 3 [debug_redact = true];
  string api_key = 4 [json_name = "key", debug_redact = true];
  oneof payment { Card card = 5; string voucher = 6 [debug_redact = true]; }
  Card primary = 7 [debug_redact = true];
  map<string, string> labels = 8;
  repeated int64 codes = 9 [debug_redact = true];
}
message Receipt { Card card = 1; int64 pin = 2 [debug_redact = true]; }
service Shop { rpc Buy(Order) returns (Receipt); }
"#,
        );
        let ep = &out.endpoints[0];
        assert!(!ep.sensitive);
        let (request, response) = paths(ep);
        let card = field(1, "card_number", "cardNumber", FieldType::String);
        assert_eq!(
            request,
            [
                // A repeated field's elements.
                path([
                    repeated(1, "cards", "cards", FieldType::Unspecified),
                    card.clone()
                ]),
                // A map's message values are stepped into.
                path([
                    map(2, "by_name", "byName", FieldType::Unspecified),
                    card.clone()
                ]),
                // A marked map is redacted whole.
                path([map(3, "secrets", "secrets", FieldType::String)]),
                path([field(4, "api_key", "key", FieldType::String)]),
                // Oneof members are fields like any other.
                path([
                    field(5, "card", "card", FieldType::Unspecified),
                    card.clone()
                ]),
                path([field(6, "voucher", "voucher", FieldType::String)]),
                // A marked message is redacted whole.
                path([field(7, "primary", "primary", FieldType::Unspecified)]),
                // Repeated numbers may be packed.
                path([repeated(9, "codes", "codes", FieldType::Unspecified)]),
            ]
        );
        assert_eq!(
            response,
            [
                path([field(1, "card", "card", FieldType::Unspecified), card]),
                path([field(2, "pin", "pin", FieldType::Unspecified)]),
            ]
        );
        // The descriptors declaring the option are stored.
        let fds = decode_descriptor_set(&out.descriptor_set).unwrap();
        assert!(
            fds.file
                .iter()
                .any(|f| f.name() == "google/protobuf/descriptor.proto")
        );
    }

    #[test]
    fn recursive_messages_redact_the_reentering_field_whole() {
        let out = single(
            r#"
syntax = "proto3";
message Node {
  string secret = 1 [debug_redact = true];
  repeated Node children = 2;
  Leaf leaf = 3;
  map<string, Node> named = 4;
}
message Leaf { Leaf next = 1; string name = 2; }
service Tree { rpc Get(Leaf) returns (Node); }
"#,
        );
        let (request, response) = paths(&out.endpoints[0]);
        // Leaf re-enters itself but holds nothing sensitive.
        assert!(request.is_empty());
        assert_eq!(
            response,
            [
                path([field(1, "secret", "secret", FieldType::String)]),
                path([repeated(2, "children", "children", FieldType::Unspecified)]),
                // The map, whole.
                path([map(4, "named", "named", FieldType::Unspecified)]),
            ]
        );
    }

    #[test]
    fn field_paths_drop_those_a_shorter_one_covers() {
        let card = field(1, "card_number", "cardNumber", FieldType::String);
        let by_name = map(2, "by_name", "byName", FieldType::Unspecified);
        let c = map(3, "c", "c", FieldType::Unspecified);
        let primary = field(7, "primary", "primary", FieldType::Unspecified);
        let mut paths = vec![
            path([by_name.clone(), card.clone()]),
            path([primary.clone(), card.clone()]),
            path([primary.clone()]),
            // A map as the last step is redacted whole, covering steps into
            // its values.
            path([by_name.clone()]),
            path([primary.clone()]),
            path([c.clone(), card]),
            path([c.clone()]),
        ];
        ProtoFieldPath::normalize(&mut paths);
        assert_eq!(paths, [path([by_name]), path([c]), path([primary])]);
    }

    #[test]
    fn user_roots_shadow_the_annotations_file() {
        // A user copy of encore/annotations.proto wins over the built-in,
        // matching the well-known-types convention.
        let entry = SourceSet {
            origin: "svc/proto".to_string(),
            files: vec![(
                "svc.proto".to_string(),
                "syntax = \"proto3\";\nimport \"encore/annotations.proto\";\nmessage Empty { encore.Marker m = 1; }\nservice S { rpc Do(Empty) returns (Empty); }\n"
                    .to_string(),
            )],
        };
        let include = SourceSet {
            origin: "proto".to_string(),
            files: vec![(
                "encore/annotations.proto".to_string(),
                "syntax = \"proto3\";\npackage encore;\nmessage Marker {}\n".to_string(),
            )],
        };
        let (out, diags) = compile(anchor(), &entry, &[include], None);
        assert!(diags.is_empty(), "{diags:?}");
        assert!(out.is_some());
    }

    #[test]
    fn well_known_types_are_importable() {
        let entry = SourceSet {
            origin: "svc/proto".to_string(),
            files: vec![(
                "svc.proto".to_string(),
                r#"
syntax = "proto3";
import "google/protobuf/timestamp.proto";
service Clock { rpc Now(Empty) returns (Stamp); }
message Empty {}
message Stamp { google.protobuf.Timestamp at = 1; }
"#
                .to_string(),
            )],
        };
        let (out, diags) = compile(anchor(), &entry, &[], None);
        assert!(diags.is_empty(), "{diags:?}");
        // Package-less service: FQN is the bare name.
        assert_eq!(out.unwrap().services, vec!["Clock"]);
    }
}
