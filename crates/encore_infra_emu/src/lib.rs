//! Local emulators for Encore's infrastructure resources, for use during
//! `encore run`.
//!
//! This provides [`gcs`], a Rust (tokio, async) port of the Go
//! `pkg/emulators/storage/gcsemu` Google Cloud Storage emulator, [`nsq`], a
//! local Pub/Sub broker speaking the NSQ (`nsqd`) TCP protocol, which keeps its
//! messages, and [`redis`], a local Redis server for cache clusters. Future infra
//! emulators can live alongside them as sibling modules.

pub mod gcs;
pub mod nsq;
pub mod redis;
