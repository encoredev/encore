//! What a migration keeps on this machine only, in the daemon's management
//! database: each agent session's ACP session and MCP token, the snapshots
//! of the working tree, and the environment agents start in. The record
//! itself is in the checkout (see [`record`](super::record)).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use encore_migrate::rusqlite::params;

use crate::daemon::store::{DaemonStore, StoreError, opt};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Which migration: a checkout of an app.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub app_key: String,
    pub workspace: String,
}

/// An agent session, as this machine knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSession {
    pub key: Key,
    pub session: String,
    pub agent: String,
    /// The agent's own session id, once it has one.
    pub acp_session: Option<String>,
    pub token: String,
}

#[derive(Clone)]
pub struct Store {
    db: Arc<DaemonStore>,
}

impl Store {
    pub fn new(db: Arc<DaemonStore>) -> Self {
        Self { db }
    }

    /// The agent session `session` of the migration, made (with a new token)
    /// if it has none.
    pub fn agent_session(
        &self,
        key: &Key,
        session: &str,
        agent: &str,
    ) -> Result<AgentSession, StoreError> {
        self.db.transaction(|tx| {
            if let Some(found) = opt(tx.query_row(
                "SELECT agent, acp_session, token FROM migration_agent_session
                 WHERE app_key = ?1 AND workspace = ?2 AND session = ?3",
                params![key.app_key, key.workspace, session],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            ))? {
                let (was, acp_session, token) = found;
                // Another agent can't resume the last one's session.
                let acp_session = (was == agent && !acp_session.is_empty()).then_some(acp_session);
                if was != agent {
                    tx.execute(
                        "UPDATE migration_agent_session SET agent = ?4, acp_session = '',
                         updated = ?5 WHERE app_key = ?1 AND workspace = ?2 AND session = ?3",
                        params![key.app_key, key.workspace, session, agent, now_ms()],
                    )?;
                }
                return Ok(AgentSession {
                    key: key.clone(),
                    session: session.to_string(),
                    agent: agent.to_string(),
                    acp_session,
                    token,
                });
            }
            let token = new_token();
            tx.execute(
                "INSERT INTO migration_agent_session
                 (app_key, workspace, session, agent, acp_session, token, updated)
                 VALUES (?1, ?2, ?3, ?4, '', ?5, ?6)",
                params![key.app_key, key.workspace, session, agent, token, now_ms()],
            )?;
            Ok(AgentSession {
                key: key.clone(),
                session: session.to_string(),
                agent: agent.to_string(),
                acp_session: None,
                token,
            })
        })
    }

    /// Records the agent's own id for a session, to resume it with.
    pub fn set_acp_session(
        &self,
        key: &Key,
        session: &str,
        acp_session: &str,
    ) -> Result<(), StoreError> {
        self.db.query(|conn| {
            conn.execute(
                "UPDATE migration_agent_session SET acp_session = ?4, updated = ?5
                 WHERE app_key = ?1 AND workspace = ?2 AND session = ?3",
                params![key.app_key, key.workspace, session, acp_session, now_ms()],
            )?;
            Ok(())
        })
    }

    /// The agent session a token was given to.
    pub fn by_token(&self, token: &str) -> Result<Option<AgentSession>, StoreError> {
        self.db.query(|conn| {
            opt(conn.query_row(
                "SELECT app_key, workspace, session, agent, acp_session
                 FROM migration_agent_session WHERE token = ?1",
                params![token],
                |row| {
                    let acp_session: String = row.get(4)?;
                    Ok(AgentSession {
                        key: Key {
                            app_key: row.get(0)?,
                            workspace: row.get(1)?,
                        },
                        session: row.get(2)?,
                        agent: row.get(3)?,
                        acp_session: (!acp_session.is_empty()).then_some(acp_session),
                        token: token.to_string(),
                    })
                },
            ))
        })
    }

    /// A snapshot the migration named.
    pub fn tree(&self, key: &Key, name: &str) -> Result<Option<String>, StoreError> {
        self.db.query(|conn| {
            opt(conn.query_row(
                "SELECT tree FROM migration_tree
                 WHERE app_key = ?1 AND workspace = ?2 AND name = ?3",
                params![key.app_key, key.workspace, name],
                |row| row.get(0),
            ))
        })
    }

