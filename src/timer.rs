//! Kernel timers, the clock event device and the periodic tick.
//!
//! # Design
//!
//! Timers live in one min-heap ordered by expiry (monotonic ns). Re-arming or deleting
//! a timer bumps its generation instead of searching the heap; stale heap entries are
//! skipped when they surface (and the heap is compacted when they pile up). Expired
//! timers run in `Softirq::Timer` context: interrupts on, atomic (no sleeping).
//!
//! The clock event device is programmed one-shot for the next thing due: TSC-deadline
//! mode when the CPU has it (CPUID.1:ECX[24]: absolute deadline straight from the
//! TSC, no conversion drift), else the LAPIC timer in one-shot mode. The 100 Hz tick
//! (timeslices, CPU accounting, `ticks()`/uptime, USB key repeat) is *emulated*: tick n
//! is due at `TICK_BASE + n * period`, and the event is programmed for whichever comes
//! first, the next tick or the next timer. So timers get ~µs resolution while the tick
//! rate, and everything derived from it, stays exactly what it was.
//!
//! Why not just raise the tick to 1000 Hz? It would give 1 ms precision but not better,
//! would change the tick that `times()` and /proc report in (USER_HZ = 100) and the
//! timeslice, and would multiply the wakeups of an idle guest by ten. One-shot
//! programming gives better precision and lets the idle CPU stop the tick altogether
//! (`tick_stop`): an idle guest only wakes for real timers and device interrupts.
//!
//! Before the LAPIC is set up (and on machines without one) the PIT ticks periodically at
//! 100 Hz and timers are checked on every tick (10 ms resolution).
//!
//! # SMP
//!
//! Every CPU has its own clock event (its LAPIC timer) and its own tick (timeslices and
//! CPU accounting for the task it runs; `PerCpu::{next_event, last_tick}`); an idle CPU
//! stops its tick. The tick count `TICKS` is global and follows the clock: whichever CPU
//! ticks moves it up to the current tick index. The timer heap is global and CPU 0 runs
//! it: only CPU 0's clock event is programmed for timers and only CPU 0 raises the timer
//! softirq. A timer armed on another CPU that is due before CPU 0's next event sends CPU 0
//! a `smp::TIMER_VECTOR` IPI to reprogram.
use crate::interrupts::{IRQ_NONE, IRQ_RESCHEDULE, IRQ_SIGNALS, TICKS, TICKS_PER_SEC_X10000};
use crate::softirq::{self, Softirq};
use crate::sync::percpu::{self, this_cpu};
use crate::sync::SpinLock;
use crate::time::monotonic_ns;
use alloc::boxed::Box;
use alloc::collections::BinaryHeap;
use alloc::sync::Arc;
use core::cmp::Ordering as Cmp;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};

// ---------------- timers ----------------

struct Inner {
    func: Box<dyn Fn() + Send + Sync>,
    name: &'static str,
    /// Bumped by every mod/del: heap entries carrying an older value are stale.
    gen: AtomicU64,
    pending: AtomicBool,
    /// The callback is executing right now on CPU `running - 1` (0: not running).
    running: AtomicUsize,
    expires: AtomicU64,
}

/// A kernel timer: runs its callback once, in softirq context, at or shortly after the
/// time it is armed for. Cloning gives another handle to the same timer.
#[derive(Clone)]
pub struct Timer(Arc<Inner>);

struct Entry { at: u64, seq: u64, gen: u64, t: Arc<Inner> }
impl PartialEq for Entry { fn eq(&self, o: &Self) -> bool { (self.at, self.seq) == (o.at, o.seq) } }
impl Eq for Entry {}
impl PartialOrd for Entry { fn partial_cmp(&self, o: &Self) -> Option<Cmp> { Some(self.cmp(o)) } }
// BinaryHeap is a max-heap: reverse, so the earliest expiry is on top.
impl Ord for Entry { fn cmp(&self, o: &Self) -> Cmp { (o.at, o.seq).cmp(&(self.at, self.seq)) } }

struct Base { heap: BinaryHeap<Entry>, seq: u64, live: usize }

