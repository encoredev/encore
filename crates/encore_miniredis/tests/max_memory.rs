//! A server with a memory limit: it evicts the keys written least recently to
//! stay within it, and never those of a persistent database.

mod helpers;

use encore_miniredis::Miniredis;

async fn limited(max: u64) -> Miniredis {
    Miniredis::builder().max_memory(max).run().await.unwrap()
}

#[tokio::test]
async fn evicts_the_keys_written_least_recently() {
    let m = limited(1_000).await;
    for i in 0..50 {
        m.set(&format!("key{i:02}"), &"x".repeat(50));
    }
    assert!(m.used_memory().unwrap() <= 1_000);

    let keys = m.keys();
    assert!(keys.len() < 50);
    // What is left is a run of the most recent.
    let oldest_left: usize = keys[0][3..].parse().unwrap();
    assert_eq!(keys.len(), 50 - oldest_left);
}

#[tokio::test]
async fn rewriting_a_key_makes_it_recent() {
    let m = limited(1_000).await;
    m.set("kept", "v");
    for i in 0..50 {
        m.set(&format!("key{i:02}"), &"x".repeat(50));
        m.set("kept", "v");
    }
    assert!(m.exists("kept"));
    assert!(!m.exists("key00"));
}

#[tokio::test]
async fn a_persistent_databases_keys_are_never_evicted() {
    let m = limited(1_000).await;
    let cache = m.mount("cache", false);
    let ledger = m.mount("ledger", true);
    for i in 0..20 {
        m.db(ledger).set(&format!("row{i:02}"), &"x".repeat(100));
    }
    m.db(cache).set("cached", "v");

    assert_eq!(m.db(ledger).keys().len(), 20);
    assert!(!m.db(cache).exists("cached"));
    assert!(m.used_memory().unwrap() > 1_000);
}

#[tokio::test]
async fn mounting_hands_out_the_lowest_free_number_once() {
    let m = limited(1_000).await;
    m.db(0).set("unnamed", "v");
    let a = m.mount("a", false);
    let b = m.mount("b", true);
    assert_eq!((a, b), (1, 2));
    assert_eq!(m.mount("a", true), a);
}

#[tokio::test]
async fn deleting_frees_what_a_key_took_up() {
    let m = limited(1_000_000).await;
    m.set("big", &"x".repeat(10_000));
    let used = m.used_memory().unwrap();
    assert!(used >= 10_000);

    let client = redis::Client::open(m.redis_url()).unwrap();
    let mut c = client.get_multiplexed_async_connection().await.unwrap();
    must_int!(c, "DEL", "big"; 1);
    assert_eq!(m.used_memory(), Some(0));
}

#[tokio::test]
async fn a_server_without_a_limit_does_not_count() {
    let m = Miniredis::run().await.unwrap();
    m.set("k", "v");
    assert_eq!(m.used_memory(), None);
}
