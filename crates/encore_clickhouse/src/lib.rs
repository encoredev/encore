//! A ClickHouse client over the HTTP interface, for the Encore runtime, the
//! daemon and migrations.
//!
//! Parameters are bound on the server: a query names them as `{name:Type}`,
//! and their values travel beside it as `param_<name>`, never spliced into
//! the SQL. Rows are read as `RowBinaryWithNamesAndTypes` and decoded as the
//! response streams in.

mod client;
mod error;
mod rowbinary;
mod split;
pub mod types;
mod value;

pub use client::{
    Client, ClientConfig, Column, Credentials, DEFAULT_MAX_CONNECTIONS, Request, Rows, Summary,
    quote_ident, quote_table,
};
pub use error::Error;
pub use split::split_statements;
pub use types::Type;
pub use value::{Value, infer_type};
