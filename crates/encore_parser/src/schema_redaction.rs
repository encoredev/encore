//! Compile redaction rules from a wire schema.

use encore_lib::{runtimepb, schemapb};
use encore_runtimecfg::scrub;
use schemapb::{Field, Schema, schema::Schema as Kind};

pub(crate) fn scalar(kind: Kind) -> Schema {
    Schema {
        schema: Some(kind),
        ..Default::default()
    }
}

pub(crate) fn array(items: Schema) -> Schema {
    scalar(Kind::Array(Box::new(schemapb::Array {
        items: Some(Box::new(items)),
        length: None,
    })))
}

pub(crate) fn object(fields: Vec<Field>) -> Schema {
    scalar(Kind::Struct(Box::new(schemapb::Struct {
        fields,
        ..Default::default()
    })))
}

pub(crate) fn map(value: Schema) -> Schema {
    scalar(Kind::Map(Box::new(schemapb::Map {
        key: Some(Box::new(scalar(Kind::String(Default::default())))),
        value: Some(Box::new(value)),
    })))
}

pub(crate) fn field(name: impl Into<String>, value: Schema, optional: bool) -> Field {
    Field {
        name: name.into(),
        schema: Some(value),
        optional,
        src_name: None,
    }
}

/// Returns no rules for shapes that cannot be scrubbed safely.
pub(crate) fn json_rules(schema: &Schema) -> Option<runtimepb::JsonRules> {
    fn visit(
        node: &Schema,
        prefix: &mut Vec<scrub::ScrubEntry>,
        paths: &mut Vec<scrub::Path>,
        depth: u32,
    ) -> Option<()> {
        if depth > 128 {
            return None;
        }
        let kind = node.schema.as_ref()?;
        if node.sensitive {
            paths.push(scrub::Path {
                entries: prefix.clone(),
            });
            return Some(());
        }
        match kind {
            Kind::Struct(object)
                if !object.additional_properties && object.additional.is_none() =>
            {
                let mut names = std::collections::HashSet::new();
                for field in &object.fields {
                    if !names.insert(field.name.as_str()) {
                        return None;
                    }
                    prefix.push(scrub::field(&field.name));
                    visit(field.schema.as_ref()?, prefix, paths, depth + 1)?;
                    prefix.pop();
                }
            }
            Kind::Array(array) => visit(array.items.as_deref()?, prefix, paths, depth + 1)?,
            Kind::Map(map) => {
                let key = map.key.as_deref()?;
                if !matches!(key.schema, Some(Kind::String(_))) {
                    return None;
                }
                if key.sensitive {
                    prefix.push(scrub::map_key());
                    paths.push(scrub::Path {
                        entries: prefix.clone(),
                    });
                    prefix.pop();
                }
                prefix.push(scrub::map_value());
                visit(map.value.as_deref()?, prefix, paths, depth + 1)?;
                prefix.pop();
            }
            Kind::AnyOf(union) if !union.schemas.is_empty() => {
                for member in &union.schemas {
                    visit(member, prefix, paths, depth + 1)?;
                }
            }
            Kind::String(_)
            | Kind::Bool(_)
            | Kind::Float(_)
            | Kind::Int(_)
            | Kind::Null(_)
            | Kind::Literal(_)
            | Kind::Decimal(_)
            | Kind::Bytes(_) => {}
            _ => return None,
        }
        Some(())
    }

    let mut paths = Vec::new();
    visit(schema, &mut Vec::new(), &mut paths, 0)?;
    for path in &paths {
        scrub::validate(path).ok()?;
    }
    Some(runtimepb::JsonRules { paths })
}
