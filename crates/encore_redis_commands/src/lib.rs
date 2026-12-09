//! Redis's command table: what each command is, which of its arguments are
//! keys, and whether Encore lets an app send it as it is.
//!
//! The table ([`table.rs`](table)) is generated from the command JSON in the
//! Redis source (`src/commands/*.json`) by `cargo xtask
//! generate-redis-commands` (`xtask/src/redis_commands.rs` says how to run
//! it, and `--check` that the table is current); its header names the
//! release. What Redis's JSON
//! does not say is Encore's, and is in the generator: which commands are
//! refused ([`Refusal`]), which name keys in their replies, and which block
//! only when asked to.
//!
//! It is shared by the SDK core, which checks a raw command's marked keys
//! against it ([`Command::check_keys`]); the parser, which classifies a
//! command's access by its ACL categories ([`Acl`]); and miniredis, which reads
//! its arities, flags and key positions from it.
//!
//! Arguments are given without the command's name: `args[0]` of
//! `XGROUP CREATE s g $` is `CREATE`. Key positions index the same slice.

mod keys;
#[rustfmt::skip]
mod table;

pub use keys::KeyMismatch;

/// A Redis command, or a subcommand of a container such as `CLIENT` or
/// `XGROUP`.
#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    /// The name, upper case. A subcommand's is its own (`CREATE`), without
    /// its container's.
    pub name: &'static str,
    /// The container a subcommand belongs to (`XGROUP`).
    pub container: Option<&'static str>,
    /// Redis's arity, counting the name (and a subcommand's container): `n`
    /// arguments exactly if positive, at least `-n` if negative.
    pub arity: i32,
    pub flags: Flags,
    /// The ACL categories, with those Redis derives from the flags (`@read`,
    /// `@write`, `@fast`/`@slow`, `@admin`, …).
    pub acl: Acl,
    /// The group Redis's documentation files the command under.
    pub group: Group,
    /// Where the keys are among the arguments, as Redis's key specs say.
    pub key_specs: &'static [KeySpec],
    /// How the keys are found when the key specs can't say on their own.
    pub keys_fn: Option<KeysFn>,
    /// Whether the command can block its connection.
    pub blocking: Blocking,
    /// Whether the reply names keys, which then carry the database's prefix.
    pub reply_names_keys: bool,
    /// Why an app may not send the command itself, if it may not.
    pub refusal: Option<Refusal>,
    /// A container's subcommands, sorted by name.
    pub subcommands: &'static [Command],
}

/// Redis's command flags (`command_flags`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Flags(u32);

/// Redis's ACL categories (`acl_categories`, and those implied by the flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Acl(u32);

/// The flags of a key spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyFlags(u16);

macro_rules! bitset {
    ($ty:ident: $($name:ident = $bit:expr),* $(,)?) => {
        impl $ty {
            pub const NONE: $ty = $ty(0);
            $(pub const $name: $ty = $ty(1 << $bit);)*

            pub const fn union(self, other: $ty) -> $ty {
                $ty(self.0 | other.0)
            }

            /// Whether every bit of `other` is set.
            pub const fn contains(self, other: $ty) -> bool {
                self.0 & other.0 == other.0
            }

            /// Whether any bit of `other` is set.
            pub const fn intersects(self, other: $ty) -> bool {
                self.0 & other.0 != 0
            }

            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }

            /// Each bit set, as Redis spells it.
            pub fn names(self) -> impl Iterator<Item = &'static str> {
                const ALL: &[($ty, &str)] = &[$(($ty::$name, stringify!($name))),*];
                ALL.iter()
                    .filter(move |(bit, _)| self.contains(*bit))
                    .map(|(_, name)| *name)
            }
        }
    };
}

bitset!(Flags:
    WRITE = 0, READONLY = 1, DENYOOM = 2, ADMIN = 3, PUBSUB = 4, NOSCRIPT = 5,
    BLOCKING = 6, LOADING = 7, STALE = 8, SKIP_MONITOR = 9, SKIP_SLOWLOG = 10,
    ASKING = 11, FAST = 12, NO_AUTH = 13, MAY_REPLICATE = 14, SENTINEL = 15,
    NO_MANDATORY_KEYS = 16, PROTECTED = 17, NO_ASYNC_LOADING = 18, NO_MULTI = 19,
    ALLOW_BUSY = 20, TOUCHES_ARBITRARY_KEYS = 21,
);

bitset!(Acl:
    KEYSPACE = 0, READ = 1, WRITE = 2, SET = 3, SORTEDSET = 4, LIST = 5, HASH = 6,
    STRING = 7, BITMAP = 8, HYPERLOGLOG = 9, GEO = 10, STREAM = 11, PUBSUB = 12,
    ADMIN = 13, FAST = 14, SLOW = 15, BLOCKING = 16, DANGEROUS = 17,
    CONNECTION = 18, TRANSACTION = 19, SCRIPTING = 20,
);

bitset!(KeyFlags:
    RO = 0, RW = 1, OW = 2, RM = 3, ACCESS = 4, UPDATE = 5, INSERT = 6, DELETE = 7,
    NOT_KEY = 8, INCOMPLETE = 9, VARIABLE_FLAGS = 10,
);

