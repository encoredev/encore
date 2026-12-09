//! A mounted database on a server kept on disk is read as commands touch its
//! keys, and a persistent one is dropped from memory, once written, to fit
//! within the memory limit.

mod helpers;

use std::path::Path;
use std::time::Duration;

use encore_miniredis::Miniredis;
use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;

/// A server kept in `dir`, writing to it only when told to (or on closing).
async fn open(dir: &Path, max_memory: Option<u64>) -> Miniredis {
    let mut builder = Miniredis::builder()
        .data_dir(dir)
        .persist_every(Duration::from_secs(3600));
    if let Some(max) = max_memory {
        builder = builder.max_memory(max);
    }
    builder.run().await.unwrap()
}

/// A client of `m`, on the database it mounted as `name`.
async fn connect(m: &Miniredis, name: &str, persistent: bool) -> MultiplexedConnection {
    let db = m.mount(name, persistent);
    let url = format!("{}/{db}", m.redis_url());
    redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

/// A server in `dir` whose database `ledger` holds `rows` rows of 1 KiB, all
/// written, and none read since it started.
async fn with_ledger(dir: &Path, rows: usize, max_memory: Option<u64>) -> Miniredis {
    {
        let m = open(dir, None).await;
        let mut c = connect(&m, "ledger", true).await;
        for i in 0..rows {
            let _: () = c.set(format!("row{i:03}"), "x".repeat(1024)).await.unwrap();
        }
        let _: () = c.set("count", rows).await.unwrap();
        m.close().await;
    }
    open(dir, max_memory).await
}

#[tokio::test]
async fn keys_are_read_as_commands_touch_them() {
    let dir = tempfile::tempdir().unwrap();
    let m = with_ledger(dir.path(), 50, Some(1 << 30)).await;
    let mut c = connect(&m, "ledger", true).await;
    assert_eq!(m.used_memory(), Some(0), "nothing is read on mounting");

    let row: String = c.get("row007").await.unwrap();
    assert_eq!(row.len(), 1024);
    let used = m.used_memory().unwrap();
    assert!(used > 1024 && used < 2 * 1024, "one row read: {used}");

    // An update builds on what is on disk.
    let count: i64 = c.incr("count", 1).await.unwrap();
    assert_eq!(count, 51);
    let missing: Option<String> = c.get("nothing").await.unwrap();
    assert_eq!(missing, None);
}

#[tokio::test]
async fn commands_on_every_key_read_the_whole_database() {
    let dir = tempfile::tempdir().unwrap();
    let m = with_ledger(dir.path(), 20, None).await;
    let mut c = connect(&m, "ledger", true).await;

    let keys: Vec<String> = c.keys("row*").await.unwrap();
    assert_eq!(keys.len(), 20);
    let size: i64 = redis::cmd("DBSIZE").query_async(&mut c).await.unwrap();
    assert_eq!(size, 21);

    // FLUSHDB empties what was on disk only, too.
    let _: () = redis::cmd("FLUSHDB").query_async(&mut c).await.unwrap();
    m.close().await;
    let m = open(dir.path(), None).await;
    assert!(m.db(m.mount("ledger", true)).keys().is_empty());
}

#[tokio::test]
async fn a_key_deleted_and_not_yet_written_stays_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let m = with_ledger(dir.path(), 5, None).await;
    let mut c = connect(&m, "ledger", true).await;

    let _: () = c.del("row001").await.unwrap();
    // Not on disk yet, but deleted in memory: the disk's copy is stale.
    let gone: Option<String> = c.get("row001").await.unwrap();
    assert_eq!(gone, None);
    let keys: Vec<String> = c.keys("row*").await.unwrap();
    assert_eq!(keys.len(), 4);
}

#[tokio::test]
async fn a_persistent_database_bigger_than_the_limit_fits_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let limit = 20 * 1024;
    let m = with_ledger(dir.path(), 100, Some(limit)).await;
    let mut c = connect(&m, "ledger", true).await;

    // Every row read, one at a time: each is dropped again to make room for
    // the next, and none is lost.
    for i in 0..100 {
        let row: String = c.get(format!("row{i:03}")).await.unwrap();
        assert_eq!(row.len(), 1024, "row{i:03}");
    }
    assert!(m.used_memory().unwrap() <= limit);

    // Written keys stay until they are on disk, then fit too.
    for i in 0..50 {
        let _: () = c.set(format!("new{i:02}"), "y".repeat(1024)).await.unwrap();
    }
    assert!(
        m.used_memory().unwrap() > limit,
        "unwritten keys are never dropped"
    );
    m.persist().await.unwrap();
    assert!(m.used_memory().unwrap() <= limit);
    let new: String = c.get("new00").await.unwrap();
    assert_eq!(new.len(), 1024);
    let keys: Vec<String> = c.keys("*").await.unwrap();
    assert_eq!(keys.len(), 151);
}

#[tokio::test]
async fn a_cache_over_the_limit_is_still_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let m = open(dir.path(), Some(20 * 1024)).await;
    let mut c = connect(&m, "cache", false).await;
    for i in 0..100 {
        let _: () = c.set(format!("k{i:03}"), "x".repeat(1024)).await.unwrap();
    }
    m.persist().await.unwrap();
    let first: Option<String> = c.get("k000").await.unwrap();
    assert_eq!(first, None, "evicted from a cache is gone, on disk too");
}

#[tokio::test]
async fn transactions_scripts_and_blocking_commands_read_their_keys() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path(), None).await;
        let mut c = connect(&m, "jobs", true).await;
        let _: () = c.set("a", 1).await.unwrap();
        let _: () = c.rpush("queue", "job").await.unwrap();
        m.close().await;
    }
    let m = open(dir.path(), None).await;
    let mut c = connect(&m, "jobs", true).await;

    let (a,): (i64,) = redis::pipe()
        .atomic()
        .incr("a", 1)
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(a, 2);

    let script: i64 = redis::Script::new("return redis.call('INCR', 'a')")
        .invoke_async(&mut c)
        .await
        .unwrap();
    assert_eq!(script, 3);

    let popped: Option<(String, String)> = c.blpop("queue", 1.0).await.unwrap();
    assert_eq!(popped, Some(("queue".to_owned(), "job".to_owned())));
}

#[tokio::test]
async fn the_direct_api_reads_keys_too() {
    let dir = tempfile::tempdir().unwrap();
    let m = with_ledger(dir.path(), 3, None).await;
    let ledger = m.db(m.mount("ledger", true));
    assert_eq!(ledger.get("count").as_deref(), Some("3"));
    assert_eq!(ledger.keys().len(), 4);
}
