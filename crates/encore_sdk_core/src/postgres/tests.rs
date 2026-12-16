//! `postgres` behaviour that only a real PostgreSQL server can exercise: how
//! transactions are traced, and how column values decode off the wire.
//!
//! The tracing tests assert that a transaction produces one
//! `encore.db.transaction` span with its queries nested underneath and no
//! spans for the BEGIN/COMMIT/ROLLBACK control statements. The value tests cover array
//! decoding, which needs genuine server-encoded array payloads to be meaningful.
//!
//! They need a PostgreSQL server and are `#[ignore]`d so a plain `cargo test`
//! stays hermetic (all but one, which needs a server *not* to be there). Run them with a server reachable at `ENCORE_TEST_PG`
//! (defaulting to a local trust-auth cluster):
//!
//! ```sh
//! cargo test -p encore-sdk-core --lib postgres::tests -- --ignored --test-threads=1
//! ```

use encore_telemetry::otlp::trace::v1::{Span, status::StatusCode};
use opentelemetry::Context;
use opentelemetry::trace::{FutureExt as _, SpanContext, TraceContextExt as _, Tracer as _};

use super::manager::PoolConfig;
use super::{Access, Database, Pool, ReadOnlyPoolConfig};
use crate::api::PValue;
use crate::names::EncoreName;
use crate::telemetry::semconv::attr;
use crate::telemetry::testing::{bool_attr, find_span, parent_id, span_id, str_attr};
use crate::telemetry::{self, CollectingExporter};

/// A `Database` pointing at whatever server the test run provides.
struct TestDatabase {
    name: EncoreName,
    config: tokio_postgres::Config,
    tls: postgres_rustls::MakeTlsConnector,
    retry_connects: bool,
    max_conns: u32,
    read_only_pool: Option<ReadOnlyPoolConfig>,
    session_role: Option<std::sync::Arc<str>>,
}

impl TestDatabase {
    fn from_env() -> Self {
        let uri = std::env::var("ENCORE_TEST_PG")
            .unwrap_or_else(|_| "postgresql://postgres@127.0.0.1:5432/postgres".to_string());
        Self::at(&uri)
    }

    fn at(uri: &str) -> Self {
        let config: tokio_postgres::Config =
            uri.parse().expect("ENCORE_TEST_PG is not a valid URI");
        let tls = encore_sqlproxy::tls::client_config(&encore_sqlproxy::Tls {
            server_ca: None,
            verify_hostname: false,
            verify_ca: false,
            required: false,
            client_identity: None,
        })
        .expect("build tls connector");
        let tls = postgres_rustls::MakeTlsConnector::new(std::sync::Arc::new(tls));
        Self {
            name: EncoreName::from("test"),
            config,
            tls,
            retry_connects: true,
            max_conns: 2,
            read_only_pool: None,
            session_role: None,
        }
    }
}

impl Database for TestDatabase {
    fn name(&self) -> &EncoreName {
        &self.name
    }
    fn pool_config(&self) -> anyhow::Result<PoolConfig> {
        Ok(PoolConfig {
            min_conns: 0,
            max_conns: self.max_conns,
            retry_connects: self.retry_connects,
            session_role: self.session_role.clone(),
        })
    }
    fn config(&self) -> anyhow::Result<&tokio_postgres::Config> {
        Ok(&self.config)
    }
    fn tls(&self) -> anyhow::Result<&postgres_rustls::MakeTlsConnector> {
        Ok(&self.tls)
    }
    fn read_only_pool(&self) -> Option<&ReadOnlyPoolConfig> {
        self.read_only_pool.as_ref()
    }
    fn pool(&self) -> anyhow::Result<Pool> {
        anyhow::bail!("unused by these tests")
    }
    fn proxy_conn_string(&self, _: Access) -> String {
        String::new()
    }
}

/// A pool that doesn't retry its connects, as when running locally, gives up on
/// the first refusal rather than at the end of the pool's timeout.
#[tokio::test]
async fn a_pool_that_does_not_retry_connects_fails_at_once() {
    // A port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    let db = TestDatabase {
        retry_connects: false,
        ..TestDatabase::at(&format!("postgresql://postgres@127.0.0.1:{port}/postgres"))
    };
    let pool = Pool::new(&db, telemetry::Pipeline::noop()).expect("pool");
    let began = std::time::Instant::now();
    let err = query_one(&pool, "SELECT 1 AS v")
        .await
        .expect_err("nothing to connect to");
    // The connect's own error, not the pool's timeout.
    assert!(err.contains("error connecting to server"), "{err}");
    assert!(
        began.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        began.elapsed()
    );
}

/// A query that gets no connection runs no operation: it has a span, but no
/// duration.
#[tokio::test]
async fn a_query_without_a_connection_records_no_duration() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    let db = TestDatabase {
        retry_connects: false,
        ..TestDatabase::at(&format!("postgresql://postgres@127.0.0.1:{port}/postgres"))
    };
    let (pipeline, exporter) = telemetry::Pipeline::for_test();
    let meters = telemetry::MeterProvider::new();
    let pool = Pool::new(
        &db,
        super::client::Instruments::new(&pipeline, Some(&meters)),
    )
    .expect("pool");
    assert!(pool.query_raw("SELECT 1", Vec::<i32>::new()).await.is_err());
    // The query's, and its attempt to connect.
    assert_eq!(exporter.spans().len(), 2);
    assert!(telemetry::testing::collect(&meters).is_empty());
}

/// A query that waits for a connection to be made has a span of the connect
/// under its own.
#[tokio::test]
async fn a_query_waiting_for_a_new_connection_records_the_connect() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    let db = TestDatabase {
        retry_connects: false,
        ..TestDatabase::at(&format!("postgresql://postgres@127.0.0.1:{port}/postgres"))
    };
    let (pipeline, exporter) = telemetry::Pipeline::for_test();
    let pool = Pool::new(&db, pipeline).expect("pool");
    assert!(pool.query_raw("SELECT 1", Vec::<i32>::new()).await.is_err());
    let spans = exporter.spans();
    let connect = spans
        .iter()
        .find(|s| s.name == "connect test")
        .unwrap_or_else(|| panic!("{spans:#?}"));
    let query = spans.iter().find(|s| s.name != "connect test").unwrap();
    assert_eq!(connect.parent_span_id, query.span_id);
    assert_eq!(status(connect), 2, "failed");
}

/// Runs `sql` and returns the single column `v` of its single row.
async fn query_one(pool: &Pool, sql: &str) -> Result<super::RowValue, String> {
    let mut cur = pool
        .query_raw(sql, Vec::<i32>::new())
        .await
        .map_err(|e| e.to_string())?;
    let row = cur
        .next()
        .await
        .expect("a row")
        .map_err(|e| e.to_string())?;
    let mut vals = row.values().map_err(|e| e.to_string())?;
    Ok(vals.remove("v").expect("column v"))
}

