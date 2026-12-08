//! Softirqs: deferred interrupt work that runs with interrupts enabled, outside the
//! hard IRQ handler, but still in atomic context (no sleeping).
//!
//! An interrupt handler raises a softirq (`raise`); pending softirqs run on the way out
//! of the interrupt if the interrupted code was not itself atomic (no spinlock held, not
//! in a softirq already), else at the next safe point: the next interrupt exit, system
//! call exit, or the idle loop. (Not on every spinlock release: that check on the
//! hottest path in the kernel cost far more than it bought. System calls run with
//! interrupts off, so the only code an IRQ can find holding a spinlock is a kernel
//! thread inside a `SpinLockNoIrq`; its softirqs wait for the next interrupt or idle.) After `MAX_ROUNDS`
//! rounds of re-raised work, the rest is handed to the `ksoftirqd` kernel thread so a
//! flood of interrupts can't starve tasks.
use crate::sync::percpu::{self, this_cpu};
use core::sync::atomic::{AtomicUsize, Ordering};
use x86_64::instructions::interrupts;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum Softirq {
    /// Expired kernel timers (timer.rs).
    Timer = 0,
    /// Tasklets (tasklet.rs).
    Tasklet = 1,
}
const COUNT: usize = 2;
const MAX_ROUNDS: usize = 10;

static HANDLERS: [AtomicUsize; COUNT] = [const { AtomicUsize::new(0) }; COUNT];

/// Install the handler of a softirq (once, at init).
pub fn open(s: Softirq, h: fn()) { HANDLERS[s as usize].store(h as usize, Ordering::Release); }

/// Mark `s` pending on this CPU. Any context.
pub fn raise(s: Softirq) { this_cpu().softirq_pending.fetch_or(1 << s as u32, Ordering::Relaxed); }

pub fn pending() -> bool { this_cpu().softirq_pending.load(Ordering::Relaxed) != 0 }

/// Softirqs handled so far (stats).
pub static RUNS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Run pending softirqs if this is a safe point: not in a hard IRQ, not already in a
/// softirq, no spinlock held. With `need_if`, only if interrupts are on (callers that
/// may run inside an `interrupts::disable()` section, which must stay uninterrupted).
pub fn run_pending(need_if: bool) {
    if !pending() || percpu::in_irq() || percpu::in_softirq() || percpu::preempt_count() != 0 { return; }
    if need_if && !interrupts::are_enabled() { return; }
    do_softirq();
}

fn do_softirq() {
    let was_on = interrupts::are_enabled();
    let cpu = this_cpu();
    cpu.softirq_depth.fetch_add(1, Ordering::Relaxed);
    let mut rounds = 0;
    loop {
        interrupts::disable();
        let p = cpu.softirq_pending.swap(0, Ordering::Relaxed);
        if p == 0 { break; }
        if rounds == MAX_ROUNDS {
            // Too much: give the rest to ksoftirqd.
            cpu.softirq_pending.fetch_or(p, Ordering::Relaxed);
            crate::tasklet::wake_ksoftirqd();
            break;
        }
        rounds += 1;
        interrupts::enable();
        for i in 0..COUNT {
            if p & (1 << i) == 0 { continue; }
            let h = HANDLERS[i].load(Ordering::Acquire);
            if h != 0 { let f = unsafe { core::mem::transmute::<usize, fn()>(h) }; f(); }
            RUNS.fetch_add(1, Ordering::Relaxed);
        }
    }
    cpu.softirq_depth.fetch_sub(1, Ordering::Relaxed);
    if was_on { interrupts::enable(); }
}

/// ksoftirqd's body: run everything pending (in softirq context, so the same rules
/// apply), then sleep until more is handed over.
pub fn run_from_thread() {
    interrupts::disable();
    if pending() && !percpu::in_softirq() { do_softirq(); }
    interrupts::enable();
}
