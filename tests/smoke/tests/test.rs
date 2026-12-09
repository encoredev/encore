//! `encore test`: each language's test runner, run as Encore runs it, each
//! test with infrastructure of its own. A count that drops means tests that
//! no longer run.

use encore_smoke_tests::expect_test::expect;
use encore_smoke_tests::smoketest;

smoketest!(go_hello_world, "go/hello-world", |_app, mut cmd| {
    expect![[r#"
        hello-world (go test): 2 tests, 0 failed, exit 0
    "#]]
    .assert_eq(&cmd.test_report());
});

smoketest!(
    py_fastapi_hello_world,
    "py/fastapi-hello-world",
    |_app, mut cmd| {
        expect![[r#"
            fastapi-hello-world (pytest): 24 tests, 0 failed, exit 0
        "#]]
        .assert_eq(&cmd.test_report());
    }
);

smoketest!(
    py_django_hello_world,
    "py/django-hello-world",
    |_app, mut cmd| {
        expect![[r#"
            django-hello-world (pytest): 3 tests, 0 failed, exit 0
        "#]]
        .assert_eq(&cmd.test_report());
    }
);

// Neither writes the JUnit `encore test --report-dir` collects (vitest, unless
// configured to; cargo test, not yet), so these count from their summaries.

smoketest!(
    ts_express_hello_world,
    "ts/express-hello-world",
    |_app, mut cmd| {
        let out = cmd.arg("test").stdout();
        // Vitest colours its summary on Windows, which it takes to have
        // colours whether or not its output is a terminal.
        let plain = regex::Regex::new("\x1b\\[[0-9;]*m")
            .unwrap()
            .replace_all(&out, "");
        assert!(plain.contains("Tests  5 passed (5)"), "{out}");
    }
);

// `[resources.*]` remaps are for `encore run`: a system test's database is
// its own, never the server the database is remapped to, which may be
// production's. Here that is a port nothing listens on, so the test, which
// writes to the database, passes only on its own.
smoketest!(
    ts_system_tests_keep_off_remapped_databases,
    "conformance/basics/ts",
    |app, mut cmd| {
        let write = |path: &str, content: &str| {
            let file = app.dir().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        };
        write(
            ".encore/settings.toml",
            r#"
[resources.postgres]
basics = "postgres://127.0.0.1:1/basics"
"#,
        );
        write(
            "systest/encore.systest.json",
            r#"{"test": {"type": "custom", "cmd": ["bun", "test"]}}"#,
        );
        write(
            "systest/users.test.ts",
            r#"
import { expect, test } from "bun:test";
import { Database } from "@encore.dev/sdk/storage/postgres";

const db = Database.named("basics");

// The first query waits for the test's Postgres to start, which takes
// longer than bun's default 5s on a Windows runner.
test("a system test writes to a database of its own", async () => {
  await db.exec`INSERT INTO users (name) VALUES (${"Ada"})`;
  const row = await db.queryRow`SELECT count(*)::int AS n FROM users WHERE name = ${"Ada"}`;
  expect(row!.n).toBe(1);
}, 60_000);
"#,
        );
        let out = cmd.args(["test", "--services", "kind(suite)"]).output();
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{printed}");
        assert!(printed.contains(" 1 pass"), "{printed}");
    }
);

smoketest!(
    rs_axum_hello_world,
    "rs/axum-hello-world",
    |_app, mut cmd| {
        let out = cmd.arg("test").stdout();
        assert!(
            out.contains("test result: ok. 51 passed; 0 failed"),
            "{out}"
        );
    }
);

// A TypeScript service without a `test` script in its `package.json` has no
// tests. With none to run anywhere, `encore test` fails, as a developer who
// typed it has likely left one out; `--pass-with-no-tests`, which Encore
// Cloud's test job passes, passes instead, and still writes a manifest.
smoketest!(
    ts_no_test_scripts_pass_with_no_tests,
    "conformance/basics/ts",
    |app, mut cmd| {
        let (_, stderr) = cmd.arg("test").failure();
        assert!(stderr.contains("--pass-with-no-tests"), "{stderr}");

        let dir = app.dir().join("test-report");
        let out = app
            .command()
            .args(["test", "--pass-with-no-tests", "--report-dir"])
            .arg(&dir)
            .output();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(stderr.contains("nothing to test"), "{stderr}");
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["services"], serde_json::json!([]), "{manifest}");
    }
);
