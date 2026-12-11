//! `encore check` on the fixture apps: each boots, and answers its
//! `check.txt` with its `check.expected`. They are the apps built on the
//! frameworks Encore supports, which the conformance apps leave out.

use encore_smoke_tests::expect_test::expect_file;
use encore_smoke_tests::util::repo_root;
use encore_smoke_tests::{check, smoketest};

check!(go_hello_world, "go/hello-world");
check!(go_api_framework, "go/api-framework");
check!(go_gateway, "go/gateway");

check!(ts_express_hello_world, "ts/express-hello-world");
check!(ts_api_framework, "ts/api-framework");

check!(py_fastapi_hello_world, "py/fastapi-hello-world");
check!(py_django_hello_world, "py/django-hello-world");
check!(py_gateway, "py/gateway");
check!(py_reqctx_propagation, "py/reqctx-propagation");

check!(rs_axum_hello_world, "rs/axum-hello-world");

// Encore installs the packages of the services it builds, but not of the
// frontends, which a developer installs by hand first.
smoketest!(
    multi_service_example,
    "multi/multi-service-example",
    |app, mut cmd| {
        app.run("bun", &["install", "--frozen-lockfile"], "nextjs");
        app.run("bun", &["install", "--frozen-lockfile"], "spa");
        let got = cmd.check("tests/multi/multi-service-example/check.txt");
        expect_file![repo_root().join("tests/multi/multi-service-example/check.expected")]
            .assert_eq(&got);
    }
);

// An app with no gateway refuses commands targeting a gateway as soon as the
// app is parsed, while commands targeting a service directly still succeed.
smoketest!(no_gateway, "go/hello-world", |app, mut cmd| {
    std::fs::remove_file(app.dir().join("encore.gateway.json")).unwrap();
    app.edit(
        "encore.service.json",
        r#""expose": [{ "gateway": "api", "path": "/{*rest}" }]"#,
        r#""expose": []"#,
    );
    let (stdout, stderr) = cmd.args(["check", "curl gateway://api/"]).failure();
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("the app declares no gateways"),
        "stderr:\n{stderr}"
    );

    let out = app
        .command()
        .args([
            "check",
            "--timeout",
            "600",
            "curl service://hello-world/ -f -s",
        ])
        .stdout();
    assert!(
        out.contains("=== [1/1] curl service://hello-world/ -f -s ==="),
        "stdout:\n{out}"
    );
    assert!(out.contains("Hello, Encore!"), "stdout:\n{out}");

    let out = app
        .command()
        .args([
            "check",
            "--timeout",
            "600",
            "--service",
            "hello-world",
            "curl / -f -s",
        ])
        .stdout();
    assert!(
        out.contains("=== [1/1] curl service://hello-world/ -f -s ==="),
        "stdout:\n{out}"
    );
    assert!(out.contains("Hello, Encore!"), "stdout:\n{out}");
});
