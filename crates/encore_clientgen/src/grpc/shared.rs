//! Descriptor-walking helpers shared by the gRPC backends: the transitive
//! type closure of the selected services, collision-free flattened type
//! names, well-known-type classification, and small emission utilities.

use std::collections::{BTreeMap, HashSet, VecDeque};

use prost_reflect::{
    EnumDescriptor, FieldDescriptor, Kind, MessageDescriptor, MethodDescriptor, ServiceDescriptor,
};

/// The messages and enums transitively reachable from the selected services'
/// method request/response types, sorted by full name. Map-entry messages
/// are traversed (for their value types) but not included.
pub(crate) struct TypeUniverse {
    pub messages: Vec<MessageDescriptor>,
    pub enums: Vec<EnumDescriptor>,
}

/// When `expand_well_known` is false, the special well-known types (see
/// [`well_known`]) are treated as opaque leaves: they are neither collected
/// nor traversed, since backends map them to native shapes. Backends that
/// mirror every message (TypeScript) pass true.
pub(crate) fn collect_types(
    services: &[ServiceDescriptor],
    expand_well_known: bool,
) -> TypeUniverse {
    collect_types_filtered(services, expand_well_known, |_| true)
}

/// [`collect_types`] restricted to the methods `keep` accepts — the type
/// universe of a gateway client covers only the exposed methods.
pub(crate) fn collect_types_filtered(
    services: &[ServiceDescriptor],
    expand_well_known: bool,
    keep: impl Fn(&MethodDescriptor) -> bool,
) -> TypeUniverse {
    let mut seen_msgs = HashSet::new();
    let mut seen_enums = HashSet::new();
    let mut messages = Vec::new();
    let mut enums = Vec::new();
    let mut queue = VecDeque::new();

    for svc in services {
        for method in svc.methods() {
            if !keep(&method) {
                continue;
            }
            queue.push_back(method.input());
            queue.push_back(method.output());
        }
    }
    while let Some(msg) = queue.pop_front() {
        if !expand_well_known && well_known(msg.full_name()).is_some() {
            continue;
        }
        if !seen_msgs.insert(msg.full_name().to_string()) {
            continue;
        }
        if !msg.is_map_entry() {
            messages.push(msg.clone());
        }
        for field in msg.fields() {
            match field.kind() {
                Kind::Message(m) => queue.push_back(m),
                Kind::Enum(e) if seen_enums.insert(e.full_name().to_string()) => {
                    enums.push(e);
                }
                _ => {}
            }
        }
    }
    messages.sort_by(|a, b| a.full_name().cmp(b.full_name()));
    enums.sort_by(|a, b| a.full_name().cmp(b.full_name()));
    TypeUniverse { messages, enums }
}

/// A well-known type protojson serializes in a special (non-object) form.
/// Backends that bridge through protojson must map fields of these types to
/// the special form's native shape rather than a generated struct.
/// `google.protobuf.Empty` is deliberately absent: its JSON form is a plain
/// (empty) object, so the ordinary generated-message path handles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WellKnown {
    /// RFC 3339 string.
    Timestamp,
    /// Seconds string, e.g. `"3.5s"`.
    Duration,
    /// JSON object.
    Struct,
    /// Any JSON value.
    Value,
    /// JSON array.
    ListValue,
    /// JSON object with an `@type` key.
    Any,
    /// Comma-separated paths string.
    FieldMask,
    BoolValue,
    BytesValue,
    DoubleValue,
    FloatValue,
    Int32Value,
    Int64Value,
    UInt32Value,
    UInt64Value,
    StringValue,
}

pub(super) fn well_known(full_name: &str) -> Option<WellKnown> {
    let name = full_name.strip_prefix("google.protobuf.")?;
    Some(match name {
        "Timestamp" => WellKnown::Timestamp,
        "Duration" => WellKnown::Duration,
        "Struct" => WellKnown::Struct,
        "Value" => WellKnown::Value,
        "ListValue" => WellKnown::ListValue,
        "Any" => WellKnown::Any,
        "FieldMask" => WellKnown::FieldMask,
        "BoolValue" => WellKnown::BoolValue,
        "BytesValue" => WellKnown::BytesValue,
        "DoubleValue" => WellKnown::DoubleValue,
        "FloatValue" => WellKnown::FloatValue,
        "Int32Value" => WellKnown::Int32Value,
        "Int64Value" => WellKnown::Int64Value,
        "UInt32Value" => WellKnown::UInt32Value,
        "UInt64Value" => WellKnown::UInt64Value,
        "StringValue" => WellKnown::StringValue,
        _ => return None,
    })
}

