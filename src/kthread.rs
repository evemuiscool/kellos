//! Kernel threads (see `spawn`).
use core::sync::atomic::AtomicBool;

/// Shared between a kernel thread and whoever may stop it.
pub struct KthreadInfo {
    pub should_stop: AtomicBool,
}

pub(crate) fn init() {}
