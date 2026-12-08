//! Tick counter helpers, and an async sleep for executor tasks built on kernel timers.
use crate::interrupts::{TICKS, TICKS_PER_SEC_X10000};
use alloc::sync::Arc;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::Ordering;
use core::task::{Context, Poll};
use futures_util::task::AtomicWaker;

pub fn ticks() -> u64 { TICKS.load(Ordering::Relaxed) }

pub fn ms_to_ticks(ms: u64) -> u64 { (ms * TICKS_PER_SEC_X10000).div_ceil(10_000_000) }

pub fn uptime_ms() -> u64 { ticks() * 10_000_000 / TICKS_PER_SEC_X10000 }

pub struct Sleep { deadline: u64, timer: Option<(crate::timer::Timer, Arc<AtomicWaker>)> }

/// Sleep for at least `ms` milliseconds.
pub fn sleep_ms(ms: u64) -> Sleep { Sleep { deadline: crate::time::monotonic_ns() + ms * 1_000_000, timer: None } }

impl Future for Sleep {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<()> {
        if crate::time::monotonic_ns() >= self.deadline { return Poll::Ready(()); }
        if self.timer.is_none() {
            let w = Arc::new(AtomicWaker::new());
            let w2 = w.clone();
            let t = crate::timer::Timer::new("sleep_ms", move || w2.wake());
            w.register(cx.waker());
            t.mod_timer(self.deadline);
            self.timer = Some((t, w));
        } else {
            self.timer.as_ref().unwrap().1.register(cx.waker());
        }
        if crate::time::monotonic_ns() >= self.deadline { Poll::Ready(()) } else { Poll::Pending }
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let Some((t, _)) = self.timer.take() { t.del_timer(); }
    }
}