    pub fn set_tree(&self, key: &Key, name: &str, tree: &str) -> Result<(), StoreError> {
        self.db.query(|conn| {
            conn.execute(
                "INSERT INTO migration_tree (app_key, workspace, name, tree, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (app_key, workspace, name)
                 DO UPDATE SET tree = excluded.tree, updated = excluded.updated",
                params![key.app_key, key.workspace, name, tree, now_ms()],
            )?;
            Ok(())
        })
    }

    /// The environment the migration's agents start in, if a client has
    /// given one.
    pub fn environment(&self, key: &Key) -> Result<Option<Vec<String>>, StoreError> {
        let text: Option<String> = self.db.query(|conn| {
            opt(conn.query_row(
                "SELECT environ FROM migration_environment
                 WHERE app_key = ?1 AND workspace = ?2",
                params![key.app_key, key.workspace],
                |row| row.get(0),
            ))
        })?;
        Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
    }

    pub fn set_environment(&self, key: &Key, environ: &[String]) -> Result<(), StoreError> {
        let text = serde_json::to_string(environ).unwrap_or_else(|_| "[]".to_string());
        self.db.query(|conn| {
            conn.execute(
                "INSERT INTO migration_environment (app_key, workspace, environ, updated)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (app_key, workspace)
                 DO UPDATE SET environ = excluded.environ, updated = excluded.updated",
                params![key.app_key, key.workspace, text, now_ms()],
            )?;
            Ok(())
        })
    }
}

/// A token for an agent session's MCP server: not a secret against anything
/// on this machine (nothing is), only a name that can't be guessed or
/// mistaken for another session's.
fn new_token() -> String {
    let mut bytes = [0u8; 18];
    getrandom(&mut bytes);
    hex::encode(bytes)
}

fn getrandom(bytes: &mut [u8]) {
    use ring::rand::SecureRandom as _;
    if ring::rand::SystemRandom::new().fill(bytes).is_err() {
        // Not for secrecy (see `new_token`): a v4 uuid's randomness will do.
        let id = uuid::Uuid::new_v4();
        for (b, r) in bytes.iter_mut().zip(id.as_bytes().iter().cycle()) {
            *b = *r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> Key {
        Key {
            app_key: "shop".into(),
            workspace: "default".into(),
        }
    }

    #[tokio::test]
    async fn a_session_keeps_its_token_and_resumes_only_with_the_same_agent() {
        let store = Store::new(Arc::new(DaemonStore::in_memory().await.unwrap()));
        let first = store.agent_session(&key(), "orders", "claude-acp").unwrap();
        assert_eq!(first.acp_session, None);
        store.set_acp_session(&key(), "orders", "sess-1").unwrap();

        let again = store.agent_session(&key(), "orders", "claude-acp").unwrap();
        assert_eq!(again.token, first.token);
        assert_eq!(again.acp_session.as_deref(), Some("sess-1"));
        assert_eq!(
            store.by_token(&first.token).unwrap().unwrap().session,
            "orders"
        );

        // Another agent starts afresh, under the same token.
        let other = store.agent_session(&key(), "orders", "codex-acp").unwrap();
        assert_eq!(other.token, first.token);
        assert_eq!(other.acp_session, None);

        let lead = store.agent_session(&key(), "lead", "claude-acp").unwrap();
        assert_ne!(lead.token, first.token);
        assert!(store.by_token("nope").unwrap().is_none());
    }

    #[tokio::test]
    async fn trees_and_the_environment_are_kept_per_migration() {
        let store = Store::new(Arc::new(DaemonStore::in_memory().await.unwrap()));
        assert_eq!(store.tree(&key(), "service:orders").unwrap(), None);
        store.set_tree(&key(), "service:orders", "abc").unwrap();
        store.set_tree(&key(), "service:orders", "def").unwrap();
        assert_eq!(
            store.tree(&key(), "service:orders").unwrap().as_deref(),
            Some("def")
        );
        assert_eq!(store.environment(&key()).unwrap(), None);
        store
            .set_environment(&key(), &["PATH=/usr/bin".to_string()])
            .unwrap();
        assert_eq!(
            store.environment(&key()).unwrap(),
            Some(vec!["PATH=/usr/bin".to_string()])
        );
    }
}
