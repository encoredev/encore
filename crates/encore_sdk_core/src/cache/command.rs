//! Running any Redis command on a [`Client`].
//!
//! A [`Command`] says which of its arguments are keys. That is what lets the
//! client do for any command what a database needs: prefix every key with
//! the database's own, so databases sharing a server — and, under
//! test, each test's instance of one — never see each other's, and trace the
//! call with the keys it touched.
//!
//! A command an app names itself ([`Command::raw`]) is checked against
//! Redis's command table before it is sent: whether it may be sent at all,
//! whether a handle that only reads may send it, and whether its marked keys
//! are its keys. A command that blocks its connection (`BLPOP`, `XREAD` with
//! `BLOCK`), named or raw, runs on a connection of its own, and is refused in
//! a batch or on an acquired connection. Keys in the replies of the commands
//! the table says name them (the pops, `XREAD`) lose the database's prefix.

use std::borrow::Cow;
use std::pin::Pin;

use super::lifecycle::{Connection as ManagedConnection, RedisConnectionManager};
use bb8::PooledConnection;
use bb8_redis::redis::{self, Value};
use futures::{Stream, StreamExt};

use crate::cache::client::Client;
use crate::cache::error::{Error, OpError, OpResult, Result};
use crate::cache::wire::intern;
use crate::telemetry::{self, Tracer};

/// One argument of a [`Command`].
#[derive(Debug, Clone)]
enum Arg {
    /// A key, or a channel: something the database's prefix applies to.
    Key(Vec<u8>),
    /// A glob pattern of keys (SCAN's MATCH): the database's prefix, its glob
    /// characters escaped, applies to it.
    Pattern(Vec<u8>),
    Value(Vec<u8>),
}

/// A Redis command, with its keys marked.
#[derive(Debug, Clone)]
pub struct Command {
    /// What a trace calls it.
    operation: &'static str,
    /// The command as Redis names it.
    name: Cow<'static, str>,
    write: bool,
    /// Named by the app itself, so checked against Redis's command table
    /// before it is sent.
    raw: bool,
    /// Sent through a handle that can only read.
    read_only: bool,
    args: Vec<Arg>,
}

/// Where a command is run, which decides whether it may block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Context {
    /// On the database: a command that blocks gets a connection of its own.
    Database,
    /// Queued in a pipeline or a transaction.
    Batch,
    /// On a connection taken out of the pool.
    Connection,
}

impl Command {
    /// A command Redis calls `name`, traced as `operation`.
    pub fn new(operation: &'static str, name: impl Into<Cow<'static, str>>, write: bool) -> Self {
        Self {
            operation,
            name: name.into(),
            write,
            raw: false,
            read_only: false,
            args: Vec::new(),
        }
    }

    /// A command an app names itself, traced as its name in lower case.
    ///
    /// Before it is sent it is checked against Redis's command table, and
    /// refused with [`Error::Refused`] if:
    /// - the table refuses it ([`encore_redis_commands::Refusal`]): it would
    ///   reach past the database's keys, change a connection others share, or
    ///   has an SDK call of its own (transactions, Pub/Sub, scripts, SCAN);
    /// - it is sent through a [read-only](Command::read_only) handle and Redis
    ///   flags it as a write, or the table doesn't know it;
    /// - its marked keys aren't its keys ([`Command::check_keys`]).
    ///
    /// A command the table doesn't know, such as a module's, is sent with its
    /// keys as marked.
    pub fn raw(name: &str) -> Self {
        Self {
            operation: intern(&name.to_ascii_lowercase()),
            name: Cow::Owned(name.to_owned()),
            write: true,
            raw: true,
            read_only: false,
            args: Vec::new(),
        }
    }

    /// Marks the command as sent through a handle that can only read: a raw
    /// command is then refused unless Redis says it doesn't write.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Appends a key: an argument the database's key prefix applies to.
    pub fn key(mut self, key: impl Into<Vec<u8>>) -> Self {
        self.args.push(Arg::Key(key.into()));
        self
    }

    /// Appends a glob pattern of keys, `SCAN`'s `MATCH`: sent after the
    /// database's prefix, with the prefix's `*`, `?`, `[`, `]` and `\\`
    /// escaped, so that it matches only the database's keys.
    pub fn pattern(mut self, pattern: impl Into<Vec<u8>>) -> Self {
        self.args.push(Arg::Pattern(pattern.into()));
        self
    }

    /// Appends any other argument.
    pub fn arg(mut self, arg: impl Into<Vec<u8>>) -> Self {
        self.args.push(Arg::Value(arg.into()));
        self
    }

