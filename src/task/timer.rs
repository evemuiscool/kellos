//! Tick counter helpers (the 100 Hz tick: see timer.rs).
use crate::interrupts::{TICKS, TICKS_PER_SEC_X10000};
use core::sync::atomic::Ordering;

pub fn ticks() -> u64 { TICKS.load(Ordering::Relaxed) }

pub fn ms_to_ticks(ms: u64) -> u64 { (ms * TICKS_PER_SEC_X10000).div_ceil(10_000_000) }

pub fn uptime_ms() -> u64 { ticks() * 10_000_000 / TICKS_PER_SEC_X10000 }
