//! The infra proxy against a real Postgres. Set ENCORE_INFRA_PROXY_TEST_PG to a
//! connection URL for a superuser, such as
//! `postgres://postgres:secret@127.0.0.1:5432/postgres`, and run with
//! `--ignored`. When the server offers TLS, set ENCORE_INFRA_PROXY_TEST_PG_CA
//! as well, to the PEM file of the CA its certificate is signed by (the
//! certificate must name the URL's host); they then run over TLS. The tests
//! that are not ignored play the server themselves.
//!
//! The `known_pgdog_bug_*` tests reproduce open PgDog issues and fail until
//! those are fixed; `--skip known_pgdog_bug` leaves them out.
//!
//! Each test runs the binary with a slice of its own, since PgDog's state is
//! process-wide. The pooling tests each use a database of their own, so they
//! can count its server connections while other tests run.

use std::process::Stdio;
use std::time::Duration;

use bytes::BytesMut;
use encore_runtimecfg::pb;
use postgres_protocol::message::frontend;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio_postgres::error::SqlState;
use tokio_postgres::{AsyncMessage, NoTls};

const PG_ENV: &str = "ENCORE_INFRA_PROXY_TEST_PG";
const PG_CA_ENV: &str = "ENCORE_INFRA_PROXY_TEST_PG_CA";

/// The real server, as the test configures it.
struct Server {
    host: String,
    port: u16,
    user: String,
    password: String,
    dbname: String,
    ca: Option<String>,
}

fn server() -> Server {
    let url = std::env::var(PG_ENV).unwrap_or_else(|_| panic!("set {PG_ENV}"));
    let pg: tokio_postgres::Config = url.parse().expect("a connection URL");
    let host = match pg.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(host)) => host.clone(),
        other => panic!("expected a TCP host, got {other:?}"),
    };
    let ca = std::env::var(PG_CA_ENV).ok().map(|path| {
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("reading {path}: {err}"))
    });
    Server {
        host,
        port: pg.get_ports().first().copied().unwrap_or(5432),
        user: pg.get_user().expect("a user").to_string(),
        password: String::from_utf8(pg.get_password().unwrap_or_default().to_vec()).unwrap(),
        dbname: pg.get_dbname().unwrap_or("postgres").to_string(),
        ca,
    }
}

impl Server {
    /// A client connected straight to the server, bypassing the proxy.
    async fn direct(&self, dbname: &str) -> tokio_postgres::Client {
        let conn = format!(
            "host={} port={} user={} password={} dbname={dbname}",
            self.host, self.port, self.user, self.password
        );
        let (client, connection) = tokio_postgres::connect(&conn, NoTls).await.unwrap();
        tokio::spawn(connection);
        client
    }

    /// A fresh database on the server, for a test that counts its connections.
    async fn fresh_database(&self, name: &str) -> String {
        let admin = self.direct(&self.dbname).await;
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .await
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        name.to_string()
    }

