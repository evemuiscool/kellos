//! Platform bring-up: ACPI tables, local APIC + I/O APIC interrupt routing, MSI.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::{acpi, memory};
use x86_64::PhysAddr;

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn checksum_fix(b: &mut [u8], at: usize) {
    b[at] = 0;
    let sum = b.iter().fold(0u8, |a, &x| a.wrapping_add(x));
    b[at] = 0u8.wrapping_sub(sum);
}

#[test_case]
fn acpi_tables_found_by_bios_scan() {
    let a = acpi::get().expect("ACPI tables were not found at boot");
    let madt = a.madt.as_ref().expect("no MADT");
    assert!(madt.lapics.iter().any(|l| l.enabled));
    assert!(!madt.ioapics.is_empty());
    assert_eq!(madt.lapic_address, 0xFEE0_0000);
    // QEMU wires the PIT (ISA IRQ 0) to I/O APIC pin 2.
    assert_eq!(a.isa_irq(0).0, 2);
    assert_eq!(a.isa_irq(1).0, 1);
    if a.tables.iter().any(|t| &t.0 == b"HPET") { assert!(a.hpet.is_some_and(|h| h.address == 0xFED0_0000)); }
}

/// SeaBIOS only provides a v1 RSDP. Build a v2 RSDP + XSDT in RAM that list the real
/// tables and check the XSDT path finds the same thing (also covers "RSDP handed over
/// by the loader", the UEFI path).
#[test_case]
fn acpi_v2_rsdp_and_xsdt() {
    let real = acpi::get().unwrap();
    let frame = memory::with(|m| m.alloc_zeroed_frame()).unwrap();
    let base = frame.start_address().as_u64();
    let virt = memory::with(|m| m.phys_to_virt(PhysAddr::new(base)).as_u64());
    let buf = unsafe { core::slice::from_raw_parts_mut(virt as *mut u8, 4096) };
    // XSDT at base + 64
    let n = real.tables.len();
    let xlen = 36 + 8 * n;
    {
        let x = &mut buf[64..64 + xlen];
        x[0..4].copy_from_slice(b"XSDT");
        x[4..8].copy_from_slice(&(xlen as u32).to_le_bytes());
        x[8] = 1;
        for (i, (_, addr)) in real.tables.iter().enumerate() {
            x[36 + 8 * i..44 + 8 * i].copy_from_slice(&addr.to_le_bytes());
        }
        checksum_fix(x, 9);
    }
    // RSDP v2 at base (RSDT pointer left 0: the XSDT must be the one used)
    {
        let r = &mut buf[0..36];
        r[0..8].copy_from_slice(b"RSD PTR ");
        r[9..15].copy_from_slice(b"RUSTOS");
        r[15] = 2;
        r[20..24].copy_from_slice(&36u32.to_le_bytes());
        r[24..32].copy_from_slice(&(base + 64).to_le_bytes());
        checksum_fix(&mut r[0..20], 8);
        checksum_fix(r, 32);
    }
    let a = acpi::parse(Some(base)).expect("v2 RSDP rejected");
    assert!(a.xsdt);
    assert_eq!(a.revision, 2);
    assert_eq!(a.tables.len(), n);
    assert_eq!(a.madt.as_ref().unwrap().ioapics.len(), real.madt.as_ref().unwrap().ioapics.len());
    assert_eq!(a.madt.as_ref().unwrap().overrides.len(), real.madt.as_ref().unwrap().overrides.len());

    // A corrupted extended checksum must be rejected.
    buf[33] ^= 0xFF;
    assert!(acpi::parse(Some(base)).is_err());
    memory::with(|m| m.release_frame(frame));
}

// ---------- local APIC + I/O APIC ----------

use core::sync::atomic::{AtomicU64, Ordering};
use rust_os::interrupts::{self, IrqSource};
use rust_os::{ioapic, lapic};

fn wait_ticks(n: u64) {
    let t = rust_os::task::timer::ticks();
    while rust_os::task::timer::ticks() < t + n { x86_64::instructions::hlt(); }
}

