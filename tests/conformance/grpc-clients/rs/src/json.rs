//! A message as the transcript writes it: its JSON in the proto3 JSON
//! mapping, as `protojson` writes it, with every object's keys sorted and no
//! whitespace (the README's "The transcript").

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use prost_reflect::{
    DescriptorPool, DynamicMessage, FieldDescriptor, Kind, MapKey, MessageDescriptor,
    ReflectMessage, Value,
};

/// `message`'s JSON, its `Any`s resolved in `pool`.
pub fn message(pool: &DescriptorPool, message: &DynamicMessage) -> String {
    let mut out = String::new();
    write_message(pool, message, &mut out);
    out
}

/// The numbers of the fields `message` holds that its schema does not have,
/// ascending.
pub fn unknown(message: &DynamicMessage) -> Vec<u32> {
    let mut numbers: Vec<u32> = message.unknown_fields().map(|f| f.number()).collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

fn write_message(pool: &DescriptorPool, message: &DynamicMessage, out: &mut String) {
    match special(pool, message) {
        Some(json) => out.push_str(&json),
        None => write_object(&mut members(pool, message), out),
    }
}

/// The members of an ordinary message's object: its populated fields.
fn members(pool: &DescriptorPool, message: &DynamicMessage) -> Vec<(String, String)> {
    message
        .fields()
        .map(|(field, value)| {
            let mut json = String::new();
            write_value(pool, &field, value, &mut json);
            (field.json_name().to_string(), json)
        })
        .collect()
}

/// The JSON of a well-known type with a form of its own; `None` for any
/// other message.
fn special(pool: &DescriptorPool, message: &DynamicMessage) -> Option<String> {
    let desc = message.descriptor();
    let field = |name: &str| {
        let field = desc.get_field_by_name(name).unwrap();
        let value = message.get_field(&field).into_owned();
        (field, value)
    };
    let mut out = String::new();
    match desc.full_name() {
        "google.protobuf.Any" => write_any(pool, message, &mut out),
        "google.protobuf.Timestamp" => {
            let t = prost_reflect::prost_types::Timestamp {
                seconds: int64(message, "seconds"),
                nanos: int64(message, "nanos") as i32,
            };
            write_string(&t.to_string(), &mut out);
        }
        "google.protobuf.Duration" => write_string(
            &duration(int64(message, "seconds"), int64(message, "nanos")),
            &mut out,
        ),
        "google.protobuf.Struct" => {
            let (field, value) = field("fields");
            write_value(pool, &field, &value, &mut out);
        }
        "google.protobuf.ListValue" => {
            let (field, value) = field("values");
            write_value(pool, &field, &value, &mut out);
        }
        "google.protobuf.Value" => write_json_value(pool, message, &mut out),
        "google.protobuf.FieldMask" => {
            let paths: Vec<String> = match field("paths").1 {
                Value::List(paths) => paths
                    .iter()
                    .filter_map(|p| p.as_str().map(lower_camel))
                    .collect(),
                _ => Vec::new(),
            };
            write_string(&paths.join(","), &mut out);
        }
        name if is_wrapper(name) => {
            let (field, value) = field("value");
            write_value(pool, &field, &value, &mut out);
        }
        _ => return None,
    }
    Some(out)
}

/// An `Any`: its type's JSON with `@type`, a well-known type's under
/// `value`; one whose type is not in `pool` as its URL and its bytes.
fn write_any(pool: &DescriptorPool, any: &DynamicMessage, out: &mut String) {
    let url = match &*any.get_field_by_name("type_url").unwrap() {
        Value::String(url) => url.clone(),
        _ => String::new(),
    };
    let value = match &*any.get_field_by_name("value").unwrap() {
        Value::Bytes(value) => value.to_vec(),
        _ => Vec::new(),
    };
    let mut fields = vec![("@type".to_string(), json_string(&url))];
    let name = url.rsplit('/').next().unwrap_or_default();
    match pool
        .get_message_by_name(name)
        .and_then(|desc| DynamicMessage::decode(desc, value.as_slice()).ok())
    {
        Some(inner) => match special(pool, &inner) {
            Some(json) => fields.push(("value".to_string(), json)),
            None => fields.extend(members(pool, &inner)),
        },
        None => fields.push(("value".to_string(), json_string(&STANDARD.encode(&value)))),
    }
    write_object(&mut fields, out);
}

/// A `google.protobuf.Value`.
fn write_json_value(pool: &DescriptorPool, value: &DynamicMessage, out: &mut String) {
    let Some((field, v)) = value.fields().next() else {
        out.push_str("null");
        return;
    };
    match field.name() {
        "null_value" => out.push_str("null"),
        _ => write_value(pool, &field, v, out),
    }
}

fn is_wrapper(name: &str) -> bool {
    matches!(
        name,
        "google.protobuf.DoubleValue"
            | "google.protobuf.FloatValue"
            | "google.protobuf.Int64Value"
            | "google.protobuf.UInt64Value"
            | "google.protobuf.Int32Value"
            | "google.protobuf.UInt32Value"
            | "google.protobuf.BoolValue"
            | "google.protobuf.StringValue"
            | "google.protobuf.BytesValue"
    )
}

fn int64(message: &DynamicMessage, field: &str) -> i64 {
    match &*message.get_field_by_name(field).unwrap() {
        Value::I64(v) => *v,
        Value::I32(v) => i64::from(*v),
        _ => 0,
    }
}

/// A duration as protojson writes it: seconds, with 0, 3, 6 or 9 digits of
/// their fraction, and `s`.
fn duration(seconds: i64, nanos: i64) -> String {
    let negative = seconds < 0 || nanos < 0;
    let (seconds, nanos) = (seconds.unsigned_abs(), nanos.unsigned_abs());
    let sign = if negative { "-" } else { "" };
    let fraction = if nanos == 0 {
        String::new()
    } else if nanos % 1_000_000 == 0 {
        format!(".{:03}", nanos / 1_000_000)
    } else if nanos % 1_000 == 0 {
        format!(".{:06}", nanos / 1_000)
    } else {
        format!(".{nanos:09}")
    };
    format!("{sign}{seconds}{fraction}s")
}

/// A field's value: a list or map as a whole, or one of its elements.
fn write_value(pool: &DescriptorPool, field: &FieldDescriptor, value: &Value, out: &mut String) {
    match value {
        Value::List(values) => {
            out.push('[');
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_single(pool, field, v, out);
            }
            out.push(']');
        }
        Value::Map(map) => {
            let value_field = field
                .kind()
                .as_message()
                .map(MessageDescriptor::map_entry_value_field)
                .expect("a map's field is its entry's");
            let mut entries: Vec<(String, String)> = map
                .iter()
                .map(|(k, v)| {
                    let key = match k {
                        MapKey::Bool(b) => b.to_string(),
                        MapKey::I32(n) => n.to_string(),
                        MapKey::I64(n) => n.to_string(),
                        MapKey::U32(n) => n.to_string(),
                        MapKey::U64(n) => n.to_string(),
                        MapKey::String(s) => s.clone(),
                    };
                    let mut json = String::new();
                    write_single(pool, &value_field, v, &mut json);
                    (key, json)
                })
                .collect();
            write_object(&mut entries, out);
        }
        v => write_single(pool, field, v, out),
    }
}