    /// The proxy's slice: the Encore database `app`, which is `dbname` on
    /// this server, with a pool of up to `max` connections.
    fn slice(&self, dbname: &str, max: i32) -> pb::RuntimeConfig {
        pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    sql_clusters: vec![pb::SqlCluster {
                        rid: "cluster".into(),
                        servers: vec![pb::SqlServer {
                            rid: "server".into(),
                            host: format!("{}:{}", self.host, self.port),
                            kind: pb::ServerKind::Primary as i32,
                            tls_config: self.ca.as_ref().map(|ca| pb::TlsConfig {
                                server_ca_cert: Some(ca.clone()),
                                ..Default::default()
                            }),
                        }],
                        databases: vec![pb::SqlDatabase {
                            rid: "db".into(),
                            encore_name: "app".into(),
                            cloud_name: dbname.into(),
                            conn_pools: vec![pb::SqlConnectionPool {
                                role_rid: "role".into(),
                                max_connections: max,
                                ..Default::default()
                            }],
                        }],
                    }],
                    ..Default::default()
                }),
                credentials: Some(pb::infrastructure::Credentials {
                    sql_roles: vec![pb::SqlRole {
                        rid: "role".into(),
                        username: self.user.clone(),
                        password: Some(pb::SecretData {
                            source: Some(pb::secret_data::Source::Embedded(
                                self.password.as_bytes().to_vec(),
                            )),
                            ..Default::default()
                        }),
                        client_cert_rid: None,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }
    }
}

/// The proxy binary, running with a slice until dropped.
struct Proxy {
    child: Child,
    port: u16,
}

impl Proxy {
    async fn start(slice: &pb::RuntimeConfig) -> Proxy {
        let mut child = Command::new(env!("CARGO_BIN_EXE_encore-infra-proxy"))
            .env(
                encore_runtimecfg::RUNTIME_CONFIG_ENV,
                encore_runtimecfg::encoding::encode_env_value(slice),
            )
            .env("ENCORE_LISTEN_ADDR", "127.0.0.1:0")
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the proxy binary");
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let port = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                if event["message"] == "serving" {
                    let listen = event["listen"].as_str().unwrap();
                    return listen.rsplit_once(':').unwrap().1.parse::<u16>().unwrap();
                }
                if event["level"] == "error" {
                    panic!("the proxy failed: {line}");
                }
            }
            panic!("the proxy exited before serving");
        })
        .await
        .expect("the proxy to start serving");
        // Keep draining its logs, so it never blocks writing them.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Proxy { child, port }
    }

    fn conn(&self) -> String {
        format!(
            "host=127.0.0.1 port={} user=encore password=encore dbname=app sslmode=disable",
            self.port
        )
    }

    /// A client through the proxy, with the placeholder credentials services
    /// have.
    async fn client(&self) -> tokio_postgres::Client {
        let (client, connection) = tokio_postgres::connect(&self.conn(), NoTls).await.unwrap();
        tokio::spawn(connection);
        client
    }

    /// A client through the proxy that listens on `channel`, and the
    /// notifications it gets, as channel and payload.
    async fn listening(
        &self,
        channel: &str,
    ) -> (
        tokio_postgres::Client,
        tokio::sync::mpsc::UnboundedReceiver<(String, String)>,
    ) {
        let (client, mut connection) = tokio_postgres::connect(&self.conn(), NoTls).await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut messages = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));
            while let Some(Ok(message)) = futures_util::StreamExt::next(&mut messages).await {
                if let AsyncMessage::Notification(n) = message {
                    let _ = tx.send((n.channel().to_string(), n.payload().to_string()));
                }
            }
        });
        client
            .batch_execute(&format!("LISTEN {channel}"))
            .await
            .unwrap();
        (client, rx)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// The session's login role and the role it acts as.
