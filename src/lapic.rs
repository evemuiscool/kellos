//! Local APIC (xAPIC, MMIO): enable, EOI, spurious/error vectors, LINT pins and the
//! periodic timer that drives the scheduler tick.
//!
//! Every CPU sees its own LAPIC at the same physical address, so one mapping serves
//! all of them; per-CPU data is indexed by the APIC ID read from the hardware (never
//! assumed to be 0), ready for when the other CPUs are started.
use crate::acpi;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use x86_64::registers::model_specific::Msr;

const IA32_APIC_BASE: u32 = 0x1B;
const APIC_BASE_ENABLE: u64 = 1 << 11;

const ID: u32 = 0x20;
const VERSION: u32 = 0x30;
const TPR: u32 = 0x80;
const EOI: u32 = 0xB0;
const SVR: u32 = 0xF0;
const ESR: u32 = 0x280;
const LVT_TIMER: u32 = 0x320;
const LVT_LINT0: u32 = 0x350;
const LVT_LINT1: u32 = 0x360;
const LVT_ERROR: u32 = 0x370;
const ICR_LOW: u32 = 0x300;
const ICR_HIGH: u32 = 0x310;
const TIMER_INIT: u32 = 0x380;
const TIMER_CURRENT: u32 = 0x390;
const TIMER_DIVIDE: u32 = 0x3E0;

const MASKED: u32 = 1 << 16;
const PERIODIC: u32 = 1 << 17;
const DELIVERY_NMI: u32 = 0b100 << 8;
const DELIVERY_EXTINT: u32 = 0b111 << 8;
const LEVEL: u32 = 1 << 15;
const ACTIVE_LOW: u32 = 1 << 13;

pub const TIMER_VECTOR: u8 = 0xF0;
pub const ERROR_VECTOR: u8 = 0xFE;
pub const SPURIOUS_VECTOR: u8 = 0xFF;

/// Virtual address of the LAPIC register page (same for every CPU).
static BASE: AtomicU64 = AtomicU64::new(0);
static PHYS: AtomicU64 = AtomicU64::new(0);

pub const MAX_CPUS: usize = 256;
/// Per-CPU timer reload value (LAPIC timer counts per tick), indexed by APIC ID.
static TIMER_COUNT: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
/// Per-CPU timer input frequency in Hz (after the divide-by-16).
static TIMER_HZ: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

fn read(reg: u32) -> u32 { unsafe { read_volatile((BASE.load(Ordering::Relaxed) + reg as u64) as *const u32) } }
fn write(reg: u32, v: u32) { unsafe { write_volatile((BASE.load(Ordering::Relaxed) + reg as u64) as *mut u32, v) } }

pub fn is_enabled() -> bool { BASE.load(Ordering::Relaxed) != 0 }

/// Physical address of the LAPIC registers (the MSI target address base).
pub fn phys_base() -> u64 { PHYS.load(Ordering::Relaxed) }
/// Where the registers are mapped (ioremap, UC).
pub fn virt_base() -> u64 { BASE.load(Ordering::Relaxed) }

/// This CPU's APIC ID.
pub fn id() -> u32 { read(ID) >> 24 }

/// The APIC ID device interrupts are sent to: the boot CPU's. Every I/O APIC route and
/// MSI goes there (handlers and their bottom halves run on CPU 0), whichever CPU set
/// the device up.
pub fn irq_target() -> u32 { crate::sync::percpu::cpu(0).apic_id.load(Ordering::Relaxed) }

pub fn version() -> u32 { read(VERSION) & 0xFF }

/// Signal end-of-interrupt. For a level-triggered I/O APIC interrupt this also
/// broadcasts the EOI to the I/O APIC, clearing its Remote IRR.
#[inline]
pub fn eoi() { write(EOI, 0) }

fn has_apic() -> bool {
    #[allow(unused_unsafe)]
    let edx = unsafe { core::arch::x86_64::__cpuid(1) }.edx;
    edx & (1 << 9) != 0
}