/// Array columns must decode element-wise, so an element keeps the same
/// representation the scalar column type would have.
///
/// Before this was fixed, `RowValue::accepts` admitted an array whose element
/// type it handled but `from_sql` deferred arrays to `PValue` — which has no
/// decoding for `bytea`/`uuid` (they have no JSON form). So `bytea[]` and
/// `uuid[]` were accepted and then failed to decode, and `cidr[]`/`inet[]`
/// silently came back as arrays of strings.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn arrays_decode_element_wise() {
    use super::RowValue;

    let tracer = telemetry::Pipeline::noop();
    let db = TestDatabase::from_env();
    let pool = Pool::new(&db, tracer).expect("build pool");

    let v = query_one(
        &pool,
        r"SELECT ARRAY['\x0102'::bytea, '\x0304'::bytea] AS v",
    )
    .await
    .expect("bytea[] must decode");
    match v {
        RowValue::Array(vals) => {
            assert_eq!(vals.len(), 2);
            assert!(
                matches!(&vals[0], RowValue::Bytes(b) if b == &vec![1, 2]),
                "bytea[] element should be Bytes, got {:?}",
                vals[0]
            );
            assert!(matches!(&vals[1], RowValue::Bytes(b) if b == &vec![3, 4]));
        }
        other => panic!("expected RowValue::Array, got {other:?}"),
    }

    let v = query_one(
        &pool,
        "SELECT ARRAY['00000000-0000-0000-0000-000000000000'::uuid] AS v",
    )
    .await
    .expect("uuid[] must decode");
    match v {
        RowValue::Array(vals) => {
            assert!(
                matches!(&vals[0], RowValue::Uuid(u) if u.is_nil()),
                "uuid[] element should be Uuid, got {:?}",
                vals[0]
            );
        }
        other => panic!("expected RowValue::Array, got {other:?}"),
    }

    // cidr[]/inet[] used to come back as PVal(Array([String])) — the scalar
    // column yields Cidr/Inet, so the array must too.
    let v = query_one(&pool, "SELECT ARRAY['192.168.0.0/16'::cidr] AS v")
        .await
        .expect("cidr[] must decode");
    match v {
        RowValue::Array(vals) => assert!(
            matches!(&vals[0], RowValue::Cidr(_)),
            "cidr[] element should be Cidr, got {:?}",
            vals[0]
        ),
        other => panic!("expected RowValue::Array, got {other:?}"),
    }

    let v = query_one(&pool, "SELECT ARRAY['192.168.1.1'::inet] AS v")
        .await
        .expect("inet[] must decode");
    match v {
        RowValue::Array(vals) => assert!(
            matches!(&vals[0], RowValue::Inet(_)),
            "inet[] element should be Inet, got {:?}",
            vals[0]
        ),
        other => panic!("expected RowValue::Array, got {other:?}"),
    }

    // Scalars are unchanged.
    assert!(matches!(
        query_one(&pool, r"SELECT '\x0102'::bytea AS v")
            .await
            .unwrap(),
        RowValue::Bytes(_)
    ));

    // So are arrays of JSON-shaped types, other than being wrapped in
    // RowValue::Array rather than PValue::Array. Both render the same downstream.
    match query_one(&pool, "SELECT ARRAY[1,2,3] AS v").await.unwrap() {
        RowValue::Array(vals) => {
            assert_eq!(vals.len(), 3);
            assert!(matches!(&vals[0], RowValue::PVal(PValue::Number(_))));
        }
        other => panic!("expected RowValue::Array, got {other:?}"),
    }
}

/// `bytea[]` must survive a round trip as a bound parameter, which is what a
/// caller storing a list of hashes actually does.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn bytea_array_round_trips_as_a_parameter() {
    use super::RowValue;

    let tracer = telemetry::Pipeline::noop();
    let db = TestDatabase::from_env();
    let pool = Pool::new(&db, tracer).expect("build pool");

    let param = RowValue::Array(vec![
        RowValue::Bytes(vec![0xde, 0xad]),
        RowValue::Bytes(vec![0xbe, 0xef]),
    ]);
    let mut cur = pool
        .query_raw("SELECT $1::bytea[] AS v", vec![param])
        .await
        .expect("bind bytea[]");
    let row = cur.next().await.expect("a row").expect("row ok");
    let mut vals = row.values().expect("decode");

    match vals.remove("v").expect("column v") {
        RowValue::Array(out) => {
            assert!(matches!(&out[0], RowValue::Bytes(b) if b == &vec![0xde, 0xad]));
            assert!(matches!(&out[1], RowValue::Bytes(b) if b == &vec![0xbe, 0xef]));
        }
        other => panic!("expected RowValue::Array, got {other:?}"),
    }
}

/// The columns of the single row `sql` returns with `params`, run in `tx`.
async fn row_of(
    tx: &super::Transaction,
    sql: &str,
    params: Vec<super::RowValue>,
) -> std::collections::HashMap<String, super::RowValue> {
    let mut cur = tx.query_raw(sql, params).await.expect(sql);
    let row = cur.next().await.expect("a row").expect("row ok");
    let vals = row.values().expect("decode");
    assert!(cur.next().await.is_none(), "one row");
    vals
}

/// Runs `sql` in `tx`, discarding its rows.
async fn exec(tx: &super::Transaction, sql: &str) {
    let mut cur = tx.query_raw(sql, Vec::<i32>::new()).await.expect(sql);
    while let Some(row) = cur.next().await {
        row.expect(sql);
    }
}

fn text(value: &super::RowValue) -> &str {
    match value {
        super::RowValue::PVal(PValue::String(s)) => s,
        other => panic!("expected a string, got {other:?}"),
    }
}

