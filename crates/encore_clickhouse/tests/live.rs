//! Against a real server: set `ENCORE_CLICKHOUSE_TEST_URL` to its HTTP
//! interface with a user that may create databases, such as
//! `http://default:pw@127.0.0.1:8123`. Skipped when unset.

use encore_clickhouse::{Client, ClientConfig, Credentials, Error, Request, Value};

fn client() -> Option<Client> {
    let raw = std::env::var("ENCORE_CLICKHOUSE_TEST_URL").ok()?;
    let mut url = url::Url::parse(&raw).unwrap();
    let creds = Credentials {
        user: url.username().to_string(),
        password: url.password().unwrap_or_default().to_string(),
    };
    url.set_username("").unwrap();
    url.set_password(None).unwrap();
    Some(
        Client::new(ClientConfig {
            url: url.to_string(),
            tls: None,
            max_connections: 4,
            credentials: Some(creds),
        })
        .unwrap(),
    )
}

async fn fresh_db(c: &Client, name: &str) -> String {
    let db = format!("encore_ch_test_{name}");
    c.exec(Request::new(format!("DROP DATABASE IF EXISTS {db} SYNC")))
        .await
        .unwrap();
    c.exec(Request::new(format!("CREATE DATABASE {db}")))
        .await
        .unwrap();
    db
}

#[tokio::test]
async fn decodes_types() {
    let Some(c) = client() else { return };
    let rows = c
        .query(Request::new(
            "SELECT
                toInt8(-1) AS i8, toUInt64(18446744073709551615) AS u64,
                toInt128('-170141183460469231731687303715884105728') AS i128,
                toUInt256('115792089237316195423570985008687907853269984665640564039457584007913129639935') AS u256,
                toInt256(-5) AS i256,
                toFloat32(1.5) AS f32, 2.25 AS f64, toBFloat16(1.5) AS bf,
                toDecimal64(-12.3, 2) AS d64, toDecimal256('1.000000000000000000001', 21) AS d256,
                'héllo' AS s, toFixedString('ab', 4) AS fs,
                toUUID('61f0c404-5cb3-11e7-907b-a6006ad3dba0') AS u,
                toDate('2024-02-29') AS d, toDate32('1900-01-01') AS d32,
                toDateTime('2024-01-02 03:04:05', 'UTC') AS dt,
                toDateTime64('2024-01-02 03:04:05.123456', 6, 'Asia/Tokyo') AS dt64,
                CAST('b', 'Enum8(\\'a\\' = 1, \\'b\\' = 2)') AS e,
                toIPv4('10.0.0.1') AS ip4, toIPv6('2001:db8::1') AS ip6,
                [1, NULL, 3]::Array(Nullable(UInt8)) AS arr,
                tuple(1, 'x')::Tuple(a UInt8, b String) AS tup,
                map('k', [1.5]) AS m,
                toLowCardinality('lc') AS lc,
                NULL::Nullable(String) AS n,
                true AS b,
                (1.0, 2.0)::Point AS pt,
                toIntervalSecond(30) AS iv,
                [] AS empty",
        ))
        .await
        .unwrap();
    let cols: Vec<_> = rows.columns().iter().map(|c| c.name.clone()).collect();
    let row = rows.collect().await.unwrap().remove(0);
    let get = |n: &str| row[cols.iter().position(|c| c == n).unwrap()].clone();
    assert_eq!(get("i8"), Value::Int(-1));
    assert_eq!(get("u64"), Value::UInt(u64::MAX));
    assert_eq!(get("i128"), Value::Int128(i128::MIN));
    assert_eq!(
        get("u256"),
        Value::BigInt(
            "115792089237316195423570985008687907853269984665640564039457584007913129639935".into()
        )
    );
    assert_eq!(get("i256"), Value::BigInt("-5".into()));
    assert_eq!(get("f32"), Value::Float32(1.5));
    assert_eq!(get("f64"), Value::Float64(2.25));
    assert_eq!(get("bf"), Value::Float32(1.5));
    assert_eq!(get("d64"), Value::Decimal("-12.30".into()));
    assert_eq!(
        get("d256"),
        Value::Decimal("1.000000000000000000001".into())
    );
    assert_eq!(get("s"), Value::from("héllo"));
    assert_eq!(get("fs"), Value::String(b"ab\0\0".to_vec()));
    assert_eq!(
        get("u"),
        Value::Uuid("61f0c404-5cb3-11e7-907b-a6006ad3dba0".parse().unwrap())
    );
    assert_eq!(get("d").display_text(), "2024-02-29");
    assert_eq!(get("d32").display_text(), "1900-01-01");
    assert_eq!(get("dt").display_text(), "2024-01-02 03:04:05");
    assert_eq!(get("dt64").display_text(), "2024-01-01 18:04:05.123456");
    assert!(matches!(get("dt64"), Value::DateTime64 { tz: Some(tz), .. } if &*tz == "Asia/Tokyo"));
    assert_eq!(get("e"), Value::Enum("b".into()));
    assert_eq!(get("ip4").display_text(), "10.0.0.1");
    assert_eq!(get("ip6").display_text(), "2001:db8::1");
    assert_eq!(
        get("arr"),
        Value::Array(vec![Value::UInt(1), Value::Null, Value::UInt(3)])
    );
    assert_eq!(
        get("tup"),
        Value::Tuple(vec![Value::UInt(1), Value::from("x")])
    );
    assert_eq!(
        get("m"),
        Value::Map(vec![(
            Value::from("k"),
            Value::Array(vec![Value::Float64(1.5)])
        )])
    );
    assert_eq!(get("lc"), Value::from("lc"));
    assert_eq!(get("n"), Value::Null);
    assert_eq!(get("b"), Value::Bool(true));
    assert_eq!(
        get("pt"),
        Value::Tuple(vec![Value::Float64(1.0), Value::Float64(2.0)])
    );
    assert_eq!(get("iv"), Value::Int(30));
    assert_eq!(get("empty"), Value::Array(vec![]));
}