/// Enable this CPU's LAPIC. `pass_through_8259`: leave LINT0 as ExtINT so the 8259
/// can still deliver (only while interrupts aren't routed through the I/O APIC).
pub fn init(madt: Option<&acpi::Madt>, pass_through_8259: bool) -> Result<(), &'static str> {
    if !has_apic() { return Err("CPU has no local APIC"); }
    let mut msr = Msr::new(IA32_APIC_BASE);
    let v = unsafe { msr.read() };
    let phys = v & 0x000F_FFFF_FFFF_F000;
    if let Some(m) = madt { if m.lapic_address != phys { crate::serial_println!("[apic] MADT says LAPIC {:#x}, MSR says {:#x}; using MSR", m.lapic_address, phys); } }
    unsafe { msr.write(v | APIC_BASE_ENABLE) };
    if BASE.load(Ordering::Relaxed) == 0 {
        let virt = crate::vmm::ioremap(phys, 4096, crate::pat::CacheType::Uncached)?;
        PHYS.store(phys, Ordering::Relaxed);
        BASE.store(virt, Ordering::Relaxed);
    }

    write(TPR, 0); // accept every priority class
    write(SVR, 0x100 | SPURIOUS_VECTOR as u32); // software enable + spurious vector
    write(LVT_TIMER, MASKED | TIMER_VECTOR as u32);
    write(LVT_LINT0, if pass_through_8259 { DELIVERY_EXTINT } else { MASKED });
    // LINT1 is NMI on PCs; the MADT says which pin (and its polarity/trigger) per CPU.
    write(LVT_LINT1, DELIVERY_NMI);
    if let Some(m) = madt {
        let me = id();
        let uid = m.lapics.iter().find(|l| l.apic_id == me).map(|l| l.processor_uid);
        for n in &m.lapic_nmis {
            if n.processor_uid != u32::MAX && Some(n.processor_uid) != uid { continue; }
            let mut lvt = DELIVERY_NMI;
            if acpi::polarity(n.flags) == acpi::Polarity::ActiveLow { lvt |= ACTIVE_LOW; }
            if acpi::trigger(n.flags) == acpi::Trigger::Level { lvt |= LEVEL; }
            write(if n.lint == 0 { LVT_LINT0 } else { LVT_LINT1 }, lvt);
        }
    }
    write(LVT_ERROR, ERROR_VECTOR as u32);
    write(ESR, 0);
    write(ESR, 0); // back-to-back writes clear the error status
    eoi(); // clear anything left in service
    Ok(())
}

/// Stop routing the 8259 through LINT0 (once the I/O APIC delivers the ISA IRQs).
pub fn mask_lint0() {
    if read(LVT_LINT0) & 0x700 == DELIVERY_EXTINT { write(LVT_LINT0, MASKED); }
}

// ---------- inter-processor interrupts ----------

const ICR_PENDING: u32 = 1 << 12;
const ICR_ASSERT: u32 = 1 << 14;
const ICR_LEVEL: u32 = 1 << 15;
const ICR_INIT: u32 = 0b101 << 8;
const ICR_STARTUP: u32 = 0b110 << 8;
const ICR_NMI: u32 = 0b100 << 8;
const ICR_ALL_BUT_SELF: u32 = 0b11 << 18;

/// Write the ICR (destination first, then the command, which sends) and wait until the
/// LAPIC has accepted it. Interrupts are off meanwhile: an interrupt handler sending
/// its own IPI between the two writes would change our destination.
fn icr_send(dest: u32, cmd: u32) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut spins = 0u32;
        while read(ICR_LOW) & ICR_PENDING != 0 && spins < 1_000_000 { spins += 1; crate::sync::cpu_relax(); }
        write(ICR_HIGH, dest << 24);
        write(ICR_LOW, cmd);
        spins = 0;
        while read(ICR_LOW) & ICR_PENDING != 0 && spins < 1_000_000 { spins += 1; crate::sync::cpu_relax(); }
    });
}

/// A fixed interrupt on `vector` to the CPU with APIC ID `apic_id`.
pub fn send_ipi(apic_id: u32, vector: u8) { icr_send(apic_id, vector as u32) }

/// An NMI to every other CPU (stopping them after a panic: works with interrupts off).
pub fn send_nmi_all_but_self() { icr_send(0, ICR_NMI | ICR_ALL_BUT_SELF | ICR_ASSERT) }

/// An NMI to the CPU with APIC ID `apic_id` (lockup.rs).
#[cfg(kellos_kcov)]
pub fn send_nmi(apic_id: u32) { icr_send(apic_id, ICR_NMI | ICR_ASSERT) }

