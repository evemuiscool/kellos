//! Workqueues: deferred work run in process context by kernel worker threads.
//!
//! Unlike tasklets, work items run in a kernel thread: they may sleep (take mutexes,
//! do disk I/O, msleep). The system workqueue is served by `WORKERS` kworker threads.
//!
//! Semantics (like Linux):
//! - `queue_work` queues an item unless it is already pending (returns false then).
//!   Items queued before the workers start are run once they do.
//! - An item never runs concurrently with itself: queued again while it runs, it is
//!   run once more after the current run, by the same worker.
//! - `queue_delayed_work` arms a timer that queues the item when it expires.
//! - `cancel_work_sync` dequeues a pending item and waits for a running one to finish;
//!   afterwards it is neither pending nor running (unless queued again).
//! - `flush_workqueue` waits until every item queued before the call has finished.
use crate::sync::{SpinLock, WaitQueue};
use crate::timer::Timer;
use alloc::boxed::Box;
use alloc::collections::{BTreeSet, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

const WORKERS: usize = 2;

struct WorkInner {
    func: Box<dyn Fn() + Send + Sync>,
    name: &'static str,
    // State, protected by the queue lock (Q):
    /// Queued (or will run again after the current run).
    pending: core::cell::Cell<bool>,
    running: core::cell::Cell<bool>,
    /// Sequence numbers of the queue_work calls the next run answers (for flush).
    seqs: core::cell::RefCell<Vec<u64>>,
}
// The Cells are only touched with Q held.
unsafe impl Sync for WorkInner {}
unsafe impl Send for WorkInner {}

/// A work item. Cloning gives another handle to the same item.
#[derive(Clone)]
pub struct Work(Arc<WorkInner>);

struct Queue {
    list: VecDeque<Arc<WorkInner>>,
    next_seq: u64,
    /// Sequence numbers queued but not finished.
    outstanding: BTreeSet<u64>,
}

static Q: SpinLock<Queue> = SpinLock::new(Queue { list: VecDeque::new(), next_seq: 0, outstanding: BTreeSet::new() });
/// Workers sleep here waiting for work.
static WORK_WQ: WaitQueue = WaitQueue::new();
/// Woken whenever a run finishes (flush and cancel_work_sync wait here).
static DONE_WQ: WaitQueue = WaitQueue::new();

/// Work items run so far (stats / tests).
pub static RUNS: AtomicU64 = AtomicU64::new(0);

impl Work {
    pub fn new(name: &'static str, f: impl Fn() + Send + Sync + 'static) -> Work {
        Work(Arc::new(WorkInner {
            func: Box::new(f), name, pending: core::cell::Cell::new(false), running: core::cell::Cell::new(false),
            seqs: core::cell::RefCell::new(Vec::new()),
        }))
    }

    pub fn name(&self) -> &'static str { self.0.name }

    /// Queue on the system workqueue. False if it was already pending. Any context.
    pub fn queue(&self) -> bool {
        let queued = {
            let mut q = Q.lock();
            if self.0.pending.get() { return false; }
            q.next_seq += 1;
            let seq = q.next_seq;
            q.outstanding.insert(seq);
            self.0.seqs.borrow_mut().push(seq);
            self.0.pending.set(true);
            // Running: the worker running it picks it up again when it finishes.
            if !self.0.running.get() { q.list.push_back(self.0.clone()); }
            true
        };
        WORK_WQ.wake_one();
        queued
    }

    pub fn is_pending(&self) -> bool { let _q = Q.lock(); self.0.pending.get() }
    pub fn is_running(&self) -> bool { let _q = Q.lock(); self.0.running.get() }

    /// Dequeue if pending, without waiting for a run in progress. Returns whether it
    /// was pending. Doesn't sleep.
    pub fn cancel(&self) -> bool {
        let was = {
            let mut q = Q.lock();
            let was = self.0.pending.replace(false);
            if was {
                q.list.retain(|w| !Arc::ptr_eq(w, &self.0));
                for s in self.0.seqs.borrow_mut().drain(..) { q.outstanding.remove(&s); }
            }
            was
        };
        if was { DONE_WQ.wake_all(); }
        was
    }

    /// Dequeue if pending and wait until it isn't running. Returns whether it was
    /// pending. Process context (sleeps); not from the item itself.
    #[track_caller]
    pub fn cancel_sync(&self) -> bool {
        let was = {
            let mut q = Q.lock();
            let was = self.0.pending.replace(false);
            if was {
                q.list.retain(|w| !Arc::ptr_eq(w, &self.0));
                for s in self.0.seqs.borrow_mut().drain(..) { q.outstanding.remove(&s); }
            }
            was
        };
        if was { DONE_WQ.wake_all(); } // flushes waiting for it
        DONE_WQ.wait_event(|| !self.is_running());
        was
    }
}

/// `queue_work(work)` on the system workqueue.
pub fn queue_work(w: &Work) -> bool { w.queue() }
/// `cancel_work_sync(work)`.
pub fn cancel_work_sync(w: &Work) -> bool { w.cancel_sync() }

/// Wait until everything queued before this call has run. Process context.
pub fn flush_workqueue() {
    let target = Q.lock().next_seq;
    DONE_WQ.wait_event(|| Q.lock().outstanding.first().is_none_or(|&s| s > target));
}

/// Work queued by a timer.
#[derive(Clone)]
pub struct DelayedWork { pub work: Work, timer: Timer }

impl DelayedWork {
    pub fn new(name: &'static str, f: impl Fn() + Send + Sync + 'static) -> DelayedWork {
        let work = Work::new(name, f);
        let w2 = work.clone();
        DelayedWork { work, timer: Timer::new(name, move || { w2.queue(); }) }
    }

    /// Queue after `delay_ms` (0: now). False if already pending (timer armed or queued).
    pub fn queue(&self, delay_ms: u64) -> bool {
        if self.timer.pending() || self.work.is_pending() { return false; }
        if delay_ms == 0 { return self.work.queue(); }
        self.timer.add_timer(crate::time::monotonic_ns() + delay_ms * 1_000_000);
        true
    }

    /// Like `queue`, but re-arms an already armed timer (Linux mod_delayed_work).
    pub fn modify(&self, delay_ms: u64) {
        if delay_ms == 0 { self.timer.del_timer(); self.work.queue(); }
        else { self.timer.mod_timer(crate::time::monotonic_ns() + delay_ms * 1_000_000); }
    }

    /// Disarm the timer, dequeue, and wait for a running instance. Process context.
    /// Stop the timer and dequeue the work, without waiting for either to finish
    /// running (Linux's cancel_delayed_work). Doesn't sleep.
    pub fn cancel(&self) -> bool {
        let t = self.timer.del_timer();
        let w = self.work.cancel();
        t || w
    }

    pub fn cancel_sync(&self) -> bool {
        let t = self.timer.del_timer_sync();
        let w = self.work.cancel_sync();
        t || w
    }
}

/// `queue_delayed_work(dwork, delay_ms)`.
pub fn queue_delayed_work(w: &DelayedWork, delay_ms: u64) -> bool { w.queue(delay_ms) }
/// `cancel_delayed_work_sync(dwork)`.
pub fn cancel_delayed_work_sync(w: &DelayedWork) -> bool { w.cancel_sync() }

/// A kworker: take items off the queue and run them.
fn worker() -> i32 {
    loop {
        let mut item = None;
        WORK_WQ.wait_event(|| {
            let mut q = Q.lock();
            item = q.list.pop_front();
            item.is_some() || crate::kthread::kthread_should_stop()
        });
        let Some(w) = item else { return 0 };
        loop {
            let seqs = {
                let _q = Q.lock();
                w.running.set(true);
                w.pending.set(false);
                // A let, not the block's tail: in edition 2021 a tail temporary (the
                // RefMut) outlives `_q`, so an interrupt that queues this item after
                // the lock re-enables interrupts would find seqs still borrowed.
                let seqs = core::mem::take(&mut *w.seqs.borrow_mut());
                seqs
            };
            crate::sync::percpu::might_sleep(); // workers start every item sleepable
            (w.func)();
            RUNS.fetch_add(1, Ordering::Relaxed);
            let again = {
                let mut q = Q.lock();
                for s in seqs { q.outstanding.remove(&s); }
                if w.pending.get() { true } else { w.running.set(false); false }
            };
            DONE_WQ.wake_all();
            if !again { break; }
        }
    }
}

/// Start the system workqueue's workers (once the scheduler is up).
pub fn start_workers() {
    for i in 0..WORKERS {
        crate::kthread::spawn(if i == 0 { "kworker/0" } else { "kworker/1" }, worker);
    }
    // Anything queued before now gets picked up.
    WORK_WQ.wake_all();
}
