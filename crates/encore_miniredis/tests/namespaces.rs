//! A server's namespaces: states of their own behind its one listener, which a
//! client reaches by authenticating as the user of that name.

mod helpers;

use encore_miniredis::Miniredis;
use futures_lite::StreamExt;
use redis::aio::MultiplexedConnection;

/// A client in the namespace `name`: its URL names it as the user.
async fn connect(m: &Miniredis, name: &str) -> MultiplexedConnection {
    let url = format!("redis://{name}:x@{}/", m.addr());
    redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

#[tokio::test]
async fn namespaces_share_no_keys() {
    let (m, mut own) = helpers::start().await;
    let a = m.namespace("a");
    let b = m.namespace("b");
    let mut in_a = connect(&m, "a").await;
    let mut in_b = connect(&m, "b").await;

    must_ok!(own, "SET", "key", "own");
    must_ok!(in_a, "SET", "key", "a");
    must_nil!(in_b, "GET", "key");
    must_ok!(in_b, "SET", "key", "b");

    must_str!(own, "GET", "key"; "own");
    must_str!(in_a, "GET", "key"; "a");
    must_str!(in_b, "GET", "key"; "b");
    assert_eq!(m.get("key"), Some("own".to_owned()));
    assert_eq!(a.get("key"), Some("a".to_owned()));
    assert_eq!(b.get("key"), Some("b".to_owned()));

    // Not what one flushes either, nor the databases past the first.
    must_ok!(in_a, "FLUSHALL");
    must_str!(in_b, "GET", "key"; "b");
    must_ok!(in_a, "SELECT", "3");
    must_ok!(in_a, "SET", "key", "a3");
    must_ok!(in_b, "SELECT", "3");
    must_nil!(in_b, "GET", "key");
}

#[tokio::test]
async fn a_fork_starts_as_a_copy_and_goes_its_own_way() {
    let (m, mut own) = helpers::start().await;
    let template = m.namespace("template");
    let mut seed = connect(&m, "template").await;
    must_ok!(seed, "SET", "name", "ada");
    must_int!(seed, "RPUSH", "log", "one", "two"; 2);
    must_int!(seed, "HSET", "user", "city", "london"; 1);
    must_ok!(seed, "SELECT", "2");
    must_ok!(seed, "SET", "elsewhere", "yes");

    template.fork("test-1");
    template.fork("test-2");
    let mut first = connect(&m, "test-1").await;
    let mut second = connect(&m, "test-2").await;

    must_str!(first, "GET", "name"; "ada");
    must_int!(first, "LLEN", "log"; 2);
    must_str!(first, "HGET", "user", "city"; "london");
    assert_eq!(
        m.namespace("test-1").db(2).get("elsewhere"),
        Some("yes".to_owned())
    );

    // What one changes, neither the other nor the template sees.
    must_ok!(first, "SET", "name", "grace");
    must_int!(first, "RPUSH", "log", "three"; 3);
    must_int!(first, "DEL", "user"; 1);
    must_str!(second, "GET", "name"; "ada");
    must_int!(second, "LLEN", "log"; 2);
    must_str!(second, "HGET", "user", "city"; "london");
    assert_eq!(template.get("name"), Some("ada".to_owned()));

    // Nor does a fork see what the template stores afterwards.
    must_ok!(seed, "SELECT", "0");
    must_ok!(seed, "SET", "late", "yes");
    must_nil!(second, "GET", "late");

    // The server's own state is none of theirs.
    must_nil!(own, "GET", "name");
}

#[tokio::test]
async fn a_namespace_hears_only_its_own_channels() {
    let m = Miniredis::run().await.unwrap();
    m.namespace("a");
    m.namespace("b");
    let mut in_a = connect(&m, "a").await;
    let mut in_b = connect(&m, "b").await;

    let client = redis::Client::open(format!("redis://a:x@{}/", m.addr())).unwrap();
    let mut listener = client.get_async_pubsub().await.unwrap();
    listener.subscribe("news").await.unwrap();

    // Nobody in `b` is listening, whoever is in `a`.
    must_int!(in_b, "PUBLISH", "news", "from b"; 0);
    must_int!(in_a, "PUBLISH", "news", "from a"; 1);

    let message = listener.on_message().next().await.unwrap();
    assert_eq!(message.get_payload::<String>().unwrap(), "from a");
}

#[tokio::test]
async fn a_dropped_namespace_is_no_longer_there_to_enter() {
    let (m, mut own) = helpers::start().await;
    m.namespace("gone");
    let mut inside = connect(&m, "gone").await;
    must_ok!(inside, "SET", "key", "value");

    assert!(m.drop_namespace("gone"));
    assert!(!m.drop_namespace("gone"));

    // The server takes no password, so a user it has no namespace for is
    // refused as it always was.
    let refused = redis::cmd("AUTH")
        .arg("gone")
        .arg("x")
        .query_async::<String>(&mut own)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("WRONGPASS"), "{refused}");

    // Made again, it starts empty.
    assert_eq!(m.namespace("gone").get("key"), None);
}

#[tokio::test]
async fn a_connection_moves_with_auth_and_hello() {
    let (m, mut c) = helpers::start().await;
    m.namespace("a");
    m.namespace("b");

    must_ok!(c, "SET", "key", "own");
    must_ok!(c, "AUTH", "a", "x");
    must_nil!(c, "GET", "key");
    must_ok!(c, "SET", "key", "a");

    let _: redis::Value = redis::cmd("HELLO")
        .arg(2)
        .arg("AUTH")
        .arg("b")
        .arg("x")
        .query_async(&mut c)
        .await
        .unwrap();
    must_nil!(c, "GET", "key");
    assert_eq!(m.namespace("a").get("key"), Some("a".to_owned()));
}
