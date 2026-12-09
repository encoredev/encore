//! How rows and values cross serde, both ways, without a server. The live
//! tests are `tests/clickhouse.rs`.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::de::{from_row, from_value};
use super::ser::{to_row, to_value};
use super::{Column, Error, FromRow, Param, Row, Type, Value};

fn columns(spec: &[(&str, &str)]) -> Arc<[Column]> {
    spec.iter()
        .map(|(name, ty)| Column {
            name: name.to_string(),
            type_name: ty.to_string(),
            ty: Type::parse(ty).unwrap(),
        })
        .collect()
}

fn string(s: &str) -> Value {
    Value::from(s)
}

const SECS: i64 = 1_700_000_000;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Click,
    View,
}

#[derive(Debug, Deserialize, PartialEq)]
struct Event {
    id: u64,
    #[serde(rename = "kind_name")]
    kind: Kind,
    at: DateTime<Utc>,
    day: NaiveDate,
    user: Uuid,
    tags: Vec<String>,
    score: Option<f64>,
    price: String,
    ip: IpAddr,
    attrs: HashMap<String, i32>,
    pair: (u8, String),
}

#[test]
fn a_row_is_read_into_a_struct_by_column_name() {
    let cols = columns(&[
        ("id", "UInt64"),
        ("kind_name", "Enum8('click' = 1, 'view' = 2)"),
        ("at", "DateTime64(3, 'UTC')"),
        ("day", "Date"),
        ("user", "UUID"),
        ("tags", "Array(String)"),
        ("score", "Nullable(Float64)"),
        ("price", "Decimal(10, 2)"),
        ("ip", "IPv4"),
        ("attrs", "Map(String, Int32)"),
        ("pair", "Tuple(UInt8, String)"),
        ("unread", "String"),
    ]);
    let user = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
    let values = vec![
        Value::UInt(7),
        Value::Enum("view".into()),
        Value::DateTime64 {
            ticks: SECS * 1000 + 250,
            precision: 3,
            tz: Some("UTC".into()),
        },
        Value::date(NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()),
        Value::Uuid(user),
        Value::Array(vec![string("a"), string("b")]),
        Value::Null,
        Value::Decimal("12.30".into()),
        Value::Ipv4(Ipv4Addr::new(10, 0, 0, 1)),
        Value::Map(vec![(string("x"), Value::Int(-1))]),
        Value::Tuple(vec![Value::UInt(1), string("one")]),
        string("ignored"),
    ];
    let event: Event = from_row(&cols, values).unwrap();
    assert_eq!(
        event,
        Event {
            id: 7,
            kind: Kind::View,
            at: DateTime::from_timestamp(SECS, 250_000_000).unwrap(),
            day: NaiveDate::from_ymd_opt(2024, 2, 29).unwrap(),
            user,
            tags: vec!["a".into(), "b".into()],
            score: None,
            price: "12.30".into(),
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            attrs: [("x".to_string(), -1)].into(),
            pair: (1, "one".into()),
        }
    );
    let _ = Kind::Click;
}

#[test]
fn a_row_is_read_into_a_tuple_a_map_or_its_one_column() {
    let cols = columns(&[("n", "UInt64"), ("s", "String")]);
    let row = vec![Value::UInt(3), string("x")];
    let t: (u32, String) = from_row(&cols, row.clone()).unwrap();
    assert_eq!(t, (3, "x".into()));
    let m: BTreeMap<String, serde_json::Value> = from_row(&cols, row.clone()).unwrap();
    assert_eq!(m["n"], 3);
    assert_eq!(m["s"], "x");
    // A tuple takes every column.
    let err = from_row::<(u32,)>(&cols, row.clone()).unwrap_err();
    assert!(err.0.contains("invalid length"), "{err}");
    // A scalar is the one column of a row that has one.
    let err = from_row::<u64>(&cols, row).unwrap_err();
    assert!(err.0.contains("a row of 2 columns"), "{err}");

    let one = columns(&[("count()", "UInt64")]);
    assert_eq!(from_row::<u64>(&one, vec![Value::UInt(42)]).unwrap(), 42);
    assert_eq!(
        from_row::<Option<u64>>(&one, vec![Value::Null]).unwrap(),
        None
    );
}

