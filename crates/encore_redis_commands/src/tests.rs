use super::*;

fn keys(command: &str, args: &[&str]) -> Vec<usize> {
    lookup(command)
        .unwrap_or_else(|| panic!("{command} is not in the table"))
        .keys_in(args)
        .unwrap_or_else(|| panic!("{command} {args:?} names no subcommand"))
}

#[test]
fn the_table_is_sorted_for_lookup() {
    let sorted = |commands: &[Command]| commands.windows(2).all(|w| w[0].name < w[1].name);
    assert!(sorted(commands()));
    for command in commands() {
        assert!(sorted(command.subcommands), "{}", command.name);
        for sub in command.subcommands {
            assert_eq!(sub.container, Some(command.name));
        }
    }
    assert!(commands().len() > 200, "{} commands", commands().len());
}

#[test]
fn lookup_ignores_case_and_takes_subcommands() {
    assert_eq!(lookup("get").unwrap().name, "GET");
    assert_eq!(lookup("ZrangeByScore").unwrap().name, "ZRANGEBYSCORE");
    assert!(lookup("NOT-A-COMMAND").is_none());
    assert!(lookup("JSON.SET").is_none());

    let create = lookup("xgroup|create").unwrap();
    assert_eq!(create.name, "CREATE");
    assert_eq!(create.full_name(), "XGROUP|CREATE");
    assert_eq!(
        lookup("OBJECT").unwrap().subcommand("freq").unwrap().name,
        "FREQ"
    );
    assert_eq!(
        lookup("OBJECT")
            .unwrap()
            .resolve(&["encoding", "k"])
            .unwrap()
            .name,
        "ENCODING"
    );
    assert!(lookup("OBJECT").unwrap().resolve(&["nope"]).is_none());
}

#[test]
fn flags_and_acl_categories() {
    let get = lookup("GET").unwrap();
    assert!(get.is_read_only() && !get.is_write());
    assert!(
        get.acl
            .contains(Acl::READ.union(Acl::STRING).union(Acl::FAST))
    );
    let set = lookup("SET").unwrap();
    assert!(set.is_write());
    assert!(
        set.acl
            .contains(Acl::WRITE.union(Acl::STRING).union(Acl::SLOW))
    );
    // Redis's categories, not the documentation's groups.
    assert!(
        lookup("TOUCH")
            .unwrap()
            .acl
            .contains(Acl::KEYSPACE.union(Acl::READ))
    );
    assert!(
        lookup("PFADD")
            .unwrap()
            .acl
            .contains(Acl::HYPERLOGLOG.union(Acl::WRITE))
    );
    assert!(lookup("GEORADIUS").unwrap().is_write());
    assert!(!lookup("GEORADIUS_RO").unwrap().is_write());
    assert!(
        lookup("XGROUP|CREATE")
            .unwrap()
            .acl
            .contains(Acl::STREAM.union(Acl::WRITE))
    );
    let sort = lookup("SORT").unwrap();
    let data: Vec<_> = sort.acl.data_types().names().collect();
    assert_eq!(data, ["SET", "SORTEDSET", "LIST"]);
    assert_eq!(lookup("MSET").unwrap().arity, -3);
    assert_eq!(lookup("OBJECT|ENCODING").unwrap().arity, 3);
}

#[test]
fn keys_by_index_and_range() {
    assert_eq!(keys("GET", &["k"]), [0]);
    assert_eq!(keys("HSET", &["h", "f", "v"]), [0]);
    assert_eq!(keys("MSET", &["a", "1", "b", "2"]), [0, 2]);
    assert_eq!(keys("DEL", &["a", "b", "c"]), [0, 1, 2]);
    assert_eq!(keys("RENAME", &["from", "to"]), [0, 1]);
    assert_eq!(keys("LMOVE", &["a", "b", "LEFT", "RIGHT"]), [0, 1]);
    assert_eq!(keys("BITOP", &["AND", "dest", "a", "b"]), [1, 2, 3]);
    assert_eq!(keys("PFMERGE", &["dest", "a", "b"]), [0, 1, 2]);
    assert_eq!(keys("BLPOP", &["a", "b", "0"]), [0, 1]);
    assert!(keys("PING", &[]).is_empty());
    assert!(keys("GET", &[]).is_empty(), "too few arguments name no key");
}

