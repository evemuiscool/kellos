//! Filesystem performance canaries (not asserted, only printed as `[perf]` lines):
//! a large file copy on /disk, `find /`, and `ls -lR /disk`. Boots with the test disk
//! as a snapshot, so nothing written here survives.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use rust_os::process::{self, exited};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{ext2, vfs, programs, serial_println, tty};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init_with_applets(programs::PROGRAMS, programs::BUSYBOX_APPLETS);
    ext2::init().expect("test disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn sh(script: &str) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *tty::CAPTURE.lock() = Some(Vec::new());
        tty::SCRIPT.lock().extend(script.bytes());
    });
    let pid = process::spawn("/bin/sh", &["sh"]).unwrap();
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into())
}

/// Run `script` in a shell, returning its wall-clock time in ms (asserting exit 0).
fn timed(script: &str) -> u64 {
    let t0 = rust_os::time::monotonic_ns();
    let (st, out) = sh(script);
    let ms = (rust_os::time::monotonic_ns() - t0) / 1_000_000;
    assert_eq!(st, exited(0), "{}", out);
    ms
}

#[test_case]
fn large_file_copy_on_disk() {
    // 32 MiB: written once, then copied twice (the second copy reads a warm cache).
    let w = timed("dd if=/dev/zero of=/disk/big bs=65536 count=512 2>/dev/null && sync\nexit $?\n");
    let c1 = timed("cp /disk/big /disk/big2 && sync\nexit $?\n");
    let c2 = timed("cp /disk/big /disk/big3 && sync\nexit $?\n");
    let (st, out) = sh("cmp /disk/big /disk/big3 && echo same\nrm /disk/big /disk/big2 /disk/big3\nsync\nexit $?\n");
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("same"), "{}", out);
    serial_println!("[perf] 32 MiB on /disk: write+sync {} ms, copy+sync {} ms, copy again+sync {} ms", w, c1, c2);
}

#[test_case]
fn find_and_ls_recursive() {
    let f1 = timed("find / > /dev/null\nexit 0\n");
    let f2 = timed("find / > /dev/null\nexit 0\n");
    let l1 = timed("ls -lR /disk > /dev/null\nexit 0\n");
    let l2 = timed("ls -lR /disk > /dev/null\nexit 0\n");
    let (_, out) = sh("find / | wc -l\nexit 0\n");
    let n = out.lines().find(|l| !l.is_empty() && l.trim().bytes().all(|b| b.is_ascii_digit())).unwrap_or("?").trim();
    serial_println!("[perf] find / ({} entries): {} ms, again {} ms; ls -lR /disk: {} ms, again {} ms",
        n, f1, f2, l1, l2);
}