/// One value of `field`'s kind.
fn write_single(pool: &DescriptorPool, field: &FieldDescriptor, value: &Value, out: &mut String) {
    match value {
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::I32(n) => out.push_str(&n.to_string()),
        Value::U32(n) => out.push_str(&n.to_string()),
        Value::I64(n) => write_string(&n.to_string(), out),
        Value::U64(n) => write_string(&n.to_string(), out),
        Value::F32(f) => write_float(f64::from(*f), &f.to_string(), out),
        Value::F64(f) => write_float(*f, &f.to_string(), out),
        Value::String(s) => write_string(s, out),
        Value::Bytes(b) => write_string(&STANDARD.encode(b), out),
        Value::EnumNumber(n) => match field.kind() {
            Kind::Enum(e) if e.full_name() == "google.protobuf.NullValue" => out.push_str("null"),
            Kind::Enum(e) => match e.get_value(*n) {
                Some(v) => write_string(v.name(), out),
                None => out.push_str(&n.to_string()),
            },
            _ => out.push_str(&n.to_string()),
        },
        Value::Message(m) => write_message(pool, m, out),
        Value::List(_) | Value::Map(_) => write_value(pool, field, value, out),
    }
}

/// A float as protojson writes it: its shortest form, in exponent form
/// only when it is very large or small, and its non-finite values as
/// strings. `shortest` is its shortest form, for the precision it has.
fn write_float(f: f64, shortest: &str, out: &mut String) {
    if f.is_nan() {
        return write_string("NaN", out);
    }
    if f.is_infinite() {
        return write_string(if f > 0.0 { "Infinity" } else { "-Infinity" }, out);
    }
    let abs = f.abs();
    if abs != 0.0 && !(1e-6..1e21).contains(&abs) {
        let e: f64 = shortest.parse().unwrap_or(f);
        let formatted = format!("{e:e}");
        let formatted = match formatted.split_once('e') {
            Some((m, exp)) if !exp.starts_with('-') => format!("{m}e+{exp}"),
            _ => formatted,
        };
        out.push_str(&formatted);
    } else {
        out.push_str(shortest);
    }
}

fn write_object(members: &mut [(String, String)], out: &mut String) {
    // By code point, as Rust orders strings.
    members.sort_by(|a, b| a.0.cmp(&b.0));
    out.push('{');
    for (i, (key, value)) in members.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(key, out);
        out.push(':');
        out.push_str(value);
    }
    out.push('}');
}

fn write_string(s: &str, out: &mut String) {
    out.push_str(&json_string(s));
}

fn json_string(s: &str) -> String {
    serde_json::to_string(s).expect("a string is JSON")
}

/// A FieldMask path's JSON: lowerCamel.
fn lower_camel(path: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for c in path.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}
