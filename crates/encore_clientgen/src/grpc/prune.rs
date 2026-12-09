//! Pruning an embedded `FileDescriptorSet` to the kept service surface.
//!
//! The gateway client embeds a descriptor set to build its runtime type
//! registry, and the set the parser stores is the *full import closure* of
//! the proto dir: unexposed services and methods, types nothing exposed
//! references, and — whenever `encore/annotations.proto` is imported —
//! `google/protobuf/descriptor.proto` (~28KB of base64 that exists only so
//! the compiler could resolve the exposure options). Embedding that
//! verbatim ships internal API surface to browsers and bloats the bundle,
//! so [`prune_descriptor_set`] rewrites the set down to what the kept
//! methods need:
//!
//! - services filtered to the keep map, their method lists filtered within;
//! - top-level messages/enums kept only when reachable from kept methods'
//!   I/O types (descriptors are containment trees, so keeping a nested type
//!   keeps its whole top-level ancestor — whose *other* fields' types then
//!   join the closure, to a fixpoint);
//! - every extension declaration scrubbed: the generated client never uses
//!   protobuf extension APIs, the exposure-option *values* are dropped by
//!   the `prost_types` re-encode regardless (unknown fields), and dropping
//!   the declarations is what lets descriptor.proto disappear;
//! - files with nothing left dropped, and surviving files' dependency lists
//!   (with `public_dependency`/`weak_dependency` indexes) rewritten so the
//!   set stays internally consistent — protobuf-es's `createFileRegistry`
//!   resolves imports eagerly and throws on a missing file.
//!
//! The result is decode-validated before it is returned: a pruning bug
//! fails client generation loudly instead of shipping a registry that
//! breaks in the browser.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use prost::Message as _;
use prost_reflect::{DescriptorPool, EnumDescriptor, Kind, MessageDescriptor};
use prost_types::{DescriptorProto, FileDescriptorSet};

use crate::Error;

/// Re-encodes `bytes` keeping only the services/methods in `keep` (service
/// FQN → kept method names) and the types they transitively need.
pub(crate) fn prune_descriptor_set(
    bytes: &[u8],
    keep: &BTreeMap<String, HashSet<String>>,
) -> Result<Vec<u8>, Error> {
    let pool =
        DescriptorPool::decode(bytes).map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;

    // The closure of needed *top-level* types. Seeded from the kept
    // methods' I/O; walking a top-level message covers everything it
    // contains (all fields of all nested types), so one pass reaches the
    // fixpoint.
    let mut kept_tops: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<TopItem> = Vec::new();
    for (svc_fqn, methods) in keep {
        let svc = pool
            .get_service_by_name(svc_fqn)
            .ok_or_else(|| Error::UnknownGrpcService(svc_fqn.clone()))?;
        for m in svc.methods().filter(|m| methods.contains(m.name())) {
            queue.push(TopItem::of_message(m.input()));
            queue.push(TopItem::of_message(m.output()));
        }
    }
    while let Some(item) = queue.pop() {
        match item {
            TopItem::Message(m) => {
                if kept_tops.insert(m.full_name().to_string()) {
                    walk_message(&m, &mut queue);
                }
            }
            TopItem::Enum(e) => {
                kept_tops.insert(e.full_name().to_string());
            }
        }
    }

    // Rewrite. A fresh prost_types decode: its unknown-field dropping is
    // what scrubs the custom option *values* (the exposure marks) from the
    // embedded copy.
    let mut fds =
        FileDescriptorSet::decode(bytes).map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
    for file in &mut fds.file {
        let prefix = match file.package() {
            "" => String::new(),
            pkg => format!("{pkg}."),
        };
        file.message_type
            .retain(|m| kept_tops.contains(&format!("{prefix}{}", m.name())));
        file.enum_type
            .retain(|e| kept_tops.contains(&format!("{prefix}{}", e.name())));
        file.service
            .retain_mut(|s| match keep.get(&format!("{prefix}{}", s.name())) {
                Some(methods) => {
                    s.method.retain(|m| methods.contains(m.name()));
                    true
                }
                None => false,
            });
        file.extension.clear();
        for m in &mut file.message_type {
            scrub_extensions(m);
        }
    }
    fds.file
        .retain(|f| !f.message_type.is_empty() || !f.enum_type.is_empty() || !f.service.is_empty());

    // Surviving files' import lists, restricted to surviving files. A kept
    // type can only reference types in kept files (that is what the closure
    // guarantees), so dropping the other entries never dangles.
    let kept_files: HashSet<String> = fds.file.iter().map(|f| f.name().to_string()).collect();
    for file in &mut fds.file {
        let old = std::mem::take(&mut file.dependency);
        let mut index_map: Vec<Option<i32>> = vec![None; old.len()];
        for (i, dep) in old.into_iter().enumerate() {
            if kept_files.contains(&dep) {
                index_map[i] = Some(file.dependency.len() as i32);
                file.dependency.push(dep);
            }
        }
        let remap = |indexes: &[i32]| -> Vec<i32> {
            indexes
                .iter()
                .filter_map(|&i| index_map.get(i as usize).copied().flatten())
                .collect()
        };
        file.public_dependency = remap(&file.public_dependency);
        file.weak_dependency = remap(&file.weak_dependency);
    }

    // Decode-validate: dangling references must fail generation here, not
    // registry construction in the browser.
    let out = fds.encode_to_vec();
    DescriptorPool::decode(out.as_slice()).map_err(|e| {
        Error::InvalidDescriptorSet(format!("pruned descriptor set is inconsistent: {e}"))
    })?;
    Ok(out)
}

