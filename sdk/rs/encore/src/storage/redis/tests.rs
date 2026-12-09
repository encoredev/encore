//! The commands as a server answers them: what each sends, and what its reply
//! converts to. Run against an in-process server, so `cargo test` stays
//! hermetic.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use encore_miniredis::Miniredis;
use encore_sdk_core::cache::Client;
use serde::{Deserialize, Serialize};

use super::geo::{RadiusOptions, Unit};
use super::stream::{StreamMaxlen, StreamRangeReply, StreamReadReply};
use super::{
    Database, Direction, ErrCode, Json, ScanOptions, Script, SetExpiry, SetOptions, Value,
};

/// A server, and a database whose keys are stored on it under `prefix`.
///
/// The database is leaked to be the `'static` a declared one is: a handle is
/// made from a `static`, and a test's database has to be its own.
async fn database(prefix: &str) -> (Miniredis, &'static Database) {
    let server = Miniredis::run().await.expect("start miniredis");
    let db = connect(&server, prefix);
    (server, db)
}

/// A database on `server` with its keys under `prefix`.
fn connect(server: &Miniredis, prefix: &str) -> &'static Database {
    let db: &'static Database = Box::leak(Box::new(Database::new("test")));
    let client = Client::connect(
        "test",
        &format!("redis://{}", server.addr()),
        Some(prefix.to_owned()),
    )
    .expect("a client");
    assert!(db.client.set(Arc::new(client)).is_ok());
    db
}

#[tokio::test]
async fn strings_round_trip_through_the_reply_type_asked_for() {
    let (_server, db) = database("app/").await;

    db.string().set("name", "ada").await.unwrap();
    let name: Option<String> = db.string().get("name").await.unwrap();
    assert_eq!(name.as_deref(), Some("ada"));
    let missing: Option<String> = db.string().get("nobody").await.unwrap();
    assert_eq!(missing, None);

    assert_eq!(db.string().incr("visits", 2).await.unwrap(), 2);
    assert_eq!(db.string().decr("visits", 1).await.unwrap(), 1);
    let visits: u64 = db.string().get("visits").await.unwrap();
    assert_eq!(visits, 1);
    assert_eq!(db.string().incr("ratio", 1.5).await.unwrap(), 1.5);

    assert_eq!(db.string().append("name", " lovelace").await.unwrap(), 12);
    assert_eq!(db.string().strlen("name").await.unwrap(), 12);
    let part: String = db.string().getrange("name", 0, 2).await.unwrap();
    assert_eq!(part, "ada");

    db.string().mset(&[("a", 1), ("b", 2)]).await.unwrap();
    let both: Vec<Option<i64>> = db.string().mget(&["a", "b", "c"]).await.unwrap();
    assert_eq!(both, vec![Some(1), Some(2), None]);
    assert!(!db.string().mset_nx(&[("a", 9), ("z", 9)]).await.unwrap());

    assert!(!db.string().set_nx("name", "x").await.unwrap());
    let old: Option<String> = db
        .string()
        .set_options(
            "name",
            "grace",
            SetOptions::default()
                .get(true)
                .with_expiration(SetExpiry::EX(60)),
        )
        .await
        .unwrap();
    assert_eq!(old.as_deref(), Some("ada lovelace"));
    assert!(db.generic().ttl("name").await.unwrap() > 0);

    let taken: Option<String> = db.string().get_del("name").await.unwrap();
    assert_eq!(taken.as_deref(), Some("grace"));
    assert!(!db.generic().exists("name").await.unwrap());
}

