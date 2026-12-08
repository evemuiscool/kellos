//! Workqueues, delayed work, tasklets and ksoftirqd.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use rust_os::sync::Completion;
use rust_os::tasklet::Tasklet;
use rust_os::time::monotonic_ns;
use rust_os::timer::msleep;
use rust_os::workqueue::{self, DelayedWork, Work};
use rust_os::{entry_point, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

static EARLY_RAN: AtomicBool = AtomicBool::new(false);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    // Queued before the scheduler and the workers exist: must run once they start.
    let early = Work::new("early", || EARLY_RAN.store(true, SeqCst));
    assert!(early.queue());
    core::mem::forget(early);
    rust_os::process::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn work_queued_before_workers_start_runs() {
    workqueue::flush_workqueue();
    assert!(EARLY_RAN.load(SeqCst));
}

#[test_case]
fn queue_runs_once_and_coalesces() {
    let n = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(Completion::new());
    let (n2, g2) = (n.clone(), gate.clone());
    let w = Work::new("coalesce", move || { g2.wait(); n2.fetch_add(1, SeqCst); });
    // Occupy it: the first run blocks on the gate, so further queues while it is
    // running give exactly one more run.
    assert!(w.queue());
    msleep(10);
    assert!(w.is_running());
    assert!(w.queue(), "queued again while running");
    assert!(!w.queue(), "already pending");
    gate.complete_all();
    workqueue::flush_workqueue();
    assert_eq!(n.load(SeqCst), 2);
    assert!(!w.is_pending() && !w.is_running());
}

#[test_case]
fn never_runs_concurrently_with_itself() {
    // Two workers, one item queued over and over while it sleeps inside: it must never
    // be inside twice at once.
    let inside = Arc::new(AtomicU64::new(0));
    let worst = Arc::new(AtomicU64::new(0));
    let runs = Arc::new(AtomicU64::new(0));
    let (i2, w2, r2) = (inside.clone(), worst.clone(), runs.clone());
    let w = Work::new("reentrancy", move || {
        let now = i2.fetch_add(1, SeqCst) + 1;
        w2.fetch_max(now, SeqCst);
        msleep(2);
        i2.fetch_sub(1, SeqCst);
        r2.fetch_add(1, SeqCst);
    });
    for _ in 0..60 { w.queue(); rust_os::time::udelay(700); if runs.load(SeqCst) % 3 == 0 { msleep(1); } }
    workqueue::flush_workqueue();
    assert_eq!(worst.load(SeqCst), 1, "work item ran concurrently with itself");
    assert!(runs.load(SeqCst) >= 2);
}

#[test_case]
fn flush_waits_for_everything_queued_before() {
    let done = Arc::new(AtomicU64::new(0));
    let items: Vec<Work> = (0..40u64).map(|i| {
        let d = done.clone();
        Work::new("flush", move || { msleep(i % 4); d.fetch_add(1, SeqCst); })
    }).collect();
    for w in &items { assert!(w.queue()); }
    let t0 = monotonic_ns();
    workqueue::flush_workqueue();
    assert_eq!(done.load(SeqCst), 40, "flush returned before all queued work ran");
    serial_println!("[workqueue] 40 items (sleeping 0-3 ms each) flushed in {} ms", (monotonic_ns() - t0) / 1_000_000);
    // Flushing with nothing queued returns at once.
    workqueue::flush_workqueue();
}

#[test_case]
fn cancel_work_sync_pending_and_running() {
    // Block both workers so a third item stays pending, then cancel it: it never runs.
    let gate = Arc::new(Completion::new());
    let blockers: Vec<Work> = (0..2).map(|_| { let g = gate.clone(); Work::new("blocker", move || g.wait()) }).collect();
    for b in &blockers { b.queue(); }
    msleep(10);
    let ran = Arc::new(AtomicBool::new(false));
    let r2 = ran.clone();
    let victim = Work::new("victim", move || r2.store(true, SeqCst));
    assert!(victim.queue());
    assert!(victim.is_pending());
    assert!(workqueue::cancel_work_sync(&victim), "it was pending");
    assert!(!victim.is_pending());
    gate.complete_all();
    workqueue::flush_workqueue();
    assert!(!ran.load(SeqCst), "a cancelled work item ran");

    // Running: cancel waits for the run to finish.
    let finished = Arc::new(AtomicBool::new(false));
    let f2 = finished.clone();
    let slow = Work::new("slow", move || { msleep(30); f2.store(true, SeqCst); });
    slow.queue();
    msleep(5);
    assert!(slow.is_running());
    assert!(!workqueue::cancel_work_sync(&slow), "running, not pending");
    assert!(finished.load(SeqCst), "cancel_work_sync returned while the item was still running");
    assert!(!slow.is_running());
}

#[test_case]
fn delayed_work_runs_late_enough_and_cancels() {
    let at = Arc::new(AtomicU64::new(0));
    let a2 = at.clone();
    let dw = DelayedWork::new("delayed", move || a2.store(monotonic_ns(), SeqCst));
    let t0 = monotonic_ns();
    assert!(workqueue::queue_delayed_work(&dw, 30));
    assert!(!dw.queue(30), "already pending");
    msleep(60);
    let ran = at.load(SeqCst);
    assert!(ran >= t0 + 30_000_000, "ran after {} ns", ran.saturating_sub(t0));
    serial_println!("[workqueue] 30 ms delayed work ran after {} us", (ran - t0) / 1000);

    let ran2 = Arc::new(AtomicBool::new(false));
    let r2 = ran2.clone();
    let dw2 = DelayedWork::new("cancelled", move || r2.store(true, SeqCst));
    dw2.queue(20);
    assert!(workqueue::cancel_delayed_work_sync(&dw2));
    msleep(40);
    assert!(!ran2.load(SeqCst), "cancelled delayed work ran");
}

static T_COUNT: AtomicU64 = AtomicU64::new(0);
static TASKLET: Tasklet = Tasklet::new("test", || { T_COUNT.fetch_add(1, SeqCst); });

#[test_case]
fn tasklets_coalesce_and_run_from_any_context() {
    let before = T_COUNT.load(SeqCst);
    // From process context, several schedules before it runs: one run.
    x86_64::instructions::interrupts::without_interrupts(|| { TASKLET.schedule(); TASKLET.schedule(); TASKLET.schedule(); });
    msleep(5);
    assert_eq!(T_COUNT.load(SeqCst), before + 1);
    // From a timer callback (softirq context).
    let t = rust_os::timer::Timer::new("tasklet-from-timer", || TASKLET.schedule());
    t.add_timer(monotonic_ns() + 1_000_000);
    msleep(10);
    assert_eq!(T_COUNT.load(SeqCst), before + 2);
}

static STORM_LEFT: AtomicU64 = AtomicU64::new(0);
static STORM: Tasklet = Tasklet::new("storm", || {
    // Reschedules itself: endless softirq work unless something bounds it.
    if STORM_LEFT.fetch_sub(1, SeqCst) > 1 { STORM.schedule(); }
});

#[test_case]
fn softirq_flood_goes_to_ksoftirqd() {
    let k0 = rust_os::tasklet::KSOFTIRQD_RUNS.load(SeqCst);
    STORM_LEFT.store(500, SeqCst);
    STORM.schedule();
    // While the flood is handed off, tasks still get to run: this sleep returns.
    let t0 = monotonic_ns();
    msleep(5);
    let waited = monotonic_ns() - t0;
    msleep(50);
    assert_eq!(STORM_LEFT.load(SeqCst), 0, "storm did not finish");
    let k = rust_os::tasklet::KSOFTIRQD_RUNS.load(SeqCst) - k0;
    serial_println!("[workqueue] 500 self-rescheduling tasklet runs: {} handed to ksoftirqd, msleep(5) took {} us", k, waited / 1000);
    assert!(k > 0, "ksoftirqd never ran");
}