/// A top-level type in the kept-closure worklist.
enum TopItem {
    Message(MessageDescriptor),
    Enum(EnumDescriptor),
}

impl TopItem {
    /// The top-level ancestor of `m`.
    fn of_message(mut m: MessageDescriptor) -> TopItem {
        while let Some(parent) = m.parent_message() {
            m = parent;
        }
        TopItem::Message(m)
    }

    /// The top-level ancestor of `e` (the enum itself when file-level).
    fn of_enum(e: EnumDescriptor) -> TopItem {
        match e.parent_message() {
            Some(m) => TopItem::of_message(m),
            None => TopItem::Enum(e),
        }
    }
}

/// Queues the top-level ancestors of every type referenced by `m`'s fields,
/// recursing through its nested messages (they ride along with the kept
/// top, so their references count too). Map entries are nested messages,
/// so map key/value types are covered by the same walk.
fn walk_message(m: &MessageDescriptor, queue: &mut Vec<TopItem>) {
    for f in m.fields() {
        match f.kind() {
            Kind::Message(t) => queue.push(TopItem::of_message(t)),
            Kind::Enum(e) => queue.push(TopItem::of_enum(e)),
            _ => {}
        }
    }
    for child in m.child_messages() {
        walk_message(&child, queue);
    }
}

