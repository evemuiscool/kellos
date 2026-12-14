//! ext3 crash consistency: fsstress on a fresh scratch ext3 image (tools/runner.sh),
//! and the guest stops in the middle of it, with no sync or unmount (like pulling the
//! plug while metadata is being journalled and committed). The runner then has the
//! host's e2fsck replay the journal of a copy, which must leave it clean, and keeps the
//! unreplayed image for fsck3_replay (Kellos replays it).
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
use kellos::process;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use kellos::{ext2, programs, serial_println, tty, vfs};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    let d = ext2::init().expect("scratch disk did not mount");
    serial_println!("[fsck3] {}", d);
    assert!(!d.contains("read-only"), "ext3 mounted read-only: {}", d);
    process::init();
    kellos::task::keyboard::init();
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

fn output() -> String {
    x86_64::instructions::interrupts::without_interrupts(|| {
        String::from_utf8_lossy(tty::CAPTURE.lock().as_deref().unwrap_or(&[])).into_owned()
    })
}

fn sleep_ms(ms: u64) {
    let _ = process::sleep_until_ns(kellos::time::monotonic_ns() + ms * 1_000_000);
}

#[test_case]
fn stress_then_pull_the_plug_mid_churn() {
    x86_64::instructions::interrupts::without_interrupts(|| *tty::CAPTURE.lock() = Some(Vec::new()));
    process::spawn_foreground("/usr/bin/fsstress", &["fsstress", "/disk", "200"]).expect("spawn");
    // Into the big file (after the creates, renames, truncates and unlinks), with a few
    // transactions committed: the plug is pulled while the journal is in use.
    let t0 = kellos::task::timer::uptime_ms();
    while !output().contains("4000 random operations done") || ext2::JOURNAL_COMMITS.load(Ordering::Relaxed) < 3 {
        assert!(!output().contains("FAILED"), "{}", output());
        assert!(!output().contains("fsstress done"), "fsstress finished before 3 commits: {}", output());
        assert!(kellos::task::timer::uptime_ms() - t0 < 240_000, "fsstress too slow: {}", output());
        sleep_ms(100);
    }
    sleep_ms(1000);
    serial_println!("[fsck3] {} transactions committed", ext2::JOURNAL_COMMITS.load(Ordering::Relaxed));
    let out = output();
    assert!(!out.contains("FAILED"), "{}", out);
    serial_println!("{}", out);
    serial_println!("[fsck3] pulling the plug: {} dirty pages not written back", vfs::pagecache::dirty_pages());
    // The test harness exits QEMU right after this, with no sync.
}