/// The timer heap. A leaf lock (see sync/mod.rs); taken from IRQ context to peek.
static BASE: SpinLock<Base> = SpinLock::new(Base { heap: BinaryHeap::new(), seq: 0, live: 0 });

/// Timer callbacks run so far (stats / tests).
pub static FIRED: AtomicU64 = AtomicU64::new(0);

impl Timer {
    /// A timer that calls `f` when it expires. Not armed yet.
    pub fn new(name: &'static str, f: impl Fn() + Send + Sync + 'static) -> Timer {
        Timer(Arc::new(Inner {
            func: Box::new(f), name, gen: AtomicU64::new(0), pending: AtomicBool::new(false),
            running: AtomicUsize::new(0), expires: AtomicU64::new(0),
        }))
    }

    /// Arm (or re-arm) the timer for monotonic time `at_ns`. Returns whether it was
    /// already pending. Any context.
    pub fn mod_timer(&self, at_ns: u64) -> bool {
        let was = {
            let mut b = BASE.lock();
            let gen = self.0.gen.fetch_add(1, Ordering::AcqRel) + 1;
            self.0.expires.store(at_ns, Ordering::Relaxed);
            let was = self.0.pending.swap(true, Ordering::AcqRel);
            if !was { b.live += 1; }
            b.seq += 1;
            let seq = b.seq;
            b.heap.push(Entry { at: at_ns, seq, gen, t: self.0.clone() });
            if b.heap.len() > 2 * b.live + 64 { compact(&mut b); }
            was
        };
        if at_ns < percpu::cpu(0).next_event.load(Ordering::Relaxed) {
            // CPU 0 runs the timers: it must reprogram its own clock event.
            if percpu::cpu_id() == 0 { program_next(); } else if percpu::is_online(0) { crate::smp::kick_timer(); }
        }
        was
    }

    /// Arm a timer that isn't pending.
    pub fn add_timer(&self, at_ns: u64) { self.mod_timer(at_ns); }

    /// Disarm. Returns whether it was pending. The callback may still be running (on
    /// another CPU, or in the softirq this was called from): see `del_timer_sync`.
    pub fn del_timer(&self) -> bool {
        let mut b = BASE.lock();
        self.0.gen.fetch_add(1, Ordering::AcqRel);
        let was = self.0.pending.swap(false, Ordering::AcqRel);
        if was { b.live -= 1; }
        was
    }

    /// Disarm and wait until the callback is not running anywhere. Afterwards the
    /// callback won't run again unless the timer is re-armed. Must not be called from
    /// hard IRQ context or from the timer's own callback.
    #[track_caller]
    pub fn del_timer_sync(&self) -> bool {
        assert!(!percpu::in_irq(), "del_timer_sync({}) from hard IRQ context", self.0.name);
        let was = self.del_timer();
        loop {
            match self.0.running.load(Ordering::Acquire) {
                0 => break,
                // Running on this CPU while we're here: we are inside the callback (a
                // callback is never interrupted by process context), so it would never end.
                c if c - 1 == percpu::cpu_id() => panic!("del_timer_sync({}) from its own callback", self.0.name),
                _ => { crate::sync::cpu_relax(); } // running on another CPU: wait for it
            }
        }
        was
    }

    pub fn pending(&self) -> bool { self.0.pending.load(Ordering::Acquire) }
    pub fn running(&self) -> bool { self.0.running.load(Ordering::Acquire) != 0 }
    pub fn expires(&self) -> u64 { self.0.expires.load(Ordering::Relaxed) }
}

/// Free-function forms of the API.
pub fn add_timer(t: &Timer, at_ns: u64) { t.add_timer(at_ns) }
pub fn mod_timer(t: &Timer, at_ns: u64) -> bool { t.mod_timer(at_ns) }
pub fn del_timer(t: &Timer) -> bool { t.del_timer() }
pub fn del_timer_sync(t: &Timer) -> bool { t.del_timer_sync() }

/// Drop stale heap entries.
fn compact(b: &mut Base) {
    let old = core::mem::take(&mut b.heap);
    b.heap = old.into_iter().filter(|e| e.gen == e.t.gen.load(Ordering::Relaxed) && e.t.pending.load(Ordering::Relaxed)).collect();
}