#[test]
fn a_column_that_does_not_fit_names_the_column() {
    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Small {
        n: u8,
    }
    let cols = columns(&[("n", "UInt64")]);
    let err = from_row::<Small>(&cols, vec![Value::UInt(300)]).unwrap_err();
    assert!(err.0.starts_with("column \"n\": "), "{err}");

    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Missing {
        n: u64,
        other: u64,
    }
    let err = from_row::<Missing>(&cols, vec![Value::UInt(1)]).unwrap_err();
    assert!(err.0.contains("missing field `other`"), "{err}");
}

#[test]
fn values_are_read_in_the_forms_asked_for() {
    let at = Value::DateTime {
        secs: SECS,
        tz: Some("Europe/Stockholm".into()),
    };
    // A timestamp is RFC 3339 text in UTC, Unix seconds, or seconds with a
    // fraction.
    assert_eq!(
        from_value::<String>(at.clone()).unwrap(),
        "2023-11-14T22:13:20Z"
    );
    assert_eq!(from_value::<i64>(at.clone()).unwrap(), SECS);
    let at64 = Value::DateTime64 {
        ticks: SECS * 1_000_000 + 5,
        precision: 6,
        tz: None,
    };
    assert_eq!(
        from_value::<DateTime<Utc>>(at64.clone()).unwrap(),
        DateTime::from_timestamp(SECS, 5_000).unwrap()
    );
    assert_eq!(from_value::<f64>(at64).unwrap(), SECS as f64 + 0.000005);

    // Decimals and 256-bit integers are their text, or numbers.
    assert_eq!(
        from_value::<f64>(Value::Decimal("-1.25".into())).unwrap(),
        -1.25
    );
    assert_eq!(from_value::<i64>(Value::Decimal("42".into())).unwrap(), 42);
    assert_eq!(
        from_value::<u128>(Value::BigInt(
            "340282366920938463463374607431768211455".into()
        ))
        .unwrap(),
        u128::MAX
    );
    assert_eq!(
        from_value::<String>(Value::BigInt("-1".into())).unwrap(),
        "-1"
    );

    // Integers are range checked; 128-bit ones read as narrower types.
    assert!(from_value::<i8>(Value::Int(128)).is_err());
    assert_eq!(from_value::<i128>(Value::Int128(-5)).unwrap(), -5);
    assert_eq!(from_value::<u64>(Value::UInt128(5)).unwrap(), 5);
    assert!(from_value::<bool>(Value::UInt(1)).unwrap());

    // Bytes that aren't UTF-8 are bytes, not a string.
    let raw = Value::String(vec![0xff, 0x00]);
    assert_eq!(
        from_value::<Vec<u8>>(raw.clone()).unwrap(),
        vec![0xff, 0x00]
    );
    assert!(
        from_value::<String>(raw)
            .unwrap_err()
            .0
            .contains("not valid UTF-8")
    );
    assert_eq!(from_value::<Vec<u8>>(string("ab")).unwrap(), b"ab".to_vec());

    // NULL is `None`, and isn't a value.
    assert_eq!(from_value::<Option<i32>>(Value::Null).unwrap(), None);
    assert_eq!(from_value::<Option<i32>>(Value::Int(1)).unwrap(), Some(1));
    assert!(from_value::<i32>(Value::Null).is_err());

    // Arrays of nullable values, and maps with integer keys.
    assert_eq!(
        from_value::<Vec<Option<i64>>>(Value::Array(vec![Value::Int(1), Value::Null])).unwrap(),
        vec![Some(1), None]
    );
    assert_eq!(
        from_value::<BTreeMap<u32, String>>(Value::Map(vec![(Value::UInt(2), string("b"))]))
            .unwrap(),
        BTreeMap::from([(2, "b".to_string())])
    );
}