/// INIT (assert, then the level de-assert old CPUs want) to `apic_id`.
pub fn send_init(apic_id: u32) {
    icr_send(apic_id, ICR_INIT | ICR_ASSERT | ICR_LEVEL);
    icr_send(apic_id, ICR_INIT | ICR_LEVEL);
}

/// STARTUP: `apic_id` starts in real mode at `page` << 12.
pub fn send_startup(apic_id: u32, page: u8) { icr_send(apic_id, ICR_STARTUP | page as u32) }

/// An AP's timer: same input clock as the boot CPU's (they share the bus clock), so
/// it reuses the calibration instead of measuring against the (shared) PIT again.
pub fn copy_timer_calibration(from_apic: u32) {
    let (from, me) = (from_apic as usize % MAX_CPUS, id() as usize % MAX_CPUS);
    TIMER_HZ[me].store(TIMER_HZ[from].load(Ordering::Relaxed), Ordering::Relaxed);
    TIMER_COUNT[me].store(TIMER_COUNT[from].load(Ordering::Relaxed), Ordering::Relaxed);
    write(TIMER_DIVIDE, 0b0011);
}

/// Periodic mode with the calibrated count (machines without a usable TSC).
pub fn start_periodic() {
    write(TIMER_DIVIDE, 0b0011);
    write(LVT_TIMER, PERIODIC | TIMER_VECTOR as u32);
    write(TIMER_INIT, timer_count());
}

/// Stop the timer (idle CPU in periodic mode) / restart it.
pub fn stop_timer() { write(TIMER_INIT, 0) }
pub fn restart_periodic() { write(TIMER_INIT, timer_count()) }

/// Read and clear the error status register.
pub fn error_status() -> u32 { write(ESR, 0); read(ESR) }

/// Measure the LAPIC timer against PIT channel 2 (polled, so interrupt latency
/// doesn't skew it), then start it in periodic mode at `ticks_per_sec_x10000 / 10000` Hz
/// on `TIMER_VECTOR`.
pub fn start_timer(ticks_per_sec_x10000: u64) -> Result<u64, &'static str> {
    let me = id() as usize % MAX_CPUS;
    write(TIMER_DIVIDE, 0b0011); // divide by 16
    write(LVT_TIMER, MASKED | TIMER_VECTOR as u32); // one-shot, masked
    let elapsed = if crate::time::pit_present() {
        measure_with_pit2()?
    } else {
        // No PIT: count against the TSC (calibrated by then: PIT, PM timer or CPUID).
        write(TIMER_INIT, u32::MAX);
        crate::time::delay_ms(50);
        u32::MAX - read(TIMER_CURRENT)
    };
    write(TIMER_INIT, 0);
    let hz = if crate::time::pit_present() { elapsed as u64 * PIT_HZ / PIT_COUNT as u64 } else { elapsed as u64 * 20 };
    let count = (hz * 10_000 / ticks_per_sec_x10000).max(1);
    if count > u32::MAX as u64 { return Err("LAPIC timer period too long"); }
    TIMER_HZ[me].store(hz, Ordering::Relaxed);
    TIMER_COUNT[me].store(count as u32, Ordering::Relaxed);
    write(LVT_TIMER, PERIODIC | TIMER_VECTOR as u32);
    write(TIMER_INIT, count as u32);
    Ok(hz)
}

/// Count LAPIC timer ticks over 50 ms of PIT channel 2 (polled).
fn measure_with_pit2() -> Result<u32, &'static str> {
    use x86_64::instructions::port::Port;
    unsafe {
        let mut p61 = Port::<u8>::new(0x61);
        let gate = p61.read() & !0x03; // speaker off, gate low
        p61.write(gate);
        Port::<u8>::new(0x43).write(0xB0); // channel 2, lo/hi, mode 0 (OUT2 rises at terminal count)
        Port::<u8>::new(0x42).write(PIT_COUNT as u8);
        Port::<u8>::new(0x42).write((PIT_COUNT >> 8) as u8);
        p61.write(gate | 1); // gate high: start counting
        write(TIMER_INIT, u32::MAX);
        let mut spins = 0u64;
        while p61.read() & 0x20 == 0 {
            spins += 1;
            if spins > 100_000_000 { write(TIMER_INIT, 0); return Err("PIT channel 2 never fired"); }
        }
        let e = u32::MAX - read(TIMER_CURRENT);
        p61.write(gate);
        Ok(e)
    }
}

