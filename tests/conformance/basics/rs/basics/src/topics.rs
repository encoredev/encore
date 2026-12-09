//! The topic `basics` publishes to and subscribes to, and its message,
//! declared in a module of their own rather than in `main.rs`: Encore finds
//! a resource in any module of the crate, and resolves a reference to it
//! from another, through the crate's module tree.

use serde::{Deserialize, Serialize};

use encore::pubsub::Topic;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
}

pub static EVENTS: Topic<Event> = Topic::new("events");
