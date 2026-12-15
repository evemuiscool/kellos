//! Per-CPU state: interrupt nesting, the preempt/atomic count, and scheduler fields.
//!
//! Every CPU has a slot in `PERCPU`, found through `cpu_id`, which reads the CPU number
//! from the limit of a per-CPU GDT descriptor (`gdt::CPU_SELECTOR`) with `lsl`. That
//! works in any context without swapgs (the kernel never relies on GS), and before a
//! CPU has loaded its own GDT the selector is out of range, `lsl` fails, and the answer
//! is 0: the boot CPU's early code, and an AP's first instructions, which take no locks.
//!
//! The syscall entry stub, which has no free register, reaches its slot through
//! IA32_KERNEL_GS_BASE (`swapgs` twice around the stack switch): `kstack_top` and
//! `user_rsp` are the first two fields for that reason.
//!
//! Counts (all per CPU, never per task: the kernel is not preemptible, so a task that
//! sleeps always does so with every count at zero, see `might_sleep`):
//! - `irq_depth`: hard interrupt handlers running (dispatch() nesting).
//! - `preempt_count`: spinlocks held plus explicit `preempt_disable`s. Non-zero means
//!   "atomic": no sleeping, no softirqs run on interrupt exit.
//! - `softirq_depth`: running softirqs or `local_bh_disable`d.
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

pub const MAX_CPUS: usize = 64;

#[repr(C, align(64))]
pub struct PerCpu {
    /// Top of the running task's kernel stack (syscall entry: `gs:[0]`).
    pub kstack_top: AtomicU64,
    /// The user stack pointer while the syscall entry switches stacks (`gs:[8]`).
    pub user_rsp: AtomicU64,
    pub irq_depth: AtomicU32,
    pub preempt_count: AtomicU32,
    pub softirq_depth: AtomicU32,
    /// Raised softirqs (bit per `softirq::Softirq`).
    pub softirq_pending: AtomicU32,
    /// Set when a task was woken or a timeslice ended; acted on when returning to user mode.
    pub need_resched: AtomicBool,
    /// Pid running on this CPU.
    pub current: AtomicU64,
    /// The ABI personality (`abi::Abi` as u8) of `current`: what the syscall entry
    /// dispatches on. Set with `current` on a context switch, and by execve.
    pub abi: AtomicU8,
    /// `current` has a seccomp mode: the syscall entry asks `seccomp::check` first. Set with
    /// `current` on a context switch, and (under SCHED) when a filter is installed.
    pub seccomp: AtomicBool,
    /// The task that ran before `current` (finish_task_switch cleans up after it).
    pub prev: AtomicU64,
    /// The periodic tick is stopped because this CPU is idle (time.rs / clockevent).
    pub tick_stopped: AtomicBool,
    /// When this CPU's clock event fires next (monotonic ns; u64::MAX: not armed).
    pub next_event: AtomicU64,
    /// The last tick index this CPU accounted (timer.rs).
    pub last_tick: AtomicU64,
    /// The page table root this CPU has loaded (TLB shootdowns target it).
    pub cr3: AtomicU64,
    /// Local APIC ID.
    pub apic_id: AtomicU32,
    /// Timer interrupts / IPIs taken (/proc/interrupts-style stats).
    pub ticks: AtomicU64,
    pub ipis: AtomicU64,
    /// Ticks that found a task (not idle) running, and time spent halted in idle.
    pub busy_ticks: AtomicU64,
    pub idle_ns: AtomicU64,
}

impl PerCpu {
    const fn new() -> PerCpu {
        PerCpu {
            irq_depth: AtomicU32::new(0), preempt_count: AtomicU32::new(0), softirq_depth: AtomicU32::new(0),
            softirq_pending: AtomicU32::new(0), need_resched: AtomicBool::new(false),
            current: AtomicU64::new(0), abi: AtomicU8::new(0), seccomp: AtomicBool::new(false), prev: AtomicU64::new(0), tick_stopped: AtomicBool::new(false),
            kstack_top: AtomicU64::new(0), user_rsp: AtomicU64::new(0),
            next_event: AtomicU64::new(u64::MAX), last_tick: AtomicU64::new(0), cr3: AtomicU64::new(0),
            apic_id: AtomicU32::new(0), ticks: AtomicU64::new(0), ipis: AtomicU64::new(0),
            busy_ticks: AtomicU64::new(0), idle_ns: AtomicU64::new(0),
        }
    }
}

static PERCPU: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];

/// This CPU's index (0 = the boot CPU): the limit of GDT descriptor `CPU_SELECTOR`.
#[inline]
pub fn cpu_id() -> usize {
    let mut id: u32 = 0;
    // `lsl` leaves `id` alone (and clears ZF) if the selector isn't valid in this GDT.
    unsafe {
        core::arch::asm!("lsl {0:e}, {1:e}", inout(reg) id, in(reg) crate::gdt::CPU_SELECTOR as u32,
            options(nomem, nostack));
    }
    (id as usize) & (MAX_CPUS - 1)
}

#[inline]
pub fn this_cpu() -> &'static PerCpu { &PERCPU[cpu_id()] }

pub fn cpu(i: usize) -> &'static PerCpu { &PERCPU[i] }

/// Address of CPU `i`'s slot (IA32_KERNEL_GS_BASE).
pub fn slot_addr(i: usize) -> u64 { &PERCPU[i] as *const PerCpu as u64 }

/// CPUs that are up and take part in scheduling, TLB shootdowns and IPIs (bit per CPU).
static ONLINE: AtomicU64 = AtomicU64::new(1);

pub fn online_mask() -> u64 { ONLINE.load(Ordering::SeqCst) }
pub fn is_online(i: usize) -> bool { online_mask() & (1 << i) != 0 }
pub fn online_count() -> usize { online_mask().count_ones() as usize }
/// Iterate over the online CPUs.
pub fn online_cpus() -> impl Iterator<Item = usize> {
    let m = online_mask();
    (0..MAX_CPUS).filter(move |i| m & (1 << i) != 0)
}
pub(crate) fn set_online(i: usize) { ONLINE.fetch_or(1 << i, Ordering::SeqCst); }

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
