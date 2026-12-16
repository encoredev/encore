use prost::Message as _;
use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor, SerializeOptions};
use protox::file::{File, FileResolver};

use super::*;
use crate::pb::{FieldPath, FieldPathElement, FieldType};
use crate::scrub::{self, Path};

const PROTO: &str = r#"
syntax = "proto3";
package t;
message Card { string number = 1; string holder = 2; }
message Order {
  repeated Card cards = 1;
  map<string, Card> by_name = 2;
  map<string, string> secrets = 3;
  string api_key = 4 [json_name = "key"];
  oneof payment { Card card = 5; string voucher = 6; }
  int64 pin = 7;
  fixed32 code = 8;
  Card primary = 9;
  map<string, string> labels = 10;
  string note = 11;
  double ratio = 12;
  repeated int32 codes = 13;
  bytes blob = 14;
}
"#;

struct One;

impl FileResolver for One {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        match name {
            "t.proto" => File::from_source(name, PROTO),
            _ => Err(protox::Error::file_not_found(name)),
        }
    }
}

fn order() -> MessageDescriptor {
    let mut compiler = protox::Compiler::with_file_resolver(One);
    compiler.open_files(["t.proto"]).unwrap();
    let pool: DescriptorPool = compiler.descriptor_pool();
    pool.get_message_by_name("t.Order").unwrap()
}

/// The message `json` reads as, in proto JSON.
///
/// Its numbers are handed to prost-reflect as strings, which proto JSON
/// reads too: with serde_json's `arbitrary_precision`, which a workspace
/// build enables (rolldown's), serde_json hands a deserializer a number as
/// a map, which prost-reflect refuses for a float.
fn message(json: &str) -> DynamicMessage {
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    DynamicMessage::deserialize(order(), numbers_as_strings(value)).unwrap()
}

/// `value` with every number a string.
fn numbers_as_strings(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Number(n) => Value::String(n.to_string()),
        Value::Array(items) => Value::Array(items.into_iter().map(numbers_as_strings).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| (k, numbers_as_strings(v)))
                .collect(),
        ),
        other => other,
    }
}

/// `m` in proto JSON, under json_names or under names.
fn to_json(m: &DynamicMessage, proto_names: bool) -> String {
    let options = SerializeOptions::new().use_proto_field_name(proto_names);
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::new(&mut out);
    m.serialize_with_options(&mut ser, &options).unwrap();
    String::from_utf8(out).unwrap()
}

/// One step of a path in a test: the field's number, its name and proto
/// JSON key, its type, and, for a map, its values' type; whether it is
/// repeated.
#[derive(Clone)]
struct El {
    number: i32,
    names: Vec<String>,
    ty: FieldType,
    values: Option<FieldType>,
}

/// An element through the field `number` named `name`, its proto JSON key
/// `json_name`, of type `ty`.
fn el(number: i32, name: &str, json_name: &str, ty: FieldType) -> El {
    let mut names = vec![json_name.to_string()];
    if name != json_name {
        names.push(name.to_string());
    }
    El {
        number,
        names,
        ty,
        values: None,
    }
}

/// A repeated element.
fn repeated(number: i32, name: &str, json_name: &str, ty: FieldType) -> El {
    el(number, name, json_name, ty)
}

/// An element through the map field `number`, its values of type `values`.
fn map(number: i32, name: &str, json_name: &str, values: FieldType) -> El {
    El {
        values: Some(values),
        ..el(number, name, json_name, FieldType::Unspecified)
    }
}

fn path(elements: &[El]) -> Vec<El> {
    elements.to_vec()
}

/// `paths` as protobuf rules' paths, compiled.
fn binary_paths(paths: &[Vec<El>]) -> Vec<ProtoPath> {
    paths
        .iter()
        .map(|p| {
            ProtoPath::of(&FieldPath {
                elements: p
                    .iter()
                    .map(|e| FieldPathElement {
                        field_number: e.number,
                        field_type: e.ty.into(),
                        value_type: e.values.map(Into::into),
                    })
                    .collect(),
            })
        })
        .collect()
}

