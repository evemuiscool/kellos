//! xHCI + USB HID keyboards (QEMU qemu-xhci with usb-kbd on root port 1 and another
//! usb-kbd behind a usb-hub on port 2; tools/qmp-keys.py types 'a' on the first, 'b' on
//! the second, and holds 'c' on the first now and then). They are evdev devices too:
//! user/c/mousetest reads their keys from /dev/input/eventN.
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
use rust_os::drivers::input;
use rust_os::process::{self, exited};
use rust_os::{entry_point, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};
use alloc::string::String;
use alloc::vec::Vec;

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    keyboard::init();
    serial_println!("[test] usb: {}", usb::init());
    // The event ring is serviced by a work item (the interrupt only acks), so the
    // workers, hence the scheduler, must be running.
    process::init();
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

/// Run mousetest; returns (wait status, output). It opens a second file on event`m` when
/// it is reading.
fn mousetest(args: &[&str], m: u32) -> (i32, String) {
    let mut argv = alloc::vec!["mousetest"];
    argv.extend_from_slice(args);
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground("/usr/bin/mousetest", &argv).expect("spawn mousetest");
    assert!(wait_for(15, || input::clients(m) >= 2), "mousetest never got ready");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8(out).unwrap();
    serial_println!("mousetest {:?}: status {:#x}\n{}", args, st, out.trim_end());
    (st, out)
}

fn keyboard_minor(phys: &str) -> u32 {
    input::flush_nodes();
    input::devices().iter().find(|d| d.2 == phys && d.1.starts_with("USB HID boot keyboard")).map(|d| d.0)
        .unwrap_or_else(|| panic!("no keyboard at {}: {:?}", phys, input::devices()))
}

#[test_case]
fn keyboards_on_evdev_with_their_own_keys_and_repeats() {
    // QEMU's xHCI puts its 4 USB 3 ports first: USB port 1 is root port 5.
    let k0 = keyboard_minor("usb-xhci0-5/input0");
    let k1 = keyboard_minor("usb-xhci0-6.1/input0");
    // kbd0 types 'a' (KEY_A 30) and now and then holds 'c' (KEY_C 46): repeats are 2.
    let dev = alloc::format!("/dev/input/event{}", k0);
    let (st, out) = mousetest(&["keys", &dev, "60"], k0);
    assert_eq!(st, exited(0), "{}", out);
    for want in ["key=30:1 ", "key=30:0 ", "key=46:1 ", "key=46:2 ", "key=46:0 "] {
        assert!(out.contains(want), "want {}: {}", want, out);
    }
    assert!(!out.contains("key=48:"), "'b' is the other keyboard's: {}", out);
    // kbd1 types 'b' (KEY_B 48) only.
    let dev = alloc::format!("/dev/input/event{}", k1);
    let (st, out) = mousetest(&["keys", &dev, "4"], k1);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("key=48:1 ") && out.contains("key=48:0 ") && !out.contains("key=30:"), "{}", out);
}
