//! Filesystem integrity, crash: the same stress as fsck_clean on a fresh scratch image,
//! then the guest is stopped without sync or unmount (like pulling the plug). The
//! runner runs `e2fsck -fn` and saves its report in target/fsck_crash.log; problems are
//! expected (no journal) and documented, not failures.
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
use rust_os::{ext2, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    ext2::init().expect("scratch disk did not mount");
    process::init();
    rust_os::task::keyboard::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

#[test_case]
fn stress_then_stop_without_sync() {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn("/usr/bin/fsstress", &["fsstress", "/disk", "64"]).expect("spawn");
    tty::set_foreground(pid);
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    let out = String::from_utf8_lossy(&out).into_owned();
    assert_eq!(st, exited(0), "{}", out);
    serial_println!("[fsck] stress done; {} dirty pages not written back; stopping now", vfs::pagecache::dirty_pages());
    // The test harness exits QEMU right after this, with no sync.
}
