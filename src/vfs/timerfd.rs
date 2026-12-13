//! timerfd: a timer behind a file descriptor (Linux's fs/timerfd.c).
//!
//! `timerfd_settime` arms it (relative, or absolute with TFD_TIMER_ABSTIME, on
//! CLOCK_MONOTONIC/BOOTTIME or CLOCK_REALTIME), optionally periodic. Each expiry adds to
//! a count; read(8 bytes) returns the count and zeroes it, sleeping while it is 0; poll
//! is readable while it is non-zero. GLib's and Firefox's event loops use these.
//!
//! One kernel timer per timerfd, armed for the next expiry (monotonic ns). Like Linux
//! (timerfd_tmrproc returns HRTIMER_NORESTART), the callback never re-arms a periodic
//! timer: read and gettime count the periods missed since and arm it again. Re-arming
//! from the softirq let a 1 ns interval refire forever and starve the CPU.
use super::eventfd::new_anon_file;
use super::file::{File, FileOps, PollState, PollWait};
use super::{FileRef, Result, O_NONBLOCK, O_RDWR};
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use crate::time::{monotonic_ns, realtime_ns};
use crate::timer::Timer;
use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

pub const TFD_TIMER_ABSTIME: u32 = 1;
pub const TFD_TIMER_CANCEL_ON_SET: u32 = 2;

pub const CLOCK_REALTIME: u32 = 0;
pub const CLOCK_MONOTONIC: u32 = 1;
pub const CLOCK_BOOTTIME: u32 = 7;
pub const CLOCK_REALTIME_ALARM: u32 = 8;
pub const CLOCK_BOOTTIME_ALARM: u32 = 9;

#[derive(Default)]
struct St {
    /// Expiries not yet read.
    ticks: u64,
    /// Next expiry, monotonic ns (0: disarmed).
    next: u64,
    /// Period in ns (0: one-shot).
    interval: u64,
    /// A periodic timer expired and its kernel timer is not armed: read/gettime catch up.
    expired: bool,
}

impl St {
    /// A periodic timer that expired: count every period due by `now` and move `next` past
    /// it. Returns whether the kernel timer must be armed again (for `next`).
    fn forward(&mut self, now: u64) -> bool {
        if !self.expired { return false; }
        self.expired = false;
        if now >= self.next {
            let n = 1 + (now - self.next) / self.interval;
            self.ticks = self.ticks.saturating_add(n);
            self.next = self.next.saturating_add(n.saturating_mul(self.interval));
        }
        true
    }
}

pub struct TimerFd {
    st: SpinLockNoIrq<St>,
    wq: Arc<WaitQueue>,
    timer: spin::Once<Timer>,
    realtime: bool,
}

impl Drop for TimerFd {
    fn drop(&mut self) { if let Some(t) = self.timer.get() { t.del_timer(); } }
}

/// The timer callback (softirq): count the expiry. A periodic timer is left unarmed
/// (`expired`) until read or gettime forwards it.
fn fire(w: &Weak<TimerFd>) {
    let Some(t) = w.upgrade() else { return };
    let now = monotonic_ns();
    let rearm = {
        let mut s = t.st.lock();
        if s.next == 0 || s.expired { None }
        else if now < s.next { Some(s.next) } // early (settime raced us): wait on
        else if s.interval > 0 {
            // Count this period and any missed, then stay unarmed until read/gettime.
            s.expired = true;
            s.forward(now);
            s.expired = true;
            None
        } else {
            s.ticks = s.ticks.saturating_add(1);
            s.next = 0;
            None
        }
    };
    if let Some(at) = rearm { t.timer.get().unwrap().mod_timer(at); }
    t.wq.wake_all();
}

struct TimerFdFile;

pub fn tfd(f: &File) -> Result<Arc<TimerFd>> {
    let p = f.private.lock();
    p.as_ref().and_then(|b| b.downcast_ref::<Arc<TimerFd>>()).cloned().ok_or(EINVAL)
}

