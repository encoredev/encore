//! The policy model's types, as expressions see them: read from the
//! descriptors of `encore.policy.v1`, which `encore_lib` compiles.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::OnceLock;

use prost::Message as _;
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FileDescriptorSet};

/// The policy model's package.
pub const PACKAGE: &str = "encore.policy.v1";

/// What an expression's value is. Messages and enums are named in full
/// (`encore.policy.v1.Resource`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ty {
    Bool,
    Int,
    Uint,
    Double,
    String,
    Bytes,
    Null,
    Duration,
    Timestamp,
    Message(String),
    Enum(String),
    List(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    /// A message or enum named as a type, not a value: `Resource.Kind` in
    /// `Resource.Kind.BUCKET`.
    TypeName(String),
    /// The subject of a policy naming several kinds of subject: any of them,
    /// so it has only the fields they all have, of the same type.
    Subject(Vec<Subject>),
    /// Not known until the expression runs.
    Dyn,
}

impl Ty {
    /// The type a list of these and those holds: their own, if they are the
    /// same, else any.
    pub(crate) fn join(a: Ty, b: Ty) -> Ty {
        if a == b { a } else { Ty::Dyn }
    }

    pub(crate) fn is_numeric(&self) -> bool {
        matches!(self, Ty::Int | Ty::Uint | Ty::Double)
    }
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Bool => f.write_str("bool"),
            Ty::Int => f.write_str("int"),
            Ty::Uint => f.write_str("uint"),
            Ty::Double => f.write_str("double"),
            Ty::String => f.write_str("string"),
            Ty::Bytes => f.write_str("bytes"),
            Ty::Null => f.write_str("null"),
            Ty::Duration => f.write_str("duration"),
            Ty::Timestamp => f.write_str("timestamp"),
            Ty::Message(name) | Ty::Enum(name) | Ty::TypeName(name) => {
                f.write_str(short_name(name))
            }
            Ty::Subject(_) => f.write_str("subject"),
            Ty::List(elem) => write!(f, "list of {elem}"),
            Ty::Map(key, value) => write!(f, "map of {key} to {value}"),
            Ty::Dyn => f.write_str("dyn"),
        }
    }
}

/// A full name relative to the policy package: `Resource.Kind`.
pub(crate) fn short_name(full: &str) -> &str {
    full.strip_prefix(PACKAGE)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(full)
}

/// A message's fields, by name.
#[derive(Debug, Default)]
pub struct MessageType {
    pub fields: BTreeMap<String, Ty>,
}

/// The policy model's messages and enums, by full name.
#[derive(Debug, Default)]
pub struct Schema {
    pub messages: HashMap<String, MessageType>,
    /// Each enum's value names, in declaration order.
    pub enums: HashMap<String, Vec<String>>,
    /// Each enum's values with their numbers, which they are as values.
    pub enum_numbers: HashMap<String, Vec<(String, i32)>>,
}