async fn users(client: &tokio_postgres::Client) -> (String, String) {
    let row = client
        .query_one("select session_user::text, current_user::text", &[])
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

/// How many client backends are connected to `dbname`, not counting `direct`.
async fn backends(direct: &tokio_postgres::Client, dbname: &str) -> i64 {
    direct
        .query_one(
            "select count(*) from pg_stat_activity \
             where datname = $1 and backend_type = 'client backend' and pid <> pg_backend_pid()",
            &[&dbname],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_client_reaches_the_database_as_its_role() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 10)).await;
    let client = proxy.client().await;

    let row = client
        .query_one("select current_user, 1 + $1::int4", &[&41i32])
        .await
        .unwrap();

    assert_eq!(row.get::<_, String>(0), server.user);
    assert_eq!(row.get::<_, i32>(1), 42);
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn there_is_no_admin_database_to_log_in_to() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 10)).await;

    // PgDog's own admin login, which the trust it gives clients would let in.
    let conn = format!(
        "host=127.0.0.1 port={} user=admin dbname=admin sslmode=disable",
        proxy.port
    );
    let refused = match tokio_postgres::connect(&conn, NoTls).await {
        Ok((client, connection)) => {
            tokio::spawn(connection);
            client.simple_query("SHOW POOLS").await.is_err()
        }
        Err(_) => true,
    };
    assert!(refused, "the admin database let a client in");
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_sighup_leaves_the_proxy_serving() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 10)).await;

    // PgDog's binary reloads its config files on SIGHUP; the proxy has none.
    let status = std::process::Command::new("kill")
        .args(["-HUP", &proxy.child.id().unwrap().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = proxy.client().await;
    let row = client.query_one("select 1 + 1", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 2);
}

/// With a CA, TLS is required even when the CA is not checked: a server that
/// declines TLS is sent nothing more. The server is played here, declining.
#[tokio::test]
async fn with_a_ca_tls_is_required_even_unverified() {
    let declining = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = declining.local_addr().unwrap().port();
    // Each connection's first message, and whether anything followed the
    // refusal.
    let (tx, mut dialed) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = declining.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut request = [0; 8];
                if stream.read_exact(&mut request).await.is_err()
                    || stream.write_all(b"N").await.is_err()
                {
                    return;
                }
                let mut next = [0; 1];
                let read = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut next));
                let continued = matches!(read.await, Ok(Ok(n)) if n > 0);
                let _ = tx.send((request, continued));
            });
        }
    });
    let server = Server {
        host: "127.0.0.1".into(),
        port,
        user: "app".into(),
        password: "secret".into(),
        dbname: "app".into(),
        ca: None,
    };
    let mut slice = server.slice("app", 10);
    let resources = slice.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.sql_clusters[0].servers[0].tls_config = Some(pb::TlsConfig {
        server_ca_cert: Some("not checked".into()),
        disable_ca_validation: true,
        ..Default::default()
    });
    let proxy = Proxy::start(&slice).await;

    let result = match tokio_postgres::connect(&proxy.conn(), NoTls).await {
        Ok((client, connection)) => {
            tokio::spawn(connection);
            client.simple_query("select 1").await.map(|_| ())
        }
        Err(err) => Err(err),
    };
    assert!(
        result.is_err(),
        "a client was served by a server in the clear"
    );

    let (request, continued) = tokio::time::timeout(Duration::from_secs(5), dialed.recv())
        .await
        .expect("the proxy to dial the server")
        .unwrap();
    // SSLRequest: its length, and the code 80877103.
    assert_eq!(request, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]);
    assert!(!continued, "the proxy went on in the clear");
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn the_server_is_reached_over_tls_exactly_when_the_config_has_a_ca() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 10)).await;
    let client = proxy.client().await;

    let row = client
        .query_one(
            "select ssl from pg_stat_ssl where pid = pg_backend_pid()",
            &[],
        )
        .await
        .unwrap();

    assert_eq!(row.get::<_, bool>(0), server.ca.is_some());
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn many_clients_share_a_small_pool() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_shared_pool").await;
    let proxy = Proxy::start(&server.slice(&dbname, 3)).await;

    // tokio-postgres prepares a named statement, runs it, and closes it in
    // separate round trips, which can each land on a different server
    // connection.
    let mut clients = Vec::new();
    let mut runs = Vec::new();
    for c in 0..10i32 {
        let client = std::sync::Arc::new(proxy.client().await);
        clients.push(client.clone());
        runs.push(tokio::spawn(async move {
            for q in 0..20i32 {
                let row = client
                    .query_one("select $1::int4 * 100 + $2::int4", &[&c, &q])
                    .await
                    .unwrap();
                assert_eq!(row.get::<_, i32>(0), c * 100 + q);
            }
        }));
    }
    for run in runs {
        run.await.unwrap();
    }

    // Ten open clients, and no more server connections than the database's
    // budget of 3: a pool of 2, and PgDog's LISTEN connection.
    let direct = server.direct(&server.dbname).await;
    let held = backends(&direct, &dbname).await;
    assert!(held <= 3, "{held} server connections for a budget of 3");
    drop(clients);
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_statement_prepared_once_runs_on_another_server_connection() {
    // As pgx's statement cache does: prepare once, then execute in later
    // transactions, which may each get another server connection.
    let server = server();
    let dbname = server.fresh_database("infra_proxy_prepared").await;
    // A pool of 2.
    let proxy = Proxy::start(&server.slice(&dbname, 3)).await;
    let a = proxy.client().await;
    let statement = a
        .prepare("select $1::int4 + 1, pg_backend_pid()")
        .await
        .unwrap();
    let prepared_on: i32 = a.query_one(&statement, &[&1i32]).await.unwrap().get(1);

    // Two open transactions hold both server connections. Ending the one that
    // is not on the connection the statement was prepared on leaves `a` only
    // the other.
    let open = |client: tokio_postgres::Client| async move {
        client.batch_execute("BEGIN").await.unwrap();
        let pid: i32 = client
            .query_one("select pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        (client, pid)
    };
    let (b, b_pid) = open(proxy.client().await).await;
    let (c, c_pid) = open(proxy.client().await).await;
    assert_ne!(b_pid, c_pid);
    let (released, held) = match b_pid == prepared_on {
        true => (c, b),
        false => (b, c),
    };
    released.batch_execute("COMMIT").await.unwrap();

    let row = a.query_one(&statement, &[&41i32]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 42);
    assert_ne!(row.get::<_, i32>(1), prepared_on);
    held.batch_execute("COMMIT").await.unwrap();
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_set_stays_with_its_client() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_set").await;
    let proxy = Proxy::start(&server.slice(&dbname, 1)).await;
    let a = proxy.client().await;
    let b = proxy.client().await;

    a.batch_execute("SET application_name TO 'client_a'")
        .await
        .unwrap();
    for _ in 0..5 {
        let a_name: String = a
            .query_one("show application_name", &[])
            .await
            .unwrap()
            .get(0);
        let b_name: String = b
            .query_one("show application_name", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(a_name, "client_a");
        assert_ne!(b_name, "client_a");
    }
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_role_its_startup_options_set_stays_with_its_client() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_role").await;
    let direct = server.direct(&dbname).await;
    for role in ["infra_proxy_svc_a", "infra_proxy_svc_b"] {
        direct
            .batch_execute(&format!(
                "DO $$ BEGIN CREATE ROLE {role} NOLOGIN; \
                 EXCEPTION WHEN duplicate_object THEN NULL; END $$"
            ))
            .await
            .unwrap();
    }
    // One server connection, which every client gets in turn.
    let proxy = Proxy::start(&server.slice(&dbname, 1)).await;
    let as_role = |role: &str| {
        let conn = format!("{} options='-c role={role}'", proxy.conn());
        async move {
            let (client, connection) = tokio_postgres::connect(&conn, NoTls).await.unwrap();
            tokio::spawn(connection);
            client
        }
    };
    let a = as_role("infra_proxy_svc_a").await;
    let b = as_role("infra_proxy_svc_b").await;
    let plain = proxy.client().await;

    for _ in 0..3 {
        assert_eq!(
            users(&a).await,
            (server.user.clone(), "infra_proxy_svc_a".into())
        );
        assert_eq!(
            users(&b).await,
            (server.user.clone(), "infra_proxy_svc_b".into())
        );
        assert_eq!(
            users(&plain).await,
            (server.user.clone(), server.user.clone())
        );
    }

    // What the SDK resets a session with after a borrower's `SET`, one
    // statement at a time: the role it started with is set again.
    a.batch_execute("SET ROLE infra_proxy_svc_b").await.unwrap();
    assert_eq!(users(&a).await.1, "infra_proxy_svc_b");
    a.batch_execute("RESET ALL").await.unwrap();
    a.batch_execute("SET ROLE \"infra_proxy_svc_a\"")
        .await
        .unwrap();
    assert_eq!(users(&a).await.1, "infra_proxy_svc_a");
    // As the server's does, PgDog's `RESET ROLE` goes back to the role the
    // client started with.
    a.batch_execute("SET ROLE infra_proxy_svc_b").await.unwrap();
    a.batch_execute("RESET ROLE").await.unwrap();
    assert_eq!(users(&a).await.1, "infra_proxy_svc_a");
    assert_eq!(users(&plain).await.1, server.user);
}

/// The `application_name` the server reports a client's session with,
/// as `pg_stat_activity` shows it.
async fn reported_application_name(client: &tokio_postgres::Client) -> String {
    client
        .query_one(
            "SELECT application_name FROM pg_stat_activity WHERE pid = pg_backend_pid()",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn an_application_name_its_startup_sets_stays_with_its_client() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_app_name").await;
    // One server connection, which every client gets in turn.
    let proxy = Proxy::start(&server.slice(&dbname, 1)).await;
    let named = |name: &str| {
        let conn = format!("{} application_name={name}", proxy.conn());
        async move {
            let (client, connection) = tokio_postgres::connect(&conn, NoTls).await.unwrap();
            tokio::spawn(connection);
            client
        }
    };
    let a = named("encore:a").await;
    let b = named("encore:b").await;

    for _ in 0..3 {
        assert_eq!(reported_application_name(&a).await, "encore:a");
        assert_eq!(reported_application_name(&b).await, "encore:b");
    }

    // A pool's session reset, after a borrower changed it, goes back to the
    // one its startup set, as on the server itself.
    a.batch_execute("SET application_name = 'changed'")
        .await
        .unwrap();
    assert_eq!(reported_application_name(&a).await, "changed");
    a.batch_execute("RESET ALL").await.unwrap();
    assert_eq!(reported_application_name(&a).await, "encore:a");
    assert_eq!(reported_application_name(&b).await, "encore:b");
}

/// A batch of `RESET ALL` and another `SET` or `RESET` leaves the client
/// connected: PgDog's parser once panicked on it (pgdogdev/pgdog#1682).
#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_reset_all_in_a_batch_of_sets_keeps_the_connection() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 1)).await;
    let client = proxy.client().await;

    client.batch_execute("RESET ALL; RESET ROLE").await.unwrap();
    client.batch_execute("SELECT 1").await.unwrap();
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_notification_reaches_the_client_listening_for_it() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 10)).await;
    let (_listener, mut notifications) = proxy.listening("proxied").await;

    let notifier = proxy.client().await;
    notifier
        .batch_execute("NOTIFY proxied, 'hello'")
        .await
        .unwrap();

    let got = tokio::time::timeout(Duration::from_secs(5), notifications.recv()).await;
    assert_eq!(
        got.expect("a notification").unwrap(),
        ("proxied".to_string(), "hello".to_string())
    );

    // PgDog sends it on again as SQL of its own, quoted anew.
    notifier
        .batch_execute("NOTIFY proxied, 'it''s'")
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), notifications.recv()).await;
    assert_eq!(got.expect("a quoted notification").unwrap().1, "it's");
}