impl TimerFd {
    /// Arm the kernel timer again after St::forward said so (with the lock dropped, like
    /// fire: the timer base lock is never taken under ours).
    fn rearm(&self, at: Option<u64>) {
        if let Some(at) = at { self.timer.get().unwrap().mod_timer(at); }
    }

    fn take(&self) -> Option<u64> {
        let (got, at) = {
            let mut s = self.st.lock();
            if s.ticks == 0 { return None; }
            let at = s.forward(monotonic_ns()).then_some(s.next);
            (core::mem::take(&mut s.ticks), at)
        };
        self.rearm(at);
        Some(got)
    }

    /// Arm (value_ns != 0) or disarm. `value_ns` is relative, or with `abs` a time on this
    /// timer's clock. Returns the old (time left, interval) in ns.
    pub fn settime(&self, abs: bool, value_ns: u64, interval_ns: u64) -> (u64, u64) {
        let now = monotonic_ns();
        let next = if value_ns == 0 {
            0
        } else if abs {
            // An absolute CLOCK_REALTIME time becomes a monotonic one now (a later
            // clock_settime doesn't move it; nothing sets the clock here anyway).
            let mono = if self.realtime { value_ns.saturating_sub(realtime_ns().saturating_sub(now)) } else { value_ns };
            mono.max(1)
        } else {
            now.saturating_add(value_ns)
        };
        let old = {
            let mut s = self.st.lock();
            let old = (if s.next == 0 { 0 } else { s.next.saturating_sub(now).max(1) }, s.interval);
            s.next = next;
            s.interval = if next == 0 { 0 } else { interval_ns };
            s.ticks = 0;
            s.expired = false;
            old
        };
        let t = self.timer.get().unwrap();
        if next == 0 { t.del_timer(); } else { t.mod_timer(next); }
        old
    }

    /// (time left, interval) in ns; (0, interval) when disarmed.
    pub fn gettime(&self) -> (u64, u64) {
        let now = monotonic_ns();
        let (r, at) = {
            let mut s = self.st.lock();
            let at = s.forward(now).then_some(s.next);
            ((if s.next == 0 { 0 } else { s.next.saturating_sub(now).max(1) }, s.interval), at)
        };
        self.rearm(at);
        r
    }
}

impl FileOps for TimerFdFile {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if buf.len() < 8 { return Err(EINVAL); }
        let t = tfd(f)?;
        let mut got = t.take();
        if got.is_none() {
            if f.nonblock() { return Err(EAGAIN); }
            t.wq.wait_event_interruptible(|| { got = t.take(); got.is_some() }).map_err(|_| ERESTARTSYS)?;
        }
        buf[..8].copy_from_slice(&got.unwrap().to_ne_bytes());
        Ok(8)
    }
    fn poll(&self, f: &File) -> PollState {
        let Ok(t) = tfd(f) else { return (false, false, true) };
        let ready = t.st.lock().ticks > 0;
        (ready, false, false)
    }
    fn poll_queues(&self, f: &File) -> Vec<PollWait> {
        match tfd(f) {
            Ok(t) => alloc::vec![PollWait::Shared(t.wq.clone())],
            Err(_) => Vec::new(),
        }
    }
    fn seekable(&self) -> bool { false }
}

/// A new, disarmed timerfd on `clock`. `flags`: O_NONBLOCK (O_CLOEXEC is the caller's).
pub fn new_timerfd(clock: u32, flags: u32) -> Result<FileRef> {
    let realtime = match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_ALARM => true,
        CLOCK_MONOTONIC | CLOCK_BOOTTIME | CLOCK_BOOTTIME_ALARM => false,
        _ => return Err(EINVAL),
    };
    let t = Arc::new(TimerFd { st: SpinLockNoIrq::new(St::default()), wq: WaitQueue::new_arc(), timer: spin::Once::new(), realtime });
    let w = Arc::downgrade(&t);
    t.timer.call_once(|| Timer::new("timerfd", move || fire(&w)));
    Ok(new_anon_file("[timerfd]", (flags & O_NONBLOCK) | O_RDWR, Arc::new(TimerFdFile), Box::new(t)))
}