    pub fn operation(&self) -> &'static str {
        self.operation
    }

    /// The command as Redis names it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the command writes. A raw command writes unless Redis's command
    /// table says it doesn't, so one the table doesn't know writes.
    pub fn is_write(&self) -> bool {
        if !self.raw {
            return self.write;
        }
        self.table_entry().is_none_or(|command| command.is_write())
    }

    /// Whether the command was named by the app itself: see [`Command::raw`].
    pub fn is_raw(&self) -> bool {
        self.raw
    }

    /// Whether the command blocks its connection, as Redis's command table
    /// says of it with these arguments: `BLPOP`, or `XREAD` given `BLOCK`.
    pub fn blocks(&self) -> bool {
        encore_redis_commands::lookup(&self.name)
            .is_some_and(|command| command.blocks(&self.arg_bytes()))
    }

    /// The table's entry for the command, the subcommand it runs if it is a
    /// container. `None` if the table doesn't know it.
    fn table_entry(&self) -> Option<&'static encore_redis_commands::Command> {
        encore_redis_commands::lookup(&self.name)?.resolve(&self.arg_bytes())
    }

    fn arg_bytes(&self) -> Vec<&[u8]> {
        self.args
            .iter()
            .map(|arg| match arg {
                Arg::Key(bytes) | Arg::Pattern(bytes) | Arg::Value(bytes) => bytes.as_slice(),
            })
            .collect()
    }

    /// The first argument, as given: what a command such as `CLIENT` is asked
    /// to do.
    pub fn subcommand(&self) -> Option<&[u8]> {
        self.args.first().map(|arg| match arg {
            Arg::Key(bytes) | Arg::Pattern(bytes) | Arg::Value(bytes) => bytes.as_slice(),
        })
    }

    /// Why the command can't be sent as it is, if it can't: what its keys mean
    /// to Redis beyond marking them. `XREAD` and `XREADGROUP` split what follows
    /// `STREAMS` in half, keys then ids, so an id count that differs from the
    /// key count would have Redis take an id as a key, which nothing prefixes:
    /// another database's stream.
    fn invalid(&self) -> Option<String> {
        let name = &self.name;
        if !name.eq_ignore_ascii_case("XREAD") && !name.eq_ignore_ascii_case("XREADGROUP") {
            return None;
        }
        let streams = self
            .args
            .iter()
            .position(|arg| matches!(arg, Arg::Value(v) if v.eq_ignore_ascii_case(b"STREAMS")))?;
        let rest = &self.args[streams + 1..];
        let keys = rest.iter().take_while(|a| matches!(a, Arg::Key(_))).count();
        let ids = rest.len() - keys;
        let all_ids = rest[keys..].iter().all(|a| matches!(a, Arg::Value(_)));
        (keys == 0 || keys != ids || !all_ids).then(|| {
            format!(
                "{} needs an id for each stream it reads: got {keys} streams and {ids} ids",
                name.to_ascii_uppercase()
            )
        })
    }

    /// Checks that the arguments marked as keys are exactly those Redis's
    /// command table says the command takes as keys: what a command an app
    /// names itself must pass before it is sent, as a key left unmarked
    /// would reach another database's, and a value marked as a key would be
    /// sent with the prefix. A command the table doesn't know, such as a
    /// module's, passes: its keys are as marked.
    ///
    /// Not for a command an SDK names ([`Command::new`]), which marks
    /// channels as keys too.
    pub fn check_keys(&self) -> std::result::Result<(), KeyCheckError> {
        let Some(command) = encore_redis_commands::lookup(&self.name) else {
            return Ok(());
        };
        let args = self.arg_bytes();
        let marked: Vec<usize> = self
            .args
            .iter()
            .enumerate()
            .filter(|(_, arg)| matches!(arg, Arg::Key(_)))
            .map(|(i, _)| i)
            .collect();
        command
            .check_keys(&args, &marked)
            .map_err(|mismatch| KeyCheckError {
                command: self.name.to_ascii_uppercase(),
                mismatch,
            })
    }

    /// Why the command can't be run in `context`, if it can't: what
    /// [`Command::raw`] lists for a raw command, and for any command, that it
    /// blocks where it would hold up a connection others use. `read_only` is
    /// whether the client it is sent through only reads
    /// ([`Client::with_access`]), which refuses it if it writes, as sending it
    /// through a [read-only](Command::read_only) handle does.
    pub(super) fn refusal(&self, context: Context, read_only: bool) -> Option<String> {
        let name = self.name.to_ascii_uppercase();
        let read_only = read_only || self.read_only;
        if !self.raw && read_only && self.write {
            return Some(format!("{name} writes, and the handle can only read"));
        }
        if self.raw {
            let args = self.arg_bytes();
            let known = encore_redis_commands::lookup(&self.name);
            if let Some(refusal) = known.and_then(|command| command.refusal_for(&args)) {
                return Some(format!(
                    "{name} can't be sent as a command: {}",
                    refusal.reason()
                ));
            }
            if read_only {
                match self.table_entry() {
                    None => {
                        return Some(format!(
                            "{name} isn't a command Encore knows, so it can't tell whether it writes: \
                             send it through a handle that can write"
                        ));
                    }
                    Some(command) if command.is_write() => {
                        return Some(format!("{name} writes, and the handle can only read"));
                    }
                    Some(_) => {}
                }
            }
            if let Err(err) = self.check_keys() {
                return Some(err.to_string());
            }
        }
        if context != Context::Database && self.blocks() {
            return Some(match context {
                Context::Batch => format!(
                    "{name} blocks its connection, so it can't be queued in a pipeline or a transaction"
                ),
                _ => format!(
                    "{name} blocks its connection, so it runs on the database, not on a connection taken out of its pool"
                ),
            });
        }
        None
    }

    /// Removes the database's prefix from the keys in `reply`, for a command
    /// Redis's command table says names keys in its reply: the pops (`BLPOP`,
    /// `LMPOP`, `BZPOPMIN`, …) reply with the key first, and `XREAD` and
    /// `XREADGROUP` with each stream's key.
    fn strip_reply_keys(&self, reply: &mut Value, prefix: Option<&str>) {
        let Some(prefix) = prefix else {
            return;
        };
        let Some(command) = encore_redis_commands::lookup(&self.name) else {
            return;
        };
        if !command.reply_names_keys {
            return;
        }
        let strip = |key: &mut Value| {
            if let Value::BulkString(bytes) = key
                && bytes.starts_with(prefix.as_bytes())
            {
                bytes.drain(..prefix.len());
            }
        };
        let streams = matches!(command.name, "XREAD" | "XREADGROUP");
        match reply {
            Value::Map(entries) if streams => {
                for (key, _) in entries {
                    strip(key);
                }
            }
            Value::Array(items) if streams => {
                for item in items {
                    if let Value::Array(parts) = item
                        && let Some(key) = parts.first_mut()
                    {
                        strip(key);
                    }
                }
            }
            Value::Array(items) => {
                if let Some(key) = items.first_mut() {
                    strip(key);
                }
            }
            _ => {}
        }
    }

    fn build(&self, prefix: Option<&str>) -> redis::Cmd {
        let mut cmd = redis::cmd(&self.name);
        for arg in &self.args {
            match arg {
                Arg::Key(key) => cmd.arg(prefixed(prefix, key)),
                Arg::Pattern(pattern) => cmd.arg(escaped_prefix(prefix, pattern)),
                Arg::Value(value) => cmd.arg(value.as_slice()),
            };
        }
        cmd
    }

    /// The keys as they are sent, for the trace.
    fn keys(&self, prefix: Option<&str>) -> Vec<String> {
        self.args
            .iter()
            .filter_map(|arg| match arg {
                Arg::Key(key) => Some(String::from_utf8_lossy(&prefixed(prefix, key)).into_owned()),
                Arg::Pattern(_) | Arg::Value(_) => None,
            })
            .collect()
    }
}

