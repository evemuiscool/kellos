//! Booting without legacy hardware: QEMU q35 with i8042=off, pit=off, hpet=off,
//! -vga none and no NIC (tools/runner.sh, nohw*). Boot must carry on and say what it
//! skipped.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::{entry_point, hw, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    rust_os::block::probe();
    let usb = rust_os::drivers::usb::init();
    let net = rust_os::net::init();
    serial_println!("[test] usb: {}; net: {:?}; {}", usb, net.as_ref().err(), hw::summary());
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn missing_devices_are_skipped_and_logged() {
    for what in ["ps2", "pit", "nic", "xhci", "ata"] {
        assert!(hw::was_skipped(what), "{} not reported as skipped: {}", what, hw::summary());
    }
    assert!(!rust_os::drivers::input::ps2::present());
    // No 8042, so no PS/2 mouse; no xHCI, so no USB one: no input devices at all.
    assert!(!rust_os::drivers::input::psmouse::present());
    assert!(rust_os::drivers::input::devices().is_empty(), "{:?}", rust_os::drivers::input::devices());
    let f = rust_os::acpi::get().unwrap().fadt.unwrap();
    assert!(!f.has_8042(), "QEMU's FADT drops the 8042 flag with i8042=off");
}

#[test_case]
fn time_works_without_the_pit() {
    assert!(!rust_os::time::pit_present());
    assert_eq!(rust_os::time::tsc_source(), "ACPI PM timer");
    assert!(rust_os::interrupts::apic_mode(), "LAPIC timer is the tick");
    // The LAPIC timer was calibrated against the TSC: 100 ticks/s, give or take.
    let t0 = rust_os::interrupts::TICKS.load(Ordering::Relaxed);
    rust_os::time::delay_ms(500);
    let n = rust_os::interrupts::TICKS.load(Ordering::Relaxed) - t0;
    assert!((35..=65).contains(&n), "{} ticks in 500 ms", n);
}

#[test_case]
fn console_without_vga_or_framebuffer() {
    // UEFI with -vga none has no GOP; there is no VGA text buffer either.
    if rust_os::boot::handover().unwrap().framebuffer.is_none() {
        assert!(hw::was_skipped("vga"), "{}", hw::summary());
    }
    rust_os::println!("printing with no display must not crash");
}