/// Expiry of the earliest live timer (dropping stale entries on top).
fn earliest(b: &mut Base) -> Option<u64> {
    while let Some(e) = b.heap.peek() {
        if e.gen == e.t.gen.load(Ordering::Relaxed) && e.t.pending.load(Ordering::Relaxed) { return Some(e.at); }
        b.heap.pop();
    }
    None
}

pub fn pending_timers() -> usize { BASE.lock().live }

/// `Softirq::Timer`: run every expired timer.
fn run_timers() {
    loop {
        let now = monotonic_ns();
        let t = {
            let mut b = BASE.lock();
            match earliest(&mut b) {
                Some(at) if at <= now => {
                    let e = b.heap.pop().unwrap();
                    e.t.pending.store(false, Ordering::Release);
                    e.t.running.store(percpu::cpu_id() + 1, Ordering::Release);
                    b.live -= 1;
                    e.t
                }
                _ => break,
            }
        };
        (t.func)();
        t.running.store(0, Ordering::Release);
        FIRED.fetch_add(1, Ordering::Relaxed);
    }
    program_next();
}

// ---------------- sleeping on timers ----------------

/// Sleep at least `ms` milliseconds (uninterruptible). Process context.
#[track_caller]
pub fn msleep(ms: u64) {
    let _ = crate::sync::waitqueue::sleep_until(monotonic_ns() + ms * 1_000_000, false);
}

/// Sleep `ms` milliseconds unless a signal arrives first. Returns the ms left (0 if
/// the whole time passed).
pub fn msleep_interruptible(ms: u64) -> u64 {
    let end = monotonic_ns() + ms * 1_000_000;
    let _ = crate::sync::waitqueue::sleep_until(end, true);
    end.saturating_sub(monotonic_ns()) / 1_000_000
}

/// Sleep between `min_us` and `max_us` microseconds. The timer is armed for `min_us`;
/// the range only says how late it may be (it can be merged with other wakeups).
#[track_caller]
pub fn usleep_range(min_us: u64, max_us: u64) {
    debug_assert!(min_us <= max_us);
    let _ = crate::sync::waitqueue::sleep_until(monotonic_ns() + min_us * 1000, false);
}

// ---------------- clock event device and tick ----------------

const MODE_PERIODIC: u8 = 0;
const MODE_ONESHOT: u8 = 1;
const MODE_TSC_DEADLINE: u8 = 2;
static MODE: AtomicU8 = AtomicU8::new(MODE_PERIODIC);


/// Tick n is due at TICK_BASE + n * period (period = 1/TICKS_PER_SEC exactly).
static TICK_BASE: AtomicU64 = AtomicU64::new(0);

fn tick_time(n: u64) -> u64 {
    TICK_BASE.load(Ordering::Relaxed) + (n as u128 * 10_000_000_000_000 / TICKS_PER_SEC_X10000 as u128) as u64
}

/// The tick index due at `now`.
fn tick_index(now: u64) -> u64 {
    (now.saturating_sub(TICK_BASE.load(Ordering::Relaxed)) as u128 * TICKS_PER_SEC_X10000 as u128 / 10_000_000_000_000) as u64
}

pub fn mode_name() -> &'static str {
    match MODE.load(Ordering::Relaxed) {
        MODE_TSC_DEADLINE => "TSC-deadline one-shot",
        MODE_ONESHOT => "LAPIC one-shot",
        _ => "periodic",
    }
}

pub fn init() {
    softirq::open(Softirq::Timer, run_timers);
}