/// Columns of types the core has no decoding of come back as the server's
/// text for them, arrays of them as arrays of such strings, and a string
/// bound to a parameter of one goes as text for the server to parse. The
/// citext extension and the domains are made in a transaction that is rolled
/// back, so the database is left as it was.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn types_the_core_does_not_decode_travel_as_text() {
    use super::RowValue;

    let pool = Pool::new(&TestDatabase::from_env(), telemetry::Pipeline::noop()).expect("pool");
    let tx = pool.begin().await.expect("begin");
    exec(&tx, "CREATE EXTENSION IF NOT EXISTS citext").await;
    exec(&tx, "CREATE DOMAIN encore_test_money AS money").await;
    exec(&tx, "CREATE DOMAIN encore_test_big AS int8").await;
    exec(&tx, "SET LOCAL lc_monetary = 'C'").await;

    let s = |v: &str| RowValue::PVal(PValue::String(v.to_string()));
    let vals = row_of(
        &tx,
        "SELECT $1::money AS money, $2::timetz AS timetz, $3::int4range AS range, \
         $4::bit(3) AS bit, $5::xml AS xml, $6::tsvector AS tsv, $7::citext AS citext, \
         $7::citext = 'mixed' AS citext_eq, $8::char(4) AS bpchar, \
         $9::encore_test_money AS domain_money, $10::int4range[] AS ranges, \
         NULL::money AS null_money, 'pg_class'::regclass AS reg, $11::citext[] AS citexts, \
         $12::bpchar[] AS bpchars, ARRAY[5::encore_test_big] AS bigs, 1 AS known",
        vec![
            s("1.50"),
            s("04:05:06+02"),
            s("[1,5)"),
            s("101"),
            s("<a>b</a>"),
            s("a fat cat"),
            s("MiXeD"),
            s("ab"),
            s("2.25"),
            RowValue::PVal(PValue::Array(vec![
                PValue::String("[1,2)".into()),
                PValue::Null,
                PValue::String("empty".into()),
            ])),
            RowValue::PVal(PValue::Array(vec![PValue::String("A".into())])),
            RowValue::PVal(PValue::Array(vec![PValue::String("x".into())])),
        ],
    )
    .await;
    assert_eq!(text(&vals["money"]), "$1.50");
    assert_eq!(text(&vals["timetz"]), "04:05:06+02");
    assert_eq!(text(&vals["range"]), "[1,5)");
    assert_eq!(text(&vals["bit"]), "101");
    assert_eq!(text(&vals["xml"]), "<a>b</a>");
    assert_eq!(text(&vals["tsv"]), "'a' 'cat' 'fat'");
    assert_eq!(text(&vals["citext"]), "MiXeD");
    assert!(matches!(
        vals["citext_eq"],
        RowValue::PVal(PValue::Bool(true))
    ));
    assert_eq!(text(&vals["bpchar"]), "ab  ");
    assert_eq!(text(&vals["domain_money"]), "$2.25");
    assert_eq!(text(&vals["reg"]), "pg_class");
    assert!(matches!(vals["null_money"], RowValue::PVal(PValue::Null)));
    let RowValue::Array(ranges) = &vals["ranges"] else {
        panic!("{:?}", vals["ranges"]);
    };
    assert_eq!(text(&ranges[0]), "[1,2)");
    assert!(matches!(ranges[1], RowValue::PVal(PValue::Null)));
    assert_eq!(text(&ranges[2]), "empty");
    assert!(matches!(&vals["citexts"], RowValue::Array(a) if text(&a[0]) == "A"));
    assert!(matches!(&vals["bpchars"], RowValue::Array(a) if text(&a[0]) == "x"));
    assert!(
        matches!(&vals["bigs"], RowValue::Array(a) if matches!(&a[0], RowValue::PVal(PValue::Number(n)) if n.as_i64() == Some(5))),
        "{:?}",
        vals["bigs"]
    );
    assert!(matches!(&vals["known"], RowValue::PVal(PValue::Number(_))));

    // A value that isn't a string is refused for such a type, saying why.
    let err = match tx
        .query_raw(
            "SELECT $1::money AS v",
            vec![RowValue::PVal(PValue::Number(5.into()))],
        )
        .await
    {
        Ok(_) => panic!("a number bound to money"),
        Err(err) => err.to_string(),
    };
    assert!(err.contains("as a string"), "{err}");

    tx.rollback().await.expect("rollback");
}

/// `interval` is a typed value both ways, its months, days and microseconds
/// apart; a string bound to one is parsed by the server, in any of its forms.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn intervals_round_trip() {
    use super::RowValue;

    let pool = Pool::new(&TestDatabase::from_env(), telemetry::Pipeline::noop()).expect("pool");
    let tx = pool.begin().await.expect("begin");
    let hour = 3_600_000_000i64;
    let vals = row_of(
        &tx,
        "SELECT '1 year 2 mons 3 days 04:05:06.5'::interval AS lit, $1::interval AS iso, \
         $2::interval AS pg, $3::interval AS exact, $3::interval::text AS exact_text, \
         $4::interval[] AS arr, $5::interval[] AS strs, NULL::interval AS nothing",
        vec![
            RowValue::PVal(PValue::String("P1Y2M3DT4H".into())),
            RowValue::PVal(PValue::String("-1 days +02:00:00".into())),
            RowValue::Interval {
                months: -1,
                days: 40,
                micros: -hour,
            },
            RowValue::Array(vec![
                RowValue::Interval {
                    months: 0,
                    days: 1,
                    micros: 0,
                },
                RowValue::PVal(PValue::Null),
            ]),
            RowValue::PVal(PValue::Array(vec![PValue::String("2 hours".into())])),
        ],
    )
    .await;
    let interval = |v: &RowValue| match v {
        RowValue::Interval {
            months,
            days,
            micros,
        } => (*months, *days, *micros),
        other => panic!("expected an interval, got {other:?}"),
    };
    assert_eq!(
        interval(&vals["lit"]),
        (14, 3, 4 * hour + 5 * 60_000_000 + 6_500_000)
    );
    assert_eq!(interval(&vals["iso"]), (14, 3, 4 * hour));
    assert_eq!(interval(&vals["pg"]), (0, -1, 2 * hour));
    assert_eq!(interval(&vals["exact"]), (-1, 40, -hour));
    assert_eq!(text(&vals["exact_text"]), "-1 mons +40 days -01:00:00");
    let RowValue::Array(arr) = &vals["arr"] else {
        panic!("{:?}", vals["arr"]);
    };
    assert_eq!(interval(&arr[0]), (0, 1, 0));
    assert!(matches!(arr[1], RowValue::PVal(PValue::Null)));
    assert!(matches!(&vals["strs"], RowValue::Array(a) if interval(&a[0]) == (0, 0, 2 * hour)));
    assert!(matches!(vals["nothing"], RowValue::PVal(PValue::Null)));
    tx.rollback().await.expect("rollback");
}

/// `int8` keeps every value exactly, at both ends of its range.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn int8_keeps_its_edge_values() {
    use super::RowValue;

    let pool = Pool::new(&TestDatabase::from_env(), telemetry::Pipeline::noop()).expect("pool");
    let tx = pool.begin().await.expect("begin");
    let vals = row_of(
        &tx,
        "SELECT $1::int8 AS max, $2::int8 AS min, $3::int8[] AS arr",
        vec![
            RowValue::PVal(PValue::Number(i64::MAX.into())),
            RowValue::PVal(PValue::Number(i64::MIN.into())),
            RowValue::PVal(PValue::Array(vec![PValue::Number(
                (9_007_199_254_740_993i64).into(),
            )])),
        ],
    )
    .await;
    let int = |v: &RowValue| match v {
        RowValue::PVal(PValue::Number(n)) => n.as_i64().unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(int(&vals["max"]), i64::MAX);
    assert_eq!(int(&vals["min"]), i64::MIN);
    assert!(matches!(&vals["arr"], RowValue::Array(a) if int(&a[0]) == 9_007_199_254_740_993));
    tx.rollback().await.expect("rollback");
}

/// A request to hang the transaction off, as an endpoint would.
fn request(telemetry: &telemetry::Pipeline) -> SpanContext {
    telemetry
        .tracer()
        .start_with_context("req", &Context::new())
        .into_start()
        .ctx
}

fn parent(req: &SpanContext) -> Context {
    Context::new().with_remote_span_context(req.clone())
}

