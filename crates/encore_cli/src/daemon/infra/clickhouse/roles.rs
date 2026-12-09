//! The roles and users of a local ClickHouse server: the hierarchy of section
//! 1 of the design, as Postgres's (see
//! [`postgres::roles`](crate::daemon::infra::postgres::roles)).
//!
//! * `encore_reader`, `encore_writer` and `encore_admin` hold every
//!   database's role of their level; `encore_services` is held by every
//!   service's role, so what a migration grants it the services have.
//! * Each database has `db_<name>_reader` (`SELECT`, `SHOW`),
//!   `db_<name>_writer` (and `INSERT`, `ALTER UPDATE`, `ALTER DELETE`, which
//!   lightweight `DELETE` takes) and `db_<name>_admin` (`ALL`): the writer
//!   holds the reader, the admin the writer. A test instance of the database
//!   (`<name>__<instance>`) is granted to the same roles.
//! * Each service has a role `svc_<service>_role`, holding the database role
//!   of the level its code uses each database at, the highest the parser
//!   recorded, and `encore_services`. It logs in as the user `svc_<service>`,
//!   whose default role is that one. (The two are named apart: ClickHouse
//!   reads a grantee's name as a user's before a role's, so a role named as a
//!   user could not be granted anything.)
//! * `encore_app`, what `encore test` and `encore exec` processes log in as,
//!   holds every service's role.
//!
//! Users hold only roles: ClickHouse applies a user's own grants whatever
//! role it acts as. A service whose access was taken away keeps its user and
//! role; the role then holds nothing. A service role named as its user, as
//! an earlier version of Encore named them, is dropped.

use std::collections::{BTreeMap, BTreeSet};

use encore_clickhouse::{Value, quote_ident};
use encore_lib::metapb::click_house_database_usage::Operation;
use encore_parser::AppProto;

use super::{LOCAL_USER_PASSWORD, Server};
pub use crate::daemon::infra::postgres::roles::{
    APP, Access, AppAccess, DatabaseRoles, GLOBAL_ADMIN, GLOBAL_READER, GLOBAL_WRITER, SERVICES,
};

/// The user service `service` logs in as: `svc_<service>`, as Postgres's
/// role is named.
pub fn service_user_name(service: &str) -> String {
    crate::daemon::infra::postgres::roles::service_role(service)
}

/// The role of service `service`, which its user holds by default:
/// `svc_<service>_role`.
pub fn service_role(service: &str) -> String {
    format!("{}_role", service_user_name(service))
}

/// Which services use which of the app's ClickHouse databases, and at what
/// level, as the app's metadata records it. A service uses a database at the
/// highest level any of its uses records; a use that records none is a
/// writer's, as the database value itself is write access.
pub fn app_access(meta: &AppProto) -> AppAccess {
    let Some(resources) = meta.data.resources.as_ref() else {
        return AppAccess::default();
    };
    let databases = resources.clickhouse_databases.keys().cloned().collect();
    let services = resources
        .services
        .values()
        .map(|service| {
            let usage = service
                .def
                .as_ref()
                .and_then(|def| def.resource_usage.as_ref());
            (service.name.clone(), service_access(usage))
        })
        .collect();
    AppAccess {
        databases,
        services,
    }
}

/// The ClickHouse databases a service's `usage` records it using, each at
/// the highest level any of its uses records; a use that records none is a
/// writer's, as the database value itself is write access.
pub fn service_access(
    usage: Option<&encore_lib::metapb::ResourceUsage>,
) -> BTreeMap<String, Access> {
    let mut uses = BTreeMap::new();
    for db in usage
        .map(|u| u.clickhouse_databases.as_slice())
        .unwrap_or_default()
    {
        let recorded = db
            .records
            .iter()
            .flat_map(|record| record.operations())
            .filter_map(|op| match op {
                Operation::ReadAccess => Some(Access::Read),
                Operation::WriteAccess => Some(Access::Write),
                Operation::AdminAccess => Some(Access::Admin),
                Operation::Unknown => None,
            })
            .max()
            .unwrap_or(Access::Write);
        let level = uses.entry(db.database.clone()).or_insert(recorded);
        *level = (*level).max(recorded);
    }
    uses
}

