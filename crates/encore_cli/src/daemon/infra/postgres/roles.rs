//! The roles a local cluster's databases are reached as.
//!
//! A cluster Encore runs gets the role hierarchy Encore Cloud gives a database
//! server (see the platform's `server/core/infra/resource/postgres`):
//!
//! * `encore_reader`, `encore_writer` and `encore_admin` hold every database's
//!   role of their level. `encore_services` is held by every service's role
//!   and every database's admin, so what a migration grants it the services
//!   have (see "The `encore_services` role" in the databases docs).
//! * Each database has `db_<name>_reader`, `db_<name>_writer` and
//!   `db_<name>_admin`. A writer is a member of the reader, and the admin of
//!   the writer. The admin owns the database and what its migrations create.
//! * Each service logs in as `svc_<name>`, a member of the database role of
//!   the level its code uses each database at: `read()`, `write()` or
//!   `admin()` in the SDKs, as the parser records it.
//! * A process hosting all the services — `encore test`, `encore exec` —
//!   logs in as `encore_app`, a member of every service's role, as the
//!   platform's container role is of the services in its container. It may
//!   also act as each database's admin, the role migrations are the work of,
//!   by `SET ROLE`, without having what the admin has otherwise: what a
//!   test's setup asks for as the migrator (`WithMigrator` in Go).
//!
//! None of them is the superuser, which makes the roles and databases, and
//! runs migrations: those may create extensions only a superuser can. What
//! they create is then handed to the database's admin (see
//! [`adopt_and_grant`]), so it ends up owned as on the platform.
//!
//! Only in a cluster that is the app's own ([`manages_roles`]): roles belong to
//! the server, not to a database, and a server shared with other apps is not
//! Encore's to fill with them. There every connection is the configured
//! superuser's, as before.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use encore_lib::metapb::sql_database_usage::Operation;
use encore_parser::AppProto;
use sha2::{Digest, Sha256};
use tokio_postgres::Client;

use super::setup::quote_ident;
use super::{DriverMeta, MAX_DB_IDENT, shorten};

/// The role holding every database's reader role.
pub const GLOBAL_READER: &str = "encore_reader";
/// The role holding every database's writer role.
pub const GLOBAL_WRITER: &str = "encore_writer";
/// The role holding every database's admin role.
pub const GLOBAL_ADMIN: &str = "encore_admin";
/// The role holding every service's role.
pub const SERVICES: &str = "encore_services";
/// The role a process hosting all of the app's services logs in as.
pub const APP: &str = "encore_app";

/// What one advisory lock serializes: changing roles and grants, in the
/// database it is taken in. Two runs of an app, or two test runs, would
/// otherwise race to create the same role or update the same catalog row.
const LOCK_KEY: i64 = 0x656e_636f_7265; // "encore"

/// Whether Encore keeps the role hierarchy in a driver's clusters: only in
/// ones it isolates per app and namespace, which are the app's own.
pub fn manages_roles(meta: DriverMeta) -> bool {
    meta.cluster_isolation
}

/// What a role may do with a database, in increasing order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Access {
    Read,
    Write,
    Admin,
}

impl Access {
    const ALL: [Access; 3] = [Access::Read, Access::Write, Access::Admin];

    fn suffix(self) -> &'static str {
        match self {
            Access::Read => "reader",
            Access::Write => "writer",
            Access::Admin => "admin",
        }
    }

    fn global(self) -> &'static str {
        match self {
            Access::Read => GLOBAL_READER,
            Access::Write => GLOBAL_WRITER,
            Access::Admin => GLOBAL_ADMIN,
        }
    }
}

/// The roles of one database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseRoles {
    pub reader: String,
    pub writer: String,
    pub admin: String,
}

impl DatabaseRoles {
    /// The roles of the database `encore_name` (its Encore name: a test
    /// database's clones and template share its roles).
    pub fn new(encore_name: &str) -> Self {
        let role = |access: Access| role_name(&format!("db_{encore_name}_{}", access.suffix()));
        Self {
            reader: role(Access::Read),
            writer: role(Access::Write),
            admin: role(Access::Admin),
        }
    }

    /// The roles of `encore_name` in a cluster of a driver with `meta`, if
    /// Encore keeps roles there.
    pub fn for_driver(meta: DriverMeta, encore_name: &str) -> Option<Self> {
        manages_roles(meta).then(|| Self::new(encore_name))
    }

    /// The role of level `access`.
    pub fn of(&self, access: Access) -> &str {
        match access {
            Access::Read => &self.reader,
            Access::Write => &self.writer,
            Access::Admin => &self.admin,
        }
    }
}

/// The role the service `service` logs in as.
pub fn service_role(service: &str) -> String {
    role_name(&format!("svc_{service}"))
}

/// The password of the login role `role`, in a cluster whose superuser's
/// password is `superuser_password`. Derived rather than stored, so the
/// daemon knows it again after a restart, and the same for every daemon.
pub fn role_password(superuser_password: &str, role: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"encore local role password\0");
    hasher.update(superuser_password.as_bytes());
    hasher.update(b"\0");
    hasher.update(role.as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

/// A name as a role is named: snake case, as the platform names them, and no
/// longer than an identifier may be.
fn role_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut prev_lower = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_lower = true;
        } else {
            out.push('_');
            prev_lower = false;
        }
    }
    shorten(&out, MAX_DB_IDENT)
}

/// Which services use which of the app's databases, and at what level: what
/// the roles of the services are granted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppAccess {
    /// Every database the app declares.
    pub databases: BTreeSet<String>,
    /// Each service, with the level it uses each database it uses at.
    pub services: BTreeMap<String, BTreeMap<String, Access>>,
}