/// The prefix is the database's whole identity on a shared server: two
/// databases must not see each other's keys, and neither must see the prefix.
#[tokio::test]
async fn keys_are_stored_under_the_databases_prefix_and_never_seen_with_it() {
    let (server, sessions) = database("sessions/").await;
    let ledger = connect(&server, "ledger/");

    sessions.string().set("user:1", "ada").await.unwrap();
    ledger.string().set("user:1", "grace").await.unwrap();

    assert_eq!(
        sessions.string().get::<String>("user:1").await.unwrap(),
        "ada"
    );
    assert_eq!(
        ledger.string().get::<String>("user:1").await.unwrap(),
        "grace"
    );
    let mut stored = server.keys();
    stored.sort();
    assert_eq!(stored, ["ledger/user:1", "sessions/user:1"]);

    // A scan returns this database's keys, as the code named them.
    sessions.string().set("user:2", "x").await.unwrap();
    sessions.string().set("other", "x").await.unwrap();
    let mut scan = sessions
        .generic()
        .scan::<String>(ScanOptions::default().pattern("user:*").count(1));
    let mut found = HashSet::new();
    while let Some(key) = scan.next().await {
        found.insert(key.unwrap());
    }
    assert_eq!(
        found,
        HashSet::from(["user:1".to_owned(), "user:2".to_owned()])
    );

    // Deleting several keys prefixes each of them.
    assert_eq!(
        sessions.generic().del(&["user:1", "user:2"]).await.unwrap(),
        2
    );
    assert_eq!(
        ledger.string().get::<String>("user:1").await.unwrap(),
        "grace"
    );
}

#[tokio::test]
async fn generic_commands_work_on_any_key() {
    let (_server, db) = database("app/").await;
    db.string().set("a", 1).await.unwrap();

    assert_eq!(db.generic().key_type("a").await.unwrap(), "string");
    assert_eq!(db.generic().ttl("a").await.unwrap(), -1);
    assert!(db.generic().expire("a", 100).await.unwrap());
    assert!(db.generic().pttl("a").await.unwrap() > 0);
    assert!(db.generic().expire_time("a").await.unwrap() > 0);
    assert!(db.generic().persist("a").await.unwrap());
    assert!(db.generic().copy("a", "b").await.unwrap());
    db.generic().rename("b", "c").await.unwrap();
    assert!(!db.generic().rename_nx("c", "a").await.unwrap());
    assert_eq!(db.generic().touch(&["a", "c", "nope"]).await.unwrap(), 2);
    assert_eq!(db.generic().unlink(&["a", "c"]).await.unwrap(), 2);
}

#[tokio::test]
async fn hashes() {
    let (_server, db) = database("app/").await;

    assert_eq!(db.hash().hset("user", "name", "ada").await.unwrap(), 1);
    assert_eq!(
        db.hash()
            .hset_multiple("user", &[("age", "36"), ("city", "london")])
            .await
            .unwrap(),
        2
    );
    assert!(!db.hash().hset_nx("user", "name", "x").await.unwrap());

    let name: Option<String> = db.hash().hget("user", "name").await.unwrap();
    assert_eq!(name.as_deref(), Some("ada"));
    let some: Vec<Option<String>> = db.hash().hmget("user", &["name", "nope"]).await.unwrap();
    assert_eq!(some, vec![Some("ada".to_owned()), None]);
    let all: HashMap<String, String> = db.hash().hgetall("user").await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all["city"], "london");
    assert!(db.hash().hexists("user", "age").await.unwrap());
    assert_eq!(db.hash().hlen("user").await.unwrap(), 3);
    assert_eq!(db.hash().hincr("user", "age", 1).await.unwrap(), 37);
    assert_eq!(db.hash().hincr("user", "score", 0.5).await.unwrap(), 0.5);
    db.hash().hdel("user", "score").await.unwrap();

    let mut scan = db
        .hash()
        .hscan::<(String, String)>("user", ScanOptions::default());
    let mut fields = HashMap::new();
    while let Some(field) = scan.next().await {
        let (name, value) = field.unwrap();
        fields.insert(name, value);
    }
    assert_eq!(fields["age"], "37");
    assert_eq!(fields.len(), 3);

    assert_eq!(db.hash().hdel("user", &["age", "city"]).await.unwrap(), 2);
    let names: Vec<String> = db.hash().hkeys("user").await.unwrap();
    assert_eq!(names, ["name"]);
}

