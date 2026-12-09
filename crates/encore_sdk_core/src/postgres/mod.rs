mod client;
mod error;
mod lexer;
mod manager;
pub mod numeric;
mod proxy_socket;
mod sanitize;
pub(crate) mod summary;
mod transaction;
mod val;

#[cfg(test)]
mod tests;

pub(crate) use client::Instruments;
pub use client::{
    Access, ConnClient, Connection, Cursor, Error, Pool, PooledClient, QuerySpan, Row,
};
pub use error::{DatabaseError, ErrorCode, ErrorDetails};
pub use manager::{Database, DatabaseImpl, Manager, ManagerConfig, ReadOnlyPoolConfig};
pub use transaction::{IsolationLevel, Transaction, TransactionOptions};
pub use val::{RowValue, interval_iso8601};

/// What a query span records of a Postgres query.
pub(crate) struct QueryInfo {
    /// `db.query.text`: the query with literals replaced by `?`, no longer
    /// than the query.
    pub text: String,
    /// `db.query.summary`, if the query has an operation.
    pub summary: Option<String>,
}

/// The [`QueryInfo`] of `query`; `None` if it does not tokenize, so it cannot
/// be sanitized.
pub(crate) fn query_info(query: &str) -> Option<QueryInfo> {
    let tokens = lexer::tokenize(query)?;
    Some(QueryInfo {
        text: sanitize::sanitize_tokens(query.len(), &tokens),
        summary: summary::summarize_tokens(&tokens),
    })
}

/// A query's [`QueryInfo`], as its span and its metrics take it: shared, so
/// that a span's attributes cost no copy of the text.
#[derive(Clone)]
pub(crate) struct SharedQueryInfo {
    pub text: std::sync::Arc<str>,
    pub summary: Option<std::sync::Arc<str>>,
}

/// [`query_info`], remembered by the thread for the queries it last ran. A
/// service runs the same few queries over and over, and tokenizing one costs
/// more than the rest of starting its span. Each thread keeps its own, so
/// that looking one up takes no lock; a query too long to be one of those
/// few is not kept.
pub(crate) fn query_info_cached(query: &str) -> Option<SharedQueryInfo> {
    use std::cell::RefCell;
    use std::hash::{Hash, Hasher};

    const SLOTS: usize = 64;
    const MAX_QUERY_LEN: usize = 4096;
    type Slot = Option<(Box<str>, Option<SharedQueryInfo>)>;
    thread_local! {
        static CACHE: RefCell<[Slot; SLOTS]> = const { RefCell::new([const { None }; SLOTS]) };
    }

    let compute = || {
        query_info(query).map(|info| SharedQueryInfo {
            text: info.text.into(),
            summary: info.summary.map(Into::into),
        })
    };
    if query.len() > MAX_QUERY_LEN {
        return compute();
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    query.hash(&mut hasher);
    let slot = hasher.finish() as usize % SLOTS;
    CACHE
        .try_with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some((kept, info)) = &cache[slot]
                && &**kept == query
            {
                return info.clone();
            }
            let info = compute();
            cache[slot] = Some((query.into(), info.clone()));
            info
        })
        .unwrap_or_else(|_| compute())
}