#[test]
fn a_json_column_is_read_as_json_or_its_text() {
    #[derive(Debug, Deserialize, PartialEq)]
    struct Doc {
        a: Vec<u32>,
    }
    let doc = Value::Json(r#"{"a":[1,2]}"#.into());
    assert_eq!(
        from_value::<Doc>(doc.clone()).unwrap(),
        Doc { a: vec![1, 2] }
    );
    assert_eq!(
        from_value::<serde_json::Value>(doc.clone()).unwrap(),
        serde_json::json!({"a": [1, 2]})
    );
    assert_eq!(from_value::<String>(doc).unwrap(), r#"{"a":[1,2]}"#);
}

#[test]
fn enums_are_read_by_variant_name() {
    #[derive(Debug, Deserialize, PartialEq)]
    enum Shape {
        Dot,
        Circle(f64),
    }
    assert_eq!(
        from_value::<Shape>(Value::Enum("Dot".into())).unwrap(),
        Shape::Dot
    );
    assert_eq!(from_value::<Shape>(string("Dot")).unwrap(), Shape::Dot);
    assert_eq!(
        from_value::<Shape>(Value::Map(vec![(string("Circle"), Value::Float64(1.5))])).unwrap(),
        Shape::Circle(1.5)
    );
    assert!(from_value::<Shape>(string("Square")).is_err());
}

#[test]
fn a_row_reads_its_columns_by_name_or_position() {
    let row = Row {
        columns: columns(&[("id", "UInt64"), ("name", "String")]),
        values: vec![Value::UInt(1), string("ada")],
    };
    assert_eq!(row.get::<u64>("id"), 1);
    assert_eq!(row.get::<String>(1), "ada");
    assert_eq!(row.columns()[1].name, "name");
    assert_eq!(row.values()[0], Value::UInt(1));
    assert!(matches!(
        row.try_get::<u64>("nope"),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        row.try_get::<u64>(2),
        Err(Error::InvalidArgument(_))
    ));
    let err = row.try_get::<u64>("name").unwrap_err();
    assert!(
        matches!(&err, Error::Decode(m) if m.starts_with("column \"name\"")),
        "{err}"
    );
    let (id, name): (u64, String) = row.deserialize().unwrap();
    assert_eq!((id, name.as_str()), (1, "ada"));

    // A `Row` is a row, as it is; anything else is read from it.
    let again = Row::from_row(&row.columns, row.values.clone()).unwrap();
    assert_eq!(again, row);
}

#[derive(Serialize)]
struct Insert<'a> {
    id: u64,
    name: &'a str,
    at: DateTime<Utc>,
    day: NaiveDate,
    user: Uuid,
    tags: Vec<&'a str>,
    score: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(with = "serde_bytes_like")]
    raw: Vec<u8>,
    kind: Mode,
    attrs: BTreeMap<&'a str, i16>,
    pair: (i8, bool),
}

#[derive(Serialize)]
enum Mode {
    Fast,
}

/// `serde_bytes`' way of writing bytes, without the crate.
mod serde_bytes_like {
    pub fn serialize<S: serde::Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(b)
    }
}

#[test]
fn a_struct_is_written_as_its_columns() {
    let at = DateTime::from_timestamp(SECS, 123_000_000).unwrap();
    let day = NaiveDate::from_ymd_opt(2024, 1, 2).unwrap();
    let row = to_row(&Insert {
        id: 1,
        name: "ada",
        at,
        day,
        user: Uuid::nil(),
        tags: vec!["x"],
        score: None,
        note: None,
        raw: vec![1, 2],
        kind: Mode::Fast,
        attrs: BTreeMap::from([("k", 3)]),
        pair: (-1, true),
    })
    .unwrap();
    let names: Vec<_> = row.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "id", "name", "at", "day", "user", "tags", "score", "raw", "kind", "attrs", "pair"
        ]
    );
    let values: Vec<_> = row.into_iter().map(|(_, v)| v).collect();
    assert_eq!(
        values,
        [
            Value::UInt(1),
            string("ada"),
            // `chrono` and `uuid` write their text, which the insert reads
            // as the column's type.
            string("2023-11-14T22:13:20.123Z"),
            string("2024-01-02"),
            string("00000000-0000-0000-0000-000000000000"),
            Value::Array(vec![string("x")]),
            Value::Null,
            Value::String(vec![1, 2]),
            Value::Enum("Fast".into()),
            Value::Map(vec![(string("k"), Value::Int(3))]),
            Value::Tuple(vec![Value::Int(-1), Value::Bool(true)]),
        ]
    );
}

#[test]
fn a_row_to_insert_is_a_struct_or_a_map() {
    let map = HashMap::from([("n", 1u8)]);
    assert_eq!(
        to_row(&map).unwrap(),
        vec![("n".to_string(), Value::UInt(1))]
    );
    assert!(to_row(&(1, 2)).unwrap_err().0.contains("not a tuple"));
    assert!(to_row(&5).unwrap_err().0.contains("not an integer"));
    assert!(
        to_row(&HashMap::from([(1, 2)]))
            .unwrap_err()
            .0
            .contains("column names")
    );
}

