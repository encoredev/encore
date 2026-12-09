//! PostgreSQL wire-protocol parser and operation tracer.
//!
//! This crate parses the PostgreSQL frontend/backend message protocol and
//! correlates the message stream into a high-level trace of database
//! operations: executed queries, their arguments, a canonicalized form of each
//! query (`where x = 1` -> `where x = $1`), rows scanned from cursors, prepared
//! statements, and portals. It supports both the **simple** and **extended**
//! query protocols.
//!
//! It is deliberately I/O-free and async-free: feed it bytes (or already-parsed
//! messages) and it emits [`trace::Event`]s. This lets it sit inside a proxy's
//! byte-copy loop or be driven from captured byte dumps in tests.
//!
//! # What we reuse
//!
//! Backend (server -> client) message parsing is reused wholesale from
//! [`postgres_protocol::message::backend`], and startup parsing from
//! [`postgres_protocol::message::startup`]. The frontend (client -> server)
//! parser lives here in [`frontend`] because `postgres-protocol`'s `frontend`
//! module only *serializes* messages.
//!
//! # Typical use
//!
//! ```no_run
//! use bytes::BytesMut;
//! use encore_pgproto::{Session, Direction};
//!
//! let mut session = Session::new();
//! let mut client_bytes = BytesMut::new(); // bytes sent by the client
//! let mut server_bytes = BytesMut::new(); // bytes sent by the server
//!
//! // Startup must already be consumed before feeding query-phase bytes.
//! let events = session.feed(Direction::Frontend, &mut client_bytes).unwrap();
//! let more = session.feed(Direction::Backend, &mut server_bytes).unwrap();
//! # let _ = (events, more);
//! ```

pub mod backend;
pub mod canonical;
pub mod error;
pub mod frontend;
pub mod session;
pub mod startup;
pub mod trace;
pub mod value;

pub use error::ParseError;
pub use session::{Direction, Session};
pub use trace::{Event, Operation, TraceRecorder};
pub use value::ParamValue;

/// A PostgreSQL object identifier, re-exported from `postgres-protocol`.
pub use postgres_protocol::Oid;