const PIT_HZ: u64 = 1_193_182;
const PIT_COUNT: u16 = 59_659; // 50 ms

/// This CPU's calibrated timer input clock (Hz), 0 if not started.
pub fn timer_hz() -> u64 { TIMER_HZ[id() as usize % MAX_CPUS].load(Ordering::Relaxed) }
pub fn timer_count() -> u32 { TIMER_COUNT[id() as usize % MAX_CPUS].load(Ordering::Relaxed) }
/// The timer's LVT entry is unmasked and points at TIMER_VECTOR.
pub fn timer_enabled() -> bool { read(LVT_TIMER) & (MASKED | 0xFF) == TIMER_VECTOR as u32 }
pub fn timer_is_periodic() -> bool { read(LVT_TIMER) & (PERIODIC | MASKED) == PERIODIC }

const TSC_DEADLINE_MODE: u32 = 0b10 << 17;
const IA32_TSC_DEADLINE: u32 = 0x6E0;

/// Does the CPU support TSC-deadline mode (CPUID.1:ECX[24])?
pub fn tsc_deadline_supported() -> bool {
    core::arch::x86_64::__cpuid(1).ecx & (1 << 24) != 0
}

/// Switch this CPU's timer to TSC-deadline mode (disarmed until `arm_tsc_deadline`).
pub fn set_tsc_deadline_mode() {
    write(TIMER_INIT, 0);
    write(LVT_TIMER, TSC_DEADLINE_MODE | TIMER_VECTOR as u32);
    // The SDM asks for a fence between the LVT write and the first IA32_TSC_DEADLINE write.
    unsafe { core::arch::asm!("mfence", options(nostack, preserves_flags)) };
    unsafe { x86_64::registers::model_specific::Msr::new(IA32_TSC_DEADLINE).write(0) };
}

/// Fire the timer interrupt once the TSC reaches `tsc` (0 disarms).
pub fn arm_tsc_deadline(tsc: u64) {
    unsafe { x86_64::registers::model_specific::Msr::new(IA32_TSC_DEADLINE).write(tsc) };
}

/// Switch this CPU's timer to one-shot mode (disarmed).
pub fn set_oneshot_mode() {
    write(TIMER_INIT, 0);
    write(TIMER_DIVIDE, 0b0011); // divide by 16, as calibrated
    write(LVT_TIMER, TIMER_VECTOR as u32);
}

/// One-shot: interrupt after `ns` nanoseconds (clamped to what the counter can hold).
pub fn arm_oneshot_ns(ns: u64) {
    let hz = timer_hz();
    let count = (ns as u128 * hz as u128 / 1_000_000_000).clamp(1, u32::MAX as u128) as u32;
    write(TIMER_INIT, count);
}

/// The longest one-shot delay the counter can hold.
pub fn max_oneshot_ns() -> u64 {
    match timer_hz() { 0 => 1_000_000_000, hz => (u32::MAX as u128 * 1_000_000_000 / hz as u128) as u64 }
}

/// Hung-task debugging (the NMI dump, smp::nmi): this CPU's in-service and pending
/// vectors, priority and timer state. A vector stuck in service (a missed EOI) blocks
/// every vector of its priority class and below on this CPU.
pub fn dump_state() {
    let vecs = |base: u32| -> alloc::vec::Vec<u32> {
        (0..8u32).flat_map(|i| { let w = read(base + i * 0x10); (0..32u32).filter(move |b| w & (1 << b) != 0).map(move |b| i * 32 + b) }).collect()
    };
    let deadline = unsafe { x86_64::registers::model_specific::Msr::new(IA32_TSC_DEADLINE).read() };
    let tsc = unsafe { core::arch::x86_64::_rdtsc() };
    crate::serial_println!("[lapic] cpu {} isr {:?} irr {:?} tpr {:#x} lvt_timer {:#x} tsc_deadline {} ({:+} tsc ticks from now)",
        crate::sync::percpu::cpu_id(), vecs(0x100), vecs(0x200), read(TPR), read(LVT_TIMER),
        deadline, if deadline == 0 { 0 } else { deadline as i128 - tsc as i128 });
}
