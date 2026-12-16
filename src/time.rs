//! Wall-clock time (CMOS RTC, read once at boot) and a fine-grained monotonic clock
//! from the CPU timestamp counter, calibrated against the PIT.
//!
//! Missing hardware: if the PIT never ticks (boards may omit or gate it), the TSC
//! frequency comes from CPUID (leaf 0x15/0x16) for the moment and is measured again
//! against the ACPI PM timer once the ACPI tables are parsed (`calibrate_late`). A
//! missing CMOS RTC (all registers read 0xFF) leaves the wall clock at the epoch.
use crate::{drivers::rtc::{self, RtcTime, cmos::{self, read_time}}, interrupts::{TICKS, TICKS_PER_SEC_X10000}};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
static PIT_OK: AtomicBool = AtomicBool::new(false);
static RTC_OK: AtomicBool = AtomicBool::new(false);
/// How the TSC was calibrated (for the log).
static TSC_SOURCE: crate::sync::SpinLock<&'static str> = crate::sync::SpinLock::new("none");

/// Did the PIT tick during boot?
pub fn pit_present() -> bool { PIT_OK.load(Ordering::Relaxed) }
pub fn rtc_present() -> bool { RTC_OK.load(Ordering::Relaxed) }
pub fn tsc_source() -> &'static str { *TSC_SOURCE.lock() }
use x86_64::{instructions::port::Port, registers::rflags::read};

static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);
static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static TSC_BASE: AtomicU64 = AtomicU64::new(0);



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

/// TSC frequency from CPUID: leaf 0x15 (crystal ratio; ECX = crystal Hz if given) or
/// leaf 0x16 (base frequency in MHz).
fn tsc_hz_from_cpuid() -> Option<u64> {
    use core::arch::x86_64::__cpuid;
    let max = __cpuid(0).eax;
    if max >= 0x15 {
        let l = __cpuid(0x15);
        if l.eax != 0 && l.ebx != 0 && l.ecx != 0 { return Some(l.ecx as u64 * l.ebx as u64 / l.eax as u64); }
    }
    if max >= 0x16 {
        let mhz = __cpuid(0x16).eax & 0xFFFF;
        if mhz != 0 { return Some(mhz as u64 * 1_000_000); }
    }
    None
}
fn to_unix_seconds(t: RtcTime) -> u64{
    let days = days_from_civil(t.tm_year as i64 + 1900, (t.tm_month + 1)as u32,t.tm_mday as u32 );
    let secs = days * 86400 + t.tm_hour as i64 * 3600 + t.tm_min as i64 * 60 + t.tm_sec as i64;
    secs as u64
}
/// Read the RTC and calibrate the TSC over 10 PIT ticks (~100 ms). Needs interrupts on.
/// Neither may hang: a missing RTC or PIT is noted and worked around.
pub fn init() {
    match cmos::read_time() {
        Some(t) => { BOOT_UNIX.store(to_unix_seconds(t), Ordering::Relaxed); RTC_OK.store(true, Ordering::Relaxed); }
        None => crate::serial_println!("[time] no CMOS RTC answers: wall clock starts at the epoch"),
    }
    // Wait for a PIT tick, but not forever: ~1 s at up to 4 GHz (the TSC isn't known yet;
    // hlt still returns on other interrupts, so count TSC cycles, not wakeups).
    let wait_tick = || {
        let t = TICKS.load(Ordering::Relaxed);
        let give_up = unsafe { core::arch::x86_64::_rdtsc() } + 4_000_000_000;
        while TICKS.load(Ordering::Relaxed) == t {
            if unsafe { core::arch::x86_64::_rdtsc() } > give_up { return false; }
            crate::sync::cpu_relax();
        }
        true
    };
    if wait_tick() {
        let t0 = unsafe { core::arch::x86_64::_rdtsc() };
        let mut ok = true;
        for _ in 0..10 { ok &= wait_tick(); }
        let t1 = unsafe { core::arch::x86_64::_rdtsc() };
        if ok {
            TSC_HZ.store((t1 - t0) * TICKS_PER_SEC_X10000 / 100_000, Ordering::Relaxed);
            TSC_BASE.store(t0, Ordering::Relaxed);
            PIT_OK.store(true, Ordering::Relaxed);
            *TSC_SOURCE.lock() = "PIT";
            return;
        }
    }
    // No PIT: provisional TSC rate from CPUID (or a guess) until calibrate_late.
    let (hz, src) = match tsc_hz_from_cpuid() { Some(h) => (h, "CPUID"), None => (2_000_000_000, "guess (2 GHz)") };
    TSC_HZ.store(hz, Ordering::Relaxed);
    TSC_BASE.store(unsafe { core::arch::x86_64::_rdtsc() }, Ordering::Relaxed);
    *TSC_SOURCE.lock() = src;
    crate::serial_println!("[time] PIT is not ticking: TSC {} MHz from {} for now", hz / 1_000_000, src);
}