fn setup() -> (Pool, SpanContext, std::sync::Arc<CollectingExporter>) {
    let (telemetry, exporter) = telemetry::Pipeline::for_test();
    let req = request(&telemetry);
    let pool = Pool::new(&TestDatabase::from_env(), telemetry).expect("build pool");
    (pool, req, exporter)
}

fn status(span: &Span) -> i32 {
    span.status.as_ref().map_or(0, |s| s.code)
}

#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn committed_transaction_nests_its_queries_under_one_span() {
    let (pool, req, exporter) = setup();

    let tx = pool
        .begin()
        .with_context(parent(&req))
        .await
        .expect("begin");
    let mut cur = tx
        .query_raw("SELECT 1", Vec::<i32>::new())
        .await
        .expect("query");
    while cur.next().await.is_some() {}
    drop(cur);
    tx.commit().await.expect("commit");

    let spans = exporter.spans();
    // transaction, its connect and query; nothing for BEGIN/COMMIT.
    assert_eq!(spans.len(), 3, "expected one span per real operation");

    let tx_span = find_span(&spans, "transaction test");
    assert_eq!(parent_id(tx_span), Some(req.span_id()));
    // A new pool's first connection is made for it.
    let connect = find_span(&spans, "connect test");
    assert_eq!(parent_id(connect), Some(span_id(tx_span)));
    assert_eq!(
        str_attr(tx_span, attr::ENCORE_DB_TRANSACTION_COMPLETION),
        Some("commit")
    );

    let query = find_span(&spans, "SELECT");
    assert_eq!(parent_id(query), Some(span_id(tx_span)));
    assert_eq!(str_attr(query, attr::DB_QUERY_TEXT), Some("SELECT ?"));
}

#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn explicit_rollback_ends_the_span_as_a_rollback() {
    let (pool, req, exporter) = setup();

    let tx = pool
        .begin()
        .with_context(parent(&req))
        .await
        .expect("begin");
    tx.rollback().await.expect("rollback");

    let spans = exporter.spans();
    let tx_span = find_span(&spans, "transaction test");
    assert_eq!(
        str_attr(tx_span, attr::ENCORE_DB_TRANSACTION_COMPLETION),
        Some("rollback")
    );
    assert_eq!(
        bool_attr(tx_span, attr::ENCORE_DB_TRANSACTION_IMPLICIT_ROLLBACK),
        None
    );
}

#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn dropping_a_transaction_ends_its_span_without_erroring() {
    let (pool, req, exporter) = setup();

    drop(
        pool.begin()
            .with_context(parent(&req))
            .await
            .expect("begin"),
    );

    let spans = exporter.spans();
    let tx_span = find_span(&spans, "transaction test");

    // Abandoning a transaction is ordinary control flow, not an error; an
    // attribute distinguishes it.
    assert_ne!(status(tx_span), StatusCode::Error as i32);
    assert_eq!(
        bool_attr(tx_span, attr::ENCORE_DB_TRANSACTION_IMPLICIT_ROLLBACK),
        Some(true)
    );
}

#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn failed_pool_query_records_the_sqlstate() {
    let (pool, req, exporter) = setup();

    let res = pool
        .query_raw("SELECT * FROM missing_table", Vec::<i32>::new())
        .with_context(parent(&req))
        .await;
    assert!(res.is_err());

    let spans = exporter.spans();
    let query = find_span(&spans, "SELECT missing_table");
    assert_eq!(parent_id(query), Some(req.span_id()));
    assert_eq!(str_attr(query, attr::ERROR_TYPE), Some("42P01"));
    assert_eq!(
        str_attr(query, attr::DB_RESPONSE_STATUS_CODE),
        Some("42P01")
    );
    assert_eq!(status(query), StatusCode::Error as i32);
}

#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_connection_outlives_the_transactions_begun_on_it() {
    let (pool, req, exporter) = setup();
    let conn = pool.acquire().await.expect("acquire");

    // The statement that begins the transaction carries its options.
    let tx = conn
        .begin_with("START TRANSACTION READ ONLY")
        .with_context(parent(&req))
        .await
        .expect("begin");
    assert!(
        tx.client()
            .batch_execute("CREATE TEMP TABLE encore_test_ro (id int)")
            .await
            .is_err(),
        "a read-only transaction must reject writes"
    );
    tx.rollback().await.expect("rollback");

    // Abandoning one rolls it back; the connection stays usable either way.
    drop(
        conn.begin()
            .with_context(parent(&req))
            .await
            .expect("begin"),
    );

    // A caller running its own statement traces it with a query span.
    let client = conn.client().await.expect("client");
    let span = {
        let _in_request = parent(&req).attach();
        conn.query_span("SELECT 2")
    };
    let row = client.query_one("SELECT 2", &[]).await.expect("query");
    span.end(None::<&super::Error>);
    assert_eq!(row.get::<_, i32>(0), 2);
    drop(client);

    assert!(!conn.is_closed());
    conn.close().await;
    assert!(conn.is_closed());
    assert!(matches!(conn.client().await, Err(super::Error::Closed)));
    assert!(matches!(
        conn.begin().with_context(parent(&req)).await,
        Err(super::Error::Closed)
    ));

    let spans = exporter.spans();
    let transactions = spans
        .iter()
        .filter(|s| s.name.starts_with("transaction "))
        .count();
    // Three: the failed `begin` on the closed connection has a span too.
    assert_eq!(transactions, 3);
    let query = find_span(&spans, "SELECT");
    assert_eq!(parent_id(query), Some(req.span_id()));
    assert_eq!(str_attr(query, attr::DB_QUERY_TEXT), Some("SELECT ?"));
}

/// An application may retain both a pool and checked-out connections across
/// cleanup; neither may keep a live Postgres session afterwards.
#[tokio::test]
#[ignore = "requires PostgreSQL (ENCORE_TEST_PG)"]
async fn shutdown_closes_checked_out_sessions_and_in_flight_queries() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase::from_env();
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let client = pool.client().await.unwrap();
    let query = client.simple_query("SELECT pg_sleep(60)");
    tokio::pin!(query);
    assert!(futures::poll!(&mut query).is_pending());
    lifecycle.shutdown().await;
    assert!(client.is_closed());
    assert!(query.await.is_err());
    assert!(matches!(pool.client().await, Err(super::Error::Closed)));
    assert!(Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle).is_err());
}

/// Whether `result` is the error of a write a read-only session refused.
fn refused_as_read_only<T>(result: Result<T, tokio_postgres::Error>) -> bool {
    result.is_err_and(|err| {
        err.code() == Some(&tokio_postgres::error::SqlState::READ_ONLY_SQL_TRANSACTION)
    })
}

const WRITE: &str = "CREATE TEMP TABLE IF NOT EXISTS encore_test_read_only (id int)";