/// PgDog listens for its clients on a server connection of its own. When the
/// server ends it, PgDog reconnects and listens again.
#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn listening_outlives_the_loss_of_pgdogs_listen_connection() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_listen_lost").await;
    let proxy = Proxy::start(&server.slice(&dbname, 10)).await;
    let (_listener, mut notifications) = proxy.listening("recovering").await;
    let notifier = proxy.client().await;
    let notified = |payload: &'static str| {
        let notifier = &notifier;
        async move {
            notifier
                .batch_execute(&format!("NOTIFY recovering, '{payload}'"))
                .await
                .unwrap();
        }
    };
    notified("before").await;
    let got = tokio::time::timeout(Duration::from_secs(5), notifications.recv()).await;
    assert_eq!(got.expect("a notification").unwrap().1, "before");

    let direct = &server.direct(&server.dbname).await;
    let dbname = &dbname;
    // PgDog's LISTEN connections, but `except`.
    let listen_connections = |except: i32| async move {
        direct
            .query(
                "select pid from pg_stat_activity where datname = $1 \
                 and application_name = 'PgDog Pub/Sub Listener' and pid <> $2",
                &[dbname, &except],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<_, i32>(0))
            .collect::<Vec<_>>()
    };
    let lost = match listen_connections(0).await[..] {
        [pid] => pid,
        ref pids => panic!("expected one LISTEN connection, got {pids:?}"),
    };
    direct
        .execute("select pg_terminate_backend($1)", &[&lost])
        .await
        .unwrap();
    eventually("PgDog has a new LISTEN connection", || async move {
        !listen_connections(lost).await.is_empty()
    })
    .await;

    notified("after").await;
    let got = tokio::time::timeout(Duration::from_secs(5), notifications.recv()).await;
    assert_eq!(got.expect("a notification").unwrap().1, "after");
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_cancelled_query_stops_on_the_server() {
    let server = server();
    let proxy = Proxy::start(&server.slice(&server.dbname, 10)).await;
    let client = proxy.client().await;
    let token = client.cancel_token();

    let query = tokio::spawn(async move { client.simple_query("select pg_sleep(30)").await });
    let direct = &server.direct(&server.dbname).await;
    eventually("the query runs on the server", || async move {
        let running: i64 = direct
            .query_one(
                "select count(*) from pg_stat_activity \
                 where state = 'active' and query = 'select pg_sleep(30)'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        running > 0
    })
    .await;
    token.cancel_query(NoTls).await.unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), query)
        .await
        .expect("the query to stop")
        .unwrap();
    assert_eq!(
        result.expect_err("a cancelled query").code(),
        Some(&SqlState::QUERY_CANCELED)
    );
}