/// What the role of each level is granted on a database, beside the role
/// below it.
fn privileges(access: Access) -> &'static str {
    match access {
        Access::Read => "SELECT, SHOW",
        Access::Write => "INSERT, ALTER UPDATE, ALTER DELETE",
        Access::Admin => "ALL",
    }
}

/// The statements that give the roles of the database `encore_name` what
/// they hold on its physical database `physical` (itself, or one of its
/// test instances), making the roles first.
pub fn database_statements(encore_name: &str, physical: &str) -> Vec<String> {
    let roles = DatabaseRoles::new(encore_name);
    let mut out = Vec::new();
    for access in [Access::Read, Access::Write, Access::Admin] {
        out.push(format!(
            "CREATE ROLE IF NOT EXISTS {}",
            quote_ident(roles.of(access))
        ));
    }
    for access in [Access::Read, Access::Write, Access::Admin] {
        out.push(format!(
            "GRANT {} ON {}.* TO {}",
            privileges(access),
            quote_ident(physical),
            quote_ident(roles.of(access))
        ));
    }
    out.push(format!(
        "GRANT {} TO {}",
        quote_ident(&roles.reader),
        quote_ident(&roles.writer)
    ));
    out.push(format!(
        "GRANT {} TO {}",
        quote_ident(&roles.writer),
        quote_ident(&roles.admin)
    ));
    out
}

/// Runs `statements`, in order, as the superuser.
pub(crate) async fn run(
    server: &Server,
    statements: &[String],
) -> Result<(), encore_clickhouse::Error> {
    let client = server.client();
    for sql in statements {
        client.exec(super::internal(sql.clone())).await?;
    }
    Ok(())
}

/// The roles each of `roles` holds, as the server has them.
async fn held(
    server: &Server,
    of: &str,
    names: &[String],
) -> Result<BTreeMap<String, BTreeSet<String>>, encore_clickhouse::Error> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if names.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT {of}, granted_role_name FROM system.role_grants WHERE has({{names:Array(String)}}, {of})"
    );
    let names = Value::Array(
        names
            .iter()
            .map(|n| Value::String(n.clone().into_bytes()))
            .collect(),
    );
    let rows = server
        .client()
        .query(super::internal(sql).param("names", &names))
        .await?
        .collect()
        .await?;
    for row in rows {
        if let [grantee, role] = row.as_slice() {
            out.entry(grantee.display_text())
                .or_default()
                .insert(role.display_text());
        }
    }
    Ok(out)
}

/// The service roles the server has: those that hold `encore_services`.
/// One named as an earlier version of Encore named them, `svc_<service>`
/// like its user, is told apart by not ending in `_role`.
async fn service_roles(server: &Server) -> Result<BTreeSet<String>, encore_clickhouse::Error> {
    let rows = server
        .client()
        .query(super::internal(format!(
            "SELECT role_name FROM system.role_grants \
             WHERE granted_role_name = '{SERVICES}' AND role_name LIKE 'svc\\_%'"
        )))
        .await?
        .collect()
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| row.into_iter().next())
        .map(|v| v.display_text())
        .collect())
}