/// Without a read-only pool, every access shares the database's one: a read
/// handle's connection is made read-only, and a write handle's read-write
/// again, each a round trip only when the mode changes. Transactions begun
/// on a read handle are read-only, even when they ask otherwise.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn read_handles_switch_the_pools_connections_to_read_only_and_back() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        // One connection, so every handle gets the same one.
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let switches = || {
        pool.mode_switches
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let pid = |pool: Pool| async move {
        let row = pool.client().await.unwrap();
        let row = row.query_one("SELECT pg_backend_pid()", &[]).await.unwrap();
        row.get::<_, i32>(0)
    };
    let write = |pool: Pool| async move {
        let client = pool.client().await.expect("client");
        client.batch_execute(WRITE).await
    };

    let first = pid(pool.with_access(Access::ReadWrite).unwrap()).await;
    write(pool.with_access(Access::ReadWrite).unwrap())
        .await
        .expect("a write handle wrote");
    assert_eq!(switches(), 0, "a new connection is read-write already");

    for access in [Access::Read, Access::ReadPrimary] {
        let reader = pool.with_access(access).unwrap();
        assert!(
            refused_as_read_only(write(reader.clone()).await),
            "{access:?} wrote"
        );
        assert!(
            refused_as_read_only(write(reader.clone()).await),
            "{access:?} wrote"
        );
    }
    assert_eq!(switches(), 1, "one switch to read-only, then none");

    let tx = pool
        .with_access(Access::Read)
        .unwrap()
        .begin_with("START TRANSACTION READ WRITE")
        .await
        .expect("begin");
    assert!(
        refused_as_read_only(tx.client().batch_execute(WRITE).await),
        "a read handle's transaction wrote"
    );
    tx.rollback().await.unwrap();
    // Its options asking for read-only too, the statement names READ ONLY
    // twice, which Postgres takes.
    let tx = pool
        .with_access(Access::Read)
        .unwrap()
        .begin_with_options(&super::TransactionOptions {
            read_only: Some(true),
            ..Default::default()
        })
        .await
        .expect("a read handle began a transaction asking to be read-only");
    assert!(
        refused_as_read_only(tx.client().batch_execute(WRITE).await),
        "a read handle's read-only transaction wrote"
    );
    tx.rollback().await.unwrap();

    write(pool.with_access(Access::ReadWrite).unwrap())
        .await
        .expect("a write handle wrote after a read handle used its connection");
    let tx = pool
        .with_access(Access::ReadWrite)
        .unwrap()
        .begin()
        .await
        .unwrap();
    tx.client()
        .batch_execute(WRITE)
        .await
        .expect("a write handle's transaction wrote");
    tx.rollback().await.unwrap();
    assert_eq!(switches(), 2, "one switch back to read-write, then none");

    assert_eq!(
        pid(pool.with_access(Access::Read).unwrap()).await,
        first,
        "every handle shares the one connection"
    );
    lifecycle.shutdown().await;
}

/// SQL that changes the session's access mode itself, on a handle of either
/// access, has the next checkout set the mode its handle needs again, rather
/// than trust the one the connection was left in.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn sql_that_changes_the_access_mode_has_the_next_checkout_set_it_again() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        // One connection, so every handle gets the same one.
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let writer = pool.with_access(Access::ReadWrite).unwrap();
    let reader = pool.with_access(Access::Read).unwrap();
    let write = |pool: Pool| async move {
        let client = pool.client().await.expect("client");
        client.batch_execute(WRITE).await
    };
    // What a caller running its own statements does.
    let run = |pool: Pool, statement: &'static str| async move {
        let client = pool.client().await.expect("client");
        client.will_run(statement);
        client.batch_execute(statement).await.expect(statement);
    };
    // What a statement the core runs does.
    let query = |pool: Pool, statement: &'static str| async move {
        let mut cursor = pool.query_raw(statement, Vec::<i32>::new()).await.unwrap();
        while let Some(row) = cursor.next().await {
            row.expect(statement);
        }
    };

    run(writer.clone(), "SET default_transaction_read_only = on").await;
    write(writer.clone())
        .await
        .expect("a write handle wrote after its SQL made the session read-only");

    run(reader.clone(), "SET default_transaction_read_only = off").await;
    assert!(
        refused_as_read_only(write(reader.clone()).await),
        "a read handle wrote after its SQL made the session read-write"
    );

    for statement in [
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
        "RESET ALL",
        "/* a comment first */ DISCARD ALL",
    ] {
        query(reader.clone(), statement).await;
        assert!(
            refused_as_read_only(write(reader.clone()).await),
            "a read handle wrote after {statement}"
        );
    }

    // A SET in a transaction outlasts it.
    let tx = reader.begin().await.unwrap();
    let mut cursor = tx
        .query_raw("SET default_transaction_read_only = off", Vec::<i32>::new())
        .await
        .unwrap();
    while let Some(row) = cursor.next().await {
        row.unwrap();
    }
    tx.commit().await.unwrap();
    assert!(
        refused_as_read_only(write(reader.clone()).await),
        "a read handle wrote after a transaction made the session read-write"
    );

    lifecycle.shutdown().await;
}

/// What one borrower sets on its session, on an acquired connection or in a
/// transaction, never reaches the next borrower of the connection: a tenant
/// id for row-level security set on one request is not another's.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_borrowers_session_settings_do_not_reach_the_next() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        // One connection, so every borrower gets the same one.
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let setting = |pool: Pool| async move {
        let client = pool.client().await.expect("client");
        let row = client
            .query_one(
                "SELECT coalesce(current_setting('app.tenant_id', true), ''), current_user::text",
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, String>(0), row.get::<_, String>(1))
    };
    let (_, user) = setting(pool.clone()).await;

    let conn = pool.acquire().await.unwrap();
    let mut cursor = conn
        .query_raw(
            "SELECT set_config('app.tenant_id', $1, false)",
            vec!["tenant-a".to_string()],
        )
        .await
        .unwrap();
    while let Some(row) = cursor.next().await {
        row.unwrap();
    }
    let mut cursor = conn
        .query_raw(&format!("SET ROLE {user}"), Vec::<i32>::new())
        .await
        .unwrap();
    while let Some(row) = cursor.next().await {
        row.unwrap();
    }
    conn.close().await;
    assert_eq!(
        setting(pool.clone()).await,
        (String::new(), user.clone()),
        "an acquired connection's session settings reached the next borrower"
    );

    let tx = pool.begin().await.unwrap();
    let mut cursor = tx
        .query_raw("SET app.tenant_id = 'tenant-b'", Vec::<i32>::new())
        .await
        .unwrap();
    while let Some(row) = cursor.next().await {
        row.unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        setting(pool.clone()).await,
        (String::new(), user),
        "a transaction's session settings reached the next borrower"
    );

    lifecycle.shutdown().await;
}

