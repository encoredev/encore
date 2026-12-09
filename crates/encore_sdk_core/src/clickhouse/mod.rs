//! ClickHouse databases: what the SDKs query through.
//!
//! A database is reached over ClickHouse's HTTP interface with the user of
//! the access level a handle has (see [`Access`]), as the runtime config's
//! `ClickHouseDatabase` names them. There are no connections to hold or
//! transactions: every call is one request. Parameters are bound on the
//! server (`{name:Type}` in the SQL), never spliced into it.

mod database;
mod manager;
#[cfg(test)]
mod tests;

pub use database::{Access, Database, Insert, InsertRows, Query, Rows};
pub use encore_clickhouse::{Column, Error, Summary, Type, Value, infer_type, quote_table};
pub use manager::{Manager, ManagerConfig};