/// A command whose marked keys aren't those Redis takes as keys: see
/// [`Command::check_keys`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCheckError {
    /// The command, upper case.
    pub command: String,
    /// The first argument that is a key and isn't marked, or the reverse. Its
    /// position counts the arguments after the command's name from 0.
    pub mismatch: encore_redis_commands::KeyMismatch,
}

impl std::fmt::Display for KeyCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use encore_redis_commands::KeyMismatch;
        let (n, command) = (self.mismatch.position() + 1, &self.command);
        match self.mismatch {
            KeyMismatch::Unmarked(_) => write!(
                f,
                "argument {n} of {command} is a key: mark it as one, so that it gets the database's prefix"
            ),
            KeyMismatch::NotAKey(_) => write!(
                f,
                "argument {n} of {command} is not a key: pass it as a plain argument"
            ),
        }
    }
}

impl std::error::Error for KeyCheckError {}

/// Refuses, before anything is sent, a command of `commands` that
/// [`Command::invalid`] says can't be sent as it is, or
/// [`Command::refusal`] can't be run in `context`.
fn refuse_invalid(commands: &[Command], context: Context, read_only: bool) -> OpResult<()> {
    for command in commands {
        if let Some(why) = command.refusal(context, read_only) {
            return Err(OpError::new(command.operation, "", Error::Refused(why)));
        }
        if let Some(why) = command.invalid() {
            let err = redis::RedisError::from((redis::ErrorKind::Client, "invalid command", why));
            return Err(OpError::new(command.operation, "", Error::Redis(err)));
        }
    }
    Ok(())
}

/// Strips the keys from each of a batch's replies, by the command it is the
/// reply of.
fn strip_batch_keys(commands: &[Command], replies: &mut [Value], prefix: Option<&str>) {
    for (command, reply) in commands.iter().zip(replies) {
        command.strip_reply_keys(reply, prefix);
    }
}

/// `pattern` after `prefix`, the prefix's glob characters escaped.
fn escaped_prefix(prefix: Option<&str>, pattern: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in prefix.unwrap_or_default().as_bytes() {
        if matches!(b, b'*' | b'?' | b'[' | b']' | b'\\') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.extend_from_slice(pattern);
    out
}

fn prefixed(prefix: Option<&str>, key: &[u8]) -> Vec<u8> {
    match prefix {
        Some(prefix) => [prefix.as_bytes(), key].concat(),
        None => key.to_vec(),
    }
}

/// What a batch of commands is traced as: one call, touching all their keys.
struct Batch<'a> {
    operation: &'static str,
    keys: Vec<String>,
    pipe: redis::Pipeline,
    commands: &'a [Command],
}

impl<'a> Batch<'a> {
    /// With `each`, a command that fails fails alone: its reply is the error,
    /// and the others' are theirs. Without, the batch fails as a whole.
    fn new(commands: &'a [Command], atomic: bool, each: bool, prefix: Option<&str>) -> Self {
        let mut pipe = redis::pipe();
        if atomic {
            pipe.atomic();
        }
        if each {
            pipe.ignore_errors();
        }
        for command in commands {
            pipe.add_command(command.build(prefix));
        }
        Batch {
            operation: if atomic { "transaction" } else { "pipeline" },
            keys: commands.iter().flat_map(|c| c.keys(prefix)).collect(),
            pipe,
            commands,
        }
    }

    /// The batch's replies, one per command, or `None` for a transaction that
    /// did not run because a watched key changed.
    async fn run(&self, conn: &mut ManagedConnection) -> Result<Option<Vec<Value>>> {
        if self.commands.is_empty() {
            return Ok(Some(Vec::new()));
        }
        match self.pipe.query_async::<Value>(conn).await? {
            Value::Nil => Ok(None),
            Value::Array(replies) => Ok(Some(replies)),
            other => Ok(Some(vec![other])),
        }
    }
}

async fn traced<T, Fut>(
    tracer: &Tracer,
    capture_keys: bool,
    database: &str,
    operation: &'static str,
    keys: &[String],
    run: impl FnOnce() -> Fut,
) -> OpResult<T>
where
    Fut: std::future::Future<Output = Result<T>>,
{
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    crate::cache::client::traced(tracer, capture_keys, database, operation, &keys, run).await
}