/// After the LAPIC timer is calibrated: switch to one-shot programming. Keeps TICKS
/// continuous. Needs a calibrated TSC (monotonic time); otherwise stays periodic.
pub fn init_oneshot() {
    if crate::time::tsc_hz() == 0 || crate::lapic::timer_hz() == 0 { return; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let now = monotonic_ns();
        let ticks = TICKS.load(Ordering::Relaxed);
        // Place tick `ticks` at now, so the next one is a full period away.
        let period = (10_000_000_000_000u128 / TICKS_PER_SEC_X10000 as u128) as u64;
        TICK_BASE.store(now.saturating_sub(ticks.saturating_mul(period)), Ordering::Relaxed);
        let mode = if crate::lapic::tsc_deadline_supported() {
            crate::lapic::set_tsc_deadline_mode();
            MODE_TSC_DEADLINE
        } else {
            crate::lapic::set_oneshot_mode();
            MODE_ONESHOT
        };
        MODE.store(mode, Ordering::SeqCst);
        this_cpu().last_tick.store(ticks, Ordering::Relaxed);
        this_cpu().next_event.store(u64::MAX, Ordering::Relaxed);
        program_next();
    });
    crate::serial_println!("[timer] clock event: {}", mode_name());
}

/// An AP's clock event: the same mode as the boot CPU's, its tick starting now.
pub fn init_cpu() {
    let c = this_cpu();
    c.next_event.store(u64::MAX, Ordering::Relaxed);
    match MODE.load(Ordering::Relaxed) {
        MODE_TSC_DEADLINE => crate::lapic::set_tsc_deadline_mode(),
        MODE_ONESHOT => crate::lapic::set_oneshot_mode(),
        _ => { crate::lapic::start_periodic(); return; }
    }
    c.last_tick.store(tick_index(monotonic_ns()), Ordering::Relaxed);
    program_next();
}

/// CPU 0, from the `TIMER_VECTOR` IPI: a timer was armed elsewhere.
pub fn reprogram() { program_next(); }

/// Program the clock event for `at` (monotonic ns), which `next_event` already says.
fn program(at: u64) {
    match MODE.load(Ordering::Relaxed) {
        MODE_TSC_DEADLINE => crate::lapic::arm_tsc_deadline(crate::time::ns_to_tsc(at).max(1)),
        MODE_ONESHOT => {
            let now = monotonic_ns();
            crate::lapic::arm_oneshot_ns(at.saturating_sub(now).clamp(1_000, crate::lapic::max_oneshot_ns()));
        }
        _ => {}
    }
}

/// Program the clock event for the next tick or timer, whichever comes first.
fn program_next() {
    if MODE.load(Ordering::Relaxed) == MODE_PERIODIC { return; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let c = this_cpu();
        // CPU 0 holds the lock until it has said when it will wake: `mod_timer` on another
        // CPU then either added its timer in time for `earliest`, or compares it with the
        // new `next_event` and sends the IPI. (Against the old one it might not, and the
        // timer would wait for whatever wakes CPU 0 next, maybe seconds later.)
        let mut base = (percpu::cpu_id() == 0).then(|| BASE.lock());
        let mut timer = base.as_mut().and_then(|b| earliest(b)).unwrap_or(u64::MAX);
        // Already expired and the softirq is on its way: don't re-interrupt for it.
        if timer <= monotonic_ns() && c.softirq_pending.load(Ordering::Relaxed) & (1 << Softirq::Timer as u32) != 0 {
            timer = u64::MAX;
        }
        let tick = if c.tick_stopped.load(Ordering::Relaxed) { u64::MAX }
                   else { tick_time(c.last_tick.load(Ordering::Relaxed) + 1) };
        let mut at = timer.min(tick);
        if at == u64::MAX {
            // Nothing due: still wake up now and then (keeps the counter in range).
            at = monotonic_ns() + crate::lapic::max_oneshot_ns().min(10_000_000_000);
        }
        c.next_event.store(at, Ordering::Relaxed);
        drop(base);
        program(at);
    });
}

/// Everything the tick does on this CPU, for `n` elapsed ticks (n > 1 after a long
/// interrupt-off stretch: per-tick work runs once). `now` is the global tick count.
fn do_tick(now: u64) -> u8 {
    this_cpu().ticks.fetch_add(1, Ordering::Relaxed);
    crate::process::tick();
    // USB key repeat: once, on CPU 0.
    let keys = if percpu::cpu_id() == 0 { crate::drivers::usb::hid::tick(now) } else { IRQ_NONE };
    // Timeslice: user code is preempted on the way out of this interrupt. Kernel code is
    // never preempted, so it never loses the CPU while holding a lock.
    IRQ_RESCHEDULE | IRQ_SIGNALS | keys
}