#[test_case]
fn apic_replaced_the_pic() {
    assert!(interrupts::apic_mode());
    assert!(lapic::is_enabled());
    // The LAPIC timer drives the clock event: one-shot (or TSC-deadline) once the TSC
    // is calibrated, with the 100 Hz tick emulated on top.
    assert!(lapic::timer_enabled());
    assert!(!lapic::timer_is_periodic(), "clock event should be one-shot, is {}", rust_os::timer::mode_name());
    assert_eq!(interrupts::pic_masks(), [0xFF, 0xFF], "8259 must be fully masked");
    // Keyboard (ISA IRQ 1) is routed through the I/O APIC, edge/active-high.
    let (gsi, level, low) = ioapic::resolve(IrqSource::Isa(1));
    assert_eq!((gsi, level, low), (1, false, false));
    let e = ioapic::entry(1).unwrap();
    assert_eq!(e & 0xFF, interrupts::irq_vector(IrqSource::Isa(1)).unwrap() as u64);
    assert_eq!(e & (1 << 16), 0, "keyboard pin masked");
    assert_eq!((e >> 56) as u32, lapic::id());
}

/// The LAPIC timer ticks at the old PIT rate (~100 Hz), checked against the TSC.
#[test_case]
fn lapic_timer_ticks_at_100hz() {
    let timer_irqs = || interrupts::COUNTS[lapic::TIMER_VECTOR as usize].load(Ordering::Relaxed);
    let c0 = timer_irqs();
    wait_ticks(1);
    let t0 = unsafe { core::arch::x86_64::_rdtsc() };
    wait_ticks(20);
    let t1 = unsafe { core::arch::x86_64::_rdtsc() };
    let ms = (t1 - t0) * 1000 / rust_os::time::tsc_hz();
    assert!((150..=260).contains(&ms), "20 ticks took {} ms", ms);
    assert!(timer_irqs() >= c0 + 21, "ticks not coming from the LAPIC timer");
    // QEMU's LAPIC timer runs at 1 GHz / 16.
    assert!((60_000_000..65_000_000).contains(&lapic::timer_hz()), "{}", lapic::timer_hz());
}

static PIT_IRQS: AtomicU64 = AtomicU64::new(0);
fn pit_irq() -> u8 { PIT_IRQS.fetch_add(1, Ordering::Relaxed); interrupts::IRQ_NONE }

/// Honour the MADT override: route ISA IRQ 0 (the PIT) and check it really arrives on
/// GSI 2, then put everything back.
#[test_case]
fn isa_irq0_routed_via_source_override() {
    let (gsi, _, _) = ioapic::resolve(IrqSource::Isa(0));
    assert_eq!(gsi, 2);
    interrupts::request_irq(IrqSource::Isa(0), pit_irq).unwrap();
    interrupts::init_pit();
    wait_ticks(10);
    interrupts::stop_pit();
    interrupts::free_irq(IrqSource::Isa(0), pit_irq);
    let n = PIT_IRQS.load(Ordering::Relaxed);
    assert!((5..=15).contains(&n), "{} PIT interrupts in 10 LAPIC ticks", n);
    assert_ne!(ioapic::entry(2).unwrap() & (1 << 16), 0, "GSI 2 left unmasked");
}

#[test_case]
fn vector_allocator_aligns_blocks() {
    let a = interrupts::alloc_vectors(4).unwrap();
    assert_eq!(a % 4, 0);
    let b = interrupts::alloc_vector().unwrap();
    assert!(!(a..a + 4).contains(&b));
    assert!((interrupts::ALLOC_FIRST..=interrupts::ALLOC_LAST).contains(&b));
    for v in a..a + 4 { interrupts::free_vector(v); }
    interrupts::free_vector(b);
    assert_eq!(interrupts::alloc_vectors(4), Some(a));
    for v in a..a + 4 { interrupts::free_vector(v); }
}
