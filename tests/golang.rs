//! A Go program (user/go/gotest) from the test disk: the Go runtime turns its own faults
//! into panics on a signal stack, and interrupts busy goroutines with signals. Skipped
//! when the host has no Go compiler to build it with (tools/runner.sh golang*).
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use kellos::process::{self, exited};
use kellos::{entry_point, ext2, net, programs, serial_println, tty, vfs, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    net::init().expect("no network");
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn run(cmd: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground("/bin/sh", &["sh", "-c", cmd]).expect("spawn failed");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

#[test_case]
fn go_program() {
    let (there, out) = run("test -e /disk/gotest");
    assert!(there == exited(0) || there == exited(1), "the shell failed: {:#x} {}", there, out);
    if there == exited(1) { serial_println!("(skipped: no gotest on the test disk)"); return; }
    // More than once: what it tests is all timing.
    for _ in 0..5 {
        let (st, out) = run("/disk/gotest");
        serial_println!("{}", out);
        assert!(out.contains("gotest ok") && !out.contains("FAIL"), "{}", out);
        assert_eq!(st, exited(0), "{}", out);
    }
}
