//! `encore postgres`: the commands on an app's local databases.

use encore_smoke_tests::smoketest;

// A database `[resources.postgres]` remaps is the developer's, on their server,
// and not on the cluster: the commands that would reach, migrate or reset it
// there say where it is instead, and `reset --all` passes it over.
smoketest!(
    a_remapped_database_is_left_alone,
    "conformance/basics/ts",
    |app, mut cmd| {
        std::fs::create_dir_all(app.dir().join(".encore")).unwrap();
        std::fs::write(
            app.dir().join(".encore/settings.toml"),
            r#"
[resources.postgres]
basics = "postgres://db.example.com:5432/basics_prod?user=app"
"#,
        )
        .unwrap();
        let remapped = "database \"basics\" is remapped to \
                        postgres://app@db.example.com:5432/basics_prod";

        let (_, err) = cmd.args(["postgres", "conn-uri", "-d", "basics"]).failure();
        assert!(err.contains(remapped), "{err}");
        let (_, err) = app
            .command()
            .args(["postgres", "query", "-d", "basics", "SELECT 1"])
            .failure();
        assert!(err.contains(remapped), "{err}");
        let (_, err) = app
            .command()
            .args(["postgres", "reset", "-d", "basics"])
            .failure();
        assert!(err.contains(remapped), "{err}");
        let (_, err) = app.command().args(["postgres", "proxy"]).failure();
        assert!(
            err.contains("all remapped, by [resources.postgres]"),
            "{err}"
        );
        // `--all` resets the others; with none, it says so.
        let (_, err) = app.command().args(["postgres", "reset", "--all"]).failure();
        assert!(
            err.contains("are remapped (by `[resources.postgres]`"),
            "{err}"
        );
    }
);

// An external cluster with `sslmode = "require"` is reached over TLS: the
// daemon opens each connection to it by asking for TLS, as a server that
// only accepts TLS wants. Before, it sent its login in plaintext.
smoketest!(
    an_external_cluster_that_requires_tls_is_asked_for_it,
    "conformance/basics/ts",
    |app, mut cmd| {
        let (host, openings) = record_openings();
        std::fs::create_dir_all(app.dir().join(".encore")).unwrap();
        std::fs::write(
            app.dir().join(".encore/settings.toml"),
            format!(
                r#"
[postgres]
default-driver = "shared"

[postgres.driver.shared]
type = "external"
host = "{host}"
sslmode = "require"
"#
            ),
        )
        .unwrap();

        // The stand-in turns TLS down, so the command fails, after asking.
        let (_, err) = cmd
            .args(["postgres", "query", "-d", "basics", "SELECT 1"])
            .failure();
        let openings = openings.lock().unwrap().clone();
        assert!(!openings.is_empty(), "never connected: {err}");
        assert!(openings.iter().all(|o| o == "tls"), "{openings:?}");
    }
);

// A database the app's team points elsewhere for Local on Encore Cloud is
// reached there, over TLS, as Encore v1 reached it, and not made on the
// cluster: `encore postgres` says where it is instead. Before, the daemon
// dropped the connection string, and the app was quietly given an empty local
// database.
smoketest!(
    a_database_pointed_elsewhere_on_encore_cloud_is_reached_there,
    "conformance/basics/ts",
    |app, mut cmd| {
        let (host, openings) = point_basics_elsewhere(&app);
        std::fs::write(
            app.dir().join("basics/query.ts"),
            r#"
import { Database } from "@encore.dev/sdk/storage/postgres";

const db = Database.named("basics");

try {
  await db.queryRow`SELECT 1`;
} catch {
  // The stand-in turns TLS down; only how it was reached counts.
}
"#,
        )
        .unwrap();

        let (_, err) = cmd
            .args(["postgres", "query", "-d", "basics", "SELECT 1"])
            .failure();
        assert!(
            err.contains(&format!(
                "database \"basics\" is remapped to postgres://app@{host}/basics by the app's \
                 external databases for Local on the Encore Platform"
            )),
            "{err}"
        );
        assert!(openings.lock().unwrap().is_empty(), "the daemon reached it");

        // What installs the app's packages, which exec doesn't.
        app.command().arg("check").stdout();
        app.command()
            .args(["exec", "--", "bun", "basics/query.ts"])
            .stdout();
        let openings = openings.lock().unwrap().clone();
        assert!(!openings.is_empty(), "the app never reached it");
        assert!(openings.iter().all(|o| o == "tls"), "{openings:?}");
    }
);

// `encore run`'s services reach it there too: each reads where the team points
// it as its process starts.
smoketest!(
    a_run_reaches_a_database_pointed_elsewhere_on_encore_cloud_there,
    "conformance/basics/ts",
    |app, mut cmd| {
        let (_, openings) = point_basics_elsewhere(&app);
        let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
        // What reads the user from the database. The stand-in turns TLS down,
        // so the request fails; only how the database was reached counts.
        let url = format!("{}/users/nobody", run.gateway());
        let _ = std::process::Command::new("curl")
            .args(["-s", "-m", "60", &url])
            .output()
            .unwrap();
        let openings = openings.lock().unwrap().clone();
        assert!(!openings.is_empty(), "the service never reached it");
        assert!(openings.iter().all(|o| o == "tls"), "{openings:?}");
        let (status, _) = run.interrupt();
        assert!(status.success(), "encore run exited with {status}");
    }
);

/// Links the app, and has Encore Cloud's values for it point its `basics`
/// database at a stand-in (see [`record_openings`]) for Local, as the last
/// fetch would have left them where the daemon caches them. Returns the
/// stand-in's `host:port` and how each connection to it opened.
fn point_basics_elsewhere(
    app: &encore_smoke_tests::util::App,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let (host, openings) = record_openings();
    std::fs::write(
        app.dir().join("encore.app.json"),
        r#"{"id": "smoke-cloud"}"#,
    )
    .unwrap();
    let cache = app.home().join("cache").join("secrets");
    std::fs::create_dir_all(&cache).unwrap();
    let connection_string = format!("postgresql://app:pw@{host}/basics");
    std::fs::write(
        cache.join("smoke-cloud.json"),
        serde_json::json!({
            "Synced": "2026-11-26T00:00:00Z",
            "Values": {
                "sqldb::basics": serde_json::json!({
                    "connection_string": connection_string,
                })
                .to_string(),
            },
        })
        .to_string(),
    )
    .unwrap();
    (host, openings)
}

/// A stand-in Postgres server at the returned `host:port`, recording how each
/// connection opens: `tls` for an SSLRequest, `plaintext` for anything else
/// (a login). It turns TLS down and closes the connection.
fn record_openings() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    // An SSLRequest is its length, 8, and then this code.
    const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let openings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = openings.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut first = [0u8; 8];
            if stream.read_exact(&mut first).is_err() {
                continue;
            }
            let opening = match first == SSL_REQUEST {
                true => "tls",
                false => "plaintext",
            };
            recorded.lock().unwrap().push(opening.to_string());
            let _ = stream.write_all(b"N");
        }
    });
    (host, openings)
}