impl Schema {
    /// The policy model, read once from `encore_lib`'s descriptors.
    pub fn policy() -> &'static Schema {
        static SCHEMA: OnceLock<Schema> = OnceLock::new();
        SCHEMA.get_or_init(|| {
            let fds = FileDescriptorSet::decode(encore_lib::FILE_DESCRIPTOR_SET)
                .expect("encore_lib's descriptor set decodes");
            let mut schema = Schema::default();
            for file in fds.file.iter().filter(|f| f.package() == PACKAGE) {
                for message in &file.message_type {
                    schema.add_message(PACKAGE, message);
                }
                for e in &file.enum_type {
                    schema.add_enum(PACKAGE, e);
                }
            }
            schema
        })
    }

    fn add_message(&mut self, scope: &str, message: &DescriptorProto) {
        let full = format!("{scope}.{}", message.name());
        // A map field's entries are a nested message of their own; the field
        // reads them as a map.
        let entries: HashMap<String, &DescriptorProto> = message
            .nested_type
            .iter()
            .filter(|n| n.options.as_ref().is_some_and(|o| o.map_entry()))
            .map(|n| (format!(".{full}.{}", n.name()), n))
            .collect();
        let mut fields = BTreeMap::new();
        for field in &message.field {
            let ty = match entries.get(field.type_name()) {
                Some(entry) => {
                    let key = entry.field.iter().find(|f| f.name() == "key");
                    let value = entry.field.iter().find(|f| f.name() == "value");
                    match (key, value) {
                        (Some(key), Some(value)) => {
                            Ty::Map(Box::new(scalar(key)), Box::new(scalar(value)))
                        }
                        _ => Ty::Dyn,
                    }
                }
                None if field.label() == Label::Repeated => Ty::List(Box::new(scalar(field))),
                None => scalar(field),
            };
            fields.insert(field.name().to_string(), ty);
        }
        self.messages.insert(full.clone(), MessageType { fields });
        for nested in &message.nested_type {
            if !nested.options.as_ref().is_some_and(|o| o.map_entry()) {
                self.add_message(&full, nested);
            }
        }
        for e in &message.enum_type {
            self.add_enum(&full, e);
        }
    }

    fn add_enum(&mut self, scope: &str, e: &prost_types::EnumDescriptorProto) {
        let name = format!("{scope}.{}", e.name());
        self.enums.insert(
            name.clone(),
            e.value.iter().map(|v| v.name().to_string()).collect(),
        );
        self.enum_numbers.insert(
            name,
            e.value
                .iter()
                .map(|v| (v.name().to_string(), v.number()))
                .collect(),
        );
    }

    /// The fields every one of `subjects` has, of the same type: what a
    /// policy naming them all can read of `self`.
    pub fn shared_fields(&self, subjects: &[Subject]) -> BTreeMap<String, Ty> {
        let mut kinds = subjects.iter().map(|s| &self.messages[&s.message()].fields);
        let Some(first) = kinds.next() else {
            return BTreeMap::new();
        };
        let mut shared = first.clone();
        for fields in kinds {
            shared.retain(|name, ty| fields.get(name) == Some(ty));
        }
        shared
    }

    /// The message or enum a name written in an expression names, seen from
    /// the policy package: `Resource.Kind`, or in full.
    pub fn resolve_type(&self, name: &str) -> Option<String> {
        let full = name.strip_prefix('.').unwrap_or(name);
        [format!("{PACKAGE}.{full}"), full.to_string()]
            .into_iter()
            .find(|candidate| {
                self.messages.contains_key(candidate) || self.enums.contains_key(candidate)
            })
    }
}

/// A field's type, read one value at a time.
fn scalar(field: &prost_types::FieldDescriptorProto) -> Ty {
    let named = || field.type_name().trim_start_matches('.').to_string();
    match field.r#type() {
        Type::Bool => Ty::Bool,
        Type::String => Ty::String,
        Type::Bytes => Ty::Bytes,
        Type::Double | Type::Float => Ty::Double,
        Type::Int32
        | Type::Int64
        | Type::Sint32
        | Type::Sint64
        | Type::Sfixed32
        | Type::Sfixed64 => Ty::Int,
        Type::Uint32 | Type::Uint64 | Type::Fixed32 | Type::Fixed64 => Ty::Uint,
        Type::Enum => Ty::Enum(named()),
        Type::Message => match named().as_str() {
            "google.protobuf.Duration" => Ty::Duration,
            "google.protobuf.Timestamp" => Ty::Timestamp,
            _ => Ty::Message(named()),
        },
        Type::Group => Ty::Dyn,
    }
}

/// What a policy applies to: one kind of thing in the app, or of link
/// between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    Domain,
    Service,
    Frontend,
    Gateway,
    Resource,
    Endpoint,
    ResourceLink,
    ServiceLink,
    SubscriptionLink,
    ExposureLink,
}

impl Subject {
    pub const ALL: [Subject; 10] = [
        Subject::Domain,
        Subject::Service,
        Subject::Frontend,
        Subject::Gateway,
        Subject::Resource,
        Subject::Endpoint,
        Subject::ResourceLink,
        Subject::ServiceLink,
        Subject::SubscriptionLink,
        Subject::ExposureLink,
    ];

