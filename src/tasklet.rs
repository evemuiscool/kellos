//! Tasklets (deferred interrupt work run in softirq context) and ksoftirqd.
//!
//! An interrupt handler acknowledges its device and calls `schedule` on a static
//! `Tasklet`; the tasklet's function then runs on the way out of the interrupt (or soon
//! after: see softirq.rs), with interrupts enabled. A tasklet is never queued twice and
//! never runs concurrently with itself (one scheduled while it runs is run again after).
//! Tasklet functions are atomic context: they may take spinlocks and wake tasks, not
//! sleep.
//!
//! ksoftirqd/N is the per-CPU kernel thread (pinned to CPU N) that runs CPU N's
//! softirqs when they keep re-raising themselves past softirq.rs's round limit, so a
//! flood of interrupts can't starve tasks forever.
//!
//! The tasklet list is global: a tasklet runs on whichever CPU's softirq gets to it
//! first (device interrupts all arrive on CPU 0 today), never on two at once.
use crate::softirq::{self, Softirq};
use crate::sync::{SpinLock, WaitQueue};
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub struct Tasklet {
    pub name: &'static str,
    func: fn(),
    scheduled: AtomicBool,
    running: AtomicBool,
    pub runs: AtomicU64,
}

impl Tasklet {
    pub const fn new(name: &'static str, func: fn()) -> Tasklet {
        Tasklet { name, func, scheduled: AtomicBool::new(false), running: AtomicBool::new(false), runs: AtomicU64::new(0) }
    }

    /// Queue the tasklet to run soon (no-op if already queued). Any context.
    pub fn schedule(&'static self) {
        if self.scheduled.swap(true, Ordering::AcqRel) { return; }
        LIST.lock().push_back(self);
        softirq::raise(Softirq::Tasklet);
    }

    pub fn is_scheduled(&self) -> bool { self.scheduled.load(Ordering::Acquire) }
}

/// Free-function form.
pub fn tasklet_schedule(t: &'static Tasklet) { t.schedule() }

static LIST: SpinLock<VecDeque<&'static Tasklet>> = SpinLock::new(VecDeque::new());

/// `Softirq::Tasklet`: run every queued tasklet once.
fn run_tasklets() {
    let batch: VecDeque<&'static Tasklet> = core::mem::take(&mut *LIST.lock());
    for t in batch {
        if t.running.swap(true, Ordering::AcqRel) {
            // Running on another CPU: try again on the next round.
            LIST.lock().push_back(t);
            softirq::raise(Softirq::Tasklet);
            continue;
        }
        t.scheduled.store(false, Ordering::Release); // may be re-scheduled from here on
        (t.func)();
        t.runs.fetch_add(1, Ordering::Relaxed);
        t.running.store(false, Ordering::Release);
    }
}

// ---------------- ksoftirqd ----------------

static KSOFTIRQD_WQ: [WaitQueue; crate::sync::MAX_CPUS] = [const { WaitQueue::new() }; crate::sync::MAX_CPUS];
/// Times softirq work was handed to ksoftirqd (stats / tests).
pub static KSOFTIRQD_RUNS: AtomicU64 = AtomicU64::new(0);

/// From do_softirq when it hit its round limit. Any context.
pub fn wake_ksoftirqd() { KSOFTIRQD_WQ[crate::sync::percpu::cpu_id()].wake_all(); }

pub fn init() {
    softirq::open(Softirq::Tasklet, run_tasklets);
}

/// Start ksoftirqd on every online CPU (once the scheduler and the CPUs are up).
pub fn start_ksoftirqd() {
    for cpu in crate::sync::percpu::online_cpus() { start_ksoftirqd_on(cpu); }
}

fn start_ksoftirqd_on(cpu: usize) {
    crate::kthread::spawn_on(cpu, &alloc::format!("ksoftirqd/{}", cpu), move || {
        while !crate::kthread::kthread_should_stop() {
            KSOFTIRQD_WQ[cpu].wait_event(|| softirq::pending() || crate::kthread::kthread_should_stop());
            if softirq::pending() {
                KSOFTIRQD_RUNS.fetch_add(1, Ordering::Relaxed);
                softirq::run_from_thread();
            }
            crate::process::schedule(); // a yield: let the tasks it may have starved run
        }
        0
    });
}