/// The timer interrupt (PIT IRQ0 in early boot, the LAPIC timer afterwards).
pub fn interrupt() -> u8 {
    let mut action = IRQ_NONE;
    #[cfg(kellos_kcov)]
    crate::lockup::check();
    let now = monotonic_ns();
    let c = this_cpu();
    let boot_cpu = percpu::cpu_id() == 0;
    if MODE.load(Ordering::Relaxed) == MODE_PERIODIC {
        // Only CPU 0 counts the global ticks.
        let t = if boot_cpu { TICKS.fetch_add(1, Ordering::Relaxed) + 1 } else { TICKS.load(Ordering::Relaxed) };
        action |= do_tick(t);
    } else {
        c.next_event.store(u64::MAX, Ordering::Relaxed);
        if !c.tick_stopped.load(Ordering::Relaxed) {
            let due = tick_index(now);
            if due > c.last_tick.load(Ordering::Relaxed) {
                c.last_tick.store(due, Ordering::Relaxed);
                TICKS.fetch_max(due, Ordering::Relaxed);
                action |= do_tick(due);
            }
        }
    }
    if boot_cpu && earliest(&mut BASE.lock()).is_some_and(|at| at <= now) { softirq::raise(Softirq::Timer); }
    program_next();
    action
}

/// Idle: stop the tick (nothing to account or preempt) and sleep until the next timer
/// or device interrupt. Called with interrupts off, right before `sti; hlt`.
pub fn tick_stop() {
    if MODE.load(Ordering::Relaxed) == MODE_PERIODIC {
        // An idle AP needn't tick at all (CPU 0 keeps time and runs the timers).
        if percpu::cpu_id() != 0 && crate::lapic::is_enabled() {
            this_cpu().tick_stopped.store(true, Ordering::Relaxed);
            crate::lapic::stop_timer();
        }
        return;
    }
    if percpu::cpu_id() == 0 && crate::drivers::usb::hid::repeat_active() { return; }
    this_cpu().tick_stopped.store(true, Ordering::Relaxed);
    program_next();
}

/// First thing in every interrupt: if the tick was stopped (idle), bring TICKS up to
/// date and restart it.
#[inline]
pub fn irq_enter_hook() {
    let cpu = this_cpu();
    if !cpu.tick_stopped.load(Ordering::Relaxed) { return; }
    cpu.tick_stopped.store(false, Ordering::Relaxed);
    if MODE.load(Ordering::Relaxed) == MODE_PERIODIC { crate::lapic::restart_periodic(); return; }
    let due = tick_index(monotonic_ns());
    // Idle time: nothing to account, just catch up.
    if due > cpu.last_tick.load(Ordering::Relaxed) { cpu.last_tick.store(due, Ordering::Relaxed); }
    TICKS.fetch_max(due, Ordering::Relaxed);
    program_next();
}

/// Hung-task debugging (the NMI dump, smp::nmi): the clock-event and timer state.
/// Locks are only tried.
pub fn dump_state() {
    let now = monotonic_ns();
    let rel = |t: u64| if t == u64::MAX { alloc::string::String::from("none") } else { alloc::format!("{:+} us", (t as i128 - now as i128) / 1000) };
    crate::serial_println!("[timer] mode {} fired {} now {} ns", mode_name(), FIRED.load(Ordering::Relaxed), now);
    for i in (0..64).filter(|&i| percpu::is_online(i)) {
        let c = percpu::cpu(i);
        crate::serial_println!("[timer] cpu {} next_event {} tick_stopped {} last_tick {} softirq_pending {:#x}", i,
            rel(c.next_event.load(Ordering::Relaxed)), c.tick_stopped.load(Ordering::Relaxed) as u8,
            c.last_tick.load(Ordering::Relaxed), c.softirq_pending.load(Ordering::Relaxed));
    }
    match BASE.try_lock() {
        Some(mut b) => { let live = b.live; let e = earliest(&mut b); crate::serial_println!("[timer] live {} earliest {}", live, rel(e.unwrap_or(u64::MAX))); }
        None => crate::serial_println!("[timer] base lock busy"),
    }
}