impl AppAccess {
    /// What the app's metadata records. A service uses a database at the
    /// highest level any of its uses of it records; a use that records none
    /// is a writer's, which is what the platform grants every service.
    pub fn from_meta(meta: &AppProto) -> Self {
        let Some(resources) = meta.data.resources.as_ref() else {
            return Self::default();
        };
        let databases = resources.sql_databases.keys().cloned().collect();
        let services = resources
            .services
            .values()
            .map(|service| {
                let mut uses = BTreeMap::new();
                let usage = service
                    .def
                    .as_ref()
                    .and_then(|def| def.resource_usage.as_ref());
                for db in usage
                    .map(|u| u.sql_databases.as_slice())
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
                (service.name.clone(), uses)
            })
            .collect();
        Self {
            databases,
            services,
        }
    }

    /// Whether `role` is the role one of the app's services logs in as.
    pub fn is_service_role(&self, role: &str) -> bool {
        self.services.keys().any(|s| service_role(s) == role)
    }

    /// Adds what `other` says to this: every database either names, and each
    /// service using each database at the higher level of the two.
    pub fn merge(&mut self, other: &AppAccess) {
        self.databases.extend(other.databases.iter().cloned());
        for (service, uses) in &other.services {
            let mine = self.services.entry(service.clone()).or_default();
            for (db, level) in uses {
                let mine = mine.entry(db.clone()).or_insert(*level);
                *mine = (*mine).max(*level);
            }
        }
    }
}

/// A role that should exist.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleSpec {
    name: String,
    /// The password of a role that logs in; `None` for one that doesn't.
    login: Option<String>,
    createrole: bool,
}

/// The roles a cluster should have, and who should be a member of what.
#[derive(Debug, Default)]
pub(crate) struct Desired {
    roles: Vec<RoleSpec>,
    /// `(role, member)` pairs: `member` should be a member of `role`.
    grants: BTreeSet<(String, String)>,
    /// `(role, member)` pairs: `member` should be able to `SET ROLE` to
    /// `role`, but not have what `role` has otherwise.
    set_only: BTreeSet<(String, String)>,
    /// Whether this names every service and database the app has, so that
    /// what the cluster has of any other is the app's no longer: its
    /// services' roles may not log in, and no one keeps what it had.
    complete: bool,
}

/// The roles of a cluster and who is a member of what, as [`Desired::apply`]
/// finds them.
#[derive(Debug, Default)]
struct Cluster {
    roles: HashSet<String>,
    /// `(role, member)` pairs: `member` is a member of `role`.
    memberships: HashSet<(String, String)>,
}

impl Cluster {
    /// Every database's roles, of any database there is or was: those a
    /// global role is a member of.
    fn database_roles(&self) -> HashSet<&str> {
        self.memberships
            .iter()
            .filter(|(_, member)| Access::ALL.iter().any(|a| a.global() == member))
            .map(|(role, _)| role.as_str())
            .collect()
    }

    /// Every service's login role, of any service there is or was: those
    /// named as one is that are a member of `encore_services`, or that the
    /// process hosting the services is a member of.
    fn service_roles(&self) -> HashSet<&str> {
        self.memberships
            .iter()
            .filter_map(|(role, member)| match (role.as_str(), member.as_str()) {
                (SERVICES, member) => Some(member),
                (role, APP) => Some(role),
                _ => None,
            })
            .filter(|role| role.starts_with("svc_"))
            .collect()
    }
}

impl Desired {
    fn role(&mut self, name: &str, login: Option<String>, createrole: bool) {
        if !self.roles.iter().any(|r| r.name == name) {
            self.roles.push(RoleSpec {
                name: name.to_string(),
                login,
                createrole,
            });
        }
    }

    fn grant(&mut self, role: &str, member: &str) {
        self.grants.insert((role.to_string(), member.to_string()));
    }

    fn globals(&mut self) {
        for access in Access::ALL {
            self.role(access.global(), None, false);
        }
        self.role(SERVICES, None, false);
    }

    /// The roles of one database, and the global roles holding them.
    fn database(&mut self, db: &DatabaseRoles) {
        self.globals();
        self.role(&db.reader, None, false);
        self.role(&db.writer, None, false);
        self.role(&db.admin, None, true);
        self.grant(&db.reader, &db.writer);
        self.grant(&db.writer, &db.admin);
        // The role migrations are the work of, as the docs promise: what a
        // migration grants `encore_services` is the services' and its.
        self.grant(SERVICES, &db.admin);
        for access in Access::ALL {
            self.grant(db.of(access), access.global());
        }
    }

    /// What one database needs before it is made: its roles.
    pub(crate) fn for_database(db: &DatabaseRoles) -> Self {
        let mut desired = Self::default();
        desired.database(db);
        desired
    }

    /// Every role of the app's databases, a login role for each of its
    /// services granted what it uses, and the login role of a process
    /// hosting them all.
    pub(crate) fn for_app(access: &AppAccess, superuser_password: &str) -> Self {
        let mut desired = Self {
            complete: true,
            ..Self::default()
        };
        let databases: Vec<(&String, DatabaseRoles)> = access
            .databases
            .iter()
            .map(|db| (db, DatabaseRoles::new(db)))
            .collect();
        for (_, roles) in &databases {
            desired.database(roles);
            desired
                .set_only
                .insert((roles.admin.clone(), APP.to_string()));
        }
        desired.role(APP, Some(role_password(superuser_password, APP)), false);
        for (service, uses) in &access.services {
            let role = service_role(service);
            desired.role(&role, Some(role_password(superuser_password, &role)), false);
            desired.grant(SERVICES, &role);
            desired.grant(&role, APP);
            for (db, roles) in &databases {
                if let Some(level) = uses.get(*db) {
                    desired.grant(roles.of(*level), &role);
                }
            }
        }
        desired
    }