/// How flattened type names are joined per language.
#[derive(Debug, Clone, Copy)]
pub(super) enum NameStyle {
    /// `Product_Dimensions` (Go, TypeScript).
    Underscore,
    /// `ProductDimensions` (Python).
    Concat,
}

/// Assigns each message/enum full name a flattened type name unique across
/// the universe. The base name is the type's path within its package
/// (`Product.Dimensions` → `Product_Dimensions`); names that collide across
/// packages (or collapse together under [`NameStyle::Concat`]) are qualified
/// with the PascalCased package (`GoogleProtobuf_Timestamp`).
pub(super) fn assign_names(universe: &TypeUniverse, style: NameStyle) -> BTreeMap<String, String> {
    let entries: Vec<(String, String)> = universe
        .messages
        .iter()
        .map(|m| (m.full_name().to_string(), m.package_name().to_string()))
        .chain(
            universe
                .enums
                .iter()
                .map(|e| (e.full_name().to_string(), e.package_name().to_string())),
        )
        .collect();

    let base = |full: &str, pkg: &str| -> String {
        let rel = if pkg.is_empty() {
            full
        } else {
            full.strip_prefix(pkg)
                .map_or(full, |s| s.trim_start_matches('.'))
        };
        match style {
            NameStyle::Underscore => rel.replace('.', "_"),
            NameStyle::Concat => rel.replace('.', ""),
        }
    };
    let qualifier = |pkg: &str| -> String {
        let p: String = pkg
            .split('.')
            .map(crate::emit::pascal)
            .collect::<Vec<_>>()
            .join("");
        format!("{p}_")
    };

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (full, pkg) in &entries {
        *counts.entry(base(full, pkg)).or_default() += 1;
    }
    let mut names = BTreeMap::new();
    for (full, pkg) in &entries {
        let b = base(full, pkg);
        let name = if counts[&b] > 1 {
            format!("{}{}", qualifier(pkg), b)
        } else {
            b
        };
        names.insert(full.clone(), name);
    }
    names
}

/// The streaming shape of a method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Unary,
    ServerStream,
    ClientStream,
    BidiStream,
}

pub(crate) fn stream_kind(m: &MethodDescriptor) -> StreamKind {
    match (m.is_client_streaming(), m.is_server_streaming()) {
        (false, false) => StreamKind::Unary,
        (false, true) => StreamKind::ServerStream,
        (true, false) => StreamKind::ClientStream,
        (true, true) => StreamKind::BidiStream,
    }
}

/// The RPC procedure path, `/pkg.Service/Method`.
pub(super) fn method_path(svc: &ServiceDescriptor, m: &MethodDescriptor) -> String {
    format!("/{}/{}", svc.full_name(), m.name())
}

/// Whether `field` is a proto3 `optional` scalar/enum (explicit presence via
/// a synthetic oneof), as opposed to a member of a real oneof.
pub(super) fn is_proto3_optional(field: &FieldDescriptor) -> bool {
    field.field_descriptor_proto().proto3_optional()
}

/// Splits base64 data into fixed-width lines for embedding in source.
pub(super) fn base64_lines(data: &[u8]) -> Vec<String> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    encoded
        .as_bytes()
        .chunks(96)
        .map(|c| String::from_utf8(c.to_vec()).expect("base64 is ASCII"))
        .collect()
}

/// The `google.protobuf.MethodOptions.idempotency_level` of a method:
/// 0 = unknown, 1 = no side effects, 2 = idempotent.
pub(super) fn idempotency_level(m: &MethodDescriptor) -> i32 {
    let options = m.options();
    match options.get_field_by_name("idempotency_level") {
        Some(v) => v.as_enum_number().unwrap_or(0),
        None => 0,
    }
}