/// Typed proto JSON paths, covering every field name alias.
fn json_paths(paths: &[Vec<El>]) -> Vec<Path> {
    paths
        .iter()
        .flat_map(|p| {
            let mut paths = vec![scrub::fields(&[])];
            for (i, e) in p.iter().enumerate() {
                paths = paths
                    .into_iter()
                    .flat_map(|path| {
                        e.names.iter().map(move |name| {
                            let mut path = path.clone();
                            path.entries.push(scrub::field(name));
                            if e.values.is_some() && i + 1 < p.len() {
                                path.entries.push(scrub::map_value());
                            }
                            path
                        })
                    })
                    .collect();
            }
            paths
        })
        .collect()
}

fn binary(message: &[u8], paths: &[Vec<El>]) -> Result<Vec<u8>, Error> {
    super::binary(message, &binary_paths(paths))
}

fn json(doc: &[u8], paths: &[Vec<El>]) -> Vec<u8> {
    super::super::json::redact(doc, &json_paths(paths)).unwrap()
}

/// Paths to string values only, so a redacted message still decodes.
fn string_paths() -> Vec<Vec<El>> {
    let number = el(1, "number", "number", FieldType::String);
    vec![
        path(&[
            repeated(1, "cards", "cards", FieldType::Unspecified),
            number.clone(),
        ]),
        path(&[
            map(2, "by_name", "byName", FieldType::Unspecified),
            number.clone(),
        ]),
        path(&[el(4, "api_key", "key", FieldType::String)]),
        path(&[el(5, "card", "card", FieldType::Unspecified), number]),
        path(&[el(6, "voucher", "voucher", FieldType::String)]),
    ]
}

const ORDER: &str = r#"{
  "cards": [{"number": "1111", "holder": "a"}, {"number": "2222"}],
  "byName": {"x": {"number": "3333", "holder": "x"}, "y": {"holder": "y"}},
  "secrets": {"s": "hidden"},
  "key": "k-123",
  "card": {"number": "4444", "holder": "c"},
  "pin": "1234",
  "code": 77,
  "primary": {"number": "5555"},
  "labels": {"env": "prod", "team": "core"},
  "note": "kept"
}"#;

#[test]
fn binary_and_json_readings_agree() {
    let original = message(ORDER);
    let paths = string_paths();

    let binary_msg = original.encode_to_vec();
    let redacted = binary(&binary_msg, &paths).unwrap();
    let decoded = DynamicMessage::decode(order(), redacted.as_slice()).unwrap();
    let from_binary: serde_json::Value = serde_json::from_str(&to_json(&decoded, false)).unwrap();

    for proto_names in [false, true] {
        let doc = to_json(&original, proto_names);
        let redacted = json(doc.as_bytes(), &paths);
        let read = message(std::str::from_utf8(&redacted).unwrap());
        let from_json: serde_json::Value = serde_json::from_str(&to_json(&read, false)).unwrap();
        assert_eq!(from_json, from_binary, "proto names: {proto_names}");
    }

    let want: serde_json::Value = serde_json::from_str(
        r#"{
          "cards": [{"number": "[REDACTED]", "holder": "a"}, {"number": "[REDACTED]"}],
          "byName": {"x": {"number": "[REDACTED]", "holder": "x"}, "y": {"holder": "y"}},
          "secrets": {"s": "hidden"},
          "key": "[REDACTED]",
          "card": {"number": "[REDACTED]", "holder": "c"},
          "pin": "1234",
          "code": 77,
          "primary": {"number": "5555"},
          "labels": {"env": "prod", "team": "core"},
          "note": "kept"
        }"#,
    )
    .unwrap();
    assert_eq!(from_binary, want);
}

