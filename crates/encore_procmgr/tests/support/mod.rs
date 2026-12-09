use encore_procmgr::CommandSpec;
use std::path::Path;
use std::time::Duration;

pub const HOME_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

pub fn fixture(role: &str, output: &Path) -> CommandSpec {
    let mut command = CommandSpec::new(
        std::env::current_exe().unwrap().to_str().unwrap(),
        [
            "--exact",
            "support::process_fixture",
            "--ignored",
            "--nocapture",
        ],
    );
    command
        .env
        .insert("ENCORE_FIXTURE_ROLE".into(), role.into());
    command.env.insert(
        "ENCORE_FIXTURE_OUTPUT".into(),
        output.to_str().unwrap().into(),
    );
    command
}

#[test]
#[ignore = "subprocess fixture; invoked by integration tests"]
fn process_fixture() {
    let Ok(role) = std::env::var("ENCORE_FIXTURE_ROLE") else {
        return;
    };
    let output = std::env::var_os("ENCORE_FIXTURE_OUTPUT").unwrap();
    match role.as_str() {
        "env" => {
            let values = ["PATH", HOME_VAR, "ENCORE_TEST_MARKER"]
                .map(|key| std::env::var(key).unwrap_or_else(|_| "UNSET".into()));
            std::fs::write(output, format!("{}\n", values.join("\n"))).unwrap();
        }
        "leaf" => {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            std::fs::write(output, listener.local_addr().unwrap().port().to_string()).unwrap();
            // Bound orphan lifetime if the manager fails to clean up the tree.
            std::thread::sleep(Duration::from_secs(60));
            drop(listener);
        }
        "wrapper" => {
            // Spawn normally so the leaf inherits the manager's process group
            // or Windows job. The fixture itself must not perform tree cleanup.
            let mut leaf = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "support::process_fixture",
                    "--ignored",
                    "--nocapture",
                ])
                .env("ENCORE_FIXTURE_ROLE", "leaf")
                .spawn()
                .unwrap();
            assert!(leaf.wait().unwrap().success());
        }
        _ => panic!("unknown fixture role: {role}"),
    }
}