#[test]
fn keys_of_subcommands() {
    assert_eq!(keys("OBJECT", &["ENCODING", "k"]), [1]);
    assert_eq!(keys("MEMORY", &["USAGE", "k", "SAMPLES", "5"]), [1]);
    assert_eq!(keys("XGROUP", &["CREATE", "s", "g", "$"]), [1]);
    assert_eq!(keys("XINFO", &["STREAM", "s"]), [1]);
    assert!(lookup("OBJECT").unwrap().keys_in(&["nope", "k"]).is_none());
}

#[test]
fn keys_counted_or_after_a_keyword() {
    assert_eq!(
        keys("ZUNIONSTORE", &["d", "2", "a", "b", "WEIGHTS", "1", "2"]),
        [0, 2, 3]
    );
    assert_eq!(keys("ZINTER", &["2", "a", "b"]), [1, 2]);
    assert_eq!(keys("SINTERCARD", &["2", "a", "b", "LIMIT", "1"]), [1, 2]);
    assert_eq!(keys("LMPOP", &["2", "a", "b", "LEFT"]), [1, 2]);
    assert_eq!(keys("BLMPOP", &["0", "2", "a", "b", "LEFT"]), [2, 3]);
    assert_eq!(keys("BZMPOP", &["1.5", "1", "z", "MIN"]), [2]);
    assert_eq!(keys("EVAL", &["return 1", "2", "a", "b", "x"]), [2, 3]);
    assert!(
        keys("ZINTER", &["x", "a"]).is_empty(),
        "a count that isn't one"
    );
}

#[test]
fn keys_found_by_the_commands_own_rules() {
    assert_eq!(
        keys("XREAD", &["COUNT", "1", "STREAMS", "s1", "s2", "0", "0"]),
        [3, 4]
    );
    assert_eq!(
        keys("XREAD", &["BLOCK", "0", "STREAMS", "STREAMS", "0"]),
        [3],
        "a stream named STREAMS"
    );
    assert_eq!(
        keys(
            "XREADGROUP",
            &["GROUP", "g", "c", "NOACK", "STREAMS", "s", ">"]
        ),
        [5]
    );
    assert!(
        keys("XREAD", &["STREAMS", "s1", "s2", "0"]).is_empty(),
        "an odd count"
    );
    assert_eq!(
        keys("SORT", &["l", "LIMIT", "0", "1", "STORE", "d"]),
        [0, 5]
    );
    assert_eq!(keys("SORT", &["l", "GET", "STORE", "ALPHA"]), [0]);
    assert_eq!(keys("SORT_RO", &["l", "ALPHA"]), [0]);
    assert_eq!(
        keys("GEORADIUS", &["g", "1", "2", "3", "km", "STORE", "dest"]),
        [0, 6]
    );
    assert_eq!(
        keys(
            "GEORADIUSBYMEMBER",
            &["g", "m", "3", "km", "STOREDIST", "d"]
        ),
        [0, 5]
    );
    assert_eq!(keys("MIGRATE", &["h", "6379", "k", "0", "1000"]), [2]);
    assert_eq!(
        keys(
            "MIGRATE",
            &["h", "6379", "", "0", "1000", "AUTH", "pw", "KEYS", "a", "b"]
        ),
        [8, 9]
    );
}

#[test]
fn channels_are_not_keys() {
    assert!(keys("SPUBLISH", &["ch", "msg"]).is_empty());
    assert!(keys("PUBLISH", &["ch", "msg"]).is_empty());
}

#[test]
fn marked_keys_are_checked() {
    let pfmerge = lookup("PFMERGE").unwrap();
    assert_eq!(pfmerge.check_keys(&["d", "a", "b"], &[0, 1, 2]), Ok(()));
    assert_eq!(
        pfmerge.check_keys(&["d", "a", "b"], &[0, 2]),
        Err(KeyMismatch::Unmarked(1))
    );
    assert_eq!(KeyMismatch::Unmarked(1).to_string(), "argument 2 is a key");
    let hset = lookup("HSET").unwrap();
    assert_eq!(
        hset.check_keys(&["h", "f", "v"], &[0, 1]),
        Err(KeyMismatch::NotAKey(1))
    );
    assert_eq!(
        hset.check_keys(&["h", "f", "v"], &[2, 0, 2]),
        Err(KeyMismatch::NotAKey(2)),
        "marked positions in any order"
    );
    // The first argument that differs, whichever way.
    assert_eq!(
        lookup("RENAME").unwrap().check_keys(&["a", "b"], &[1]),
        Err(KeyMismatch::Unmarked(0))
    );
    // A container given no subcommand it has is left for Redis to reject.
    assert_eq!(lookup("OBJECT").unwrap().check_keys(&["nope"], &[]), Ok(()));
}