/// A pool with a session role acts as it from the start, keeping the role it
/// logs in as its `session_user`, and a borrower that changes the role
/// leaves the next borrower acting as it again.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_pools_sessions_act_as_its_session_role() {
    const ROLE: &str = "encore sdk test svc";
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let base = TestDatabase::from_env();
    let (admin, connection) = base
        .config
        .connect(tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    admin
        .batch_execute(&format!(
            "DO $$ BEGIN CREATE ROLE \"{ROLE}\" NOLOGIN; \
             EXCEPTION WHEN duplicate_object THEN NULL; END $$; \
             GRANT \"{ROLE}\" TO current_user"
        ))
        .await
        .unwrap();
    let login: String = admin
        .query_one("SELECT current_user::text", &[])
        .await
        .unwrap()
        .get(0);

    let db = TestDatabase {
        // One connection, so every borrower gets the same one.
        max_conns: 1,
        config: super::manager::with_startup_option(&base.config, &format!("role={ROLE}")),
        session_role: Some(ROLE.into()),
        ..base
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let users = |pool: Pool| async move {
        let client = pool.client().await.expect("client");
        let row = client
            .query_one("SELECT session_user::text, current_user::text", &[])
            .await
            .unwrap();
        (row.get::<_, String>(0), row.get::<_, String>(1))
    };
    assert_eq!(users(pool.clone()).await, (login.clone(), ROLE.to_string()));

    let conn = pool.acquire().await.unwrap();
    let mut cursor = conn
        .query_raw("SET ROLE NONE", Vec::<i32>::new())
        .await
        .unwrap();
    while let Some(row) = cursor.next().await {
        row.unwrap();
    }
    conn.close().await;
    assert_eq!(
        users(pool.clone()).await,
        (login, ROLE.to_string()),
        "a borrower's role reached the next borrower"
    );

    lifecycle.shutdown().await;
}

/// A connection whose session reset fails is dropped, not handed back to
/// the pool to fail every checkout after: here its session role is revoked
/// from the role it logs in as, so setting it again fails, and once it is
/// granted again the next checkout gets a new connection that works.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_connection_whose_reset_fails_is_dropped() {
    const LOGIN: &str = "encore_sdk_test_login";
    const ROLE: &str = "encore_sdk_test_reset_svc";
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let base = TestDatabase::from_env();
    let (admin, connection) = base
        .config
        .connect(tokio_postgres::NoTls)
        .await
        .expect("connect");
    tokio::spawn(connection);
    admin
        .batch_execute(&format!(
            "DO $$ BEGIN CREATE ROLE {LOGIN} LOGIN PASSWORD 'pw'; \
             EXCEPTION WHEN duplicate_object THEN NULL; END $$; \
             DO $$ BEGIN CREATE ROLE {ROLE} NOLOGIN; \
             EXCEPTION WHEN duplicate_object THEN NULL; END $$; \
             GRANT {ROLE} TO {LOGIN}"
        ))
        .await
        .unwrap();

    let mut config = super::manager::with_startup_option(&base.config, &format!("role={ROLE}"));
    config.user(LOGIN).password("pw");
    let db = TestDatabase {
        // One connection, so every borrower gets the same one.
        max_conns: 1,
        config,
        session_role: Some(ROLE.into()),
        ..base
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let backend = |pool: Pool| async move {
        let client = pool.client().await.map_err(|e| e.to_string())?;
        let row = client
            .query_one("SELECT pg_backend_pid(), current_user::text", &[])
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((row.get::<_, i32>(0), row.get::<_, String>(1)))
    };
    let (first, user) = backend(pool.clone()).await.unwrap();
    assert_eq!(user, ROLE);

    // A borrower's `SET` has the next checkout reset the session.
    let conn = pool.acquire().await.unwrap();
    let mut cursor = conn
        .query_raw("SET application_name = 'borrower'", Vec::<i32>::new())
        .await
        .unwrap();
    while let Some(row) = cursor.next().await {
        row.unwrap();
    }
    conn.close().await;
    admin
        .batch_execute(&format!("REVOKE {ROLE} FROM {LOGIN}"))
        .await
        .unwrap();
    assert!(
        backend(pool.clone()).await.is_err(),
        "the reset set a role the session may not"
    );

    admin
        .batch_execute(&format!("GRANT {ROLE} TO {LOGIN}"))
        .await
        .unwrap();
    let (second, user) = backend(pool.clone()).await.unwrap();
    assert_eq!(user, ROLE);
    assert_ne!(
        first, second,
        "the connection whose reset failed was reused"
    );

    lifecycle.shutdown().await;
}

/// A connection past its lifetime is not kept when it is handed back: the
/// next checkout gets a new one.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_connection_past_its_lifetime_is_replaced() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        // One connection, so every borrower gets the same one.
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    async fn backend(client: &super::PooledClient) -> i32 {
        let row = client.query_one("SELECT pg_backend_pid()", &[]).await;
        row.unwrap().get(0)
    }

    let client = pool.client().await.unwrap();
    let first = backend(&client).await;
    drop(client);
    let mut client = pool.client().await.unwrap();
    assert_eq!(backend(&client).await, first, "kept within its lifetime");

    client.outlive_lifetime();
    // Still the borrower's to finish with.
    assert_eq!(backend(&client).await, first);
    drop(client);
    let client = pool.client().await.unwrap();
    assert_ne!(backend(&client).await, first, "kept past its lifetime");
    drop(client);

    lifecycle.shutdown().await;
}

/// A read-only pool from the runtime config is what a read handle runs on,
/// and a read-primary one too if it connects to the primary, but not if it
/// connects to a replica. Its connections refuse writes as well.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn read_handles_run_on_the_configured_read_only_pool() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let primary = TestDatabase::from_env();
    // The same server, told apart by what the pool connects as.
    let mut config = primary.config.clone();
    config.application_name("encore-read-only");
    let read_only_pool = |on_primary| ReadOnlyPoolConfig {
        config: config.clone(),
        tls: primary.tls.clone(),
        pool: PoolConfig {
            min_conns: 0,
            max_conns: 1,
            retry_connects: true,
            session_role: None,
        },
        on_primary,
    };
    let app_name = |pool: Pool| async move {
        let client = pool.client().await.unwrap();
        let row = client
            .query_one("SELECT current_setting('application_name')", &[])
            .await
            .unwrap();
        row.get::<_, String>(0)
    };

    for on_primary in [false, true] {
        let mut db = TestDatabase {
            read_only_pool: Some(read_only_pool(on_primary)),
            ..TestDatabase::from_env()
        };
        db.config.application_name("encore-primary");
        let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
        let reader = pool.with_access(Access::Read).unwrap();
        assert_eq!(app_name(reader.clone()).await, "encore-read-only");
        let client = reader.client().await.unwrap();
        assert!(refused_as_read_only(client.batch_execute(WRITE).await));
        drop(client);
        let tx = reader.begin().await.unwrap();
        assert!(refused_as_read_only(tx.client().batch_execute(WRITE).await));
        tx.rollback().await.unwrap();

        let read_primary = app_name(pool.with_access(Access::ReadPrimary).unwrap()).await;
        let want = if on_primary {
            "encore-read-only"
        } else {
            "encore-primary"
        };
        assert_eq!(read_primary, want, "read-primary, on_primary: {on_primary}");

        assert_eq!(
            app_name(pool.with_access(Access::ReadWrite).unwrap()).await,
            "encore-primary"
        );
        assert_eq!(
            pool.mode_switches
                .load(std::sync::atomic::Ordering::Relaxed),
            if on_primary { 0 } else { 2 },
            "the main pool's connection switches only for a read-primary handle, and back"
        );
    }
    lifecycle.shutdown().await;
}

