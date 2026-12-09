//! Redis databases: any command, encoded with its keys marked, run on the
//! database's client, which applies its key prefix to them.
//!
//! Commands and replies cross as `encore_sdk_core::cache::wire` encodes them,
//! which the SDK's `storage/redis/wire.ts` speaks. A command the server rejects
//! replies with the error it is, so that the SDK can tell it from a failure to
//! reach the server, which rejects the promise. A command the runtime refuses
//! to send (see `cache::Command::raw`) rejects with `InvalidArg`.

use std::sync::{Arc, OnceLock};

use encore_sdk_core::cache::{self, Client, wire};
use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;
use napi::bindgen_prelude::Buffer;
use napi::{Error, Status};
use napi_derive::napi;

use crate::telemetry::parent_context;

/// A Redis database, its client opened on first use.
#[napi]
pub struct RedisDatabase {
    /// `None` for a database whose client is open already.
    inner: Option<Arc<dyn cache::Cluster>>,
    client: OnceLock<Result<Arc<Client>, String>>,
}

impl RedisDatabase {
    pub fn new(inner: Arc<dyn cache::Cluster>) -> Self {
        Self {
            inner: Some(inner),
            client: OnceLock::new(),
        }
    }

    /// A database whose client is open already: a test's instance of it.
    pub(crate) fn with_client(client: Arc<Client>) -> Self {
        Self {
            inner: None,
            client: OnceLock::from(Ok(client)),
        }
    }

    fn client(&self) -> napi::Result<Arc<Client>> {
        self.client
            .get_or_init(|| match &self.inner {
                Some(inner) => inner
                    .client()
                    .map(Arc::new)
                    .map_err(|err| format!("failed to open Redis database: {err:#}")),
                // Made with its client, so never here.
                None => Err("the Redis database has no client".to_string()),
            })
            .clone()
            .map_err(|msg| Error::new(Status::GenericFailure, msg))
    }
}

#[napi]
impl RedisDatabase {
    /// The prefix every key of the database is stored under, if it has one.
    #[napi]
    pub fn key_prefix(&self) -> napi::Result<Option<String>> {
        Ok(self.client()?.key_prefix().map(str::to_owned))
    }

    /// The database for a handle that only reads: from the primary if
    /// `primary`, and otherwise from a read replica where the database has a
    /// read-only pool on one. Its commands that write are refused before they
    /// are sent. See [`cache::Client::with_access`].
    #[napi]
    pub fn reader(&self, primary: bool) -> napi::Result<RedisDatabase> {
        let access = match primary {
            true => cache::Access::ReadPrimary,
            false => cache::Access::Read,
        };
        let client = self.client()?.with_access(access).map_err(|err| {
            Error::new(
                Status::GenericFailure,
                format!("failed to open Redis database: {err:#}"),
            )
        })?;
        Ok(Self::with_client(Arc::new(client)))
    }

    /// The URL a client other than this one connects to the database with,
    /// past its key prefix.
    #[napi]
    pub fn connection_url(&self) -> napi::Result<String> {
        Ok(self.client()?.connection_url())
    }

    /// Runs an encoded command, resolving to its encoded reply.
    #[napi]
    pub async fn execute(&self, cmd: Buffer, source: Option<Buffer>) -> napi::Result<Buffer> {
        let command = decode(&cmd, wire::decode_command)?;
        let client = self.client()?;
        let res = client
            .execute(&command)
            .with_context(parent_context(source))
            .await;
        reply(res)
    }

    /// Runs an encoded batch in one round trip, as a transaction if `atomic`,
    /// resolving to the replies as one encoded array. A command the server
    /// rejects fails alone: its reply is the error.
    #[napi]
    pub async fn execute_each(
        &self,
        batch: Buffer,
        atomic: bool,
        source: Option<Buffer>,
    ) -> napi::Result<Buffer> {
        let commands = decode(&batch, wire::decode_batch)?;
        let client = self.client()?;
        let res = client
            .execute_each(&commands, atomic)
            .with_context(parent_context(source))
            .await;
        reply(res.map(cache::redis::Value::Array))
    }

    /// Takes a connection out of the pool.
    #[napi]
    pub async fn acquire(&self, source: Option<Buffer>) -> napi::Result<RedisConnection> {
        let client = self.client()?;
        let conn = client
            .acquire()
            .with_context(parent_context(source))
            .await
            .map_err(to_error)?;
        Ok(RedisConnection {
            conn: tokio::sync::Mutex::new(Some(conn)),
        })
    }

    /// Subscribes to the encoded lists of `channels` and `patterns`, on a
    /// connection of its own.
    #[napi]
    pub async fn subscribe(
        &self,
        channels: Buffer,
        patterns: Buffer,
        source: Option<Buffer>,
    ) -> napi::Result<RedisSubscription> {
        let channels = decode(&channels, wire::decode_list)?;
        let patterns = decode(&patterns, wire::decode_list)?;
        let client = self.client()?;
        let sub = client
            .subscribe(&channels, &patterns)
            .with_context(parent_context(source))
            .await
            .map_err(to_error)?;
        Ok(RedisSubscription {
            sub: tokio::sync::Mutex::new(Some(sub)),
            closed: tokio::sync::watch::Sender::new(false),
        })
    }
}