impl Acl {
    /// The categories of the data types: what Encore grants access by.
    pub const DATA_TYPES: Acl = Acl(Acl::KEYSPACE.0
        | Acl::SET.0
        | Acl::SORTEDSET.0
        | Acl::LIST.0
        | Acl::HASH.0
        | Acl::STRING.0
        | Acl::BITMAP.0
        | Acl::HYPERLOGLOG.0
        | Acl::GEO.0
        | Acl::STREAM.0);

    /// The categories of the data types among these.
    pub const fn data_types(self) -> Acl {
        Acl(self.0 & Acl::DATA_TYPES.0)
    }
}

/// The group Redis's documentation files a command under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Group {
    Bitmap,
    Cluster,
    Connection,
    Generic,
    Geo,
    Hash,
    HyperLogLog,
    List,
    PubSub,
    Scripting,
    Server,
    Set,
    SortedSet,
    Stream,
    String,
    Transactions,
}

/// One of a command's key specs: where to start looking, then how to find
/// the keys from there. Positions count the command's name as 0, as Redis's
/// do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySpec {
    pub flags: KeyFlags,
    pub begin_search: BeginSearch,
    pub find_keys: FindKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginSearch {
    /// At this position.
    Index(i32),
    /// After the first argument equal to `keyword`, searching from
    /// `start_from` (backwards from the end if negative).
    Keyword {
        keyword: &'static str,
        start_from: i32,
    },
    /// The key spec can't say: see [`Command::keys_fn`].
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindKeys {
    /// Every `step`th argument from the start to `last_key` past it (counted
    /// from the end if negative). With a `limit`, only the first `1/limit`
    /// of what is left: XREAD's keys, which its ids follow.
    Range {
        last_key: i32,
        step: i32,
        limit: i32,
    },
    /// The count of keys at `key_num_index` past the start, then the keys from
    /// `first_key` past it, every `step`th.
    KeyNum {
        key_num_index: i32,
        first_key: i32,
        step: i32,
    },
    Unknown,
}

/// How a command's keys are found when its key specs are incomplete: Redis's
/// own `getkeys` functions, written out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeysFn {
    /// SORT: the key, and where `STORE` puts the result.
    Sort,
    /// SORT_RO: the key.
    SortRo,
    /// XREAD, XREADGROUP: the first half of what follows `STREAMS`, after the
    /// options.
    Xread,
    /// GEORADIUS, GEORADIUSBYMEMBER: the key, and where `STORE` or `STOREDIST`
    /// puts the result.
    Georadius,
    /// MIGRATE: the key, or those after `KEYS`.
    Migrate,
}

/// Whether a command can block its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocking {
    Never,
    Always,
    /// Only when given a `BLOCK` option: XREAD and XREADGROUP.
    WithBlockOption,
}

/// Why an app may not send a command through the raw-command escape hatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    /// MULTI, EXEC, DISCARD, WATCH, UNWATCH: the SDK's transactions run them.
    Transaction,
    /// The Pub/Sub commands: the SDK's `pubsub` group prefixes the channels.
    PubSub,
    /// EVAL, EVALSHA, FCALL, FUNCTION, SCRIPT and their read-only forms: the
    /// SDK's scripts run them.
    Script,
    /// KEYS, SCAN: the SDK's `scan` lists only the database's keys.
    Scan,
    /// SORT and SORT_RO with BY or GET, whose patterns name keys that can't
    /// be prefixed.
    SortPattern,
    /// COPY with DB, which copies into another of the server's databases.
    CopyToDatabase,
    /// What reaches beyond the database's keys: SELECT, SWAPDB, MOVE, MIGRATE,
    /// FLUSHDB, FLUSHALL, RANDOMKEY, DBSIZE, and INFO, which reports on every
    /// database of the server.
    Isolation,
    /// What changes the pooled connection's state: AUTH, HELLO, RESET, QUIT,
    /// CLIENT, MONITOR, and the cluster's READONLY, READWRITE and ASKING.
    Connection,
    /// The server's administration: CONFIG, DEBUG, ACL, SHUTDOWN, SAVE,
    /// REPLICAOF, CLUSTER and every command Redis flags `admin`.
    Server,
}

impl Refusal {
    /// Why the command is refused, and what to use instead, in no SDK's
    /// spelling.
    /// Whether the command is refused only with some arguments (SORT with
    /// BY, COPY with DB), which its name alone doesn't say.
    pub fn depends_on_arguments(self) -> bool {
        matches!(self, Refusal::SortPattern | Refusal::CopyToDatabase)
    }