impl Client {
    /// A client for the database `database` on the server at `url`, storing
    /// its keys under `key_prefix`.
    ///
    /// Outside any runtime configuration, and untraced: for a test that brings
    /// its own server, which is the only way to run a command without a
    /// runtime to resolve the database from.
    pub fn connect(database: &str, url: &str, key_prefix: Option<String>) -> anyhow::Result<Self> {
        Client::new(
            redis::Client::open(url)?,
            database,
            key_prefix,
            telemetry::Pipeline::noop(),
            false,
            0,
            10,
        )
    }

    /// The prefix every key of this database is stored under, if it has one.
    /// In a service of a test session, what is done for a test is stored
    /// under the test's own instead, which this does not say.
    pub fn key_prefix(&self) -> Option<&str> {
        self.key_prefix.as_deref()
    }

    /// Runs `command`, returning Redis's reply as it came, but for the keys
    /// it names (see the module docs). A command that blocks its connection
    /// runs as [`Client::execute_blocking`] does.
    pub async fn execute(&self, command: &Command) -> OpResult<Value> {
        self.execute_inner(command, command.blocks()).await
    }

    /// Runs a command on its own connection, with no response timeout: for
    /// one that blocks. Cancelling the future drops the connection and its
    /// driver, so no blocked socket can return to the reusable pool.
    pub async fn execute_blocking(&self, command: &Command) -> OpResult<Value> {
        self.execute_inner(command, true).await
    }

    async fn execute_inner(&self, command: &Command, dedicated: bool) -> OpResult<Value> {
        refuse_invalid(
            std::slice::from_ref(command),
            Context::Database,
            self.read_only,
        )?;
        let prefix = self.key_prefix_now();
        let prefix = prefix.as_deref();
        let keys = command.keys(prefix);
        let cmd = command.build(prefix);
        traced(
            &self.tracer,
            self.capture_keys,
            &self.database,
            command.operation,
            &keys,
            async || {
                if dedicated {
                    // Redis's BLOCK duration (including an indefinite wait)
                    // must not be cut short by the client's response timeout.
                    let config = redis::AsyncConnectionConfig::new().set_response_timeout(None);
                    let client = self.client.clone();
                    let cmd = cmd.clone();
                    return self
                        .backend
                        .lifecycle
                        .run(async move {
                            let mut conn = client
                                .get_multiplexed_async_connection_with_config(&config)
                                .await?;
                            cmd.query_async::<Value>(&mut conn).await
                        })
                        .await
                        .map_err(|_| Error::Redis(super::lifecycle::closed()))?
                        .map_err(Error::Redis);
                }
                let mut conn = self.backend.conn().await?;
                Ok(cmd.query_async::<Value>(&mut *conn).await?)
            },
        )
        .await
        .map(|mut reply| {
            command.strip_reply_keys(&mut reply, prefix);
            reply
        })
    }

    /// Runs `commands` in one round trip, returning a reply for each. With
    /// `atomic`, as a transaction (`MULTI`/`EXEC`): all of them or none.
    pub async fn execute_all(&self, commands: &[Command], atomic: bool) -> OpResult<Vec<Value>> {
        self.execute_batch(commands, atomic, false).await
    }

    /// [`Client::execute_all`], where a command the server rejects fails
    /// alone: its reply is the error, as a [`Value::ServerError`], and the
    /// others' are theirs.
    pub async fn execute_each(&self, commands: &[Command], atomic: bool) -> OpResult<Vec<Value>> {
        self.execute_batch(commands, atomic, true).await
    }

    async fn execute_batch(
        &self,
        commands: &[Command],
        atomic: bool,
        each: bool,
    ) -> OpResult<Vec<Value>> {
        refuse_invalid(commands, Context::Batch, self.read_only)?;
        let prefix = self.key_prefix_now();
        let prefix = prefix.as_deref();
        let batch = Batch::new(commands, atomic, each, prefix);
        let mut replies = traced(
            &self.tracer,
            self.capture_keys,
            &self.database,
            batch.operation,
            &batch.keys,
            async || {
                let mut conn = self.backend.conn().await?;
                // Nothing is watched on a pooled connection, so nothing should
                // stop a transaction on one from running. Reported rather than
                // passed off as an empty reply if something did.
                batch.run(&mut conn).await?.ok_or_else(|| {
                    Error::Redis(
                        std::io::Error::other(
                            "the transaction was aborted, though it watched no keys",
                        )
                        .into(),
                    )
                })
            },
        )
        .await?;
        strip_batch_keys(commands, &mut replies, prefix);
        Ok(replies)
    }

    /// Takes a connection out of the pool, for what must run on one
    /// connection: watching keys, then a transaction that depends on them.
    pub async fn acquire(&self) -> OpResult<Connection> {
        let conn = self
            .backend
            .conn_owned()
            .await
            .map_err(|err| OpError::new("acquire", "", err))?;
        Ok(Connection {
            conn: Some(conn),
            tracer: self.tracer.clone(),
            capture_keys: self.capture_keys,
            database: self.database.clone(),
            // The connection's, from here on: taken for a test, it is the
            // test's.
            key_prefix: self.key_prefix_now().map(|prefix| prefix.into_owned()),
            watching: false,
            read_only: self.read_only,
        })
    }