/// After ACPI: without a PIT, measure the TSC against the ACPI PM timer (3.579545 MHz).
/// Also records what was skipped.
pub fn calibrate_late() {
    if !rtc_present() { crate::hw::skipped("cmos-rtc", "no CMOS RTC (registers read 0xFF)"); }
    if let Some(f) = crate::acpi::get().and_then(|a| a.fadt) {
        if f.cmos_absent() && rtc_present() { crate::serial_println!("[time] FADT says no CMOS RTC, but one answered"); }
    }
    if pit_present() { return; }
    crate::hw::skipped("pit", "8254 PIT does not tick");
    let Some(f) = crate::acpi::get().and_then(|a| a.fadt) else { return };
    let Some(port) = f.pm_timer else { return };
    let mask: u32 = if f.pm_timer_32bit { u32::MAX } else { 0x00FF_FFFF };
    let rd = || unsafe { x86_64::instructions::port::Port::<u32>::new(port).read() } & mask;
    const PM_HZ: u64 = 3_579_545;
    let want = PM_HZ / 20; // 50 ms
    let p0 = rd();
    let t0 = unsafe { core::arch::x86_64::_rdtsc() };
    let give_up = t0 + 20_000_000_000;
    let mut dp;
    loop {
        dp = (rd().wrapping_sub(p0) & mask) as u64;
        if dp >= want { break; }
        if unsafe { core::arch::x86_64::_rdtsc() } > give_up { crate::serial_println!("[time] ACPI PM timer doesn't count"); return; }
    }
    let t1 = unsafe { core::arch::x86_64::_rdtsc() };
    let hz = (t1 - t0) as u128 * PM_HZ as u128 / dp as u128;
    // Keep monotonic time continuous across the change of rate.
    let now = monotonic_ns();
    TSC_HZ.store(hz as u64, Ordering::Relaxed);
    let back = (now as u128 * hz / 1_000_000_000) as u64;
    TSC_BASE.store(t1.saturating_sub(back), Ordering::Relaxed);
    *TSC_SOURCE.lock() = "ACPI PM timer";
    crate::serial_println!("[time] TSC {} MHz measured against the ACPI PM timer at port {:#x}", hz / 1_000_000, port);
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

/// TSC value `us` microseconds from now.
pub fn tsc_deadline_us(us: u64) -> u64 {
    let hz = match TSC_HZ.load(Ordering::Relaxed) { 0 => 3_000_000_000, h => h };
    unsafe { core::arch::x86_64::_rdtsc() }.saturating_add(us.saturating_mul(hz / 1_000_000))
}

/// Has the TSC passed `deadline` (from `tsc_deadline_ms`)?
pub fn tsc_passed(deadline: u64) -> bool { (unsafe { core::arch::x86_64::_rdtsc() }) >= deadline }

/// TSC value at monotonic time `ns`.
pub fn ns_to_tsc(ns: u64) -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    TSC_BASE.load(Ordering::Relaxed).saturating_add((ns as u128 * hz as u128 / 1_000_000_000) as u64)
}

/// Busy-wait `ns` nanoseconds on the TSC (for short hardware delays; never sleeps).
pub fn ndelay(ns: u64) {
    let hz = match TSC_HZ.load(Ordering::Relaxed) { 0 => 3_000_000_000, h => h };
    let end = unsafe { core::arch::x86_64::_rdtsc() }.saturating_add((ns as u128 * hz as u128 / 1_000_000_000) as u64);
    while unsafe { core::arch::x86_64::_rdtsc() } < end { crate::sync::cpu_relax(); }
}

/// Busy-wait `us` microseconds on the TSC.
pub fn udelay(us: u64) { ndelay(us.saturating_mul(1000)) }

/// Busy-wait `ms` milliseconds.
pub fn delay_ms(ms: u64) {
    let end = tsc_deadline_ms(ms);
    while !tsc_passed(end) { crate::sync::cpu_relax(); }
}
