//! Wait queues: the one way kernel code sleeps until something happens.
//!
//! Lost wakeups are impossible by construction (the Linux `prepare_to_wait` protocol):
//! the sleeper puts itself on every queue it waits on and marks itself sleeping *before*
//! evaluating the condition. A waker changes the condition first and then wakes the
//! queue, which marks each waiter runnable again. So whatever the interleaving (another
//! CPU, or an interrupt between the check and `schedule`), either the sleeper sees the
//! new condition, or the waker sees the sleeper on the queue and makes it runnable, in
//! which case `schedule` returns at once.
//!
//! Wakers may run in any context, hard IRQs included (the queue lock is an IRQ-saving
//! spinlock). Waking removes the entries it actually woke ("autoremove"); entries of
//! tasks that weren't asleep stay (see `wake_one`). A sleeper that finds its condition
//! still false re-registers on the next loop iteration. Conditions are re-evaluated
//! after every wakeup, so spurious wakeups are harmless.
//!
//! Besides tasks, a queue can hold callbacks (Linux's custom wake functions, which
//! epoll uses to watch files): every wakeup calls each one, under the queue lock, and
//! they stay queued until `remove`d. A callback may run in hard-IRQ context, so it may
//! only take IRQ-safe locks and wake other queues; it must not drop the last reference
//! to anything (that happens when its owner removes it, in process context).
//!
//! Lock order: a queue's lock is taken before the scheduler lock (waking calls into the
//! scheduler while holding it). Never wake a queue while holding the scheduler lock. A
//! callback takes another queue's lock inside this one's; epoll refuses watch loops,
//! so those nestings never form a cycle.
use super::spinlock::SpinLock;
use crate::process::{self, Pid};
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

enum Who {
    Task(Pid),
    Callback(Arc<dyn Fn() + Send + Sync>),
}

struct Waiter { token: u64, who: Who }

impl Waiter {
    /// Wake it: true if it is done with this queue (a task that was asleep).
    fn wake(&self) -> bool {
        match &self.who {
            Who::Task(pid) => process::wake_up_process(*pid),
            Who::Callback(f) => { f(); false }
        }
    }
}

pub struct WaitQueue { waiters: SpinLock<VecDeque<Waiter>> }

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// A fresh waiter token (unique across every queue: C waits use the same sequence).
pub(crate) fn next_token() -> u64 { NEXT_TOKEN.fetch_add(1, Ordering::Relaxed) }

/// How an interruptible or timed wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    /// A signal is pending (interruptible waits only).
    Interrupted,
    /// The deadline passed with the condition still false.
    TimedOut,
}

/// What a wait reacts to besides its condition.
#[derive(Clone, Copy)]
pub struct WaitOpts {
    pub interruptible: bool,
    /// Absolute deadline, `time::monotonic_ns` scale.
    pub deadline_ns: Option<u64>,
}

impl WaitOpts {
    pub const PLAIN: WaitOpts = WaitOpts { interruptible: false, deadline_ns: None };
    pub const INTERRUPTIBLE: WaitOpts = WaitOpts { interruptible: true, deadline_ns: None };
    pub fn timeout_ns(self, ns: u64) -> WaitOpts {
        WaitOpts { deadline_ns: Some(crate::time::monotonic_ns().saturating_add(ns)), ..self }
    }
    pub fn deadline(self, deadline_ns: Option<u64>) -> WaitOpts { WaitOpts { deadline_ns, ..self } }
}

impl Default for WaitQueue { fn default() -> Self { Self::new() } }

impl WaitQueue {
    pub const fn new() -> WaitQueue { WaitQueue { waiters: SpinLock::new(VecDeque::new()) } }

    pub fn new_arc() -> Arc<WaitQueue> { Arc::new(WaitQueue::new()) }

    /// Register `pid` under `token` (no-op if it already is).
    pub(crate) fn add(&self, token: u64, pid: Pid) {
        let mut w = self.waiters.lock();
        if !w.iter().any(|x| x.token == token) { w.push_back(Waiter { token, who: Who::Task(pid) }); }
    }

    /// Call `f` at every wakeup of this queue until `remove(token)`.
    pub fn add_callback(&self, token: u64, f: Arc<dyn Fn() + Send + Sync>) {
        self.waiters.lock().push_back(Waiter { token, who: Who::Callback(f) });
    }

    pub fn remove(&self, token: u64) {
        // A removed callback is dropped after the lock is released.
        let gone: VecDeque<Waiter>;
        {
            let mut w = self.waiters.lock();
            if !w.iter().any(|x| x.token == token) { return; }
            let (out, keep): (VecDeque<Waiter>, VecDeque<Waiter>) = core::mem::take(&mut *w).into_iter().partition(|x| x.token == token);
            *w = keep;
            gone = out;
        }
        drop(gone);
    }

