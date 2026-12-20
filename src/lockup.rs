//! Hard lockup detector, in fuzzing kernels only (`--cfg kellos_kcov`, docs/syzkaller.md).
//!
//! A CPU that loops with interrupts off says nothing: the others soon wait for it (a TLB
//! shootdown, a spinlock) and the machine goes quiet. Here the CPUs watch each other. A CPU
//! whose clock event stays overdue isn't taking interrupts; the one to blame is the CPU it
//! waits for, if it waits for one. That CPU gets an NMI, on which it panics, so the crash is
//! reported with the place and the backtrace of the loop.
//!
//! Checks run from the timer interrupt and from spin loops (`cpu_relax`, tlb.rs): with one
//! CPU stuck, the rest may all be spinning with interrupts off. `STRIKES` checks in a row,
//! `PERIOD_MS` or more apart, have to find the same clock event overdue, so a pause of the
//! whole virtual machine, however long, counts once.
//!
//! Not seen: every CPU looping without waiting for another (nobody is left to look), and
//! loops with interrupts on that block nobody.
use crate::sync::percpu::{self, cpu, cpu_id, MAX_CPUS};
use crate::time;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

const PERIOD_MS: u64 = 4000;
const STRIKES: u32 = 5;

/// What each CPU spins for: 0 nothing, n + 1 CPU n, `SOMEONE` a CPU it doesn't know.
static WAITS_FOR: [AtomicUsize; MAX_CPUS] = [const { AtomicUsize::new(0) }; MAX_CPUS];
const SOMEONE: usize = usize::MAX;
/// The clock event last seen overdue on each CPU, and in how many checks.
static OVERDUE: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static COUNT: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// TSC time of the next check, by whichever CPU gets there first.
static NEXT_CHECK: AtomicU64 = AtomicU64::new(0);
/// CPU (+ 1) told to panic, and the overdue CPU it is blamed for.
static BLAMED: AtomicUsize = AtomicUsize::new(0);
static VICTIM: AtomicUsize = AtomicUsize::new(0);
/// What the NMI interrupted, for the backtrace.
static RIP: AtomicU64 = AtomicU64::new(0);
static RSP: AtomicU64 = AtomicU64::new(0);

/// This CPU starts spinning for CPU `c` (None: for one it can't name).
pub fn wait_for(c: Option<usize>) { WAITS_FOR[cpu_id()].store(c.map_or(SOMEONE, |c| c + 1), Ordering::Relaxed); }
pub fn wait_done() { WAITS_FOR[cpu_id()].store(0, Ordering::Relaxed); }

/// Seconds CPU `c`'s clock event is overdue.
fn overdue(c: usize) -> u64 { time::monotonic_ns().saturating_sub(cpu(c).next_event.load(Ordering::Relaxed)) / 1_000_000_000 }

/// Who keeps CPU `c` from going on: itself, or the end of the chain of waits. In a cycle
/// (a deadlock) any of them will do.
fn culprit(mut c: usize) -> Option<usize> {
    for _ in 0..MAX_CPUS {
        match WAITS_FOR[c].load(Ordering::Relaxed) {
            0 => break,
            SOMEONE => return None,
            n => c = n - 1,
        }
    }
    Some(c)
}

/// Look at the other CPUs, if it is time to.
pub fn check() {
    let next = NEXT_CHECK.load(Ordering::Relaxed);
    if !time::tsc_passed(next) || crate::smp::stopping() { return; }
    if NEXT_CHECK.compare_exchange(next, time::tsc_deadline_ms(PERIOD_MS), Ordering::Relaxed, Ordering::Relaxed).is_err() { return; }
    let me = cpu_id();
    for c in percpu::online_cpus().filter(|&c| c != me) {
        let event = cpu(c).next_event.load(Ordering::Relaxed);
        if overdue(c) == 0 { COUNT[c].store(0, Ordering::Relaxed); continue; }
        if OVERDUE[c].swap(event, Ordering::Relaxed) != event { COUNT[c].store(1, Ordering::Relaxed); continue; }
        let n = COUNT[c].fetch_add(1, Ordering::Relaxed) + 1;
        if n < STRIKES { continue; }
        let Some(who) = culprit(c) else { continue };
        if who == me { panic!("LOCKUP: cpu {} deadlocked, cpu {} without interrupts for {} s", me, c, overdue(c)); }
        if n >= STRIKES + 2 { panic!("LOCKUP: cpu {} without interrupts for {} s, cpu {} ignores NMIs", c, overdue(c), who); }
        VICTIM.store(c, Ordering::Relaxed);
        BLAMED.store(who + 1, Ordering::Release);
        crate::lapic::send_nmi(cpu(who).apic_id.load(Ordering::Relaxed));
    }
}

/// Is this CPU the one an NMI from `check` is for?
pub fn blamed() -> bool { BLAMED.load(Ordering::Acquire) == cpu_id() + 1 }

/// That NMI: panic, if the victim is still stuck because of this CPU.
pub fn nmi(rip: u64, rsp: u64) {
    let me = cpu_id();
    BLAMED.store(0, Ordering::Relaxed);
    let victim = VICTIM.load(Ordering::Relaxed);
    if cpu(victim).next_event.load(Ordering::Relaxed) != OVERDUE[victim].load(Ordering::Relaxed) || culprit(victim) != Some(me) { return; }
    RIP.store(rip, Ordering::Relaxed);
    RSP.store(rsp, Ordering::Relaxed);
    panic!("LOCKUP: cpu {} stuck, cpu {} without interrupts for {} s", me, victim, overdue(victim));
}

/// Where a panic's stack scan starts: at the interrupted code if it was `nmi` (which runs
/// on a stack of its own), else at `rsp`.
pub fn scan_from(rsp: u64) -> u64 {
    match RSP.load(Ordering::Relaxed) {
        0 => rsp,
        // + 1: `[bt]` lines are return addresses, which readers step back from.
        s => { crate::serial_println!("[bt] {:#x}", RIP.load(Ordering::Relaxed) + 1); s }
    }
}
