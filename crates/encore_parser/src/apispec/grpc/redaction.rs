//! A gRPC method's sensitivity and Redaction.
//!
//! A Sensitive Endpoint is a method marked with `(encore.sensitive)`.
//! A Sensitive Value is a field with protobuf's own `[debug_redact = true]`.
//! A message field so marked is redacted whole, a map field so marked too;
//! the message values of an unmarked map are stepped into
//! ([`ProtoField::value_type`]), and the elements of a repeated field
//! ([`ProtoField::repeated`]). Oneofs add no step.
//!
//! A field whose message type is already on the path cannot be unrolled
//! into finitely many paths. When that message holds a Sensitive Value
//! anywhere, the path ends at the field, redacting it whole: over-redaction,
//! never a leak. Otherwise it contributes nothing.

use std::collections::{BTreeMap, BTreeSet};

use protox::file::{File, FileResolver, GoogleFileResolver};
use protox::prost_reflect::{
    DescriptorPool, DynamicMessage, ExtensionDescriptor, FieldDescriptor, Kind, MessageDescriptor,
    MethodDescriptor,
};

use encore_lib::runtimepb::FieldType;

use crate::ir::{ProtoField, ProtoFieldPath, Redaction};

/// The well-known types, with `debug_redact` declared on `FieldOptions`.
///
/// protox bundles a `descriptor.proto` older than the option (protobuf 22),
/// so a field marked with it would not compile. The option is added at its
/// upstream field number; a user root's own `descriptor.proto` still shadows
/// this one. Options resolve against it only when it is compiled, so the
/// compile opens it whether or not a file imports it.
pub(super) struct WellKnownResolver(GoogleFileResolver);

impl WellKnownResolver {
    pub(super) fn new() -> Self {
        WellKnownResolver(GoogleFileResolver::new())
    }
}

/// The path `descriptor.proto` is imported by.
pub(super) const DESCRIPTOR_PROTO: &str = "google/protobuf/descriptor.proto";

/// The declaration `debug_redact` follows in `FieldOptions`.
const WEAK_OPTION: &str = "optional bool weak = 10 [default = false];";

impl FileResolver for WellKnownResolver {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        let file = self.0.open_file(name)?;
        if name != DESCRIPTOR_PROTO {
            return Ok(file);
        }
        match file.source() {
            Some(source) if !source.contains("debug_redact") && source.contains(WEAK_OPTION) => {
                let patched = source.replacen(
                    WEAK_OPTION,
                    &format!("{WEAK_OPTION}\n  optional bool debug_redact = 16 [default = false];"),
                    1,
                );
                File::from_source(name, &patched)
            }
            _ => Ok(file),
        }
    }
}

/// The `(encore.sensitive)` extension's full name.
const SENSITIVE: &str = "encore.sensitive";

/// Whether `method` is a Sensitive Endpoint: marked so; unmarked is not.
fn sensitive(ext: Option<&ExtensionDescriptor>, method: &MethodDescriptor) -> bool {
    ext.and_then(|ext| bool_extension(&method.options(), ext))
        .unwrap_or(false)
}

/// A bool extension's value on `options`, `None` when unset.
fn bool_extension(options: &DynamicMessage, ext: &ExtensionDescriptor) -> Option<bool> {
    if !options.has_extension(ext) {
        return None;
    }
    options.get_extension(ext).as_bool()
}

/// The Redaction of `method`: the paths into its request and response
/// messages, `None` when neither holds a Sensitive Value.
fn redaction(method: &MethodDescriptor) -> Option<Redaction> {
    let mut request = paths(&method.input());
    let mut response = paths(&method.output());
    if request.is_empty() && response.is_empty() {
        return None;
    }
    ProtoFieldPath::normalize(&mut request);
    ProtoFieldPath::normalize(&mut response);
    Some(Redaction::Protobuf { request, response })
}

