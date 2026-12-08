//! Wall-clock time (CMOS RTC, read once at boot) and a fine-grained monotonic clock
//! from the CPU timestamp counter, calibrated against the PIT.
use crate::interrupts::{TICKS, TICKS_PER_SEC_X10000};
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::port::Port;

static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static TSC_BASE: AtomicU64 = AtomicU64::new(0);

fn cmos(reg: u8) -> u8 {
    unsafe {
        Port::<u8>::new(0x70).write(reg | 0x80); // bit 7: keep NMIs disabled
        Port::<u8>::new(0x71).read()
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn read_rtc() -> u64 {
    while cmos(0x0A) & 0x80 != 0 {} // wait out an update in progress
    let (mut s, mut mi, mut h, mut d, mut mo, mut y) = (cmos(0), cmos(2), cmos(4), cmos(7), cmos(8), cmos(9));
    let b = cmos(0x0B);
    let bcd = |v: u8| (v & 0x0F) + (v >> 4) * 10;
    let pm = h & 0x80 != 0;
    h &= 0x7F;
    if b & 0x04 == 0 { s = bcd(s); mi = bcd(mi); h = bcd(h); d = bcd(d); mo = bcd(mo); y = bcd(y); }
    if b & 0x02 == 0 && pm { h = (h % 12) + 12; } // 12-hour mode
    let days = days_from_civil(2000 + y as i64, mo as u32, d as u32);
    (days * 86400 + h as i64 * 3600 + mi as i64 * 60 + s as i64) as u64
}

/// Read the RTC and calibrate the TSC over 10 timer ticks (~100 ms). Needs interrupts on.
pub fn init() {
    BOOT_UNIX.store(read_rtc(), Ordering::Relaxed);
    let wait_tick = || {
        let t = TICKS.load(Ordering::Relaxed);
        while TICKS.load(Ordering::Relaxed) == t { x86_64::instructions::hlt(); }
    };
    wait_tick();
    let t0 = unsafe { core::arch::x86_64::_rdtsc() };
    for _ in 0..10 { wait_tick(); }
    let t1 = unsafe { core::arch::x86_64::_rdtsc() };
    TSC_HZ.store((t1 - t0) * TICKS_PER_SEC_X10000 / 100_000, Ordering::Relaxed);
    TSC_BASE.store(t0, Ordering::Relaxed);
}

/// Nanoseconds since calibration (monotonic, sub-microsecond resolution).
pub fn monotonic_ns() -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 {
        return TICKS.load(Ordering::Relaxed) * 1_000_000_000 * 10_000 / TICKS_PER_SEC_X10000;
    }
    let dt = unsafe { core::arch::x86_64::_rdtsc() } - TSC_BASE.load(Ordering::Relaxed);
    (dt as u128 * 1_000_000_000 / hz as u128) as u64
}

/// Nanoseconds since the Unix epoch (UTC).
pub fn realtime_ns() -> u64 {
    BOOT_UNIX.load(Ordering::Relaxed) * 1_000_000_000 + monotonic_ns()
}

pub fn unix_seconds() -> u64 { realtime_ns() / 1_000_000_000 }

pub fn tsc_hz() -> u64 { TSC_HZ.load(Ordering::Relaxed) }

pub fn tsc_mhz() -> u64 { TSC_HZ.load(Ordering::Relaxed) / 1_000_000 }

/// Unix time at boot (seconds).
pub fn boot_unix() -> u64 { BOOT_UNIX.load(Ordering::Relaxed) }

/// TSC value `ms` milliseconds from now (for driver timeouts; assumes 3 GHz if the
/// TSC isn't calibrated yet).
pub fn tsc_deadline_ms(ms: u64) -> u64 {
    let hz = match TSC_HZ.load(Ordering::Relaxed) { 0 => 3_000_000_000, h => h };
    unsafe { core::arch::x86_64::_rdtsc() }.saturating_add(ms.saturating_mul(hz / 1000))
}

/// Has the TSC passed `deadline` (from `tsc_deadline_ms`)?
pub fn tsc_passed(deadline: u64) -> bool { (unsafe { core::arch::x86_64::_rdtsc() }) >= deadline }

/// Busy-wait `ms` milliseconds.
pub fn delay_ms(ms: u64) {
    let end = tsc_deadline_ms(ms);
    while !tsc_passed(end) { core::hint::spin_loop(); }
}
