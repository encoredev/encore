use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use super::PushRequestHandler;

/// The handlers of the push subscriptions this process has set up, by the
/// subscription's rid: what the push server delivers through.
#[derive(Debug, Clone, Default)]
pub(crate) struct PushHandlerRegistry {
    handlers: Arc<RwLock<HashMap<String, Arc<dyn PushRequestHandler>>>>,
}

impl PushHandlerRegistry {
    pub(super) fn register(&self, subscription_id: String, handler: Arc<dyn PushRequestHandler>) {
        self.handlers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(subscription_id, handler);
    }

    /// The handler of the push subscription `rid`, once set up.
    #[cfg_attr(not(all(feature = "gcp", unix)), allow(dead_code))]
    pub(super) fn get(&self, rid: &str) -> Option<Arc<dyn PushRequestHandler>> {
        self.handlers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(rid)
            .cloned()
    }
}