#[tokio::test]
async fn lists() {
    let (_server, db) = database("app/").await;

    assert_eq!(db.list().rpush("q", &["a", "b", "c"]).await.unwrap(), 3);
    assert_eq!(db.list().lpush("q", "z").await.unwrap(), 4);
    assert_eq!(db.list().lpush_exists("missing", "x").await.unwrap(), 0);
    let all: Vec<String> = db.list().lrange("q", 0, -1).await.unwrap();
    assert_eq!(all, ["z", "a", "b", "c"]);
    assert_eq!(db.list().llen("q").await.unwrap(), 4);
    assert_eq!(db.list().lpos("q", "b").await.unwrap(), Some(2));
    assert_eq!(db.list().lpos("q", "nope").await.unwrap(), None);
    let second: String = db.list().lindex("q", 1).await.unwrap();
    assert_eq!(second, "a");

    let first: Option<String> = db.list().lpop("q", None).await.unwrap();
    assert_eq!(first.as_deref(), Some("z"));
    let last_two: Vec<String> = db.list().rpop("q", NonZeroUsize::new(2)).await.unwrap();
    assert_eq!(last_two, ["c", "b"]);

    db.list().rpush("q", &["b", "c"]).await.unwrap();
    db.list().lset("q", 0, "A").await.unwrap();
    assert_eq!(db.list().linsert_after("q", "A", "a2").await.unwrap(), 4);
    assert_eq!(db.list().lrem("q", 0, "a2").await.unwrap(), 1);
    db.list().ltrim("q", 0, 1).await.unwrap();
    let moved: String = db
        .list()
        .lmove("q", "done", Direction::Left, Direction::Right)
        .await
        .unwrap();
    assert_eq!(moved, "A");
    let done: Vec<String> = db.list().lrange("done", 0, -1).await.unwrap();
    assert_eq!(done, ["A"]);
}

#[tokio::test]
async fn sets() {
    let (_server, db) = database("app/").await;

    assert_eq!(db.set().sadd("a", &[1, 2, 3]).await.unwrap(), 3);
    assert_eq!(db.set().sadd("b", &[2, 3, 4]).await.unwrap(), 3);
    assert!(db.set().sismember("a", 1).await.unwrap());
    assert_eq!(
        db.set().smismember("a", &[1, 9]).await.unwrap(),
        [true, false]
    );
    assert_eq!(db.set().scard("a").await.unwrap(), 3);

    let both: HashSet<i64> = db.set().sinter(&["a", "b"]).await.unwrap();
    assert_eq!(both, HashSet::from([2, 3]));
    let only_a: HashSet<i64> = db.set().sdiff(&["a", "b"]).await.unwrap();
    assert_eq!(only_a, HashSet::from([1]));
    let either: HashSet<i64> = db.set().sunion(&["a", "b"]).await.unwrap();
    assert_eq!(either.len(), 4);
    assert_eq!(db.set().sinterstore("c", &["a", "b"]).await.unwrap(), 2);
    assert!(db.set().smove("a", "b", 1).await.unwrap());
    assert_eq!(db.set().srem("b", &[1, 4]).await.unwrap(), 2);

    let mut scan = db.set().sscan::<i64>("c", ScanOptions::default());
    let mut members = HashSet::new();
    while let Some(member) = scan.next().await {
        members.insert(member.unwrap());
    }
    assert_eq!(members, HashSet::from([2, 3]));
}