#[test]
fn transaction_options_make_the_begin_statement() {
    use super::{IsolationLevel, TransactionOptions};

    assert_eq!(TransactionOptions::default().begin_statement(), "BEGIN");
    let all = TransactionOptions {
        isolation: Some(IsolationLevel::Serializable),
        read_only: Some(true),
        deferrable: Some(true),
    };
    assert_eq!(
        all.begin_statement(),
        "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE"
    );
    let negated = TransactionOptions {
        isolation: Some(IsolationLevel::ReadCommitted),
        read_only: Some(false),
        deferrable: Some(false),
    };
    assert_eq!(
        negated.begin_statement(),
        "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE NOT DEFERRABLE"
    );
    let repeatable = TransactionOptions {
        isolation: Some(IsolationLevel::RepeatableRead),
        ..Default::default()
    };
    assert_eq!(
        repeatable.begin_statement(),
        "BEGIN ISOLATION LEVEL REPEATABLE READ"
    );
}

/// A pool's connection error is logged as what went wrong, as the server
/// gave it, not as the error's internals.
#[tokio::test]
async fn a_pool_error_is_logged_as_the_servers_reason() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // A server that turns every login away, as the daemon's proxy turns away
    // one for a database that failed to start.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut startup = [0u8; 1024];
        let _ = conn.read(&mut startup).await;
        let mut fields = Vec::new();
        for (code, value) in [
            (b'S', "FATAL"),
            (b'C', "XX000"),
            (b'M', "connection rejected: internal error"),
        ] {
            fields.push(code);
            fields.extend_from_slice(value.as_bytes());
            fields.push(0);
        }
        fields.push(0);
        let mut msg = vec![b'E'];
        msg.extend_from_slice(&(fields.len() as i32 + 4).to_be_bytes());
        msg.extend_from_slice(&fields);
        let _ = conn.write_all(&msg).await;
    });

    let mut config = tokio_postgres::Config::new();
    config
        .host("127.0.0.1")
        .port(port)
        .user("svc")
        .dbname("notes");
    let err = config
        .connect(tokio_postgres::NoTls)
        .await
        .err()
        .expect("the server turns the login away");
    assert_eq!(
        super::client::pool_error_message("notes", &err),
        "database notes: connection pool error: db error: FATAL: connection rejected: internal error"
    );
}

/// How many times the server parsed a statement whose text holds `marker`,
/// as `pg_stat_statements` is not to be counted on: the statements each
/// connection holds prepared under that text.
async fn prepared_count(client: &tokio_postgres::Client, marker: &str) -> i64 {
    let row = client
        .query_one(
            "SELECT count(*) FROM pg_prepared_statements WHERE statement LIKE '%' || $1 || '%'",
            &[&marker],
        )
        .await
        .unwrap();
    row.get(0)
}

/// A connection keeps the statements prepared on it: a query run again is
/// not prepared again, and the statement stays prepared on the server.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_connection_prepares_a_query_it_ran_before_once() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    for _ in 0..3 {
        query_one(&pool, "SELECT 1::int4 AS v /* cached-once */")
            .await
            .unwrap();
    }
    let client = pool.client().await.unwrap();
    assert_eq!(prepared_count(&client, "cached-once").await, 1);
    drop(client);
    lifecycle.shutdown().await;
}

/// A schema change made through the pool has its connections prepare their
/// queries again; one made elsewhere has a kept statement fail, and the
/// query prepared again and run once more.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn kept_statements_are_prepared_again_after_a_schema_change() {
    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let table = format!("stmt_cache_{}", std::process::id());
    let run = |sql: String| {
        let pool = pool.clone();
        async move {
            let mut cur = pool
                .query_raw(&sql, Vec::<i32>::new())
                .await
                .map_err(|e| e.to_string())?;
            while let Some(row) = cur.next().await {
                row.map_err(|e| e.to_string())?;
            }
            Ok::<_, String>(())
        }
    };
    run(format!("DROP TABLE IF EXISTS {table}")).await.unwrap();
    run(format!("CREATE TABLE {table} (v int4)")).await.unwrap();
    let select = format!("SELECT * FROM {table}");
    run(select.clone()).await.unwrap();

    // Through the pool: noticed as it runs.
    run(format!("ALTER TABLE {table} ADD COLUMN w text"))
        .await
        .unwrap();
    run(select.clone())
        .await
        .expect("prepared again after ALTER");

    // Elsewhere: the kept statement fails, and the query runs again.
    let (other, conn) = db.config.connect(db.tls.clone()).await.unwrap();
    tokio::spawn(conn);
    other
        .batch_execute(&format!("ALTER TABLE {table} ADD COLUMN x text"))
        .await
        .unwrap();
    run(select.clone())
        .await
        .expect("prepared again after an ALTER elsewhere");
    other
        .batch_execute(&format!("DROP TABLE {table}"))
        .await
        .unwrap();
    lifecycle.shutdown().await;
}

/// A caller that runs a kept statement itself, as the Rust SDK does, has one
/// that proves stale prepared again and run once more. In a transaction it
/// fails instead, its transaction aborted, and the next run prepares it again.
#[tokio::test]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn a_callers_run_of_a_stale_statement_is_run_again_outside_a_transaction() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let lifecycle = crate::resource_lifecycle::Lifecycle::new();
    let db = TestDatabase {
        max_conns: 1,
        ..TestDatabase::from_env()
    };
    let pool = Pool::new_managed(&db, telemetry::Pipeline::noop(), lifecycle.clone()).unwrap();
    let (other, conn) = db.config.connect(db.tls.clone()).await.unwrap();
    tokio::spawn(conn);
    let table = format!("stmt_run_{}", std::process::id());
    other
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; CREATE TABLE {table} (v int4)"
        ))
        .await
        .unwrap();
    let select = format!("SELECT * FROM {table}");
    let runs = AtomicUsize::new(0);

    let client = pool.client().await.unwrap();
    let run = |statement: tokio_postgres::Statement| {
        runs.fetch_add(1, Ordering::Relaxed);
        let client = &client;
        async move { client.query(&statement, &[]).await.map(|rows| rows.len()) }
    };
    assert_eq!(client.run_cached(&select, &run).await.unwrap(), 0);
    other
        .batch_execute(&format!("ALTER TABLE {table} ADD COLUMN w text"))
        .await
        .unwrap();
    runs.store(0, Ordering::Relaxed);
    client
        .run_cached(&select, &run)
        .await
        .expect("prepared and run again");
    assert_eq!(runs.load(Ordering::Relaxed), 2);
    drop(client);

    let tx = pool.begin().await.expect("begin");
    let run = |statement: tokio_postgres::Statement| {
        runs.fetch_add(1, Ordering::Relaxed);
        let client = tx.client();
        async move { client.query(&statement, &[]).await.map(|rows| rows.len()) }
    };
    // Before the transaction reads the table, which then keeps it as it is.
    other
        .batch_execute(&format!("ALTER TABLE {table} ADD COLUMN x text"))
        .await
        .unwrap();
    runs.store(0, Ordering::Relaxed);
    tx.run_cached(&select, &run)
        .await
        .expect_err("stale, and not run again in the transaction");
    assert_eq!(runs.load(Ordering::Relaxed), 1);
    tx.rollback().await.expect("rollback");
    let client = pool.client().await.unwrap();
    let run = |statement: tokio_postgres::Statement| {
        let client = &client;
        async move { client.query(&statement, &[]).await.map(|rows| rows.len()) }
    };
    assert_eq!(
        client
            .run_cached(&select, &run)
            .await
            .expect("prepared again"),
        0
    );
    drop(client);

    other
        .batch_execute(&format!("DROP TABLE {table}"))
        .await
        .unwrap();
    lifecycle.shutdown().await;
}