    /// The statements that make `cluster` what this describes.
    ///
    /// Only when this is [`complete`](Self::complete) does it take anything
    /// away, and then only memberships Encore manages: a service's role's in
    /// a database's roles, and the hosting process's in a service's role or
    /// a database's admin. Any other, made by hand or by a migration, is left
    /// as it is. The role of a service there no longer is also may no longer
    /// log in, and leaves `encore_services`.
    fn statements(&self, cluster: &Cluster) -> Vec<String> {
        let mut out = Vec::new();
        for role in &self.roles {
            let name = quote_ident(&role.name);
            match (&role.login, cluster.roles.contains(&role.name)) {
                (Some(password), true) => out.push(format!(
                    "ALTER ROLE {name} WITH LOGIN PASSWORD {}",
                    quote_literal(password)
                )),
                (Some(password), false) => out.push(format!(
                    "CREATE ROLE {name} WITH LOGIN PASSWORD {}",
                    quote_literal(password)
                )),
                (None, true) => {}
                (None, false) => out.push(format!(
                    "CREATE ROLE {name} WITH NOLOGIN{}",
                    if role.createrole { " CREATEROLE" } else { "" }
                )),
            }
        }
        let held = |role: &str, member: &str| {
            cluster
                .memberships
                .contains(&(role.to_string(), member.to_string()))
        };
        for (role, member) in &self.grants {
            if !held(role, member) {
                out.push(format!(
                    "GRANT {} TO {}",
                    quote_ident(role),
                    quote_ident(member)
                ));
            }
        }
        for (role, member) in &self.set_only {
            if !held(role, member) {
                out.push(format!(
                    "GRANT {} TO {} WITH INHERIT FALSE, SET TRUE",
                    quote_ident(role),
                    quote_ident(member)
                ));
            }
        }

        // Only what names every service and database knows what none of
        // them should have any longer.
        if !self.complete {
            return out;
        }
        let wanted = |role: &str| self.roles.iter().any(|r| r.name == role);
        let databases = cluster.database_roles();
        let services = cluster.service_roles();
        let gone: BTreeSet<&str> = services.iter().copied().filter(|s| !wanted(s)).collect();
        for role in &gone {
            out.push(format!(
                "ALTER ROLE {} WITH NOLOGIN PASSWORD NULL",
                quote_ident(role)
            ));
        }
        let mut revoke: Vec<&(String, String)> = cluster
            .memberships
            .iter()
            .filter(|pair| !self.grants.contains(*pair) && !self.set_only.contains(*pair))
            .filter(|(role, member)| {
                let (role, member) = (role.as_str(), member.as_str());
                let service =
                    member.starts_with("svc_") && (services.contains(member) || wanted(member));
                // A service's role, in a database's role it no longer should
                // be, or a gone one's in the role of every service.
                (service && databases.contains(role))
                    || (gone.contains(member) && role == SERVICES)
                    // The hosting process, in a service's role or a database's
                    // admin it no longer should be.
                    || (member == APP && (services.contains(role) || databases.contains(role)))
            })
            .collect();
        revoke.sort();
        for (role, member) in revoke {
            out.push(format!(
                "REVOKE {} FROM {}",
                quote_ident(role),
                quote_ident(member)
            ));
        }
        out
    }

    /// Makes the cluster `client` is connected to what this describes, in one
    /// transaction. Connected as its superuser, to the same database every
    /// time — the cluster's root database — for the lock to hold.
    ///
    /// It reads every role and membership in the cluster: the cluster is the
    /// app's own ([`manages_roles`]), so they are few, and a role of a
    /// service or database that is gone is found only by what it holds.
    pub(crate) async fn apply(&self, client: &mut Client) -> Result<(), tokio_postgres::Error> {
        let tx = client.transaction().await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY])
            .await?;
        let roles = tx
            .query("SELECT rolname::text FROM pg_roles", &[])
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let memberships = tx
            .query(
                "SELECT r.rolname::text, m.rolname::text FROM pg_auth_members a \
                 JOIN pg_roles r ON r.oid = a.roleid \
                 JOIN pg_roles m ON m.oid = a.member",
                &[],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let statements = self.statements(&Cluster { roles, memberships });
        if !statements.is_empty() {
            tx.batch_execute(&statements.join(";\n")).await?;
        }
        tx.commit().await
    }
}

/// The statements giving the database `cloud_name` to its admin, and its
/// roles what they hold on it as a database (not what is inside it: see
/// [`adopt_and_grant`]). Run in the cluster's root database.
pub(crate) fn database_statements(cloud_name: &str, roles: &DatabaseRoles) -> String {
    let db = quote_ident(cloud_name);
    format!(
        "ALTER DATABASE {db} OWNER TO {admin};\n\
         GRANT CONNECT, TEMPORARY ON DATABASE {db} TO {reader};\n\
         GRANT ALL PRIVILEGES ON DATABASE {db} TO {admin};",
        admin = quote_ident(&roles.admin),
        reader = quote_ident(&roles.reader),
    )
}

/// Hands what the superuser owns in the database `client` is connected to —
/// what its migrations made, and anything made before Encore kept roles — to
/// the database's admin, then grants each of its roles what it holds in every
/// schema, now and for what the admin makes later. Run as the superuser after
/// every migration, as the platform grants after every deploy.
///
/// Extensions, and what belongs to them, stay the superuser's: an extension
/// is altered by whoever made it.
pub(crate) async fn adopt_and_grant(
    client: &mut Client,
    roles: &DatabaseRoles,
) -> Result<(), tokio_postgres::Error> {
    let tx = client.transaction().await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY])
        .await?;
    tx.batch_execute(&adopt_statement(&roles.admin)).await?;
    let schemas: Vec<String> = tx
        .query(
            "SELECT n.nspname::text FROM pg_namespace n \
             WHERE n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema' \
             AND NOT EXISTS (SELECT 1 FROM pg_depend d \
                 WHERE d.classid = 'pg_namespace'::regclass AND d.objid = n.oid AND d.deptype = 'e') \
             ORDER BY n.nspname",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let grants = grant_statements(roles, &schemas);
    if !grants.is_empty() {
        tx.batch_execute(&grants).await?;
    }
    tx.commit().await
}