#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_client_holding_an_advisory_lock_keeps_it() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_lock").await;
    // A pool of 2: a pins one server connection while it holds the lock.
    let proxy = Proxy::start(&server.slice(&dbname, 3)).await;
    let a = proxy.client().await;
    let b = proxy.client().await;

    a.query_one("select pg_advisory_lock(4242)", &[])
        .await
        .unwrap();
    let got: bool = b
        .query_one("select pg_try_advisory_lock(4242)", &[])
        .await
        .unwrap()
        .get(0);

    assert!(!got, "b took the lock a holds");
}

/// PgDog #1407 reports a session advisory lock staying on a pooled server
/// connection when its client dies holding it; with this config it does not.
#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_lock_is_released_when_its_client_dies() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_lock_crash").await;
    let proxy = Proxy::start(&server.slice(&dbname, 1)).await;
    let (a, connection) = tokio_postgres::connect(&proxy.conn(), NoTls).await.unwrap();
    let connection = tokio::spawn(connection);
    a.query_one("select pg_advisory_lock(4343)", &[])
        .await
        .unwrap();

    // Gone without a Terminate, as a killed process goes.
    connection.abort();
    drop(a);

    let direct = &server.direct(&dbname).await;
    eventually("the dead client's lock is released", || async move {
        let held: i64 = direct
            .query_one(
                "select count(*) from pg_locks where locktype = 'advisory' and objid = 4343",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        held == 0
    })
    .await;
}

