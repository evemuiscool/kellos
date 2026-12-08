//! Keyboard input and tick helpers.
//!
//! (This used to hold a cooperative async executor for kernel tasks. Kernel threads,
//! workqueues and timers replaced it: see kthread.rs, workqueue.rs, timer.rs.)
pub mod keyboard;
pub mod timer;