#[test]
fn values_are_written_as_their_clickhouse_forms() {
    #[derive(Serialize)]
    enum E {
        Unit,
        New(u8),
        Tuple(u8, u8),
        Struct { a: u8 },
    }
    assert_eq!(to_value(&E::Unit).unwrap(), Value::Enum("Unit".into()));
    assert_eq!(
        to_value(&E::New(1)).unwrap(),
        Value::Map(vec![(string("New"), Value::UInt(1))])
    );
    assert_eq!(
        to_value(&E::Tuple(1, 2)).unwrap(),
        Value::Map(vec![(
            string("Tuple"),
            Value::Tuple(vec![Value::UInt(1), Value::UInt(2)])
        )])
    );
    assert_eq!(
        to_value(&E::Struct { a: 1 }).unwrap(),
        Value::Map(vec![(
            string("Struct"),
            Value::Map(vec![(string("a"), Value::UInt(1))])
        )])
    );
    assert_eq!(to_value(&'c').unwrap(), string("c"));
    assert_eq!(to_value(&u128::MAX).unwrap(), Value::UInt128(u128::MAX));
    assert_eq!(to_value(&Some(())).unwrap(), Value::Null);
}

#[test]
fn parameters_are_made_from_rust_values() {
    let p = |v: Param| v.0;
    assert_eq!(p(5u8.into()), Value::UInt(5));
    assert_eq!(p((-5i32).into()), Value::Int(-5));
    assert_eq!(p("a".into()), string("a"));
    assert_eq!(p(String::from("a").into()), string("a"));
    // `Vec<u8>` is bytes; other vectors are arrays.
    assert_eq!(p(vec![1u8, 2].into()), Value::String(vec![1, 2]));
    assert_eq!(
        p(vec![1u16, 2].into()),
        Value::Array(vec![Value::UInt(1), Value::UInt(2)])
    );
    assert_eq!(
        p(vec![Some("a"), None].into()),
        Value::Array(vec![string("a"), Value::Null])
    );
    assert_eq!(
        p(vec![vec![1i64]].into()),
        Value::Array(vec![Value::Array(vec![Value::Int(1)])])
    );
    assert_eq!(p(None::<i64>.into()), Value::Null);
    assert_eq!(
        p(BTreeMap::from([("k", 1.5f64)]).into()),
        Value::Map(vec![(string("k"), Value::Float64(1.5))])
    );
    assert_eq!(
        p(HashMap::from([(1u32, true)]).into()),
        Value::Map(vec![(Value::UInt(1), Value::Bool(true))])
    );
    let at = DateTime::from_timestamp(SECS, 1_000).unwrap();
    assert_eq!(p(at.into()), Value::timestamp_micros(SECS * 1_000_000 + 1));
    assert_eq!(p(at.naive_utc().into()), p(at.into()));
    let day = NaiveDate::from_ymd_opt(1970, 1, 2).unwrap();
    assert_eq!(p(day.into()), Value::Date(1));
    assert_eq!(p(Uuid::nil().into()), Value::Uuid(Uuid::nil()));
    assert_eq!(
        p(IpAddr::V4(Ipv4Addr::LOCALHOST).into()),
        Value::Ipv4(Ipv4Addr::LOCALHOST)
    );
    // The explicit form.
    assert_eq!(
        p(Value::Decimal("1.50".into()).into()),
        Value::Decimal("1.50".into())
    );
    assert_eq!(Param::null().value(), &Value::Null);
}

#[test]
fn errors_convert_from_the_cores() {
    use encore_sdk_core::clickhouse::Error as Core;
    let err = super::ch_err(Core::Server {
        code: 60,
        name: "UNKNOWN_TABLE".into(),
        message: "Code: 60. DB::Exception: no table. (UNKNOWN_TABLE)".into(),
    });
    assert_eq!(err.code(), Some(60));
    assert!(matches!(&err, Error::Server { name, .. } if name == "UNKNOWN_TABLE"));
    assert_eq!(
        err.to_string(),
        "Code: 60. DB::Exception: no table. (UNKNOWN_TABLE)"
    );
    assert_eq!(super::ch_err(Core::NoRows), Error::NoRows);
    assert!(matches!(
        super::ch_err(Core::Unavailable("down".into())),
        Error::Unavailable(m) if m == "down"
    ));
}
