//! The protocol state machine.
//!
//! A [`Session`] consumes the frontend and backend message streams of a single
//! connection and correlates them into high-level [`trace::Event`]s. It tracks
//! prepared statements, portals, and per-execute row counts so it can report
//! exactly which SQL ran, with what arguments, and how many rows each execute
//! scanned (including partial cursor fetches).
//!
//! Startup must be consumed before the query phase is fed here; call
//! [`Session::note_startup`] if you want the connecting user/database recorded.

use std::collections::HashMap;

use bytes::BytesMut;
use postgres_protocol::Oid;
use postgres_protocol::message::backend::Message as BackendMessage;

use crate::backend;
use crate::canonical::canonicalize;
use crate::error::ParseError;
use crate::frontend::{self, Target};
use crate::startup::{self, StartupData};
use crate::trace::{Event, PgError, TxnStatus};
use crate::value::ParamValue;

/// Which side of the connection a byte stream came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Client -> server (frontend messages).
    Frontend,
    /// Server -> client (backend messages).
    Backend,
}

/// A prepared statement tracked by the session.
#[derive(Debug, Clone)]
struct Prepared {
    query: String,
    canonical: Option<String>,
    param_types: Vec<Oid>,
}

/// A bound portal tracked by the session.
#[derive(Debug, Clone)]
struct Portal {
    statement: String,
}

/// Correlates a connection's message stream into [`Event`]s.
#[derive(Debug, Default)]
pub struct Session {
    user: Option<String>,
    database: Option<String>,

    prepared: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,

    /// The portal (or `None` for simple queries) currently being executed.
    exec_portal: Option<String>,
    /// Rows seen for the in-flight execute since the last terminator.
    row_count: u64,
    /// Whether the in-flight execute is row-returning (saw a `RowDescription`).
    saw_row_desc: bool,
    /// The most recent `Describe`, so a `ParameterDescription` can be attributed.
    last_describe: Option<(Target, String)>,
}

impl Session {
    /// Create a fresh session (query phase, startup already consumed).
    pub fn new() -> Session {
        Session::default()
    }

    /// Record connection info parsed from the startup message.
    pub fn note_startup(&mut self, info: &StartupData) {
        self.user = startup::param(info, "user");
        self.database = startup::param(info, "database");
    }

    /// The connecting user, if [`note_startup`](Session::note_startup) was called.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// The target database, if [`note_startup`](Session::note_startup) was called.
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// Parse and consume every complete message in `buf` for one direction,
    /// returning the events produced. Leaves any trailing partial message in
    /// `buf` for the next call.
    pub fn feed(&mut self, dir: Direction, buf: &mut BytesMut) -> Result<Vec<Event>, ParseError> {
        let mut events = Vec::new();
        match dir {
            Direction::Frontend => {
                while let Some(msg) = frontend::Message::parse(buf)? {
                    events.extend(self.on_frontend(msg));
                }
            }
            Direction::Backend => {
                while let Some(msg) = BackendMessage::parse(buf)? {
                    events.extend(self.on_backend(&msg));
                }
            }
        }
        Ok(events)
    }

