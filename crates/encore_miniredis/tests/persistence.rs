//! A server kept on disk: what it starts from, what it writes back, and the
//! checkpoints a second server can start from.

mod helpers;

use std::path::Path;
use std::time::Duration;

use encore_miniredis::Miniredis;
use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;

/// A server kept in `dir`, writing to it only when told to (or on closing).
async fn open(dir: &Path) -> Miniredis {
    Miniredis::builder()
        .data_dir(dir)
        .persist_every(Duration::from_secs(3600))
        .run()
        .await
        .unwrap()
}

async fn connect(m: &Miniredis) -> MultiplexedConnection {
    redis::Client::open(m.redis_url())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

#[tokio::test]
async fn every_type_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let mut c = connect(&m).await;
        must_ok!(c, "SET", "s", "value");
        must_int!(c, "HSET", "h", "f1", "v1", "f2", "v2"; 2);
        must_int!(c, "RPUSH", "l", "a", "b", "c"; 3);
        must_int!(c, "SADD", "set", "x", "y"; 2);
        must_int!(c, "ZADD", "z", "1.5", "m1", "-2", "m2"; 2);
        must_int!(c, "PFADD", "hll", "a", "b", "c"; 1);
        let _: String = redis::cmd("XADD")
            .arg("st")
            .arg("1-1")
            .arg("k")
            .arg("v")
            .query_async(&mut c)
            .await
            .unwrap();
        must_ok!(c, "XGROUP", "CREATE", "st", "g", "0");
        must_ok!(c, "SELECT", "3");
        must_ok!(c, "SET", "in-db-3", "yes");
        m.close().await;
    }

    let m = open(dir.path()).await;
    let mut c = connect(&m).await;
    must_str!(c, "GET", "s"; "value");
    must_str!(c, "HGET", "h", "f2"; "v2");
    let list: Vec<String> = c.lrange("l", 0, -1).await.unwrap();
    assert_eq!(list, ["a", "b", "c"]);
    let mut set: Vec<String> = c.smembers("set").await.unwrap();
    set.sort();
    assert_eq!(set, ["x", "y"]);
    let z: Vec<(String, f64)> = c.zrange_withscores("z", 0, -1).await.unwrap();
    assert_eq!(z, [("m2".to_owned(), -2.0), ("m1".to_owned(), 1.5)]);
    must_int!(c, "PFCOUNT", "hll"; 3);
    must_int!(c, "XLEN", "st"; 1);
    let groups: Vec<redis::Value> = redis::cmd("XINFO")
        .arg("GROUPS")
        .arg("st")
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(groups.len(), 1);
    must_ok!(c, "SELECT", "3");
    must_str!(c, "GET", "in-db-3"; "yes");
}

#[tokio::test]
async fn deletes_reach_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let mut c = connect(&m).await;
        must_ok!(c, "MSET", "a", "1", "b", "2", "c", "3");
        must_ok!(c, "SELECT", "1");
        must_ok!(c, "SET", "other-db", "1");
        m.persist().await.unwrap();

        must_ok!(c, "SELECT", "0");
        must_int!(c, "DEL", "a"; 1);
        must_ok!(c, "FLUSHDB");
        must_ok!(c, "SET", "after-flush", "1");
        m.close().await;
    }

    let m = open(dir.path()).await;
    assert_eq!(m.keys(), ["after-flush"]);
    assert_eq!(m.db(1).keys(), ["other-db"]);
}

#[tokio::test]
async fn swapped_databases_stay_swapped() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let mut c = connect(&m).await;
        must_ok!(c, "SET", "first", "1");
        must_ok!(c, "SELECT", "1");
        must_ok!(c, "SET", "second", "1");
        m.persist().await.unwrap();
        must_ok!(c, "SWAPDB", "0", "1");
        m.close().await;
    }

    let m = open(dir.path()).await;
    assert_eq!(m.keys(), ["second"]);
    assert_eq!(m.db(1).keys(), ["first"]);
}