#[tokio::test]
async fn binds_parameters() {
    let Some(c) = client() else { return };
    let ts = Value::timestamp_micros(1_700_000_000_123_456);
    let rows = c
        .query(
            Request::new(
                "SELECT {s:String} AS s, {t:DateTime64(6, 'UTC')} AS t, {a:Array(String)} AS a,
                        {m:Map(String, Int64)} AS m, {n:Nullable(Int64)} AS n, {u:UUID} AS u",
            )
            .param("s", &Value::from("tab\there 'quoted' \\ back\nslash"))
            .param("t", &ts)
            .param("a", &Value::from(vec!["x'y", "z"]))
            .param("m", &Value::Map(vec![(Value::from("k"), Value::Int(-2))]))
            .param("n", &Value::Null)
            .param(
                "u",
                &Value::Uuid("61f0c404-5cb3-11e7-907b-a6006ad3dba0".parse().unwrap()),
            ),
        )
        .await
        .unwrap();
    let row = rows.collect().await.unwrap().remove(0);
    assert_eq!(row[0], Value::from("tab\there 'quoted' \\ back\nslash"));
    assert_eq!(row[1], ts);
    assert_eq!(row[2], Value::from(vec!["x'y", "z"]));
    assert_eq!(row[3], Value::Map(vec![(Value::from("k"), Value::Int(-2))]));
    assert_eq!(row[4], Value::Null);
}

#[tokio::test]
async fn inserts_and_reads_back() {
    let Some(c) = client() else { return };
    let db = fresh_db(&c, "insert").await;
    c.exec(
        Request::new(
            "CREATE TABLE events (id UInt64, name String, at DateTime64(3, 'UTC'),
                                  tags Array(String), score Nullable(Float64),
                                  amount Decimal(18, 2), meta Map(String, String),
                                  dflt String DEFAULT 'dflt')
             ENGINE = MergeTree ORDER BY id",
        )
        .database(&db),
    )
    .await
    .unwrap();
    let cols: Vec<String> = ["id", "name", "at", "tags", "score", "amount", "meta"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let rows = vec![
        vec![
            Value::UInt(1),
            Value::from("a \"quoted\" name"),
            Value::timestamp_micros(1_700_000_000_123_000),
            Value::from(vec!["x", "y"]),
            Value::Null,
            Value::Decimal("12.34".into()),
            Value::Map(vec![(Value::from("k"), Value::from("v"))]),
        ],
        vec![
            Value::UInt(u64::MAX),
            Value::from("b"),
            Value::timestamp_micros(0),
            Value::Array(vec![]),
            Value::Float64(0.5),
            Value::Decimal("-0.01".into()),
            Value::Map(vec![]),
        ],
    ];
    let summary = c
        .insert(
            Request::default().database(&db),
            "events",
            &cols,
            &rows
                .into_iter()
                .map(|r| r.into_iter().map(Some).collect())
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    assert_eq!(summary.written_rows, 2);

    let got = c
        .query(Request::new("SELECT * FROM events ORDER BY id").database(&db))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0][1], Value::from("a \"quoted\" name"));
    assert_eq!(got[0][2].display_text(), "2023-11-14 22:13:20.123");
    assert_eq!(got[0][4], Value::Null);
    assert_eq!(got[0][5], Value::Decimal("12.34".into()));
    assert_eq!(got[0][7], Value::from("dflt"));
    assert_eq!(got[1][0], Value::UInt(u64::MAX));
    assert_eq!(got[1][5], Value::Decimal("-0.01".into()));

    // A qualified name, and the quoting of odd identifiers.
    c.exec(Request::new("CREATE TABLE `we.ird``name` (x UInt8) ENGINE = Memory").database(&db))
        .await
        .unwrap();
    c.insert(
        Request::default(),
        &format!("{db}.we.ird`name"),
        &["x".to_string()],
        &[vec![Some(Value::UInt(7))]],
    )
    .await
    .unwrap();
    c.exec(Request::new(format!("DROP DATABASE {db} SYNC")))
        .await
        .unwrap();
}

