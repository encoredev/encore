mod client;
mod command;
mod error;
mod manager;
#[cfg(test)]
mod miniredis;
mod noop;
pub mod wire;

pub use bb8_redis::redis;
pub use client::{Access, Client};
pub use command::{Command, Connection, KeyCheckError, Message, Subscription};
pub use error::{Error, OpError, OpResult, Result};
pub use manager::{Cluster, ClusterImpl, Manager, ManagerConfig};

mod lifecycle;