    /// Feed a single parsed frontend message.
    pub fn on_frontend(&mut self, msg: frontend::Message) -> Vec<Event> {
        match msg {
            frontend::Message::Query(q) => {
                self.begin_execute(None);
                let canonical = canonicalize(&q.sql);
                vec![Event::SimpleQuery {
                    sql: q.sql,
                    canonical,
                }]
            }
            frontend::Message::Parse(p) => {
                let canonical = canonicalize(&p.query);
                self.prepared.insert(
                    p.statement.clone(),
                    Prepared {
                        query: p.query.clone(),
                        canonical: canonical.clone(),
                        param_types: p.param_types.clone(),
                    },
                );
                vec![Event::Prepare {
                    statement: p.statement,
                    sql: p.query,
                    canonical,
                    param_types: p.param_types,
                }]
            }
            frontend::Message::Bind(b) => {
                let param_types = self
                    .prepared
                    .get(&b.statement)
                    .map(|p| p.param_types.clone())
                    .unwrap_or_default();

                let params: Vec<ParamValue> = b
                    .params
                    .iter()
                    .enumerate()
                    .map(|(i, raw)| {
                        let oid = param_types.get(i).copied();
                        ParamValue::decode(b.format_for(i), oid, raw.clone())
                    })
                    .collect();

                self.portals.insert(
                    b.portal.clone(),
                    Portal {
                        statement: b.statement.clone(),
                    },
                );

                vec![Event::Bind {
                    portal: b.portal,
                    statement: b.statement,
                    params,
                }]
            }
            frontend::Message::Describe(d) => {
                self.last_describe = Some((d.target, d.name));
                Vec::new()
            }
            frontend::Message::Execute(e) => {
                let (statement, sql, canonical) = match self.portals.get(&e.portal) {
                    Some(portal) => match self.prepared.get(&portal.statement) {
                        Some(prep) => (
                            portal.statement.clone(),
                            prep.query.clone(),
                            prep.canonical.clone(),
                        ),
                        None => (portal.statement.clone(), String::new(), None),
                    },
                    None => (String::new(), String::new(), None),
                };
                self.begin_execute(Some(e.portal.clone()));
                vec![Event::Execute {
                    portal: e.portal,
                    statement,
                    sql,
                    canonical,
                    max_rows: e.max_rows,
                }]
            }
            frontend::Message::Close(c) => match c.target {
                Target::Statement => {
                    self.prepared.remove(&c.name);
                    vec![Event::CloseStatement { name: c.name }]
                }
                Target::Portal => {
                    self.portals.remove(&c.name);
                    vec![Event::ClosePortal { name: c.name }]
                }
                Target::Unknown(_) => Vec::new(),
            },
            // No trace-relevant state for these.
            frontend::Message::Sync
            | frontend::Message::Flush
            | frontend::Message::Terminate
            | frontend::Message::CopyData(_)
            | frontend::Message::CopyDone
            | frontend::Message::CopyFail(_)
            | frontend::Message::PasswordMessage(_)
            | frontend::Message::Unknown { .. } => Vec::new(),
        }
    }

    /// Feed a single parsed backend message.
    pub fn on_backend(&mut self, msg: &BackendMessage) -> Vec<Event> {
        match msg {
            BackendMessage::DataRow(_) => {
                self.row_count += 1;
                Vec::new()
            }
            BackendMessage::RowDescription(body) => {
                self.saw_row_desc = true;
                vec![Event::RowDescription {
                    columns: backend::row_description_columns(body),
                }]
            }
            BackendMessage::ParameterDescription(body) => {
                // Attribute inferred parameter OIDs to the last-described statement,
                // improving binary argument decoding for a subsequent Bind.
                if let Some((Target::Statement, name)) = &self.last_describe
                    && let Some(prep) = self.prepared.get_mut(name)
                    && prep.param_types.is_empty()
                {
                    prep.param_types = backend::parameter_oids(body);
                }
                Vec::new()
            }
            BackendMessage::CommandComplete(body) => {
                let (tag, rows_affected) = backend::command_tag(body);
                let mut events = self.flush_rows(false);
                events.push(Event::CommandComplete { tag, rows_affected });
                self.reset_execute();
                events
            }
            BackendMessage::PortalSuspended => {
                // A cursor fetch stopped at its row limit; report the partial scan
                // but keep the execute context alive for the next fetch.
                let events = self.flush_rows(true);
                self.row_count = 0;
                self.saw_row_desc = false;
                events
            }
            BackendMessage::EmptyQueryResponse => {
                let mut events = self.flush_rows(false);
                events.push(Event::CommandComplete {
                    tag: String::new(),
                    rows_affected: None,
                });
                self.reset_execute();
                events
            }
            BackendMessage::ErrorResponse(body) => {
                let err: PgError = backend::error_fields(body);
                self.reset_execute();
                vec![Event::Error(err)]
            }
            BackendMessage::ReadyForQuery(body) => {
                self.reset_execute();
                vec![Event::ReadyForQuery {
                    txn_status: TxnStatus::from_byte(body.status()),
                }]
            }
            // Confirmations and connection-level messages carry no trace state.
            _ => Vec::new(),
        }
    }

    /// Begin a new execute context (simple query = `None` portal).
    fn begin_execute(&mut self, portal: Option<String>) {
        self.exec_portal = portal;
        self.row_count = 0;
        self.saw_row_desc = false;
    }

    /// Emit a `Rows` event for the in-flight execute if it scanned rows (or was
    /// a row-returning query). Does not reset the counter.
    fn flush_rows(&mut self, suspended: bool) -> Vec<Event> {
        if self.row_count > 0 || self.saw_row_desc {
            vec![Event::Rows {
                portal: self.exec_portal.clone(),
                scanned: self.row_count,
                suspended,
            }]
        } else {
            Vec::new()
        }
    }

    /// Clear per-execute state after a command finishes or the connection resets.
    fn reset_execute(&mut self) {
        self.exec_portal = None;
        self.row_count = 0;
        self.saw_row_desc = false;
    }
}
