//! Transactions through a real runtime and server: the builder's options
//! begin what they say.
//!
//! `#[ignore]`d so a plain `cargo test` stays hermetic. Run them with a server
//! reachable at `ENCORE_TEST_PG` (defaulting to a local trust-auth cluster):
//!
//! ```sh
//! cargo test -p encore-dev --test postgres_transactions -- --ignored
//! ```

use encore::storage::postgres::{Database, IsolationLevel, Transaction};

#[path = "support/postgres.rs"]
mod support;

static DB: Database = Database::named("transactions");

/// What a setting of the builder's begins: the transaction's isolation,
/// access mode and deferrability.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a PostgreSQL server at ENCORE_TEST_PG"]
async fn options() {
    support::setup("transactions");
    let show = |tx: Transaction<'static>| async move {
        let row = tx
            .query_one(
                "SELECT current_setting('transaction_isolation'), \
                 current_setting('transaction_read_only'), \
                 current_setting('transaction_deferrable')",
                &[],
            )
            .await
            .expect("show");
        tx.rollback().await.expect("rollback");
        (
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
        )
    };
    let tx = DB.transaction().await.expect("begin");
    assert_eq!(
        show(tx).await,
        ("read committed".into(), "off".into(), "off".into())
    );
    let tx = DB
        .build_transaction()
        .isolation_level(IsolationLevel::Serializable)
        .read_only(true)
        .deferrable(true)
        .start()
        .await
        .expect("begin");
    assert_eq!(
        show(tx).await,
        ("serializable".into(), "on".into(), "on".into())
    );
    let tx = DB
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(false)
        .start()
        .await
        .expect("begin");
    assert_eq!(
        show(tx).await,
        ("repeatable read".into(), "off".into(), "off".into())
    );
    let tx = DB.read().transaction().await.expect("begin");
    assert_eq!(show(tx).await.1, "on");
}