    pub fn reason(self) -> &'static str {
        match self {
            Refusal::Transaction => "transactions are run with the database's transaction or watch",
            Refusal::PubSub => {
                "Pub/Sub goes through the database's pubsub group, which keeps its channels apart from other databases'"
            }
            Refusal::Script => "scripts are run with the database's Script",
            Refusal::Scan => {
                "keys are listed with the generic group's scan, which lists only the database's own"
            }
            Refusal::SortPattern => {
                "the patterns of BY and GET name keys that can't be given the database's prefix"
            }
            Refusal::CopyToDatabase => {
                "with DB it copies into another database, beyond the database's own keys"
            }
            Refusal::Isolation => "it reaches beyond the database's own keys",
            Refusal::Connection => "it changes the state of a connection other calls share",
            Refusal::Server => "it administers the server, which an app doesn't",
        }
    }
}

/// The command `name`, in any case. A subcommand can be named with its
/// container, as Redis's ACL rules do: `XGROUP|CREATE`.
pub fn lookup(name: &str) -> Option<&'static Command> {
    match name.split_once('|') {
        Some((container, sub)) => find(table::COMMANDS, container)?.subcommand(sub),
        None => find(table::COMMANDS, name),
    }
}

/// Every command, sorted by name. Subcommands are in their containers.
pub fn commands() -> &'static [Command] {
    table::COMMANDS
}

/// The Redis release the table was generated from.
pub const REDIS_VERSION: &str = table::REDIS_VERSION;

fn find(commands: &'static [Command], name: &str) -> Option<&'static Command> {
    commands
        .binary_search_by(|c| cmp_upper(c.name.as_bytes(), name.as_bytes()))
        .ok()
        .map(|i| &commands[i])
}

/// `a`, upper case already, against `b` in any case.
fn cmp_upper(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    a.iter().copied().cmp(b.iter().map(u8::to_ascii_uppercase))
}

impl Command {
    /// The subcommand `name`, in any case, of a container.
    pub fn subcommand(&self, name: &str) -> Option<&'static Command> {
        find(self.subcommands, name)
    }

    /// The command `args` run: this one, or the subcommand `args[0]` names if
    /// this is a container. `None` for a container given no subcommand it
    /// has.
    pub fn resolve<A: AsRef<[u8]>>(&'static self, args: &[A]) -> Option<&'static Command> {
        if self.subcommands.is_empty() {
            return Some(self);
        }
        let sub = std::str::from_utf8(args.first()?.as_ref()).ok()?;
        self.subcommand(sub)
    }

    /// The name as Redis's ACL rules spell it: `XGROUP|CREATE` for a
    /// subcommand.
    pub fn full_name(&self) -> String {
        match self.container {
            Some(container) => format!("{container}|{}", self.name),
            None => self.name.to_string(),
        }
    }

    /// Whether Redis flags it as a write.
    pub fn is_write(&self) -> bool {
        self.flags.contains(Flags::WRITE)
    }

    /// Whether Redis flags it as reading data and nothing else.
    pub fn is_read_only(&self) -> bool {
        self.flags.contains(Flags::READONLY)
    }

    /// Whether a run with `args` can block its connection.
    pub fn blocks<A: AsRef<[u8]>>(&self, args: &[A]) -> bool {
        match self.blocking {
            Blocking::Never => false,
            Blocking::Always => true,
            Blocking::WithBlockOption => args
                .iter()
                .take_while(|a| !a.as_ref().eq_ignore_ascii_case(b"STREAMS"))
                .any(|a| a.as_ref().eq_ignore_ascii_case(b"BLOCK")),
        }
    }

    /// Why a run with `args` is refused, if it is: the command's refusal, or
    /// the subcommand's, or SORT's when given a pattern.
    pub fn refusal_for<A: AsRef<[u8]>>(&'static self, args: &[A]) -> Option<Refusal> {
        let command = self.resolve(args).unwrap_or(self);
        match command.refusal? {
            Refusal::SortPattern => args
                .iter()
                .any(|a| {
                    a.as_ref().eq_ignore_ascii_case(b"BY")
                        || a.as_ref().eq_ignore_ascii_case(b"GET")
                })
                .then_some(Refusal::SortPattern),
            // COPY source destination [DB destination-db] [REPLACE]
            Refusal::CopyToDatabase => args
                .iter()
                .skip(2)
                .any(|a| a.as_ref().eq_ignore_ascii_case(b"DB"))
                .then_some(Refusal::CopyToDatabase),
            refusal => Some(refusal),
        }
    }

    /// The positions in `args` of the keys a run with them names, in order.
    /// `None` for a container given no subcommand it has.
    ///
    /// Arguments too few for the command name fewer keys: Redis rejects such
    /// a run on its own.
    pub fn keys_in<A: AsRef<[u8]>>(&'static self, args: &[A]) -> Option<Vec<usize>> {
        let command = self.resolve(args)?;
        let args: Vec<&[u8]> = args.iter().map(AsRef::as_ref).collect();
        Some(keys::positions(command, &args))
    }

    /// Checks that the arguments marked as keys, by their positions in
    /// `args`, are exactly those the command takes as keys. A container given
    /// no subcommand it has passes, as Redis will reject it.
    pub fn check_keys<A: AsRef<[u8]>>(
        &'static self,
        args: &[A],
        marked: &[usize],
    ) -> Result<(), KeyMismatch> {
        match self.keys_in(args) {
            Some(keys) => keys::compare(&keys, marked),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
