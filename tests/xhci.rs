//! xHCI + USB HID keyboards (QEMU qemu-xhci with usb-kbd on root port 1 and another
//! usb-kbd behind a usb-hub on port 2; tools/qmp-keys.py types 'a' on the first, 'b' on
//! the second, and holds 'c' on the first now and then).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::task::keyboard;
use rust_os::drivers::usb::{self, hid, xhci};
use rust_os::{entry_point, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    keyboard::init();
    serial_println!("[test] usb: {}", usb::init());
    // The event ring is serviced by a work item (the interrupt only acks), so the
    // workers, hence the scheduler, must be running.
    rust_os::process::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn enumerates_keyboards_and_the_hub() {
    let d = usb::describe();
    serial_println!("{}", d);
    assert_eq!(usb::keyboards(), 2, "{}", d);
    assert!(d.contains("hub (full speed) (8 ports)") || d.contains("hub (high speed) (8 ports)") || d.contains("(8 ports)"), "{}", d);
    // The keyboard behind the hub has a route string (hub port 1).
    assert!(d.contains("route 0x00001"), "{}", d);
}

/// Wait (up to `secs`) until `f` holds. Sleeps between checks: the kernel isn't
/// preemptible, so a halt loop here would keep the kworker that services the event ring
/// from ever running.
fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = rust_os::time::tsc_deadline_ms(secs * 1000);
    while !rust_os::time::tsc_passed(end) {
        if f() { return true; }
        rust_os::timer::msleep(5);
    }
    f()
}

#[test_case]
fn both_keyboards_type_through_the_ps2_key_path() {
    let (mut a, mut b) = (0, 0);
    let ok = wait_for(30, || {
        while let Some(c) = keyboard::try_read_char() {
            match c { 'a' => a += 1, 'b' => b += 1, _ => {} }
        }
        a >= 2 && b >= 2
    });
    serial_println!("[test] typed: {} x 'a' (root port), {} x 'b' (behind the hub), {} reports, {} interrupts",
        a, b, xhci::REPORTS.load(Ordering::Relaxed), xhci::IRQS.load(Ordering::Relaxed));
    assert!(ok, "keys from both keyboards");
    assert!(xhci::IRQS.load(Ordering::Relaxed) > 0, "reports arrive by interrupt");
}

#[test_case]
fn held_keys_repeat() {
    let before = hid::REPEATS.load(Ordering::Relaxed);
    let mut c = 0;
    let ok = wait_for(30, || {
        while let Some(ch) = keyboard::try_read_char() { if ch == 'c' { c += 1; } }
        hid::REPEATS.load(Ordering::Relaxed) >= before + 5 && c >= 6
    });
    serial_println!("[test] {} repeats, {} x 'c'", hid::REPEATS.load(Ordering::Relaxed) - before, c);
    assert!(ok, "holding 'c' for 800 ms repeats it (500 ms delay, then every 30 ms)");
}