#[tokio::test]
async fn sorted_sets() {
    let (_server, db) = database("app/").await;

    assert_eq!(db.sorted_set().zadd("scores", "ada", 3.0).await.unwrap(), 1);
    assert_eq!(
        db.sorted_set()
            .zadd_multiple("scores", &[(1.0, "bob"), (2.0, "cy")])
            .await
            .unwrap(),
        2
    );
    let ranked: Vec<String> = db.sorted_set().zrange("scores", 0, -1).await.unwrap();
    assert_eq!(ranked, ["bob", "cy", "ada"]);
    let top: Vec<(String, f64)> = db
        .sorted_set()
        .zrevrange_withscores("scores", 0, 0)
        .await
        .unwrap();
    assert_eq!(top, [("ada".to_owned(), 3.0)]);
    let middle: Vec<String> = db
        .sorted_set()
        .zrangebyscore("scores", 2, "+inf")
        .await
        .unwrap();
    assert_eq!(middle, ["cy", "ada"]);

    assert_eq!(
        db.sorted_set().zscore("scores", "cy").await.unwrap(),
        Some(2.0)
    );
    assert_eq!(
        db.sorted_set().zscore("scores", "nope").await.unwrap(),
        None
    );
    assert_eq!(
        db.sorted_set().zrank("scores", "ada").await.unwrap(),
        Some(2)
    );
    assert_eq!(
        db.sorted_set().zrevrank("scores", "ada").await.unwrap(),
        Some(0)
    );
    assert_eq!(db.sorted_set().zcard("scores").await.unwrap(), 3);
    assert_eq!(db.sorted_set().zcount("scores", 1, 2).await.unwrap(), 2);
    assert_eq!(
        db.sorted_set().zincr("scores", "bob", 5).await.unwrap(),
        6.0
    );

    let mut scan = db
        .sorted_set()
        .zscan::<(String, f64)>("scores", ScanOptions::default());
    let mut scores = HashMap::new();
    while let Some(member) = scan.next().await {
        let (name, score) = member.unwrap();
        scores.insert(name, score);
    }
    assert_eq!(scores["bob"], 6.0);

    db.sorted_set().zadd("other", "ada", 1.0).await.unwrap();
    assert_eq!(
        db.sorted_set()
            .zinterstore("both", &["scores", "other"])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        db.sorted_set().zscore("both", "ada").await.unwrap(),
        Some(4.0)
    );

    let lowest: Vec<(String, f64)> = db.sorted_set().zpopmin("scores", 1).await.unwrap();
    assert_eq!(lowest, [("cy".to_owned(), 2.0)]);
    assert_eq!(db.sorted_set().zrem("scores", "ada").await.unwrap(), 1);
    assert_eq!(
        db.sorted_set().zrembyscore("scores", 0, 100).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn bitmaps() {
    let (_server, db) = database("app/").await;

    assert!(!db.bitmap().setbit("seen", 7, true).await.unwrap());
    assert!(db.bitmap().getbit("seen", 7).await.unwrap());
    assert!(!db.bitmap().getbit("seen", 6).await.unwrap());
    assert_eq!(db.bitmap().bitcount("seen").await.unwrap(), 1);
    assert_eq!(db.bitmap().bitpos("seen", true).await.unwrap(), 7);

    db.bitmap().setbit("other", 6, true).await.unwrap();
    assert_eq!(
        db.bitmap()
            .bit_or("either", &["seen", "other"])
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.bitmap().bitcount("either").await.unwrap(), 2);
}

#[tokio::test]
async fn geo() {
    let (_server, db) = database("app/").await;

    assert_eq!(
        db.geo()
            .geo_add("cities", 13.361389, 38.115556, "palermo")
            .await
            .unwrap(),
        1
    );
    db.geo()
        .geo_add("cities", 15.087269, 37.502669, "catania")
        .await
        .unwrap();

    let km = db
        .geo()
        .geo_dist("cities", "palermo", "catania", Unit::Kilometers)
        .await
        .unwrap()
        .expect("both are members");
    assert!((km - 166.27).abs() < 1.0, "{km}");

    let near: Vec<String> = db
        .geo()
        .geo_radius(
            "cities",
            15.0,
            37.0,
            100.0,
            Unit::Kilometers,
            RadiusOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(near, ["catania"]);
}

#[tokio::test]
async fn streams_name_their_keys_without_the_prefix() {
    let (_server, db) = database("app/").await;

    let id: String = db
        .stream()
        .xadd("events", "*", &[("kind", "signup"), ("user", "1")])
        .await
        .unwrap();
    let _: String = db
        .stream()
        .xadd_maxlen(
            "events",
            StreamMaxlen::Approx(100),
            "*",
            &[("kind", "login")],
        )
        .await
        .unwrap();
    assert_eq!(db.stream().xlen("events").await.unwrap(), 2);

    let all: StreamRangeReply = db.stream().xrange("events", "-", "+").await.unwrap();
    assert_eq!(all.ids.len(), 2);
    assert_eq!(all.ids[0].id, id);
    assert_eq!(all.ids[0].get::<String>("kind").as_deref(), Some("signup"));

    // The reply names the stream each entry came from — as the code named it.
    let read: StreamReadReply = db.stream().xread(&["events"], &["0"]).await.unwrap();
    assert_eq!(read.keys.len(), 1);
    assert_eq!(read.keys[0].key, "events");
    assert_eq!(read.keys[0].ids.len(), 2);

    db.stream()
        .xgroup_create("events", "workers", "0")
        .await
        .unwrap();
    let given: StreamReadReply = db
        .stream()
        .xread_group("workers", "w1", &["events"], &[">"], Some(1))
        .await
        .unwrap();
    assert_eq!(given.keys[0].key, "events");
    assert_eq!(given.keys[0].ids.len(), 1);
    assert_eq!(
        db.stream()
            .xack("events", "workers", &[&given.keys[0].ids[0].id])
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.stream().xdel("events", &[&id]).await.unwrap(), 1);
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct User {
    name: String,
    admin: bool,
}

#[tokio::test]
async fn a_value_stored_as_json_reads_back_as_its_type() {
    let (_server, db) = database("app/").await;
    let ada = User {
        name: "ada".to_owned(),
        admin: true,
    };

    db.string().set("user:1", Json(&ada)).await.unwrap();
    let Json(read): Json<User> = db.string().get("user:1").await.unwrap();
    assert_eq!(read, ada);

    // A missing value is `null`.
    let Json(missing): Json<Option<User>> = db.string().get("user:2").await.unwrap();
    assert_eq!(missing, None);

    // What is not the JSON expected says where, not what.
    db.string()
        .set("user:3", "{\"name\": \"secret\"")
        .await
        .unwrap();
    let err = db.string().get::<Json<User>>("user:3").await.unwrap_err();
    assert!(!err.message.contains("secret"), "{}", err.message);
}

#[tokio::test]
async fn a_pipeline_returns_each_reply_in_order() {
    let (_server, db) = database("app/").await;

    let mut pipe = db.pipeline();
    pipe.string().set("a", 1).incr("a", 4);
    pipe.string().get("a");
    pipe.hash().hset("h", "f", "v");
    assert_eq!(pipe.len(), 4);
    let ((), incremented, read, added): ((), i64, i64, u64) = pipe.exec().await.unwrap();
    assert_eq!((incremented, read, added), (5, 5, 1));

    // Nothing queued is nothing sent.
    let nothing: Vec<Value> = db.pipeline().exec().await.unwrap();
    assert!(nothing.is_empty());
}

#[tokio::test]
async fn a_transaction_runs_together() {
    let (_server, db) = database("app/").await;

    let mut tx = db.transaction();
    tx.string().incr("hits", 1);
    tx.list().rpush("log", "hit");
    let (hits, length): (i64, u64) = tx.exec().await.unwrap();
    assert_eq!((hits, length), (1, 1));

    // A discarded transaction was never sent.
    let mut tx = db.transaction();
    tx.string().incr("hits", 100);
    tx.discard();
    assert_eq!(db.string().get::<i64>("hits").await.unwrap(), 1);
}

/// The point of watching: a transaction built on a value another client has
/// since changed does not run.
#[tokio::test]
async fn a_watched_transaction_does_not_run_once_the_key_has_changed() {
    let (_server, db) = database("app/").await;
    db.string().set("balance", 100).await.unwrap();

    let conn = db.acquire().await.unwrap();
    conn.watch("balance").await.unwrap();
    let balance: i64 = conn.string().get("balance").await.unwrap();

    // Someone else gets there first.
    db.string().set("balance", 50).await.unwrap();

    let mut tx = conn.transaction();
    tx.string().set("balance", balance - 10);
    assert_eq!(tx.exec::<Value>().await.unwrap(), None);
    assert_eq!(db.string().get::<i64>("balance").await.unwrap(), 50);

    // Unchanged since it was watched, it runs.
    conn.watch("balance").await.unwrap();
    let mut tx = conn.transaction();
    tx.string().set("balance", 40);
    assert!(tx.exec::<Value>().await.unwrap().is_some());
    assert_eq!(db.string().get::<i64>("balance").await.unwrap(), 40);
}

#[tokio::test]
async fn watch_retries_until_the_transaction_applies() {
    let (_server, db) = database("app/").await;
    db.string().set("balance", 100).await.unwrap();

    let mut attempts = 0;
    let left: i64 = db
        .watch("balance", async |conn, tx| {
            attempts += 1;
            let balance: i64 = conn.string().get("balance").await?;
            if attempts == 1 {
                // Changed behind the first attempt's back, which must redo it.
                db.string().set("balance", 60).await?;
            }
            tx.string().set("balance", balance - 10);
            Ok(balance - 10)
        })
        .await
        .unwrap();

    assert_eq!(attempts, 2);
    assert_eq!(left, 50);
    assert_eq!(db.string().get::<i64>("balance").await.unwrap(), 50);
}

static RELEASE: Script = Script::new(
    r#"
    if redis.call("get", KEYS[1]) == ARGV[1] then
        return redis.call("del", KEYS[1])
    end
    return 0
    "#,
);

static PEEK: Script = Script::read_only(r#"return redis.call("get", KEYS[1])"#);

#[tokio::test]
async fn a_script_works_on_the_keys_it_is_passed() {
    let (server, db) = database("locks/").await;
    db.string().set("job", "token-1").await.unwrap();

    // The first call sends the source; the second runs it by hash.
    let wrong: i64 = db
        .script(&RELEASE)
        .key("job")
        .arg("token-2")
        .invoke()
        .await
        .unwrap();
    assert_eq!(wrong, 0);
    let released: i64 = db
        .script(&RELEASE)
        .key("job")
        .arg("token-1")
        .invoke()
        .await
        .unwrap();
    assert_eq!(released, 1);
    assert!(server.keys().is_empty());

    // Queued, it runs with the rest.
    db.string().set("job", "token-3").await.unwrap();
    let mut tx = db.transaction();
    tx.script(&RELEASE).key("job").arg("token-3").queue();
    tx.generic().exists("job");
    let (released, exists): (i64, bool) = tx.exec().await.unwrap();
    assert_eq!((released, exists), (1, false));
}

#[tokio::test]
async fn a_reading_handle_runs_only_read_only_scripts() {
    let (_server, db) = database("locks/").await;
    db.string().set("job", "token-1").await.unwrap();

    let peeked: String = db.read().script(&PEEK).key("job").invoke().await.unwrap();
    assert_eq!(peeked, "token-1");

    let err = db
        .read()
        .script(&RELEASE)
        .key("job")
        .arg("token-1")
        .invoke::<i64>()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::FailedPrecondition);
    assert!(db.generic().exists("job").await.unwrap());
}

#[tokio::test]
async fn a_subscription_hears_what_its_database_publishes() {
    let (server, db) = database("chat/").await;
    let other = connect(&server, "other/");

    let mut room = db.pubsub().subscribe("room").await.unwrap();
    let mut any = db.read().pubsub().psubscribe("ro*").await.unwrap();

    // Another database's channel of the same name is not this one's.
    assert_eq!(
        other.pubsub().publish("room", "elsewhere").await.unwrap(),
        0
    );
    assert_eq!(db.pubsub().publish("room", "hello").await.unwrap(), 2);

    let message = room.next().await.expect("a message");
    assert_eq!(message.channel, "room");
    assert_eq!(message.payload::<String>().unwrap(), "hello");
    assert_eq!(any.next().await.expect("a message").channel, "room");
}

#[tokio::test]
async fn handles_reach_the_same_database() {
    let (_server, db) = database("app/").await;

    let writer = db.write();
    writer.string().set("k", "v").await.unwrap();
    let reader = db.read_primary();
    assert_eq!(reader.string().get::<String>("k").await.unwrap(), "v");
    assert_eq!(reader.generic().ttl("k").await.unwrap(), -1);
    // Without a read-only pool, `read` is on the primary too.
    let reader = db.read();
    assert_eq!(reader.string().get::<String>("k").await.unwrap(), "v");
    let err = reader.command("SET").key("k").arg("w").invoke::<()>().await;
    assert!(err.is_err());
    assert_eq!(writer.string().get::<String>("k").await.unwrap(), "v");

    let url = db.connection_string().unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"), "{url}");
}

#[tokio::test]
async fn a_blocking_pop_waits_for_an_element_and_names_its_key() {
    use super::{Popped, PoppedMany, PoppedScored, PoppedScoredMany};
    let (_server, db) = database("app/").await;

    // Nothing to pop: `None` once the timeout passes.
    let none: Option<Popped<String>> = db.list().blpop("jobs", 0.05).await.unwrap();
    assert_eq!(none, None);

    // Waits for the push, on a connection of its own: the push isn't held up.
    let waiting =
        tokio::spawn(async move { db.list().blpop::<String>(&["none", "jobs"][..], 5.0).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    db.list().rpush("jobs", "send").await.unwrap();
    let popped = waiting.await.unwrap().unwrap();
    assert_eq!(
        popped,
        Some(Popped {
            key: "jobs".to_string(),
            value: "send".to_string()
        })
    );

    db.list().rpush("jobs", &["a", "b", "c"][..]).await.unwrap();
    let last: Option<Popped<String>> = db.list().brpop("jobs", 1.0).await.unwrap();
    assert_eq!(last.unwrap().value, "c");
    let many: Option<PoppedMany<String>> = db
        .list()
        .blmpop(1.0, "jobs", Direction::Left, 5)
        .await
        .unwrap();
    assert_eq!(
        many,
        Some(PoppedMany {
            key: "jobs".to_string(),
            values: vec!["a".to_string(), "b".to_string()]
        })
    );
    db.list().rpush("from", "x").await.unwrap();
    let moved: Option<String> = db
        .list()
        .blmove("from", "to", Direction::Left, Direction::Right, 1.0)
        .await
        .unwrap();
    assert_eq!(moved.as_deref(), Some("x"));

    db.sorted_set().zadd("top", "a", 1.0).await.unwrap();
    db.sorted_set().zadd("top", "b", 2.0).await.unwrap();
    db.sorted_set().zadd("top", "c", 3.0).await.unwrap();
    let max: Option<PoppedScored<String>> = db.sorted_set().bzpopmax("top", 1.0).await.unwrap();
    assert_eq!(
        max,
        Some(PoppedScored {
            key: "top".to_string(),
            member: "c".to_string(),
            score: 3.0
        })
    );
    let min: Option<PoppedScoredMany<String>> =
        db.sorted_set().bzmpop_min(1.0, "top", 5).await.unwrap();
    assert_eq!(
        min.unwrap().members,
        vec![("a".to_string(), 1.0), ("b".to_string(), 2.0)]
    );
    let none: Option<PoppedScored<String>> = db.sorted_set().bzpopmin("top", 0.05).await.unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn a_blocking_command_is_not_queued_or_run_on_a_connection() {
    let (_server, db) = database("app/").await;
    let conn = db.acquire().await.unwrap();
    let err = conn
        .command("BLPOP")
        .key("jobs")
        .arg(1)
        .invoke::<Value>()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::InvalidArgument, "{err}");
    drop(conn);

    let mut pipe = db.pipeline();
    pipe.command("BLPOP").key("jobs").arg(1).queue();
    let err = pipe.exec::<Value>().await.unwrap_err();
    assert_eq!(err.code, ErrCode::InvalidArgument, "{err}");
    assert!(err.message.contains("can't be queued"), "{err}");
}

#[tokio::test]
async fn a_blocking_stream_read_waits_for_an_entry() {
    let (_server, db) = database("app/").await;
    let block = std::time::Duration::from_millis(50);
    let none: Option<StreamReadReply> = db
        .stream()
        .xread_block("events", "$", block, None)
        .await
        .unwrap();
    assert!(none.is_none());

    db.stream()
        .xadd::<String>("events", "*", &[("k", "v")])
        .await
        .unwrap();
    let read: StreamReadReply = db
        .stream()
        .xread_block("events", "0", block, Some(10))
        .await
        .unwrap();
    assert_eq!(read.keys[0].key, "events");

    db.stream()
        .xgroup_create("events", "workers", "0")
        .await
        .unwrap();
    let read: StreamReadReply = db
        .stream()
        .xread_group_block("workers", "w1", "events", ">", block, None)
        .await
        .unwrap();
    assert_eq!(read.keys[0].ids.len(), 1);
}

#[tokio::test]
async fn hyperloglogs_estimate_distinct_elements() {
    let (_server, db) = database("app/").await;
    assert!(
        db.hyperloglog()
            .pfadd("mon", &["a", "b", "c"][..])
            .await
            .unwrap()
    );
    assert!(!db.hyperloglog().pfadd("mon", "a").await.unwrap());
    db.hyperloglog()
        .pfadd("tue", &["c", "d"][..])
        .await
        .unwrap();
    assert_eq!(db.hyperloglog().pfcount("mon").await.unwrap(), 3);
    assert_eq!(
        db.hyperloglog().pfcount(&["mon", "tue"][..]).await.unwrap(),
        4
    );
    db.hyperloglog()
        .pfmerge("week", &["mon", "tue"][..])
        .await
        .unwrap();
    assert_eq!(db.read().hyperloglog().pfcount("week").await.unwrap(), 4);

    let mut pipe = db.pipeline();
    pipe.hyperloglog().pfadd("wed", "x").pfcount("wed");
    let (added, count): (bool, u64) = pipe.exec().await.unwrap();
    assert!(added);
    assert_eq!(count, 1);
}

#[tokio::test]
async fn a_bitfield_reads_and_writes_integers_at_any_offset() {
    use super::bitmap::{BitOffset, Overflow};
    let (_server, db) = database("app/").await;

    let replies = db
        .bitmap()
        .bitfield("counters")
        .set("u8", 0, 200)
        .get("u8", 0)
        .incr_by("u8", BitOffset::Multiple(1), 10)
        .overflow(Overflow::Fail)
        .incr_by("u8", 0, 100)
        .invoke()
        .await
        .unwrap();
    assert_eq!(replies, vec![Some(0), Some(200), Some(10), None]);

    let read = db
        .read()
        .bitmap()
        .bitfield_ro("counters")
        .get("i8", 0)
        .invoke()
        .await
        .unwrap();
    assert_eq!(read, vec![Some(-56)]);

    let mut tx = db.transaction();
    tx.bitmap().bitfield("counters").incr_by("u8", 8, 1).queue();
    tx.bitmap().bitfield_ro("counters").get("u8", 8).queue();
    let (incr, get): (Vec<Option<i64>>, Vec<Option<i64>>) = tx.exec().await.unwrap();
    assert_eq!((incr, get), (vec![Some(11)], vec![Some(11)]));
}

#[tokio::test]
async fn a_command_the_groups_lack_is_sent_by_its_name() {
    let (server, db) = database("app/").await;

    db.string().set("hot", "x").await.unwrap();
    let encoding: String = db
        .command("OBJECT")
        .arg("ENCODING")
        .key("hot")
        .invoke()
        .await
        .unwrap();
    assert!(!encoding.is_empty());
    // Under the prefix, as the typed commands' keys are.
    let other = connect(&server, "");
    let raw: Option<String> = other.string().get("app/hot").await.unwrap();
    assert_eq!(raw.as_deref(), Some("x"));

    // Keys in a pop's reply lose the prefix.
    db.list().rpush("q", "job").await.unwrap();
    let (key, value): (String, String) = db
        .command("LPOP")
        .key("q")
        .invoke::<String>()
        .await
        .map(|v| ("q".to_string(), v))
        .unwrap();
    assert_eq!((key.as_str(), value.as_str()), ("q", "job"));
    db.list().rpush("q", "next").await.unwrap();
    let (key, _): (String, String) = db.command("BLPOP").key("q").arg(1).invoke().await.unwrap();
    assert_eq!(key, "q");

    // Queued too.
    let mut pipe = db.pipeline();
    pipe.command("INCRBY").key("n").arg(2).queue();
    pipe.string().get("n");
    let (n, read): (i64, i64) = pipe.exec().await.unwrap();
    assert_eq!((n, read), (2, 2));

    // Refused before it is sent.
    for (command, why) in [
        (db.command("FLUSHALL"), "reaches beyond"),
        (db.command("PFMERGE").key("d").key("a").arg("b"), "is a key"),
        (db.read().command("SET").key("k").arg("v"), "can only read"),
        (
            db.read().command("JSON.GET").key("doc"),
            "isn't a command Encore knows",
        ),
    ] {
        let err = command.invoke::<Value>().await.unwrap_err();
        assert_eq!(err.code, ErrCode::InvalidArgument, "{err}");
        assert!(err.message.contains(why), "{why}: {err}");
    }
    let freq: Value = db.read().command("TYPE").key("hot").invoke().await.unwrap();
    assert_eq!(freq, Value::SimpleString("string".to_string()));
}

#[tokio::test]
async fn an_error_is_coded_by_what_failed() {
    let (_server, db) = database("app/").await;
    db.list().rpush("list", "x").await.unwrap();
    // The server rejects it: not unavailability.
    let err = db.string().get::<Option<String>>("list").await.unwrap_err();
    assert_eq!(err.code, ErrCode::Internal, "{err}");
    assert!(err.message.contains("WRONGTYPE"), "{err}");
}