#[tokio::test]
async fn ttls_go_on_elapsing_while_the_server_is_down() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let mut c = connect(&m).await;
        must_ok!(c, "SET", "short", "1", "PX", "150");
        must_ok!(c, "SET", "long", "1", "EX", "3600");
        must_ok!(c, "SET", "forever", "1");
        must_int!(c, "HSET", "h", "keep", "1", "drop", "2"; 2);
        // HEXPIRE counts in whole seconds: set a shorter field TTL directly.
        let mut inner = m.shared_state().lock();
        let when = inner.now_ms() + 150;
        inner.db_mut(0).set_field_expiry("h", "drop", when);
        drop(inner);
        m.close().await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let m = open(dir.path()).await;
    assert_eq!(m.keys(), ["forever", "h", "long"]);
    assert_eq!(m.hkeys("h").unwrap(), ["keep"]);
    let left = m.ttl("long").unwrap();
    assert!(left > Duration::from_secs(3590) && left <= Duration::from_secs(3600));
    assert_eq!(m.ttl("forever"), None);
    m.close().await;

    // The key that expired while on disk is deleted from it too.
    let m = open(dir.path()).await;
    assert!(!m.exists("short"));
}

#[tokio::test]
async fn changes_are_written_periodically() {
    let dir = tempfile::tempdir().unwrap();
    let m = Miniredis::builder()
        .data_dir(dir.path())
        .persist_every(Duration::from_millis(20))
        .run()
        .await
        .unwrap();
    m.set("k", "v");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // A checkpoint is a copy of the store: what it holds was on disk.
    let copy = dir.path().with_extension("copy");
    m.checkpoint(&copy).await.unwrap();
    let reopened = open(&copy).await;
    assert_eq!(reopened.get("k"), Some("v".to_owned()));
}

#[tokio::test]
async fn a_checkpoint_starts_a_second_server_that_shares_nothing() {
    let parent = tempfile::tempdir().unwrap();
    let original_dir = parent.path().join("original");
    let fork_dir = parent.path().join("fork");

    let original = open(&original_dir).await;
    // Enough writes, each its own table on disk, that compaction merges some.
    for i in 0..40 {
        original.set(&format!("key{i}"), "before");
        original.persist().await.unwrap();
    }
    let tables = std::fs::read_dir(original_dir.join("tables"))
        .unwrap()
        .count();
    assert!(tables < 40, "{tables} tables: none were compacted");
    original.set("unpersisted", "but checkpointed");
    original.checkpoint(&fork_dir).await.unwrap();

    let fork = open(&fork_dir).await;
    assert_eq!(fork.get("key39"), Some("before".to_owned()));
    assert_eq!(fork.get("unpersisted"), Some("but checkpointed".to_owned()));

    // Both go on writing — and compacting — the files they started out
    // sharing.
    for i in 0..40 {
        original.set(&format!("key{i}"), "original");
        original.persist().await.unwrap();
        fork.set(&format!("key{i}"), "fork");
        fork.del("unpersisted");
        fork.persist().await.unwrap();
    }
    original.close().await;
    fork.close().await;

    let original = open(&original_dir).await;
    let fork = open(&fork_dir).await;
    for i in 0..40 {
        assert_eq!(
            original.get(&format!("key{i}")),
            Some("original".to_owned())
        );
        assert_eq!(fork.get(&format!("key{i}")), Some("fork".to_owned()));
    }
    assert_eq!(
        original.get("unpersisted"),
        Some("but checkpointed".to_owned())
    );
    assert_eq!(fork.get("unpersisted"), None);
}