/// Drops extension declarations nested in `m`, recursively (see the module
/// docs for why every extension declaration goes).
fn scrub_extensions(m: &mut DescriptorProto) {
    m.extension.clear();
    for nested in &mut m.nested_type {
        scrub_extensions(nested);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotations::grpc::{PROTO_IMPORT_PATH, PROTO_SOURCE};

    /// Compiles `source` (as `test.proto`) with the annotations file
    /// importable, returning the encoded set with extension options intact.
    fn compile(source: &str) -> Vec<u8> {
        struct Resolver {
            source: String,
        }
        impl protox::file::FileResolver for Resolver {
            fn open_file(&self, name: &str) -> Result<protox::file::File, protox::Error> {
                match name {
                    "test.proto" => protox::file::File::from_source(name, &self.source),
                    PROTO_IMPORT_PATH => protox::file::File::from_source(name, PROTO_SOURCE),
                    _ => Err(protox::Error::file_not_found(name)),
                }
            }
        }
        let mut resolver = protox::file::ChainFileResolver::new();
        resolver.add(Resolver {
            source: source.to_string(),
        });
        resolver.add(protox::file::GoogleFileResolver::new());
        let mut compiler = protox::Compiler::with_file_resolver(resolver);
        compiler.include_imports(true);
        compiler.open_file("test.proto").unwrap();
        compiler.encode_file_descriptor_set()
    }

    fn keep(entries: &[(&str, &[&str])]) -> BTreeMap<String, HashSet<String>> {
        entries
            .iter()
            .map(|(svc, methods)| {
                (
                    svc.to_string(),
                    methods.iter().map(|m| m.to_string()).collect(),
                )
            })
            .collect()
    }

    const SHOP: &str = r#"
syntax = "proto3";
package shop.v1;
import "encore/annotations.proto";

message GetProductRequest { string id = 1; }
message Product {
  string id = 1;
  Status status = 2;
  map<string, Dimension> dimensions = 3;
}
enum Status { STATUS_UNSPECIFIED = 0; ACTIVE = 1; }
message Dimension { int64 mm = 1; }

message ResetRequest { string scope = 1; }
message ResetResponse { bool ok = 1; }
message Orphan { string never_referenced = 1; }

service ProductService {
  rpc GetProduct(GetProductRequest) returns (Product);
  rpc Reindex(ResetRequest) returns (ResetResponse) { option (encore.sensitive) = true; }
}

service AdminService {
  rpc Purge(ResetRequest) returns (ResetResponse);
}
"#;

    #[test]
    fn keeps_only_the_exposed_surface() {
        let bytes = compile(SHOP);
        let pruned = prune_descriptor_set(
            &bytes,
            &keep(&[("shop.v1.ProductService", &["GetProduct"])]),
        )
        .unwrap();
        assert!(pruned.len() < bytes.len() / 4, "expected a large shrink");

        let pool = DescriptorPool::decode(pruned.as_slice()).unwrap();
        let files: Vec<String> = pool.files().map(|f| f.name().to_string()).collect();
        assert_eq!(files, ["test.proto"], "imports must be gone: {files:?}");

        let services: Vec<String> = pool.services().map(|s| s.full_name().to_string()).collect();
        assert_eq!(services, ["shop.v1.ProductService"]);
        let methods: Vec<String> = pool
            .services()
            .next()
            .unwrap()
            .methods()
            .map(|m| m.name().to_string())
            .collect();
        assert_eq!(methods, ["GetProduct"]);

        // Reachable types survive (including through the map entry and the
        // enum); everything else is gone.
        for kept in [
            "shop.v1.Product",
            "shop.v1.Dimension",
            "shop.v1.GetProductRequest",
        ] {
            assert!(pool.get_message_by_name(kept).is_some(), "{kept} missing");
        }
        assert!(pool.get_enum_by_name("shop.v1.Status").is_some());
        for gone in [
            "shop.v1.ResetRequest",
            "shop.v1.ResetResponse",
            "shop.v1.Orphan",
        ] {
            assert!(pool.get_message_by_name(gone).is_none(), "{gone} leaked");
        }
    }

    #[test]
    fn nested_type_references_keep_their_top_and_its_closure() {
        // The method references a *nested* type; its whole top-level
        // ancestor comes along, and the ancestor's other fields' types must
        // then survive too (or the registry would dangle).
        let bytes = compile(
            r#"
syntax = "proto3";
package n;
message Outer {
  message Inner { string id = 1; }
  Inner inner = 1;
  Extra extra = 2;
}
message Extra { string x = 1; }
message Unrelated { string y = 1; }
service S { rpc Get(Outer.Inner) returns (Outer.Inner); }
"#,
        );
        let pruned = prune_descriptor_set(&bytes, &keep(&[("n.S", &["Get"])])).unwrap();
        let pool = DescriptorPool::decode(pruned.as_slice()).unwrap();
        assert!(pool.get_message_by_name("n.Outer.Inner").is_some());
        assert!(
            pool.get_message_by_name("n.Extra").is_some(),
            "closure hole"
        );
        assert!(pool.get_message_by_name("n.Unrelated").is_none());
    }

    #[test]
    fn well_known_imports_survive_when_referenced() {
        let bytes = compile(
            r#"
syntax = "proto3";
package w;
import "google/protobuf/timestamp.proto";
message Stamp { google.protobuf.Timestamp at = 1; }
service S { rpc Now(Stamp) returns (Stamp); }
"#,
        );
        let pruned = prune_descriptor_set(&bytes, &keep(&[("w.S", &["Now"])])).unwrap();
        let pool = DescriptorPool::decode(pruned.as_slice()).unwrap();
        let mut files: Vec<String> = pool.files().map(|f| f.name().to_string()).collect();
        files.sort();
        assert_eq!(files, ["google/protobuf/timestamp.proto", "test.proto"]);
        // The kept file still lists its surviving import.
        let test_file = pool.get_file_by_name("test.proto").unwrap();
        assert_eq!(
            test_file.file_descriptor_proto().dependency,
            ["google/protobuf/timestamp.proto"]
        );
    }

    #[test]
    fn unknown_kept_service_is_an_error() {
        let bytes = compile(SHOP);
        let err = prune_descriptor_set(&bytes, &keep(&[("shop.v1.NoSuch", &["X"])])).unwrap_err();
        assert!(matches!(err, Error::UnknownGrpcService(_)), "{err}");
    }
}
