//! `encore clickhouse`: the app's local ClickHouse databases — a shell on
//! one, a connection string, and resetting them.

use std::process::Command;

use anyhow::anyhow;
use clap::{Subcommand, ValueEnum};
use encore_daemon_api as v3;

use crate::{api_error, daemon_api, find_app_root, runtime, workspace};

#[derive(Subcommand)]
pub enum ClickHouseCommands {
    /// Open an interactive shell for a ClickHouse database
    ///
    /// Runs `clickhouse client` as the superuser against the app's local
    /// ClickHouse server, starting the server and creating or migrating the
    /// database first if needed.
    Shell {
        /// Encore database name (optional when the app has only one)
        database: Option<String>,
        /// Infra namespace whose server to use (defaults to the app's namespace)
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// Print the connection URI for a ClickHouse database
    ///
    /// Prints `http://<user>:<password>@<host>:<port>/<database>`, using the
    /// session's ClickHouse proxy when the app is running, or the server
    /// directly otherwise.
    #[command(name = "conn-uri")]
    ConnUri {
        /// Encore database name (optional when the app has only one)
        database: Option<String>,
        /// Access level to connect with (defaults to superuser)
        #[arg(long, value_enum)]
        access: Option<Access>,
        /// Infra namespace whose server to use (defaults to the app's namespace)
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// Reset ClickHouse databases
    ///
    /// Drops the selected databases and recreates them from their migrations.
    /// All existing data in those databases is lost.
    Reset {
        /// Encore names of the databases to reset
        databases: Vec<String>,
        /// Reset all ClickHouse databases in the app
        #[arg(long, conflicts_with = "databases")]
        all: bool,
        /// Infra namespace whose server to use (defaults to the app's namespace)
        #[arg(short, long)]
        namespace: Option<String>,
    },
}

/// A level of access to a database.
#[derive(Clone, Copy, ValueEnum)]
pub enum Access {
    Read,
    Write,
    Admin,
}

pub fn run(cmd: ClickHouseCommands) -> anyhow::Result<()> {
    match cmd {
        ClickHouseCommands::Shell {
            database,
            namespace,
        } => shell(database, namespace),
        ClickHouseCommands::ConnUri {
            database,
            access,
            namespace,
        } => {
            let conn = connect(database, access, namespace)?;
            println!("{}", conn.url);
            Ok(())
        }
        ClickHouseCommands::Reset {
            databases,
            all,
            namespace,
        } => reset(databases, all, namespace),
    }
}

/// Asks the daemon to make the database ready and say how to reach it.
fn connect(
    database: Option<String>,
    access: Option<Access>,
    namespace: Option<String>,
) -> anyhow::Result<v3::ConnectClickHouseDatabaseResponse> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let access = match access {
        None => v3::ClickHouseAccess::CLICKHOUSE_ACCESS_UNSPECIFIED,
        Some(Access::Read) => v3::ClickHouseAccess::CLICKHOUSE_ACCESS_READ,
        Some(Access::Write) => v3::ClickHouseAccess::CLICKHOUSE_ACCESS_WRITE,
        Some(Access::Admin) => v3::ClickHouseAccess::CLICKHOUSE_ACCESS_ADMIN,
    };
    runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .clickhouse
            .connect(v3::ConnectClickHouseDatabaseRequest {
                workspace: workspace(&app_root, namespace),
                database: database.unwrap_or_default(),
                access: access.into(),
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("ClickHouseDatabases.Connect", err))?;
        anyhow::Ok(resp.into_owned())
    })
}

/// Hands control to `clickhouse client` on the database, as the superuser,
/// over the server's native protocol.
fn shell(database: Option<String>, namespace: Option<String>) -> anyhow::Result<()> {
    let conn = connect(database, None, namespace)?;
    let bin = crate::daemon::infra::clickhouse::native::binary_now().ok_or_else(|| {
        anyhow!(
            "could not find a ClickHouse binary to run `clickhouse client`: set {}, \
             install ClickHouse, or connect with your own client using {}",
            crate::daemon::infra::clickhouse::BIN_ENV,
            conn.url
        )
    })?;
    let mut cmd = Command::new(bin);
    cmd.arg("client")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(conn.native_port.to_string())
        .arg("--user")
        .arg(&conn.user)
        .arg("--database")
        .arg(&conn.database)
        // The password in the environment rather than the arguments, where
        // every user of the machine can read it.
        .env("CLICKHOUSE_PASSWORD", &conn.password);
    let err = encore_os::process::run_foreground(cmd);
    Err(anyhow!("could not run `clickhouse client`: {err}"))
}

fn reset(databases: Vec<String>, all: bool, namespace: Option<String>) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    let reset = runtime()?.block_on(async {
        let api = daemon_api(&socket_path).await?;
        let resp = api
            .clickhouse
            .reset(v3::ResetClickHouseDatabasesRequest {
                workspace: workspace(&app_root, namespace),
                databases,
                all,
                ..Default::default()
            })
            .await
            .map_err(|err| api_error("ClickHouseDatabases.Reset", err))?
            .into_owned();
        anyhow::Ok(resp.databases)
    })?;
    if reset.is_empty() {
        println!("this application has no ClickHouse databases");
    } else {
        println!("reset {}", reset.join(", "));
    }
    Ok(())
}