/// What the platform grants each role of a database in each of its schemas:
/// on what is there, and by default on what the admin makes there later.
fn grant_statements(roles: &DatabaseRoles, schemas: &[String]) -> String {
    let (reader, writer, admin) = (
        quote_ident(&roles.reader),
        quote_ident(&roles.writer),
        quote_ident(&roles.admin),
    );
    // (privileges, objects, grantee)
    let objects = [
        ("SELECT", "TABLES", &reader),
        ("SELECT", "SEQUENCES", &reader),
        ("INSERT, UPDATE, DELETE", "TABLES", &writer),
        ("UPDATE", "SEQUENCES", &writer),
        ("EXECUTE", "ROUTINES", &writer),
        ("ALL PRIVILEGES", "TABLES", &admin),
        ("ALL PRIVILEGES", "SEQUENCES", &admin),
        ("ALL PRIVILEGES", "ROUTINES", &admin),
    ];
    let mut out = String::new();
    for schema in schemas {
        let schema = quote_ident(schema);
        out.push_str(&format!("GRANT USAGE ON SCHEMA {schema} TO {reader};\n"));
        out.push_str(&format!(
            "GRANT ALL PRIVILEGES ON SCHEMA {schema} TO {admin};\n"
        ));
        for (privileges, kind, grantee) in objects {
            out.push_str(&format!(
                "GRANT {privileges} ON ALL {kind} IN SCHEMA {schema} TO {grantee};\n"
            ));
            out.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES FOR ROLE {admin} IN SCHEMA {schema} \
                 GRANT {privileges} ON {kind} TO {grantee};\n"
            ));
        }
    }
    out
}