/// A server that lets any login in, for tests of what a client sends: the
/// client and its connection, not yet spawned, and the server's end of the
/// socket, which never blocks.
async fn fake_server() -> (
    tokio_postgres::Client,
    tokio_postgres::Connection<tokio_postgres::Socket, tokio_postgres::tls::NoTlsStream>,
    std::net::TcpStream,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut startup = [0u8; 1024];
        let _ = conn.read(&mut startup).await;
        // AuthenticationOk, then ReadyForQuery.
        let mut msg = vec![b'R', 0, 0, 0, 8, 0, 0, 0, 0];
        msg.extend_from_slice(&[b'Z', 0, 0, 0, 5, b'I']);
        conn.write_all(&msg).await.unwrap();
        let conn = conn.into_std().unwrap();
        conn.set_nonblocking(true).unwrap();
        conn
    });
    let mut config = tokio_postgres::Config::new();
    config.host("127.0.0.1").port(port).user("svc");
    let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    (client, connection, server.await.unwrap())
}

/// What `server` has been sent and not yet read, given a moment to arrive.
/// The wait blocks the thread: no task of a current-thread runtime runs
/// meanwhile.
fn sent_to(server: &mut std::net::TcpStream) -> Vec<u8> {
    use std::io::Read as _;

    let mut buf = [0u8; 1024];
    for _ in 0..50 {
        match server.read(&mut buf) {
            Ok(n) => return buf[..n].to_vec(),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(err) => panic!("reading what the client sent: {err}"),
        }
    }
    Vec::new()
}

/// A call on a pool's connection writes its request itself, as it is made:
/// the request is on the socket before any task of the runtime's has run,
/// the connection's own included, where a connection left to its task has
/// written nothing by then.
#[tokio::test]
async fn a_call_writes_its_request_before_it_first_returns() {
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    for driven in [true, false] {
        let (client, connection, mut server) = fake_server().await;
        let task = if driven {
            tokio::spawn(connection.driven_by(&client))
        } else {
            tokio::spawn(connection)
        };
        // The connection's task has run, and waits for a request.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(sent_to(&mut server), b"");

        let mut query = Box::pin(client.simple_query("SELECT 1"));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(query.as_mut().poll(&mut cx), Poll::Pending));
        // Nothing here has yielded to the runtime.
        let sent = sent_to(&mut server);
        if driven {
            assert_eq!(sent.first(), Some(&b'Q'), "sent {sent:?}");
        } else {
            assert_eq!(sent, b"", "written without its task running");
        }
        drop(query);
        task.abort();
    }
}

/// A connection that ends while a call drives it fails that call, and the
/// ones after it, rather than leave them waiting for a task that has gone.
#[tokio::test]
async fn a_call_on_a_connection_that_has_ended_fails() {
    let (client, connection, server) = fake_server().await;
    let task = tokio::spawn(connection.driven_by(&client));
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    drop(server);
    for _ in 0..2 {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.simple_query("SELECT 1"),
        )
        .await
        .expect("the call never returned");
        assert!(result.is_err(), "ran on a closed connection");
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .expect("the connection's task never ended");
}

/// Calls from many threads on one connection they all drive, as pipelined
/// requests and a statement's close are: each either writes its own request
/// or wakes the connection's task to, and none is left waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a PostgreSQL server; see the module docs"]
async fn calls_from_many_threads_on_one_driven_connection_all_complete() {
    let db = TestDatabase::from_env();
    let (client, connection) = db.config.connect(db.tls.clone()).await.unwrap();
    let client = std::sync::Arc::new(client);
    tokio::spawn(connection.driven_by(&client));

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let client = client.clone();
            let handle = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                for i in 0..2000i32 {
                    let rows = handle
                        .block_on(async {
                            tokio::time::timeout(
                                std::time::Duration::from_secs(20),
                                client.query("SELECT $1::int4", &[&i]),
                            )
                            .await
                        })
                        .expect("a call was left waiting")
                        .expect("query");
                    assert_eq!(rows[0].get::<_, i32>(0), i);
                }
            })
        })
        .collect();
    for thread in threads {
        tokio::task::spawn_blocking(move || thread.join().unwrap())
            .await
            .unwrap();
    }
}

/// What a thread remembers of a query is what the query gives anew, also for
/// queries that share a slot, ones that do not tokenize, and ones too long to
/// keep.
#[test]
fn a_remembered_query_info_is_the_querys_own() {
    use super::{query_info, query_info_cached};

    let long = format!("SELECT {} FROM t", "x, ".repeat(2000) + "y");
    let mut queries: Vec<String> = (0..500)
        .map(|i| format!("SELECT c{i} FROM t{i} WHERE id = {i}"))
        .collect();
    queries.push("SELECT 'unterminated".to_string());
    queries.push(String::new());
    queries.push(long);
    // Twice over: found the second time, or replaced by another since.
    for _ in 0..2 {
        for query in &queries {
            let fresh = query_info(query);
            let kept = query_info_cached(query);
            assert_eq!(
                kept.as_ref().map(|i| &*i.text),
                fresh.as_ref().map(|i| i.text.as_str()),
                "{query}"
            );
            assert_eq!(
                kept.as_ref().and_then(|i| i.summary.as_deref()),
                fresh.as_ref().and_then(|i| i.summary.as_deref()),
                "{query}"
            );
        }
    }
}

#[test]
fn remembered_effects_belong_to_the_exact_statement() {
    use super::{client::effects, query_effects, query_info_cached};

    let long = format!("SELECT 1 /*{}*/; SET ROLE NONE", "x".repeat(4096));
    let statements = [
        "SELECT 1",
        "SET ROLE",
        "SELECT set_config('a', 'b', false)",
        "SELECT 'set_config'",
        "SELECT 1; DROP TABLE t",
        "DEALLOCATE ALL",
        "SELECT 'unterminated",
        &long,
    ];
    for sql in statements {
        query_info_cached(sql);
        assert_eq!(query_effects(sql), effects(sql));
        query_info_cached(sql);
        assert_eq!(query_effects(sql), effects(sql));
        // Another query may be ready to run before this one gets a connection.
        for other in statements {
            assert_eq!(query_effects(other), effects(other), "{sql} then {other}");
        }
        assert_eq!(query_effects(sql), effects(sql));
    }
}
