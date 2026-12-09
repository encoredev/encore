//! `encore exec`: a command run against the app's local run.

use encore_smoke_tests::smoketest;

// An `encore exec`'d command is a client of the app's run, as a system test
// is of its test session: it calls the run's services, which start on its
// first call, and uses the run's own database, bucket, broker and Redis, so
// that what it writes the service reads, what the service writes it reads,
// and what it publishes the service's subscription handles. Nothing runs
// before the command: exec opens the run.
smoketest!(
    a_command_calls_the_services_and_shares_their_infrastructure,
    "conformance/basics/ts",
    |app, mut cmd| {
        std::fs::write(
            app.dir().join("basics/drive.ts"),
            r#"
import { Topic } from "@encore.dev/sdk/pubsub";
import { fetch } from "@encore.dev/sdk/clients";
import { service } from "@encore.dev/sdk/env";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";

const basics = service("basics").url;
const db = Database.named("basics");
const files = Bucket.named("files");
const events = Topic.named<{ id: string }>("events");
const cache = RedisDatabase.named("cache");

// The service writes a row, which the command reads.
let res = await fetch(`${basics}/users/ada`, { method: "POST" });
console.log(`call: ${res.status}`);
const user = await db.queryRow`SELECT name FROM users WHERE name = 'ada'`;
console.log(`database: ${user?.name}`);

// The command stores an object, which the service reads.
await files.upload("note.txt", Buffer.from("stored by exec"));
res = await fetch(`${basics}/files/note.txt`);
console.log(`bucket: ${await res.text()}`);

// The command counts once, the service once more.
const mine = await cache.string.incr("counter", 1);
res = await fetch(`${basics}/counter`, { method: "POST" });
console.log(`redis: ${mine} then ${(await res.json()).count}`);

// The command publishes, and the service's subscription records it.
await events.publish({ id: "from-exec" });
let received = 0;
for (let i = 0; i < 300 && received !== 200; i++) {
  res = await fetch(`${basics}/events/from-exec`);
  received = res.status;
  await res.arrayBuffer();
  if (received !== 200) await new Promise((r) => setTimeout(r, 100));
}
console.log(`pubsub: ${received}`);
"#,
        )
        .unwrap();
        // What installs the app's packages, which exec doesn't.
        app.command().arg("check").stdout();
        let out = cmd.args(["exec", "--", "bun", "basics/drive.ts"]).stdout();
        for line in [
            "call: 200",
            "database: ada",
            "bucket: stored by exec",
            "redis: 1 then 2",
            "pubsub: 200",
        ] {
            assert!(out.contains(line), "no {line:?} in:\n{out}");
        }
    }
);

// A database `[resources.postgres]` remaps is reached where it is remapped to by
// an `encore exec`'d command, as by `encore run`'s services. Here that is a
// port nothing listens on, so the command's query fails to connect, where on
// a copy of the database on the local cluster it would succeed.
smoketest!(
    a_remapped_database_is_reached_where_it_is_remapped_to,
    "conformance/basics/ts",
    |app, mut cmd| {
        let write = |path: &str, content: &str| {
            std::fs::write(app.dir().join(path), content).unwrap();
        };
        std::fs::create_dir_all(app.dir().join(".encore")).unwrap();
        write(
            ".encore/settings.toml",
            r#"
[resources.postgres]
basics = "postgres://127.0.0.1:1/basics"
"#,
        );
        write(
            "basics/query.ts",
            r#"
import { Database } from "@encore.dev/sdk/storage/postgres";

const db = Database.named("basics");

try {
  await db.queryRow`SELECT 1`;
  console.log("reached the local cluster");
} catch (err: any) {
  console.log(`failed: ${err.code}`);
}
"#,
        );
        // What installs the app's packages, which exec doesn't.
        app.command().arg("check").stdout();
        let out = cmd.args(["exec", "--", "bun", "basics/query.ts"]).stdout();
        assert!(out.contains("failed: connection_failure"), "{out}");
    }
);

// A remapped S3 bucket's `access_key_id=$NAME` is resolved in the exec'd
// command's environment, where `encore exec` was run, not in the daemon's,
// which doesn't have it here. A stand-in for S3 records the key id each
// request is signed with.
smoketest!(
    a_remapped_buckets_access_key_id_is_read_from_the_commands_environment,
    "conformance/basics/ts",
    |app, mut cmd| {
        let (endpoint, signed_by) = record_s3_key_ids();
        let write = |path: &str, content: &str| {
            std::fs::write(app.dir().join(path), content).unwrap();
        };
        std::fs::create_dir_all(app.dir().join(".encore")).unwrap();
        write(
            ".encore/settings.toml",
            &format!(
                r#"
[resources.objects]
files = "s3://files?region=us-east-1&endpoint={endpoint}&access_key_id=$SMOKE_S3_KEY_ID&secret_access_key=$SMOKE_S3_SECRET"
"#
            ),
        );
        write(
            "basics/exists.ts",
            r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";

const files = Bucket.named("files");

try {
  await files.exists("readme.txt");
} catch {
  // The stand-in answers no request well; only how it was signed counts.
}
"#,
        );
        // What installs the app's packages, which exec doesn't.
        app.command().arg("check").stdout();
        cmd.args(["exec", "--", "bun", "basics/exists.ts"])
            .env("SMOKE_S3_KEY_ID", "AKIASMOKETEST")
            .env("SMOKE_S3_SECRET", "smoke-secret")
            .stdout();
        let signed_by = signed_by.lock().unwrap().clone();
        assert!(!signed_by.is_empty(), "no request reached the stand-in");
        assert!(
            signed_by.iter().all(|id| id == "AKIASMOKETEST"),
            "{signed_by:?}"
        );
    }
);

/// Starts a stand-in for S3 on a port of its own, which answers every
/// request with a 403, which is not retried, and records the access key id
/// each is signed with. Returns its endpoint and the ids.
fn record_s3_key_ids() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let ids = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = ids.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                // Only the Authorization header has it: `Credential=<id>/...`.
                if let Some(rest) = line.split("Credential=").nth(1) {
                    let id = rest.split('/').next().unwrap_or_default();
                    recorded.lock().unwrap().push(id.to_string());
                }
                line.clear();
            }
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    (endpoint, ids)
}