/// Makes the server's roles and users what `access` says: the global roles,
/// each database's roles, each service's role holding what it uses, its
/// user, and `encore_app`. What a role holds that `access` doesn't say is
/// taken away, a service it doesn't name included, so `access` must be what
/// every user of the server needs together (see
/// [`claims`](crate::daemon::infra::postgres::claims)).
pub async fn ensure_app_roles(
    server: &Server,
    access: &AppAccess,
) -> Result<(), encore_clickhouse::Error> {
    let mut statements = Vec::new();
    for role in [GLOBAL_READER, GLOBAL_WRITER, GLOBAL_ADMIN, SERVICES] {
        statements.push(format!("CREATE ROLE IF NOT EXISTS {}", quote_ident(role)));
    }
    for db in &access.databases {
        let roles = DatabaseRoles::new(db);
        for level in [Access::Read, Access::Write, Access::Admin] {
            statements.push(format!(
                "CREATE ROLE IF NOT EXISTS {}",
                quote_ident(roles.of(level))
            ));
            statements.push(format!(
                "GRANT {} TO {}",
                quote_ident(roles.of(level)),
                quote_ident(level_global(level))
            ));
        }
    }
    // Each service's role and what it should hold, and its user.
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut logins: BTreeMap<String, String> = BTreeMap::new();
    for (service, uses) in &access.services {
        let role = service_role(service);
        statements.push(format!("CREATE ROLE IF NOT EXISTS {}", quote_ident(&role)));
        let holds = wanted.entry(role.clone()).or_default();
        holds.insert(SERVICES.to_string());
        for (db, level) in uses {
            if access.databases.contains(db) {
                holds.insert(DatabaseRoles::new(db).of(*level).to_string());
            }
        }
        logins.insert(service_user_name(service), role);
    }
    for user in logins.keys().chain(std::iter::once(&APP.to_string())) {
        statements.push(format!(
            "CREATE USER IF NOT EXISTS {} IDENTIFIED WITH sha256_password BY '{LOCAL_USER_PASSWORD}'",
            quote_ident(user)
        ));
    }
    run(server, &statements).await?;

    // What the service roles hold now, against what they should. A role of
    // an earlier version's naming goes, and its grants with it.
    let (current, legacy): (BTreeSet<String>, BTreeSet<String>) = service_roles(server)
        .await?
        .into_iter()
        .partition(|role| role.ends_with("_role"));
    let mut statements: Vec<String> = legacy
        .iter()
        .map(|role| format!("DROP ROLE IF EXISTS {}", quote_ident(role)))
        .collect();
    let mut known = current;
    known.extend(wanted.keys().cloned());
    let known: Vec<String> = known.into_iter().collect();
    let have = held(server, "role_name", &known).await?;
    for role in &known {
        let should = wanted.get(role).cloned().unwrap_or_default();
        let has = have.get(role).cloned().unwrap_or_default();
        for grant in should.difference(&has) {
            statements.push(format!(
                "GRANT {} TO {}",
                quote_ident(grant),
                quote_ident(role)
            ));
        }
        for revoke in has.difference(&should) {
            statements.push(format!(
                "REVOKE {} FROM {}",
                quote_ident(revoke),
                quote_ident(role)
            ));
        }
    }
    run(server, &statements).await?;

    // The users: each service's holds its role, by default, and
    // `encore_app` every service's.
    let users: Vec<String> = logins
        .keys()
        .cloned()
        .chain(std::iter::once(APP.to_string()))
        .collect();
    let users_hold = held(server, "user_name", &users).await?;
    let mut statements = Vec::new();
    for (user, role) in &logins {
        if !users_hold.get(user).is_some_and(|h| h.contains(role)) {
            statements.push(format!(
                "GRANT {} TO {}",
                quote_ident(role),
                quote_ident(user)
            ));
            statements.push(format!(
                "SET DEFAULT ROLE {} TO {}",
                quote_ident(role),
                quote_ident(user)
            ));
        }
    }
    let app_has = users_hold.get(APP).cloned().unwrap_or_default();
    let app_should: BTreeSet<String> = wanted.keys().cloned().collect();
    for grant in app_should.difference(&app_has) {
        statements.push(format!(
            "GRANT {} TO {}",
            quote_ident(grant),
            quote_ident(APP)
        ));
    }
    for revoke in app_has.difference(&app_should) {
        statements.push(format!(
            "REVOKE {} FROM {}",
            quote_ident(revoke),
            quote_ident(APP)
        ));
    }
    if app_should != app_has && !app_should.is_empty() {
        statements.push(format!("SET DEFAULT ROLE ALL TO {}", quote_ident(APP)));
    }
    run(server, &statements).await
}

fn level_global(access: Access) -> &'static str {
    match access {
        Access::Read => GLOBAL_READER,
        Access::Write => GLOBAL_WRITER,
        Access::Admin => GLOBAL_ADMIN,
    }
}

