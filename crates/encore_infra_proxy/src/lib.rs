//! The infra proxy: the one process in a container that holds its SQL
//! credentials, and the pool of server connections its services share.
//!
//! It embeds PgDog ([`pgdog::embed`]) in transaction mode. Services reach
//! their databases through it: their slices point every SQL cluster at its
//! listener with the placeholder role `encore`, which it trusts, since its
//! clients are on loopback. A client's `database` names an Encore database.
//! PgDog lends the client one of that database's server connections per
//! transaction, and dials the server as the database's role, with the TLS
//! settings and client certificate from the proxy's slice, and the role's
//! password, or a Google Cloud IAM access token it fetches itself.
//!
//! Between transactions a client holds no server connection, so the idle
//! connections in the services' own pools cost the server nothing. PgDog keeps
//! what a session would otherwise lose: it re-prepares named statements on
//! whichever server connection a client gets, replays the client's `SET`s,
//! fans out `LISTEN`, and pins a client to its server connection while it holds
//! an advisory lock.
//!
//! [`pgdog_config`] turns the slice into PgDog's config; the binary serves it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use encore_runtimecfg::pb;
use encore_runtimecfg::slice::{PLACEHOLDER_SQL_PASSWORD, PLACEHOLDER_SQL_USERNAME};
use encore_sqlproxy::{Auth, Tls};
use pgdog::embed::pgdog_config::users::Users;
use pgdog::embed::pgdog_config::{Config, ConfigAndUsers};
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

/// How long clients get to finish their transactions once the proxy is told
/// to stop. The supervisor stops it after the services, its clients, so there
/// is rarely anything left to wait for.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// How many notifications may be queued for `LISTEN` clients. Setting it is
/// what turns on PgDog's `LISTEN`/`NOTIFY` support in transaction mode, which
/// holds one server connection per database outside its pool.
const PUB_SUB_CHANNEL_SIZE: usize = 4_096;

/// PgDog's config for the SQL databases `cfg` describes.
///
/// PgDog reads TLS certificates and keys from files, so the servers' CAs and
/// the roles' client certificates are written under `files`: an existing
/// directory only the proxy can reach, which PgDog reads them from. Fails if a
/// credential cannot be resolved: the config is wrong, and no restart would fix
/// it. A database without configured access is skipped.
pub fn pgdog_config(cfg: &pb::RuntimeConfig, files: &Path) -> anyhow::Result<ConfigAndUsers> {
    let infra = cfg.infra.clone().unwrap_or_default();
    let clusters = infra.resources.unwrap_or_default().sql_clusters;
    let creds = infra.credentials.unwrap_or_default();
    let resolve = |data: &pb::SecretData| -> anyhow::Result<Vec<u8>> {
        Ok(encore_runtimecfg::secretdata::resolve(data)?)
    };

    let mut databases = Vec::new();
    let mut users = Vec::new();
    for cluster in &clusters {
        let Some(server) = encore_sqlproxy::primary_server(cluster) else {
            tracing::warn!(cluster = %cluster.rid, "the cluster has no primary server; skipping it");
            continue;
        };
        for db in &cluster.databases {
            let name = &db.encore_name;
            let context = || format!("database {name:?}");
            let Some(target) =
                encore_sqlproxy::target(server, db, &creds, &resolve).with_context(context)?
            else {
                continue;
            };
            let mut routes = vec![(name.clone(), target)];
            if let Some(replica) = encore_sqlproxy::read_only_server(cluster)
                && let Some(pool) = encore_sqlproxy::replica_pool(db)
            {
                let target = encore_sqlproxy::pool_target(replica, db, pool, &creds, &resolve)
                    .with_context(context)?;
                routes.push((encore_sqlproxy::replica_name(name), target));
            }
            for (name, target) in routes {
                anyhow::ensure!(
                    !target.is_unix_socket(),
                    "database {name:?}: its server is the Unix socket {}, and the infra proxy \
                 reaches servers over TCP only",
                    target.host
                );

                let dir = files.join(format!("db-{}", databases.len()));
                let mut database = json!({
                    "name": name,
                    "host": target.host,
                    "port": target.port,
                    "database_name": target.dbname,
                    "min_pool_size": target.pool.min_conns,
                });
                // The database's budget covers the pool and PgDog's own `LISTEN`
                // connection; a budget of 1 still gets a pool of 1.
                if target.pool.max_conns > 0 {
                    database["pool_size"] = json!(target.pool.max_conns.saturating_sub(1).max(1));
                }
                let tls = server_tls(target.tls.as_ref(), target.auth == Auth::GcpIam, &dir)
                    .with_context(context)?;
                merge(&mut database, tls);
                databases.push(database);

                let mut user = json!({
                    "name": PLACEHOLDER_SQL_USERNAME,
                    "database": name,
                    // PgDog trusts the client, but refuses a user with no password.
                    "password": PLACEHOLDER_SQL_PASSWORD,
                    "server_user": target.user,
                });
                match &target.auth {
                    Auth::Password(Some(password)) => {
                        let password = String::from_utf8(password.clone()).with_context(|| {
                            format!("database {name:?}: the role's password is not UTF-8")
                        })?;
                        user["server_password"] = json!(password);
                    }
                    Auth::Password(None) => {}
                    // PgDog fetches the token and keeps it fresh. A token is
                    // only accepted over TLS, and PgDog's own check of that looks
                    // at its global setting, not the database's.
                    Auth::GcpIam => {
                        anyhow::ensure!(
                            target.tls.is_some(),
                            "database {name:?}: its role authenticates with Google Cloud IAM, which \
                         takes TLS, and its server has no TLS config"
                        );
                        user["server_auth"] = json!("gcp_iam");
                    }
                }
                users.push(user);
            }
        }
    }

    let config = json!({
        "general": {
            "auth_type": "trust",
            "pooler_mode": "transaction",
            // Detects session advisory locks and pins their clients; without
            // it, a lock stays on a server connection other clients then get.
            "query_parser": "session_control_and_locks",
            "pub_sub_channel_size": PUB_SUB_CHANNEL_SIZE,
            "shutdown_timeout": SHUTDOWN_TIMEOUT.as_millis() as u64,
        },
        // Gives up on a server connection whose server is gone, as the SDK
        // does; the system's defaults take two hours.
        "tcp": {
            "keepalive": true,
            "time": encore_sqlproxy::KEEPALIVE_IDLE.as_millis() as u64,
            "interval": encore_sqlproxy::KEEPALIVE_INTERVAL.as_millis() as u64,
            "retries": encore_sqlproxy::KEEPALIVE_RETRIES,
        },
        "databases": databases,
    });
    let config: Config = serde_json::from_value(config).context("building PgDog's config")?;
    let users: Users =
        serde_json::from_value(json!({ "users": users })).context("building PgDog's users")?;
    Ok(ConfigAndUsers {
        config,
        users,
        ..Default::default()
    })
}