    /// Its name in a policy's `subjects`, and the variable it is bound as.
    pub fn name(self) -> &'static str {
        match self {
            Subject::Domain => "domain",
            Subject::Service => "service",
            Subject::Frontend => "frontend",
            Subject::Gateway => "gateway",
            Subject::Resource => "resource",
            Subject::Endpoint => "endpoint",
            Subject::ResourceLink => "resource_link",
            Subject::ServiceLink => "service_link",
            Subject::SubscriptionLink => "subscription_link",
            Subject::ExposureLink => "exposure_link",
        }
    }

    pub fn named(name: &str) -> Option<Subject> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The message it is.
    pub fn message(self) -> String {
        let name = match self {
            Subject::Domain => "Domain",
            Subject::Service => "Service",
            Subject::Frontend => "Frontend",
            Subject::Gateway => "Gateway",
            Subject::Resource => "Resource",
            Subject::Endpoint => "Endpoint",
            Subject::ResourceLink => "ResourceLink",
            Subject::ServiceLink => "ServiceLink",
            Subject::SubscriptionLink => "SubscriptionLink",
            Subject::ExposureLink => "ExposureLink",
        };
        format!("{PACKAGE}.{name}")
    }

    pub fn is_link(self) -> bool {
        matches!(
            self,
            Subject::ResourceLink
                | Subject::ServiceLink
                | Subject::SubscriptionLink
                | Subject::ExposureLink
        )
    }
}

/// The variables a policy's expressions read, the same wherever it is
/// declared: `app`, the App; `self`, the subject it is judging; and `domain`,
/// the domain it belongs to, whose encore.domain.json declares it, or the
/// root, for the app's own.
///
/// Naming one kind of subject, `self` is that kind's message. Naming several,
/// it is any of them, and has only the fields they all have (see
/// [`Schema::shared_fields`]).
pub fn variables(subjects: &[Subject]) -> BTreeMap<String, Ty> {
    let mut vars = BTreeMap::new();
    vars.insert("app".to_string(), Ty::Message(format!("{PACKAGE}.App")));
    vars.insert(
        "domain".to_string(),
        Ty::Message(format!("{PACKAGE}.Domain")),
    );
    let subject = match subjects {
        [] => Ty::Dyn,
        [only] => Ty::Message(only.message()),
        several => Ty::Subject(several.to_vec()),
    };
    vars.insert("self".to_string(), subject);
    vars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_model_from_its_descriptors() {
        let schema = Schema::policy();
        let resource = &schema.messages["encore.policy.v1.Resource"];
        assert_eq!(
            resource.fields["kind"],
            Ty::Enum("encore.policy.v1.Resource.Kind".into())
        );
        assert_eq!(
            resource.fields["tags"],
            Ty::Map(Box::new(Ty::String), Box::new(Ty::String))
        );
        assert_eq!(
            resource.fields["pubsub_subscription"],
            Ty::Message("encore.policy.v1.Resource.PubSubSubscription".into())
        );
        let sub = &schema.messages["encore.policy.v1.Resource.PubSubSubscription"];
        assert_eq!(sub.fields["message_retention"], Ty::Duration);
        let link = &schema.messages["encore.policy.v1.ResourceLink"];
        assert_eq!(
            link.fields["operations"],
            Ty::List(Box::new(Ty::Enum("encore.policy.v1.Operation".into())))
        );
        assert!(
            schema.enums["encore.policy.v1.Resource.Kind"]
                .contains(&"POSTGRES_DATABASE".to_string())
        );
        assert_eq!(
            schema.resolve_type("Resource.Kind").as_deref(),
            Some("encore.policy.v1.Resource.Kind")
        );
        assert_eq!(schema.resolve_type("Nope"), None);
    }

    #[test]
    fn every_policy_reads_app_self_and_domain() {
        let one = variables(&[Subject::ResourceLink]);
        assert_eq!(one.keys().collect::<Vec<_>>(), ["app", "domain", "self"]);
        assert_eq!(
            one["self"],
            Ty::Message("encore.policy.v1.ResourceLink".into())
        );
        let links = variables(&[Subject::ResourceLink, Subject::ServiceLink]);
        assert_eq!(
            links["self"],
            Ty::Subject(vec![Subject::ResourceLink, Subject::ServiceLink])
        );
        assert_eq!(
            links["domain"],
            Ty::Message("encore.policy.v1.Domain".into())
        );
    }

    #[test]
    fn what_several_kinds_of_subject_share() {
        let schema = Schema::policy();
        let things = schema.shared_fields(&[
            Subject::Service,
            Subject::Frontend,
            Subject::Gateway,
            Subject::Resource,
        ]);
        assert_eq!(
            things.keys().map(String::as_str).collect::<Vec<_>>(),
            ["domain", "effective_tags", "location", "name", "tags"]
        );
        let links = schema.shared_fields(&[
            Subject::ResourceLink,
            Subject::ServiceLink,
            Subject::SubscriptionLink,
            Subject::ExposureLink,
        ]);
        assert_eq!(
            links.keys().map(String::as_str).collect::<Vec<_>>(),
            ["crossing"]
        );
    }
}
