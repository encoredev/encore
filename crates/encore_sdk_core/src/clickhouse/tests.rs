//! Against a real server, as `encore_clickhouse`'s live tests: set
//! `ENCORE_CLICKHOUSE_TEST_URL` to a user that may create databases, users
//! and roles. Skipped when unset.

use encore_clickhouse::{Client, ClientConfig, Credentials, Request};
use opentelemetry::Context;
use opentelemetry::trace::{TraceContextExt as _, Tracer as _};

use super::{Access, Error, Insert, Manager, ManagerConfig, Query, Value};
use crate::encore::runtime::v1 as pb;
use crate::names::EncoreName;
use crate::telemetry;
use crate::telemetry::semconv::attr;
use crate::telemetry::testing::{find_span, parent_id, str_attr};

struct Server {
    url: String,
    admin: Client,
}

fn server() -> Option<Server> {
    let raw = std::env::var("ENCORE_CLICKHOUSE_TEST_URL").ok()?;
    let mut url = url::Url::parse(&raw).unwrap();
    let creds = Credentials {
        user: url.username().to_string(),
        password: url.password().unwrap_or_default().to_string(),
    };
    url.set_username("").unwrap();
    url.set_password(None).unwrap();
    let admin = Client::new(ClientConfig {
        url: url.to_string(),
        tls: None,
        max_connections: 0,
        credentials: Some(creds),
    })
    .unwrap();
    Some(Server {
        url: url.to_string(),
        admin,
    })
}