    /// Subscribes to `channels` and to the channels matching `patterns`, on a
    /// connection of its own. Both are prefixed like keys, so a subscription
    /// only hears what was published through this database.
    pub async fn subscribe(
        &self,
        channels: &[Vec<u8>],
        patterns: &[Vec<u8>],
    ) -> OpResult<Subscription> {
        let prefix = self.key_prefix_now();
        let prefix = prefix.as_deref();
        let client = self.client.clone();
        let channels: Vec<_> = channels.iter().map(|c| prefixed(prefix, c)).collect();
        let patterns: Vec<_> = patterns.iter().map(|p| prefixed(prefix, p)).collect();
        let lifecycle = self.backend.lifecycle.clone();
        let open = async move {
            let (sink, messages) = client.get_async_pubsub().await?.split();
            // Pipeline commands on this one connection. Redis acknowledges each
            // name separately, but redis-rs resolves a multi-name subscribe on
            // its first reply. Keep one command per name to await every reply.
            const MAX_IN_FLIGHT: usize = 64;
            for (names, pattern) in [(channels, false), (patterns, true)] {
                for batch in names.chunks(MAX_IN_FLIGHT) {
                    futures::future::try_join_all(batch.iter().map(|name| {
                        let mut sink = sink.clone();
                        async move {
                            if pattern {
                                sink.psubscribe(name).await
                            } else {
                                sink.subscribe(name).await
                            }
                        }
                    }))
                    .await?;
                }
            }
            Ok::<_, redis::RedisError>(lifecycle.stream(Box::pin(messages), None))
        };
        let pubsub = self
            .backend
            .lifecycle
            .run(open)
            .await
            .map_err(|_| OpError::new("subscribe", "", Error::Redis(super::lifecycle::closed())))?
            .map_err(|err| OpError::new("subscribe", "", Error::Redis(err)))?;
        Ok(Subscription {
            messages: pubsub,
            prefix_len: prefix.map_or(0, str::len),
        })
    }

    /// The URL a client other than this one connects to the database with.
    ///
    /// It reaches the server directly: keys are not prefixed and calls are not
    /// traced, so what it writes is not what this client reads.
    pub fn connection_url(&self) -> String {
        connection_url(self.client.get_connection_info())
    }
}

/// A connection taken out of the pool, returned to it when dropped.
pub struct Connection {
    /// `None` only while it is being handed back.
    conn: Option<PooledConnection<'static, RedisConnectionManager>>,
    tracer: Tracer,
    capture_keys: bool,
    database: std::sync::Arc<str>,
    key_prefix: Option<String>,
    /// Whether keys are being watched, which the next user of the connection
    /// must not inherit.
    watching: bool,
    /// Whether it was taken by a client that only reads, so refuses every
    /// command that writes.
    read_only: bool,
}

impl Connection {
    fn conn(&mut self) -> &mut ManagedConnection {
        self.conn
            .as_mut()
            .expect("the connection is held until drop")
    }

    /// Runs `command` on this connection.
    pub async fn execute(&mut self, command: &Command) -> OpResult<Value> {
        refuse_invalid(
            std::slice::from_ref(command),
            Context::Connection,
            self.read_only,
        )?;
        let prefix = self.key_prefix.clone();
        let keys = command.keys(prefix.as_deref());
        let cmd = command.build(prefix.as_deref());
        let tracer = self.tracer.clone();
        let capture_keys = self.capture_keys;
        let database = self.database.clone();
        let conn = self.conn();
        let mut reply = traced(
            &tracer,
            capture_keys,
            &database,
            command.operation,
            &keys,
            async || Ok(cmd.query_async::<Value>(conn).await?),
        )
        .await?;
        command.strip_reply_keys(&mut reply, prefix.as_deref());
        Ok(reply)
    }

    /// Runs `commands` on this connection: see [`Client::execute_all`].
    ///
    /// `None` for a transaction that did not run because a watched key was
    /// changed. Either way nothing is watched afterwards.
    pub async fn execute_all(
        &mut self,
        commands: &[Command],
        atomic: bool,
    ) -> OpResult<Option<Vec<Value>>> {
        self.execute_batch(commands, atomic, false).await
    }

    /// [`Connection::execute_all`], where a command the server rejects fails
    /// alone: see [`Client::execute_each`].
    pub async fn execute_each(
        &mut self,
        commands: &[Command],
        atomic: bool,
    ) -> OpResult<Option<Vec<Value>>> {
        self.execute_batch(commands, atomic, true).await
    }

    async fn execute_batch(
        &mut self,
        commands: &[Command],
        atomic: bool,
        each: bool,
    ) -> OpResult<Option<Vec<Value>>> {
        // An empty transaction sends no `EXEC`, so what it watched must be
        // forgotten by hand, as `EXEC` would have.
        if atomic && commands.is_empty() {
            self.unwatch().await?;
            return Ok(Some(Vec::new()));
        }
        refuse_invalid(commands, Context::Batch, self.read_only)?;
        let prefix = self.key_prefix.clone();
        let batch = Batch::new(commands, atomic, each, prefix.as_deref());
        let tracer = self.tracer.clone();
        let capture_keys = self.capture_keys;
        let database = self.database.clone();
        let conn = self.conn();
        let res = traced(
            &tracer,
            capture_keys,
            &database,
            batch.operation,
            &batch.keys,
            async || batch.run(conn).await,
        )
        .await;
        // `EXEC` forgets what was watched, whether or not the transaction ran.
        // Only a reply says it was sent: after an error the keys may still be
        // watched, for dropping the connection to unwatch.
        if atomic && !commands.is_empty() && res.is_ok() {
            self.watching = false;
        }
        let mut res = res;
        if let Ok(Some(replies)) = &mut res {
            strip_batch_keys(commands, replies, prefix.as_deref());
        }
        res
    }