fn paths(message: &MessageDescriptor) -> Vec<ProtoFieldPath> {
    let mut stack = vec![message.full_name().to_string()];
    message_paths(message, &mut stack)
        .into_iter()
        .map(|fields| ProtoFieldPath { fields })
        .collect()
}

/// The paths to the Sensitive Values in `message`, relative to it. `stack`
/// holds the message types on the path to it, itself included.
fn message_paths(message: &MessageDescriptor, stack: &mut Vec<String>) -> Vec<Vec<ProtoField>> {
    let mut out = Vec::new();
    for field in message.fields() {
        if redacted(&field) {
            out.push(vec![step(&field)]);
            continue;
        }
        let (step, nested) = match field.kind() {
            Kind::Message(entry) if field.is_map() => match entry.map_entry_value_field().kind() {
                Kind::Message(value) => (step(&field), value),
                _ => continue,
            },
            Kind::Message(nested) => (step(&field), nested),
            _ => continue,
        };
        for path in nested_paths(&nested, stack) {
            let mut full = vec![step.clone()];
            full.extend(path);
            out.push(full);
        }
    }
    out
}

/// [`message_paths`] of a field's message type, ending at a type already on
/// the path: there, the empty path when it holds a Sensitive Value.
fn nested_paths(message: &MessageDescriptor, stack: &mut Vec<String>) -> Vec<Vec<ProtoField>> {
    if stack.iter().any(|name| name == message.full_name()) {
        return if reaches(message) {
            vec![Vec::new()]
        } else {
            Vec::new()
        };
    }
    stack.push(message.full_name().to_string());
    let paths = message_paths(message, stack);
    stack.pop();
    paths
}

/// Whether `message` holds a Sensitive Value anywhere.
fn reaches(message: &MessageDescriptor) -> bool {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut pending = vec![message.clone()];
    seen.insert(message.full_name().to_string());
    while let Some(message) = pending.pop() {
        for field in message.fields() {
            if redacted(&field) {
                return true;
            }
            if let Kind::Message(nested) = field.kind()
                && seen.insert(nested.full_name().to_string())
            {
                pending.push(nested);
            }
        }
    }
    false
}

/// Whether `field` carries `[debug_redact = true]`.
fn redacted(field: &FieldDescriptor) -> bool {
    field
        .options()
        .get_field_by_name("debug_redact")
        .is_some_and(|v| v.as_bool() == Some(true))
}

/// The step through `field`.
fn step(field: &FieldDescriptor) -> ProtoField {
    let value_type = match field.kind() {
        Kind::Message(entry) if field.is_map() => Some(field_type(&entry.map_entry_value_field())),
        _ => None,
    };
    ProtoField {
        number: field.number() as i32,
        name: field.name().to_string(),
        json_name: field.json_name().to_string(),
        field_type: field_type(field),
        value_type,
        repeated: field.is_list(),
    }
}

/// The type of `field`'s value, as far as redacting it needs: a
/// [`FieldType`] number.
fn field_type(field: &FieldDescriptor) -> i32 {
    let field_type = match field.kind() {
        Kind::String => FieldType::String,
        Kind::Bytes => FieldType::Bytes,
        _ => FieldType::Unspecified,
    };
    field_type as i32
}

/// Whether each method in `pool`, by its `"{service_fqn}.{method}"`, is a
/// Sensitive Endpoint, and its Redaction unless it is one.
pub(super) fn index(pool: &DescriptorPool) -> BTreeMap<String, (bool, Option<Redaction>)> {
    let ext = pool.get_extension_by_name(SENSITIVE);
    let mut out = BTreeMap::new();
    for service in pool.services() {
        for method in service.methods() {
            let sensitive = sensitive(ext.as_ref(), &method);
            let redaction = if sensitive { None } else { redaction(&method) };
            out.insert(
                format!("{}.{}", service.full_name(), method.name()),
                (sensitive, redaction),
            );
        }
    }
    out
}