#[tokio::test]
async fn server_errors() {
    let Some(c) = client() else { return };
    let err = c
        .query(Request::new("SELECT * FROM encore_no_such_table"))
        .await
        .unwrap_err();
    match err {
        Error::Server {
            code,
            name,
            message,
        } => {
            assert_eq!(code, 60);
            assert_eq!(name, "UNKNOWN_TABLE");
            assert!(message.starts_with("Code: 60."), "{message}");
        }
        other => panic!("{other:?}"),
    }

    // An exception after rows were streamed. The server may also fail it
    // before its response starts, with what it had as the body.
    let rows = c
        .query(
            Request::new(
                "SELECT number, throwIf(number = 300000) FROM system.numbers LIMIT 600000",
            )
            .setting("max_block_size", "1000")
            // Stream from the start, so the exception comes after rows.
            .setting("http_response_buffer_size", "1"),
        )
        .await;
    let err = match rows {
        Err(e) => e,
        Ok(mut rows) => loop {
            match rows.next().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("no error"),
                Err(e) => break e,
            }
        },
    };
    assert!(err.to_string().starts_with("Code: 395."), "{err}");
    assert_eq!(err.code(), Some(395), "{err:?}");

    // A refused user.
    let err = c
        .exec(Request::new("SELECT 1").credentials(Credentials {
            user: "encore_nobody".into(),
            password: "x".into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(516), "{err:?}");
}

#[tokio::test]
async fn statements_without_rows() {
    let Some(c) = client() else { return };
    let mut rows = c.query(Request::new("SELECT 1 WHERE 0")).await.unwrap();
    assert_eq!(rows.columns().len(), 1);
    assert!(rows.next().await.unwrap().is_none());
    // A statement with no result set through query.
    let db = fresh_db(&c, "noresult").await;
    let mut rows = c
        .query(Request::new("CREATE TABLE t (x UInt8) ENGINE = Memory").database(&db))
        .await
        .unwrap();
    assert!(rows.columns().is_empty());
    assert!(rows.next().await.unwrap().is_none());
    c.exec(Request::new(format!("DROP DATABASE {db} SYNC")))
        .await
        .unwrap();
}

/// A key a row leaves out gets the column's default, Nullable and enum
/// columns too; named tuples, times and pre-1970 timestamps go in as written.
#[tokio::test]
async fn omitted_keys_times_and_tuples() {
    let Some(c) = client() else { return };
    let db = fresh_db(&c, "omitted").await;
    c.exec(
        Request::new(
            "CREATE TABLE t (id UInt8, note Nullable(String) DEFAULT 'none',
                             kind Enum8('a' = 1, 'b' = 2) DEFAULT 'b',
                             pair Tuple(x UInt8, y String), dur Time64(3),
                             at DateTime64(3))
             ENGINE = MergeTree ORDER BY id",
        )
        .database(&db),
    )
    .await
    .unwrap();
    let cols: Vec<String> = ["id", "note", "kind", "pair", "dur", "at"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let pair = Value::Tuple(vec![Value::UInt(1), Value::from("p")]);
    let dur = Value::Time64 {
        ticks: -3_601_500,
        precision: 3,
    };
    let at = Value::timestamp_micros(-1_500_000);
    let rows = vec![
        vec![
            Some(Value::UInt(1)),
            None,
            None,
            Some(pair.clone()),
            Some(dur.clone()),
            Some(at.clone()),
        ],
        vec![
            Some(Value::UInt(2)),
            Some(Value::Null),
            Some(Value::Enum("a".into())),
            Some(pair.clone()),
            Some(dur.clone()),
            Some(at.clone()),
        ],
    ];
    c.insert(Request::default().database(&db), "t", &cols, &rows)
        .await
        .unwrap();
    let got = c
        .query(
            Request::new(
                "SELECT note, kind, pair, dur, toUnixTimestamp64Milli(at) FROM t ORDER BY id",
            )
            .database(&db),
        )
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(got[0][0], Value::from("none"));
    assert_eq!(got[0][1], Value::Enum("b".into()));
    assert_eq!(got[1][0], Value::Null);
    assert_eq!(got[1][1], Value::Enum("a".into()));
    assert_eq!(got[0][2], pair);
    assert_eq!(got[0][3], dur);
    assert_eq!(got[0][4], Value::Int(-1500));

    // The same values as parameters.
    let row = c
        .query(
            Request::new(
                "SELECT {d:Time64(3)}, toUnixTimestamp64Micro({t:DateTime64(6)}), {s:Time}",
            )
            .param("d", &dur)
            .param("t", &at)
            .param("s", &Value::Time(3601)),
        )
        .await
        .unwrap()
        .collect()
        .await
        .unwrap()
        .remove(0);
    assert_eq!(row[0], dur);
    assert_eq!(row[1], Value::Int(-1_500_000));
    assert_eq!(row[2], Value::Time(3601));
    c.exec(Request::new(format!("DROP DATABASE {db} SYNC")))
        .await
        .unwrap();
}