/// A write whose client dies after Execute and Flush, before Sync, is rolled
/// back: PgDog once committed it (pgdogdev/pgdog#1621).
#[tokio::test]
#[ignore = "needs a Postgres server: set ENCORE_INFRA_PROXY_TEST_PG"]
async fn a_write_whose_client_dies_before_sync_is_rolled_back() {
    let server = server();
    let dbname = server.fresh_database("infra_proxy_half_sent").await;
    let direct = server.direct(&dbname).await;
    direct
        .batch_execute("CREATE TABLE marks (id int)")
        .await
        .unwrap();
    let proxy = Proxy::start(&server.slice(&dbname, 1)).await;

    let mut stream = TcpStream::connect(("127.0.0.1", proxy.port)).await.unwrap();
    let mut buf = BytesMut::new();
    frontend::startup_message([("user", "encore"), ("database", "app")], &mut buf).unwrap();
    stream.write_all(&buf).await.unwrap();
    read_until(&mut stream, b'Z').await;

    // An implicit transaction that Postgres rolls back if the client leaves
    // before Sync.
    let mut buf = BytesMut::new();
    frontend::parse("", "insert into marks values (1)", [], &mut buf).unwrap();
    frontend::bind(
        "",
        "",
        [],
        Vec::<Option<Vec<u8>>>::new(),
        |_, _| unreachable!(),
        [],
        &mut buf,
    )
    .map_err(|_| "bind")
    .unwrap();
    frontend::execute("", 0, &mut buf).unwrap();
    frontend::flush(&mut buf);
    stream.write_all(&buf).await.unwrap();
    read_until(&mut stream, b'C').await;
    drop(stream);
    // Done with once PgDog has put its server connection back, idle.
    let direct = &direct;
    let dbname = &dbname;
    eventually("the server connection is idle again", || async move {
        let busy: i64 = direct
            .query_one(
                "select count(*) from pg_stat_activity where datname = $1 \
                 and backend_type = 'client backend' and pid <> pg_backend_pid() \
                 and state <> 'idle'",
                &[dbname],
            )
            .await
            .unwrap()
            .get(0);
        busy == 0
    })
    .await;

    let rows: i64 = direct
        .query_one("select count(*) from marks", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, 0, "the half-sent insert was committed");
}

/// Wait until `check` holds, failing after 5 s.
async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Read messages until one tagged `tag`, failing on an ErrorResponse.
async fn read_until(stream: &mut TcpStream, tag: u8) {
    loop {
        let got = stream.read_u8().await.unwrap();
        let len = stream.read_u32().await.unwrap() as usize;
        let mut body = vec![0; len - 4];
        stream.read_exact(&mut body).await.unwrap();
        assert_ne!(
            got,
            b'E',
            "the server refused: {:?}",
            String::from_utf8_lossy(&body)
        );
        if got == tag {
            return;
        }
    }
}