    /// Watches `keys`: a transaction then run on this connection does nothing
    /// if any of them has changed since.
    pub async fn watch(&mut self, keys: &[Vec<u8>]) -> OpResult<()> {
        let mut command = Command::new("watch", "WATCH", false);
        for key in keys {
            command = command.key(key.as_slice());
        }
        self.execute(&command).await?;
        self.watching = true;
        Ok(())
    }

    /// Stops watching every key.
    pub async fn unwatch(&mut self) -> OpResult<()> {
        self.execute(&Command::new("unwatch", "UNWATCH", false))
            .await?;
        self.watching = false;
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if !self.watching {
            return;
        }
        // The connection goes back to the pool, and whoever takes it next must
        // not find their transaction depending on keys they never watched.
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        // Without a runtime there is nothing to clean it up on; the pool gets
        // it back as it is, and a transaction it then aborts is reported (see
        // `Client::execute_all`).
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = redis::cmd("UNWATCH").query_async::<Value>(&mut *conn).await;
            });
        }
    }
}

/// A message received on a [`Subscription`].
#[derive(Debug, Clone)]
pub struct Message {
    /// The channel it was published to, without the database's prefix.
    pub channel: Vec<u8>,
    pub payload: Vec<u8>,
}

/// An open subscription, on a connection of its own. Dropping it closes the
/// connection, which unsubscribes.
pub struct Subscription {
    messages: Pin<Box<dyn Stream<Item = redis::Msg> + Send>>,
    prefix_len: usize,
}

impl Subscription {
    /// A subscription whose connection has closed, for a test.
    #[cfg(test)]
    pub(crate) fn closed() -> Self {
        Subscription {
            messages: Box::pin(futures::stream::empty()),
            prefix_len: 0,
        }
    }

    /// A subscription with `payloads` queued on `channel`, open after them,
    /// for a test.
    #[cfg(test)]
    pub(crate) fn queued(channel: &str, payloads: &[&str]) -> Self {
        let messages: Vec<redis::Msg> = payloads
            .iter()
            .map(|payload| {
                redis::Msg::from_owned_value(Value::Array(vec![
                    Value::BulkString(b"message".to_vec()),
                    Value::BulkString(channel.as_bytes().to_vec()),
                    Value::BulkString(payload.as_bytes().to_vec()),
                ]))
                .expect("a message")
            })
            .collect();
        Subscription {
            messages: Box::pin(futures::stream::iter(messages).chain(futures::stream::pending())),
            prefix_len: 0,
        }
    }

    /// The next message, or `None` once the connection has closed.
    pub async fn next(&mut self) -> Option<Message> {
        let msg = self.messages.next().await?;
        let channel = msg.get_channel_name().as_bytes();
        Some(Message {
            channel: channel.get(self.prefix_len..).unwrap_or_default().to_vec(),
            payload: msg.get_payload_bytes().to_vec(),
        })
    }
}