/// The block handing what the current (super)user owns in the database's own
/// schemas to `admin`, leaving what belongs to an extension, and what is
/// owned along with something else (an index, a column's sequence, a table's
/// row type), which follows.
fn adopt_statement(admin: &str) -> String {
    format!(
        r#"DO $encore$
DECLARE
    admin text := {admin};
    me oid := (SELECT oid FROM pg_roles WHERE rolname = current_user);
    r record;
BEGIN
    FOR r IN
        SELECT n.nspname FROM pg_namespace n
        WHERE n.nspowner = me
          AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
          AND NOT EXISTS (SELECT 1 FROM pg_depend d
              WHERE d.classid = 'pg_namespace'::regclass AND d.objid = n.oid AND d.deptype = 'e')
    LOOP
        EXECUTE format('ALTER SCHEMA %I OWNER TO %I', r.nspname, admin);
    END LOOP;

    FOR r IN
        SELECT c.oid, c.relkind, c.reltype FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relowner = me
          AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S', 'c')
          AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
          AND NOT EXISTS (SELECT 1 FROM pg_depend d
              WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
          AND NOT (c.relkind = 'S' AND EXISTS (SELECT 1 FROM pg_depend d
              WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')))
    LOOP
        EXECUTE format(
            CASE r.relkind
                WHEN 'v' THEN 'ALTER VIEW %s OWNER TO %I'
                WHEN 'm' THEN 'ALTER MATERIALIZED VIEW %s OWNER TO %I'
                WHEN 'f' THEN 'ALTER FOREIGN TABLE %s OWNER TO %I'
                WHEN 'S' THEN 'ALTER SEQUENCE %s OWNER TO %I'
                WHEN 'c' THEN 'ALTER TYPE %s OWNER TO %I'
                ELSE 'ALTER TABLE %s OWNER TO %I'
            END,
            CASE r.relkind WHEN 'c' THEN r.reltype::regtype::text ELSE r.oid::regclass::text END,
            admin);
    END LOOP;

    FOR r IN
        SELECT p.oid, p.prokind FROM pg_proc p
        JOIN pg_namespace n ON n.oid = p.pronamespace
        WHERE p.proowner = me
          AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
          AND NOT EXISTS (SELECT 1 FROM pg_depend d
              WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
    LOOP
        EXECUTE format(
            CASE r.prokind
                WHEN 'a' THEN 'ALTER AGGREGATE %s OWNER TO %I'
                WHEN 'p' THEN 'ALTER PROCEDURE %s OWNER TO %I'
                ELSE 'ALTER FUNCTION %s OWNER TO %I'
            END,
            r.oid::regprocedure, admin);
    END LOOP;

    FOR r IN
        SELECT t.oid, t.typtype FROM pg_type t
        JOIN pg_namespace n ON n.oid = t.typnamespace
        WHERE t.typowner = me
          AND t.typtype IN ('e', 'd', 'r')
          AND n.nspname NOT LIKE 'pg\_%' AND n.nspname <> 'information_schema'
          AND NOT EXISTS (SELECT 1 FROM pg_depend d
              WHERE d.classid = 'pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
    LOOP
        EXECUTE format(
            CASE r.typtype WHEN 'd' THEN 'ALTER DOMAIN %s OWNER TO %I' ELSE 'ALTER TYPE %s OWNER TO %I' END,
            r.oid::regtype, admin);
    END LOOP;
END
$encore$"#,
        admin = quote_literal(admin),
    )
}

/// Quotes a SQL string literal.
fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_lib::metapb::{
        ResourceUsage, Resources, Service, ServiceDef, SqlDatabase, SqlDatabaseUsage,
        sql_database_usage,
    };

    #[test]
    fn names_follow_the_platform() {
        let db = DatabaseRoles::new("users");
        assert_eq!(db.reader, "db_users_reader");
        assert_eq!(db.writer, "db_users_writer");
        assert_eq!(db.admin, "db_users_admin");
        assert_eq!(service_role("orders"), "svc_orders");
        // Snake case, as the platform names them.
        assert_eq!(DatabaseRoles::new("user-db").writer, "db_user_db_writer");
        assert_eq!(service_role("myService"), "svc_my_service");
        // An identifier's length at most, kept apart by a hash.
        let long = "x".repeat(80);
        let (a, b) = (service_role(&long), service_role(&format!("{long}y")));
        assert_eq!(a.len(), MAX_DB_IDENT);
        assert_ne!(a, b);
    }

    #[test]
    fn passwords_are_stable_and_per_role() {
        let a = role_password("postgres", "svc_a");
        assert_eq!(a, role_password("postgres", "svc_a"));
        assert_eq!(a.len(), 32);
        assert_ne!(a, role_password("postgres", "svc_b"));
        assert_ne!(a, role_password("other", "svc_a"));
    }

    fn uses(db: &str, ops: &[sql_database_usage::Operation]) -> SqlDatabaseUsage {
        SqlDatabaseUsage {
            database: db.to_string(),
            records: vec![sql_database_usage::Record {
                recorded_at: None,
                operations: ops.iter().map(|op| *op as i32).collect(),
            }],
        }
    }

    fn meta(services: &[(&str, Vec<SqlDatabaseUsage>)], dbs: &[&str]) -> AppProto {
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    services: services
                        .iter()
                        .map(|(name, usage)| {
                            (
                                name.to_string(),
                                Service {
                                    name: name.to_string(),
                                    def: Some(ServiceDef {
                                        resource_usage: Some(ResourceUsage {
                                            sql_databases: usage.clone(),
                                            ..Default::default()
                                        }),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                },
                            )
                        })
                        .collect(),
                    sql_databases: dbs
                        .iter()
                        .map(|db| {
                            (
                                db.to_string(),
                                SqlDatabase {
                                    name: db.to_string(),
                                    def: None,
                                },
                            )
                        })
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn a_service_uses_a_database_at_the_highest_level_it_records() {
        use sql_database_usage::Operation::*;
        let access = AppAccess::from_meta(&meta(
            &[
                ("reads", vec![uses("main", &[ReadAccess])]),
                (
                    "writes",
                    vec![uses("main", &[ReadAccess]), uses("main", &[WriteAccess])],
                ),
                (
                    "migrates",
                    vec![uses("main", &[ReadAccess, WriteAccess, AdminAccess])],
                ),
                // A use that says nothing is a writer's, as on the platform.
                ("unsure", vec![uses("main", &[])]),
                ("none", vec![]),
            ],
            &["main", "other"],
        ));
        let level = |svc: &str| access.services[svc].get("main").copied();
        assert_eq!(level("reads"), Some(Access::Read));
        assert_eq!(level("writes"), Some(Access::Write));
        assert_eq!(level("migrates"), Some(Access::Admin));
        assert_eq!(level("unsure"), Some(Access::Write));
        assert_eq!(level("none"), None);
        assert_eq!(access.databases, ["main", "other"].map(String::from).into());
        assert!(access.is_service_role("svc_reads"));
        assert!(!access.is_service_role("postgres"));
    }

    #[test]
    fn a_database_gets_the_platform_hierarchy() {
        let desired = Desired::for_database(&DatabaseRoles::new("main"));
        let statements = desired.statements(&Cluster::default());
        for expected in [
            r#"CREATE ROLE "encore_reader" WITH NOLOGIN"#,
            r#"CREATE ROLE "encore_services" WITH NOLOGIN"#,
            r#"CREATE ROLE "db_main_admin" WITH NOLOGIN CREATEROLE"#,
            r#"GRANT "db_main_reader" TO "db_main_writer""#,
            r#"GRANT "db_main_writer" TO "db_main_admin""#,
            r#"GRANT "db_main_reader" TO "encore_reader""#,
            r#"GRANT "db_main_writer" TO "encore_writer""#,
            r#"GRANT "db_main_admin" TO "encore_admin""#,
            r#"GRANT "encore_services" TO "db_main_admin""#,
        ] {
            assert!(
                statements.iter().any(|s| s == expected),
                "missing {expected:?} in {statements:#?}"
            );
        }
    }

    /// A cluster the app's roles were made in once: the global roles, and
    /// the roles of each of `databases`, held as they are by the global
    /// ones, with `memberships` besides.
    fn cluster(databases: &[&str], memberships: &[(&str, &str)]) -> Cluster {
        let mut cluster = Cluster::default();
        let mut hold = |role: &str, member: &str| {
            cluster.roles.insert(role.to_string());
            cluster.roles.insert(member.to_string());
            cluster
                .memberships
                .insert((role.to_string(), member.to_string()));
        };
        for db in databases {
            let roles = DatabaseRoles::new(db);
            for access in Access::ALL {
                hold(roles.of(access), access.global());
            }
        }
        for (role, member) in memberships {
            hold(role, member);
        }
        cluster
    }

    /// What a plan does to the services' roles and the hosting process's,
    /// sorted: what the databases' own roles need is another test's.
    fn service_statements(desired: &Desired, cluster: &Cluster) -> Vec<String> {
        let mut statements = desired.statements(cluster);
        statements.retain(|s| s.contains("svc_") || s.contains(APP));
        statements.sort();
        statements
    }

    fn sorted(statements: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = statements.iter().map(|s| s.to_string()).collect();
        out.sort();
        out
    }

    #[test]
    fn services_are_granted_what_they_use_and_lose_what_they_no_longer_do() {
        use sql_database_usage::Operation::*;
        let access = AppAccess::from_meta(&meta(
            &[("orders", vec![uses("main", &[ReadAccess])])],
            &["main", "old"],
        ));
        let desired = Desired::for_app(&access, "postgres");
        // It wrote to main once, and used old; a membership someone made by
        // hand is not Encore's to take away.
        let cluster = cluster(
            &["main", "old"],
            &[
                ("db_main_writer", "svc_orders"),
                ("db_old_writer", "svc_orders"),
                ("encore_services", "svc_orders"),
                ("pg_monitor", "svc_orders"),
            ],
        );
        let password = role_password("postgres", "svc_orders");
        let app_password = role_password("postgres", APP);
        assert_eq!(
            service_statements(&desired, &cluster),
            sorted(&[
                &format!(r#"ALTER ROLE "svc_orders" WITH LOGIN PASSWORD '{password}'"#),
                &format!(r#"CREATE ROLE "encore_app" WITH LOGIN PASSWORD '{app_password}'"#),
                r#"GRANT "db_main_reader" TO "svc_orders""#,
                r#"GRANT "svc_orders" TO "encore_app""#,
                r#"GRANT "db_main_admin" TO "encore_app" WITH INHERIT FALSE, SET TRUE"#,
                r#"GRANT "db_old_admin" TO "encore_app" WITH INHERIT FALSE, SET TRUE"#,
                r#"REVOKE "db_main_writer" FROM "svc_orders""#,
                r#"REVOKE "db_old_writer" FROM "svc_orders""#,
            ])
        );
    }

    #[test]
    fn a_service_that_is_gone_logs_in_no_longer_and_has_nothing() {
        use sql_database_usage::Operation::*;
        let access = AppAccess::from_meta(&meta(
            &[("orders", vec![uses("main", &[WriteAccess])])],
            &["main"],
        ));
        let desired = Desired::for_app(&access, "postgres");
        let cluster = cluster(
            &["main"],
            &[
                ("db_main_writer", "svc_orders"),
                ("encore_services", "svc_orders"),
                ("svc_orders", APP),
                ("db_main_admin", APP),
                // billing was a service, and admin of main.
                ("db_main_admin", "svc_billing"),
                ("encore_services", "svc_billing"),
                ("svc_billing", APP),
                ("pg_monitor", "svc_billing"),
            ],
        );
        let password = role_password("postgres", "svc_orders");
        let app_password = role_password("postgres", APP);
        assert_eq!(
            service_statements(&desired, &cluster),
            sorted(&[
                &format!(r#"ALTER ROLE "svc_orders" WITH LOGIN PASSWORD '{password}'"#),
                &format!(r#"ALTER ROLE "encore_app" WITH LOGIN PASSWORD '{app_password}'"#),
                r#"ALTER ROLE "svc_billing" WITH NOLOGIN PASSWORD NULL"#,
                r#"REVOKE "db_main_admin" FROM "svc_billing""#,
                r#"REVOKE "encore_services" FROM "svc_billing""#,
                r#"REVOKE "svc_billing" FROM "encore_app""#,
            ])
        );

        // Once it has nothing, it is not found again: there is nothing left
        // to do.
        let mut after = cluster;
        after
            .memberships
            .retain(|(role, member)| member != "svc_billing" || role == "pg_monitor");
        after
            .memberships
            .remove(&("svc_billing".into(), APP.into()));
        assert_eq!(
            service_statements(&desired, &after),
            sorted(&[
                &format!(r#"ALTER ROLE "svc_orders" WITH LOGIN PASSWORD '{password}'"#),
                &format!(r#"ALTER ROLE "encore_app" WITH LOGIN PASSWORD '{app_password}'"#),
            ])
        );
    }

    #[test]
    fn no_one_keeps_what_a_database_that_is_gone_gave() {
        let access = AppAccess::from_meta(&meta(&[("orders", vec![])], &["main"]));
        let desired = Desired::for_app(&access, "postgres");
        let cluster = cluster(
            &["main", "old"],
            &[
                ("db_old_writer", "svc_orders"),
                ("encore_services", "svc_orders"),
                ("svc_orders", APP),
                ("db_main_admin", APP),
                ("db_old_admin", APP),
            ],
        );
        let statements = service_statements(&desired, &cluster);
        for expected in [
            r#"REVOKE "db_old_writer" FROM "svc_orders""#,
            r#"REVOKE "db_old_admin" FROM "encore_app""#,
        ] {
            assert!(
                statements.iter().any(|s| s == expected),
                "missing {expected:?} in {statements:#?}"
            );
        }
        assert!(
            !statements.iter().any(|s| s.contains("db_main_admin")),
            "{statements:#?}"
        );
    }

    #[test]
    fn making_one_database_takes_nothing_away() {
        // Making a database's roles knows nothing of the services, so a
        // service's role keeps all it has, and is not taken for gone.
        let desired = Desired::for_database(&DatabaseRoles::new("main"));
        let cluster = cluster(
            &["main"],
            &[
                ("db_main_writer", "svc_orders"),
                ("encore_services", "svc_orders"),
                ("svc_orders", APP),
                ("db_main_admin", APP),
            ],
        );
        assert_eq!(service_statements(&desired, &cluster), Vec::<String>::new());
    }

    #[test]
    fn grants_cover_each_schema_now_and_later() {
        let grants = grant_statements(
            &DatabaseRoles::new("main"),
            &["public".to_string(), "audit".to_string()],
        );
        for schema in ["public", "audit"] {
            for expected in [
                format!(r#"GRANT USAGE ON SCHEMA "{schema}" TO "db_main_reader";"#),
                format!(
                    r#"GRANT INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA "{schema}" TO "db_main_writer";"#
                ),
                format!(
                    r#"ALTER DEFAULT PRIVILEGES FOR ROLE "db_main_admin" IN SCHEMA "{schema}" GRANT SELECT ON TABLES TO "db_main_reader";"#
                ),
                format!(
                    r#"ALTER DEFAULT PRIVILEGES FOR ROLE "db_main_admin" IN SCHEMA "{schema}" GRANT ALL PRIVILEGES ON ROUTINES TO "db_main_admin";"#
                ),
            ] {
                assert!(grants.contains(&expected), "missing {expected:?}");
            }
        }
    }
    /// The hierarchy end to end on a real build of the bundled Postgres.
    /// Skipped without a build (`ENCORE_POSTGRES_ROOT`).
    #[tokio::test]
    async fn the_hierarchy_holds_on_the_native_driver() {
        use super::super::NativeDriver;
        let Some(install) = encore_lib::toolchain::postgres_path()
            .ok()
            .filter(|root| root.join("bin").join("postgres").is_file())
        else {
            eprintln!("skipping the native role hierarchy test: set ENCORE_POSTGRES_ROOT");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let driver = NativeDriver::with_dirs(Ok(install), root.join("run"), root.join("cache"));
        hierarchy_holds(&driver, &root, false).await;
    }

    /// The same on the Docker driver, whose server checks passwords and has
    /// PostGIS, which only a superuser can create. Skipped without Docker.
    #[tokio::test]
    async fn the_hierarchy_holds_on_the_docker_driver() {
        use super::super::{DockerDriver, Driver};
        let driver = DockerDriver::new();
        if driver.check_requirements().await.is_err() {
            eprintln!("skipping the Docker role hierarchy test: Docker is not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        hierarchy_holds(&driver, dir.path(), true).await;
    }

    /// A database made before Encore kept roles is taken over, each service
    /// can do what its level allows and no more, a service that stops using
    /// a database loses it, and a test database's clones are its roles' too.
    async fn hierarchy_holds(
        driver: &dyn super::super::Driver,
        root: &std::path::Path,
        postgis: bool,
    ) {
        use super::super::setup::{
            DatabaseSetup, PostgresProvisioner, clone_database_from_template, connect_maintenance,
            create_template_database, ensure_app_roles,
        };
        use super::super::{
            ClusterId, ClusterType, ConnConfig, CreateParams, DatabaseProvisioner, apply_host,
        };
        use sql_database_usage::Operation::*;
        use tokio_postgres::error::SqlState;

        assert!(manages_roles(driver.meta()));
        let id = ClusterId::new("encore-roles-it", ClusterType::Test);
        let _ = driver.destroy_cluster(&id).await;
        let conn: ConnConfig = driver
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap()
            .config
            .unwrap();

        async fn connect(conn: &ConnConfig, user: &str, db: &str) -> Client {
            let password = match user == conn.superuser.username {
                true => conn.superuser.password.clone(),
                false => role_password(&conn.superuser.password, user),
            };
            let mut config = tokio_postgres::Config::new();
            config.user(user).password(password).dbname(db);
            apply_host(&mut config, &conn.host).unwrap();
            let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
            tokio::spawn(connection);
            client
        }
        async fn one(client: &Client, sql: &str) -> String {
            client.query_one(sql, &[]).await.unwrap().get(0)
        }
        async fn denied(client: &Client, sql: &str) {
            let err = client.batch_execute(sql).await.expect_err(sql);
            assert_eq!(
                err.code(),
                Some(&SqlState::INSUFFICIENT_PRIVILEGE),
                "{sql}: {err}"
            );
        }

        let migrations = root.join("migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        let extension = match postgis {
            true => "CREATE EXTENSION postgis; CREATE TABLE places (id int, at geometry(Point));",
            false => "",
        };
        std::fs::write(
            migrations.join("1_legacy.up.sql"),
            extension.to_string()
                + "CREATE TYPE mood AS ENUM ('ok', 'meh');
             CREATE TABLE legacy (id serial PRIMARY KEY, v text, m mood);
             CREATE VIEW legacy_v AS SELECT v FROM legacy;
             CREATE FUNCTION legacy_count() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM legacy';",
        )
        .unwrap();
        let dir = migrations;
        let setup = |name: &'static str, roles: Option<DatabaseRoles>| DatabaseSetup {
            host: &conn.host,
            superuser_username: &conn.superuser.username,
            superuser_password: &conn.superuser.password,
            root_database: &conn.root_database,
            tls: conn.tls,
            cloud_name: name,
            // Listed as each setup is made: the test adds a migration as it
            // goes.
            migrations: Some(Box::leak(Box::new(
                crate::daemon::infra::postgres::setup::Migrations::in_dir(&dir),
            ))),
            roles,
        };

        // A database as the daemon made them before: all the superuser's.
        PostgresProvisioner
            .provision(&setup("main", None))
            .await
            .unwrap();
        std::fs::write(
            dir.join("2_new.up.sql"),
            "CREATE TABLE fresh (id int GENERATED ALWAYS AS IDENTITY, x int);
             CREATE SCHEMA audit;
             CREATE TABLE audit.log (id serial, what text);
             DO $$ BEGIN CREATE ROLE matview_owner;
                 EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             GRANT matview_owner TO encore_services;
             CREATE SCHEMA views AUTHORIZATION matview_owner;
             SET ROLE matview_owner;
             CREATE MATERIALIZED VIEW views.counts AS SELECT count(*) AS n FROM pg_class;
             RESET ROLE;",
        )
        .unwrap();
        let roles = DatabaseRoles::new("main");
        PostgresProvisioner
            .provision(&setup("main", Some(roles.clone())))
            .await
            .unwrap();
        // Again, which changes nothing.
        PostgresProvisioner
            .provision(&setup("main", Some(roles.clone())))
            .await
            .unwrap();

        let access = AppAccess::from_meta(&meta(
            &[
                ("reader", vec![uses("main", &[ReadAccess])]),
                ("writer", vec![uses("main", &[ReadAccess, WriteAccess])]),
                (
                    "admin",
                    vec![uses("main", &[ReadAccess, WriteAccess, AdminAccess])],
                ),
                ("none", vec![]),
            ],
            &["main"],
        ));
        ensure_app_roles(&setup("", None), &access).await.unwrap();

        // Everything the migrations made, before and after, is the admin's.
        let superuser = connect(&conn, &conn.superuser.username, "main").await;
        let owned = one(
            &superuser,
            "SELECT string_agg(name || '=' || owner, ',' ORDER BY name) FROM (
                 SELECT datname::text AS name, pg_get_userbyid(datdba)::text AS owner
                     FROM pg_database WHERE datname = 'main'
                 UNION ALL SELECT relname::text, pg_get_userbyid(relowner)::text FROM pg_class
                     WHERE relname IN ('legacy', 'legacy_v', 'legacy_id_seq', 'fresh', 'log',
                                       'schema_migrations')
                 UNION ALL SELECT nspname::text, pg_get_userbyid(nspowner)::text FROM pg_namespace
                     WHERE nspname = 'audit'
                 UNION ALL SELECT proname::text, pg_get_userbyid(proowner)::text FROM pg_proc
                     WHERE proname = 'legacy_count'
                 UNION ALL SELECT typname::text, pg_get_userbyid(typowner)::text FROM pg_type
                     WHERE typname = 'mood') o",
        )
        .await;
        assert_eq!(
            owned,
            "audit=db_main_admin,fresh=db_main_admin,legacy=db_main_admin,\
             legacy_count=db_main_admin,legacy_id_seq=db_main_admin,legacy_v=db_main_admin,\
             log=db_main_admin,main=db_main_admin,mood=db_main_admin,\
             schema_migrations=db_main_admin"
        );

        if postgis {
            // An extension stays its maker's; what it made is still granted.
            assert_eq!(
                one(
                    &superuser,
                    "SELECT pg_get_userbyid(relowner)::text FROM pg_class \
                     WHERE relname = 'spatial_ref_sys'"
                )
                .await,
                conn.superuser.username
            );
            let reader = connect(&conn, "svc_reader", "main").await;
            one(&reader, "SELECT count(*)::text FROM spatial_ref_sys").await;
            let writer = connect(&conn, "svc_writer", "main").await;
            writer
                .batch_execute("INSERT INTO places VALUES (1, ST_MakePoint(1, 2))")
                .await
                .unwrap();
        }

        // A reader reads, and nothing more.
        let reader = connect(&conn, "svc_reader", "main").await;
        one(&reader, "SELECT count(*)::text FROM legacy").await;
        one(&reader, "SELECT count(*)::text FROM audit.log").await;
        denied(&reader, "INSERT INTO legacy (v) VALUES ('no')").await;

        // A writer writes, in every schema, and changes no schema.
        let writer = connect(&conn, "svc_writer", "main").await;
        writer
            .batch_execute(
                "INSERT INTO legacy (v, m) VALUES ('yes', 'ok');
                 INSERT INTO fresh (x) VALUES (1);
                 INSERT INTO audit.log (what) VALUES ('wrote');
                 UPDATE legacy SET v = 'still' WHERE v = 'yes';
                 DELETE FROM fresh;",
            )
            .await
            .unwrap();
        assert_eq!(one(&writer, "SELECT legacy_count()::text").await, "1");
        // What a migration gave `encore_services`, a service has: the
        // databases docs' materialized view example.
        writer
            .batch_execute(
                "SET ROLE matview_owner; REFRESH MATERIALIZED VIEW views.counts; RESET ROLE;",
            )
            .await
            .unwrap();
        denied(&writer, "CREATE TABLE nope (id int)").await;
        denied(&writer, "ALTER TABLE legacy ADD COLUMN nope int").await;
        denied(&writer, "DROP TABLE legacy").await;

        // An admin changes the schema; what it makes, the others get too.
        let admin = connect(&conn, "svc_admin", "main").await;
        // What it makes is covered by default only made as the admin role,
        // as on the platform.
        admin
            .batch_execute(
                "ALTER TABLE legacy ADD COLUMN extra int;
                 SET ROLE db_main_admin;
                 CREATE TABLE later (id int);
                 CREATE TABLE audit.later (id int);",
            )
            .await
            .unwrap();
        one(&reader, "SELECT count(*)::text FROM later").await;
        one(&reader, "SELECT count(*)::text FROM audit.later").await;
        writer
            .batch_execute("INSERT INTO later VALUES (1)")
            .await
            .unwrap();

        // A service that uses the database at all has nothing in it.
        let none = connect(&conn, "svc_none", "main").await;
        denied(&none, "SELECT 1 FROM legacy").await;

        // The process hosting every service has all they have, and acts as
        // the migrator only when it asks to, as `WithMigrator` does: as the
        // database's owner.
        let app = connect(&conn, APP, "main").await;
        app.batch_execute("INSERT INTO legacy (v) VALUES ('app')")
            .await
            .unwrap();

        // A service that no longer uses it loses what it had.
        let fewer = AppAccess::from_meta(&meta(
            &[
                ("reader", vec![]),
                ("writer", vec![uses("main", &[WriteAccess])]),
            ],
            &["main"],
        ));
        ensure_app_roles(&setup("", None), &fewer).await.unwrap();
        denied(&reader, "SELECT 1 FROM legacy").await;
        one(&writer, "SELECT count(*)::text FROM legacy").await;

        // A service that is gone logs in no longer, and holds nothing.
        for gone in ["svc_admin", "svc_none"] {
            let mut config = tokio_postgres::Config::new();
            config
                .user(gone)
                .password(role_password(&conn.superuser.password, gone))
                .dbname("main");
            apply_host(&mut config, &conn.host).unwrap();
            assert!(
                config.connect(tokio_postgres::NoTls).await.is_err(),
                "{gone} still logs in"
            );
        }
        assert_eq!(
            one(
                &superuser,
                "SELECT count(*)::text FROM pg_auth_members a \
                 JOIN pg_roles r ON r.oid = a.roleid JOIN pg_roles m ON m.oid = a.member \
                 WHERE 'svc_admin' IN (r.rolname, m.rolname) OR 'svc_none' IN (r.rolname, m.rolname)"
            )
            .await,
            "0"
        );

        // Nor has the process hosting them what a service that is gone had.
        // It acts as the migrator — the database's owner — only when it asks
        // to, as `WithMigrator` does.
        denied(&app, "TRUNCATE legacy").await;
        app.batch_execute(
            "SELECT set_config('role', pg_get_userbyid(datdba)::text, false) \
             FROM pg_database WHERE datname = current_database()",
        )
        .await
        .unwrap();
        assert_eq!(
            one(&app, "SELECT current_user::text").await,
            "db_main_admin"
        );
        app.batch_execute("TRUNCATE legacy; ALTER TABLE fresh ADD COLUMN y int")
            .await
            .unwrap();
        app.batch_execute("RESET ROLE").await.unwrap();

        // A test database's template and its clones are the admin's too, and
        // share its roles.
        drop((superuser, reader, writer, admin, none, app));
        let template = setup("main_tmpl", Some(roles.clone()));
        create_template_database(&template).await.unwrap();
        let client = connect_maintenance(&template).await.unwrap();
        clone_database_from_template(&client, "main_clone", "main_tmpl", Some(&roles), None)
            .await
            .unwrap();
        drop(client);
        let writer = connect(&conn, "svc_writer", "main_clone").await;
        writer
            .batch_execute("INSERT INTO legacy (v) VALUES ('clone')")
            .await
            .unwrap();
        assert_eq!(
            one(
                &writer,
                "SELECT pg_get_userbyid(datdba)::text FROM pg_database WHERE datname = 'main_clone'"
            )
            .await,
            "db_main_admin"
        );
        drop(writer);

        driver.destroy_cluster(&id).await.unwrap();
    }
}
