//! Which keys a command touches, from its arguments, before it runs.
//!
//! A database kept on disk need not be held in memory whole: a key is read from
//! disk the first time a command touches it (see [`crate::lazy`]). For that,
//! the server has to know which keys a command will touch before running it.
//! Redis's command table says so for most commands (see
//! [`encore_redis_commands`]). The rest are named here: those that touch other
//! databases, or every key, and those newer than the table.
//!
//! A command that lists no keys touches none. One that cannot be read here —
//! that touches every key, like `KEYS`, or that the server does not know —
//! touches its whole database: always correct, if slower, as the database is
//! then read whole.

/// The keys a command touches.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Touches {
    /// Single keys, by database.
    pub keys: Vec<(usize, String)>,
    /// Databases touched whole.
    pub dbs: Vec<usize>,
    /// Whether every database is touched whole.
    pub every_db: bool,
}

impl Touches {
    fn keys(db: usize, keys: impl IntoIterator<Item = String>) -> Self {
        Touches {
            keys: keys.into_iter().map(|key| (db, key)).collect(),
            ..Default::default()
        }
    }

    fn db(db: usize) -> Self {
        Touches {
            dbs: vec![db],
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.dbs.is_empty() && !self.every_db
    }
}

/// The keys `cmd` (upper case) touches when run with `args` (not counting the
/// command) in database `db`.
pub fn touches(cmd: &str, args: &[Vec<u8>], db: usize) -> Touches {
    let arg = |i: usize| args.get(i).map(|a| String::from_utf8_lossy(a).into_owned());
    let upper = |i: usize| arg(i).map(|a| a.to_uppercase());

    match cmd {
        // Every key of a database, or of all of them.
        "KEYS" | "SCAN" | "DBSIZE" | "RANDOMKEY" | "FLUSHDB" => return Touches::db(db),
        // Clears what is on disk without reading it (see
        // `Inner::flush_all`).
        "FLUSHALL" => return Touches::default(),
        "SWAPDB" => {
            let mut dbs = vec![];
            for i in 0..2 {
                match arg(i).and_then(|a| a.parse::<usize>().ok()) {
                    Some(other) => dbs.push(other),
                    None => return Touches::default(),
                }
            }
            return Touches {
                dbs,
                ..Default::default()
            };
        }

        // A key, and the same key in another database.
        "MOVE" => {
            let (Some(key), Some(to)) = (arg(0), arg(1).and_then(|a| a.parse::<usize>().ok()))
            else {
                return Touches::default();
            };
            return Touches {
                keys: vec![(db, key.clone()), (to, key)],
                ..Default::default()
            };
        }
        "COPY" => {
            let (Some(from), Some(to)) = (arg(0), arg(1)) else {
                return Touches::default();
            };
            let mut dest_db = db;
            let mut i = 2;
            while let Some(opt) = upper(i) {
                if opt == "DB"
                    && let Some(n) = arg(i + 1).and_then(|a| a.parse::<usize>().ok())
                {
                    dest_db = n;
                    i += 1;
                }
                i += 1;
            }
            return Touches {
                keys: vec![(db, from), (dest_db, to)],
                ..Default::default()
            };
        }

        // Each key a script touches is read as it calls the command that does.
        "EVAL" | "EVALSHA" | "EVAL_RO" | "EVALSHA_RO" => return Touches::default(),

        // Not in Redis's command table: newer than it (Redis 7.4), or
        // miniredis's own.
        "HEXPIRE" => return Touches::keys(db, arg(0)),
        "MINIREDIS.FASTFORWARD" => return Touches::default(),
        _ => {}
    }

    let Some(keys) = encore_redis_commands::lookup(cmd).and_then(|command| command.keys_in(args))
    else {
        return Touches::db(db);
    };
    Touches::keys(db, keys.into_iter().filter_map(arg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<Vec<u8>> {
        list.iter().map(|a| a.as_bytes().to_vec()).collect()
    }

    fn keys(cmd: &str, list: &[&str]) -> Vec<String> {
        let t = touches(cmd, &args(list), 0);
        assert!(t.dbs.is_empty() && !t.every_db, "{cmd} touches whole dbs");
        t.keys.into_iter().map(|(_, key)| key).collect()
    }

    #[test]
    fn keys_come_from_the_table() {
        assert_eq!(keys("GET", &["k"]), ["k"]);
        assert_eq!(keys("HSET", &["h", "f", "v"]), ["h"]);
        assert_eq!(keys("MSET", &["a", "1", "b", "2"]), ["a", "b"]);
        assert_eq!(keys("DEL", &["a", "b", "c"]), ["a", "b", "c"]);
        assert_eq!(keys("RENAME", &["from", "to"]), ["from", "to"]);
        assert_eq!(
            keys("BITOP", &["AND", "dest", "a", "b"]),
            ["dest", "a", "b"]
        );
        assert_eq!(keys("OBJECT", &["ENCODING", "k"]), ["k"]);
        assert!(keys("PING", &[]).is_empty());
        assert!(keys("MINIREDIS.FASTFORWARD", &["10"]).is_empty());
        assert!(keys("GET", &[]).is_empty(), "too few arguments");
    }

    #[test]
    fn keys_found_by_reading_the_arguments() {
        assert_eq!(
            keys("ZUNIONSTORE", &["d", "2", "a", "b", "WEIGHTS", "1", "2"]),
            ["d", "a", "b"]
        );
        assert_eq!(keys("ZINTER", &["2", "a", "b"]), ["a", "b"]);
        assert_eq!(
            keys("XREAD", &["COUNT", "1", "STREAMS", "s1", "s2", "0", "0"]),
            ["s1", "s2"]
        );
        assert_eq!(
            keys("GEORADIUS", &["g", "1", "2", "3", "km", "STORE", "dest"]),
            ["g", "dest"]
        );
        assert_eq!(keys("MEMORY", &["USAGE", "k"]), ["k"]);
        assert_eq!(keys("LMOVE", &["a", "b", "LEFT", "RIGHT"]), ["a", "b"]);
        assert_eq!(
            keys("SORT", &["l", "LIMIT", "0", "1", "STORE", "d"]),
            ["l", "d"]
        );
        assert_eq!(keys("HEXPIRE", &["h", "10", "FIELDS", "1", "f"]), ["h"]);
        assert!(keys("EVAL", &["return 1", "1", "k"]).is_empty());
    }

    #[test]
    fn keys_in_other_databases() {
        let moved = touches("MOVE", &args(&["k", "3"]), 1);
        assert_eq!(moved.keys, [(1, "k".to_owned()), (3, "k".to_owned())]);
        let copied = touches("COPY", &args(&["a", "b", "DB", "2", "REPLACE"]), 0);
        assert_eq!(copied.keys, [(0, "a".to_owned()), (2, "b".to_owned())]);
    }

    #[test]
    fn whole_databases() {
        assert_eq!(touches("KEYS", &args(&["*"]), 4).dbs, [4]);
        assert_eq!(touches("SWAPDB", &args(&["0", "1"]), 4).dbs, [0, 1]);
        assert!(touches("FLUSHALL", &[], 0).is_empty());
        assert_eq!(touches("NOT-A-COMMAND", &args(&["x"]), 2).dbs, [2]);
    }
}