#[tokio::test]
async fn a_checkpoint_shares_the_files_it_can() {
    let parent = tempfile::tempdir().unwrap();
    let m = open(&parent.path().join("original")).await;
    m.set("k", &"x".repeat(10_000));
    m.persist().await.unwrap();
    m.checkpoint(parent.path().join("fork")).await.unwrap();

    let tables = |name: &str| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(parent.path().join(name).join("tables"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    };
    let (original, fork) = (tables("original"), tables("fork"));
    assert!(!fork.is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let inode = |p: &Path| std::fs::metadata(p).unwrap().ino();
        let original: Vec<u64> = original.iter().map(|p| inode(p)).collect();
        for table in &fork {
            assert!(original.contains(&inode(table)), "{table:?} was copied");
        }
    }
}

#[tokio::test]
async fn a_checkpoint_never_replaces_anything() {
    let parent = tempfile::tempdir().unwrap();
    let m = open(&parent.path().join("original")).await;
    let taken = parent.path().join("taken");
    std::fs::create_dir(&taken).unwrap();
    assert!(m.checkpoint(&taken).await.is_err());

    let in_memory = Miniredis::run().await.unwrap();
    assert!(in_memory.checkpoint(parent.path().join("x")).await.is_err());
}

#[tokio::test]
async fn evicted_keys_are_deleted_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = Miniredis::builder()
            .data_dir(dir.path())
            .persist_every(Duration::from_secs(3600))
            .max_memory(2_000)
            .run()
            .await
            .unwrap();
        for i in 0..100 {
            m.set(&format!("key{i:03}"), &"x".repeat(100));
        }
        m.close().await;
    }

    let m = open(dir.path()).await;
    let keys = m.keys();
    assert!(!keys.is_empty() && keys.len() < 100, "{} keys", keys.len());
    assert!(keys.contains(&"key099".to_owned()));
    assert!(!keys.contains(&"key000".to_owned()));
}

#[tokio::test]
async fn a_server_opened_over_its_limit_evicts() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        for i in 0..100 {
            m.set(&format!("key{i:03}"), &"x".repeat(100));
        }
        m.close().await;
    }

    let m = Miniredis::builder()
        .data_dir(dir.path())
        .max_memory(2_000)
        .run()
        .await
        .unwrap();
    assert!(m.used_memory().unwrap() <= 2_000);
    assert!(m.keys().len() < 100);
}

#[tokio::test]
async fn namespaces_are_not_kept_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        m.namespace("test").set("k", "v");
        m.close().await;
    }
    let m = open(dir.path()).await;
    assert!(m.keys().is_empty());
    assert_eq!(m.namespace("test").get("k"), None);
}

#[tokio::test]
async fn two_servers_never_share_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let first = open(dir.path()).await;
    let second = Miniredis::builder().data_dir(dir.path()).run().await;
    let err = second.err().expect("the store is in use").to_string();
    assert!(err.contains("in use"), "{err}");

    // Free again once the first has gone.
    first.close().await;
    drop(first);
    open(dir.path()).await;
}

#[tokio::test]
async fn a_restarted_server_goes_on_writing_to_its_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = open(dir.path()).await;
    m.set("before", "1");
    m.close().await;
    m.restart().await.unwrap();
    m.set("after", "1");
    m.close().await;

    let m = open(dir.path()).await;
    assert_eq!(m.keys(), ["after", "before"]);
}

#[tokio::test]
async fn a_mounted_database_is_found_by_name_whatever_its_number() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let ledger = m.mount("ledger", true);
        assert_eq!(ledger, 0);
        m.db(ledger).set("row", "1");
        m.close().await;
    }

    let m = open(dir.path()).await;
    // Not read until mounted: nothing is in database 0, nor anywhere else.
    assert!(m.db(0).keys().is_empty());
    let audit = m.mount("audit", false);
    let ledger = m.mount("ledger", true);
    assert_eq!((audit, ledger), (0, 1));
    assert_eq!(m.db(ledger).get("row").as_deref(), Some("1"));
    assert!(m.db(audit).keys().is_empty());
}

#[tokio::test]
async fn named_and_numbered_databases_are_kept_apart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        m.db(5).set("numbered", "1");
        let named = m.mount("cache", false);
        m.db(named).set("named", "1");
        m.close().await;
    }

    let m = open(dir.path()).await;
    assert_eq!(m.db(5).keys(), ["numbered"]);
    let named = m.mount("cache", false);
    assert_ne!(named, 5);
    assert_eq!(m.db(named).keys(), ["named"]);
}