/// A connection taken out of a database's pool, until it is released. Its
/// commands run one at a time.
#[napi]
pub struct RedisConnection {
    /// `None` once released.
    conn: tokio::sync::Mutex<Option<cache::Connection>>,
}

#[napi]
impl RedisConnection {
    /// [`RedisDatabase::execute`], on this connection.
    #[napi]
    pub async fn execute(&self, cmd: Buffer, source: Option<Buffer>) -> napi::Result<Buffer> {
        let command = decode(&cmd, wire::decode_command)?;
        let mut conn = self.conn.lock().await;
        let res = held(&mut conn)?
            .execute(&command)
            .with_context(parent_context(source))
            .await;
        reply(res)
    }

    /// [`RedisDatabase::execute_each`], on this connection. `null` for a
    /// transaction that did not run because a watched key changed.
    #[napi]
    pub async fn execute_each(
        &self,
        batch: Buffer,
        atomic: bool,
        source: Option<Buffer>,
    ) -> napi::Result<Option<Buffer>> {
        let commands = decode(&batch, wire::decode_batch)?;
        let mut conn = self.conn.lock().await;
        let res = held(&mut conn)?
            .execute_each(&commands, atomic)
            .with_context(parent_context(source))
            .await;
        match res {
            Ok(None) => Ok(None),
            Ok(Some(replies)) => reply(Ok(cache::redis::Value::Array(replies))).map(Some),
            Err(err) => reply(Err(err)).map(Some),
        }
    }

    /// Watches the encoded list of `keys`.
    #[napi]
    pub async fn watch(&self, keys: Buffer, source: Option<Buffer>) -> napi::Result<()> {
        let keys = decode(&keys, wire::decode_list)?;
        let mut conn = self.conn.lock().await;
        held(&mut conn)?
            .watch(&keys)
            .with_context(parent_context(source))
            .await
            .map_err(to_error)
    }

    /// Stops watching every key.
    #[napi]
    pub async fn unwatch(&self, source: Option<Buffer>) -> napi::Result<()> {
        let mut conn = self.conn.lock().await;
        held(&mut conn)?
            .unwatch()
            .with_context(parent_context(source))
            .await
            .map_err(to_error)
    }

    /// Returns the connection to its pool. Keys it still watches are unwatched
    /// first, which is why it is dropped here, on the runtime, rather than
    /// whenever JavaScript collects it.
    #[napi]
    pub async fn release(&self) {
        self.conn.lock().await.take();
    }
}

/// An open subscription, on a connection of its own.
#[napi]
pub struct RedisSubscription {
    /// `None` once closed.
    sub: tokio::sync::Mutex<Option<cache::Subscription>>,
    /// Set by [`RedisSubscription::close`], which a waiting
    /// [`RedisSubscription::next`] returns on.
    closed: tokio::sync::watch::Sender<bool>,
}

/// A message published to a channel.
#[napi(object)]
pub struct RedisMessage {
    /// The channel, without the database's prefix.
    pub channel: Buffer,
    pub payload: Buffer,
}

#[napi]
impl RedisSubscription {
    /// The next message, or `null` once the subscription is closed.
    #[napi]
    pub async fn next(&self) -> Option<RedisMessage> {
        let mut closed = self.closed.subscribe();
        if *closed.borrow() {
            return None;
        }
        let mut sub = self.sub.lock().await;
        let sub = sub.as_mut()?;
        let message = tokio::select! {
            message = sub.next() => message,
            _ = closed.wait_for(|closed| *closed) => None,
        }?;
        Some(RedisMessage {
            channel: message.channel.into(),
            payload: message.payload.into(),
        })
    }

    /// Closes the subscription and its connection, which unsubscribes: a
    /// waiting `next`, and any later one, returns `null`.
    #[napi]
    pub async fn close(&self) {
        self.closed.send_replace(true);
        // Once a waiting `next` has let go of it.
        self.sub.lock().await.take();
    }
}

fn held(conn: &mut Option<cache::Connection>) -> napi::Result<&mut cache::Connection> {
    conn.as_mut().ok_or_else(|| {
        Error::new(
            Status::GenericFailure,
            "connection has already been released to its pool",
        )
    })
}

fn decode<T>(data: &[u8], f: fn(&[u8]) -> Option<T>) -> napi::Result<T> {
    f(data).ok_or_else(|| Error::new(Status::InvalidArg, "malformed Redis command encoding"))
}

/// A command's encoded reply: what the server replied, or the error it
/// rejected the command with.
fn reply(res: cache::OpResult<cache::redis::Value>) -> napi::Result<Buffer> {
    let mut out = Vec::new();
    match res {
        Ok(value) => wire::encode_reply(&mut out, value)
            .map_err(|err| Error::new(Status::GenericFailure, err.to_string()))?,
        Err(err) => {
            // Refused before it was sent: the SDK reports it as a TypeError.
            if let cache::Error::Refused(why) = &err.source {
                return Err(Error::new(Status::InvalidArg, why.clone()));
            }
            let rejected = match &err.source {
                cache::Error::Redis(redis) => wire::server_message(redis),
                _ => None,
            };
            match rejected {
                Some(message) => wire::encode_error(&mut out, &message),
                None => return Err(to_error(err)),
            }
        }
    }
    Ok(out.into())
}

fn to_error(err: cache::OpError) -> Error {
    Error::new(Status::GenericFailure, format!("{err}"))
}