async fn run(c: &Client, sql: &str) {
    c.exec(Request::new(sql))
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A database with a reader and a writer user, and a role only the writer
/// holds.
async fn setup(s: &Server, prefix: &str) -> String {
    let db = format!("{prefix}_db");
    for sql in [
        format!("DROP DATABASE IF EXISTS {db} SYNC"),
        format!("CREATE DATABASE {db}"),
        format!("CREATE TABLE {db}.events (id UInt64, name String) ENGINE = MergeTree ORDER BY id"),
        format!("DROP USER IF EXISTS {prefix}_reader, {prefix}_writer"),
        format!("DROP ROLE IF EXISTS {prefix}_svc, {prefix}_w"),
        format!("CREATE USER {prefix}_reader IDENTIFIED BY 'r'"),
        format!("CREATE USER {prefix}_writer IDENTIFIED BY 'w'"),
        format!("GRANT SELECT ON {db}.* TO {prefix}_reader"),
        // The writer's grants are its roles', as in Encore's hierarchy: a
        // user's own grants would apply whatever role it acts as.
        format!("CREATE ROLE {prefix}_w"),
        format!("GRANT SELECT, INSERT ON {db}.* TO {prefix}_w"),
        format!("CREATE ROLE {prefix}_svc"),
        format!("GRANT SELECT ON {db}.* TO {prefix}_svc"),
        format!("GRANT {prefix}_w, {prefix}_svc TO {prefix}_writer"),
    ] {
        run(&s.admin, &sql).await;
    }
    db
}

fn manager(
    url: &str,
    prefix: &str,
    db: &str,
    read: bool,
    hosted: Option<&str>,
    telemetry: telemetry::Pipeline,
) -> Manager {
    let user = |rid: &str, name: &str, pw: &str| pb::ClickHouseUser {
        rid: rid.into(),
        username: name.into(),
        password: Some(pb::SecretData {
            source: Some(pb::secret_data::Source::Embedded(pw.as_bytes().to_vec())),
            ..Default::default()
        }),
        client_cert_rid: None,
    };
    let creds = pb::infrastructure::Credentials {
        clickhouse_users: vec![
            user("u:read", &format!("{prefix}_reader"), "r"),
            user("u:write", &format!("{prefix}_writer"), "w"),
        ],
        ..Default::default()
    };
    let secrets = crate::secrets::Manager::new(vec![], &[]);
    ManagerConfig {
        clusters: vec![pb::ClickHouseCluster {
            rid: "c".into(),
            servers: vec![pb::ClickHouseServer {
                rid: "s".into(),
                url: url.to_string(),
                kind: pb::ServerKind::Primary as i32,
                tls_config: None,
            }],
            databases: vec![pb::ClickHouseDatabase {
                rid: "d".into(),
                encore_name: "events".into(),
                cloud_name: db.into(),
                read_user_rid: if read { "u:read".into() } else { String::new() },
                write_user_rid: "u:write".into(),
                admin_user_rid: String::new(),
                max_connections: 0,
                service_roles: [("svc".to_string(), format!("{prefix}_svc"))].into(),
            }],
        }],
        creds: &creds,
        secrets: &secrets,
        telemetry,
        meters: None,
        resolver: None,
        instance_strategy: crate::resolver::InstanceStrategy::SharedDefault,
        hosted_service: hosted.map(str::to_string),
    }
    .build()
    .unwrap()
}

#[tokio::test]
async fn the_first_batch_does_not_wait_for_the_rest_of_a_split_row() {
    use axum::body::Body;
    use futures_util::{StreamExt, stream};
    use std::{convert::Infallible, sync::Arc, time::Duration};
    use tokio::sync::Notify;

    // RowBinaryWithNamesAndTypes: a UInt16 column, two complete rows
    // and half of a third. Hold the final byte until the caller asks.
    let resume = Arc::new(Notify::new());
    let signal = resume.clone();
    let app = axum::Router::new().fallback(move || {
        let signal = signal.clone();
        async move {
            let first = &b"\x01\x01n\x06UInt16\x01\x00\x02\x00\x03"[..];
            let rest = stream::once(async move {
                signal.notified().await;
                Ok::<_, Infallible>(&b"\x00"[..])
            });
            Body::from_stream(stream::iter([Ok(first)]).chain(rest))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (p, _) = telemetry::Pipeline::for_test();
    let m = manager(&url, "test", "db", true, None, p);
    let db = m.database(&EncoreName::from("events"));
    let mut rows = db
        .query(Access::Read, Query::new("SELECT n"))
        .await
        .unwrap();
    let mut batch = Vec::new();
    let done = tokio::time::timeout(
        Duration::from_secs(5),
        rows.read_batch(|row| {
            batch.push(row);
            true
        }),
    )
    .await
    .expect("waited for the withheld byte")
    .unwrap();
    assert!(!done);
    assert_eq!(batch, [vec![Value::UInt(1)], vec![Value::UInt(2)]]);

    resume.notify_one();
    batch.clear();
    let done = rows
        .read_batch(|row| {
            batch.push(row);
            true
        })
        .await
        .unwrap();
    assert!(done);
    assert_eq!(batch, [vec![Value::UInt(3)]]);
    server.abort();
}

#[tokio::test]
async fn access_levels() {
    let Some(s) = server() else { return };
    let prefix = "encore_core_access";
    let db = setup(&s, prefix).await;
    let (p, _) = telemetry::Pipeline::for_test();
    let m = manager(&s.url, prefix, &db, true, None, p);
    let events = m.database(&EncoreName::from("events"));

    let summary = events
        .insert(
            Access::Write,
            Insert::from_maps(
                "events",
                [vec![("id", Value::UInt(1)), ("name", Value::from("a"))]],
            ),
        )
        .await
        .unwrap();
    assert_eq!(summary.written_rows, 1);

    // The reader can't write.
    let err = events
        .exec(
            Access::Read,
            Query::new("INSERT INTO events VALUES ({id:UInt64}, 'b')").param("id", 2u64),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(497), "{err}");

    let rows = events
        .query(
            Access::Read,
            Query::new("SELECT name FROM events WHERE id = {id:UInt64}").param("id", 1u64),
        )
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(rows, vec![vec![Value::from("a")]]);

    // No admin user: admin access is refused, not escalated.
    let err = events
        .exec(Access::Admin, Query::new("DROP TABLE events"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err}");

    let conn = events.connection_string(Access::Read).unwrap();
    assert!(
        conn.ends_with(&format!(
            "{prefix}_reader:r@127.0.0.1:{}/{db}",
            url::Url::parse(&s.url).unwrap().port().unwrap()
        )),
        "{conn}"
    );
}

/// Without a reader, reads use the writer, kept read-only.
#[tokio::test]
async fn reads_on_a_higher_user_are_read_only() {
    let Some(s) = server() else { return };
    let prefix = "encore_core_ro";
    let db = setup(&s, prefix).await;
    let (p, _) = telemetry::Pipeline::for_test();
    let m = manager(&s.url, prefix, &db, false, None, p);
    let events = m.database(&EncoreName::from("events"));
    let err = events
        .exec(
            Access::Read,
            Query::new("INSERT INTO events VALUES (3, 'c')"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(164), "{err}"); // READONLY
    // The caller's settings can't lift it.
    let err = events
        .exec(
            Access::Read,
            Query::new("INSERT INTO events VALUES (3, 'c')").setting("readonly", "0"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(164), "{err}");
    events
        .exec(
            Access::Write,
            Query::new("INSERT INTO events VALUES (3, 'c')"),
        )
        .await
        .unwrap();
}

/// A process hosting one service acts as its role: here one that may only
/// read, though the user may insert.
#[tokio::test]
async fn a_hosted_service_acts_as_its_role() {
    let Some(s) = server() else { return };
    let prefix = "encore_core_role";
    let db = setup(&s, prefix).await;
    let (p, exp) = telemetry::Pipeline::for_test();
    let m = manager(&s.url, prefix, &db, false, Some("svc"), p.clone());
    let events = m.database(&EncoreName::from("events"));
    let rows = events
        .query(Access::Write, Query::new("SELECT currentRoles()"))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(rows[0][0], Value::from(vec![format!("{prefix}_svc")]));
    let err = events
        .exec(
            Access::Write,
            Query::new("INSERT INTO events VALUES (4, 'd')"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(497), "{err}");
    // Nor can a role the caller names, though the user holds it.
    let err = events
        .exec(
            Access::Write,
            Query::new("INSERT INTO events VALUES (4, 'd')").setting("role", format!("{prefix}_w")),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(497), "{err}");

    // Spans: a child of the caller's, with the error's code.
    let tracer = p.tracer();
    let req = tracer.start_with_context("req", &Context::new());
    let cx = Context::new()
        .with_remote_span_context(opentelemetry::trace::Span::span_context(&req).clone());
    let _ = events
        .exec_in(Access::Write, Query::new("SELECT * FROM nope"), &cx)
        .await;
    let spans = exp.spans();
    let q = find_span(&spans, "SELECT nope");
    assert_eq!(
        parent_id(q),
        Some(opentelemetry::trace::Span::span_context(&req).span_id())
    );
    assert_eq!(str_attr(q, attr::DB_SYSTEM_NAME), Some("clickhouse"));
    assert_eq!(str_attr(q, attr::DB_NAMESPACE), Some("events"));
    assert_eq!(str_attr(q, attr::DB_RESPONSE_STATUS_CODE), Some("60"));
    assert_eq!(str_attr(q, attr::ERROR_TYPE), Some("UNKNOWN_TABLE"));
}

#[tokio::test]
async fn unconfigured_databases_fail_with_why() {
    let (p, _) = telemetry::Pipeline::for_test();
    let creds = pb::infrastructure::Credentials::default();
    let secrets = crate::secrets::Manager::new(vec![], &[]);
    let m = ManagerConfig {
        clusters: vec![],
        creds: &creds,
        secrets: &secrets,
        telemetry: p,
        meters: None,
        resolver: None,
        instance_strategy: crate::resolver::InstanceStrategy::SharedDefault,
        hosted_service: None,
    }
    .build()
    .unwrap();
    let db = m.database(&EncoreName::from("nope"));
    let err = db
        .exec(Access::Read, Query::new("SELECT 1"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Unavailable(r) if r.contains("not configured")),
        "{err}"
    );
}