/// Spells `info` as the URL redis-rs, and clients like it, parse back into it.
fn connection_url(info: &redis::ConnectionInfo) -> String {
    use redis::ConnectionAddr;
    use urlencoding::encode;

    let settings = info.redis_settings();
    // A name or password may hold what a URL gives meaning to (`/`, `@`, `#`).
    let auth = match (settings.username(), settings.password()) {
        (Some(user), Some(password)) => format!("{}:{}@", encode(user), encode(password)),
        (None, Some(password)) => format!(":{}@", encode(password)),
        (Some(user), None) => format!("{}@", encode(user)),
        (None, None) => String::new(),
    };
    match info.addr() {
        ConnectionAddr::Tcp(host, port) => {
            format!("redis://{auth}{host}:{port}/{}", settings.db())
        }
        ConnectionAddr::TcpTls { host, port, .. } => {
            format!("rediss://{auth}{host}:{port}/{}", settings.db())
        }
        ConnectionAddr::Unix(path) => {
            // A socket's URL has no authority to name a user in.
            let mut url = format!("redis+unix://{}?db={}", path.display(), settings.db());
            if let Some(user) = settings.username() {
                url.push_str(&format!("&user={}", encode(user)));
            }
            if let Some(password) = settings.password() {
                url.push_str(&format!("&pass={}", encode(password)));
            }
            url
        }
        // The address kinds are not exhaustive; one this does not know how
        // to spell is described rather than guessed at.
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::miniredis::MiniredisServer;
    use redis::IntoConnectionInfo;

    #[tokio::test]
    async fn subscriptions_are_ready_across_batches_and_keep_the_database_prefix() {
        let server = MiniredisServer::start().await.unwrap();
        let url = format!("redis://{}", server.addr());
        let client = Client::connect("test", &url, Some("db/".into())).unwrap();
        let channels: Vec<_> = (0..130).map(|i| format!("ch{i}").into_bytes()).collect();
        let patterns = [b"a:*".to_vec(), b"b:*".to_vec()];
        let mut sub = client.subscribe(&channels, &patterns).await.unwrap();

        for name in ["ch0", "ch64", "ch129", "a:1", "b:2"] {
            let publish = Command::new("publish", "PUBLISH", true)
                .key(name)
                .arg("hello");
            assert_eq!(client.execute(&publish).await.unwrap(), Value::Int(1));
            let msg = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(msg.channel, name.as_bytes());
            assert_eq!(msg.payload, b"hello");
        }
        drop(sub);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_failed_transaction_leaves_its_watch_for_drop_to_clear() {
        let server = MiniredisServer::start().await.unwrap();
        let client = Client::connect("test", &format!("redis://{}", server.addr()), None).unwrap();
        let mut conn = client.acquire().await.unwrap();

        conn.watch(&[b"k".to_vec()]).await.unwrap();
        // The server refuses to queue the command, so the batch fails.
        let refused = [Command::new("bogus", "NOSUCHCOMMAND", true)];
        assert!(conn.execute_all(&refused, true).await.is_err());
        assert!(conn.watching);

        let set = [Command::new("set", "SET", true).key("k").arg("v")];
        assert!(conn.execute_all(&set, true).await.unwrap().is_some());
        assert!(!conn.watching);
        server.shutdown().await;
    }

    fn refusal(res: OpResult<Value>) -> String {
        match res {
            Err(OpError {
                source: Error::Refused(why),
                ..
            }) => why,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_raw_command_is_checked_against_the_command_table() {
        let server = MiniredisServer::start().await.unwrap();
        let url = format!("redis://{}", server.addr());
        let client = Client::connect("test", &url, Some("db/".into())).unwrap();

        // Sent, under the prefix, and traced as its name.
        let set = Command::raw("set").key("k").arg("v");
        assert_eq!(set.operation(), "set");
        assert_eq!(client.execute(&set).await.unwrap(), Value::Okay);
        let unprefixed = Client::connect("test", &url, None).unwrap();
        let get = Command::raw("GET").key("db/k");
        assert_eq!(
            unprefixed.execute(&get).await.unwrap(),
            Value::BulkString(b"v".to_vec())
        );

        let why = refusal(client.execute(&Command::raw("FLUSHALL")).await);
        assert!(
            why.starts_with("FLUSHALL can't be sent as a command: it reaches beyond"),
            "{why}"
        );
        let why = refusal(client.execute(&Command::raw("multi")).await);
        assert!(why.contains("transaction"), "{why}");
        let sort = Command::raw("SORT").key("k").arg("BY").arg("w_*");
        assert!(refusal(client.execute(&sort).await).contains("BY and GET"));
        // SORT without a pattern is sent; miniredis then has no SORT to run.
        let sort = Command::raw("SORT").key("nothing");
        let err = client.execute(&sort).await.unwrap_err();
        assert!(matches!(err.source, Error::Redis(_)), "{err:?}");

        // A key it doesn't mark.
        let why = refusal(
            client
                .execute(&Command::raw("PFMERGE").key("d").key("a").arg("b"))
                .await,
        );
        assert_eq!(
            why,
            "argument 3 of PFMERGE is a key: mark it as one, so that it gets the database's prefix"
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_read_only_handle_sends_only_what_redis_says_does_not_write() {
        let server = MiniredisServer::start().await.unwrap();
        let client = Client::connect("test", &format!("redis://{}", server.addr()), None).unwrap();

        let get = Command::raw("GET").key("k").read_only();
        assert!(!get.is_write());
        assert_eq!(client.execute(&get).await.unwrap(), Value::Nil);
        let object = Command::raw("OBJECT").arg("FREQ").key("k").read_only();
        assert!(!object.is_write());

        let set = Command::raw("SET").key("k").arg("v").read_only();
        assert!(set.is_write());
        assert_eq!(
            refusal(client.execute(&set).await),
            "SET writes, and the handle can only read"
        );
        // A module's command could write, for all Encore knows.
        let module = Command::raw("JSON.GET").key("doc").read_only();
        assert!(refusal(client.execute(&module).await).contains("isn't a command Encore knows"));
        // On a handle that writes it is sent, and the server says what it is.
        let module = Command::raw("JSON.GET").key("doc");
        let err = client.execute(&module).await.unwrap_err();
        assert!(matches!(err.source, Error::Redis(_)), "{err:?}");
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_blocking_command_has_a_connection_of_its_own_and_its_keys_unprefixed() {
        let server = MiniredisServer::start().await.unwrap();
        let client = Client::connect(
            "test",
            &format!("redis://{}", server.addr()),
            Some("db/".into()),
        )
        .unwrap();

        // Nothing to pop: nil, once the timeout passes.
        let blpop = Command::new("blpop", "BLPOP", true).key("q").arg("0.05");
        assert!(blpop.blocks());
        assert_eq!(client.execute(&blpop).await.unwrap(), Value::Nil);

        let push = Command::new("rpush", "RPUSH", true).key("q").arg("job");
        client.execute(&push).await.unwrap();
        assert_eq!(
            client.execute(&blpop).await.unwrap(),
            Value::Array(vec![
                Value::BulkString(b"q".to_vec()),
                Value::BulkString(b"job".to_vec()),
            ])
        );

        // Waiting doesn't hold up the others: a pop blocked for long, then the
        // push that ends it.
        let wait = Command::raw("BLPOP").key("later").arg("5");
        let waiting = {
            let client = client.clone();
            tokio::spawn(async move { client.execute(&wait).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let push = Command::new("rpush", "RPUSH", true).key("later").arg("x");
        client.execute(&push).await.unwrap();
        let popped = waiting.await.unwrap().unwrap();
        assert_eq!(
            popped,
            Value::Array(vec![
                Value::BulkString(b"later".to_vec()),
                Value::BulkString(b"x".to_vec()),
            ])
        );

        // Not where it would hold up a connection.
        let why = refusal(
            client
                .execute_each(std::slice::from_ref(&blpop), false)
                .await
                .map(Value::Array),
        );
        assert!(why.contains("can't be queued"), "{why}");
        let mut conn = client.acquire().await.unwrap();
        assert!(refusal(conn.execute(&blpop).await).contains("not on a connection"));
        // XREAD blocks only when told to.
        let xread = Command::new("xread", "XREAD", false)
            .arg("STREAMS")
            .key("s")
            .arg("0");
        assert!(!xread.blocks());
        assert!(conn.execute(&xread).await.is_ok());
        drop(conn);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_stream_reads_keys_are_unprefixed() {
        let server = MiniredisServer::start().await.unwrap();
        let client = Client::connect(
            "test",
            &format!("redis://{}", server.addr()),
            Some("db/".into()),
        )
        .unwrap();
        let add = Command::new("xadd", "XADD", true)
            .key("s")
            .arg("*")
            .arg("f")
            .arg("v");
        client.execute(&add).await.unwrap();

        let xread = Command::new("xread", "XREAD", false)
            .arg("STREAMS")
            .key("s")
            .arg("0");
        let name = |reply: &Value| match reply {
            Value::Array(streams) => match &streams[0] {
                Value::Array(parts) => parts[0].clone(),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        let reply = client.execute(&xread).await.unwrap();
        assert_eq!(name(&reply), Value::BulkString(b"s".to_vec()));
        // In a batch too, by each command.
        let replies = client
            .execute_each(&[add.clone(), xread.clone()], false)
            .await
            .unwrap();
        assert_eq!(name(&replies[1]), Value::BulkString(b"s".to_vec()));
        // A reply that doesn't name keys is left alone.
        let echo = Command::raw("ECHO").arg("db/x");
        assert_eq!(
            client.execute(&echo).await.unwrap(),
            Value::BulkString(b"db/x".to_vec())
        );
        server.shutdown().await;
    }

    #[test]
    fn a_patterns_prefix_has_its_glob_characters_escaped() {
        assert_eq!(
            escaped_prefix(Some("db[1]*?\\/"), b"user:*"),
            b"db\\[1\\]\\*\\?\\\\/user:*".to_vec()
        );
        assert_eq!(escaped_prefix(None, b"*"), b"*".to_vec());
        // Not a key: neither prefixed as one, nor traced.
        let scan = Command::new("scan", "SCAN", false)
            .arg("0")
            .arg("MATCH")
            .pattern("*");
        assert!(scan.keys(Some("p/")).is_empty());
    }

    #[test]
    fn a_stream_read_needs_an_id_for_each_stream() {
        let xread = |keys: &[&str], ids: &[&str]| {
            let mut cmd = Command::new("xread", "XREAD", false).arg("STREAMS");
            for key in keys {
                cmd = cmd.key(*key);
            }
            for id in ids {
                cmd = cmd.arg(*id);
            }
            cmd.invalid()
        };
        assert_eq!(xread(&["a", "b"], &["0", "0"]), None);
        // Redis would take the first id as the second stream's key, unprefixed.
        assert!(xread(&["a"], &["other", "0"]).is_some());
        assert!(xread(&["a", "b"], &["0"]).is_some());
        assert!(xread(&[], &[]).is_some());

        let group = Command::new("xread_group", "XREADGROUP", true)
            .arg("GROUP")
            .arg("g")
            .arg("c")
            .arg("COUNT")
            .arg("1")
            .arg("STREAMS")
            .key("a")
            .arg(">")
            .arg("0");
        assert!(group.invalid().is_some());
        assert!(
            Command::new("get", "GET", false)
                .key("a")
                .invalid()
                .is_none()
        );
    }

    #[test]
    fn marked_keys_are_checked_against_the_command_table() {
        let pfmerge = Command::new("pfmerge", "pfmerge", true)
            .key("dest")
            .key("a")
            .arg("b");
        let err = pfmerge.check_keys().unwrap_err();
        assert_eq!(
            err.mismatch,
            encore_redis_commands::KeyMismatch::Unmarked(2)
        );
        assert_eq!(
            err.to_string(),
            "argument 3 of PFMERGE is a key: mark it as one, so that it gets the database's prefix"
        );

        let hset = Command::new("hset", "HSET", true)
            .key("h")
            .key("f")
            .arg("v");
        assert_eq!(
            hset.check_keys().unwrap_err().to_string(),
            "argument 2 of HSET is not a key: pass it as a plain argument"
        );

        let object = Command::new("object", "OBJECT", false)
            .arg("FREQ")
            .key("hot");
        assert_eq!(object.check_keys(), Ok(()));
        let xread = Command::new("xread", "XREAD", false)
            .arg("COUNT")
            .arg("1")
            .arg("STREAMS")
            .key("a")
            .key("b")
            .arg("0")
            .arg("0");
        assert_eq!(xread.check_keys(), Ok(()));
        // A module's command is sent with its keys as marked.
        let module = Command::new("json_set", "JSON.SET", true)
            .key("doc")
            .arg("$")
            .arg("{}");
        assert_eq!(module.check_keys(), Ok(()));
    }

    #[test]
    fn a_connection_url_parses_back_to_the_same_credentials() {
        let settings = redis::RedisConnectionInfo::default()
            .set_db(3)
            .set_username("svc/a@b")
            .set_password("p@ss/w#rd?x=1&y:z%20");
        for addr in [
            redis::ConnectionAddr::Tcp("127.0.0.1".to_string(), 6379),
            redis::ConnectionAddr::Unix("/tmp/redis.sock".into()),
        ] {
            let info = addr
                .clone()
                .into_connection_info()
                .unwrap()
                .set_redis_settings(settings.clone());
            let url = connection_url(&info);
            let parsed = url.as_str().into_connection_info().unwrap();
            assert_eq!(parsed.addr(), &addr, "{url}");
            let parsed = parsed.redis_settings();
            assert_eq!(parsed.db(), 3, "{url}");
            assert_eq!(parsed.username(), Some("svc/a@b"), "{url}");
            assert_eq!(parsed.password(), Some("p@ss/w#rd?x=1&y:z%20"), "{url}");
        }
    }
}
