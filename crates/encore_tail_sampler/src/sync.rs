//! Locking that outlives a panicked holder.

use std::sync::{Mutex, MutexGuard};

/// `mutex` locked, poisoned or not.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
