//! Kernel timers, sleeping and the tick: msleep error bounds, timer ordering,
//! del_timer_sync against a firing timer, and a lost-wakeup stress through a WaitQueue
//! fed from the timer interrupt. The harness runs as pid 0, an ordinary sleepable task.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use kellos::sync::WaitQueue;
use kellos::time::{monotonic_ns, udelay};
use kellos::timer::{self, Timer};
use kellos::{entry_point, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    kellos::process::init();
    serial_println!("[ktimer] clock event: {}", timer::mode_name());
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

/// Small xorshift for jitter.
fn rnd(state: &mut u64) -> u64 { *state ^= *state << 13; *state ^= *state >> 7; *state ^= *state << 17; *state }

#[test_case]
fn msleep_error_bounds() {
    // Never early; typically well under 1 ms late. TCG on a busy host can stall the
    // guest, so the hard limit on any single sample is loose, the median is not.
    let mut errs = Vec::new();
    for ms in [1u64, 2, 3, 5, 7, 10, 15, 20, 30, 50] {
        for _ in 0..3 {
            let t0 = monotonic_ns();
            timer::msleep(ms);
            let took = monotonic_ns() - t0;
            assert!(took >= ms * 1_000_000, "msleep({}) took only {} ns", ms, took);
            errs.push((ms, took - ms * 1_000_000));
        }
    }
    let mut e: Vec<u64> = errs.iter().map(|x| x.1).collect();
    e.sort();
    let (median, max) = (e[e.len() / 2], *e.last().unwrap());
    serial_println!("[perf] msleep(1..50) overshoot: median {} us, max {} us over {} samples", median / 1000, max / 1000, e.len());
    for (ms, err) in &errs { if *err > 1_000_000 { serial_println!("  msleep({}) late by {} us", ms, err / 1000); } }
    assert!(median < 1_000_000, "median overshoot {} ns: not 1 ms precision", median);
    assert!(max < 20_000_000, "an msleep overshot by {} ns", max);

    let t0 = monotonic_ns();
    timer::usleep_range(200, 400);
    let took = monotonic_ns() - t0;
    serial_println!("[perf] usleep_range(200, 400) took {} us", took / 1000);
    assert!(took >= 200_000);
}

#[test_case]
fn udelay_and_ndelay_busy_wait() {
    let t0 = monotonic_ns();
    udelay(500);
    let d = monotonic_ns() - t0;
    assert!((500_000..5_000_000).contains(&d), "udelay(500) took {} ns", d);
    let t0 = monotonic_ns();
    kellos::time::ndelay(20_000);
    assert!(monotonic_ns() - t0 >= 20_000);
}

#[test_case]
fn timers_fire_once_in_expiry_order() {
    let order = Arc::new(kellos::sync::SpinLock::new(Vec::new()));
    let now = monotonic_ns();
    let mut seed = 0x1234_5678u64;
    let mut timers = Vec::new();
    let lateness = Arc::new(AtomicU64::new(0));
    for i in 0..40u64 {
        let at = now + 1_000_000 + rnd(&mut seed) % 20_000_000;
        let (o, late) = (order.clone(), lateness.clone());
        let t = Timer::new("order", move || {
            late.fetch_max(monotonic_ns().saturating_sub(at), Relaxed);
            o.lock().push((at, i));
        });
        t.add_timer(at);
        timers.push(t);
    }
    // Re-arming a pending timer moves it (and reports it was pending); a deleted one never runs.
    let moved_at = now + 25_000_000;
    let o = order.clone();
    let moved = Timer::new("moved", move || o.lock().push((moved_at, 1000)));
    moved.add_timer(now + 2_000_000);
    assert!(moved.mod_timer(moved_at));
    let gone = Timer::new("deleted", || panic!("a deleted timer ran"));
    gone.add_timer(now + 3_000_000);
    assert!(gone.del_timer_sync());
    assert!(!gone.pending());

    timer::msleep(40);
    let got = order.lock().clone();
    assert_eq!(got.len(), 41, "every timer fired exactly once");
    assert!(got.windows(2).all(|w| w[0].0 <= w[1].0), "fired out of order: {:?}", got);
    assert_eq!(got.last().unwrap().1, 1000, "the re-armed timer fired at its new time");
    assert!(timers.iter().all(|t| !t.pending()));
    let worst = lateness.load(Relaxed);
    serial_println!("[perf] timer callback lateness (worst of 40): {} us", worst / 1000);
}

#[test_case]
fn del_timer_sync_against_a_firing_timer() {
    // Arm a timer to fire around now, let interrupts in for a random moment, then
    // del_timer_sync it. Once that returns the callback must be finished and must
    // never run again. (On one CPU the callback can't be mid-flight on another CPU,
    // so this checks the ordering of disarm vs. expiry; SMP would add the true race.)
    let fired = Arc::new(AtomicU64::new(0));
    let inside = Arc::new(AtomicBool::new(false));
    let (f, ins) = (fired.clone(), inside.clone());
    let t = Timer::new("race", move || {
        ins.store(true, SeqCst);
        udelay(3);
        f.fetch_add(1, SeqCst);
        ins.store(false, SeqCst);
    });
    let mut seed = 0xdead_beefu64;
    let (mut before, mut after) = (0, 0);
    for _ in 0..3000 {
        t.mod_timer(monotonic_ns() + rnd(&mut seed) % 30_000);
        udelay(rnd(&mut seed) % 30);
        let was_pending = t.del_timer_sync();
        assert!(!inside.load(SeqCst), "del_timer_sync returned while the callback ran");
        assert!(!t.running());
        let n = fired.load(SeqCst);
        udelay(40);
        assert_eq!(fired.load(SeqCst), n, "callback ran after del_timer_sync");
        if was_pending { before += 1 } else { after += 1 }
    }
    serial_println!("[ktimer] del_timer_sync: {} disarmed before firing, {} after", before, after);
    assert!(before > 0 && after > 0, "the race should go both ways ({} / {})", before, after);
}

#[test_case]
fn waitqueue_fed_by_timer_interrupt_loses_no_wakeups() {
    // Ping-pong between this task and a timer callback (softirq after the timer IRQ):
    // the callback produces one item and wakes the queue; we wait for it, consume it and
    // re-arm the timer with a random short delay, so the wakeup lands at every point of
    // the register / mark-sleeping / re-check sequence. A lost wakeup shows up as a
    // wait that times out while the item is there.
    const N: u64 = 5000;
    static WQ: WaitQueue = WaitQueue::new();
    static PRODUCED: AtomicU64 = AtomicU64::new(0);
    let t = Timer::new("producer", || { PRODUCED.fetch_add(1, SeqCst); WQ.wake_all(); });
    let mut seed = 0x0bad_cafe_u64;
    let t0 = monotonic_ns();
    for i in 0..N {
        t.mod_timer(monotonic_ns() + rnd(&mut seed) % 40_000);
        let ok = WQ.wait_event_timeout(|| PRODUCED.load(SeqCst) > i, 2_000_000_000);
        assert!(ok, "iteration {}: no wakeup within 2 s (produced {})", i, PRODUCED.load(SeqCst));
    }
    assert_eq!(PRODUCED.load(SeqCst), N);
    serial_println!("[perf] timer-IRQ -> WaitQueue ping-pong: {} iterations in {} ms", N, (monotonic_ns() - t0) / 1_000_000);
    assert!(!WQ.has_waiters());
}

#[test_case]
fn tick_rate_and_uptime_unchanged() {
    // The emulated tick still runs at 100 Hz (TICKS_PER_SEC), also across tickless idle.
    let (k0, u0, t0) = (kellos::task::timer::ticks(), kellos::task::timer::uptime_ms(), monotonic_ns());
    timer::msleep(500);
    let (k1, u1, t1) = (kellos::task::timer::ticks(), kellos::task::timer::uptime_ms(), monotonic_ns());
    let real_ms = (t1 - t0) / 1_000_000;
    serial_println!("[ktimer] {} ticks and {} ms uptime over {} ms", k1 - k0, u1 - u0, real_ms);
    let want = real_ms / 10;
    assert!((k1 - k0).abs_diff(want) <= 2, "{} ticks in {} ms", k1 - k0, real_ms);
    assert!((u1 - u0).abs_diff(real_ms) <= 20);
    // Since boot the tick count trails the TSC by what the PIT dropped during early
    // boot with interrupts off (e.g. LAPIC calibration); after that, catch-up keeps it.
    serial_println!("[ktimer] uptime {} ms by ticks, {} ms by TSC", kellos::task::timer::uptime_ms(), monotonic_ns() / 1_000_000);
}

#[test_case]
fn cost_of_a_timed_wait() {
    // What a poll()/select() with a timeout pays for its timer: arm + disarm, and a
    // full wait_event_timeout whose condition is already true after one check.
    let n = 20_000u64;
    let t0 = monotonic_ns();
    for i in 0..n {
        let t = Timer::new("cost", || {});
        t.mod_timer(monotonic_ns() + 1_000_000_000 + i);
        t.del_timer_sync();
    }
    let arm = (monotonic_ns() - t0) / n;
    static WQ: WaitQueue = WaitQueue::new();
    let t0 = monotonic_ns();
    for _ in 0..n {
        let mut first = true;
        WQ.wait_event_timeout(|| !core::mem::replace(&mut first, false), 1_000_000_000);
    }
    let wait = (monotonic_ns() - t0) / n;
    serial_println!("[perf] timer arm+disarm: {} ns; timed wait that sleeps 0 times: {} ns", arm, wait);
}

/// A timer armed on another CPU while CPU 0, which runs them all, is going idle: CPU 0
/// must be set to wake for it. (It once looked for the earliest timer, and said when it
/// would wake only later: a timer armed in between waited for the next unrelated event,
/// seconds away.)
#[test_case]
fn timers_armed_while_cpu0_goes_idle_are_not_missed() {
    use kellos::sync::percpu;
    if percpu::online_count() < 2 { serial_println!("(skipped: one CPU)"); return; }
    // The result: missed + 1.
    static DONE: AtomicU64 = AtomicU64::new(0);
    let t = kellos::kthread::spawn_on(1, "armer", || {
        let fired = Arc::new(AtomicU64::new(0));
        let f = fired.clone();
        let wake = Timer::new("wake", move || { f.fetch_add(1, SeqCst); });
        let late = Timer::new("late", || {});
        let (mut seed, mut missed) = (0x9e3779b97f4a7c15u64, 0);
        let end = monotonic_ns() + 8_000_000_000;
        let mut rounds = 0;
        while monotonic_ns() < end {
            let n = fired.load(SeqCst);
            wake.mod_timer(monotonic_ns() + 20_000);
            while fired.load(SeqCst) == n { kellos::sync::cpu_relax(); }
            kellos::time::ndelay(rnd(&mut seed) % 30_000);
            // Further away than any tick CPU 0 may have been waiting for.
            let at = monotonic_ns() + 15_000_000;
            late.mod_timer(at);
            while percpu::cpu(0).next_event.load(SeqCst) > at {
                if monotonic_ns() > at + 5_000_000 { missed += 1; break; }
                kellos::sync::cpu_relax();
            }
            late.del_timer();
            rounds += 1;
        }
        serial_println!("[ktimer] {} timers armed as CPU 0 went idle, {} missed", rounds, missed);
        DONE.store(missed + 1, SeqCst);
        0
    });
    // Asleep, so that CPU 0 is idle.
    while DONE.load(SeqCst) == 0 { timer::msleep(500); }
    t.stop();
    assert_eq!(DONE.load(SeqCst), 1, "timers were missed");
}