#[test]
fn bytes_are_redacted_as_bytes_in_the_binary_format() {
    // "secret", base64-encoded.
    let original = message(r#"{"blob": "c2VjcmV0", "note": "n"}"#);
    let paths = [path(&[el(14, "blob", "blob", FieldType::Bytes)])];

    let binary_msg = original.encode_to_vec();
    let redacted = binary(&binary_msg, &paths).unwrap();
    let from_binary = DynamicMessage::decode(order(), redacted.as_slice()).unwrap();

    let doc = to_json(&original, false);
    let redacted = json(doc.as_bytes(), &paths);
    // JSON writes the string, whatever the value's type.
    assert_eq!(
        std::str::from_utf8(&redacted).unwrap(),
        r#"{"note":"n","blob":"[REDACTED]"}"#
    );
    assert_eq!(
        from_binary
            .get_field_by_name("blob")
            .unwrap()
            .as_bytes()
            .unwrap()
            .as_ref(),
        b"[REDACTED]"
    );
}

#[test]
fn a_oneofs_other_member_is_kept() {
    let original = message(r#"{"voucher": "v-1", "note": "n"}"#);
    let binary_msg = original.encode_to_vec();
    let redacted = binary(&binary_msg, &string_paths()).unwrap();
    let decoded = DynamicMessage::decode(order(), redacted.as_slice()).unwrap();
    assert_eq!(
        to_json(&decoded, false),
        r#"{"voucher":"[REDACTED]","note":"n"}"#
    );
}

#[test]
fn numbers_are_zeroed_their_fields_kept() {
    let original = message(r#"{"pin": "1234", "code": 77, "ratio": 0.5, "note": "n"}"#);
    let paths = [
        path(&[el(7, "pin", "pin", FieldType::Unspecified)]),
        path(&[el(8, "code", "code", FieldType::Unspecified)]),
        path(&[el(12, "ratio", "ratio", FieldType::Unspecified)]),
    ];
    let binary_msg = original.encode_to_vec();
    let redacted = binary(&binary_msg, &paths).unwrap();
    // Each field is on the wire still, zero.
    let mut want = vec![7 << 3, 0, (8 << 3) | 5, 0, 0, 0, 0];
    want.extend_from_slice(&[(11 << 3) | 2, 1, b'n']);
    want.extend_from_slice(&[(12 << 3) | 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(redacted, want);
    // Proto JSON has the string.
    let doc = to_json(&original, false);
    let redacted = json(doc.as_bytes(), &paths);
    assert_eq!(
        std::str::from_utf8(&redacted).unwrap(),
        r#"{"pin":"[REDACTED]","code":"[REDACTED]","note":"n","ratio":"[REDACTED]"}"#
    );
}

#[test]
fn messages_maps_and_packed_numbers_redacted_whole_are_left_out() {
    let original = message(
        r#"{
          "primary": {"number": "1"},
          "secrets": {"a": "1", "b": "2"},
          "byName": {"x": {"number": "2"}},
          "codes": [1, 2, 300],
          "cards": [{"number": "3"}],
          "note": "kept"
        }"#,
    );
    let paths = [
        // Maps, whole.
        path(&[map(3, "secrets", "secrets", FieldType::String)]),
        path(&[map(2, "by_name", "byName", FieldType::Unspecified)]),
        // A message; repeated messages.
        path(&[el(9, "primary", "primary", FieldType::Unspecified)]),
        path(&[repeated(1, "cards", "cards", FieldType::Unspecified)]),
        // Packed numbers.
        path(&[repeated(13, "codes", "codes", FieldType::Unspecified)]),
    ];
    let binary_msg = original.encode_to_vec();
    let redacted = binary(&binary_msg, &paths).unwrap();
    // It decodes against its schema.
    let decoded = DynamicMessage::decode(order(), redacted.as_slice()).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&to_json(&decoded, false)).unwrap(),
        serde_json::json!({"note": "kept"})
    );

    // Terminal JSON paths replace the entire value, including arrays.
    let doc = to_json(&original, false);
    let redacted = json(doc.as_bytes(), &paths);
    let read: serde_json::Value = serde_json::from_slice(&redacted).unwrap();
    for key in ["primary", "secrets", "byName"] {
        assert_eq!(read[key], "[REDACTED]", "{key}");
    }
    assert_eq!(read["codes"], "[REDACTED]");
    assert_eq!(read["cards"], "[REDACTED]");
}

#[test]
fn unpacked_numbers_of_a_packed_field_are_zeroed() {
    // `codes` sent unpacked, as a writer may.
    let binary_msg = [(13 << 3), 1, (13 << 3), 2, (11 << 3) | 2, 1, b'n'];
    let paths = [path(&[repeated(
        13,
        "codes",
        "codes",
        FieldType::Unspecified,
    )])];
    let redacted = binary(&binary_msg, &paths).unwrap();
    assert_eq!(
        redacted.as_ref(),
        [(13 << 3), 0, (13 << 3), 0, (11 << 3) | 2, 1, b'n']
    );
    let decoded = DynamicMessage::decode(order(), redacted.as_slice()).unwrap();
    assert_eq!(to_json(&decoded, false), r#"{"note":"n","codes":[0,0]}"#);
}

#[test]
fn nothing_to_redact_copies_the_message() {
    let binary_msg = message(r#"{"note": "n", "cards": [{"holder": "h"}]}"#).encode_to_vec();
    assert_eq!(
        super::binary(&binary_msg, &binary_paths(&string_paths())).unwrap(),
        binary_msg
    );
    assert!(is_message(&binary_msg));
}

#[test]
fn what_is_not_the_wire_format_is_refused() {
    let paths = binary_paths(&string_paths());
    for bad in [
        // A tag with no value.
        &[(4 << 3) | 2][..],
        // A length past the end.
        &[(4 << 3) | 2, 5, b'a'],
        // Field 0.
        &[0, 1],
        // A group.
        &[(4 << 3) | 3],
        // A varint never ending.
        &[
            (7 << 3),
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
        ],
    ] {
        assert_eq!(super::binary(bad, &paths), Err(Error::Syntax), "{bad:?}");
    }
    // A path through a field that is no message.
    assert_eq!(super::binary(&[(1 << 3), 1], &paths), Err(Error::Shape));
    // Inside a message a path goes through.
    let cards = [(1 << 3) | 2, 2, (1 << 3) | 2, 9];
    assert_eq!(super::binary(&cards, &paths), Err(Error::Shape));
    let deep = (0..=MAX_DEPTH).fold(Vec::new(), |inner, _| {
        let mut m = vec![(1 << 3) | 2];
        let mut len = inner.len();
        while len >= 0x80 {
            m.push((len as u8) | 0x80);
            len >>= 7;
        }
        m.push(len as u8);
        m.extend(inner);
        m
    });
    let into = [ProtoPath {
        numbers: vec![1; MAX_DEPTH + 2],
        leaves_out: false,
    }];
    assert_eq!(super::binary(&deep, &into), Err(Error::Shape));
    // Wire-valid at the top only where its values are whole.
    assert!(!is_message(&[(4 << 3) | 2, 5, b'a']));
    assert!(is_message(&cards));
    assert!(is_message(b""));
}

#[test]
fn lengths_are_written_again_only_where_redaction_changed_them() {
    // `primary`, its number redacted: longer. A length written in two
    // bytes, needlessly, kept where nothing in the message changed.
    let primary = [(9 << 3) | 2, 3, (1 << 3) | 2, 1, b'5'];
    let paths = [path(&[
        el(9, "primary", "primary", FieldType::Unspecified),
        el(1, "number", "number", FieldType::String),
    ])];
    let mut want = vec![(9 << 3) | 2, 12, (1 << 3) | 2, 10];
    want.extend_from_slice(b"[REDACTED]");
    assert_eq!(binary(&primary, &paths).unwrap(), want);
    let padded = [(9 << 3) | 2, 0x82, 0x00, (2 << 3) | 2, 0];
    assert_eq!(binary(&padded, &paths).unwrap(), padded);
}

#[test]
fn the_copy_does_not_depend_on_the_chunks() {
    let paths = binary_paths(&string_paths());
    let binary_msg = message(ORDER).encode_to_vec();
    let whole = super::binary(&binary_msg, &paths).unwrap();
    for size in 1..12 {
        let mut out = Vec::new();
        let mut reader = Protobuf::new(&paths, &mut out);
        for chunk in binary_msg.chunks(size) {
            reader.push(&paths, chunk, &mut out).unwrap();
        }
        reader.finish().unwrap();
        assert_eq!(out, whole, "{size}");
    }
}

#[test]
fn a_payload_stops_at_its_field_and_enclosing_message() {
    // Inside field 1, keep the 128-byte field 2 and redact field 1.
    // The following top-level field 2 must still be read as a separate field.
    let paths = [ProtoPath {
        numbers: vec![1, 1],
        leaves_out: false,
    }];
    let mut input = vec![10, 0x87, 1, 18, 0x80, 1];
    input.extend([0xff; 128]);
    input.extend_from_slice(b"\x0a\x02pw\x12\x01x");
    let mut want = vec![10, 0x8f, 1, 18, 0x80, 1];
    want.extend([0xff; 128]);
    want.extend_from_slice(b"\x0a\x0a[REDACTED]\x12\x01x");

    for split in 0..=input.len() {
        let mut out = Vec::new();
        let mut reader = Protobuf::new(&paths, &mut out);
        reader.push(&paths, &input[..split], &mut out).unwrap();
        assert_eq!(reader.read(), split);
        reader.push(&paths, &input[split..], &mut out).unwrap();
        reader.finish().unwrap();
        assert_eq!(out, want, "split at {split}");
        assert_eq!(reader.read(), input.len());
    }

    // A bad tag just after the payload is a top-level syntax error.
    let mut out = Vec::new();
    let mut reader = Protobuf::new(&paths, &mut out);
    input.extend_from_slice(&[0, 1]);
    assert_eq!(reader.push(&paths, &input, &mut out), Err(Error::Syntax));
    assert_eq!(reader.read(), input.len() - 1);
}

#[test]
fn overflowing_varints_are_rejected() {
    for last in 2..=127 {
        let mut varint = Varint::default();
        for _ in 0..9 {
            assert_eq!(varint.push(0x80), Ok(false));
        }
        assert!(varint.push(last).is_err(), "last byte {last}");
    }
}

#[test]
fn overflowing_scalar_varints_are_rejected() {
    let paths = binary_paths(&string_paths());
    for tag in [7 << 3, 15 << 3] {
        let message = [&[tag][..], &[0x80; 9], &[2]].concat();
        assert_eq!(super::binary(&message, &paths), Err(Error::Syntax));
        let maximum = [&[tag][..], &[0xff; 9], &[1]].concat();
        assert_eq!(super::binary(&maximum, &paths), Ok(maximum));
    }
}

#[test]
fn out_of_range_field_numbers_are_rejected() {
    let paths = [path(&[el(4, "api_key", "key", FieldType::String)])];
    let largest = [b"\xfa\xff\xff\xff\x0f\x06".as_slice(), b"secret"].concat();
    assert!(DynamicMessage::decode(order(), largest.as_slice()).is_ok());
    assert_eq!(binary(&largest, &paths).unwrap(), largest);
    let mut accepted = Vec::new();
    for number in [1u64 << 29, (1u64 << 32) + 11, u64::MAX >> 3] {
        let mut tag = (number << 3) | 2;
        let mut body = Vec::new();
        while tag >= 128 {
            body.push((tag as u8 & 127) | 128);
            tag >>= 7;
        }
        body.push(tag as u8);
        body.push(6);
        body.extend_from_slice(b"secret");
        assert!(DynamicMessage::decode(order(), body.as_slice()).is_err());
        accepted.push((number, binary(&body, &paths)));
    }
    assert!(
        accepted.iter().all(|(_, result)| result.is_err()),
        "malformed fields were copied: {accepted:?}"
    );
}