#[tokio::test]
async fn a_persistent_database_is_protected_before_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let ledger = m.mount("ledger", true);
        for i in 0..100 {
            m.db(ledger).set(&format!("row{i:03}"), &"x".repeat(100));
        }
        m.close().await;
    }

    let m = Miniredis::builder()
        .data_dir(dir.path())
        .max_memory(2_000)
        .run()
        .await
        .unwrap();
    let ledger = m.mount("ledger", true);
    assert_eq!(m.db(ledger).keys().len(), 100);
}

#[tokio::test]
async fn a_checkpoint_holds_the_named_databases_too() {
    let parent = tempfile::tempdir().unwrap();
    let m = open(&parent.path().join("original")).await;
    let ledger = m.mount("ledger", true);
    m.db(ledger).set("row", "1");
    m.checkpoint(parent.path().join("fork")).await.unwrap();

    let fork = open(&parent.path().join("fork")).await;
    let ledger = fork.mount("ledger", true);
    assert_eq!(fork.db(ledger).get("row").as_deref(), Some("1"));
}

/// Only the store's own files are taken: not a directory, nor what a symlink
/// left in the store points at.
#[cfg(unix)]
#[tokio::test]
async fn a_checkpoint_takes_only_the_stores_files() {
    let parent = tempfile::tempdir().unwrap();
    let original = parent.path().join("original");
    let m = open(&original).await;
    m.set("k", "v");
    m.persist().await.unwrap();

    let secret = parent.path().join("secret");
    std::fs::write(&secret, "not the store's").unwrap();
    std::os::unix::fs::symlink(&secret, original.join("tables").join("planted")).unwrap();
    std::fs::create_dir(original.join("tables").join("stray")).unwrap();

    let fork = parent.path().join("fork");
    m.checkpoint(&fork).await.unwrap();
    let tables: Vec<String> = std::fs::read_dir(fork.join("tables"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!tables.is_empty());
    assert!(
        !tables
            .iter()
            .any(|name| name == "planted" || name == "stray"),
        "{tables:?}"
    );
    assert_eq!(open(&fork).await.get("k").as_deref(), Some("v"));
}

/// FLUSHALL empties every database stored on disk, mounted or not: one
/// mounted later finds nothing, before the flush is written and after.
#[tokio::test]
async fn flushall_clears_databases_that_are_not_mounted() {
    let dir = tempfile::tempdir().unwrap();
    {
        let m = open(dir.path()).await;
        let ledger = m.mount("ledger", true);
        m.db(ledger).set("row", "1");
        m.close().await;
    }

    let m = open(dir.path()).await;
    let cache = m.mount("cache", false);
    let mut c = redis::Client::open(format!("{}/{cache}", m.redis_url()))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    must_ok!(c, "FLUSHALL");

    // Not written yet, and already gone.
    let ledger = m.mount("ledger", true);
    assert!(m.db(ledger).keys().is_empty());
    m.db(ledger).set("after", "1");
    m.close().await;

    let m = open(dir.path()).await;
    let ledger = m.mount("ledger", true);
    assert_eq!(m.db(ledger).keys(), ["after"]);
}

/// Closing waits for a command that is running, and writes what it changed.
#[test]
fn close_waits_for_a_running_command() {
    let dir = tempfile::tempdir().unwrap();
    // The server on a runtime of its own. A script holds the thread it runs
    // on until it is done, as it would a server's; closing has to run
    // meanwhile, not after.
    let server_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let m = server_runtime.block_on(open(dir.path()));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut c = connect(&m).await;
        // A script that takes a while, then writes. It waits on os.clock:
        // TIME stands still while a script runs.
        let script = redis::Script::new(
            r"
            local start = os.clock()
            while os.clock() - start < 0.3 do end
            return redis.call('SET', KEYS[1], 'written')
            ",
        );
        let running = tokio::spawn(async move {
            let _: redis::RedisResult<String> = script.key("late").invoke_async(&mut c).await;
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        m.close().await;
        let _ = running.await;

        let m = open(dir.path()).await;
        assert_eq!(m.get("late").as_deref(), Some("written"));
    });
}
