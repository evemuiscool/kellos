//! Filesystem integrity, clean shutdown: stress a fresh scratch ext2 image (ext3 as
//! fsck3_clean, the same file; not a
//! snapshot: tools/runner.sh attaches target/test-fsck.img and boots with -m 256M),
//! sync, unmount, and power off. The runner then runs the host's `e2fsck -fn` on the
//! image and fails the test unless it is clean.
//!
//! The big file (300 MiB: more than half of the 256 MiB guest, and more than all of it) is
//! read back twice through the page cache, which must be reclaimed, not run out.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use kellos::process::{self, exited};
use kellos::vfs::pagecache;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use kellos::{ext2, frame, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    let d = ext2::init().expect("scratch disk did not mount");
    serial_println!("[fsck] {}", d);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn run(path: &str, argv: &[&str]) -> (i32, String) {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    let pid = process::spawn_foreground(path, argv).expect("spawn");
    let st = process::wait_blocking(pid);
    let out = x86_64::instructions::interrupts::without_interrupts(|| tty::CAPTURE.lock().take().unwrap());
    (st, String::from_utf8_lossy(&out).into_owned())
}

#[test_case]
fn a_stress_the_scratch_filesystem_under_memory_pressure() {
    let total_mib = frame::stats().total_frames * 4096 >> 20;
    let t0 = kellos::task::timer::uptime_ms();
    let (st, out) = run("/usr/bin/fsstress", &["fsstress", "/disk", "300"]);
    serial_println!("{}", out);
    assert_eq!(st, exited(0), "{}", out);
    assert!(out.contains("fsstress done"), "{}", out);
    serial_println!("[fsck] stress took {} ms; guest RAM {} MiB; page cache now {} pages; {} pages reclaimed; {} flusher runs; {} writeback errors",
        kellos::task::timer::uptime_ms() - t0, total_mib, pagecache::cached_pages(),
        pagecache::RECLAIMED.load(Ordering::Relaxed), pagecache::FLUSHER_RUNS.load(Ordering::Relaxed),
        pagecache::WRITEBACK_ERRORS.load(Ordering::Relaxed));
    assert!(pagecache::RECLAIMED.load(Ordering::Relaxed) > 0, "more than RAM was read, yet nothing was reclaimed");
    assert_eq!(pagecache::WRITEBACK_ERRORS.load(Ordering::Relaxed), 0);
}

#[test_case]
fn z_sync_unmount_and_shut_down_cleanly() {
    vfs::mount::sync_all().expect("sync");
    vfs::mount::shutdown();
    assert!(!vfs::mount::mounts().iter().any(|m| m.sb.fs_type.starts_with("ext")), "ext2/3 still mounted after shutdown");
    serial_println!("[fsck] filesystems unmounted; the runner checks the image with e2fsck");
}