#[test]
fn refusals() {
    let refusal = |command: &str, args: &[&str]| lookup(command).unwrap().refusal_for(args);
    for (command, expected) in [
        ("MULTI", Refusal::Transaction),
        ("WATCH", Refusal::Transaction),
        ("SUBSCRIBE", Refusal::PubSub),
        ("SSUBSCRIBE", Refusal::PubSub),
        ("PUBLISH", Refusal::PubSub),
        ("EVALSHA_RO", Refusal::Script),
        ("FCALL", Refusal::Script),
        ("KEYS", Refusal::Scan),
        ("SCAN", Refusal::Scan),
        ("SELECT", Refusal::Isolation),
        ("FLUSHALL", Refusal::Isolation),
        ("DBSIZE", Refusal::Isolation),
        ("INFO", Refusal::Isolation),
        ("MONITOR", Refusal::Connection),
        ("HELLO", Refusal::Connection),
        ("CONFIG", Refusal::Server),
        ("SLAVEOF", Refusal::Server),
        ("SYNC", Refusal::Server),
    ] {
        assert_eq!(refusal(command, &[]), Some(expected), "{command}");
    }
    assert_eq!(refusal("CLIENT", &["LIST"]), Some(Refusal::Connection));
    assert_eq!(refusal("CLIENT", &["NOPE"]), Some(Refusal::Connection));
    assert_eq!(refusal("SCRIPT", &["LOAD", "x"]), Some(Refusal::Script));
    assert_eq!(refusal("SORT", &["l", "ALPHA"]), None);
    assert_eq!(
        refusal("SORT", &["l", "by", "w_*"]),
        Some(Refusal::SortPattern)
    );
    assert_eq!(
        refusal("SORT_RO", &["l", "GET", "#"]),
        Some(Refusal::SortPattern)
    );
    // COPY stays in the database unless DB names another; a key named "DB"
    // is a key.
    assert_eq!(refusal("COPY", &["a", "b", "REPLACE"]), None);
    assert_eq!(refusal("COPY", &["DB", "db"]), None);
    assert_eq!(
        refusal("COPY", &["a", "b", "db", "1"]),
        Some(Refusal::CopyToDatabase)
    );
    assert_eq!(
        refusal("COPY", &["a", "b", "REPLACE", "DB", "1"]),
        Some(Refusal::CopyToDatabase)
    );
    for command in ["GET", "OBJECT", "MEMORY", "XINFO", "WAIT", "BLPOP", "TOUCH"] {
        assert_eq!(lookup(command).unwrap().refusal, None, "{command}");
    }
    assert_eq!(refusal("OBJECT", &["FREQ", "k"]), None);
}

#[test]
fn blocking() {
    let blocks = |command: &str, args: &[&str]| lookup(command).unwrap().blocks(args);
    for command in [
        "BLPOP",
        "BRPOP",
        "BRPOPLPUSH",
        "BLMOVE",
        "BLMPOP",
        "BZPOPMIN",
        "BZPOPMAX",
        "BZMPOP",
        "WAIT",
        "WAITAOF",
    ] {
        assert!(blocks(command, &[]), "{command}");
    }
    assert!(!blocks("LPOP", &["l"]));
    assert!(!blocks("XREAD", &["STREAMS", "s", "0"]));
    assert!(blocks("XREAD", &["block", "0", "STREAMS", "s", "0"]));
    assert!(
        !blocks("XREAD", &["STREAMS", "BLOCK", "0"]),
        "a stream named BLOCK"
    );
    assert!(blocks(
        "XREADGROUP",
        &["GROUP", "g", "c", "BLOCK", "10", "STREAMS", "s", ">"]
    ));
}

#[test]
fn replies_naming_keys() {
    let named: Vec<_> = commands()
        .iter()
        .filter(|c| c.reply_names_keys)
        .map(|c| c.name)
        .collect();
    assert_eq!(
        named,
        [
            "BLMPOP",
            "BLPOP",
            "BRPOP",
            "BZMPOP",
            "BZPOPMAX",
            "BZPOPMIN",
            "LMPOP",
            "XREAD",
            "XREADGROUP",
            "ZMPOP"
        ]
    );
}

#[test]
fn the_version_is_recorded() {
    assert!(REDIS_VERSION.starts_with("7."), "{REDIS_VERSION}");
}