    /// Wake the oldest waiter that is asleep (and call every callback). Returns whether
    /// a task was woken.
    ///
    /// Waiters that are not asleep (registered, but still on their way to checking the
    /// condition, or already woken by another queue) are passed over and *stay queued*:
    /// removing them would lose this wakeup if their check then fails (the resource
    /// was taken again meanwhile, e.g. a mutex relocked by its releaser on another CPU),
    /// since they would sleep with no entry left to wake (Linux's autoremove rule).
    pub fn wake_one(&self) -> bool {
        let mut w = self.waiters.lock();
        let mut i = 0;
        let mut woke = false;
        while i < w.len() {
            match &w[i].who {
                Who::Callback(f) => f(),
                Who::Task(pid) if !woke && process::wake_up_process(*pid) => { w.remove(i); woke = true; continue; }
                Who::Task(_) => {}
            }
            i += 1;
        }
        woke
    }

    /// Wake every waiter. Returns how many were asleep. Waiters not asleep stay queued
    /// (see `wake_one`).
    pub fn wake_all(&self) -> usize {
        let mut w = self.waiters.lock();
        let before = w.len();
        w.retain(|x| !x.wake());
        before - w.len()
    }

    /// Waiters queued, unless the queue lock is busy (debug dumps from NMI context).
    pub fn try_len(&self) -> Option<usize> { self.waiters.try_lock().map(|w| w.len()) }

    pub fn has_waiters(&self) -> bool { !self.waiters.lock().is_empty() }

    /// Sleep (uninterruptibly) until `cond` is true.
    #[track_caller]
    pub fn wait_event(&self, cond: impl FnMut() -> bool) {
        let _ = wait_on(&[self], WaitOpts::PLAIN, cond);
    }

    /// Sleep until `cond` is true or a signal is pending.
    #[track_caller]
    pub fn wait_event_interruptible(&self, cond: impl FnMut() -> bool) -> Result<(), WaitError> {
        wait_on(&[self], WaitOpts::INTERRUPTIBLE, cond)
    }

    /// Sleep until `cond` is true or `ns` have passed. True if the condition held.
    #[track_caller]
    pub fn wait_event_timeout(&self, cond: impl FnMut() -> bool, ns: u64) -> bool {
        wait_on(&[self], WaitOpts::PLAIN.timeout_ns(ns), cond).is_ok()
    }

    /// Sleep until `cond` is true, a signal is pending, or `ns` have passed.
    #[track_caller]
    pub fn wait_event_interruptible_timeout(&self, cond: impl FnMut() -> bool, ns: u64) -> Result<(), WaitError> {
        wait_on(&[self], WaitOpts::INTERRUPTIBLE.timeout_ns(ns), cond)
    }
}

/// Wait on several queues at once (poll/select): sleep until `cond` is true, waking
/// whenever any of `queues` is woken. The core of every wait in the kernel.
#[track_caller]
pub fn wait_on(queues: &[&WaitQueue], opts: WaitOpts, mut cond: impl FnMut() -> bool) -> Result<(), WaitError> {
    if cond() { return Ok(()); }
    let passed = |d: Option<u64>| d.is_some_and(|d| crate::time::monotonic_ns() >= d);
    if !process::sched_running() {
        // Early boot (or a test kernel without the scheduler): nobody else to run, so
        // poll, halting between interrupts when they are on.
        loop {
            if cond() { return Ok(()); }
            if passed(opts.deadline_ns) { return Err(WaitError::TimedOut); }
            if x86_64::instructions::interrupts::are_enabled() { x86_64::instructions::hlt(); } else { crate::sync::cpu_relax(); }
        }
    }
    super::percpu::might_sleep();
    let token = next_token();
    let pid = process::current_pid();
    // The deadline: the task's sleep timer wakes us (the loop then sees the time has
    // passed). Armed only once we really go to sleep, and left armed afterwards: a
    // timer that fires when nobody waits for it is a spurious wakeup, which every wait
    // tolerates. So a task that keeps waiting with similar deadlines (poll() with a
    // timeout in a loop) reuses the armed timer instead of re-arming it every time,
    // as long as it fires no later than the deadline and not much before it.
    let mut timer: Option<crate::timer::Timer> = None;
    let r = loop {
        // Register and mark ourselves sleeping, *then* look at the condition.
        for q in queues { q.add(token, pid); }
        process::prepare_sleep(opts.interruptible, core::panic::Location::caller());
        if cond() { break Ok(()); }
        if opts.interruptible && process::signal_pending() { break Err(WaitError::Interrupted); }
        if passed(opts.deadline_ns) { break Err(WaitError::TimedOut); }
        if let Some(d) = opts.deadline_ns {
            let t = timer.get_or_insert_with(process::sleep_timer);
            let slack = (d.saturating_sub(crate::time::monotonic_ns()) / 16).max(50_000);
            let e = t.expires();
            if !(t.pending() && e <= d && e.saturating_add(slack) >= d) { t.mod_timer(d); }
        }
        process::sleep();
    };
    process::finish_sleep();
    for q in queues { q.remove(token); }
    r
}

/// Sleep until the deadline (or a signal, if interruptible). Used by nanosleep/msleep.
#[track_caller]
pub fn sleep_until(deadline_ns: u64, interruptible: bool) -> Result<(), WaitError> {
    match wait_on(&[], WaitOpts { interruptible, deadline_ns: Some(deadline_ns) }, || false) {
        Err(WaitError::TimedOut) => Ok(()),
        r => r,
    }
}