/// PgDog's TLS settings for a server `tls` describes, with its certificates
/// written under `dir`.
///
/// With a CA, TLS is required, and the server is verified against the CA, and
/// its host name too, unless the config turns those off. Without one, TLS is
/// used when the server offers it, unverified, as libpq's `sslmode=prefer`.
/// The SDK verifies such a server against the system's roots, but that guards
/// nothing: whoever could present a false certificate can as well decline TLS,
/// and both fall back to plain text. A config that says TLS is
/// [`required`](Tls::required) requires it without a CA too, as libpq's
/// `sslmode=require`.
///
/// A role that sends a `token` rather than a password never falls back: the
/// token is a credential to more than this database, and whoever is handed it
/// can log in with it. So without a CA its server is verified against the
/// system's roots, which is where PgDog looks then. Only a config that turns
/// CA validation off has the token sent to a server nothing vouches for.
fn server_tls(tls: Option<&Tls>, token: bool, dir: &Path) -> anyhow::Result<Value> {
    let Some(tls) = tls else {
        return Ok(json!({ "tls_verify": "disabled" }));
    };
    let mode = match (&tls.server_ca, tls.verify_ca, tls.verify_hostname) {
        (Some(_), true, true) => "verify_full",
        (Some(_), true, false) => "verify_ca",
        (Some(_), false, _) => "require",
        (None, true, true) if token => "verify_full",
        (None, true, false) if token => "verify_ca",
        (None, _, _) if token || tls.required => "require",
        (None, _, _) => "prefer",
    };
    let mut out = json!({ "tls_verify": mode });
    // Only a CA the server is verified against: PgDog loads one whenever it
    // builds a connector.
    if let (Some(ca), true) = (&tls.server_ca, tls.verify_ca) {
        let path = write_private(dir, "server-ca.pem", ca.as_bytes())?;
        out["tls_server_ca_certificate"] = json!(path);
    }
    if let Some(identity) = &tls.client_identity {
        let cert = write_private(dir, "client-cert.pem", identity.cert.as_bytes())?;
        let key = write_private(dir, "client-key.pem", &identity.key)?;
        out["tls_server_certificate"] = json!(cert);
        out["tls_server_private_key"] = json!(key);
    }
    Ok(out)
}

/// Write `contents` to the new file `dir/name`, readable by this user only.
/// `dir` is created if missing, inside the private directory it is part of.
fn write_private(dir: &Path, name: &str, contents: &[u8]) -> anyhow::Result<PathBuf> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    match builder.create(dir) {
        Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(err).with_context(|| format!("creating {}", dir.display()));
        }
        _ => {}
    }

    let path = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Add `extra`'s fields to the object `into`.
fn merge(into: &mut Value, extra: Value) {
    if let (Value::Object(into), Value::Object(extra)) = (into, extra) {
        into.extend(extra);
    }
}
