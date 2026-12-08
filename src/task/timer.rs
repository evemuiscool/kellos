//! Async sleep driven by the PIT timer interrupt.
//!
//! Sleepers park their waker in one of a fixed number of slots; every tick the
//! interrupt handler wakes all occupied slots, and each sleeper checks its deadline.
//! Fixed slots mean the interrupt handler never allocates or takes a lock.
use crate::interrupts::{TICKS, TICKS_PER_SEC_X10000};
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll};
use futures_util::task::AtomicWaker;

const SLOTS: usize = 32;

static WAKERS: [AtomicWaker; SLOTS] = [const { AtomicWaker::new() }; SLOTS];
static IN_USE: [AtomicBool; SLOTS] = [const { AtomicBool::new(false) }; SLOTS];

pub(crate) fn on_tick() {
    for (i, w) in WAKERS.iter().enumerate() {
        if IN_USE[i].load(Ordering::Acquire) { w.wake(); }
    }
}

pub fn ticks() -> u64 { TICKS.load(Ordering::Relaxed) }

pub fn ms_to_ticks(ms: u64) -> u64 { (ms * TICKS_PER_SEC_X10000).div_ceil(10_000_000) }

pub fn uptime_ms() -> u64 { ticks() * 10_000_000 / TICKS_PER_SEC_X10000 }

pub struct Sleep { deadline: u64, slot: Option<usize> }

/// Sleep for at least `ms` milliseconds (resolution ≈ 55 ms, one PIT tick).
pub fn sleep_ms(ms: u64) -> Sleep { Sleep { deadline: ticks() + ms_to_ticks(ms), slot: None } }

impl Future for Sleep {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<()> {
        if ticks() >= self.deadline { return Poll::Ready(()); }
        let slot = match self.slot {
            Some(s) => s,
            None => {
                let s = (0..SLOTS)
                    .find(|&i| IN_USE[i].compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed).is_ok())
                    .expect("too many concurrent sleepers");
                self.slot = Some(s);
                s
            }
        };
        WAKERS[slot].register(cx.waker());
        if ticks() >= self.deadline { Poll::Ready(()) } else { Poll::Pending }
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some(s) = self.slot {
            WAKERS[s].take();
            IN_USE[s].store(false, Ordering::Release);
        }
    }
}
