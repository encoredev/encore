//! What an app needs of the optional components, worked out from its parse:
//! the runtime of each language its services are in (and the gateway variant
//! for a service hosting a gateway), Postgres when it has a database run on
//! the native driver, and an optional Postgres extension its migrations
//! create.

use std::collections::BTreeMap;
use std::path::Path;

use encore_lib::components::Manifest;
use encore_parser::ir::{Resource, ServiceLang};
use encore_parser::queries::AppMetadata;

/// The components `metadata` needs, each with why: `"runtime/go" → "the
/// service billing"`.
pub fn needs(
    metadata: &AppMetadata,
    app_root: &Path,
    manifest: &Manifest,
) -> BTreeMap<String, String> {
    let mut needs = BTreeMap::new();
    for service in &metadata.services {
        let runtime = match service.lang {
            // A release's gets the SDK from its `go.mod`.
            ServiceLang::Go if crate::sdk_deps::go_release().is_some() => continue,
            ServiceLang::Go => "go",
            ServiceLang::TypeScript => "ts",
            ServiceLang::Python => "python",
            // Its SDK is compiled from source.
            ServiceLang::Rust => continue,
        };
        needs
            .entry(format!("runtime/{runtime}"))
            .or_insert_with(|| format!("the service {}", service.name));
        // Go's gateway variant is in its runtime (see RELEASE_COMPONENTS).
        if service.gateway.is_some() && runtime != "go" {
            needs
                .entry(format!("runtime/{runtime}-gateway"))
                .or_insert_with(|| format!("the gateway {}", service.name));
        }
    }

    let native = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .ok()
        .and_then(|s| s.postgres_driver().ok())
        .is_none_or(|d| d == encore_lib::settings::PostgresDriver::Native);
    for resource in &metadata.resources {
        let Resource::SqlDatabase(db) = &resource.resource else {
            continue;
        };
        if !native {
            break;
        }
        needs
            .entry("postgres".to_string())
            .or_insert_with(|| format!("the database {}", db.name));
        for migration in db.migrations.iter().filter(|m| m.is_up) {
            let Ok(sql) = std::fs::read_to_string(&migration.path) else {
                continue;
            };
            for extension in created_extensions(&sql) {
                if let Some(entry) = manifest.providing(&extension) {
                    needs.entry(entry.name.to_string()).or_insert_with(|| {
                        format!(
                            "CREATE EXTENSION {extension} in the database {}'s migrations",
                            db.name
                        )
                    });
                }
            }
        }
    }
    // ClickHouse runs on the component unless the driver is Docker's or
    // ENCORE_CLICKHOUSE_BIN names a binary of the developer's own.
    let clickhouse = metadata.resources.iter().find_map(|r| match &r.resource {
        Resource::ClickHouseDatabase(db) => Some(db.name.clone()),
        _ => None,
    });
    if let Some(db) = clickhouse {
        let native = encore_lib::settings::ResolvedSettings::for_app(app_root)
            .ok()
            .and_then(|s| s.clickhouse_driver().ok())
            .unwrap_or_else(encore_lib::settings::ClickHouseDriver::platform_default)
            == encore_lib::settings::ClickHouseDriver::Native;
        let own_binary = std::env::var_os(crate::daemon::infra::clickhouse::BIN_ENV)
            .is_some_and(|bin| !bin.is_empty());
        if native && !own_binary && manifest.get("clickhouse").is_some() {
            needs
                .entry("clickhouse".to_string())
                .or_insert_with(|| format!("the ClickHouse database {db}"));
        }
    }
    needs
}

/// The extensions `CREATE EXTENSION` statements in `sql` create, by name, in
/// lowercase as Postgres folds an unquoted name.
pub fn created_extensions(sql: &str) -> Vec<String> {
    let sql = strip_comments(sql);
    let lower = sql.to_ascii_lowercase();
    let mut found = Vec::new();
    let mut rest = lower.as_str();
    let mut offset = 0;
    while let Some(at) = rest.find("create") {
        let start = offset + at + "create".len();
        offset = start;
        rest = &lower[start..];
        let Some(after) = keyword(rest, "extension") else {
            continue;
        };
        let after = match keyword(after, "if") {
            Some(a) => match keyword(a, "not").and_then(|a| keyword(a, "exists")) {
                Some(a) => a,
                None => continue,
            },
            None => after,
        };
        let after = after.trim_start();
        // The name as written, from the original text, for a quoted one.
        let at = sql.len() - after.len();
        let name = if let Some(quoted) = sql[at..].strip_prefix('"') {
            quoted.split('"').next().unwrap_or_default().to_string()
        } else {
            after
                .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
                .next()
                .unwrap_or_default()
                .to_string()
        };
        if !name.is_empty() && !found.contains(&name) {
            found.push(name);
        }
    }
    found
}

/// `text` after the keyword `word` and the whitespace before it, if it starts
/// with it as a whole word.
fn keyword<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let text = text.trim_start();
    let rest = text.strip_prefix(word)?;
    let boundary = rest
        .chars()
        .next()
        .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
    boundary.then_some(rest)
}

/// `sql` without its `--` and `/* */` comments, each replaced by a space.
fn strip_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('-', Some('-')) => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                out.push('\n');
            }
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_are_read_from_create_extension_statements() {
        let sql = r#"
            -- CREATE EXTENSION commented_out;
            CREATE EXTENSION IF NOT EXISTS postgis;
            create extension "uuid-ossp" schema public;
            /* create extension also_commented; */
            CREATE TABLE extensions (name text); -- not one
            CREATE EXTENSION postgis_topology CASCADE;
            CREATE EXTENSION IF NOT EXISTS postgis;
        "#;
        assert_eq!(
            created_extensions(sql),
            ["postgis", "uuid-ossp", "postgis_topology"]
        );
        assert!(created_extensions("CREATE EXTENSIONS x").is_empty());
    }
}