/// A login user that holds only database `db`'s role of `level`, by
/// default: what a connection string of that level logs in as.
/// `db_<name>_<level>_login`, made when first asked for, with the local
/// password.
pub async fn level_user(
    server: &Server,
    db: &str,
    level: Access,
) -> Result<String, encore_clickhouse::Error> {
    let role = DatabaseRoles::new(db).of(level).to_string();
    let user = format!("{role}_login");
    run(
        server,
        &[
            format!("CREATE ROLE IF NOT EXISTS {}", quote_ident(&role)),
            format!(
                "CREATE USER IF NOT EXISTS {} IDENTIFIED WITH sha256_password BY '{LOCAL_USER_PASSWORD}'",
                quote_ident(&user)
            ),
            format!("GRANT {} TO {}", quote_ident(&role), quote_ident(&user)),
            format!(
                "SET DEFAULT ROLE {} TO {}",
                quote_ident(&role),
                quote_ident(&user)
            ),
        ],
    )
    .await?;
    Ok(user)
}

/// The ClickHouse users a process hosting only `service` is given, by access
/// level, for database `db`: its own, for the level it uses the database at.
/// `None` when the service doesn't use the database.
pub fn service_user(access: &AppAccess, service: &str, db: &str) -> Option<(Access, String)> {
    let level = access.services.get(service)?.get(db)?;
    Some((*level, service_user_name(service)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use encore_lib::metapb::{
        ClickHouseDatabase as MetaDb, ClickHouseDatabaseUsage, ResourceUsage, Resources, Service,
        ServiceDef, click_house_database_usage,
    };

    pub(crate) fn meta(dbs: &[&str], uses: &[(&str, &str, &[Operation])]) -> AppProto {
        let mut services: std::collections::HashMap<String, Service> = Default::default();
        for (svc, db, ops) in uses {
            let service = services.entry(svc.to_string()).or_insert_with(|| Service {
                name: svc.to_string(),
                def: Some(ServiceDef {
                    resource_usage: Some(ResourceUsage::default()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let usage = service
                .def
                .as_mut()
                .unwrap()
                .resource_usage
                .as_mut()
                .unwrap();
            usage.clickhouse_databases.push(ClickHouseDatabaseUsage {
                database: db.to_string(),
                records: vec![click_house_database_usage::Record {
                    operations: ops.iter().map(|op| *op as i32).collect(),
                    ..Default::default()
                }],
            });
        }
        let mut proto = AppProto::default();
        proto.data.resources = Some(Resources {
            clickhouse_databases: dbs
                .iter()
                .map(|n| {
                    (
                        n.to_string(),
                        MetaDb {
                            name: n.to_string(),
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            services: services.into_iter().collect(),
            ..Default::default()
        });
        proto
    }

    #[test]
    fn a_service_uses_a_database_at_the_highest_level_recorded() {
        let meta = meta(
            &["events"],
            &[
                ("api", "events", &[Operation::ReadAccess]),
                (
                    "ingest",
                    "events",
                    &[Operation::ReadAccess, Operation::WriteAccess],
                ),
                ("ops", "events", &[Operation::Unknown]),
            ],
        );
        let access = app_access(&meta);
        assert_eq!(access.services["api"]["events"], Access::Read);
        assert_eq!(access.services["ingest"]["events"], Access::Write);
        // A use that records nothing is the database value's: write.
        assert_eq!(access.services["ops"]["events"], Access::Write);
        assert_eq!(
            service_user(&access, "api", "events"),
            Some((Access::Read, "svc_api".to_string()))
        );
        assert_eq!(service_user(&access, "api", "other"), None);
    }

    #[test]
    fn a_database_s_roles_are_granted_on_it_and_nest() {
        let statements = database_statements("events", "events__t1");
        assert!(
            statements.contains(
                &"GRANT SELECT, SHOW ON `events__t1`.* TO `db_events_reader`".to_string()
            )
        );
        assert!(
            statements.contains(&"GRANT ALL ON `events__t1`.* TO `db_events_admin`".to_string())
        );
        assert!(statements.contains(&"GRANT `db_events_reader` TO `db_events_writer`".to_string()));
        assert!(statements.contains(&"GRANT `db_events_writer` TO `db_events_admin`".to_string()));
    }
}
