//! `encore run`: what `encore check` leaves out, as a one-shot boot. An edit
//! to the source reaches the running app, in every language, as do an edit
//! to a config's file and one to code the app's services share, and the app
//! stays open after a JSON stream ends, until `encore run stop`. A service stopped,
//! for a reload, as the run quits or as the app stops, answers the requests it
//! has in flight first.

use std::process::Command;
use std::thread::JoinHandle;

use encore_smoke_tests::expect::normalize;
use encore_smoke_tests::smoketest;
use encore_smoke_tests::util::{App, TestCommand, answers};

smoketest!(reload_go, "conformance/basics/go", |app, cmd| {
    reload(app, cmd, "basics/main.go")
});
smoketest!(reload_ts, "conformance/basics/ts", |app, cmd| {
    reload(app, cmd, "basics/index.ts")
});
smoketest!(reload_py, "conformance/basics/py", |app, cmd| {
    reload(app, cmd, "basics/main.py")
});
smoketest!(reload_rs, "conformance/basics/rs", |app, cmd| {
    reload(app, cmd, "basics/src/main.rs")
});

/// Runs a `basics` app, changes what it answers for a user it doesn't have
/// in `file`, and expects the running app to answer with the change.
fn reload(app: App, mut cmd: TestCommand, file: &str) {
    let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
    let nobody = format!("{}/users/nobody", run.gateway());
    answers(&nobody, r#"{"error":"user not found"}"#);

    app.edit(file, "user not found", "no such user");
    run.reloaded();
    answers(&nobody, r#"{"error":"no such user"}"#);

    let (status, _) = run.interrupt();
    assert!(status.success(), "encore run exited with {status}");
}

smoketest!(
    shared_code_go,
    "conformance/layout/go",
    under: "Jane Doé",
    |app, cmd| shared_code(app, cmd, "shared lib/words.go")
);
smoketest!(
    shared_code_ts,
    "conformance/layout/ts",
    under: "Jane Doé",
    |app, cmd| shared_code(app, cmd, "shared lib/words.ts")
);
smoketest!(
    shared_code_py,
    "conformance/layout/py",
    under: "Jane Doé",
    |app, cmd| shared_code(app, cmd, "shared lib/words/__init__.py")
);
smoketest!(
    shared_code_rs,
    "conformance/layout/rs",
    under: "Jane Doé",
    |app, cmd| shared_code(app, cmd, "shared lib/src/lib.rs")
);

/// Runs a `layout` app, from a directory whose path has a space and a letter
/// beyond ASCII, changes the words of the app's shared code, in `file`,
/// outside the service's directory, and expects the running app to answer
/// with the change: the shared code is watched as the service's own is.
fn shared_code(app: App, mut cmd: TestCommand, file: &str) {
    let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
    let grace = format!("{}/hello/grace", run.gateway());
    answers(&grace, r#"{"message":"Hello, grace!"}"#);

    app.edit(file, "Hello, ", "Hi, ");
    run.reloaded();
    answers(&grace, r#"{"message":"Hi, grace!"}"#);

    let (status, _) = run.interrupt();
    assert!(status.success(), "encore run exited with {status}");
}

smoketest!(config_changes_go, "conformance/config/go", |app, cmd| {
    config_changes(app, cmd)
});
smoketest!(config_changes_ts, "conformance/config/ts", |app, cmd| {
    config_changes(app, cmd)
});
smoketest!(config_changes_py, "conformance/config/py", |app, cmd| {
    config_changes(app, cmd)
});
smoketest!(config_changes_rs, "conformance/config/rs", |app, cmd| {
    config_changes(app, cmd)
});

/// Runs a `config` app, changes its greeting in the config's file, and
/// expects the running app to read the new value, without a rebuild, and its
/// change listener to have been told of it.
fn config_changes(app: App, mut cmd: TestCommand) {
    app.command()
        .args(["secret", "set", "configs.ApiKey"])
        .stdin("s3cret")
        .stdout();
    let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
    let gateway = run.gateway();
    let (settings, changed) = (
        format!("{gateway}/settings"),
        format!("{gateway}/settings/changed"),
    );
    let settings_with = |greeting: &str| {
        format!(
            r#"{{"api_key":"s3cret","feature":{{"enabled":true,"level":1}},"greeting":"{greeting}","max_items":30,"motto":null,"tags":["a","b"],"timeout_seconds":90}}"#
        )
    };
    answers(&settings, &settings_with("hello"));
    answers(&changed, r#"{"greeting":null}"#);

    app.edit(
        "configs/settings.config.toml",
        r#"greeting = "hello""#,
        r#"greeting = "hi""#,
    );
    answers(&settings, &settings_with("hi"));
    answers(&changed, r#"{"greeting":"hi"}"#);

    let (status, _) = run.interrupt();
    assert!(status.success(), "encore run exited with {status}");
}

// No terminal or log follower remains to ask for a rebuild. The daemon
// keeps the selected services and watches for changes on their behalf.
smoketest!(
    background_reload,
    "conformance/basics/go",
    |app, mut cmd| {
        cmd.args(["run", "-d", "--port", "0"]).stdout();
        let status = || -> serde_json::Value {
            serde_json::from_str(&app.command().args(["status", "--json"]).stdout()).unwrap()
        };
        let running = status();
        assert_eq!(running["clients"][0]["name"], "encore run -d");
        let gateway = running["gateways"]["api"].as_str().unwrap();
        let nobody = format!("{gateway}/users/nobody");
        answers(&nobody, r#"{"error":"user not found"}"#);
        app.edit("basics/main.go", "user not found", "no such user");
        answers(&nobody, r#"{"error":"no such user"}"#);

        app.command().args(["run", "stop"]).stdout();
        assert_eq!(status()["open"], false);
    }
);

smoketest!(
    session_outlives_run,
    "conformance/basics/go",
    |app, mut cmd| {
        let status = || -> serde_json::Value {
            serde_json::from_str(&app.command().args(["status", "--json"]).stdout()).unwrap()
        };

        let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
        run.gateway();
        assert_eq!(status()["open"], true);
        assert_eq!(status()["clients"][0]["name"], "encore run");

        // Quitting detaches: the app stays open, with no one attached.
        let (exit, _) = run.interrupt();
        assert!(exit.success(), "encore run exited with {exit}");
        assert_eq!(status()["open"], true);
        assert_eq!(status()["clients"], serde_json::json!([]));

        app.command().args(["run", "stop"]).stdout();
        assert_eq!(status()["open"], false);
    }
);

smoketest!(drains_on_reload_go, "conformance/basics/go", |app, cmd| {
    drains_on_reload(app, cmd, "basics/main.go")
});
smoketest!(drains_on_reload_ts, "conformance/basics/ts", |app, cmd| {
    drains_on_reload(app, cmd, "basics/index.ts")
});
smoketest!(drains_on_reload_py, "conformance/basics/py", |app, cmd| {
    drains_on_reload(app, cmd, "basics/main.py")
});
smoketest!(drains_on_reload_rs, "conformance/basics/rs", |app, cmd| {
    drains_on_reload(app, cmd, "basics/src/main.rs")
});

/// Runs a `basics` app with a request in flight, changes `file`, and expects
/// the process the edit replaces to answer the request as it stops, and the
/// new one to serve what came after.
fn drains_on_reload(app: App, mut cmd: TestCommand, file: &str) {
    let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
    let gateway = run.gateway();
    let request = in_flight(&gateway, "r1");

    app.edit(file, "user not found", "no such user");
    run.reloaded();
    assert_eq!(answered(request), stopped("r1"));
    answers(
        &format!("{gateway}/users/nobody"),
        r#"{"error":"no such user"}"#,
    );

    let (status, _) = run.interrupt();
    assert!(status.success(), "encore run exited with {status}");
}

smoketest!(drains_on_stop_go, "conformance/basics/go", |app, cmd| {
    drains_on_stop(app, cmd)
});
smoketest!(drains_on_stop_ts, "conformance/basics/ts", |app, cmd| {
    drains_on_stop(app, cmd)
});
smoketest!(drains_on_stop_py, "conformance/basics/py", |app, cmd| {
    drains_on_stop(app, cmd)
});
smoketest!(drains_on_stop_rs, "conformance/basics/rs", |app, cmd| {
    drains_on_stop(app, cmd)
});

/// Runs a `basics` app with a request in flight and quits the run, which
/// stops the app's services but leaves the app open; then, with another
/// request in flight on the service it starts again, stops the app. Each
/// time, expects the service to answer its request as it stops.
fn drains_on_stop(app: App, mut cmd: TestCommand) {
    let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
    let gateway = run.gateway();
    let request = in_flight(&gateway, "r1");
    let (status, _) = run.interrupt();
    assert!(status.success(), "encore run exited with {status}");
    assert_eq!(answered(request), stopped("r1"));

    let request = in_flight(&gateway, "r2");
    app.command().args(["run", "stop"]).stdout();
    assert_eq!(answered(request), stopped("r2"));
}

/// Sends `POST /slow/{id}`, which the `basics` service holds until it is
/// asked to stop, and returns once the service has it: the request's body
/// and status, as [`answered`] reads them, when it is answered.
fn in_flight(gateway: &str, id: &str) -> JoinHandle<String> {
    let url = format!("{gateway}/slow/{id}");
    let request = {
        let url = url.clone();
        std::thread::spawn(move || {
            let output = Command::new("curl")
                .args(["-s", "-X", "POST", "-w", "\n%{http_code}\n", &url])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        })
    };
    answers(&url, r#"{"started":true}"#);
    request
}

/// What `POST /slow/{id}` answers, as [`answered`] reads it, once its
/// service is asked to stop.
fn stopped(id: &str) -> String {
    normalize(&format!(r#"{{"slow":"{id}","stopping":true}}"#)) + "200\n"
}

/// What the request [`in_flight`] sent was answered: its body, [normalized],
/// and its status, a line each.
///
/// [normalized]: normalize
fn answered(request: JoinHandle<String>) -> String {
    normalize(&request.join().unwrap())
}
