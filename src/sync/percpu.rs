//! Per-CPU state: interrupt nesting, the preempt/atomic count, and scheduler fields.
//!
//! There is one CPU today, but everything that is per-CPU lives here so that bringing up
//! the APs (step 4e) only has to give each CPU its own slot and teach `cpu_id` which one.
//!
//! Counts (all per CPU, never per task: the kernel is not preemptible, so a task that
//! sleeps always does so with every count at zero, see `might_sleep`):
//! - `irq_depth`: hard interrupt handlers running (dispatch() nesting).
//! - `preempt_count`: spinlocks held plus explicit `preempt_disable`s. Non-zero means
//!   "atomic": no sleeping, no softirqs run on interrupt exit.
//! - `softirq_depth`: running softirqs or `local_bh_disable`d.
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MAX_CPUS: usize = 64;

#[repr(C, align(64))]
pub struct PerCpu {
    pub irq_depth: AtomicU32,
    pub preempt_count: AtomicU32,
    pub softirq_depth: AtomicU32,
    /// Raised softirqs (bit per `softirq::Softirq`).
    pub softirq_pending: AtomicU32,
    /// Set when a task was woken or a timeslice ended; acted on when returning to user mode.
    pub need_resched: AtomicBool,
    /// Pid running on this CPU.
    pub current: AtomicU64,
    /// The task that ran before `current` (finish_task_switch cleans up after it).
    pub prev: AtomicU64,
    /// The periodic tick is stopped because this CPU is idle (time.rs / clockevent).
    pub tick_stopped: AtomicBool,
}

impl PerCpu {
    const fn new() -> PerCpu {
        PerCpu {
            irq_depth: AtomicU32::new(0), preempt_count: AtomicU32::new(0), softirq_depth: AtomicU32::new(0),
            softirq_pending: AtomicU32::new(0), need_resched: AtomicBool::new(false),
            current: AtomicU64::new(0), prev: AtomicU64::new(0), tick_stopped: AtomicBool::new(false),
        }
    }
}

static PERCPU: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];

/// This CPU's index.
// UP-only: only the boot CPU runs. Step 4e must derive this from per-CPU hardware state
// (GS base with swapgs on entry, or IA32_TSC_AUX/RDPID) once the APs are started.
#[inline]
pub fn cpu_id() -> usize { 0 }

#[inline]
pub fn this_cpu() -> &'static PerCpu { &PERCPU[cpu_id()] }

pub fn cpu(i: usize) -> &'static PerCpu { &PERCPU[i] }

// ---------- context queries ----------

#[inline] pub fn irq_depth() -> u32 { this_cpu().irq_depth.load(Ordering::Relaxed) }
#[inline] pub fn preempt_count() -> u32 { this_cpu().preempt_count.load(Ordering::Relaxed) }
#[inline] pub fn softirq_depth() -> u32 { this_cpu().softirq_depth.load(Ordering::Relaxed) }
/// In a hard interrupt handler.
#[inline] pub fn in_irq() -> bool { irq_depth() != 0 }
/// In a softirq (or with bottom halves disabled).
#[inline] pub fn in_softirq() -> bool { softirq_depth() != 0 }
/// Hard IRQ, softirq, or holding a spinlock: sleeping is forbidden.
#[inline] pub fn in_atomic() -> bool { in_irq() || in_softirq() || preempt_count() != 0 }

#[inline] pub fn preempt_disable() { this_cpu().preempt_count.fetch_add(1, Ordering::Relaxed); }
#[inline] pub fn preempt_enable() {
    let old = this_cpu().preempt_count.fetch_sub(1, Ordering::Relaxed);
    debug_assert!(old > 0, "preempt_enable underflow");
}

/// Keep softirqs from running on this CPU (they would otherwise run on interrupt exit).
pub fn local_bh_disable() { this_cpu().softirq_depth.fetch_add(1, Ordering::Relaxed); }
pub fn local_bh_enable() { this_cpu().softirq_depth.fetch_sub(1, Ordering::Relaxed); }

pub fn irq_enter() { this_cpu().irq_depth.fetch_add(1, Ordering::Relaxed); }
pub fn irq_exit_count() { this_cpu().irq_depth.fetch_sub(1, Ordering::Relaxed); }

#[inline] pub fn softirq_pending_fast() -> bool { this_cpu().softirq_pending.load(Ordering::Relaxed) != 0 }

pub fn set_need_resched() { this_cpu().need_resched.store(true, Ordering::Relaxed); }
pub fn need_resched() -> bool { this_cpu().need_resched.load(Ordering::Relaxed) }

/// Panic if the caller may not sleep here: inside an interrupt handler, a softirq, or
/// while holding a spinlock. Every sleeping primitive calls it first.
#[track_caller]
pub fn might_sleep() {
    if in_atomic() {
        let loc = core::panic::Location::caller();
        panic!("BUG: sleeping function called from invalid context at {}: irq depth {}, softirq depth {}, preempt count {} (spinlock held?)",
            loc, irq_depth(), softirq_depth(), preempt_count());
    }
}

/// Reset the counts after a panic so the panic path can take locks.
pub unsafe fn reset_for_panic() {
    let c = this_cpu();
    c.preempt_count.store(0, Ordering::Relaxed);
    c.softirq_depth.store(0, Ordering::Relaxed);
}
